//! The `Thread` facade — the UI-facing conversation type.
//!
//! A gpui-free thread owned behind a `ThreadHandle` (`Arc<ThreadCore>`): the
//! state lives in a lock, and run events from the tokio actor around a
//! harness `AgentSession` (via the `ThreadEngine` contract) flow back through a
//! channel, are adapted into `ThreadEvent`s (see `engine::adapt`), and
//! broadcast to the handle's subscribers. History is exposed as a display
//! sequence (messages interleaved with persisted UI annotation cards) so the
//! rebuild path (`ConversationState::rebuild_from_display`) replays it in
//! order.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::background_task::TaskSnapshot;
use crate::db::{HistoryEntry, UiNoteRecord};
use crate::goal::{GoalCapability, ThreadGoal};
#[cfg(feature = "goal")]
use crate::goal_tools::GoalBridge;
use crate::language_model::{MessageContent, ReasoningEffort, Role, StopReason, TokenUsage};
use crate::message::{Message, MessageUiMetadata};
use crate::thread_engine::{BackendNotice, ReadyInfo, SpawnedEngine, ThreadEngine};
use manox_harness::types::Model as HarnessModel;

/// Stable `Thread` id used for persistence.
#[derive(Debug, Clone, Default)]
pub struct ThreadId(pub String);

/// Tool call status.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ToolCallStatus {
    PendingApproval,
    Running,
    Success,
    Continued,
    Error,
    Denied,
    Cancelled,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SideCallMetric {
    pub purpose: String,
    pub model: String,
    pub calls: u64,
    pub token_usage: TokenUsage,
    pub latency_ms: u64,
}

/// Access policy for confined bash and the fs write fence (the per-call
/// sandbox mode). Defined in the extension layer (`manox_harness::sandbox`) so
/// the bash tool and the host fence share one vocabulary; re-exported here for
/// the host's session/persistence (wire field `access_mode`, kebab values).
pub use manox_harness::sandbox::AccessMode;

/// History-loading state of a thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HistoryPhase {
    /// No history pending (fresh / landing threads); the message list is
    /// final as soon as it exists.
    #[default]
    Ready,
    /// An existing session is being restored. Display-only preview batches
    /// may stream into `messages` while the authoritative restore runs; the
    /// workspace hides the composer and shows a loading indicator.
    Loading,
}

impl HistoryPhase {
    pub fn is_loading(self) -> bool {
        matches!(self, Self::Loading)
    }
}

/// Events emitted by `Thread` to the UI. The harness backend produces the run
/// lifecycle subset; the remaining variants exist so the workspace and
/// conversation list compile against the shared contract and simply never
/// fire.
/// One streamed child-session observation from a running sub-agent (manox harness:
/// bridged from the child's `AgentEvent`s through the Agent tool's progress
/// channel). Text/thinking deltas append to the drill-down transcript; tool
/// start/end render as activity lines; message stops and terminal errors
/// carry the boundary signals the panel mirrors from the main thread.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SubagentChildEvent {
    /// Assistant text delta from the child.
    Text(String),
    /// Assistant thinking delta from the child.
    Thinking(String),
    /// The child started a tool call; `id` is the child session's tool-call
    /// id so observers can pair start/end under parallel child execution.
    ToolStart {
        id: String,
        name: String,
        /// (argument key, truncated value) hint, e.g. `("path", "src/x.rs")`.
        hint: Option<(String, String)>,
    },
    /// The child's tool call finished, with the result text for display.
    ToolEnd {
        id: String,
        name: String,
        is_error: bool,
        output: String,
    },
    /// The child's assistant message finished streaming. Mirrors the main
    /// thread's `Stop` boundary: the panel finalizes the bubble (clearing the
    /// streaming cursor), freezes or keeps the activity segment per the stop
    /// reason, and stamps the message's token usage onto the reply.
    Stop {
        reason: StopReason,
        usage: Option<TokenUsage>,
    },
    /// The child's run surfaced a terminal provider error; the message text
    /// renders as an error card like the main thread's `Error` event.
    Error(String),
    /// The child session's resolved model display name, reported once at
    /// dispatch; the sub-agent panel's turn header shows it.
    Model(String),
}

#[derive(Debug)]
pub enum ThreadEvent {
    /// Assistant text delta.
    AgentText(String),
    /// Assistant thinking delta.
    AgentThinking(String),
    /// Tool call status change.
    ToolCall {
        id: String,
        name: String,
        title: String,
        status: ToolCallStatus,
        input: Option<serde_json::Value>,
    },
    /// Tool execution result (output fed back to the model and shown in the UI).
    ToolResult {
        id: String,
        output: String,
        is_error: bool,
    },
    /// Live output chunk from a streaming tool (e.g. `bash` stdout/stderr).
    ToolOutput {
        id: String,
        chunk: String,
    },
    /// Interactive question round trip: `AskUserQuestion` (and bubbled team
    /// member authorizations) parks here. The workspace renders the question
    /// card and answers through [`Thread::respond_authorization`]. Permission
    /// denials never ride this channel — they return a tool error directly.
    ToolCallAuthorization {
        id: String,
        tool_name: String,
        summary: String,
        input: serde_json::Value,
    },
    /// Access mode changed.
    AccessModeChanged {
        mode: AccessMode,
    },
    /// The sandbox network switch changed (`networkAccess`).
    NetworkAccessChanged {
        access: manox_harness::sandbox::NetworkAccess,
    },
    /// A completion turn started.
    TurnStarted,
    /// A completion turn ended.
    Stop(StopReason),
    /// The completion loop unwound and released the running slot.
    TurnFinished {
        cancelled: bool,
        failed: bool,
        stranded_steer_ids: Vec<String>,
    },
    /// The provider is retrying the HTTP handshake after a transient failure.
    Retry {
        attempt: u32,
        max_attempts: u32,
        delay_secs: u64,
        reason: String,
        detail: Option<String>,
    },
    /// An error during streaming.
    Error(anyhow::Error),
    /// The prefix-stability fingerprint for this turn vs. the previous one.
    PrefixStability {
        stability_pct: u16,
        system_changed: bool,
        tools_changed: bool,
    },
    /// The provider-side prompt cache was lost since the previous turn.
    CacheInvalidation {
        reprocessed_tokens: u64,
    },
    /// Cumulative side-call breakdown.
    SideCallMetricsUpdated(Vec<SideCallMetric>),
    MainCallMetricsUpdated(SideCallMetric),
    /// Cumulative token usage changed.
    TokenUsageUpdated(TokenUsage),
    /// The user switched models mid-conversation.
    ModelChanged {
        from: Option<String>,
        to: String,
    },
    /// Reasoning effort changed.
    ReasoningEffortChanged {
        effort: ReasoningEffort,
    },
    /// Goal mode toggled on/off.
    GoalChanged {
        goal: Option<crate::goal::ThreadGoal>,
    },
    /// The session's working directory moved (a host-driven `SetCwd`; durable
    /// as a `cwd_change`). Tool calls never move it — `cwd` locates one call.
    CwdChanged {
        path: String,
    },
    /// Auto-compaction summarization pass started.
    CompactionStarted {
        tokens_before: u64,
    },
    /// A compaction pass landed. `retained_tail` carries the messages kept
    /// intact across the boundary (from the kernel's `CompactionResult`) so
    /// protocol clients can replace — not append — their transcript with
    /// `summary + tail`.
    Compaction {
        summary: String,
        messages_compacted: usize,
        tokens_before: u64,
        retained_tail: Vec<crate::message::Message>,
    },
    /// The model published/updated its execution task list via `UpdatePlan`;
    /// the context rail renders it as the plan overview.
    PlanUpdated {
        snapshot: crate::plan::PlanSnapshot,
    },
    /// The thread's active opt-in browser tool suites changed; the composer
    /// chips are derived state of this mirror.
    BrowserSuitesChanged {
        suites: Vec<crate::engine::BrowserSuite>,
    },
    /// A peer message was delivered from another team member.
    PeerMessage {
        from: String,
        content: String,
    },
    /// A queued steer follow-up was drained into `messages`.
    SteerInjected {
        message_id: String,
    },
    /// A `user` `message` journal row just landed on the client's fold —
    /// `message_id` is that row's entry id. Synthesized by the CLIENT fold
    /// at row-arrival time so an injected steer card retires the instant
    /// its durable row appears (before the turn settles); the SERVER never
    /// emits it. Shared vocabulary only: `translate` skips it, and it joins
    /// no journal payload.
    UserRowLanded {
        message_id: String,
    },
    /// A background task's state changed.
    BackgroundTaskUpdated {
        snapshot: TaskSnapshot,
    },
    /// The display-only history preview streamed another batch; the
    /// workspace appends the newly available messages to the conversation.
    ///
    /// parity: the backend emits this from `BackendNotice::HistoryProgress` —
    /// keep the two variants in sync when either side changes.
    HistoryProgress,
    /// The harness backend restored an existing session and the authoritative
    /// history is ready. The workspace rebuilds the conversation view.
    HistoryRestored,
    /// The persisted display title changed (rename route or an external
    /// TUI writer); the facade
    /// mirrors it so every title surface re-derives from the same source.
    TitleChanged {
        title: String,
    },
}

/// The harness-backed thread facade.
pub struct Thread {
    pub id: ThreadId,
    cwd: PathBuf,
    /// Extra granted working directories (multi-root); seeded into the
    /// engine's granted-root set at spawn (multi-working-dirs).
    extra_working_dirs: Vec<PathBuf>,
    /// The session's per-subprocess env (#1032); re-armed on every lazy
    /// engine respawn so a dead engine's replacement keeps the intent.
    tool_env: crate::sandbox::ToolEnv,
    project: Option<PathBuf>,
    model: Option<HarnessModel>,
    access_mode: AccessMode,
    /// The session's sandbox network switch. Memory-only by design (no
    /// object row, no sidecar field): a restored session starts closed
    /// again, and the AHP config write is the only thing that opens it.
    network_access: manox_harness::sandbox::NetworkAccess,
    messages: Vec<Message>,
    reasoning_effort: ReasoningEffort,
    pinned: bool,
    archived: bool,
    running: bool,
    restored: bool,
    display: Vec<HistoryEntry>,
    request_usage: HashMap<String, TokenUsage>,
    /// Text of user messages inserted since the last run, drained by
    /// `run_turn` into one prompt.
    pending_prompts: Vec<String>,
    /// The client RPC id pinned onto THIS turn's first user message (echo
    /// retirement, §F.2): set by the host right before `run_turn`, consumed
    /// by it. One turn carries one origin — a queued batch merges into a
    /// single turn, so the last non-None origin wins (documented; receipts
    /// keep per-call correlation).
    pending_turn_origin: Option<String>,
    /// K5: the journal entry id persisted at Submit acceptance
    /// (`ThreadEngine::persist_user_submission`) for the turn's user
    /// message. Set by the host right before `run_turn` (a direct submit —
    /// one Submit, one prompt, one entry); consumed by `run_turn`, which
    /// hands it to the engine so the persistence middleware records the
    /// accepted entry instead of appending a duplicate. A merged queued
    /// batch carries no accepted entry — the engine persists the merged
    /// prompt at drain instead.
    pending_turn_accepted_entry: Option<String>,
    /// The entry-level authorship of THIS turn's first user message, set by
    /// the insert that produced it and consumed by `run_turn`: the engine
    /// pins it on the session so the journal row — and with it every fold of
    /// that row — carries the author. `None` = the human typed the message.
    pending_turn_ui: Option<manox_harness::session::UserEntryUi>,
    /// Image blocks attached to the pending prompts, drained by `run_turn`
    /// onto the engine (kernel `ContentBlock::Image`).
    pending_images: Vec<manox_harness::types::ContentBlock>,
    /// Steer message ids handed to the engine this run, awaiting settlement.
    pending_steers: VecDeque<String>,
    /// UI metadata of the most recently inserted user turn, re-attached to
    /// the authoritative history's last user message after each refresh.
    last_user_ui: Option<MessageUiMetadata>,
    /// The harness backend, materialized lazily for landing threads (see
    /// `Thread::landing` / `ensure_engine`).
    engine: Option<Arc<dyn ThreadEngine>>,
    /// History-loading state (see `HistoryPhase`).
    history_phase: HistoryPhase,
    /// Whether the user explicitly set the access mode on a landing
    /// thread; the mode is then not overwritten by the session sidecar's
    /// default when the engine materializes.
    access_mode_explicitly_set: bool,
    /// Whether the user explicitly set the reasoning effort on a landing
    /// thread; the effort is then not overwritten by the session sidecar's
    /// default when the engine materializes.
    reasoning_effort_explicitly_set: bool,
    /// Whether the user picked this thread's model. A pick outranks the
    /// `Ready` projection, which snapshots the model while the engine is still
    /// assembling: a switch chosen inside that window is only queued to the
    /// actor, so the projection cannot know about it.
    model_explicitly_set: bool,
    /// The configuration version this thread last applied. The request
    /// boundary reads it from the conversation's config source and skips the
    /// snapshot when nothing was written; a thread is built holding the picks
    /// its row already carries, so the build's values are current from the
    /// first boundary on and a reopened conversation replays no notices.
    applied_config_version: i64,
    /// Opt-in browser tool suites the user activated; the composer chips
    /// derive from this mirror. Replayed to the engine when a landing thread
    /// materializes it, so a pre-engine toggle is never dropped.
    browser_suites: Vec<crate::engine::BrowserSuite>,
    /// Whether a suite was toggled since construction; until then the
    /// `Ready` projection seeds the mirror (same pattern as
    /// `access_mode_explicitly_set`).
    browser_suites_explicitly_set: bool,
    /// Last `UpdatePlan` snapshot mirrored from the engine: the rail's
    /// rebuild-after-compaction fallback (the transcript's plan tool calls
    /// are summarized away, but this survives via the session sidecar).
    persisted_plan: Option<crate::plan::PlanSnapshot>,
    /// Display title persisted in the session sidecar (mechanical initial
    /// or Title-agent result). `display_title` prefers it over the live
    /// first-message derivation, which compaction would rewrite.
    title: Option<String>,
    /// Member label for team routing: `lead` for the main thread, the
    /// member name for team workers.
    label: String,

    /// Shared goal state with the engine's goal tools; `None` only when the
    /// threads db is unavailable (goal features degrade off).
    goal_bridge: Option<Arc<dyn GoalCapability>>,
    cwd_path: Option<String>,
    /// Events buffered by cx-free mutations, drained and broadcast to the
    /// handle's subscribers after each operation (replaces `cx.emit`).
    pending_events: Vec<ThreadEvent>,
    /// Engine notice channel parked by `ensure_engine` (lazy engine). `open`
    /// drains its engine directly at construction (no outer `with_mut` to
    /// borrow); `ensure_engine` runs inside a `with_mut`, so it parks the
    /// receiver here and that enclosing call spawns the pump.
    pending_engine_events: Option<tokio::sync::mpsc::UnboundedReceiver<BackendNotice>>,
    /// Which engine's notices the facade is listening to. Bumped whenever a
    /// different engine takes over, so a pump started for the previous one
    /// stops dispatching: its late notices describe a session nobody is
    /// looking at any more, and a discarded run's `Settled` must not end the
    /// run that replaced it.
    engine_generation: u64,
}

/// A live-thread registry seam: the kernel looks up / registers live threads
/// for team/bus routing through this, never touching the gpui thread_store
/// global directly. The gpui layer wires an impl backed by the thread store.
///
/// **Retention contract** — the registry stores only a **weak** reference per
/// registered thread (`Arc::downgrade`), so registering never by itself keeps
/// a thread alive. [`Self::lookup`] upgrades the weak reference (`None` once
/// the thread is dropped); [`Self::refresh`] prunes stale entries;
/// [`Self::unregister`] removes an entry explicitly (dismiss). The **strong**
/// reference that keeps a thread alive is owned by the live-thread holder —
/// the AgentServer, transitionally the gpui workspace — mirroring the original
/// `downgrade()` + `refresh`-pruning GC. A spawned team member therefore stays
/// alive exactly as long as its owner holds it, and is reclaimed once dropped.
pub trait ThreadRegistry: Send + Sync {
    /// Index `handle` under `id`, storing only a weak reference. The caller
    /// retains strong ownership; the registry never keeps the thread alive.
    fn register(&self, id: &str, handle: &ThreadHandle);
    /// Upgrade the weak reference for `id`; `None` if absent or dropped.
    fn lookup(&self, id: &str) -> Option<ThreadHandle>;
    /// Prune entries whose thread has been dropped.
    fn refresh(&self);
    /// Drop the entry for `id` (thread dismissed or finished).
    fn unregister(&self, id: &str);
}

static THREAD_REGISTRY: std::sync::OnceLock<Arc<dyn ThreadRegistry>> = std::sync::OnceLock::new();

/// Register the process-wide live-thread registry (App startup). First wins.
pub fn set_thread_registry(registry: Arc<dyn ThreadRegistry>) {
    if THREAD_REGISTRY.set(registry).is_err() {
        tracing::warn!("thread registry already registered; ignoring re-registration");
    }
}

/// The registered live-thread registry, or `None` in headless contexts.
pub fn thread_registry() -> Option<&'static Arc<dyn ThreadRegistry>> {
    THREAD_REGISTRY.get()
}

/// The gpui-free handle to a thread. Cheap to clone (`Arc`); state lives
/// behind a lock and events broadcast to channel subscribers. This is the
/// kernel-side unit the AgentServer and (transitionally) the frontends hold.
#[derive(Clone)]
pub struct ThreadHandle(Arc<ThreadCore>);

pub struct ThreadCore {
    /// Read-mostly state: the UI reads 25+ fields per render while the engine
    /// pump writes during a turn, so reads share the `RwLock` and only
    /// mutations take the exclusive write lock.
    state: parking_lot::RwLock<Thread>,
    /// Event subscribers. Carries `Arc<ThreadEvent>` — a transitional shell
    /// because `ThreadEvent::Error(anyhow::Error)` (and, until it becomes a
    /// `ThreadId`, `SubagentStarted.child`) are not `Clone`; once those land
    /// the event can derive `Clone` and this `Arc` comes off.
    subscribers: parking_lot::Mutex<Vec<async_channel::Sender<Arc<ThreadEvent>>>>,
    /// Fires once the engine actor's journal-first restore has LANDED — the
    /// point the replayed parks are back on the gates. Default: already
    /// ready (a facade with no engine has no restore to await). The settle
    /// path awaits this so a verdict issued during the restore window can
    /// never hit an empty gate.
    restore_ready: std::sync::Mutex<tokio::sync::watch::Receiver<bool>>,
}

impl ThreadHandle {
    /// Wrap a freshly built [`Thread`].
    pub fn new(thread: Thread) -> Self {
        Self(Arc::new(ThreadCore {
            state: parking_lot::RwLock::new(thread),
            subscribers: parking_lot::Mutex::new(Vec::new()),
            // A facade built directly carries no engine restore to await;
            // the engine-backed constructor swaps this via
            // [`ThreadHandle::set_restore_ready`].
            restore_ready: std::sync::Mutex::new(tokio::sync::watch::channel(true).1),
        }))
    }

    /// Swap in the engine actor's restore-completion watch. Engine-backed
    /// facades only: the watch fires when the journal-first restore (and
    /// its re-park) has landed.
    pub(crate) fn set_restore_ready(&self, rx: tokio::sync::watch::Receiver<bool>) {
        *self.0.restore_ready.lock().unwrap() = rx;
    }

    /// A cloneable watch handle for awaiters: `true` once the actor's
    /// restore — and the re-park riding its tail — has landed.
    pub fn restore_ready(&self) -> tokio::sync::watch::Receiver<bool> {
        self.0.restore_ready.lock().unwrap().clone()
    }

    /// Downgrade to a weak reference for the live-thread registry index. The
    /// registry never by itself keeps the thread alive; the strong reference
    /// sits with the live-thread holder.
    pub fn downgrade(&self) -> std::sync::Weak<ThreadCore> {
        Arc::downgrade(&self.0)
    }

    /// Re-upgrade a weak reference, if the thread is still alive.
    pub fn upgrade(weak: &std::sync::Weak<ThreadCore>) -> Option<Self> {
        weak.upgrade().map(Self)
    }

    /// Subscribe to this thread's event stream.
    pub fn subscribe(&self) -> async_channel::Receiver<Arc<ThreadEvent>> {
        let (tx, rx) = async_channel::unbounded();
        self.0.subscribers.lock().push(tx);
        rx
    }

    /// Shared-read the state.
    pub fn read<R>(&self, f: impl FnOnce(&Thread) -> R) -> R {
        let state = self.0.state.read();
        f(&state)
    }

    /// Mutate under the write lock, then broadcast the buffered events.
    /// Three-phase: lock -> mutate (collecting `pending_events`) -> unlock ->
    /// emit. The closure must never await.
    pub fn with_mut<R>(&self, f: impl FnOnce(&mut Thread) -> R) -> R {
        let (r, events, engine_events, generation) = {
            let mut state = self.0.state.write();
            let r = f(&mut state);
            let events = std::mem::take(&mut state.pending_events);
            let engine_events = state.pending_engine_events.take();
            (r, events, engine_events, state.engine_generation)
        };
        if let Some(rx) = engine_events {
            drain_engine_notices(self.clone(), rx, generation);
        }
        self.broadcast(events);
        r
    }

    fn broadcast(&self, events: Vec<ThreadEvent>) {
        if events.is_empty() {
            return;
        }
        let mut subs = self.0.subscribers.lock();
        // Drop subscribers whose receiver is gone (view unmount); otherwise
        // the list grows without bound on a long-lived thread.
        subs.retain(|tx| !tx.is_closed());
        if subs.is_empty() {
            return;
        }
        for ev in events {
            let ev = Arc::new(ev);
            for tx in subs.iter() {
                let _ = tx.try_send(ev.clone());
            }
        }
    }
}

impl ThreadHandle {
    /// Handle one backend notice. State-mutating arms run under `with_mut` so
    /// the events they buffer broadcast at the call's exit — this closes the
    /// pump→notice→`pending_events`→broadcast chain. Bus / browser /
    /// session-list arms are handled at handle level (registry / capability),
    /// never under the state lock.
    pub fn handle_notice(&self, notice: BackendNotice) {
        match notice {
            BackendNotice::BusRequest { op, responder } => {
                self.handle_bus_request(op, responder);
            }
            BackendNotice::BrowserRequest { op, responder } => {
                self.handle_browser_request(op, responder);
            }
            BackendNotice::ClipboardRequest { responder } => {
                self.handle_clipboard_request(responder);
            }
            BackendNotice::OpenExternalRequest { url, responder } => {
                self.handle_open_external_request(url, responder);
            }
            BackendNotice::SessionListDirty => {
                if let Some(reg) = thread_registry() {
                    reg.refresh();
                }
                // The registry answers id→thread lookups; the SIDEBAR list
                // is thread_store's scanned rows, and a materialized session
                // joins it only once a scan publishes the row (the
                // SummariesUpdated broadcast rides the same pass). Without
                // this ask, a running conversation stayed invisible until an
                // unrelated sidecar write happened to request a scan — the
                // turn-final title stamp — not when its journal landed. The
                // ask is narrowed to the unknown-row case: the notice fires
                // on every user message, and a store whose scan already
                // carries this thread's row needs no re-walk (its broadcast
                // would ripple to every client).
                if let Some(store) = crate::thread_store::try_global() {
                    let known = self.read(|t| store.read(|s| s.summary_by_id(&t.id.0).is_some()));
                    if !known {
                        store.refresh();
                    }
                }
            }
            other => self.with_mut(|t| t.handle_notice_inner(other)),
        }
    }

    /// Steer-bus member ops: spawn / inject / abort team member threads through
    /// the live-thread registry (never the gpui thread_store global).
    fn handle_bus_request(
        &self,
        op: manox_harness::steer_bus::BusOp,
        responder: Option<async_channel::Sender<Result<String, String>>>,
    ) {
        use manox_harness::steer_bus::BusOp;
        let result: Result<String, String> = match op {
            BusOp::SpawnMember { name, prompt } => {
                let member = self.read(|t| t.new_team_member(name.clone()));
                let mid = member.read(|t| t.id.0.clone());
                if let Some(reg) = thread_registry() {
                    // Weak index only; the AgentServer (live-thread owner) holds
                    // the strong reference that keeps the member alive.
                    reg.register(&mid, &member);
                    reg.refresh();
                }
                let from = self.read(|t| t.self_author());
                let ui = crate::MessageUiMetadata {
                    author: Some(from),
                    ..Default::default()
                };
                member.with_mut(|t| {
                    t.insert_user_message_with_ui_metadata(prompt, Some(ui));
                    t.run_turn();
                });
                // Reap the member once its turn finishes: the registry is the
                // strong holder, so without this the entry (and the thread) leak
                // until the gateway drops.
                if let Some(reg) = thread_registry() {
                    let reg = Arc::clone(reg);
                    let mid2 = mid.clone();
                    let events = member.subscribe();
                    crate::runtime::handle().spawn(async move {
                        while let Ok(event) = events.recv().await {
                            if matches!(&*event, ThreadEvent::TurnFinished { .. }) {
                                reg.unregister(&mid2);
                                break;
                            }
                        }
                    });
                }
                Ok(mid)
            }
            BusOp::InjectMember { thread_id, payload } => {
                let Some(member) = thread_registry().and_then(|r| r.lookup(&thread_id)) else {
                    if let Some(r) = &responder {
                        let _ = r.try_send(Err(format!("member {thread_id} not found")));
                    }
                    return;
                };
                member.with_mut(|t| {
                    t.deliver_peer_messages(vec![crate::team::PeerMessage {
                        from: "captain".into(),
                        content: payload,
                    }]);
                });
                Ok("injected".into())
            }
            BusOp::AbortMember { thread_id } => {
                let Some(member) = thread_registry().and_then(|r| r.lookup(&thread_id)) else {
                    if let Some(r) = &responder {
                        let _ = r.try_send(Err(format!("member {thread_id} not found")));
                    }
                    return;
                };
                member.with_mut(|t| t.cancel());
                Ok("aborted".into())
            }
        };
        if let Some(r) = responder {
            let _ = r.try_send(result);
        }
    }

    /// Browser ops are a frontend capability: hand the op to the registered
    /// provider and relay its reply on the runtime; fail closed when no
    /// provider is registered (headless contexts).
    fn handle_browser_request(
        &self,
        op: crate::thread_engine::BrowserOp,
        responder: async_channel::Sender<Result<crate::thread_engine::BrowserReply, String>>,
    ) {
        let Some(caps) = crate::capability::provider() else {
            let _ = responder.try_send(Err("browser capability not available".to_string()));
            return;
        };
        let session_id = self.read(|t| t.id.0.clone());
        crate::runtime::handle().spawn(async move {
            let result = crate::capability::CURRENT_SESSION
                .scope(Some(session_id), async { caps.browser_op(op).await })
                .await;
            let _ = responder.send(result).await;
        });
    }

    /// The clipboard tool's half of the `ClipboardRequest` round trip:
    /// same shape as the browser handler — provider missing fails closed,
    /// the session-scoped task-local routes the capability call host-side.
    fn handle_clipboard_request(
        &self,
        responder: async_channel::Sender<Result<Option<String>, String>>,
    ) {
        let Some(caps) = crate::capability::provider() else {
            let _ = responder.try_send(Err("clipboard capability not available".to_string()));
            return;
        };
        let session_id = self.read(|t| t.id.0.clone());
        crate::runtime::handle().spawn(async move {
            let result = crate::capability::CURRENT_SESSION
                .scope(Some(session_id), caps.clipboard_read())
                .await;
            let _ = responder.send(result).await;
        });
    }

    /// The open tool's half of the `OpenExternalRequest` round trip.
    fn handle_open_external_request(
        &self,
        url: String,
        responder: async_channel::Sender<Result<(), String>>,
    ) {
        let Some(caps) = crate::capability::provider() else {
            let _ = responder.try_send(Err("open capability not available".to_string()));
            return;
        };
        let session_id = self.read(|t| t.id.0.clone());
        crate::runtime::handle().spawn(async move {
            let result = crate::capability::CURRENT_SESSION
                .scope(Some(session_id), caps.open_external(url))
                .await;
            let _ = responder.send(result).await;
        });
    }
}

impl ThreadHandle {
    /// The thread's journal feed (§C.3 read face for session-core follow
    /// streams); a pre-engine (landing) thread yields a closed channel.
    pub fn subscribe_journal_feed(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::engine::JournalFeed> {
        self.read(|t| t.subscribe_journal_feed())
    }

    /// One whole-chain journal read (§C.3). The engine Arc is cloned under
    /// the read lock and awaited outside it (L1: no lock across await).
    pub async fn journal_snapshot(&self) -> Option<crate::engine::JournalSnapshotData> {
        let engine = self.read(|t| t.engine.clone())?;
        engine.journal_snapshot().await.ok()
    }
}

impl Thread {
    /// Grant an additional working directory to the session (multi-root):
    /// queued for the engine's granted-root set at spawn and, when the
    /// engine already exists, approved into its shared set immediately —
    /// `sandbox` then admits writes under it exactly like the cwd.
    pub fn grant_working_directory(&mut self, dir: PathBuf) {
        self.extra_working_dirs.push(dir.clone());
        if let Some(engine) = &self.engine {
            engine.grant_working_directory(dir);
        }
    }

    /// The session's extra granted working directories (insertion order) —
    /// the multi-root grant set beyond the cwd.
    pub fn extra_working_directories(&self) -> Vec<PathBuf> {
        self.extra_working_dirs.clone()
    }

    /// The engine's granted roots beyond the workspace root, as the
    /// sandbox fence sees them (empty before spawn / for fence-less
    /// engines).
    pub fn granted_working_directories(&self) -> Vec<PathBuf> {
        self.engine
            .as_ref()
            .map(|e| e.granted_working_directories())
            .unwrap_or_default()
    }

    /// The startup landing state: a detached thread with no engine. No
    /// session is loaded at launch — the user picks a conversation from the
    /// sidebar (`open_existing` swaps in its engine) or starts typing
    /// (`run_turn` materializes a fresh engine on first use).
    pub fn landing(cwd: PathBuf) -> ThreadHandle {
        Self::landing_with_id(ThreadId(uuid::Uuid::new_v4().to_string()), cwd)
    }

    /// A landing thread with a caller-chosen id, so the desktop can bind its
    /// AgentServer session to the same id (`CreateSession` uses the session
    /// id as the `ThreadId`).
    pub fn landing_with_id(id: ThreadId, cwd: PathBuf) -> ThreadHandle {
        ThreadHandle::new(Self {
            id,
            cwd,
            project: None,
            model: crate::provider_glue::default_model(),
            access_mode: AccessMode::default(),
            network_access: manox_harness::sandbox::NetworkAccess::default(),
            messages: Vec::new(),
            reasoning_effort: ReasoningEffort::default(),
            pinned: false,
            archived: false,
            running: false,
            restored: false,
            display: Vec::new(),
            request_usage: HashMap::new(),
            pending_prompts: Vec::new(),
            pending_turn_origin: None,
            pending_turn_accepted_entry: None,
            pending_turn_ui: None,
            pending_images: Vec::new(),
            pending_steers: VecDeque::new(),
            last_user_ui: None,
            engine: None,
            history_phase: HistoryPhase::Ready,
            access_mode_explicitly_set: false,
            reasoning_effort_explicitly_set: false,
            model_explicitly_set: false,
            applied_config_version: 0,
            browser_suites: Vec::new(),
            browser_suites_explicitly_set: false,
            persisted_plan: None,
            title: None,
            label: "lead".into(),
            goal_bridge: None,
            cwd_path: None,
            pending_events: Vec::new(),
            pending_engine_events: None,
            engine_generation: 0,
            extra_working_dirs: Vec::new(),
            tool_env: Default::default(),
        })
    }

    /// A genuinely empty thread (sidebar new-conversation): never restores
    /// the previous session. A multi-root create with no project rides its
    /// grant group in here too (construction-time, race-free).
    pub fn new_fresh(id: ThreadId, cwd: PathBuf, extra_granted_roots: &[PathBuf]) -> ThreadHandle {
        Self::open(
            id,
            cwd,
            None,
            None,
            true,
            None,
            extra_granted_roots,
            Default::default(),
        )
    }

    /// Construct a thread bound to a project directory: a fresh session with
    /// the project as its cwd in one step (no recreate, no restore), so the
    /// sidebar never sees an orphaned pre-project session file. The create's
    /// full `working_directories` grant group rides in with the thread —
    /// primary first — so the engine's fence admits every root from spawn
    /// and the prompt's project section is seeded deterministically (no
    /// post-spawn grant race with the actor's session build).
    pub fn new_in_project(
        id: ThreadId,
        project: PathBuf,
        extra_granted_roots: &[PathBuf],
    ) -> ThreadHandle {
        Self::open(
            id,
            project.clone(),
            None,
            Some(project),
            true,
            None,
            extra_granted_roots,
            Default::default(),
        )
    }

    /// Construct a thread backed by a specific session file (sidebar open).
    /// `lease` is the session's write lease, acquired by the caller so a
    /// cross-process contention surfaces at the store's synchronous
    /// boundary instead of inside the spawned actor. The sidecar's granted
    /// root set rides in, so a cold restore's spawn admits every declared
    /// root.
    pub fn open_existing(
        id: ThreadId,
        cwd: PathBuf,
        path: PathBuf,
        lease: std::sync::Arc<crate::session_lease::LeaseEntry>,
        extra_granted_roots: &[PathBuf],
        tool_env: crate::sandbox::ToolEnv,
    ) -> ThreadHandle {
        Self::open(
            id,
            cwd,
            Some(path),
            None,
            false,
            Some(lease),
            extra_granted_roots,
            tool_env,
        )
    }

    /// The working directory a conversation with no project runs in: its own
    /// temporary workspace, derived from the conversation id so a reopen
    /// reuses it instead of minting a sibling, and created here — the app's
    /// create leaves one row and nothing on disk.
    ///
    /// A delegated seat never takes this path: a subagent inherits the
    /// directory of the conversation that spawned it, because it is working
    /// inside that conversation's project, not in a conversation of its own.
    fn unfiled_cwd(id: &ThreadId) -> PathBuf {
        let workspace = crate::paths::unfiled_workspace(&id.0);
        if let Err(err) = std::fs::create_dir_all(&workspace) {
            tracing::warn!(path = %workspace.display(), %err, "unfiled workspace");
        }
        workspace
    }

    #[allow(clippy::too_many_arguments)] // private open face: each parameter is a distinct restore input
    fn open(
        id: ThreadId,
        cwd: PathBuf,
        initial_path: Option<PathBuf>,
        project: Option<PathBuf>,
        fresh: bool,
        lease: Option<std::sync::Arc<crate::session_lease::LeaseEntry>>,
        extra_granted_roots: &[PathBuf],
        tool_env: crate::sandbox::ToolEnv,
    ) -> ThreadHandle {
        // A genuinely new conversation with no project is the special
        // project: it runs in its own temporary workspace rather than in
        // whatever directory the app was launched from. A reopen takes its
        // directory from the transcript it restores, so the shard and the cwd
        // a conversation was born with stay its own.
        let cwd = match (&project, fresh) {
            (None, true) => Self::unfiled_cwd(&id),
            _ => cwd,
        };
        // A concrete session file means an authoritative restore is pending;
        // the facade reports `Loading` until `Ready` so the workspace can
        // gate input and render the streaming preview.
        let loading = initial_path.is_some();
        let model = crate::provider_glue::default_model();
        let (sessions_dir, session_file) =
            crate::paths::core_session_parts(project.as_deref(), &id.0)
                .unwrap_or_else(|_| crate::paths::unresolved_session_parts(&id.0));
        // The goal bridge is shared with the engine's goal tools; its
        // restore seed rides the Ready chain (seed_from_journal): the last
        // `goal` row on the journal chain is the only goal authority.
        #[cfg(feature = "goal")]
        let goal_bridge: Option<Arc<dyn GoalCapability>> = Some(GoalBridge::for_thread(&id.0));
        #[cfg(not(feature = "goal"))]
        let goal_bridge: Option<Arc<dyn GoalCapability>> = None;
        let SpawnedEngine {
            engine,
            events,
            restore_ready,
        } = crate::engine::spawn_engine(
            cwd.clone(),
            model.clone(),
            sessions_dir,
            session_file,
            initial_path,
            fresh,
            project.clone(),
            id.0.clone(),
            goal_bridge.clone(),
            None,
            extra_granted_roots,
            tool_env.clone(),
            lease,
        );

        let handle = ThreadHandle::new(Self {
            id,
            cwd,
            project,
            model,
            access_mode: AccessMode::default(),
            network_access: manox_harness::sandbox::NetworkAccess::default(),
            messages: Vec::new(),
            reasoning_effort: ReasoningEffort::default(),
            pinned: false,
            archived: false,
            running: false,
            restored: false,
            display: Vec::new(),
            request_usage: HashMap::new(),
            pending_prompts: Vec::new(),
            pending_turn_origin: None,
            pending_turn_accepted_entry: None,
            pending_turn_ui: None,
            pending_images: Vec::new(),
            pending_steers: VecDeque::new(),
            last_user_ui: None,
            engine: Some(engine),
            history_phase: if loading {
                HistoryPhase::Loading
            } else {
                HistoryPhase::Ready
            },
            access_mode_explicitly_set: false,
            reasoning_effort_explicitly_set: false,
            model_explicitly_set: false,
            applied_config_version: 0,
            browser_suites: Vec::new(),
            browser_suites_explicitly_set: false,
            persisted_plan: None,
            title: None,
            label: "lead".into(),
            goal_bridge,
            cwd_path: None,
            pending_events: Vec::new(),
            pending_engine_events: None,
            engine_generation: 0,
            extra_working_dirs: extra_granted_roots.to_vec(),
            tool_env: tool_env.clone(),
        });
        handle.set_restore_ready(restore_ready);
        drain_engine_notices(handle.clone(), events, 0);
        handle
    }

    /// Lazily materialize the engine for a landing thread (no engine until
    /// the user acts: a sidebar open swaps the whole thread via
    /// `open_existing` instead; a first prompt or project bind calls this).
    /// Spawns a fresh session (never restores) bound to `project`, wires the
    /// notice drainer, and replays the stored permission mode / reasoning
    /// effort. `spawn_engine` is infallible (it only queues the actor), so
    /// the engine is always available after this returns.
    fn ensure_engine(&mut self, project: Option<PathBuf>) {
        if self.engine.is_some() {
            return;
        }
        #[cfg(feature = "goal")]
        if self.goal_bridge.is_none() {
            self.goal_bridge = Some(GoalBridge::for_thread(&self.id.0));
        }
        let cwd = match &project {
            Some(project) => project.clone(),
            None => Self::unfiled_cwd(&self.id),
        };
        let model = self.model.clone();
        // The core layout: one directory per session under its
        // project bucket, the journal (`session.jsonl`) inside. A flat
        // `sessions/` tree is never written.
        let (sessions_dir, session_file) =
            crate::paths::core_session_parts(project.as_deref(), &self.id.0)
                .unwrap_or_else(|_| crate::paths::unresolved_session_parts(&self.id.0));
        // A fresh spawn has nothing to restore: the default (already
        // ready) watch is the honest value, so the receiver is dropped.
        let SpawnedEngine {
            engine,
            events,
            restore_ready: _,
        } = crate::engine::spawn_engine(
            cwd.clone(),
            model,
            sessions_dir,
            session_file,
            None,
            true,
            project,
            self.id.0.clone(),
            self.goal_bridge.clone(),
            None,
            &self.extra_working_dirs,
            self.tool_env.clone(),
            None,
        );
        if self.access_mode != AccessMode::default() {
            engine.set_access_mode(self.access_mode);
        }
        if self.network_access != manox_harness::sandbox::NetworkAccess::default() {
            engine.set_network_access(self.network_access);
        }
        if self.reasoning_effort != ReasoningEffort::default() {
            engine.set_thinking_level(Some(self.reasoning_effort.wire_value().to_string()));
        }
        // Toggles that landed while the thread was engine-less parked in the
        // mirror; the fresh engine replays them before the first prompt.
        for suite in self.browser_suites.clone() {
            engine.set_browser_suite(suite, true);
        }
        self.engine_generation += 1;
        self.engine = Some(engine.clone());
        self.pending_engine_events = Some(events);
    }

    /// Handle one backend notice's state-mutating arms. Invoked by
    /// [`ThreadHandle::handle_notice`] under `with_mut`, so the events each
    /// arm buffers broadcast at the call's exit. Bus / browser / session-list
    /// arms live on the handle (registry / capability) and never reach here.
    fn handle_notice_inner(&mut self, notice: BackendNotice) {
        match notice {
            BackendNotice::Event(event) => {
                // The sidebar's live bits follow the same events the facade
                // mirrors: a turn edge toggles `InProgress`, an authorization
                // card raises `InputNeeded` (the store is the parked-row
                // source; a subscribed client reads its own fold).
                match &*event {
                    ThreadEvent::TurnStarted => self.note_store_running(true),
                    ThreadEvent::TurnFinished { .. } => {
                        self.note_store_running(false);
                        self.note_store_pending_auth(false);
                    }
                    ThreadEvent::ToolCallAuthorization { .. } => self.note_store_pending_auth(true),
                    _ => {}
                }
                // Mirror the gate policy before the chip hears about the
                // change.
                if let ThreadEvent::AccessModeChanged { mode } = *event {
                    self.access_mode = mode;
                }
                if let ThreadEvent::NetworkAccessChanged { access } = *event {
                    self.network_access = access;
                }
                if let ThreadEvent::TitleChanged { title } = &*event {
                    self.title = Some(title.clone());
                }
                if let ThreadEvent::PlanUpdated { snapshot } = &*event {
                    // Mirror + persist: the sidecar copy is the rail's
                    // rebuild source after compaction summarizes the
                    // transcript's UpdatePlan calls away. Empty snapshot =
                    // the model dropped its plan → clear the persisted copy.
                    let persisted = (!snapshot.is_empty()).then(|| snapshot.clone());
                    self.persisted_plan = persisted.clone();
                    if let Some(engine) = &self.engine {
                        engine.persist_plan_snapshot(
                            persisted
                                .as_ref()
                                .and_then(|p| serde_json::to_value(p).ok()),
                        );
                    }
                }
                // Runs the actor starts on its own (idle-wakeups,
                // answer-seeded turns) announce themselves with `TurnStarted`;
                // mirror them onto the running flag so a switch-away parks the
                // thread instead of dropping it mid-run. Idempotent with the
                // facade's own `run_turn` (which emits `TurnStarted`
                // synchronously before the engine picks up the prompt).
                if matches!(&*event, ThreadEvent::TurnStarted) {
                    self.running = true;
                }
                if let ThreadEvent::CwdChanged { path } = &*event {
                    self.cwd_path = Some(path.clone());
                }
                self.pending_events.push(*event);
            }
            BackendNotice::LiveHistory => {
                // Mid-run mirror refresh (no UI event): the workspace's
                // switch-back rebuild reads `messages()`, so a thread parked
                // while still generating shows current progress instead of the
                // last settled snapshot. The authoritative `Settled` refresh
                // replaces this mirror.
                self.refresh_history();
            }
            BackendNotice::Ready(notice) => {
                let ReadyInfo {
                    restored,
                    model,
                    access_mode,
                    reasoning_effort,
                    browser_suites,
                    plan_snapshot,
                    title,
                    pinned,
                    archived,
                    project,
                    goal,
                } = *notice;
                // Unconditional: a session switch must drop the previous
                // session's plan when the opened session has none.
                self.persisted_plan = plan_snapshot.and_then(|v| serde_json::from_value(v).ok());
                self.restored = restored;
                self.title = title;
                // K2: the flags and the project binding rebuild from the
                // journal chain (the sidecar filled whatever the chain
                // never saw) — the facade mirrors the authority so the
                // projection baseline seeds from journal-backed state.
                // A `None` project leaves an existing binding untouched.
                self.pinned = pinned;
                self.archived = archived;
                if let Some(dir) = project {
                    self.project = Some(dir);
                }
                // The restore authority is the journal: the rebuild's
                // replayed last `goal` row seeds the bridge's fold, and a
                // chain that never saw one has no goal. The seed re-applies
                // the restart-paused demotion: activation is never inherited.
                if let Some(bridge) = self.goal_bridge.as_ref() {
                    bridge.seed_from_journal(goal);
                }
                // The restored session's model is authoritative only until the
                // user names one: a pick made while the engine assembled is
                // already queued to the actor, and this boot-time snapshot
                // predates it.
                if !self.model_explicitly_set
                    && let Some(m) = model
                {
                    self.model = Some(m);
                }
                if !self.access_mode_explicitly_set {
                    self.access_mode = access_mode;
                }
                if !self.reasoning_effort_explicitly_set {
                    self.reasoning_effort = reasoning_effort;
                }
                // A toggle since construction outranks the projection (the
                // queued `SetBrowserSuite` has not reached the actor yet when
                // this lands, so the projection cannot know about it).
                if !self.browser_suites_explicitly_set && self.browser_suites != browser_suites {
                    self.browser_suites = browser_suites.clone();
                    self.pending_events.push(ThreadEvent::BrowserSuitesChanged {
                        suites: browser_suites,
                    });
                }
                let was_loading = self.history_phase.is_loading();
                self.history_phase = HistoryPhase::Ready;
                self.refresh_history();
                // Rebuild on restore, and also after a failed restore — the
                // preview may have streamed a corrupt file's partial content
                // and the fresh fallback session is empty, so the workspace
                // must return to the hero. Fresh threads skip the rebuild
                // (nothing changed since attach).
                if restored || was_loading {
                    self.pending_events.push(ThreadEvent::HistoryRestored);
                }
            }
            BackendNotice::HistoryProgress => {
                if self.history_phase.is_loading() {
                    self.refresh_history();
                    self.pending_events.push(ThreadEvent::HistoryProgress);
                }
            }
            BackendNotice::Settled {
                cancelled,
                failed,
                steered,
                stranded,
            } => {
                // The read rule's first input: the process that ran the
                // turn stamps the settle — at the one point every settle
                // (cancel, fail, steer) funnels through, with no AHP
                // client required.
                self.stamp_settled();
                for message_id in steered {
                    self.pending_events
                        .push(ThreadEvent::SteerInjected { message_id });
                }
                self.running = false;
                self.note_store_running(false);
                self.note_store_pending_auth(false);
                self.pending_steers.clear();
                self.refresh_history();
                self.pending_events.push(ThreadEvent::TurnFinished {
                    cancelled,
                    failed,
                    stranded_steer_ids: stranded,
                });
                // Re-fire: if peer messages arrived during the run
                // (pending_prompts non-empty), start a follow-up turn. Client
                // submits need no drain here — they reach the engine directly
                // and the actor orders them behind the open turn.
                if !self.pending_prompts.is_empty() {
                    self.run_turn();
                }
            }
            BackendNotice::QuestionAnswered { seed } => {
                // An answered ask closed the held turn; the answer seeds the
                // next turn: a harness-authored user message, then the turn
                // fires.
                let ui = MessageUiMetadata {
                    model_id: self.model.as_ref().map(|m| m.id.clone()),
                    access_mode: Some(self.access_mode.as_i64()),
                    author: Some(crate::MessageAuthor::Harness),
                    ..Default::default()
                };
                self.insert_user_message_with_ui_metadata(seed, Some(ui));
                self.run_turn();
            }
            BackendNotice::Fatal(err) => {
                self.running = false;
                // The actor will not send `Ready` (it bailed out): clear the
                // loading phase so the workspace leaves the spinner and the
                // input gate opens. Any preview content is stale — the
                // session never assembled — so drop it and rebuild to the
                // hero (the error surfaces as a conversation notice).
                self.history_phase = HistoryPhase::Ready;
                self.messages.clear();
                self.pending_events.push(ThreadEvent::HistoryRestored);
                self.pending_events.push(ThreadEvent::Error(err));
            }
            BackendNotice::SteerDelivered {
                from,
                reason: _,
                payload,
            } => {
                // Deliver the subagent's final text as a peer message and
                // let a turn fire — the Captain reliably observes the
                // result without polling.
                let sender = match &from {
                    manox_harness::steer_bus::AgentId::Subagent(addr) => addr.clone(),
                    manox_harness::steer_bus::AgentId::Captain => "captain".to_string(),
                    manox_harness::steer_bus::AgentId::User => "user".to_string(),
                };
                if self.running {
                    // Mid-run: a peer message would strand the report in
                    // pending_prompts until the turn settles (the round-8
                    // repro: five Sailor failure reports sat unseen while
                    // the Captain kept working for 20+ minutes). Inject as a
                    // steer instead — the running turn absorbs it at its
                    // next safe join point (the engine re-queues it as a
                    // follow-up if the run has already ended by then).
                    let report = format!("[{sender}] {}", payload.text);
                    if let Some(engine) = &self.engine {
                        // Internal peer steer: no client message id, self-mints.
                        engine.steer(report, Vec::new(), None);
                    } else {
                        self.deliver_peer_messages(vec![crate::team::PeerMessage {
                            from: sender,
                            content: payload.text,
                        }]);
                    }
                } else {
                    self.deliver_peer_messages(vec![crate::team::PeerMessage {
                        from: sender,
                        content: payload.text,
                    }]);
                }
            }
            // Bus / browser / session-list arms are dispatched at the handle
            // level (`ThreadHandle::handle_notice`); they never reach here.
            // Listed explicitly (not `_`) so a new `BackendNotice` variant
            // forces a decision here at compile time.
            BackendNotice::BusRequest { .. }
            | BackendNotice::BrowserRequest { .. }
            | BackendNotice::ClipboardRequest { .. }
            | BackendNotice::OpenExternalRequest { .. }
            | BackendNotice::SessionListDirty => {}
        }
    }

    /// Restore the bound project from a reopened session's sidecar without
    /// recreating the session (used by the store on load).
    pub fn restore_project(&mut self, dir: PathBuf) {
        self.cwd = dir.clone();
        self.project = Some(dir);
    }

    /// Replace the mirrored history with the engine's authoritative transcript
    /// and re-attach the last user prompt's UI metadata. Tool results also use
    /// the User role on the provider wire but must never inherit prompt chrome.
    /// No-op while the engine is not materialized (a landing thread has no
    /// backend history).
    fn refresh_history(&mut self) {
        let Some(engine) = &self.engine else {
            return;
        };
        let mut display = engine.history();
        // The send-time chrome of the last inserted user turn rides the
        // mirrored transcript itself: the journal row carrying it lands when
        // the run announces the message, so a refresh before that row is
        // visible would otherwise show an agent-authored turn as human
        // input.
        if let Some(ui) = self.last_user_ui.clone()
            && let Some(HistoryEntry::Message(last_user)) = display.iter_mut().rev().find(|entry| {
                matches!(entry, HistoryEntry::Message(m)
                            if m.role == crate::language_model::Role::User
                                && m.provenance == crate::message::MessageProvenance::User)
            })
        {
            last_user.ui = Some(ui);
        }
        self.messages = display
            .iter()
            .filter_map(|entry| match entry {
                HistoryEntry::Message(message) => Some(message.clone()),
                HistoryEntry::Note(_) => None,
            })
            .collect();
        self.display = display;
        self.request_usage = engine.request_token_usage();
    }

    // ── Thread duck-type: the turn pipeline ────────────────────────────────

    pub fn insert_user_message_with_ui_metadata(
        &mut self,
        text: String,
        ui: Option<MessageUiMetadata>,
    ) {
        self.sync_object_config();
        let human = ui.as_ref().and_then(|u| u.author.as_ref()).is_none();
        let mut message = Message::user(text.clone());
        message.ui = ui.clone();
        self.messages.push(message);
        self.pin_user_ui(&ui);
        self.stamp_interaction(human);
        self.pending_prompts.push(text);
        self.last_user_ui = ui;
    }

    pub fn insert_user_message_with_content_and_ui_metadata(
        &mut self,
        content: Vec<MessageContent>,
        ui: Option<MessageUiMetadata>,
    ) {
        self.sync_object_config();
        // Text blocks join the prompt text; image blocks ride the next
        // prompt as kernel `ContentBlock::Image`.
        let human = ui.as_ref().and_then(|u| u.author.as_ref()).is_none();
        let mut images = Vec::new();
        let text: String = content
            .iter()
            .filter_map(|c| match c {
                MessageContent::Text(t) => Some(t.as_str()),
                MessageContent::Image { data, mime_type } => {
                    images.push(manox_harness::types::ContentBlock::Image {
                        data: data.clone(),
                        mime_type: mime_type.clone(),
                    });
                    None
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut message = Message::user_with_content(content);
        message.ui = ui.clone();
        self.messages.push(message);
        self.pin_user_ui(&ui);
        self.stamp_interaction(human);
        if !text.trim().is_empty() {
            self.pending_prompts.push(text);
        }
        if !images.is_empty() {
            self.pending_images.extend(images);
        }
        self.last_user_ui = ui;
    }

    pub fn enqueue_steer(
        &mut self,
        content: Vec<MessageContent>,
        ui: Option<MessageUiMetadata>,
        external_id: Option<String>,
    ) -> String {
        // A steer is human interaction too: it advances the sidebar's recency
        // key exactly like a prompt.
        self.stamp_interaction(ui.as_ref().and_then(|u| u.author.as_ref()).is_none());
        let mut images = Vec::new();
        let text: String = content
            .iter()
            .filter_map(|c| match c {
                MessageContent::Text(t) => Some(t.as_str()),
                MessageContent::Image { data, mime_type } => {
                    images.push(manox_harness::types::ContentBlock::Image {
                        data: data.clone(),
                        mime_type: mime_type.clone(),
                    });
                    None
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n");
        let mut message = Message::user_with_content(content);
        message.ui = ui;
        // S3 stable-id: a client `Steer` carries its own message id. Adopt it
        // as the facade's optimistic id so the canonical row, the engine's
        // durable `user` journal row, and the client's echo all share one
        // identity; absent an external id, keep the freshly minted one.
        if let Some(id) = external_id {
            message.id = id;
        }
        let id = message.id.clone();
        self.pending_steers.push_back(id.clone());
        if let Some(engine) = &self.engine {
            engine.steer(text, images, Some(id.clone()));
        }
        // The canonical message joins history at the next refresh (the harness owns the
        // transcript); the workspace renders the optimistic bubble until
        // `SteerInjected` confirms.
        id
    }

    /// Pin the origin RPC id for the next turn (§F.2). Must be set before
    /// `run_turn`; cleared by it.
    pub fn set_pending_turn_origin(&mut self, origin: Option<String>) {
        self.pending_turn_origin = origin;
    }

    /// K5: pin the journal entry id persisted at Submit acceptance
    /// (`ThreadEngine::persist_user_submission`) for the next turn's user
    /// message. Must be set before `run_turn`; cleared by it. The engine
    /// arms the middleware skip from it, so the accepted entry is never
    /// appended twice.
    pub fn set_pending_turn_accepted_entry(&mut self, entry_id: Option<String>) {
        self.pending_turn_accepted_entry = entry_id;
    }

    /// The materialized engine handle, if any (`None` before landing /
    /// `ensure_engine`). K5 gateway seam: clone the Arc and await
    /// `persist_user_submission` OUTSIDE any facade lock — an async append
    /// must never be awaited under `read`/`with_mut`.
    pub fn engine_handle(&self) -> Option<Arc<dyn ThreadEngine>> {
        self.engine.clone()
    }

    pub fn run_turn(&mut self) {
        if self.pending_prompts.is_empty() && self.pending_images.is_empty() {
            return;
        }
        self.ensure_engine(self.project.clone());
        let prompt = std::mem::take(&mut self.pending_prompts).join("\n\n");
        let images = std::mem::take(&mut self.pending_images);
        let origin = self.pending_turn_origin.take();
        let accepted_entry = self.pending_turn_accepted_entry.take();
        let ui = self.pending_turn_ui.take();
        self.running = true;
        self.note_store_running(true);
        // The engine owns the open edge: it emits `TurnStarted` when the run
        // actually opens (`engine::run_turn`), which is also what journals the
        // `turn_start` row. A submit that lands on an open turn is forwarded
        // all the same — the actor orders it (a held turn is committed first,
        // a running one queues it as its follow-up).
        self.engine
            .as_ref()
            .expect("ensure_engine materialized the engine")
            .run_with_origin(prompt, images, origin, accepted_entry, ui);
    }

    /// Explicit user cancel (Go-style cancel context): aborts the active
    /// run, stops every background task this thread owns with TaskStop
    /// semantics, and aborts every spawned TeamMember's active turn — the
    /// member's own `cancel` recurses into its derivatives. Natural turn
    /// settle never reaches this path, so background work survives turns.
    pub fn cancel(&mut self) {
        if let Some(engine) = &self.engine {
            engine.abort();
            engine.abort_spawned_members();
        }
        // The runtime is initialized before any UI/actor cancel can fire;
        // tests that drive a facade without it hold no real tasks to stop.
        if let Some(handle) = crate::runtime::try_handle() {
            let thread_id = self.id.0.clone();
            handle.spawn(async move {
                crate::background_task::stop_all_for_thread(&thread_id).await;
            });
        }
    }

    /// The container-level stop-all: everything `cancel` does, plus
    /// interrupting every live subagent run the engine's assembly owns.
    /// Background runs carry their own dispose token precisely so a turn
    /// abort does NOT reach them; this is the explicit coarse action above
    /// that default. Returns the interrupted run ids — cancellation is
    /// issued, not awaited (settlements follow the existing `aborted`
    /// delivery paths).
    pub fn stop_all(&mut self) -> Vec<String> {
        let interrupted = self
            .engine
            .as_ref()
            .map(|engine| engine.interrupt_live_runs())
            .unwrap_or_default();
        self.cancel();
        interrupted
    }

    pub fn is_running(&self) -> bool {
        self.running
    }

    /// Whether the facade holds queued prompts/images that the next
    /// `run_turn` would drain (the actor uses it to decide whether a
    /// post-settlement follow-up turn is needed).
    pub fn has_pending_prompts(&self) -> bool {
        !self.pending_prompts.is_empty() || !self.pending_images.is_empty()
    }

    /// Test-support: replace the lazily spawned backend with a scripted
    /// engine and wire its notice channel, so downstream host tests can
    /// observe run/steer traffic and drive settlement without a live
    /// provider.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_engine_for_test(
        &mut self,
        engine: Arc<dyn ThreadEngine>,
        events: tokio::sync::mpsc::UnboundedReceiver<BackendNotice>,
    ) {
        // The replaced engine's actor is still winding down and its notices
        // are still queued; the generation bump is what stops them from
        // mutating a facade that has moved on.
        self.engine_generation += 1;
        self.engine = Some(engine);
        self.pending_engine_events = Some(events);
    }

    /// Test-only: force the running flag so team routing tests can simulate
    /// a busy thread without a live engine turn. test-support exposure lets
    /// host integration tests park a thread by attaching another one.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_running_for_test(&mut self, running: bool) {
        self.running = running;
    }

    // ── Thread duck-type: read accessors ───────────────────────────────────

    pub fn messages(&self) -> &[Message] {
        &self.messages
    }

    pub fn cwd(&self) -> &Path {
        &self.cwd
    }

    pub fn project(&self) -> Option<&PathBuf> {
        self.project.as_ref()
    }

    pub fn model(&self) -> Option<&HarnessModel> {
        self.model.as_ref()
    }

    pub fn display_title(&self) -> String {
        if let Some(title) = self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            return title.to_string();
        }
        // Mechanical summary like the manox build's fallback: the first user
        // prompt, trimmed to a title-sized prefix.
        self.messages
            .iter()
            .find(|m| matches!(m.role, crate::language_model::Role::User))
            .and_then(|m| {
                m.content.iter().find_map(|c| match c {
                    MessageContent::Text(t) if !t.trim().is_empty() => Some(t.trim()),
                    _ => None,
                })
            })
            .map(|t| {
                let flat: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
                initial_title(&flat).unwrap_or_default()
            })
            .unwrap_or_else(|| "manox".to_string())
    }

    pub fn access_mode(&self) -> AccessMode {
        self.access_mode
    }

    /// The session's sandbox network switch (memory-only; see the field).
    pub fn network_access(&self) -> manox_harness::sandbox::NetworkAccess {
        self.network_access
    }

    pub fn reasoning_effort(&self) -> ReasoningEffort {
        self.reasoning_effort
    }

    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    pub fn archived(&self) -> bool {
        self.archived
    }

    pub fn last_user_message_id(&self) -> Option<&str> {
        self.messages
            .iter()
            .rev()
            .find(|m| matches!(m.role, crate::language_model::Role::User))
            .map(|m| m.id.as_str())
    }

    pub fn has_interacted(&self) -> bool {
        self.messages
            .iter()
            .any(|m| matches!(m.role, crate::language_model::Role::User))
    }

    pub fn request_token_usage(&self) -> &HashMap<String, TokenUsage> {
        &self.request_usage
    }

    /// The current turn's total; the conversation footer stamps it onto the
    /// just-finished reply at `Stop`. Asked of the engine key-free: the
    /// per-turn map is keyed by the kernel's stable message ids (#920), which
    /// the facade's display mirror does not carry.
    pub fn last_request_token_usage(&self) -> Option<TokenUsage> {
        self.engine
            .as_ref()
            .and_then(|engine| engine.last_turn_token_usage())
    }

    pub fn per_model_last_request_usage(&self) -> HashMap<String, TokenUsage> {
        self.engine
            .as_ref()
            .map(|e| e.per_model_last_request_usage())
            .unwrap_or_default()
    }

    pub fn cumulative_token_usage(&self) -> TokenUsage {
        self.engine
            .as_ref()
            .map(|e| e.cumulative_token_usage())
            .unwrap_or_default()
    }

    pub fn per_model_token_usage(&self) -> HashMap<String, TokenUsage> {
        self.engine
            .as_ref()
            .map(|e| e.per_model_token_usage())
            .unwrap_or_default()
    }

    pub fn cumulative_cost(&self) -> f64 {
        self.engine
            .as_ref()
            .map(|e| e.cumulative_cost())
            .unwrap_or(0.0)
    }

    /// The thread's journal feed (§C.3 read face for session-core follow
    /// streams); a pre-engine (landing) thread yields a closed channel.
    pub fn subscribe_journal_feed(
        &self,
    ) -> tokio::sync::broadcast::Receiver<crate::engine::JournalFeed> {
        self.engine
            .as_ref()
            .map(|e| e.subscribe_journal_feed())
            .unwrap_or_else(|| tokio::sync::broadcast::channel(1).0.subscribe())
    }

    /// One whole-chain journal read (§C.3); `None` when no engine is
    /// materialized yet.
    pub async fn journal_snapshot(&self) -> Option<crate::engine::JournalSnapshotData> {
        match &self.engine {
            Some(engine) => engine.journal_snapshot().await.ok(),
            None => None,
        }
    }

    pub fn per_model_cost(&self) -> HashMap<String, f64> {
        self.engine
            .as_ref()
            .map(|e| e.per_model_cost())
            .unwrap_or_default()
    }

    /// The engine's display sequence: messages interleaved with the UI
    /// annotation cards at their persisted position. Empty until the first
    /// mirror refresh (landing threads have no engine).
    pub fn display_history(&self) -> &[HistoryEntry] {
        &self.display
    }

    /// Persist a UI annotation card as a session `custom` entry (fire and
    /// forget; the actor queue orders it against prompts). The facade mirror
    /// takes the card immediately so a switch-back before the next engine
    /// notice already renders it. No engine (landing thread): live-only.
    pub fn append_ui_note(&mut self, record: UiNoteRecord) {
        self.display.push(HistoryEntry::Note(record.clone()));
        if let Some(engine) = &self.engine {
            engine.append_ui_note(record);
        }
    }

    /// The thread's persisted Goal — one shared snapshot with the engine's
    /// goal tools (model-side writes land here too).
    pub fn goal(&self) -> Option<ThreadGoal> {
        self.goal_bridge
            .as_ref()
            .and_then(|bridge| bridge.snapshot())
    }

    /// Elapsed seconds shown on the goal chip. There is no persisted time
    /// budget: the display is creation-anchored wall time while live, and the
    /// created→updated span once the goal reaches a terminal status.
    pub fn goal_elapsed_seconds(&self) -> Option<u64> {
        let goal = self.goal()?;
        if goal.status.is_terminal() {
            Some((goal.updated_at - goal.created_at).max(0) as u64)
        } else {
            let now = chrono::Utc::now().timestamp();
            Some((now - goal.created_at).max(0) as u64)
        }
    }

    fn goal_bridge_or_bail(&self) -> anyhow::Result<Arc<dyn GoalCapability>> {
        self.goal_bridge
            .clone()
            .ok_or_else(|| anyhow::anyhow!("goal store unavailable"))
    }

    /// User-side Goal creation (`/goal <objective>` or the model's
    /// `CreateGoal` tool both land on the shared bridge).
    pub fn create_goal(
        &mut self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: crate::goal::GoalActor,
    ) -> anyhow::Result<()> {
        let bridge = self.goal_bridge_or_bail()?;
        bridge.create_goal(objective, token_budget, max_rounds, actor)?;
        self.ensure_engine(self.project.clone());
        self.pending_events
            .push(ThreadEvent::GoalChanged { goal: self.goal() });
        Ok(())
    }

    /// Convenience for `/goal <objective>`: create with no budget and no
    /// round cap as the user.
    pub fn set_goal(&mut self, objective: String) -> anyhow::Result<()> {
        self.create_goal(objective, None, None, crate::goal::GoalActor::User)
    }

    /// Edit objective/budget/rounds in place (keeps id and status).
    pub fn edit_goal(
        &mut self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: crate::goal::GoalActor,
    ) -> anyhow::Result<()> {
        let bridge = self.goal_bridge_or_bail()?;
        let goal = bridge.edit_goal(objective, token_budget, max_rounds, actor)?;
        self.pending_events
            .push(ThreadEvent::GoalChanged { goal: Some(goal) });
        Ok(())
    }

    /// Replace an unfinished Goal with a fresh one (explicit `/goal
    /// replace` confirmation path).
    pub fn replace_goal(
        &mut self,
        objective: String,
        token_budget: Option<u64>,
        max_rounds: Option<u64>,
        actor: crate::goal::GoalActor,
    ) -> anyhow::Result<()> {
        let bridge = self.goal_bridge_or_bail()?;
        bridge.replace_goal(objective, token_budget, max_rounds, actor)?;
        self.ensure_engine(self.project.clone());
        self.pending_events
            .push(ThreadEvent::GoalChanged { goal: self.goal() });
        Ok(())
    }

    /// Pause/resume/blocked transitions with the domain guards. A transition
    /// to Active (resume) wakes the goal gate so automatic rounds resume.
    pub fn set_goal_status(
        &mut self,
        status: crate::goal::GoalStatus,
        reason: Option<crate::goal::GoalBlockReason>,
        actor: crate::goal::GoalActor,
    ) -> anyhow::Result<()> {
        let bridge = self.goal_bridge_or_bail()?;
        let was_active = self
            .goal()
            .is_some_and(|goal| goal.status == crate::goal::GoalStatus::Active);
        let goal = bridge.set_goal_status(status, reason, actor)?;
        if status == crate::goal::GoalStatus::Active
            && !was_active
            && let Some(engine) = &self.engine
        {
            engine.goal_gate();
        }
        self.pending_events
            .push(ThreadEvent::GoalChanged { goal: Some(goal) });
        Ok(())
    }

    /// Clear the current Goal (tombstone event; history stays in the stream).
    pub fn clear_goal(&mut self, actor: crate::goal::GoalActor) -> anyhow::Result<()> {
        let bridge = self.goal_bridge_or_bail()?;
        bridge.clear_goal(actor)?;
        self.pending_events
            .push(ThreadEvent::GoalChanged { goal: None });
        Ok(())
    }

    pub fn depth(&self) -> u32 {
        0
    }

    pub fn agent_label(&self) -> &str {
        &self.label
    }

    /// The routing identity of the agent this thread runs (`Lead` for the
    /// main thread, the member name for team workers) as an attribution
    /// value for harness-seeded user turns.
    pub fn self_author(&self) -> crate::message::MessageAuthor {
        crate::team::author_for(&self.label)
    }

    /// Deliver peer messages from teammates: render each through the peer
    /// wrapper template, append it as a user message to the conversation,
    /// and emit [`ThreadEvent::PeerMessage`]. A delivery landing mid-turn
    /// stays in the history until the running turn settles; the model sees
    /// it on the next prompt assembly.
    pub fn deliver_peer_messages(&mut self, msgs: Vec<crate::team::PeerMessage>) {
        if msgs.is_empty() {
            return;
        }
        for msg in &msgs {
            let rendered = crate::prompt::render(
                crate::prompt::PromptTemplate::WrapperPeerMessage,
                &crate::prompt::PeerMessageData {
                    from: msg.from.clone(),
                    content: msg.content.clone(),
                },
            )
            .unwrap_or_else(|_| format!("[from {}] {}", msg.from, msg.content));
            let ui = MessageUiMetadata {
                author: Some(crate::team::author_for(&msg.from)),
                peer: true,
                display_text: Some(msg.content.clone()),
                ..Default::default()
            };
            self.insert_user_message_with_ui_metadata(rendered, Some(ui));
            self.pending_events.push(ThreadEvent::PeerMessage {
                from: msg.from.clone(),
                content: msg.content.clone(),
            });
        }
        self.run_turn();
    }

    /// Construct a team worker thread: a fresh session inheriting this
    /// (leader) thread's cwd / model / permission mode / reasoning effort,
    /// labeled with the member name. Engine spawned eagerly (members always
    /// run). Members carry no goal bridge: the goal contract belongs to the
    /// leader's user-facing conversation. The member session header records
    /// this leader's session id (`team.parent`), persisting the affiliation
    /// with the jsonl file so it survives restarts and team disband.
    pub fn new_team_member(&self, name: String) -> ThreadHandle {
        let id = ThreadId(uuid::Uuid::new_v4().to_string());
        let cwd = self.cwd.clone();
        let model = self.model.clone();
        let access_mode = self.access_mode;
        let reasoning_effort = self.reasoning_effort;
        // A member works in its leader's project, so it shards there.
        let (sessions_dir, session_file) =
            crate::paths::core_session_parts(self.project.as_deref(), &id.0)
                .unwrap_or_else(|_| crate::paths::unresolved_session_parts(&id.0));
        let SpawnedEngine {
            engine,
            events,
            restore_ready,
        } = crate::engine::spawn_engine(
            cwd.clone(),
            model.clone(),
            sessions_dir,
            session_file,
            None,
            true,
            None,
            id.0.clone(),
            None,
            Some(self.id.0.clone()),
            &[],
            Default::default(),
            None,
        );
        if access_mode != AccessMode::default() {
            engine.set_access_mode(access_mode);
        }
        if reasoning_effort != ReasoningEffort::default() {
            engine.set_thinking_level(Some(reasoning_effort.wire_value().to_string()));
        }
        let handle = ThreadHandle::new(Self {
            id,
            cwd,
            project: None,
            model,
            access_mode,
            network_access: manox_harness::sandbox::NetworkAccess::default(),
            messages: Vec::new(),
            reasoning_effort,
            pinned: false,
            archived: false,
            running: false,
            restored: false,
            display: Vec::new(),
            request_usage: HashMap::new(),
            pending_prompts: Vec::new(),
            pending_turn_origin: None,
            pending_turn_accepted_entry: None,
            pending_turn_ui: None,
            pending_images: Vec::new(),
            pending_steers: VecDeque::new(),
            last_user_ui: None,
            engine: Some(engine),
            history_phase: HistoryPhase::Ready,
            access_mode_explicitly_set: true,
            reasoning_effort_explicitly_set: true,
            model_explicitly_set: true,
            applied_config_version: 0,
            browser_suites: Vec::new(),
            // Members never mount browser suites; the explicit flag keeps
            // even an empty-mirror seed from the Ready projection out.
            browser_suites_explicitly_set: true,
            persisted_plan: None,
            title: None,
            goal_bridge: None,
            label: name,
            cwd_path: None,
            pending_events: Vec::new(),
            pending_engine_events: None,
            engine_generation: 0,
            extra_working_dirs: Vec::new(),
            tool_env: Default::default(),
        });
        handle.set_restore_ready(restore_ready);
        drain_engine_notices(handle.clone(), events, 0);
        handle
    }

    pub fn to_markdown(&self) -> String {
        let mut out = String::new();
        for m in &self.messages {
            let heading = match m.role {
                crate::language_model::Role::User => "## User",
                crate::language_model::Role::Assistant => "## Assistant",
                crate::language_model::Role::System => "## System",
            };
            out.push_str(heading);
            out.push_str("\n\n");
            for c in &m.content {
                match c {
                    MessageContent::Text(t) | MessageContent::Thinking { text: t, .. } => {
                        out.push_str(t);
                        out.push('\n');
                    }
                    MessageContent::Image { .. } => out.push_str("(image)\n"),
                    MessageContent::ToolUse(u) => {
                        out.push_str(&format!("```tool_use {}\n{}\n```\n", u.name, u.raw_input));
                    }
                    MessageContent::ToolResult(r) => {
                        out.push_str(&format!("```tool_result\n{}\n```\n", r.content));
                    }
                    MessageContent::Compaction(s) => {
                        out.push_str(&format!("```compaction\n{s}\n```\n"));
                    }
                }
            }
            out.push('\n');
        }
        out
    }

    // ── Thread duck-type: setters ──────────────────────────────────────────

    /// Last `UpdatePlan` snapshot mirrored from the engine (sidecar-backed):
    /// the rail's rebuild fallback once compaction has summarized the
    /// transcript's plan tool calls away.
    pub fn persisted_plan(&self) -> Option<&crate::plan::PlanSnapshot> {
        self.persisted_plan.as_ref()
    }

    /// The session's effective working directory (mirrored from the
    /// engine's `CwdChanged` events); `None` until the engine reports one.
    pub fn cwd_path(&self) -> Option<&str> {
        self.cwd_path.as_deref()
    }

    /// Toggle an opt-in browser tool suite (WebExplore) on or off.
    pub fn set_browser_suite(&mut self, suite: crate::engine::BrowserSuite, enable: bool) {
        self.browser_suites_explicitly_set = true;
        let changed = if enable {
            if self.browser_suites.contains(&suite) {
                false
            } else {
                self.browser_suites.push(suite);
                true
            }
        } else {
            let before = self.browser_suites.len();
            self.browser_suites.retain(|s| *s != suite);
            self.browser_suites.len() != before
        };
        // A landing thread parks the toggle in the mirror; `ensure_engine`
        // replays it when the engine materializes.
        if let Some(engine) = &self.engine {
            engine.set_browser_suite(suite, enable);
        }
        if changed {
            self.pending_events.push(ThreadEvent::BrowserSuitesChanged {
                suites: self.browser_suites.clone(),
            });
        }
    }

    /// The opt-in browser tool suites active on this thread; the workspace
    /// derives the composer chips from this mirror.
    pub fn browser_suites(&self) -> &[crate::engine::BrowserSuite] {
        &self.browser_suites
    }

    /// Move the session's working directory at any interaction state —
    /// the host-driven `SetCwd` path. Identity never follows the
    /// directory. A session nobody has interacted with yet relocates in
    /// place: its project binding moves with it (the sidebar groups it
    /// where the user is about to start) and the move rides the same
    /// durable `cwd_change` entry, which lands as the first row when the
    /// session materializes. An interacted session keeps its binding and
    /// only moves the working directory through that entry.
    pub fn set_cwd(&mut self, path: PathBuf) {
        if !self.has_interacted() {
            self.cwd = path.clone();
            self.project = Some(path.clone());
        }
        if let Some(engine) = &self.engine {
            engine.set_cwd(path);
        }
    }

    /// Creation-time project binding (the `new_in_project` path). A session
    /// nobody has interacted with yet may still relocate through `set_cwd`;
    /// an interacted one never re-binds.
    pub fn bind_at_creation(&mut self, dir: PathBuf) {
        self.cwd = dir.clone();
        self.project = Some(dir.clone());
        if self.engine.is_none() {
            // Landing thread: materialize a project-bound fresh engine in
            // one step (no orphaned pre-project session file).
            self.ensure_engine(Some(dir));
        }
    }

    /// Manual compaction (`/compact`): no-op while a turn is in flight (the
    /// kernel compacts an idle transcript only); the recap card lands via the
    /// engine's harness-event adaptation.
    pub fn compact(&mut self, custom_instructions: Option<String>) {
        if self.running {
            return;
        }
        if let Some(engine) = &self.engine {
            engine.compact(custom_instructions);
        }
    }

    pub fn set_access_mode(&mut self, mode: AccessMode) {
        if self.access_mode == mode {
            return;
        }
        self.access_mode = mode;
        // An explicit user choice must survive engine materialization: the
        // restore projection would otherwise overwrite it at `Ready`.
        self.access_mode_explicitly_set = true;
        if let Some(engine) = &self.engine {
            // The engine applies the mode to its gate and lands the durable
            // `access_mode_change` row; the chip reflects the change
            // immediately.
            engine.set_access_mode(mode);
        }
        self.pending_events
            .push(ThreadEvent::AccessModeChanged { mode });
    }
    /// Switch the sandbox network state (`networkAccess`). Lands on the
    /// live engine's gate immediately (a mid-turn switch governs the very
    /// next confined call) and mirrors on the facade. Nothing durable is
    /// written: the switch is session memory by design.
    pub fn set_network_access(&mut self, access: manox_harness::sandbox::NetworkAccess) {
        if self.network_access == access {
            return;
        }
        self.network_access = access;
        if let Some(engine) = &self.engine {
            engine.set_network_access(access);
        }
        self.pending_events
            .push(ThreadEvent::NetworkAccessChanged { access });
    }

    /// Deliver the user's answer for a pending interaction card
    /// (`AskUserQuestion`). Unknown ids are ignored.
    pub fn respond_authorization(
        &mut self,
        id: &str,
        response: crate::permission::ToolAuthorizationResponse,
    ) {
        if let Some(engine) = &self.engine {
            engine.respond_tool_authorization(id, response);
        }
        // The verdict clears the card: drop the sidebar attention bit once
        // nothing is parked. The gate entry is removed by the response, so
        // this reads the post-verdict set.
        if self.pending_auth_entries().is_empty() {
            self.note_store_pending_auth(false);
        }
    }

    /// Mirror this thread's running slot into the process store (the
    /// catalogue's `InProgress` source).
    fn note_store_running(&self, running: bool) {
        let Some(store) = crate::thread_store::try_global() else {
            return;
        };
        let id = self.id.0.clone();
        store.with_mut(|s| {
            if running {
                s.mark_running(&id);
            } else {
                s.mark_idle(&id);
            }
        });
    }

    /// Mirror the parked-authorization attention bit into the process store
    /// (the catalogue's `InputNeeded` source for rows this host never
    /// subscribed).
    fn note_store_pending_auth(&self, pending: bool) {
        let Some(store) = crate::thread_store::try_global() else {
            return;
        };
        let id = self.id.0.clone();
        store.with_mut(|s| s.mark_pending_auth(&id, pending));
    }

    /// Pending authorizations with their card metadata, so the workspace can
    /// re-surface a card after switching back to this thread.
    pub fn pending_auth_entries(&self) -> Vec<(String, crate::permission::PendingAuthMeta)> {
        self.engine
            .as_ref()
            .map(|e| e.pending_auth_entries())
            .unwrap_or_default()
    }

    /// Deliver the user's answer for a pending question card
    /// (`AskUserQuestion`). Unknown ids are ignored.
    pub fn respond_question(&mut self, id: &str, outcome: crate::questions::AskOutcome) {
        if let Some(engine) = &self.engine {
            engine.respond_question(id, outcome);
        }
    }

    /// Pending questions with their card metadata (the question seam's
    /// own registry), so the workspace can re-surface a card after a switch.
    pub fn pending_question_entries(&self) -> Vec<(String, crate::permission::PendingAuthMeta)> {
        self.engine
            .as_ref()
            .map(|e| e.pending_question_entries())
            .unwrap_or_default()
    }

    pub fn set_pinned(&mut self, pinned: bool) {
        self.pinned = pinned;
    }

    /// Whether THIS thread's next request can serve `model`: the engine's
    /// own registry snapshot when one is materialized (see
    /// [`crate::engine::EngineState::model_registry`]), else the process
    /// global — the registry a future engine will capture. Pure
    /// config/credential resolution; no HTTP client is built.
    pub fn preflight_model(&self, model: &HarnessModel) -> Result<(), String> {
        match &self.engine {
            Some(engine) => engine.preflight_model(model),
            None => crate::provider_glue::global()
                .preflight_stream(model)
                .map_err(|err| format!("{err:#}")),
        }
    }

    /// The draft-intent handshake at the request boundary. A NEW thread's
    /// picks live in the conversation's [`ConversationConfigSource`] row
    /// until something lands them; this diff applies them through the
    /// normal setters (model, reasoning effort, access mode) — the setters
    /// that land the durable journal rows — and announces each applied pick
    /// to the model as a harness-authored notice, inserted ahead of the
    /// message that triggered this request. Once a pick has landed its
    /// journal row, the journal is the authority this handshake no longer
    /// needs to answer for.
    ///
    /// The version watermark is what keeps an applied conversation silent.
    /// A thread is built with the picks its row already carries, so the
    /// first boundary's diff is empty and emits nothing; the watermark then
    /// records that the build's values are current, and a write that
    /// restates the same picks moves the version without a diff — hence
    /// without a notice.
    pub fn sync_object_config(&mut self) {
        let source = self.config_source();
        let version = source.config_version();
        if version == self.applied_config_version {
            return;
        }
        // A pick the row carries but that cannot resolve yet (a provider that
        // is not registered) leaves the watermark behind, so a later boundary
        // retries instead of dropping the user's choice for good.
        let mut settled = true;

        if let Some(model_ref) = source.model_ref() {
            match source.model() {
                Some(model) => {
                    let current = self.model.as_ref();
                    let changed =
                        !current.is_some_and(|m| m.provider == model.provider && m.id == model.id);
                    if changed {
                        self.set_model(model);
                        self.insert_config_notice(&format!(
                            "[harness] The model has been switched to {model_ref}."
                        ));
                    }
                }
                None => {
                    settled = false;
                    tracing::warn!(model = %model_ref, "conversation model pick unresolvable");
                }
            }
        }

        if let Some(mode) = source.access_mode()
            && mode != self.access_mode
        {
            self.set_access_mode(mode);
            self.insert_config_notice(&format!(
                "[harness] The access mode is now {}. Adjust your approach accordingly.",
                mode.wire()
            ));
        }

        if let Some(effort) = source.reasoning_effort() {
            let parsed = match effort.as_str() {
                "high" => Some(ReasoningEffort::High),
                "max" => Some(ReasoningEffort::Max),
                _ => None,
            };
            if let Some(effort_value) = parsed
                && effort_value != self.reasoning_effort
            {
                self.set_reasoning_effort(effort_value);
                self.insert_config_notice(&format!(
                    "[harness] The reasoning effort is now {effort}."
                ));
            }
        }

        if settled {
            self.applied_config_version = version;
        }
    }

    /// The conversation's configuration surface, keyed by this thread's id.
    fn config_source(&self) -> Arc<dyn manox_harness::ConversationConfigSource> {
        crate::conversation_config::ObjectConfigSource::for_session(self.id.0.clone())
    }

    /// One harness-authored configuration notice: a user-role message the
    /// renderer attributes to the harness (never a human stamp), landing
    /// ahead of the turn that triggered it.
    fn insert_config_notice(&mut self, text: &str) {
        let ui = MessageUiMetadata {
            author: Some(crate::message::MessageAuthor::Harness),
            ..Default::default()
        };
        self.insert_user_message_with_ui_metadata_no_sync(text.to_string(), Some(ui));
    }

    /// The raw insert the notice path uses — a notice must not re-enter the
    /// handshake (it carries no user will).
    fn insert_user_message_with_ui_metadata_no_sync(
        &mut self,
        text: String,
        ui: Option<MessageUiMetadata>,
    ) {
        let human = ui.as_ref().and_then(|u| u.author.as_ref()).is_none();
        let mut message = crate::message::Message::user(text.clone());
        message.ui = ui.clone();
        self.messages.push(message);
        self.pin_user_ui(&ui);
        self.stamp_interaction(human);
        self.pending_prompts.push(text);
        self.last_user_ui = ui;
    }

    /// Pick the model this thread runs on. The pick always reaches the engine
    /// — even one still assembling, where it lands as a queued switch — and
    /// sticks: no later `Ready` projection overwrites it.
    pub fn set_model(&mut self, model: HarnessModel) {
        let from = self.model.as_ref().map(|m| m.id.clone());
        let to = model.id.clone();
        self.model = Some(model.clone());
        self.model_explicitly_set = true;
        if let Some(engine) = &self.engine {
            engine.set_model(model);
        }
        self.pending_events
            .push(ThreadEvent::ModelChanged { from, to });
    }

    pub fn set_reasoning_effort(&mut self, effort: ReasoningEffort) {
        if self.reasoning_effort == effort {
            return;
        }
        self.reasoning_effort = effort;
        // An explicit user choice must survive engine materialization: the
        // restore projection would otherwise overwrite it at `Ready`.
        self.reasoning_effort_explicitly_set = true;
        if let Some(engine) = &self.engine {
            engine.set_thinking_level(Some(effort.wire_value().to_string()));
        }
        self.pending_events
            .push(ThreadEvent::ReasoningEffortChanged { effort });
    }

    pub fn set_archived(&mut self, archived: bool) {
        self.archived = archived;
    }
}

/// Drain a spawned engine's notice channel on the runtime, dispatching each
/// notice through the thread's `handle_notice` (re-homed onto the handle in a
/// later slice). Shared by `open` (engine present at construction) and
/// `ensure_engine` (landing materialization).
fn drain_engine_notices(
    handle: ThreadHandle,
    mut events: tokio::sync::mpsc::UnboundedReceiver<BackendNotice>,
    generation: u64,
) {
    crate::runtime::handle().spawn(async move {
        while let Some(notice) = events.recv().await {
            // The facade moved to another engine: this pump's remaining
            // notices describe a session nobody is looking at any more.
            if !handle.read(|t| t.engine_generation == generation) {
                break;
            }
            handle.handle_notice(notice);
        }
    });
}

/// Human-readable tool card title from the tool name + arguments. The
/// third parameter (manox's sub-agent description override) is unused by the
/// harness backend, which never spawns manox sub-agents.
pub fn tool_title(name: &str, args: &serde_json::Value, _desc: Option<&str>) -> String {
    crate::engine::adapt::tool_title(name, args)
}

/// Cap for the mechanical display-title prefix.
pub const TITLE_MAX_CHARS: usize = 40;

/// Mechanical display-title prefix: the input collapsed to one line and
/// capped at [`TITLE_MAX_CHARS`] Unicode characters with an ellipsis. Pure
/// computation for [`Thread::display_title`]'s fallback — never persisted.
fn initial_title(text: &str) -> Option<String> {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!collapsed.is_empty()).then(|| truncate_with_ellipsis(&collapsed, TITLE_MAX_CHARS))
}

fn truncate_with_ellipsis(text: &str, max_chars: usize) -> String {
    let count = text.chars().count();
    if count <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    format!("{}…", text.chars().take(keep).collect::<String>())
}

// Shared helpers the compact/estimation path calls with the same signature as
// the manox build. The harness backend owns its own context management, so the
// model-facing mapping is identity here and the pure helpers mirror the
// manox semantics.

/// The model-facing form of one content block. The kernel keeps blocks verbatim —
/// there is no manox envelope/compaction rewriting to undo.
pub fn model_facing_content(c: &MessageContent) -> MessageContent {
    c.clone()
}

impl Thread {
    pub fn pending_steer_ids(&self) -> Vec<String> {
        self.pending_steers.iter().cloned().collect()
    }

    pub fn cancel_pending_steer(&mut self, id: &str) -> bool {
        if let Some(pos) = self.pending_steers.iter().position(|s| s == id) {
            self.pending_steers.remove(pos);
            if let Some(engine) = &self.engine {
                engine.cancel_steer(id);
            }
            true
        } else {
            false
        }
    }

    /// Run a markdown prompt-macro turn (`/plugin:command args`): render the
    /// command body with `{{ arguments }}` substituted and send it as a user
    /// turn. The turn runs with the harness's full toolset (no per-command
    /// tool filter).
    pub fn submit_command(
        &mut self,
        name: &str,
        args: &str,
        ui: Option<MessageUiMetadata>,
    ) -> bool {
        // Global registry first (builtin < user < plugin-namespaced); a miss
        // falls through to the project layer under the thread's cwd, read
        // fresh per dispatch.
        let cmd = crate::command::global()
            .get(name)
            .cloned()
            .or_else(|| crate::command::resolve_project(&self.cwd, name).map(Arc::new));
        let Some(cmd) = cmd else {
            return false;
        };
        self.insert_slash_turn(cmd.render(args), ui);
        true
    }

    /// Run a skill turn: inject the named skill's body (description + body,
    /// the user's args appended) as the user message. The project layer under
    /// the thread's cwd resolves on a registry miss; `disable-model-invocation`
    /// skills stay reachable here — the flag hides them from the model, not
    /// from the user's slash.
    pub fn submit_skill(&mut self, key: &str, args: &str, ui: Option<MessageUiMetadata>) -> bool {
        let skill = crate::skill::global()
            .get(key)
            .cloned()
            .map(|arc| (*arc).clone())
            .or_else(|| crate::skill::resolve_project(&self.cwd, key));
        let Some(skill) = skill else {
            return false;
        };
        let rendered = crate::prompt::render(
            crate::prompt::PromptTemplate::SkillBody,
            &crate::prompt::SkillBodyData {
                description: (!skill.description.is_empty()).then(|| skill.description.clone()),
                body: skill.body.clone(),
                arguments: (!args.is_empty()).then(|| args.to_string()),
            },
        )
        .expect("skill body render");
        self.insert_slash_turn(rendered, ui);
        true
    }

    /// Run a built-in slash command (`/mode`, `/compact`, `/goal`) at the
    /// thread level — the headless twin of the gpui host's built-in command
    /// impls, sharing the name/alias set via [`crate::slash_builtins`].
    /// Returns `false` for names this layer does not own (`exit`/`new` are
    /// session-level and handled by the host; `/plan` is a built-in skill
    /// and rides [`Self::submit_skill`]). Prompt forms insert `args` as a
    /// user turn carrying the raw `/name args` display form, mirroring
    /// [`Self::submit_command`].
    pub fn run_slash_builtin(
        &mut self,
        name: &str,
        args: &str,
        ui: Option<MessageUiMetadata>,
    ) -> bool {
        match crate::slash_builtins::canonical_builtin(name).map(|meta| meta.name) {
            Some("mode") => {
                let trimmed = args.trim();
                if trimmed.is_empty() {
                    // No argument: toggle between the two tiers.
                    let next = match self.access_mode() {
                        AccessMode::Sandbox => AccessMode::FullAccess,
                        AccessMode::FullAccess => AccessMode::Sandbox,
                    };
                    self.set_access_mode(next);
                } else {
                    let (name, rest) = match trimmed.split_once(char::is_whitespace) {
                        Some((head, tail)) => (head, tail.trim()),
                        None => (trimmed, ""),
                    };
                    let parsed: Result<AccessMode, _> =
                        serde_json::from_value(serde_json::Value::String(name.to_string()));
                    match parsed {
                        Ok(mode) => {
                            self.set_access_mode(mode);
                            if !rest.is_empty() {
                                self.insert_slash_turn(rest.to_string(), ui);
                            }
                        }
                        Err(_) => {
                            self.pending_events.push(ThreadEvent::Error(anyhow::anyhow!(
                                "unknown access mode `{name}` (expected sandbox or full-access)"
                            )));
                        }
                    }
                }
                true
            }
            Some("compact") => {
                let trimmed = args.trim();
                let instructions = (!trimmed.is_empty()).then(|| trimmed.to_string());
                self.compact(instructions);
                true
            }
            Some("goal") => {
                self.run_goal_slash(args, ui);
                true
            }
            _ => false,
        }
    }

    /// `/goal` subcommand dispatch. Thread-state transitions mirror the gpui
    /// host's `GoalCommand`; the popover-only forms (bare `/goal`, bare
    /// `edit`/`replace`) are no-ops here — the webview surfaces goal state
    /// through its info card instead.
    fn run_goal_slash(&mut self, args: &str, ui: Option<MessageUiMetadata>) {
        let trimmed = args.trim();
        if let Some(objective) = trimmed.strip_prefix("replace ").map(str::trim) {
            if let Err(error) = self.replace_goal(
                objective.to_string(),
                None,
                None,
                crate::goal::GoalActor::User,
            ) {
                self.pending_events.push(ThreadEvent::Error(error));
            }
            return;
        }
        if let Some(objective) = trimmed.strip_prefix("edit ").map(str::trim) {
            let current = self.goal();
            let budget = current.as_ref().and_then(|goal| goal.token_budget);
            let max_rounds = current.as_ref().and_then(|goal| goal.max_rounds);
            if let Err(error) = self.edit_goal(
                objective.to_string(),
                budget,
                max_rounds,
                crate::goal::GoalActor::User,
            ) {
                self.pending_events.push(ThreadEvent::Error(error));
            }
            return;
        }
        if let Some(value) = trimmed.strip_prefix("budget ").map(str::trim) {
            let Some(goal) = self.goal() else {
                self.pending_events
                    .push(ThreadEvent::Error(anyhow::anyhow!("thread has no Goal")));
                return;
            };
            let budget = if matches!(value, "none" | "unlimited") {
                None
            } else {
                match value.parse::<u64>() {
                    Ok(value) => Some(value),
                    Err(error) => {
                        self.pending_events.push(ThreadEvent::Error(error.into()));
                        return;
                    }
                }
            };
            if let Err(error) = self.edit_goal(
                goal.objective,
                budget,
                goal.max_rounds,
                crate::goal::GoalActor::User,
            ) {
                self.pending_events.push(ThreadEvent::Error(error));
            }
            return;
        }
        if let Some(value) = trimmed.strip_prefix("rounds ").map(str::trim) {
            let Some(goal) = self.goal() else {
                self.pending_events
                    .push(ThreadEvent::Error(anyhow::anyhow!("thread has no Goal")));
                return;
            };
            let max_rounds = if matches!(value, "none" | "unlimited") {
                None
            } else {
                match value.parse::<u64>() {
                    Ok(value) => Some(value),
                    Err(error) => {
                        self.pending_events.push(ThreadEvent::Error(error.into()));
                        return;
                    }
                }
            };
            if let Err(error) = self.edit_goal(
                goal.objective,
                goal.token_budget,
                max_rounds,
                crate::goal::GoalActor::User,
            ) {
                self.pending_events.push(ThreadEvent::Error(error));
            }
            return;
        }
        match trimmed.to_lowercase().as_str() {
            "" | "edit" | "replace" | "rounds" => {}
            "clear" => {
                if let Err(error) = self.clear_goal(crate::goal::GoalActor::User) {
                    self.pending_events.push(ThreadEvent::Error(error));
                }
            }
            "pause" | "stop" => {
                if let Err(error) = self.set_goal_status(
                    crate::goal::GoalStatus::Paused,
                    Some(crate::goal::GoalBlockReason {
                        code: "user-paused".into(),
                        message: "paused by user".into(),
                    }),
                    crate::goal::GoalActor::User,
                ) {
                    self.pending_events.push(ThreadEvent::Error(error));
                }
            }
            "resume" => {
                if let Err(error) = self.set_goal_status(
                    crate::goal::GoalStatus::Active,
                    None,
                    crate::goal::GoalActor::User,
                ) {
                    self.pending_events.push(ThreadEvent::Error(error));
                }
            }
            _ => match self.set_goal(trimmed.to_string()) {
                Ok(()) => self.insert_slash_turn(trimmed.to_string(), ui),
                Err(error) => self.pending_events.push(ThreadEvent::Error(error)),
            },
        }
    }

    /// Insert a user turn and run it, persisting the compact `/name args`
    /// display form — the shared tail of registry and built-in slash turns.
    fn insert_slash_turn(&mut self, text: String, ui: Option<MessageUiMetadata>) {
        let ordinal = self.user_prompt_ordinal();
        let display = ui.as_ref().and_then(|ui| ui.display_text.clone());
        self.insert_user_message_with_ui_metadata(text, ui);
        self.persist_registry_display(ordinal, display);
        self.run_turn();
    }

    /// The ordinal the next inserted user prompt will occupy among user-role
    /// prompt messages — the sidecar key for its compact display form. The
    /// count runs over the mirrored transcript (`self.messages`), which
    /// matches the session's `AgentMessage::User` entries: tool results
    /// and bash records are separate variants and never consume an ordinal.
    fn user_prompt_ordinal(&self) -> usize {
        self.messages
            .iter()
            .filter(|m| {
                m.role == Role::User && m.provenance == crate::message::MessageProvenance::User
            })
            .count()
    }

    /// Persist a registry turn's compact display form (`/key args`) in the
    /// session sidecar. The transcript stores only the expanded
    /// macro/skill body, so the sidecar is what lets `engine::sync_history`
    /// restore the send-time bubble after a reload. Fire-and-forget: a lost
    /// write only narrows the reload window, the live bubble is unaffected.
    fn persist_registry_display(&self, ordinal: usize, display: Option<String>) {
        let Some(display) = display else {
            return;
        };
        let Some(sessions_dir) = crate::paths::manox_config_dir()
            .ok()
            .map(|dir| dir.join("sessions"))
        else {
            return;
        };
        let Some(session_path) = self.active_session_path() else {
            return;
        };
        persist_registry_display_spawn(sessions_dir, session_path, ordinal, display);
    }

    /// Pin the authorship of the user turn just inserted so `run_turn`
    /// hands it to the engine and the journal row carries it. Only a
    /// message an agent authored needs the pin; a human row clears any stale
    /// one, and so does an unattributed insert.
    fn pin_user_ui(&mut self, ui: &Option<MessageUiMetadata>) {
        self.pending_turn_ui = ui.as_ref().and_then(|ui| {
            ui.author
                .as_ref()
                .map(|author| manox_harness::session::UserEntryUi {
                    author: author.routing().to_string(),
                    peer: ui.peer,
                    display_text: ui.display_text.clone(),
                })
        });
    }

    /// Advance the session's interaction stamp — the sidebar's only recency
    /// key. The stamp moves exactly when a human speaks to the thread (a
    /// prompt or a steer), so assistant output, tool results, injected agent
    /// turns and sidecar flags can never float the row on their own. A
    /// user-role message with no `author` is human input by the
    /// `MessageUiMetadata::author` contract. Fire-and-forget: the send path
    /// already refreshes the list, so this write never rides a rescan.
    fn stamp_interaction(&self, human: bool) {
        if !human {
            return;
        }
        let Some(sessions_dir) = crate::paths::manox_config_dir()
            .ok()
            .map(|dir| dir.join("sessions"))
        else {
            return;
        };
        let Some(session_path) = self.active_session_path() else {
            return;
        };
        // The object row's materialization stamp: the conversation actually
        // happened the moment a human spoke to it (the ordering key and the
        // draft-refill boundary in one write, draft cleared with it).
        if let Some(objects) = crate::object_store::ObjectStore::try_global() {
            objects.mark_human_message(&self.id.0, chrono::Utc::now().timestamp());
        }
        persist_interaction_spawn(sessions_dir, session_path, chrono::Utc::now().timestamp());
    }

    /// Stamp the session's settle time — the read rule's first input. The
    /// store note flips the driving process's sidebar at once; the sidecar
    /// write is what every other process (and the next boot) reads, max on
    /// disk so a peer's fresher stamp survives. Unconditional: a subagent
    /// session's sidecar gains a stamp no sidebar ever renders (the scan
    /// skips subagent journals), which is cheaper than misjudging a main
    /// session and silently losing its unread.
    ///
    /// Ordering contract the clients lean on: this runs at the TOP of the
    /// `Settled` arm, before `TurnFinished` is pushed — a viewer that
    /// reacts to the turn's end already sees the stamp, so its view
    /// declaration lands at or after the settle (derive reads it as
    /// viewed). A turn the process DIED during has no settle stamp at all
    /// (recovery closes it at the fold level, no notice fires): that turn
    /// never lights the badge — known, accepted edge.
    fn stamp_settled(&self) {
        let at = chrono::Utc::now().timestamp();
        if let Some(store) = crate::thread_store::try_global() {
            let id = self.id.0.clone();
            store.with_mut(|s| {
                s.note_settled(&id, at);
            });
        }
        let Some(sessions_dir) = crate::paths::manox_config_dir()
            .ok()
            .map(|dir| dir.join("sessions"))
        else {
            return;
        };
        let Some(session_path) = self.active_session_path() else {
            return;
        };
        persist_settled_spawn(sessions_dir, session_path, at);
    }

    /// Whether the harness backend restored an existing session at startup.
    pub fn restored(&self) -> bool {
        self.restored
    }

    /// The session file the backend currently drives. `None` while the engine
    /// is not materialized (a landing thread).
    pub fn active_session_path(&self) -> Option<PathBuf> {
        self.engine.as_ref().and_then(|e| e.active_session_path())
    }

    /// The sessions the backend can list (sidebar source), newest first.
    pub fn session_list(&self) -> Vec<crate::db::ThreadSummary> {
        self.engine
            .as_ref()
            .map(|e| e.session_list())
            .unwrap_or_default()
    }

    /// Re-point the backend at an existing session file.
    pub fn open_session(&mut self, path: PathBuf) {
        if let Some(engine) = &self.engine {
            engine.open_session(path);
        }
        self.running = false;
    }

    /// History-loading state (see `HistoryPhase`).
    pub fn history_phase(&self) -> HistoryPhase {
        self.history_phase
    }
}

fn persist_registry_display_spawn(
    sessions_dir: PathBuf,
    session_path: PathBuf,
    ordinal: usize,
    display: String,
) -> tokio::task::JoinHandle<()> {
    crate::runtime::handle().spawn(async move {
        if let Err(err) =
            manox_harness::session_meta::update(&sessions_dir, &session_path, |meta| {
                meta.registry_displays.insert(ordinal, display);
            })
            .await
        {
            tracing::warn!(error = %err, "failed to persist registry display text");
        }
    })
}

/// Stamp the session's last human interaction in the sidecar. The per-session
/// write lock in `session_meta::update` keeps it race-free against the sibling
/// sidecar writers (displays, flags).
fn persist_interaction_spawn(
    sessions_dir: PathBuf,
    session_path: PathBuf,
    at: i64,
) -> tokio::task::JoinHandle<()> {
    crate::runtime::handle().spawn(async move {
        if let Err(err) =
            manox_harness::session_meta::update(&sessions_dir, &session_path, |meta| {
                meta.interacted_at = Some(at);
            })
            .await
        {
            tracing::warn!(error = %err, "failed to persist the interaction stamp");
        }
    })
}

/// Stamp the session's last settle in the sidecar — the read rule's durable
/// input, written by the process that ran the turn. Max on disk: concurrent
/// writers converge without ordering assumptions.
fn persist_settled_spawn(
    sessions_dir: PathBuf,
    session_path: PathBuf,
    at: i64,
) -> tokio::task::JoinHandle<()> {
    crate::runtime::handle().spawn(async move {
        if let Err(err) =
            manox_harness::session_meta::update(&sessions_dir, &session_path, |meta| {
                meta.last_settled_at = Some(meta.last_settled_at.map_or(at, |prev| prev.max(at)));
            })
            .await
        {
            tracing::warn!(error = %err, "failed to persist the settle stamp");
        }
    })
}

impl Drop for Thread {
    fn drop(&mut self) {
        // The engine owns the actor; ask it to close gracefully. If the
        // channel is already gone the actor exited on its own. A landing
        // thread has no engine to shut down.
        if let Some(engine) = &self.engine {
            engine.shutdown();
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A scripted engine for facade-contract tests: returns the injected
    /// authoritative history, records the mode/effort it was handed.
    pub(crate) struct FakeEngine {
        history: Vec<Message>,
        shutdown_calls: AtomicUsize,
        abort_calls: AtomicUsize,
        access_mode: Mutex<Option<AccessMode>>,
        thinking_level: Mutex<Option<String>>,
        /// Recorded `run` calls: (prompt, images) pairs.
        runs: Mutex<Vec<(String, Vec<manox_harness::types::ContentBlock>)>>,
        /// Recorded `persist_plan_snapshot` calls (serialized snapshots).
        plan_persists: Mutex<Vec<Option<serde_json::Value>>>,
        /// Recorded `steer` calls (the mid-run injection texts).
        steers: Mutex<Vec<String>>,
        /// Recorded `run_with_origin` authorship pins.
        uis: Mutex<Vec<Option<manox_harness::session::UserEntryUi>>>,
        /// The session file the facade reports as active — the stamp writes
        /// need a real path to target.
        session_path: Mutex<Option<PathBuf>>,
    }

    impl FakeEngine {
        /// Empty-history engine for cross-module facade tests (team layer).
        pub(crate) fn new() -> Self {
            Self {
                history: Vec::new(),
                shutdown_calls: AtomicUsize::new(0),
                abort_calls: AtomicUsize::new(0),
                access_mode: Mutex::new(None),
                thinking_level: Mutex::new(None),
                runs: Mutex::new(Vec::new()),
                plan_persists: Mutex::new(Vec::new()),
                steers: Mutex::new(Vec::new()),
                uis: Mutex::new(Vec::new()),
                session_path: Mutex::new(None),
            }
        }

        pub(crate) fn set_session_path(&self, path: PathBuf) {
            *self.session_path.lock().unwrap() = Some(path);
        }
    }
    impl ThreadEngine for FakeEngine {
        fn persist_plan_snapshot(&self, snapshot: Option<serde_json::Value>) {
            self.plan_persists.lock().unwrap().push(snapshot);
        }

        fn is_running(&self) -> bool {
            false
        }

        fn history(&self) -> Vec<HistoryEntry> {
            self.history
                .clone()
                .into_iter()
                .map(HistoryEntry::Message)
                .collect()
        }

        fn request_token_usage(&self) -> HashMap<String, TokenUsage> {
            HashMap::new()
        }

        fn model(&self) -> Option<HarnessModel> {
            None
        }

        fn run(&self, prompt: String, images: Vec<manox_harness::types::ContentBlock>) {
            self.runs.lock().unwrap().push((prompt, images));
        }

        fn run_with_origin(
            &self,
            prompt: String,
            images: Vec<manox_harness::types::ContentBlock>,
            _origin: Option<String>,
            _accepted_entry: Option<String>,
            ui: Option<manox_harness::session::UserEntryUi>,
        ) {
            self.uis.lock().unwrap().push(ui);
            self.run(prompt, images);
        }

        fn steer(
            &self,
            text: String,
            _images: Vec<manox_harness::types::ContentBlock>,
            _message_id: Option<String>,
        ) -> String {
            self.steers.lock().unwrap().push(text);
            String::new()
        }

        fn cancel_steer(&self, _id: &str) -> bool {
            false
        }

        fn abort(&self) {
            self.abort_calls.fetch_add(1, Ordering::Relaxed);
        }

        fn set_model(&self, _model: HarnessModel) {}

        fn set_thinking_level(&self, level: Option<String>) {
            *self.thinking_level.lock().unwrap() = level;
        }

        fn open_session(&self, _path: PathBuf) {}

        fn set_cwd(&self, _path: PathBuf) {}

        fn active_session_path(&self) -> Option<PathBuf> {
            self.session_path.lock().unwrap().clone()
        }

        fn session_list(&self) -> Vec<crate::db::ThreadSummary> {
            Vec::new()
        }

        fn shutdown(&self) {
            self.shutdown_calls.fetch_add(1, Ordering::SeqCst);
        }

        fn set_access_mode(&self, mode: AccessMode) {
            *self.access_mode.lock().unwrap() = Some(mode);
        }
    }

    /// Construct a `Thread` facade directly (no actor) with the given
    /// history-loading phase and engine, so the notice-contract tests below
    /// exercise `handle_notice` in isolation.
    pub(crate) fn thread_with_engine(
        phase: HistoryPhase,
        engine: Arc<dyn ThreadEngine>,
    ) -> ThreadHandle {
        thread_with_engine_id(phase, engine, "test-thread")
    }

    /// [`thread_with_engine`] with the conversation id spelled out. The
    /// object-store handshake reads its row by the thread's own id out of a
    /// PROCESS-GLOBAL store, so a test that writes a config row must own an
    /// id no sibling test's thread shares — otherwise a parallel test's turn
    /// picks the row up and reports a change it never made.
    pub(crate) fn thread_with_engine_id(
        phase: HistoryPhase,
        engine: Arc<dyn ThreadEngine>,
        id: &str,
    ) -> ThreadHandle {
        ThreadHandle::new(Thread {
            id: ThreadId(id.to_string()),
            cwd: PathBuf::from("/tmp"),
            project: None,
            model: None,
            access_mode: AccessMode::default(),
            network_access: manox_harness::sandbox::NetworkAccess::default(),
            messages: Vec::new(),
            reasoning_effort: ReasoningEffort::default(),
            pinned: false,
            archived: false,
            running: false,
            restored: false,
            display: Vec::new(),
            request_usage: HashMap::new(),
            pending_prompts: Vec::new(),
            pending_turn_origin: None,
            pending_turn_accepted_entry: None,
            pending_turn_ui: None,
            pending_images: Vec::new(),
            pending_steers: VecDeque::new(),
            last_user_ui: None,
            engine: Some(engine),
            history_phase: phase,
            access_mode_explicitly_set: false,
            reasoning_effort_explicitly_set: false,
            model_explicitly_set: false,
            applied_config_version: 0,
            browser_suites: Vec::new(),
            browser_suites_explicitly_set: false,
            persisted_plan: None,
            title: None,
            label: "lead".into(),
            goal_bridge: None,
            cwd_path: None,
            pending_events: Vec::new(),
            pending_engine_events: None,
            engine_generation: 0,
            extra_working_dirs: Vec::new(),
            tool_env: Default::default(),
        })
    }

    #[test]
    fn access_mode_maps_i64_roundtrip() {
        // 1 = sandbox, 2 = full access; every other value (including 0)
        // lands on the bounded default.
        assert_eq!(AccessMode::from_i64(1), AccessMode::Sandbox);
        assert_eq!(AccessMode::from_i64(2), AccessMode::FullAccess);
        assert_eq!(AccessMode::Sandbox.as_i64(), 1);
        assert_eq!(AccessMode::FullAccess.as_i64(), 2);
        assert_eq!(AccessMode::from_i64(-1), AccessMode::default());
        assert_eq!(AccessMode::from_i64(0), AccessMode::default());
        assert_eq!(AccessMode::from_i64(3), AccessMode::default());
        // Wire names are the kebab sidecar values.
        assert_eq!(
            serde_json::to_value(AccessMode::FullAccess).unwrap(),
            serde_json::json!("full-access")
        );
        assert_eq!(
            serde_json::from_value::<AccessMode>(serde_json::json!("sandbox")).unwrap(),
            AccessMode::Sandbox
        );
    }

    /// Persistence must dispatch through Manox's process-global runtime even
    /// when no Tokio reactor is entered on the calling thread. Kept a plain
    /// `#[test]` (not `#[tokio::test]`) on purpose: entering a reactor here
    /// would defeat the very condition under test.
    #[test]
    fn registry_display_persistence_dispatches_off_runtime() {
        crate::runtime::init_hermetic_for_test();

        let dir = tempfile::tempdir().unwrap();
        let session_path = dir.path().join("session.jsonl");
        let sessions_dir = dir.path().to_path_buf();
        let display = "/gitwork:deliver fast".to_string();

        let result = std::panic::catch_unwind(|| {
            persist_registry_display_spawn(sessions_dir.clone(), session_path.clone(), 0, display)
        });
        let task = result.expect("dispatching from the GPUI thread must not require a reactor");
        crate::runtime::handle().block_on(task).unwrap();

        let meta = crate::runtime::handle()
            .block_on(manox_harness::session_meta::load(
                &sessions_dir,
                &session_path,
            ))
            .unwrap();
        assert_eq!(
            meta.registry_displays.get(&0).map(String::as_str),
            Some("/gitwork:deliver fast")
        );
    }

    /// `LiveHistory` re-mirrors the engine's live transcript into `messages`
    /// (the switch-back rebuild reads the mirror) without emitting a UI
    /// event; an actor-initiated `TurnStarted` (idle wakeup, plan-approval
    /// seed) flips the running flag so a switch-away parks the thread instead
    /// of dropping it mid-run, and `Settled` clears it.
    #[tokio::test]
    async fn live_history_refreshes_mirror_and_actor_turn_started_sets_running() {
        let engine = Arc::new(FakeEngine {
            history: vec![Message::assistant(vec![MessageContent::Text(
                "partial answer".into(),
            )])],
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        // Mid-run mirror refresh: the live partial lands in `messages`.
        thread.handle_notice(BackendNotice::LiveHistory);
        thread.read(|t| {
            assert_eq!(t.messages.len(), 1);
            assert!(matches!(
                &t.messages[0].content[0],
                MessageContent::Text(text) if text == "partial answer"
            ));
            assert!(!t.is_running());
        });

        // Actor-initiated run start mirrors onto the facade running flag.
        thread.handle_notice(BackendNotice::Event(Box::new(ThreadEvent::TurnStarted)));
        thread.read(|t| assert!(t.is_running()));

        // Settlement releases the slot (and refreshes the mirror).
        thread.handle_notice(BackendNotice::Settled {
            cancelled: false,
            failed: false,
            steered: Vec::new(),
            stranded: Vec::new(),
        });
        thread.read(|t| assert!(!t.is_running()));
    }

    /// The headless slash router drives the same thread state the gpui host
    /// toggles: permission mode, compact, and goal lifecycle. `/plan` is not
    /// owned here — it is a built-in skill (`plan_slash_rides_the_builtin_skill`).
    #[tokio::test]
    async fn run_slash_builtin_mode_compact_and_unowned() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());

        assert!(thread.with_mut(|t| t.run_slash_builtin("mode", "", None)));
        thread.read(|t| assert_eq!(t.access_mode(), AccessMode::FullAccess));
        // Named form sets the mode directly; the toggle flips back.
        assert!(thread.with_mut(|t| t.run_slash_builtin("mode", "sandbox", None)));
        thread.read(|t| assert_eq!(t.access_mode(), AccessMode::Sandbox));
        assert!(thread.with_mut(|t| t.run_slash_builtin("compact", "focus", None)));
        assert!(thread.with_mut(|t| t.run_slash_builtin("goal", "clear", None)));

        // Session-level commands, `/plan` (a skill, not a builtin), and
        // unknowns are not owned here.
        assert!(!thread.with_mut(|t| t.run_slash_builtin("exit", "", None)));
        assert!(!thread.with_mut(|t| t.run_slash_builtin("quit", "", None)));
        assert!(!thread.with_mut(|t| t.run_slash_builtin("new", "", None)));
        assert!(!thread.with_mut(|t| t.run_slash_builtin("plan", "", None)));
        assert!(!thread.with_mut(|t| t.run_slash_builtin("nope", "", None)));
    }

    /// `/plan` rides the generic skill path: the builtin `plan` skill renders
    /// its contract, appends the user's arguments, and runs one turn under
    /// the raw `/plan args` display form.
    #[tokio::test]
    async fn plan_slash_rides_the_builtin_skill() {
        crate::skill::init();
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        let ui = MessageUiMetadata {
            display_text: Some("/plan fix it".into()),
            ..Default::default()
        };
        assert!(thread.with_mut(|t| t.submit_skill("plan", "fix it", Some(ui))));
        let runs = engine.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "the skill body runs as one turn");
        assert!(
            runs[0].0.contains("fix it"),
            "the user's arguments ride the rendered skill body"
        );
        drop(runs);
        thread.read(|t| {
            let last = t.messages().last().expect("turn message inserted");
            assert_eq!(
                last.ui.as_ref().and_then(|ui| ui.display_text.as_deref()),
                Some("/plan fix it")
            );
        });
    }

    #[tokio::test]
    async fn live_history_reattaches_ui_metadata_to_prompt_not_tool_result() {
        let engine = Arc::new(FakeEngine {
            history: vec![
                Message::user("expanded registry prompt".to_string()),
                Message::user_with_content(vec![MessageContent::ToolResult(
                    crate::language_model::LanguageModelToolResult {
                        tool_use_id: "tu_1".into(),
                        tool_name: "Read".into(),
                        is_error: false,
                        content: "done".into(),
                    },
                )]),
            ],
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata(
                "expanded registry prompt".to_string(),
                Some(MessageUiMetadata {
                    display_text: Some("/gitwork:deliver fast".to_string()),
                    author: Some(crate::message::MessageAuthor::Harness),
                    ..Default::default()
                }),
            );
        });
        thread.handle_notice(BackendNotice::LiveHistory);

        thread.read(|t| {
            assert_eq!(
                t.messages[0]
                    .ui
                    .as_ref()
                    .and_then(|ui| ui.display_text.as_deref()),
                Some("/gitwork:deliver fast")
            );
            assert!(
                t.messages[1].ui.is_none(),
                "tool-result user messages must not inherit prompt UI metadata"
            );
            // `display_history` is the conversation's rebuild surface: it must
            // carry the same send-time chrome as the mirrored messages, or an
            // injected turn reads as human input until the sidecar lands.
            let HistoryEntry::Message(display_prompt) = &t.display_history()[0] else {
                panic!("first display entry is the prompt message");
            };
            assert_eq!(
                display_prompt.ui.as_ref().and_then(|ui| ui.author.as_ref()),
                Some(&crate::message::MessageAuthor::Harness),
                "the display mirror keeps the injected turn's attribution"
            );
        });
    }

    /// The sidebar's recency key moves on a human prompt/steer and on nothing
    /// else: an agent-authored user-role message (a peer delivery, a plan seed)
    /// must leave the stamp untouched, or background traffic would float rows.
    #[tokio::test]
    async fn human_turns_stamp_the_interaction_key_and_agent_turns_do_not() {
        crate::runtime::init_hermetic_for_test();
        let sessions = crate::paths::manox_config_dir().unwrap().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();

        let human_session = sessions.join("human-stamp.jsonl");
        let agent_session = sessions.join("agent-stamp.jsonl");
        std::fs::write(&human_session, "").unwrap();
        std::fs::write(&agent_session, "").unwrap();

        let engine = Arc::new(FakeEngine::new());
        engine.set_session_path(human_session.clone());
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| t.insert_user_message_with_ui_metadata("a human prompt".into(), None));
        let stamped = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Some(at) = manox_harness::session_meta::load(&sessions, &human_session)
                    .await
                    .unwrap()
                    .interacted_at
                {
                    return at;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("a human prompt never stamped the interaction key");
        assert!(stamped > 0, "the stamp must be a real timestamp");

        // An agent-authored user turn: the authorship is pinned for the next
        // run (a journal fact), never written to the sidecar, and never an
        // interaction.
        let engine = Arc::new(FakeEngine::new());
        engine.set_session_path(agent_session.clone());
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata(
                "[from lead] report".into(),
                Some(MessageUiMetadata {
                    author: Some(crate::message::MessageAuthor::Lead),
                    peer: true,
                    display_text: Some("report".into()),
                    ..Default::default()
                }),
            );
            t.run_turn();
        });
        let pinned = engine.uis.lock().unwrap().last().cloned();
        assert_eq!(
            pinned,
            Some(Some(manox_harness::session::UserEntryUi {
                author: "lead".into(),
                peer: true,
                display_text: Some("report".into()),
            })),
            "the turn hands the row's authorship to the engine"
        );
        // The sidecar keeps only the remaining chrome (registry display
        // forms); attribution has no field left to land in.
        thread.with_mut(|t| t.persist_registry_display(0, Some("/healthz".into())));
        let sidecar = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                let meta = manox_harness::session_meta::load(&sessions, &agent_session)
                    .await
                    .unwrap();
                if !meta.registry_displays.is_empty() {
                    return meta;
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the registry display never landed");
        assert!(
            sidecar.interacted_at.is_none(),
            "an agent-authored turn must not move the recency key"
        );
        let wire = serde_json::to_value(&sidecar).unwrap();
        assert_eq!(
            wire["registry_displays"]["0"],
            serde_json::json!("/healthz"),
            "the sidecar still carries the registry display form: {wire}"
        );
        assert!(
            wire.get("user_attributions").is_none(),
            "the sidecar carries no attribution: {wire}"
        );
    }

    fn png_image(data: &str) -> MessageContent {
        MessageContent::Image {
            data: data.to_string(),
            mime_type: "image/png".to_string(),
        }
    }

    /// Images ride the prompt's own user message. `run_turn` must
    /// hand the queued text AND the queued images to the engine in one turn,
    /// draining both queues.
    /// The object-store handshake: a row whose model pick differs from the
    /// thread's applied model applies the pick and lands the harness
    /// notice AHEAD of the message that triggered the request. A row that
    /// restates the current picks inserts nothing.
    #[tokio::test]
    async fn object_store_config_changes_apply_with_a_notice() {
        // The store at a scratch path; no row for this thread at first.
        // The guard serializes against the object-store suite's own tests —
        // both swap the process-global connection.
        let _lock = crate::object_store::TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        crate::object_store::set_path_for_test(Some(dir.path().join("objects.db")));
        crate::object_store::init();
        let store = crate::object_store::ObjectStore;

        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine_id(HistoryPhase::Ready, engine.clone(), "cfg-handshake");
        let sid = "cfg-handshake".to_string();

        // Restating nothing (no row): the insert path is inert.
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata("first".to_string(), None);
        });
        assert_eq!(thread.read(|t| t.messages.len()), 1);

        // A row with a changed access pick: applied + noticed, in order.
        store.create_conversation(&sid, None);
        store.set_access_mode(&sid, Some("full-access"));
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata("second".to_string(), None);
        });
        let applied = *engine.access_mode.lock().unwrap();
        assert_eq!(applied, Some(AccessMode::FullAccess));
        let texts: Vec<String> = thread.read(|t| {
            t.messages
                .iter()
                .map(|m| match m.content.first() {
                    Some(MessageContent::Text(t)) => t.clone(),
                    _ => String::new(),
                })
                .collect()
        });
        assert!(
            texts[1].contains("[harness] The access mode is now full-access"),
            "the notice lands ahead of the triggering message: {texts:?}"
        );
        assert_eq!(texts[2], "second");
        // No further row change: the next insert adds nothing.
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata("third".to_string(), None);
        });
        assert_eq!(thread.read(|t| t.messages.len()), 4);

        crate::object_store::set_path_for_test(None);
    }

    /// The special project's initial-cwd policy: derived from the
    /// conversation id, and created on demand — a conversation that is never
    /// spoken to leaves nothing behind, and a reopen reuses the same
    /// directory instead of minting a sibling.
    #[test]
    fn a_project_less_conversation_gets_its_own_workspace() {
        let id = ThreadId(format!("policy-{}", uuid::Uuid::new_v4()));
        let workspace = Thread::unfiled_cwd(&id);
        assert_eq!(workspace, crate::paths::unfiled_workspace(&id.0));
        assert!(workspace.is_dir(), "materializing the session creates it");
        assert_eq!(Thread::unfiled_cwd(&id), workspace, "a reopen reuses it");
        let _ = std::fs::remove_dir_all(&workspace);
    }

    /// The version watermark: a write that restates the picks the thread
    /// already holds moves the row's version but changes nothing the model
    /// could act on, so no notice is inserted. The value diff alone would
    /// also stay silent here, so this pins the watermark's own half of the
    /// contract — the boundary may skip a read it does not need, and must
    /// not invent a change to justify having looked.
    #[tokio::test]
    async fn a_restated_pick_inserts_no_notice() {
        let _lock = crate::object_store::TEST_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = tempfile::tempdir().unwrap();
        crate::object_store::set_path_for_test(Some(dir.path().join("objects.db")));
        crate::object_store::init();
        let store = crate::object_store::ObjectStore;

        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine_id(HistoryPhase::Ready, engine.clone(), "restated");
        let sid = "restated".to_string();
        store.create_conversation(&sid, None);
        store.set_access_mode(&sid, Some(AccessMode::FullAccess.wire()));
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata("first".to_string(), None);
        });
        assert_eq!(
            thread.read(|t| t.messages.len()),
            2,
            "the pick lands with its notice ahead of the message"
        );

        // The same pick again: the version moves, the observable value does not.
        store.set_access_mode(&sid, Some(AccessMode::FullAccess.wire()));
        thread.with_mut(|t| {
            t.insert_user_message_with_ui_metadata("second".to_string(), None);
        });
        assert_eq!(
            thread.read(|t| t.messages.len()),
            3,
            "a re-statement adds the message alone, with no notice"
        );

        crate::object_store::set_path_for_test(None);
    }

    #[tokio::test]
    async fn run_turn_drains_pending_text_and_images() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| {
            t.insert_user_message_with_content_and_ui_metadata(
                vec![
                    MessageContent::Text("look at these".to_string()),
                    png_image("aW1hZ2Ux"),
                    png_image("aW1hZ2Uy"),
                ],
                None,
            );
            t.run_turn();
        });
        let runs = engine.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "exactly one turn ran");
        let (prompt, images) = &runs[0];
        assert_eq!(prompt, "look at these");
        assert_eq!(images.len(), 2, "both images ride the turn");
        drop(runs);
        thread.read(|t| {
            assert!(t.pending_prompts.is_empty(), "text queue drained");
            assert!(t.pending_images.is_empty(), "image queue drained");
        });
    }

    #[tokio::test]
    async fn sailor_completed_notice_injects_peer_message_and_fires_turn() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.handle_notice(BackendNotice::SteerDelivered {
            from: manox_harness::steer_bus::AgentId::Subagent("sailor-1".into()),
            reason: manox_harness::steer_bus::SteerReason::Complete,
            payload: manox_harness::steer_bus::SteerPayload {
                text: "PR #601 LGTM".into(),
            },
        });
        let runs = engine.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "the Sailor completion fired one turn");
        assert!(
            runs[0].0.contains("PR #601 LGTM"),
            "final text rode the prompt: {:?}",
            runs[0].0
        );
        drop(runs);
        let has_user = thread.read(|t| {
            t.messages
                .iter()
                .any(|m| matches!(m.role, crate::language_model::Role::User))
        });
        assert!(has_user, "a user message was injected for the completion");
    }

    /// Round-8 regression: a Sailor report arriving while the Captain's turn
    /// is RUNNING must inject as a steer (absorbed at the run's next safe
    /// join point) — NOT queue as a peer message, which strands the report
    /// until the turn settles (five Sailor failures sat unseen for 20+
    /// minutes while the Captain kept working).
    #[tokio::test]
    async fn sailor_report_mid_run_injects_as_steer_not_peer_turn() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        // The Captain's turn is in flight.
        thread.handle_notice(BackendNotice::Event(Box::new(ThreadEvent::TurnStarted)));
        thread.handle_notice(BackendNotice::SteerDelivered {
            from: manox_harness::steer_bus::AgentId::Subagent("review-kernel".into()),
            reason: manox_harness::steer_bus::SteerReason::Complete,
            payload: manox_harness::steer_bus::SteerPayload {
                text: "SUBAGENT FAILED: http 402 Insufficient Balance".into(),
            },
        });
        {
            let steers = engine.steers.lock().unwrap();
            assert_eq!(
                steers.len(),
                1,
                "the mid-run report must inject exactly one steer"
            );
            assert!(
                steers[0].contains("[review-kernel]"),
                "the steer identifies its sender: {:?}",
                steers[0]
            );
            assert!(
                steers[0].contains("http 402"),
                "the steer carries the report body: {:?}",
                steers[0]
            );
        }
        let runs = engine.runs.lock().unwrap();
        assert!(
            runs.is_empty(),
            "no peer-message turn may fire while the Captain is running"
        );
    }

    /// An image-only insert (no text) still starts a turn — the guard keys on
    /// BOTH queues being empty, so the engine receives an empty prompt plus
    /// the image (the kernel pushes the empty text block).
    #[tokio::test]
    async fn run_turn_image_only_insert_still_starts_turn() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| {
            t.insert_user_message_with_content_and_ui_metadata(vec![png_image("aW1hZ2Ux")], None);
            t.run_turn();
        });
        let runs = engine.runs.lock().unwrap();
        assert_eq!(runs.len(), 1, "image-only turn ran");
        let (prompt, images) = &runs[0];
        assert_eq!(prompt, "", "no text was queued");
        assert_eq!(images.len(), 1);
    }

    /// With neither text nor images pending, `run_turn` is a no-op.
    #[tokio::test]
    async fn run_turn_noop_when_nothing_pending() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| t.run_turn());
        assert!(engine.runs.lock().unwrap().is_empty(), "no turn ran");
    }

    /// The race-fix contract: `Ready` — regardless of preview batches that
    /// may have streamed before it — replaces the mirror with the engine's
    /// authoritative history and clears `Loading`, so the workspace leaves
    /// the spinner and re-enables input.
    #[tokio::test]
    async fn ready_replaces_preview_with_authoritative_history_and_clears_loading() {
        let engine = Arc::new(FakeEngine {
            history: vec![Message::user("authoritative".to_string())],
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        // Simulate a preview batch that landed before the authoritative sync.
        thread.with_mut(|t| {
            t.messages = vec![Message::user("preview-only".to_string())];
        });
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        let (phase, texts) = thread.read(|t| {
            let texts: Vec<String> = t
                .messages()
                .iter()
                .filter_map(|m| match &m.content[0] {
                    MessageContent::Text(s) => Some(s.clone()),
                    _ => None,
                })
                .collect();
            (t.history_phase(), texts)
        });
        assert_eq!(phase, HistoryPhase::Ready);
        assert_eq!(
            texts,
            vec!["authoritative".to_string()],
            "the authoritative sync wins over any preview content"
        );
    }

    /// K1: a `Fatal` before `Ready` (no model configured, session build
    /// failed — the actor bails without `Ready`) must clear `Loading` and
    /// drop any stale preview, so the workspace returns to the hero instead
    /// of spinning forever with input gated.
    #[tokio::test]
    async fn fatal_before_ready_clears_loading_and_preview() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        thread.with_mut(|t| {
            t.messages = vec![Message::user("stale-preview".to_string())];
        });
        thread.handle_notice(BackendNotice::Fatal(anyhow::anyhow!("no model configured")));
        let (phase, count) = thread.read(|t| (t.history_phase(), t.messages().len()));
        assert_eq!(phase, HistoryPhase::Ready, "input gate opens");
        assert_eq!(count, 0, "stale preview is dropped");
    }

    /// I3: an explicit user access-mode choice on a landing thread
    /// survives the sidecar default arriving at `Ready`
    /// (`access_mode_explicitly_set`).
    #[tokio::test]
    async fn explicit_access_mode_survives_ready_sidecar_default() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.with_mut(|t| t.set_access_mode(AccessMode::FullAccess));
        // The fresh session's sidecar reports the default at Ready; the
        // user's full-access choice must not be overwritten.
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: false,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        assert_eq!(thread.read(|t| t.access_mode()), AccessMode::FullAccess);
    }

    /// P1: `PlanUpdated` mirrors onto the facade and persists through the
    /// engine; an empty snapshot clears both (the model dropped its plan).
    #[tokio::test]
    async fn plan_updated_mirrors_and_persists() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let engine_ref = Arc::clone(&engine);
        let thread = thread_with_engine(HistoryPhase::Ready, engine);

        let snapshot = crate::plan::PlanSnapshot {
            explanation: None,
            steps: vec![crate::plan::PlanStep {
                step: "investigate".to_string(),
                status: crate::plan::PlanStepStatus::InProgress,
            }],
        };
        thread.handle_notice(BackendNotice::Event(Box::new(
            crate::thread::ThreadEvent::PlanUpdated {
                snapshot: snapshot.clone(),
            },
        )));
        thread.read(|t| {
            assert_eq!(t.persisted_plan(), Some(&snapshot));
        });
        let persists = engine_ref.plan_persists.lock().unwrap();
        assert_eq!(persists.len(), 1);
        let stored: crate::plan::PlanSnapshot =
            serde_json::from_value(persists[0].clone().unwrap()).unwrap();
        assert_eq!(stored, snapshot);
        drop(persists);

        // Empty snapshot = the model cleared its plan → mirror + sidecar clear.
        thread.handle_notice(BackendNotice::Event(Box::new(
            crate::thread::ThreadEvent::PlanUpdated {
                snapshot: crate::plan::PlanSnapshot {
                    explanation: None,
                    steps: Vec::new(),
                },
            },
        )));
        thread.read(|t| {
            assert_eq!(t.persisted_plan(), None);
        });
        let persists = engine_ref.plan_persists.lock().unwrap();
        assert_eq!(persists.len(), 2);
        assert!(persists[1].is_none());
    }

    /// P2: `Ready` restores the persisted plan snapshot (post-restart /
    /// thread-switch source for the rail's fallback).
    #[tokio::test]
    async fn ready_restores_persisted_plan_snapshot() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        let snapshot = crate::plan::PlanSnapshot {
            explanation: None,
            steps: vec![crate::plan::PlanStep {
                step: "implement".to_string(),
                status: crate::plan::PlanStepStatus::Completed,
            }],
        };
        let value = serde_json::to_value(&snapshot).unwrap();
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: Some(value),
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        thread.read(|t| {
            assert_eq!(t.persisted_plan(), Some(&snapshot));
        });
    }

    /// I4: an explicit user reasoning-effort choice survives the sidecar
    /// default arriving at `Ready` (`reasoning_effort_explicitly_set`).
    #[tokio::test]
    async fn explicit_reasoning_effort_survives_ready_sidecar_default() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.with_mut(|t| t.set_reasoning_effort(ReasoningEffort::Max));
        // The fresh session's sidecar reports High at Ready; the user's Max
        // choice must not be overwritten.
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: false,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        assert_eq!(thread.read(|t| t.reasoning_effort()), ReasoningEffort::Max);
    }

    /// I5: without an explicit choice, `Ready` restores the persisted
    /// effort from the sidecar.
    #[tokio::test]
    async fn ready_restores_reasoning_effort_when_not_explicitly_set() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::Max,
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        assert_eq!(thread.read(|t| t.reasoning_effort()), ReasoningEffort::Max);
    }

    /// P0 regression: a browser-suite toggle on an engine-less landing
    /// thread parks in the facade mirror (replayed at `ensure_engine`)
    /// instead of being dropped.
    #[tokio::test]
    async fn landing_browser_suite_toggle_parks_in_mirror() {
        crate::provider_glue::init_for_test();
        let thread = Thread::landing(PathBuf::from("/tmp"));
        thread.with_mut(|t| {
            t.set_browser_suite(crate::engine::BrowserSuite::WebExplore, true);
        });
        thread.read(|t| {
            assert_eq!(
                t.browser_suites().to_vec(),
                vec![crate::engine::BrowserSuite::WebExplore]
            );
        });
    }

    /// The `Ready` projection seeds the suite mirror so restored sessions
    /// surface their active suites (the composer chips derive from it).
    #[tokio::test]
    async fn ready_seeds_browser_suites_from_projection() {
        let thread = thread_with_engine(HistoryPhase::Loading, Arc::new(FakeEngine::new()));
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: vec![crate::engine::BrowserSuite::WebExplore],
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        thread.read(|t| {
            assert_eq!(
                t.browser_suites().to_vec(),
                vec![crate::engine::BrowserSuite::WebExplore]
            );
        });
    }

    /// A toggle since construction outranks the `Ready` projection: the
    /// queued engine command has not settled when Ready lands, so the
    /// projection cannot know about it and must not clobber the mirror.
    /// The projection carries the empty set — the only value distinct from
    /// the toggled suite — to prove the mirror wins.
    #[tokio::test]
    async fn explicit_browser_suite_toggle_outranks_ready_projection() {
        let thread = thread_with_engine(HistoryPhase::Ready, Arc::new(FakeEngine::new()));
        thread.with_mut(|t| {
            t.set_browser_suite(crate::engine::BrowserSuite::WebExplore, true);
        });
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: vec![],
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        thread.read(|t| {
            assert_eq!(
                t.browser_suites().to_vec(),
                vec![crate::engine::BrowserSuite::WebExplore]
            );
        });
    }

    /// `Thread::cancel` aborts the engine; the actor relies on this when
    /// disposal must not wait for the in-flight turn.
    #[tokio::test]
    async fn cancel_aborts_engine() {
        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine(HistoryPhase::Ready, engine.clone());
        thread.with_mut(|t| t.cancel());
        assert_eq!(engine.abort_calls.load(Ordering::SeqCst), 1);
    }

    /// The persisted title (Ready seed and live `TitleChanged`) outranks
    /// the first-message derivation, which compaction would rewrite.
    #[tokio::test]
    async fn display_title_prefers_persisted_title() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.with_mut(|t| {
            t.messages = vec![Message::user("fix the sidebar title bug".to_string())];
        });
        thread.read(|t| assert_eq!(t.display_title(), "fix the sidebar title bug"));
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: Some("终端标题修复".into()),
            pinned: false,
            archived: false,
            project: None,
        })));
        thread.read(|t| assert_eq!(t.display_title(), "终端标题修复"));
        thread.handle_notice(BackendNotice::Event(Box::new(ThreadEvent::TitleChanged {
            title: "标题镜像".into(),
        })));
        thread.read(|t| assert_eq!(t.display_title(), "标题镜像"));
    }

    /// The mechanical fallback collapses whitespace and caps Unicode length
    /// with an ellipsis (the prefix shape every title surface relies on).
    #[test]
    fn initial_title_collapses_and_caps_unicode() {
        assert_eq!(
            initial_title("  hello\n world ").as_deref(),
            Some("hello world")
        );
        let title = initial_title(&"界".repeat(50)).unwrap();
        assert_eq!(title.chars().count(), TITLE_MAX_CHARS);
        assert!(title.ends_with('…'));
        assert_eq!(initial_title("   "), None);
    }

    /// A model identity for facade tests.
    fn facade_model(id: &str) -> HarnessModel {
        HarnessModel {
            provider: "test".into(),
            api: "anthropic".into(),
            id: id.into(),
            context_window: 100_000,
            max_tokens: 8_192,
            thinking: manox_harness::types::ThinkingKind::None,
            metadata: Default::default(),
        }
    }

    fn ready_with_model(model: Option<HarnessModel>) -> BackendNotice {
        BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: false,
            model,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        }))
    }

    /// I6: a model picked while the engine assembles outranks the `Ready`
    /// projection. The projection snapshots the boot-time model, and the pick
    /// is still a queued switch at that moment — so adopting it would strand
    /// the facade on a model the session never runs.
    #[tokio::test]
    async fn explicit_model_survives_ready_projection() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        thread.with_mut(|t| {
            t.set_model(facade_model("picked"));
        });
        thread.handle_notice(ready_with_model(Some(facade_model("boot"))));
        assert_eq!(
            thread.read(|t| t.model().cloned()),
            Some(facade_model("picked"))
        );
    }

    /// I6 companion: with no pick of its own, the facade takes the session's
    /// projected model.
    #[tokio::test]
    async fn ready_seeds_model_without_a_pick() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Loading, engine);
        thread.handle_notice(ready_with_model(Some(facade_model("restored"))));
        assert_eq!(
            thread.read(|t| t.model().cloned()),
            Some(facade_model("restored"))
        );
    }

    /// K2: the `Ready` projection carries the journal-rebuilt flags and
    /// project binding — the facade mirrors them so the gateway's
    /// projection baseline seeds from journal-backed state instead of the
    /// construction defaults (a restored pin/archive/binding must be
    /// visible without touching the sidecar cache).
    #[test]
    fn ready_projection_mirrors_journal_rebuilt_flags_and_project() {
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: Some("journal title".into()),
            pinned: true,
            archived: true,
            project: Some(PathBuf::from("/journal/project")),
        })));
        thread.read(|t| {
            assert!(t.is_pinned(), "the journal-rebuilt pin must mirror");
            assert!(t.archived(), "the journal-rebuilt archive must mirror");
            assert_eq!(t.project(), Some(&PathBuf::from("/journal/project")));
            assert_eq!(t.display_title(), "journal title");
        });

        // A `None` project leaves an existing binding untouched (an
        // unbound chain with no sidecar binding never clobbers a
        // binding the store already restored).
        let engine = Arc::new(FakeEngine::new());
        let thread = thread_with_engine(HistoryPhase::Ready, engine);
        thread.with_mut(|t| t.restore_project(PathBuf::from("/store/project")));
        thread.handle_notice(BackendNotice::Ready(Box::new(ReadyInfo {
            goal: None,
            restored: true,
            model: None,
            access_mode: AccessMode::default(),
            reasoning_effort: ReasoningEffort::default(),
            browser_suites: Vec::new(),
            plan_snapshot: None,
            title: None,
            pinned: false,
            archived: false,
            project: None,
        })));
        thread.read(|t| {
            assert_eq!(t.project(), Some(&PathBuf::from("/store/project")));
        });
    }

    /// `SessionListDirty` must ask the SIDEBAR store to rescan, not only the
    /// thread registry: a materialized session joins every client's list
    /// through the scan's row publish (the `SummariesUpdated` broadcast
    /// rides it). Pinned against the orphaned-refresh regression where a
    /// running conversation stayed out of the list until an unrelated
    /// sidecar write (the turn-final title stamp) happened to ask for a
    /// scan — the sidebar row appeared only when the LLM's final answer
    /// landed, not when the journal did.
    #[test]
    fn session_list_dirty_asks_the_sidebar_store_to_rescan() {
        crate::runtime::init_hermetic_for_test();
        crate::provider_glue::init_for_test();
        let _guard = crate::thread_store::store_test_lock().lock().unwrap();
        crate::thread_store::init_for_test();
        let store = crate::thread_store::global();
        let dir = crate::thread_store::global_sessions_dir();
        std::fs::create_dir_all(&dir).unwrap();
        // The canonical layout is the only shape the scan admits.
        let journal = dir
            .join("--thread-test--")
            .join("dirty-scan")
            .join(manox_harness::session::identity::JOURNAL_FILE);
        std::fs::create_dir_all(journal.parent().unwrap()).unwrap();
        std::fs::write(
            &journal,
            "{\"type\":\"session\",\"version\":4,\"id\":\"dirty-scan\",\"timestamp\":\"\
             2026-09-13T00:00:00Z\",\"cwd\":\"/proj\",\"metadata\":{\"host\":\"manox\",\
             \"thread\":\"dirty-scan\"}}\n{\"type\":\"message\",\"id\":\"m1\",\"parentId\"\
             :null,\"timestamp\":\"2026-09-13T00:00:01Z\",\"seq\":0,\"message\":{\"role\"\
             :\"user\",\"content\":[{\"type\":\"text\",\"text\":\"first message\"}],\"timestamp\"\
             :1770000000000}}\n",
        )
        .unwrap();

        let handle = Thread::landing_with_id(ThreadId("dirty-scan".into()), PathBuf::from("/proj"));
        handle.handle_notice(BackendNotice::SessionListDirty);

        // The scan runs on the process runtime; poll for the row it
        // publishes. Without the store ask in the handler this never lands.
        let listed = (0..100).any(|_| {
            if store.read(|s| s.summary_by_id("dirty-scan").is_some()) {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
            false
        });
        crate::thread_store::drop_for_test();
        assert!(
            listed,
            "SessionListDirty must land the materialized session in the sidebar list"
        );
    }

    /// The settle stamp: the read rule's first input lands where the turn
    /// ran. The store note flips the driving process's sidebar bit; the
    /// sidecar write is what every OTHER process (and the next boot) reads.
    /// Both legs ride the Settled notice — the one point every settle
    /// (cancel, fail, steer) funnels through, with no AHP client required.
    #[test]
    fn a_settled_turn_stamps_the_store_and_the_sidecar() {
        let _store_lock = crate::thread_store::store_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::runtime::init_hermetic_for_test();
        crate::thread_store::init_for_test();
        let store = crate::thread_store::try_global().expect("the override is installed");
        store.with_mut(|s| s.insert_summary_for_test("t-settle-stamp", None));

        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let dir = tempfile::tempdir().unwrap();
        let session = dir
            .path()
            .join("--thread-test--")
            .join("t-settle-stamp")
            .join(manox_harness::session::identity::JOURNAL_FILE);
        std::fs::create_dir_all(session.parent().unwrap()).unwrap();
        std::fs::write(&session, b"{}\n").unwrap();
        engine.set_session_path(session.clone());
        let thread = thread_with_engine_id(HistoryPhase::Ready, engine, "t-settle-stamp");

        thread.handle_notice(BackendNotice::Settled {
            cancelled: true,
            failed: false,
            steered: Vec::new(),
            stranded: Vec::new(),
        });

        let stamped = store.read(|s| {
            s.summary_by_id("t-settle-stamp")
                .map(|row| (row.last_settled_at, row.has_unread))
                .expect("the seeded row")
        });
        assert!(
            stamped.0.is_some(),
            "the settle notice stamped the store row (a cancel settles too)"
        );
        assert!(stamped.1, "a settle with no view stamp is unread");

        // The sidecar write is spawned; poll for it. Sync loop + block_on
        // per read: the store lock is held for the whole test, so no await
        // may appear in scope.
        let sidecar = (0..250)
            .find_map(|_| {
                std::thread::sleep(std::time::Duration::from_millis(20));
                crate::runtime::handle().block_on(async {
                    manox_harness::session_meta::load(dir.path(), &session)
                        .await
                        .ok()?
                        .last_settled_at
                })
            })
            .expect("the settle stamp lands in the sidecar");
        assert_eq!(
            sidecar,
            stamped.0.expect("stamped above"),
            "one stamp, two homes, one value"
        );
        crate::thread_store::drop_for_test();
    }

    /// The catalogue's live bits follow the events the facade mirrors: a turn
    /// edge toggles the store's running flag, an authorization card raises the
    /// pending-auth flag, and the verdict clears it once nothing is parked.
    /// These are the `InProgress`/`InputNeeded` sources `row_status_bits`
    /// serves on both summary legs.
    #[test]
    fn a_turn_edge_and_an_authorization_update_the_store_bits() {
        let _store_lock = crate::thread_store::store_test_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        crate::runtime::init_hermetic_for_test();
        crate::thread_store::init_for_test();
        let store = crate::thread_store::try_global().expect("the override is installed");
        store.with_mut(|s| s.insert_summary_for_test("t-bits", None));

        let engine = Arc::new(FakeEngine {
            history: Vec::new(),
            shutdown_calls: AtomicUsize::new(0),
            abort_calls: AtomicUsize::new(0),
            access_mode: Mutex::new(None),
            thinking_level: Mutex::new(None),
            runs: Mutex::new(Vec::new()),
            plan_persists: Mutex::new(Vec::new()),
            steers: Mutex::new(Vec::new()),
            uis: Mutex::new(Vec::new()),
            session_path: Mutex::new(None),
        });
        let thread = thread_with_engine_id(HistoryPhase::Ready, engine, "t-bits");

        thread.handle_notice(BackendNotice::Event(Box::new(ThreadEvent::TurnStarted)));
        assert!(
            store.read(|s| s.is_running("t-bits")),
            "the turn edge marks the row running"
        );

        thread.handle_notice(BackendNotice::Event(Box::new(
            ThreadEvent::ToolCallAuthorization {
                id: "auth-1".to_string(),
                tool_name: "bash".to_string(),
                summary: "run the tests".to_string(),
                input: serde_json::json!({}),
            },
        )));
        assert!(
            store.read(|s| s.pending_auth_contains("t-bits")),
            "an authorization card raises the attention bit"
        );

        thread.with_mut(|t| {
            t.respond_authorization(
                "auth-1",
                crate::permission::ToolAuthorizationResponse::Decision(
                    crate::permission::PermissionDecision::AllowOnce,
                ),
            );
        });
        assert!(
            !store.read(|s| s.pending_auth_contains("t-bits")),
            "the verdict clears the attention bit (no card is parked)"
        );

        thread.handle_notice(BackendNotice::Settled {
            cancelled: false,
            failed: false,
            steered: Vec::new(),
            stranded: Vec::new(),
        });
        assert!(
            !store.read(|s| s.is_running("t-bits")),
            "the settle clears the running bit"
        );
        crate::thread_store::drop_for_test();
    }
}
