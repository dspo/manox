//! Engine session lifecycle: orchestrator attachment, ui-note persistence,
//! the session builder and its hook attachers, and session rebuild.

use super::*;

/// Bind the orchestrator to a freshly built session: the background
/// manager subscribes to the session's lifecycle (completion steers land
/// in the session's steering queue).
pub(super) fn attach_orchestrators(
    session: &mut AgentSession,
    background: &Arc<BackgroundManager>,
) {
    background.attach(session);
}
pub(super) fn steer_message(id: String, text: String, images: Vec<ContentBlock>) -> AgentMessage {
    let mut content = vec![ContentBlock::Text {
        text,
        signature: None,
    }];
    // Image blocks ride the
    // steered user message behind the text.
    content.extend(images);
    // S3 stable-id: carry the client `Steer` message id as the durable row
    // id so the injected `user` journal row is keyed by the id the client
    // already correlates its echo against.
    AgentMessage::User {
        content,
        timestamp: chrono::Utc::now(),
        id: Some(id),
    }
}

/// Merge a freshly appended UI note into the engine mirror at the tail and
/// record its position over the mapped-message count — the same base
/// `merge_positioned_notes` re-derives on live ticks.
pub(super) fn mirror_ui_note(state: &Arc<EngineState>, record: UiNoteRecord) {
    let after_message = state
        .history
        .lock()
        .unwrap()
        .iter()
        .filter(|entry| matches!(entry, HistoryEntry::Message(_)))
        .count();
    state
        .history
        .lock()
        .unwrap()
        .push(HistoryEntry::Note(record.clone()));
    state.notes.lock().unwrap().push(PositionedNote {
        note: record,
        after_message,
    });
    state.notes_gen.fetch_add(1, Ordering::SeqCst);
}

/// Serialize and append one UI note as a `custom` entry at the session leaf.
/// Takes the journal handle, not the session: the projection persists parked
/// notes detached from the run that produced them.
pub(super) async fn persist_ui_note(
    appender: &Arc<JournalAppender>,
    state: &EngineState,
    notice_tx: &tokio::sync::mpsc::UnboundedSender<BackendNotice>,
    record: &UiNoteRecord,
) -> bool {
    let data = match serde_json::to_value(record) {
        Ok(value) => Some(value),
        Err(err) => {
            // A None payload renders as a ghost entry on reload; name the
            // impossible case loudly instead of silently dropping the card.
            tracing::warn!(error = %err, "UI note serialization failed");
            None
        }
    };
    // K9/K4 symmetry: the UI-note append is a typed-append face like any
    // other (plan/approval cards ride it) — bounded retries, then the
    // durable loss record (parked for the settle/idle drains when the
    // storage itself is down) and one facade notice. The former warn-only
    // path swallowed permanent losses: the card vanished on reload with no
    // journal trace. No mid-run cancel leg — a UI note is not transcript,
    // so its loss never voids the turn.
    let mut last_err = None;
    for attempt in 1..=TYPED_APPEND_ATTEMPTS {
        match appender
            .append_custom(UI_NOTE_CUSTOM_TYPE, data.clone())
            .await
        {
            Ok(_) => return true,
            Err(err) => {
                tracing::warn!(%err, attempt, "UI note journal append failed");
                last_err = Some(err);
                if attempt < TYPED_APPEND_ATTEMPTS {
                    tokio::time::sleep(TYPED_APPEND_RETRY_DELAY * attempt).await;
                }
            }
        }
    }
    let err = last_err.expect("the attempt loop ran at least once");
    if let Some(row) = record_journal_loss(appender, "ui_note", &err).await {
        state.pending_journal.lock().unwrap().push(row);
    }
    send_notice(
        notice_tx,
        BackendNotice::Event(Box::new(ThreadEvent::Error(anyhow::anyhow!(
            "journal append permanently failed for `ui_note`: {err:#}; the entry was dropped"
        )))),
        "journal-loss ui-note drop",
    );
    false
}

/// Merge or strip a browser suite's tool names into an active-tool set.
/// `enable` appends the suite's names (deduplicated); disable removes them.
/// Pure — unit-tested without a session.
pub(super) fn toggle_browser_suite_names(
    mut names: Vec<String>,
    suite_names: &[&str],
    enable: bool,
) -> Vec<String> {
    if enable {
        for name in suite_names {
            if !names.iter().any(|n| n == name) {
                names.push(name.to_string());
            }
        }
    } else {
        names.retain(|n| !suite_names.contains(&n.as_str()));
    }
    names
}

/// Toggle a browser tool suite against the session's authoritative active-tool
/// set. Reads the current set from the session, merges or strips the suite's
/// names, and persists via `set_active_tools`. The mirror follows
/// unconditionally (a rejected toggle changes nothing, and the sync re-reads
/// the truth either way).
pub(super) async fn apply_browser_suite(
    session: &mut AgentSession,
    suite: BrowserSuite,
    enable: bool,
    mirror: &ActiveToolMirror,
) {
    // `None` means the full mounted set is active.
    let current = session
        .active_tool_names()
        .unwrap_or_else(|| session.tools());
    let names = toggle_browser_suite_names(current, suite.tool_names(), enable);
    if let Err(err) = session.set_active_tools(names).await {
        tracing::warn!(error = %err, "failed to toggle browser tool suite");
    }
    // ToolsPipe's nested-call admission reads this mirror per call, so the
    // suite toggle must govern the very next script.
    mirror.sync_from(session);
}

/// The opt-in suites whose tool names are all present in a resolved
/// active-tool set; a suite is active only when fully selected.
pub(super) fn project_browser_suites(active: &[String]) -> Vec<BrowserSuite> {
    [BrowserSuite::WebExplore]
        .into_iter()
        .filter(|suite| {
            suite
                .tool_names()
                .iter()
                .all(|name| active.iter().any(|n| n == name))
        })
        .collect()
}

/// The shared mid-run journal writer (`AgentSession::journal_appender`): the
/// same session `Arc` the persistence middleware holds, so a mid-run append
/// is serialized by the session's journal writer and broadcasts to followers
/// like any other append.
pub(super) type JournalAppender =
    manox_harness::session::Session<manox_harness::session::jsonl::JsonlSessionStorage>;

/// The user message a prompt's text and images construct — the same shape
/// `prompt_input`'s batch entry carries (`[Text, images...]`), so the
/// middleware's content-match skip recognizes the run's announced message
/// as the already-persisted one.
pub(super) fn prompt_user_message(text: &str, images: &[ContentBlock]) -> AgentMessage {
    let mut content = Vec::with_capacity(images.len() + 1);
    content.push(ContentBlock::Text {
        text: text.to_string(),
        signature: None,
    });
    content.extend(images.iter().cloned());
    AgentMessage::User {
        content,
        timestamp: chrono::Utc::now(),
        // The prompt row's durable id is pinned via K5 `accepted_entry`
        // (persist_prompt_user_entry), not carried on the message.
        id: None,
    }
}

/// K5: resolve the prompt's user-entry persistence BEFORE the run starts.
///
/// A Submit accepted at the gateway arrives already persisted
/// (`accepted_entry` = the journal entry id appended at acceptance, origin
/// pinned on it); a queued Submit persists here, at drain — still ahead of
/// the run, so ahead of model-visible ("model-visible ⟺ logged"). Both arm
/// the middleware skip (entry id + accepted content) so the run's own user
/// `MessageEnd` records the existing entry instead of appending a
/// duplicate; jsonl's duplicate-entry-id refusal stays the backstop, never
/// the normal path. The pin and any drain-time append carry the
/// POST-expansion text (the K5 edge: the run announces the expanded
/// shape); the acceptance-side persistence expands identically. An origin-less prompt (an internally-driven `run()`
/// turn, a goal seed) keeps the middleware flow: the middleware
/// persists its user message at announce time.
pub(super) async fn persist_prompt_user_entry(
    session: &AgentSession,
    text: &str,
    images: &[ContentBlock],
    origin_rpc: Option<String>,
    accepted_entry: Option<String>,
) -> Result<Option<String>, anyhow::Error> {
    let appender = session.journal_appender();
    // A stale pin no run consumed (one died before announcing its user
    // message) must not leak the middleware skip into this turn.
    appender.clear_accepted_user_entry();
    if accepted_entry.is_none() && origin_rpc.is_none() {
        return Ok(None);
    }
    // K5 edge: the pin carries the POST-expansion content (the shape the
    // run announces) and the queued-submit drain persistence logs the
    // expanded text the model actually sees. Run-time input-hook
    // transforms remain a residual edge: their mismatch double-journals
    // acceptably (the raw pin is the user intent, the appended announce
    // the model-visible truth).
    let expanded = manox_harness::harness::expand_prompt_with(session.resources(), text);
    let message = prompt_user_message(&expanded, images);
    let content = match &message {
        AgentMessage::User { content, .. } => {
            serde_json::to_value(content).unwrap_or(serde_json::Value::Null)
        }
        _ => unreachable!("prompt_user_message builds a user message"),
    };
    let entry_id = match accepted_entry {
        Some(id) => id,
        None => {
            // The drain-time append is the row's one append, so it consumes
            // the authorship pin exactly like the persistence middleware
            // would on the run's announcement.
            let ui = appender.take_pending_user_ui();
            // Durable: a still-deferred session (no file yet) puts the
            // accepted text on disk here, not at the first assistant
            // message.
            appender
                .append_message_durable_with_ui(message, origin_rpc, ui)
                .await?
        }
    };
    appender.pin_accepted_user_entry(entry_id.clone(), content);
    Ok(Some(entry_id))
}

/// K4 (§C.3, L3): the typed-append discipline shared by every journal write
/// face. A transient failure retries a bounded number of times with a short
/// backoff; a permanent failure must never drop the row silently — callers
/// run the fail-loud tail ([`record_journal_loss`], a facade notice, and,
/// mid-run, turn cancellation), mirroring the persistence middleware's
/// message-append rule where a failure aborts the whole run.
pub(super) const TYPED_APPEND_ATTEMPTS: u32 = 3;
pub(super) const TYPED_APPEND_RETRY_DELAY: std::time::Duration =
    std::time::Duration::from_millis(50);

pub(super) async fn append_typed_resilient(
    appender: &JournalAppender,
    kind: &str,
    payload: serde_json::Value,
) -> Result<String, anyhow::Error> {
    let mut last_err = None;
    for attempt in 1..=TYPED_APPEND_ATTEMPTS {
        match appender.append_typed(kind, payload.clone()).await {
            Ok(id) => return Ok(id),
            Err(err) => {
                tracing::warn!(%err, kind, attempt, "typed journal append failed");
                last_err = Some(err);
                if attempt < TYPED_APPEND_ATTEMPTS {
                    tokio::time::sleep(TYPED_APPEND_RETRY_DELAY * attempt).await;
                }
            }
        }
    }
    Err(last_err.expect("the attempt loop ran at least once"))
}

/// The K4 loss record for a permanently failed typed append: a durable
/// `error` entry naming the dropped kind and reason. Best-effort — when the
/// storage itself is down the record cannot land either, so it is handed
/// back for the caller to park (`pending_journal`) and the settle/idle drain
/// persists it once the storage recovers. `error` rows never spawn a
/// compensation of their own: that breaks the tap feedback loop
/// (`ThreadEvent::Error` → tap → `AppendJournal("error")` → loss → …) and
/// keeps a dead storage from amplifying one failure into a notice storm.
pub(super) async fn record_journal_loss(
    appender: &JournalAppender,
    kind: &str,
    err: &anyhow::Error,
) -> Option<(String, serde_json::Value)> {
    if kind == "error" {
        tracing::error!(%err, "journal append failed for an error record; dropping it");
        return None;
    }
    let compensation = (
        "error".to_string(),
        serde_json::json!({
            "message": format!(
                "journal append permanently failed for `{kind}`: {err:#} — the entry was dropped"
            ),
        }),
    );
    match appender
        .append_typed(&compensation.0, compensation.1.clone())
        .await
    {
        Ok(_) => None,
        Err(_) => Some(compensation),
    }
}

/// Build the session builder against the given project dir, using the shared
/// runtime and model.
#[allow(clippy::too_many_arguments)] // actor plumbing: each input is distinct session state
pub(super) fn session_builder(
    cwd: &Path,
    sessions_dir: &Path,
    session_file: Option<&Path>,
    runtime: &ModelRuntime,
    model: Option<&HarnessModel>,
    gate: &Arc<ApprovalGate>,
    question_gate: &Arc<crate::questions::UserQuestionGate>,
    notice_tx: &mpsc::UnboundedSender<BackendNotice>,
    goal_bridge: Option<&Arc<dyn crate::goal::GoalCapability>>,
    granted_roots: &crate::granted_roots::GrantedRoots,
    tool_env: &crate::sandbox::ToolEnv,
    project_roots: &[PathBuf],
    thread_id: &str,
    parent_session: Option<&str>,
    bus: &Arc<crate::steer_bus::AgentBus>,
    toolspipe_store: std::collections::BTreeMap<String, String>,
    active_tool_mirror: &ActiveToolMirror,
) -> (
    manox_harness::coding_agent::AgentSessionBuilder,
    Arc<BackgroundManager>,
    Arc<crate::subagent::SubagentRunObserver>,
) {
    let (tools, background, subagent_observer) = build_tools(
        cwd,
        runtime,
        model,
        thread_id,
        gate,
        question_gate,
        notice_tx,
        goal_bridge,
        granted_roots,
        tool_env,
        bus,
        toolspipe_store,
        active_tool_mirror.getter(),
    );
    // One observer wiring per session: the host task center sees
    // every producer lifecycle from this session (card snapshots + stop
    // routing), no per-open re-attach.
    crate::background_task::attach(
        Arc::clone(&background),
        notice_tx.clone(),
        thread_id.to_string(),
    );
    let default_active = default_active_tool_names(&tools);
    let mut builder = create_agent_session()
        .with_cwd(cwd.to_path_buf())
        .with_session_dir(sessions_dir.to_path_buf());
    if let Some(file) = session_file {
        builder = builder.with_session_file(file.to_path_buf());
    }
    let mut builder = builder
        .with_model_runtime(runtime.clone())
        .with_system_prompt_builder(manox_harness::prompt::captain_prompt_builder(
            manox_harness::prompt::CaptainConfig {
                cwd: cwd.to_path_buf(),
                today: chrono::Local::now().format("%Y-%m-%d").to_string(),
                // Global + project (`.claude/skills` under the session cwd)
                // summaries; model-hidden (`disable-model-invocation`) and
                // model-shadowed entries resolved inside.
                skills: crate::skill::summaries_for_cwd(cwd)
                    .into_iter()
                    .map(|s| manox_harness::prompt::SkillSummary {
                        name: s.name,
                        description: s.description,
                    })
                    .collect(),
                // The annotations channel's prompt half: seed the cell from
                // the journal's durable rows so a reopened session's notes
                // reach the first request, then keep it live via the append
                // seam.
                user_notes: {
                    let journal = session_file
                        .map(|p| p.to_path_buf())
                        .unwrap_or_else(|| sessions_dir.join(format!("{thread_id}.jsonl")));
                    crate::engine::refresh_notes_cell(
                        thread_id,
                        journal.exists().then_some(journal.as_path()),
                    );
                    Some(crate::engine::notes_cell(thread_id))
                },
            },
        ))
        .with_resources(instruction_resources(cwd, project_roots))
        .with_tools(tools)
        .with_initial_active_tools(default_active);
    // Persist hashline snapshots under the manox config dir so an edit tag
    // survives an app restart, a session fork, or a worktree re-entry.
    if let Ok(config_dir) = crate::paths::manox_config_dir() {
        builder = builder.with_snapshot_dir(config_dir.join("hashline-snapshots"));
    }
    // Every session a host creates is tagged with its identity so each
    // host's session list stays disjoint, and with its owning thread id so
    // the sidebar groups one thread's sessions (base + worktree forks) into
    // a single row. A team worker additionally carries its leader's session
    // id: the link persists with the jsonl file, so the affiliation survives
    // restarts and outlives the in-memory team.
    builder = builder.with_metadata(session_metadata(thread_id, parent_session));

    if let Some(model) = model {
        builder = builder.with_model(model.clone());
    }
    (builder, background, subagent_observer)
}
/// Adopt the session's own model after a restore: the reopened session's
/// harness already carries the model its `model_change` rows project (the
/// kernel's restore fold) — the journal is the durable authority, so there
/// is nothing to re-apply and no row to re-land. Only the actor's working
/// model and the shared slot follow, so `Ready` and the title scheduler see
/// the restored choice. A chain that never saw a row restores the registry
/// default; the user re-picking lands the row from then on.
pub(super) async fn adopt_session_model(
    session: &mut AgentSession,
    harness_model: &mut HarnessModel,
    state: &EngineState,
) {
    let picked = session.model().clone();
    *harness_model = picked.clone();
    *state.model.lock().unwrap() = Some(picked);
}

/// Instruction-file resources for the session: the Claude Code-compatible
/// memory hierarchy (managed policy, `~/.claude/CLAUDE.md` + rules, the
/// per-directory chain down to the session cwd) loaded through
/// [`crate::claude_md`] and folded into the system prompt by the kernel
/// every turn, plus the session's declared project roots (the multi-root
/// create grant set) for the prompt's root section — the renderer seats
/// the session cwd first and dedups, so the raw set needs no own
/// normalization. Skills and templates stay empty here — manox skills ride
/// the `manox_agent::skill` registry instead.
pub(super) fn instruction_resources(
    cwd: &Path,
    project_roots: &[PathBuf],
) -> manox_harness::harness::HarnessResources {
    let set = crate::claude_md::load(cwd, &crate::settings::claude_md_load_context());
    let context_files = set
        .eager
        .iter()
        .map(|src| manox_harness::harness::ContextFile {
            name: src
                .path
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "CLAUDE.md".to_string()),
            location: src.path.display().to_string(),
            content: src.content.clone(),
        })
        .collect();
    manox_harness::harness::HarnessResources {
        skills: Vec::new(),
        prompt_templates: Vec::new(),
        context_files,
        project_roots: project_roots.to_vec(),
    }
}

/// Register the plugin-lifecycle hook bridges (PreToolUse / PostToolUse
/// fire-and-forget shell-outs). Notification-only; never blocks a call.
#[cfg(feature = "plugins")]
pub(super) fn attach_plugin_hooks(session: &mut AgentSession, cwd: &Path) {
    session.on(
        manox_harness::harness::HookPoint::ToolCall,
        crate::plugin_hooks::pre_tool_call_handler(cwd.to_path_buf()),
    );
    session.on(
        manox_harness::harness::HookPoint::ToolResult,
        crate::plugin_hooks::post_tool_result_handler(cwd.to_path_buf()),
    );
}

/// Register the prefix-cache stability gate on a session: it observes every
/// provider request payload of this thread run and publishes
/// `ThreadEvent::PrefixStability` / `ThreadEvent::CacheInvalidation` on the
/// actor's notice channel. Observation is strictly read-only — the handler
/// returns its context untouched, so the model-visible bytes are unchanged.
/// One gate is one run's baseline: it is per-session state by construction.
pub(super) fn attach_prefix_gate(
    session: &mut AgentSession,
    notice_tx: &mpsc::UnboundedSender<BackendNotice>,
    thread_id: &str,
) {
    crate::prefix_gate::attach_prefix_gate(session, notice_tx, thread_id);
}

/// Close the current session and open the given jsonl file in its place. The
/// project dir comes from the session's own record so tools re-pin to the
/// project the session was started in.
#[allow(clippy::too_many_arguments)] // actor plumbing: each input is distinct session state
pub(super) async fn rebuild_session(
    session: &mut AgentSession,
    path: &Path,
    sessions_dir: &Path,
    runtime: &ModelRuntime,
    harness_model: &mut HarnessModel,
    state: &EngineState,
    fallback_cwd: &Path,
    notice_tx: &mpsc::UnboundedSender<BackendNotice>,
    gate: &Arc<ApprovalGate>,
    goal_bridge: Option<&Arc<dyn crate::goal::GoalCapability>>,
    granted_roots: &crate::granted_roots::GrantedRoots,
    project_roots: &[PathBuf],
    thread_id: &str,
    bus: &Arc<crate::steer_bus::AgentBus>,
) {
    // The old session is replaced (its Drop runs on the actor thread); it is
    // already idle when a switch happens, so nothing in-flight is lost. The
    // project cwd comes from the opened transcript's own header — reading the
    // one file, never a store-wide `list` (the #765 thread-switch stall).
    let repo = manox_harness::session::repository::SessionRepository::new(sessions_dir);
    let cwd = repo
        .info(path)
        .await
        .ok()
        .map(|info| PathBuf::from(info.cwd))
        .map(|cwd| {
            if cwd.as_os_str() == "/" {
                fallback_cwd.to_path_buf()
            } else {
                cwd
            }
        })
        .unwrap_or_else(|| fallback_cwd.to_path_buf());
    // Like the startup restore, a session swap passes no model override so
    // the opened session's own persisted model wins; the actor adopts it
    // right after the open. The toolspipe store replays the target journal's
    // tool rows before assembly hands the snapshot to the tool (D8).
    let toolspipe_store = crate::toolspipe::toolspipe_store_from_journal(Some(path)).await;
    let (builder, background, subagent_observer) = session_builder(
        &cwd,
        sessions_dir,
        None,
        runtime,
        None,
        gate,
        &state.question_gate,
        notice_tx,
        goal_bridge,
        granted_roots,
        &state.tool_env,
        project_roots,
        thread_id,
        None,
        bus,
        toolspipe_store,
        &state.active_tool_mirror,
    );
    // Published per assembly like the acceptance-time writer: the actor's
    // access-mode apply propagates a mid-turn flip through this observer to
    // the live children.
    *state.subagent_observer.lock().unwrap() = Some(subagent_observer);
    match builder.open(path.to_path_buf()).await {
        Ok(mut s) => {
            attach_orchestrators(&mut s, &background);
            // Session swaps (Open) must carry the
            // same plugin lifecycle hooks as fresh builds, or the swapped
            // session's PreToolUse/PostToolUse fire-and-forget shell-outs
            // never attach (write confinement is now in ApprovalGatedTool).
            #[cfg(feature = "plugins")]
            attach_plugin_hooks(&mut s, &cwd);
            attach_prefix_gate(&mut s, notice_tx, thread_id);
            adopt_session_model(&mut s, harness_model, state).await;
            *session = s;
            // The mirror follows the swapped session before the actor serves
            // any command: ToolsPipe's nested-call admission reads it, and the
            // restored selection may differ from the assembly default.
            state.active_tool_mirror.sync_from(session);
            // The rebuilt session owns a new storage: its own journal relay.
            spawn_journal_relay(session, &state.journal_tx);
            // K5: the rebuilt session is the acceptance-time writer.
            *state.current_appender.lock().unwrap() = Some(session.journal_appender());
            *state.current_resources.lock().unwrap() = Some(session.resources().clone());
        }
        Err(err) => {
            send_notice(
                notice_tx,
                BackendNotice::Fatal(anyhow::anyhow!("session open failed: {err}")),
                "engine fatal",
            );
        }
    }
}
