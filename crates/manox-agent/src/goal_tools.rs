//! Goal service bridge and `AgentTool` adapters for the harness.
//!
//! [`GoalBridge`] is the single writer of one thread's goal event stream: it
//! folds the durable events (`crate::goal::fold_goal_events`) into the current
//! [`ThreadGoal`], validates every mutation against the fold before appending
//! (fail-loud, never a silent fallback), and holds the process-local
//! continuation authority (`armed`) that the round driver gates on — the
//! phase/activation split. The engine actor owns no gpui entities, so the
//! facade and the tools share one bridge per thread.
//!
//! Model-side semantics: `CreateGoal` only when the user explicitly requested
//! autonomous goal work (fails while an unfinished goal exists); `UpdateGoal`
//! reports complete/blocked only — pause/resume/replace/clear/budget/rounds
//! stay user-side (`/goal`). Per-round token accounting and `BudgetLimited`
//! enforcement are applied by the round driver through `account_round`.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Result, bail};
use manox_harness::tool::{AgentTool, AgentToolResult, ToolContext, ToolError};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::goal::{
    BLOCKED_MIN_GOAL_ROUNDS, GOAL_EVENT_VERSION, GoalActor, GoalBlockReason, GoalCapability,
    GoalEvent, GoalEventKind, GoalFoldState, GoalOperation, GoalStatus, ThreadGoal,
    apply_goal_event, validate_block_reason,
};
use crate::goal_driver::{render_goal_blocked_wrapup, render_goal_complete_wrapup};
use crate::thread::ThreadEvent;
use crate::thread_engine::{BackendNotice, send_notice};

/// The bridge's working fold state.
#[derive(Debug, Clone, Default)]
struct GoalFoldCache {
    state: GoalFoldState,
}

/// Shared goal state between the thread facade (gpui thread, owns user-side
/// operations) and the goal tools (engine actor, tokio). All operations fold
/// the durable event stream synchronously and update the shared cache;
/// model-side operations additionally emit `GoalChanged` through the engine
/// notice channel, user-side operations emit on the facade.
pub struct GoalBridge {
    thread_id: String,
    notice_tx: Mutex<Option<mpsc::UnboundedSender<BackendNotice>>>,
    fold: Mutex<GoalFoldCache>,
    /// Process-local continuation authority (activation): whether the
    /// round driver may queue another round. Never inherited on restore.
    ///
    /// Relaxed ordering is sufficient because every reader and writer runs
    /// on the actor's single thread (facade writes go through the same
    /// bridge methods, serialized by the fold mutex) — the "arm then gate
    /// immediately" cross-callsite visibility depends on that single-threaded
    /// drive model. Do not upgrade to SeqCst: it buys nothing and hides the
    /// invariant.
    armed: AtomicBool,
    /// Set while a goal round run is in flight; tools read it to decide the
    /// closing wrapup for `complete`/`blocked` reports. Same Relaxed
    /// rationale as `armed`: the engine sets it and settles it on the actor
    /// thread, and tool reads happen inside a run that only the actor drives.
    goal_round_active: AtomicBool,
    /// The store handle that routes each goal snapshot onto the thread
    /// journal. Captured at construction — NOT read through the process
    /// global per append, so tests injecting a standalone store stay immune
    /// to cross-test global churn. `None` skips the journal row (store-less
    /// fixtures fold in memory only).
    store: Option<crate::thread_store::StoreHandle>,
}

impl GoalBridge {
    /// The bridge for a thread. The goal state lives in-process (the fold
    /// cache) and in the journal (the `goal` snapshot rows); the restore seed
    /// rides the engine's Ready chain (`seed_from_journal`), where the
    /// restart-paused demotion applies (activation is never inherited, and
    /// startup never resumes autonomous work on its own).
    pub fn for_thread(thread_id: &str) -> Arc<Self> {
        Arc::new(Self::new(
            thread_id.to_string(),
            crate::thread_store::try_global(),
        ))
    }

    fn new(thread_id: String, store: Option<crate::thread_store::StoreHandle>) -> Self {
        Self {
            thread_id,
            notice_tx: Mutex::new(None),
            fold: Mutex::new(GoalFoldCache::default()),
            armed: AtomicBool::new(false),
            goal_round_active: AtomicBool::new(false),
            store,
        }
    }

    /// The restore seed from the JOURNAL: the last `goal` row on the chain is
    /// the only authority. The engine's rebuild replays the chain's `goal`
    /// snapshots and hands the last one here; the fold cache takes it WHOLESALE
    /// (no event re-fold — later mutations append on top of the seeded state).
    /// `None` = the chain never saw a goal → the fold stands as-is.
    /// `Some(Null)` = the explicit clear. A seeded Active goal demotes to
    /// restart-paused through the usual mutation path, so the journal sees the
    /// demotion too.
    pub fn seed_from_journal(&self, goal: Option<serde_json::Value>) {
        let Some(snapshot) = goal else {
            return;
        };
        let seeded = if snapshot.is_null() {
            None
        } else {
            match serde_json::from_value::<ThreadGoal>(snapshot) {
                Ok(goal) => Some(goal),
                Err(err) => {
                    tracing::error!(
                        %err,
                        "corrupt goal snapshot in the journal; the fold stands"
                    );
                    return;
                }
            }
        };
        {
            let mut cache = self.fold.lock().unwrap();
            cache.state.current = seeded;
        }
        let active = self
            .fold
            .lock()
            .unwrap()
            .state
            .current
            .as_ref()
            .is_some_and(|goal| goal.status == GoalStatus::Active);
        if active
            && let Err(err) = self.set_status(
                GoalStatus::Paused,
                Some(GoalBlockReason {
                    code: "restart-paused".into(),
                    message: "paused after application restart".into(),
                }),
                GoalActor::System,
            )
        {
            tracing::error!(%err, "restart-paused demotion failed on the journal seed");
        }
    }

    /// The actor installs the notice sender once it starts.
    pub fn set_sender(&self, tx: mpsc::UnboundedSender<BackendNotice>) {
        *self.notice_tx.lock().unwrap() = Some(tx);
    }

    /// Current goal projection: the in-process fold state, seeded on restore
    /// by `seed_from_journal` and kept current by every mutation.
    pub fn snapshot(&self) -> Option<ThreadGoal> {
        self.fold.lock().unwrap().state.current.clone()
    }

    /// Whether the round driver may queue another round.
    pub fn armed(&self) -> bool {
        self.armed.load(Ordering::Relaxed)
    }

    /// Remove process-local continuation authority without a durable change
    /// (disarm). The goal keeps its durable phase.
    pub fn disarm(&self) {
        self.armed.store(false, Ordering::Relaxed);
    }

    /// Mark whether a goal round run is in flight (engine-driven; tools read
    /// it to pick the closing wrapup).
    pub fn mark_goal_round_active(&self, active: bool) {
        self.goal_round_active.store(active, Ordering::Relaxed);
    }

    fn emit(&self, goal: Option<ThreadGoal>) {
        if let Some(tx) = self.notice_tx.lock().unwrap().as_ref() {
            send_notice(
                tx,
                BackendNotice::Event(Box::new(ThreadEvent::GoalChanged { goal })),
                "session goal changed",
            );
        }
    }

    /// Validate an event against the cached fold, persist it, and re-fold.
    fn append_event(&self, event: &GoalEvent) -> Result<()> {
        // Single-event form of the batch funnel: one persistence path for the
        // journal route below — create/edit/set-status once silently bypassed
        // the batch funnel's journal leg.
        self.append_events(std::slice::from_ref(event))
    }

    /// Whether a goal round run is in flight (the engine's settle path uses
    /// this to decide whether `settle_goal_round` admission applies).
    pub fn goal_round_active(&self) -> bool {
        self.goal_round_active.load(Ordering::Relaxed)
    }

    /// Validate and persist a batch atomically (replace = tombstone + create).
    fn append_events(&self, events: &[GoalEvent]) -> Result<()> {
        // The journal is the durable authority (the FULL-state `goal` snapshot
        // routed below, last entry wins — the replay fold), the fold cache the
        // working state (seeded on restore by `seed_from_journal`). The batch
        // validates + applies under one lock: a failing event leaves the fold
        // untouched (replace = tombstone + create stays atomic).
        {
            let mut cache = self.fold.lock().unwrap();
            let mut state = cache.state.clone();
            for event in events {
                state = apply_goal_event(&state, event)?;
            }
            cache.state = state;
        }
        // Routing is the store's decision-row dispatch: the live engine actor
        // serializes the row, a store-less fixture skips it.
        if let Some(store) = self.store.as_ref() {
            let snapshot = self.fold.lock().unwrap().state.current.clone();
            store.route_journal_row(
                &self.thread_id,
                "goal",
                serde_json::json!({ "goal": snapshot }),
            );
        }
        Ok(())
    }

    fn snapshot_json(&self) -> String {
        match self.snapshot() {
            Some(goal) => serde_json::to_string_pretty(&serde_json::json!({
                "goal": goal,
                "remaining_tokens": goal.remaining_tokens(),
            }))
            .expect("goal snapshot serializes"),
            None => "{\n  \"goal\": null\n}".to_string(),
        }
    }

    /// Create a fresh goal. Fails while an unfinished goal exists (terminal
    /// goals may be succeeded). Model tool passes `GoalActor::Model`; the
    /// facade passes the acting side.
    fn create(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        if self
            .fold
            .lock()
            .unwrap()
            .state
            .current
            .as_ref()
            .is_some_and(|goal| !goal.status.is_terminal())
        {
            bail!("an unfinished Goal already exists; finish or clear it first");
        }
        let goal = ThreadGoal::new(self.thread_id.clone(), objective, token_budget, max_rounds)?;
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Created {
                actor,
                goal: goal.clone(),
                created_at: goal.created_at,
            },
        };
        self.append_event(&event)?;
        self.armed.store(true, Ordering::Relaxed);
        Ok(goal)
    }

    /// Edit objective/budget/rounds in place (keeps goal id, status, and
    /// revision continuity). Continuation authority is preserved (edit
    /// does not re-arm or disarm).
    fn edit(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let mut goal = self
            .fold
            .lock()
            .unwrap()
            .state
            .current
            .clone()
            .ok_or_else(|| anyhow::anyhow!("thread has no Goal"))?;
        let objective = crate::goal::validate_objective(objective)?;
        crate::goal::validate_budget(token_budget)?;
        crate::goal::validate_max_rounds(max_rounds)?;
        goal.objective = objective;
        goal.token_budget = token_budget;
        goal.max_rounds = max_rounds;
        goal.revision += 1;
        goal.updated_at = chrono::Utc::now().timestamp();
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Updated {
                actor,
                operation: GoalOperation::Edit,
                goal: goal.clone(),
                turn_id: None,
                created_at: goal.updated_at,
            },
        };
        self.append_event(&event)?;
        Ok(goal)
    }

    /// Replace with a brand-new goal (new id, Active, revision 1) in one
    /// atomic batch: tombstone the current goal, then create the replacement.
    fn replace(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let current = self
            .fold
            .lock()
            .unwrap()
            .state
            .current
            .clone()
            .ok_or_else(|| anyhow::anyhow!("thread has no Goal to replace"))?;
        let replacement =
            ThreadGoal::new(self.thread_id.clone(), objective, token_budget, max_rounds)?;
        let cleared = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Cleared {
                actor,
                goal_id: current.goal_id.clone(),
                revision: current.revision + 1,
                cleared_at: chrono::Utc::now().timestamp(),
            },
        };
        let created = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Created {
                actor,
                goal: replacement.clone(),
                created_at: replacement.created_at,
            },
        };
        self.append_events(&[cleared, created])?;
        self.armed.store(true, Ordering::Relaxed);
        Ok(replacement)
    }

    /// Status transition with the domain guards. `BudgetLimited` is applied
    /// by the fold on round accounting, never through this method.
    pub(crate) fn set_status(
        &self,
        status: GoalStatus,
        reason: Option<GoalBlockReason>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let mut goal = self
            .fold
            .lock()
            .unwrap()
            .state
            .current
            .clone()
            .ok_or_else(|| anyhow::anyhow!("thread has no Goal"))?;
        if !goal.status.can_transition_to(status) {
            bail!("cannot move Goal from {:?} to {status:?}", goal.status);
        }
        if status == GoalStatus::Active {
            goal.can_resume()?;
        }
        let operation = match status {
            GoalStatus::Paused => GoalOperation::Pause,
            GoalStatus::Active => GoalOperation::Resume,
            GoalStatus::Complete => GoalOperation::Complete,
            GoalStatus::Blocked => GoalOperation::Block,
            GoalStatus::BudgetLimited => {
                bail!("BudgetLimited is applied by the fold, not set_status")
            }
        };
        if let Some(reason) = &reason {
            validate_block_reason(reason)?;
        }
        goal.blocked_reason = match status {
            GoalStatus::Paused | GoalStatus::Blocked => reason,
            GoalStatus::Active | GoalStatus::Complete => None,
            GoalStatus::BudgetLimited => unreachable!(),
        };
        goal.status = status;
        goal.revision += 1;
        goal.updated_at = chrono::Utc::now().timestamp();
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Updated {
                actor,
                operation,
                goal: goal.clone(),
                turn_id: None,
                created_at: goal.updated_at,
            },
        };
        self.append_event(&event)?;
        self.armed
            .store(status == GoalStatus::Active, Ordering::Relaxed);
        Ok(goal)
    }

    /// Clear the current goal (tombstone; history stays in the event stream).
    fn clear(&self, actor: GoalActor) -> Result<()> {
        let Some(current) = self.fold.lock().unwrap().state.current.clone() else {
            return Ok(());
        };
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Cleared {
                actor,
                goal_id: current.goal_id.clone(),
                revision: current.revision + 1,
                cleared_at: chrono::Utc::now().timestamp(),
            },
        };
        self.append_event(&event)?;
        self.armed.store(false, Ordering::Relaxed);
        self.emit(None);
        Ok(())
    }

    /// Admit one completed goal round: validate round/revision/cap/status in
    /// the fold and apply its token delta (which may flip the goal to
    /// BudgetLimited). The round driver calls this once per settled round.
    pub(crate) fn account_round(
        &self,
        round: u64,
        revision: u64,
        goal_id: String,
        tokens_delta: u64,
    ) -> Result<ThreadGoal> {
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Round {
                goal_id,
                revision,
                round,
                turn_id: String::new(),
                tokens_delta,
                admitted_at: chrono::Utc::now().timestamp(),
            },
        };
        self.append_event(&event)?;
        let goal = self
            .snapshot()
            .ok_or_else(|| anyhow::anyhow!("goal lost after round accounting"))?;
        // A round that exhausts the budget stops continuation: the durable
        // phase is terminal, so the armed flag must not outlive it.
        if goal.status != GoalStatus::Active {
            self.armed.store(false, Ordering::Relaxed);
        }
        self.emit(Some(goal.clone()));
        Ok(goal)
    }

    // Facade-side (user operation) entry points. The model tools use the
    // private `create` / `set_status` with `GoalActor::Model`; user operations
    // emit `GoalChanged` on the facade rather than the notice channel (the
    // bridge may predate the engine).

    pub fn create_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let goal = self.create(objective, token_budget, max_rounds, actor)?;
        self.emit(Some(goal.clone()));
        Ok(goal)
    }

    pub fn edit_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let goal = self.edit(objective, token_budget, max_rounds, actor)?;
        self.emit(Some(goal.clone()));
        Ok(goal)
    }

    pub fn replace_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let goal = self.replace(objective, token_budget, max_rounds, actor)?;
        self.emit(Some(goal.clone()));
        Ok(goal)
    }

    pub fn set_goal_status(
        &self,
        status: GoalStatus,
        reason: Option<GoalBlockReason>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        let goal = self.set_status(status, reason, actor)?;
        self.emit(Some(goal.clone()));
        Ok(goal)
    }

    pub fn clear_goal(&self, actor: GoalActor) -> Result<()> {
        self.clear(actor)
    }

    /// Model-side status report: Complete keeps a durable complete snapshot
    /// (the user clears it); Blocked persists the blocked state for the user
    /// to resume or replace. The closing wrapup is injected under goal-round
    /// authority so the model addresses the user before the run ends.
    fn model_update(&self, status: GoalStatus, reason: Option<String>) -> Result<String> {
        match status {
            GoalStatus::Complete => {
                let goal = self.set_status(GoalStatus::Complete, None, GoalActor::Model)?;
                self.emit(Some(goal.clone()));
                let text = if self.goal_round_active.load(Ordering::Relaxed) {
                    render_goal_complete_wrapup(&goal.objective)
                } else {
                    self.snapshot_json()
                };
                Ok(text)
            }
            GoalStatus::Blocked => {
                let current = self
                    .fold
                    .lock()
                    .unwrap()
                    .state
                    .current
                    .clone()
                    .ok_or_else(|| anyhow::anyhow!("thread has no Goal"))?;
                if current.rounds_started < BLOCKED_MIN_GOAL_ROUNDS {
                    bail!(
                        "blocked requires at least {BLOCKED_MIN_GOAL_ROUNDS} goal rounds; \
                         current round is {}",
                        current.rounds_started
                    );
                }
                let message = reason.unwrap_or_default();
                let goal = self.set_status(
                    GoalStatus::Blocked,
                    Some(GoalBlockReason {
                        code: "model-reported".into(),
                        message: message.clone(),
                    }),
                    GoalActor::Model,
                )?;
                self.emit(Some(goal.clone()));
                let text = if self.goal_round_active.load(Ordering::Relaxed) {
                    render_goal_blocked_wrapup(&goal.objective, &message)
                } else {
                    self.snapshot_json()
                };
                Ok(text)
            }
            other => bail!("UpdateGoal cannot report {other:?}"),
        }
    }
}

// ─── inputs ─────────────────────────────────────────────────────────────────

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EmptyInput {}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct CreateGoalInput {
    /// Concrete objective explicitly requested by the user or system/developer instructions.
    objective: String,
    /// Positive token budget. Omit unless the user explicitly requested one.
    #[serde(default)]
    token_budget: Option<u64>,
    /// Positive round cap for automatic continuation. Omitted = unbounded.
    #[serde(default)]
    max_rounds: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum ModelGoalStatus {
    Complete,
    Blocked,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateGoalInput {
    status: ModelGoalStatus,
    #[serde(default)]
    reason: Option<String>,
}

fn schema<T: JsonSchema>() -> serde_json::Value {
    let mut value = serde_json::to_value(schemars::schema_for!(T)).expect("schema serialization");
    if let Some(obj) = value.as_object_mut() {
        obj.remove("$schema");
        obj.remove("$defs");
    }
    value
}

// ─── tools ──────────────────────────────────────────────────────────────────

impl crate::goal::GoalCapability for GoalBridge {
    fn seed_from_journal(&self, goal: Option<serde_json::Value>) {
        self.seed_from_journal(goal)
    }
    fn set_sender(&self, tx: mpsc::UnboundedSender<BackendNotice>) {
        self.set_sender(tx)
    }
    fn snapshot(&self) -> Option<ThreadGoal> {
        self.snapshot()
    }
    fn snapshot_json(&self) -> String {
        self.snapshot_json()
    }
    fn emit(&self, goal: Option<ThreadGoal>) {
        self.emit(goal)
    }
    fn armed(&self) -> bool {
        self.armed()
    }
    fn disarm(&self) {
        self.disarm()
    }
    fn mark_goal_round_active(&self, active: bool) {
        self.mark_goal_round_active(active)
    }
    fn goal_round_active(&self) -> bool {
        self.goal_round_active()
    }
    fn create_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.create_goal(objective, token_budget, max_rounds, actor)
    }
    fn edit_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.edit_goal(objective, token_budget, max_rounds, actor)
    }
    fn replace_goal(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.replace_goal(objective, token_budget, max_rounds, actor)
    }
    fn set_goal_status(
        &self,
        status: GoalStatus,
        reason: Option<GoalBlockReason>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.set_goal_status(status, reason, actor)
    }
    fn clear_goal(&self, actor: GoalActor) -> Result<()> {
        self.clear_goal(actor)
    }
    fn set_status(
        &self,
        status: GoalStatus,
        reason: Option<GoalBlockReason>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.set_status(status, reason, actor)
    }
    fn model_update(&self, status: GoalStatus, reason: Option<String>) -> Result<String> {
        self.model_update(status, reason)
    }
    fn create(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.create(objective, token_budget, max_rounds, actor)
    }
    fn edit(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.edit(objective, token_budget, max_rounds, actor)
    }
    fn replace(
        &self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: GoalActor,
    ) -> Result<ThreadGoal> {
        self.replace(objective, token_budget, max_rounds, actor)
    }
    fn account_round(
        &self,
        round: u64,
        revision: u64,
        goal_id: String,
        tokens_delta: u64,
    ) -> Result<ThreadGoal> {
        self.account_round(round, revision, goal_id, tokens_delta)
    }
}

pub struct GetGoalTool {
    bridge: Arc<dyn GoalCapability>,
}

pub struct CreateGoalTool {
    bridge: Arc<dyn GoalCapability>,
}

pub struct UpdateGoalTool {
    bridge: Arc<dyn GoalCapability>,
}

impl GetGoalTool {
    pub fn new(bridge: Arc<dyn GoalCapability>) -> Self {
        Self { bridge }
    }
}
impl CreateGoalTool {
    pub fn new(bridge: Arc<dyn GoalCapability>) -> Self {
        Self { bridge }
    }
}
impl UpdateGoalTool {
    pub fn new(bridge: Arc<dyn GoalCapability>) -> Self {
        Self { bridge }
    }
}

#[async_trait::async_trait]
impl AgentTool for GetGoalTool {
    fn name(&self) -> &str {
        crate::tools::GET_GOAL
    }
    fn description(&self) -> &str {
        "Return the current main-thread Goal snapshot, including status, objective, accounting, budget, rounds, and remaining tokens."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        schema::<EmptyInput>()
    }
    // Grouped with the mutating Goal tools; Default's registered tool list
    // remains stable across every Goal state.
    fn is_read_only(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: CancellationToken,
        _ctx: &dyn ToolContext,
    ) -> Result<AgentToolResult, ToolError> {
        Ok(AgentToolResult::text(self.bridge.snapshot_json()))
    }
}

#[async_trait::async_trait]
impl AgentTool for CreateGoalTool {
    fn name(&self) -> &str {
        crate::tools::CREATE_GOAL
    }
    fn description(&self) -> &str {
        "Create the persistent Goal only when the user or system/developer instructions explicitly request autonomous Goal work. Do not infer a Goal from an ordinary task. Omit token_budget unless explicitly requested. max_rounds caps the number of automatic continuation rounds; omit for unbounded. Fails while an unfinished Goal exists."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        schema::<CreateGoalInput>()
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _ctx: &dyn ToolContext,
    ) -> Result<AgentToolResult, ToolError> {
        let input: CreateGoalInput = serde_json::from_value(params)
            .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        self.bridge
            .create(
                input.objective,
                input.token_budget,
                input.max_rounds,
                GoalActor::Model,
            )
            .map_err(|e| ToolError::ExecutionFailed(format!("{e:#}")))?;
        self.bridge.emit(self.bridge.snapshot());
        Ok(AgentToolResult::text(self.bridge.snapshot_json()))
    }
}

#[async_trait::async_trait]
impl AgentTool for UpdateGoalTool {
    fn name(&self) -> &str {
        crate::tools::UPDATE_GOAL
    }
    fn description(&self) -> &str {
        "Report the current Goal as complete or genuinely blocked. Before complete, verify every part of the objective against current tool results and repository state. Use blocked only after the same blocking condition persists for at least three Goal rounds and progress requires user input or external state. This tool cannot pause, resume, replace, clear, or budget-limit a Goal."
    }
    fn parameters_schema(&self) -> serde_json::Value {
        schema::<UpdateGoalInput>()
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        params: serde_json::Value,
        _signal: CancellationToken,
        _ctx: &dyn ToolContext,
    ) -> Result<AgentToolResult, ToolError> {
        let input: UpdateGoalInput = serde_json::from_value(params)
            .map_err(|e| ToolError::InvalidArguments(e.to_string()))?;
        let status = match input.status {
            ModelGoalStatus::Complete => GoalStatus::Complete,
            ModelGoalStatus::Blocked => GoalStatus::Blocked,
        };
        self.bridge
            .model_update(status, input.reason)
            .map(AgentToolResult::text)
            .map_err(|e| ToolError::ExecutionFailed(format!("{e:#}")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goal::GoalEventKind;

    /// The journal seed is the restore authority: a snapshot seeds the fold,
    /// the explicit null clears it, a seeded Active goal demotes to
    /// restart-paused (through the mutation path, so the journal sees it), and
    /// `None` leaves a chain that never saw a goal with no goal.
    #[test]
    fn journal_seed_is_the_restore_authority() {
        let (bridge, _rx) = bridge_in(&tempfile::tempdir().unwrap());
        // None: the chain never saw a goal — no goal.
        bridge.seed_from_journal(None);
        assert!(bridge.snapshot().is_none());
        // A journal snapshot seeds the fold wholesale.
        let mut seeded = ThreadGoal::new("t1".into(), "journal goal".into(), None, None).unwrap();
        seeded.status = GoalStatus::Active;
        bridge.seed_from_journal(Some(serde_json::to_value(&seeded).unwrap()));
        let snap = bridge.snapshot().unwrap();
        assert_eq!(snap.objective, "journal goal");
        // The seeded Active goal demoted (activation is never inherited).
        assert_eq!(snap.status, GoalStatus::Paused);
        // The explicit null clears.
        bridge.seed_from_journal(Some(serde_json::Value::Null));
        assert!(bridge.snapshot().is_none());
    }

    /// Every goal event batch routes a `goal` journal row — the FULL folded
    /// state as the payload (last-entry-wins authority), dispatched through the
    /// store's decision-row router (here: a live engine route). The clear batch
    /// routes the explicit null snapshot.
    #[tokio::test]
    async fn goal_batches_route_journal_snapshot_rows() {
        // A STANDALONE store (no process global): the agent suite runs its
        // store tests in parallel, and a global-based route would race the
        // cross-test TEST_OVERRIDE churn.
        let store = crate::thread_store::standalone_for_test();
        let thread_id = format!("goal-route-{}", uuid::Uuid::new_v4());
        let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel();
        crate::engine::register_engine_route(&thread_id, &cmd_tx);
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
        let bridge = GoalBridge::new(thread_id.clone(), Some(store));
        bridge.set_sender(notice_tx);

        bridge
            .create_goal("ship the release".into(), None, None, GoalActor::User)
            .expect("create routes");
        let row = tokio::time::timeout(std::time::Duration::from_secs(5), cmd_rx.recv())
            .await
            .expect("the create batch must route a journal row")
            .expect("the route channel stays open");
        match row {
            crate::engine::SessionCmd::AppendJournal { kind, payload } => {
                assert_eq!(kind, "goal");
                assert_eq!(
                    payload["goal"]["objective"].as_str(),
                    Some("ship the release"),
                    "the row carries the FULL folded state: {payload}"
                );
            }
            _ => panic!("expected the goal AppendJournal row, got a different command"),
        }

        bridge.clear_goal(GoalActor::User).expect("clear routes");
        let row = tokio::time::timeout(std::time::Duration::from_secs(5), cmd_rx.recv())
            .await
            .expect("the clear batch must route a journal row")
            .expect("the route channel stays open");
        match row {
            crate::engine::SessionCmd::AppendJournal { kind, payload } => {
                assert_eq!(kind, "goal");
                assert!(
                    payload["goal"].is_null(),
                    "the clear rides the explicit null snapshot: {payload}"
                );
            }
            _ => panic!("expected the goal AppendJournal row, got a different command"),
        }
    }

    /// A bridge with a live notice channel that folds in memory only (no
    /// journal route); `_dir` is kept so the call sites stay put.
    fn bridge_in(
        _dir: &tempfile::TempDir,
    ) -> (
        Arc<dyn GoalCapability>,
        mpsc::UnboundedReceiver<BackendNotice>,
    ) {
        let (tx, rx) = mpsc::unbounded_channel();
        let bridge = GoalBridge::new("t1".into(), None);
        bridge.set_sender(tx);
        (Arc::new(bridge), rx)
    }

    #[test]
    fn create_edit_snapshot_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("ship it".into(), Some(1_000), Some(5), GoalActor::Model)
            .unwrap();
        assert_eq!(goal.rounds_started, 0);
        assert_eq!(goal.revision, 1);
        assert!(bridge.armed());

        let edited = bridge
            .edit_goal("ship it better".into(), Some(2_000), None, GoalActor::User)
            .unwrap();
        assert_eq!(edited.revision, 2);
        assert_eq!(edited.max_rounds, None);
        assert!(bridge.snapshot_json().contains("rounds_started"));
    }

    #[test]
    fn create_while_unfinished_fails() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        bridge
            .create_goal("first".into(), None, None, GoalActor::Model)
            .unwrap();
        let err = bridge
            .create_goal("second".into(), None, None, GoalActor::Model)
            .unwrap_err();
        assert!(err.to_string().contains("unfinished Goal"));
    }

    #[test]
    fn account_round_advances_and_blocks_on_cap() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("objective".into(), None, Some(2), GoalActor::User)
            .unwrap();
        let id = goal.goal_id.clone();
        let rev = goal.revision;
        let after = bridge.account_round(1, rev, id.clone(), 10).unwrap();
        assert_eq!(after.rounds_started, 1);
        assert_eq!(after.tokens_used, 10);
        assert_eq!(after.status, GoalStatus::Active);
        // Round 2 admitted; round 3 would overflow the cap and fail the fold.
        let after2 = bridge.account_round(2, rev, id.clone(), 5).unwrap();
        assert_eq!(after2.rounds_started, 2);
        assert!(bridge.account_round(3, rev, id.clone(), 0).is_err());
    }

    #[test]
    fn account_round_flips_budget_limited() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("objective".into(), Some(10), None, GoalActor::User)
            .unwrap();
        let after = bridge
            .account_round(1, goal.revision, goal.goal_id.clone(), 12)
            .unwrap();
        assert_eq!(after.status, GoalStatus::BudgetLimited);
        assert_eq!(
            after.blocked_reason.as_ref().unwrap().code,
            "budget-limited"
        );
        assert!(!bridge.armed());
    }

    #[test]
    fn round_limit_auto_block_via_status() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("objective".into(), None, Some(1), GoalActor::User)
            .unwrap();
        bridge
            .account_round(1, goal.revision, goal.goal_id.clone(), 0)
            .unwrap();
        // The driver blocks when rounds_started reaches the cap; this is the
        // bridge half of that decision.
        let blocked = bridge
            .set_goal_status(
                GoalStatus::Blocked,
                Some(GoalBlockReason {
                    code: "round-limit".into(),
                    message: "limit".into(),
                }),
                GoalActor::System,
            )
            .unwrap();
        assert_eq!(blocked.status, GoalStatus::Blocked);
        assert!(!bridge.armed());
    }

    #[test]
    fn model_blocked_requires_three_rounds() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        // Fewer than 3 rounds: blocked is rejected.
        let err = bridge
            .model_update(GoalStatus::Blocked, Some("stuck".into()))
            .unwrap_err();
        assert!(err.to_string().contains("at least 3 goal rounds"));

        // Three admitted rounds: blocked succeeds with code model-reported.
        for round in 1..=3 {
            bridge
                .account_round(round, goal.revision, goal.goal_id.clone(), 0)
                .unwrap();
        }
        let text = bridge
            .model_update(GoalStatus::Blocked, Some("stuck".into()))
            .unwrap();
        assert!(text.contains("model_reported") || text.contains("goal"));
        let current = bridge.snapshot().unwrap();
        assert_eq!(current.status, GoalStatus::Blocked);
        assert_eq!(
            current.blocked_reason.as_ref().unwrap().code,
            "model-reported"
        );
    }

    #[test]
    fn model_complete_keeps_durable_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        let text = bridge.model_update(GoalStatus::Complete, None).unwrap();
        assert!(text.contains("goal"));
        let current = bridge.snapshot().unwrap();
        assert_eq!(current.status, GoalStatus::Complete);
        assert!(!bridge.armed());
    }

    #[test]
    fn replace_tombstones_then_creates() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, rx) = bridge_in(&dir);
        let original = bridge
            .create_goal("v1".into(), None, None, GoalActor::User)
            .unwrap();
        let replacement = bridge
            .replace_goal("v2".into(), Some(1_000), Some(4), GoalActor::User)
            .unwrap();
        assert_ne!(replacement.goal_id, original.goal_id);
        assert_eq!(replacement.revision, 1);
        assert!(bridge.armed());
        // The replace batch (tombstone + create) applies as one fold
        // transaction; the emit happens once at the facade entry point (the
        // internal append_events does not emit). The journal snapshot route's
        // shape is pinned by goal_batches_route_journal_snapshot_rows.
        drop(rx);
    }

    #[test]
    fn clear_removes_snapshot_and_disarms() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        bridge.clear_goal(GoalActor::User).unwrap();
        assert!(bridge.snapshot().is_none());
        assert!(!bridge.armed());
        // Clearing again is an idempotent no-op.
        bridge.clear_goal(GoalActor::User).unwrap();
    }

    #[test]
    fn status_transition_guards() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        bridge
            .set_goal_status(
                GoalStatus::Paused,
                Some(GoalBlockReason {
                    code: "user-paused".into(),
                    message: "paused by user".into(),
                }),
                GoalActor::User,
            )
            .unwrap();
        assert!(!bridge.armed());
        bridge
            .set_goal_status(GoalStatus::Active, None, GoalActor::User)
            .unwrap();
        assert!(bridge.armed());
        bridge
            .set_goal_status(GoalStatus::Complete, None, GoalActor::User)
            .unwrap();
        assert!(
            bridge
                .set_goal_status(GoalStatus::Active, None, GoalActor::User)
                .is_err()
        );
    }

    #[test]
    /// Restart-paused demotion (activation is never inherited): the restore
    /// seed arrives through the journal (`seed_from_journal`).
    fn restore_seed_pauses_active_goal_and_stays_disarmed() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        let goal = bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        assert!(bridge.armed());
        assert_eq!(goal.status, GoalStatus::Active);
        // A restart: a fresh bridge seeded with the chain's Active goal.
        let (restored, _rx2) = bridge_in(&dir);
        restored.seed_from_journal(Some(serde_json::to_value(&goal).unwrap()));
        let seeded = restored.snapshot().unwrap();
        assert_eq!(seeded.status, GoalStatus::Paused);
        assert_eq!(
            seeded.blocked_reason.as_ref().unwrap().code,
            "restart-paused"
        );
        assert!(!restored.armed());
    }

    #[test]
    fn edit_preserves_armed_authority() {
        let dir = tempfile::tempdir().unwrap();
        let (bridge, _rx) = bridge_in(&dir);
        bridge
            .create_goal("objective".into(), None, None, GoalActor::User)
            .unwrap();
        assert!(bridge.armed());
        bridge
            .edit_goal("new objective".into(), Some(50), Some(3), GoalActor::User)
            .unwrap();
        assert!(bridge.armed());
    }

    #[test]
    fn round_event_kind_serialization_is_stable() {
        let goal = ThreadGoal::new("t".into(), "x".into(), None, None).unwrap();
        let event = GoalEvent {
            version: GOAL_EVENT_VERSION,
            kind: GoalEventKind::Created {
                actor: GoalActor::User,
                goal: goal.clone(),
                created_at: goal.created_at,
            },
        };
        let json = serde_json::to_string(&event).unwrap();
        assert!(json.contains("\"event\":\"created\""));
        let back: GoalEvent = serde_json::from_str(&json).unwrap();
        assert_eq!(back.event_type(), "goal_created");
    }
}
