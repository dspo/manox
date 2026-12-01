//! Engine tests. The modules under test re-export their items through
//! `engine::mod`, so `use super::*` reaches everything.

use super::*;

#[cfg(feature = "web")]
#[test]
fn default_active_tool_names_excludes_the_browser_suite() {
    // The default active set keeps every non-browser tool and drops the
    // opt-in suite, so browser tools never ride the default system prompt.
    let tools: Vec<Arc<dyn HarnessAgentTool>> = vec![Arc::new(
        crate::web_tools::WebExploreOpenTool::new(tokio::sync::mpsc::unbounded_channel().0),
    ) as Arc<dyn HarnessAgentTool>];
    let default_names = default_active_tool_names(&tools);
    assert!(default_names.is_empty(), "{default_names:?}");
}

#[test]
fn toggle_browser_suite_enable_merges_into_default_set() {
    // P0 regression: activating a suite against the default set must ADD
    // the suite's tools, not replace the defaults. Starting from the
    // default (non-browser) set, enabling WebExplore yields defaults + the
    // WebExplore suite — the defaults survive.
    let defaults = vec!["Read".to_string(), "Bash".to_string(), "Edit".to_string()];
    let merged = toggle_browser_suite_names(
        defaults.clone(),
        BrowserSuite::WebExplore.tool_names(),
        true,
    );
    // Every default survives.
    for name in &defaults {
        assert!(merged.contains(name), "default {name} lost: {merged:?}");
    }
    // Every WebExplore tool is present.
    for name in BrowserSuite::WebExplore.tool_names() {
        assert!(
            merged.iter().any(|n| n == name),
            "suite tool {name} missing: {merged:?}"
        );
    }
    assert_eq!(
        merged.len(),
        defaults.len() + BrowserSuite::WebExplore.tool_names().len()
    );
}

#[test]
fn toggle_browser_suite_enable_is_idempotent() {
    let once = toggle_browser_suite_names(
        vec!["Read".to_string()],
        BrowserSuite::WebExplore.tool_names(),
        true,
    );
    let twice =
        toggle_browser_suite_names(once.clone(), BrowserSuite::WebExplore.tool_names(), true);
    assert_eq!(once, twice, "re-enabling must not duplicate");
}

#[test]
fn toggle_browser_suite_disable_strips_exactly_the_suite() {
    // Disabling the suite removes exactly its tools; non-suite tools in the
    // resolved set survive.
    let mut names = vec!["Read".to_string(), "Bash".to_string()];
    names = toggle_browser_suite_names(names, BrowserSuite::WebExplore.tool_names(), true);
    let stripped = toggle_browser_suite_names(names, BrowserSuite::WebExplore.tool_names(), false);
    assert!(stripped.contains(&"Read".to_string()));
    assert!(stripped.contains(&"Bash".to_string()));
    for name in BrowserSuite::WebExplore.tool_names() {
        assert!(!stripped.iter().any(|n| n == name), "{name} should be gone");
    }
}

#[test]
fn project_browser_suites_requires_the_full_suite_active() {
    // A suite projects as active only when every one of its tool names is
    // selected; the browser-free default set projects nothing.
    let defaults = vec!["Read".to_string(), "Bash".to_string()];
    assert!(project_browser_suites(&defaults).is_empty());

    let partial: Vec<String> = BrowserSuite::WebExplore.tool_names()[..3]
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert!(project_browser_suites(&partial).is_empty());

    let mut full = defaults.clone();
    full.extend(
        BrowserSuite::WebExplore
            .tool_names()
            .iter()
            .map(|s| s.to_string()),
    );
    assert_eq!(
        project_browser_suites(&full),
        vec![BrowserSuite::WebExplore]
    );
}

#[test]
fn session_metadata_tags_host_thread_and_optional_team_parent() {
    let tagged = session_metadata("thread-1", Some("leader-1"));
    assert_eq!(tagged["host"], crate::host::current().slug());
    assert_eq!(tagged["thread"], "thread-1");
    assert_eq!(tagged["team"]["parent"], "leader-1");

    let plain = session_metadata("thread-1", None);
    assert_eq!(plain["host"], crate::host::current().slug());
    assert_eq!(plain["thread"], "thread-1");
    assert!(plain.get("team").is_none(), "no team key without a parent");
}

#[tokio::test]

async fn attach_registry_displays_restores_sidecar_compact_forms() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sess-display.jsonl");
    let meta = manox_harness::session_meta::SessionMeta {
        registry_displays: [
            (0usize, "/gitwork:deliver fast".to_string()),
            (2usize, "/healthz".to_string()),
        ]
        .into_iter()
        .collect(),
        ..Default::default()
    };
    manox_harness::session_meta::save(dir.path(), &session, &meta)
        .await
        .unwrap();

    let displays = load_registry_displays(dir.path(), &session).await;
    // Ordinals count user prompts only: a tool result (user role, tool
    // provenance) and assistant turns must not consume one.
    let mut history: Vec<HistoryEntry> = vec![
        Message::user("expanded macro body".to_string()), // ordinal 0
        Message::user("plain turn".to_string()),          // ordinal 1
        Message::user_with_content(vec![MessageContent::ToolResult(
            crate::language_model::LanguageModelToolResult {
                tool_use_id: "tu_1".into(),
                tool_name: "Read".into(),
                is_error: false,
                content: "ok".into(),
            },
        )]),
        Message::assistant(vec![MessageContent::Text("reply".into())]),
        Message::user("expanded skill body".to_string()), // ordinal 2
    ]
    .into_iter()
    .map(HistoryEntry::Message)
    .collect();
    attach_registry_displays(&mut history, &displays);

    let ui = |ix: usize| match &history[ix] {
        HistoryEntry::Message(m) => m.ui.as_ref().and_then(|ui| ui.display_text.clone()),
        _ => None,
    };
    let no_ui = |ix: usize| match &history[ix] {
        HistoryEntry::Message(m) => m.ui.is_none(),
        _ => false,
    };
    assert_eq!(ui(0).as_deref(), Some("/gitwork:deliver fast"));
    assert!(no_ui(1), "plain turn keeps no display text");
    assert!(no_ui(2), "tool result never consumes a display ordinal");
    assert!(no_ui(3), "assistant turns never get display text");
    assert_eq!(ui(4).as_deref(), Some("/healthz"));
}

/// A user row's authorship is an entry fact: the display rebuild reads it
/// off `Event::Message::ui` — no sidecar, no ordinal count.
#[tokio::test]
async fn the_display_rebuild_carries_the_rows_authorship() {
    let user_row = |id: &str, text: &str, ui: Option<manox_harness::session::UserEntryUi>| {
        manox_harness::session::Event::Message {
            id: id.to_string(),
            parent_id: None,
            timestamp: chrono::Utc::now(),
            message: manox_harness::types::AgentMessage::user(text),
            origin: None,
            ui,
        }
    };
    let entries = vec![
        user_row(
            "m-0",
            "plan seed",
            Some(manox_harness::session::UserEntryUi {
                author: "lead".into(),
                peer: false,
                display_text: None,
            }),
        ),
        user_row("m-1", "a human prompt", None),
        user_row(
            "m-2",
            "[from Sailor] wrapped",
            Some(manox_harness::session::UserEntryUi {
                author: "Sailor".into(),
                peer: true,
                display_text: Some("unwrapped body".into()),
            }),
        ),
    ];
    let (display, _notes) = adapt::entries_to_display(&entries);
    let ui_at = |ix: usize| match &display[ix] {
        HistoryEntry::Message(m) => m.ui.clone(),
        _ => None,
    };
    let seed = ui_at(0).expect("the seed row carries attribution");
    assert_eq!(seed.author, Some(crate::message::MessageAuthor::Lead));
    assert!(!seed.peer);
    assert!(
        ui_at(1).is_none(),
        "a human row stays human across the rebuild"
    );
    let peer = ui_at(2).expect("the peer row carries attribution");
    assert_eq!(
        peer.author,
        Some(crate::message::MessageAuthor::Agent("Sailor".into()))
    );
    assert!(peer.peer);
    assert_eq!(
        peer.display_text.as_deref(),
        Some("unwrapped body"),
        "the send-time display form rides the row"
    );
}

#[tokio::test]
async fn clear_user_chrome_drops_sidecar_ordinals() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sess-display-clear.jsonl");
    let meta = manox_harness::session_meta::SessionMeta {
        registry_displays: [(0usize, "/gitwork:deliver fast".to_string())]
            .into_iter()
            .collect(),
        ..Default::default()
    };
    manox_harness::session_meta::save(dir.path(), &session, &meta)
        .await
        .unwrap();

    clear_user_chrome(dir.path(), &session).await;

    let displays = load_registry_displays(dir.path(), &session).await;
    assert!(
        displays.is_empty(),
        "a compaction clears the stale display ordinals"
    );
}

#[tokio::test]
async fn clear_user_chrome_is_noop_when_empty() {
    let dir = tempfile::tempdir().unwrap();
    let session = dir.path().join("sess-display-empty.jsonl");

    clear_user_chrome(dir.path(), &session).await;

    let displays = load_registry_displays(dir.path(), &session).await;
    assert!(displays.is_empty());
}

/// Build an idle `AgentSession` backed by a stream that answers every
/// request with a terminal assistant turn, so a `continue_` round driven by
/// the actor's continuation helper runs to settle in the test.
async fn steer_test_session(dir: &tempfile::TempDir) -> AgentSession {
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(StaticStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap()
}

/// Collect `(id, user)` for every `user` message row currently in the
/// session journal, so a test can assert the durable row identity.
async fn user_row_ids(session: &AgentSession) -> Vec<String> {
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    rows.iter()
        .filter_map(|r| match &r.entry {
            manox_harness::session::Event::Message {
                id,
                message: AgentMessage::User { .. },
                ..
            } => Some(id.clone()),
            _ => None,
        })
        .collect()
}

/// S1 (idle-steer) + S3 (stable row id): a `Steer`
/// arriving while the actor is idle starts its OWN run immediately, and
/// the injected `user` journal row is keyed by the client message id.
#[tokio::test]
async fn idle_steer_starts_its_own_run_and_lands_the_client_row_id() {
    // The commit fires the detached plugin `Stop` hook through the global
    // runtime handle; init it hermetically like every commit-exercising test.
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions_dir = dir.path().join("sessions");
    // Seed one assistant turn so the session is genuinely mid-conversation:
    // `continue_` refuses to run from an EMPTY transcript ("No messages to
    // continue from"), and the idle-steer arm is only reached while a turn
    // is in flight (a facade/actor race) — i.e. after at least one turn.
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    session
        .continue_()
        .await
        .expect("seed turn must stream under the test model");

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    // The between-runs `Steer` arm: enqueue under the client id (S3/S4) and
    // remember the id for the settle confirmation.
    let client_id = "client-steer-777".to_string();
    session.handle().steer_with_id(
        steer_message(client_id.clone(), "hello there".into(), Vec::new()),
        client_id.clone(),
    );
    run_steers.push(client_id.clone());

    // S1: the actor resumes the idle steer through the shared helper.
    resume_steering_queue(
        &mut session,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions_dir,
        &cwd,
    )
    .await;

    // The queue drained (the run consumed the steer) and no shutdown.
    assert!(
        session.steering_messages().is_empty(),
        "S1: the resume must drain the steering queue"
    );
    assert!(!shutdown_after_run);
    assert!(
        !state.running.load(Ordering::Relaxed),
        "the run settled back to idle"
    );

    // TurnStarted fired (a run actually started), then Settled confirms the
    // steer on that run.
    let mut saw_turn_started = false;
    let mut settled: Option<(Vec<String>, Vec<String>, bool, bool)> = None;
    while let Ok(notice) = notice_rx.try_recv() {
        match notice {
            BackendNotice::Event(event) => {
                if matches!(*event, ThreadEvent::TurnStarted) {
                    saw_turn_started = true;
                }
            }
            BackendNotice::Settled {
                steered,
                stranded,
                cancelled,
                failed,
            } => settled = Some((steered, stranded, cancelled, failed)),
            _ => {}
        }
    }
    assert!(
        saw_turn_started,
        "S1: an idle steer must start its own run (TurnStarted)"
    );
    let (steered, stranded, cancelled, failed) = settled.expect("the resume must settle");
    assert_eq!(steered, vec![client_id.clone()]);
    assert!(stranded.is_empty());
    assert!(!cancelled && !failed);

    // S3: the durable `user` row carries the client message id.
    let ids = user_row_ids(&session).await;
    assert!(
        ids.iter().any(|id| id == &client_id),
        "S3: the injected user row id must equal the client message id; got {ids:?}"
    );
    let _ = cmd_tx; // keep the sender alive for the run
}

/// S2 (settle-drain guard): a steer still queued when a
/// run settles is drained by the same continuation helper, so it is never
/// silently deferred to an unrelated later turn.
#[tokio::test]
async fn settle_drains_a_steer_left_queued_at_run_end() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions_dir = dir.path().join("sessions");
    // Seed one assistant turn so a later `continue_` can run: `continue_`
    // refuses to resume from an empty transcript.
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    session
        .continue_()
        .await
        .expect("seed turn must stream under the test model");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    // A steer lands in the run's final moments: still in the queue after
    // the settle point.
    let late_id = "late-steer-1".to_string();
    session.handle().steer_with_id(
        steer_message(late_id.clone(), "one more thing".into(), Vec::new()),
        late_id.clone(),
    );
    run_steers.push(late_id.clone());
    assert!(!session.steering_messages().is_empty());

    // The post-settle drain (S2) is the same helper — it sees a non-empty
    // queue and runs it to empty.
    resume_steering_queue(
        &mut session,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions_dir,
        &cwd,
    )
    .await;

    assert!(
        session.steering_messages().is_empty(),
        "S2: the post-settle drain must empty the queue"
    );
    let ids = user_row_ids(&session).await;
    assert!(
        ids.iter().any(|id| id == &late_id),
        "S2: the late steer is realized by a run before it idles; got {ids:?}"
    );
    // Settled confirmation with the late steer.
    let mut confirmed = false;
    while let Ok(notice) = notice_rx.try_recv() {
        if let BackendNotice::Settled { steered, .. } = notice {
            confirmed |= steered.iter().any(|s| s == &late_id);
        }
    }
    assert!(confirmed, "S2: the drained steer confirms as injected");
    let _ = cmd_tx;
}

/// S4 (abort-retraction guard): an
/// aborted run must RETRACT its not-yet-drained steer from the surviving
/// kernel queue and report it as stranded (not injected), so it is never
/// silently re-injected into the next run and a client retry does not
/// duplicate the message.
#[tokio::test]
async fn aborted_run_retracts_stranded_steers_from_the_kernel_queue() {
    // The commit fires the Stop hook; init the hermetic runtime handle.
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = steer_test_session(&dir).await;
    let _sessions_dir = dir.path().join("sessions");
    let state = test_engine_state();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    // A steer queued while a run was in flight but NOT drained by it
    // (the loop parked the run and aborted before the injection boundary).
    let stranded_id = "stranded-steer".to_string();
    session.handle().steer_with_id(
        steer_message(
            stranded_id.clone(),
            "never reached the model".into(),
            Vec::new(),
        ),
        stranded_id.clone(),
    );
    assert!(
        !session.steering_messages().is_empty(),
        "setup: steer queued"
    );
    let mut run_steers = vec![stranded_id.clone()];

    // Abort path: the commit with abort_requested must retract every
    // still-queued steer id and report the retracted ones as stranded.
    commit_for_test(
        &session,
        &Ok(Vec::new()),
        true,
        std::mem::take(&mut run_steers),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    // The kernel queue is now empty: nothing can leak into the NEXT run.
    assert!(
        session.steering_messages().is_empty(),
        "S4: an aborted settle must retract stranded steers from the queue"
    );
    // run_steers was consumed.
    assert!(run_steers.is_empty(), "settle consumes the run's steer ids");
    // The retracted steer is reported stranded (NOT steered), so the client
    // sees a retryable Failed card rather than a phantom injection.
    let mut stranded_seen = false;
    while let Ok(notice) = notice_rx.try_recv() {
        if let BackendNotice::Settled {
            steered,
            stranded,
            cancelled,
            ..
        } = notice
        {
            assert!(cancelled);
            stranded_seen |= stranded.iter().any(|s| s == &stranded_id);
            assert!(
                !steered.iter().any(|s| s == &stranded_id),
                "a retracted steer must not be double-reported as injected"
            );
        }
    }
    assert!(
        stranded_seen,
        "S4: the aborted run reports the stranded steer as stranded"
    );
}

/// Close one turn the way the actor does, without a drive loop: these
/// settle-shape tests exercise the durable commit and its notices.
#[allow(clippy::too_many_arguments)]
async fn commit_for_test(
    session: &AgentSession,
    result: &anyhow::Result<Vec<AgentMessage>>,
    abort_requested: bool,
    steers: Vec<String>,
    state: &Arc<EngineState>,
    cwd: &Path,
    notice_tx: &mpsc::UnboundedSender<BackendNotice>,
) -> CommitFacts {
    let mut turn = TurnCommit::open(session, state, notice_tx, cwd);
    turn.adopt_steers(steers);
    turn.commit_turn(derive_outcome(result, abort_requested), abort_requested)
        .await
}

/// The last `turn_finish` journal row (close delivery probe): the entry
/// id, parent id, and the §C.2 flags, as the turn's commit appended them.
async fn turn_finish_row(
    session: &AgentSession,
) -> (String, Option<String>, bool, bool, Vec<String>) {
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    let (_, entry) = rows
        .iter()
        .rev()
        .find_map(|r| match &r.entry {
            manox_harness::session::Event::TurnFinish {
                id,
                parent_id,
                cancelled,
                failed,
                stranded_steer_ids,
                ..
            } => Some((
                r.seq,
                (
                    id.clone(),
                    parent_id.clone(),
                    *cancelled,
                    *failed,
                    stranded_steer_ids.clone(),
                ),
            )),
            _ => None,
        })
        .expect("settle must append a `turn_finish` journal row");
    // The row is the journal's tail: settle appends after every other
    // write of the run, so the seq stays chain-dense without renumbering.
    assert_eq!(
        rows.last().expect("journal non-empty").seq,
        rows.iter()
            .rev()
            .find_map(|r| match r.entry {
                manox_harness::session::Event::TurnFinish { .. } => Some(r.seq),
                _ => None,
            })
            .expect("turn_finish row present"),
        "the `turn_finish` row must be the journal tail (dense seq)"
    );
    entry
}

/// Settle delivery: a normal settle appends a durable
/// `turn_finish` row — clean exit, no stranded steers, a fresh entry id
/// chained onto the session leaf.
#[tokio::test]
async fn settle_appends_a_turn_finish_row_on_normal_completion() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = steer_test_session(&dir).await;
    let _sessions_dir = dir.path().join("sessions");
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    // A steer drained by the run confirms as injected (not stranded).
    let mut run_steers = vec!["injected-steer".to_string()];
    let pre_leaf = session.journal_appender().leaf_id().await.unwrap();
    commit_for_test(
        &session,
        &Ok(Vec::new()),
        false,
        std::mem::take(&mut run_steers),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    let (id, parent_id, cancelled, failed, stranded) = turn_finish_row(&session).await;
    assert!(!id.is_empty(), "the row carries a fresh entry id");
    // `append_typed` chains onto the session leaf and advances the
    // cursor: the row's parent is the pre-settle leaf (None on a fresh
    // journal) and the row itself is now the leaf.
    assert_eq!(parent_id, pre_leaf, "the row chains onto the leaf");
    assert_eq!(
        session
            .journal_appender()
            .leaf_id()
            .await
            .unwrap()
            .as_deref(),
        Some(id.as_str()),
        "the append moves the leaf cursor to the row"
    );
    assert!(!cancelled);
    assert!(!failed);
    assert!(stranded.is_empty(), "a clean settle strands nothing");
}

/// Settle delivery, abort path: the retracted steers of the
/// `Settled{stranded}` notice ride the same durable row, so a client
/// retires its cards from the journal fold alone.
#[tokio::test]
async fn settle_appends_a_turn_finish_row_with_stranded_steers_on_abort() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = steer_test_session(&dir).await;
    let _sessions_dir = dir.path().join("sessions");
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    let stranded_id = "stranded-steer".to_string();
    session.handle().steer_with_id(
        steer_message(
            stranded_id.clone(),
            "never reached the model".into(),
            Vec::new(),
        ),
        stranded_id.clone(),
    );
    let mut run_steers = vec![stranded_id.clone()];
    commit_for_test(
        &session,
        &Ok(Vec::new()),
        true,
        std::mem::take(&mut run_steers),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    let (_id, _parent, cancelled, failed, stranded) = turn_finish_row(&session).await;
    assert!(cancelled, "the abort verdict rides the row");
    assert!(!failed);
    assert_eq!(stranded, vec![stranded_id], "retracted steers are listed");
}

/// A terminal assistant that carries `stop_reason: Error` is the turn's
/// failure verdict even though the loop returned Ok: the partial assistant
/// and its synthesized tool results stay on disk, so `Result::is_err` is the
/// wrong source. Its `error_message` is the terminal text.
fn terminal_error_assistant(message: &str) -> AgentMessage {
    AgentMessage::Assistant {
        content: vec![ContentBlock::Text {
            text: "partial".to_string(),
            signature: None,
        }],
        model: "test".into(),
        provider: "test".into(),
        api: "anthropic".into(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        stop_reason: Some(manox_harness::types::StopReason::Error),
        raw_stop_reason: Some("error".into()),
        usage: Box::new(manox_harness::types::Usage::default()),
        error_message: Some(message.to_string()),
        timestamp: chrono::Utc::now(),
    }
}

#[test]
fn a_terminal_error_assistant_fails_the_turn() {
    let result = Ok(vec![
        AgentMessage::user("hello"),
        terminal_error_assistant("provider refused the request"),
    ]);
    assert_eq!(
        terminal_error(&result).as_deref(),
        Some("provider refused the request")
    );
    let outcome = derive_outcome(&result, false);
    assert_eq!(
        outcome,
        RunOutcome::Failed {
            terminal: Some("provider refused the request".into()),
            cause: FailureCause::Terminal,
        }
    );
    assert!(outcome.failed() && !outcome.cancelled());

    // A clean Ok run completes, and an Err keeps the run error's text.
    assert_eq!(
        derive_outcome(&Ok(vec![partial_assistant("done")]), false),
        RunOutcome::Completed
    );
    let err = derive_outcome(&Err(anyhow::anyhow!("transport died")), false);
    assert_eq!(
        err,
        RunOutcome::Failed {
            terminal: Some("transport died".into()),
            cause: FailureCause::Terminal,
        }
    );
    assert!(err.failed());
}

/// The durable row carries the derived verdict: an Ok run whose terminal
/// assistant errored journals `failed: true`.
#[tokio::test]
async fn settle_journals_failed_from_the_terminal_error_not_the_result() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let session = steer_test_session(&dir).await;
    let _sessions_dir = dir.path().join("sessions");
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let result = Ok(vec![terminal_error_assistant("context window exceeded")]);
    commit_for_test(
        &session,
        &result,
        false,
        Vec::new(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    let (_id, _parent, cancelled, failed, _stranded) = turn_finish_row(&session).await;
    assert!(!cancelled, "a failed turn is not a cancelled one");
    assert!(failed, "the terminal Error assistant fails the turn");
}

/// S4 continuation: the retraction is what stops the stranded text from
/// re-injecting on the next `continue_` (guard against the double-message
/// regression). A retried steer (fresh id) is the ONLY thing the next run
/// injects.
#[tokio::test]
async fn retried_steer_injects_once_after_abort() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions_dir = dir.path().join("sessions");
    // Seed one assistant turn so a later `continue_` can run: `continue_`
    // refuses to resume from an empty transcript.
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    session
        .continue_()
        .await
        .expect("seed turn must stream under the test model");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    // Run 1 queues a steer, then aborts before draining it.
    let aborted_id = "aborted-then-retracted".to_string();
    session.handle().steer_with_id(
        steer_message(aborted_id.clone(), "original text".into(), Vec::new()),
        aborted_id.clone(),
    );
    commit_for_test(
        &session,
        &Ok(Vec::new()),
        true,
        vec![aborted_id.clone()],
        &state,
        &cwd,
        &notice_tx,
    )
    .await;
    // The retraction left the queue empty.
    assert!(session.steering_messages().is_empty());

    // The user retries with a fresh id. Only that new steer exists.
    let retry_id = "retry-fresh".to_string();
    session.handle().steer_with_id(
        steer_message(retry_id.clone(), "original text".into(), Vec::new()),
        retry_id.clone(),
    );
    resume_steering_queue(
        &mut session,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions_dir,
        &cwd,
    )
    .await;

    let ids = user_row_ids(&session).await;
    assert!(
        ids.contains(&retry_id),
        "the retried steer injects under its own id; got {ids:?}"
    );
    assert!(
        !ids.contains(&aborted_id),
        "S4: the retracted steer must NOT re-inject — a retry yields one message, not two"
    );
    let _ = cmd_tx;
}

#[test]
fn steer_message_carries_images_behind_text() {
    let msg = steer_message(
        "client-minted-id".to_string(),
        "look at this".to_string(),
        vec![manox_harness::types::ContentBlock::Image {
            data: "aW1hZ2U=".to_string(),
            mime_type: "image/png".to_string(),
        }],
    );
    let manox_harness::types::AgentMessage::User { content, id, .. } = &msg else {
        panic!("steer message must be a user message");
    };
    // S3: the client's steer message id rides the message so the injected
    // `user` journal row lands under it.
    assert_eq!(id.as_deref(), Some("client-minted-id"));
    assert_eq!(content.len(), 2, "text first, then the image block");
    assert!(matches!(
        &content[0],
        manox_harness::types::ContentBlock::Text { text, .. } if text == "look at this"
    ));
    assert!(matches!(
        &content[1],
        manox_harness::types::ContentBlock::Image { mime_type, .. } if mime_type == "image/png"
    ));
}

#[test]
fn bash_output_update_still_maps_to_tool_output() {
    let events = adapt::agent_event_to_thread_events(
        &manox_harness::types::AgentEvent::ToolExecutionUpdate {
            tool_call_id: "call-3".into(),
            tool_name: "Bash".into(),
            arguments: serde_json::json!({}),
            partial_result: serde_json::json!({ "output": "line one" }),
        },
    );
    assert_eq!(events.len(), 1);
    assert!(matches!(
        &events[0],
        crate::thread::ThreadEvent::ToolOutput { chunk, .. } if chunk == "line one"
    ));
}

/// L3 mechanical verification: every ThreadEvent the tap maps must
/// have its (kind, payload) construct a typed journal entry — the
/// mapping and the vocabulary never drift apart.
#[test]
fn durable_journal_mapping_round_trips_every_journaled_event() {
    use crate::thread::{ThreadEvent, ToolCallStatus};
    let events: Vec<ThreadEvent> = vec![
        // `TurnStarted` is deliberately absent: the open edge is appended by
        // the engine at run open (it must be durable before the run), not by
        // the async notice tap.
        ThreadEvent::TurnFinished {
            cancelled: false,
            failed: true,
            stranded_steer_ids: vec!["s-1".into()],
        },
        ThreadEvent::Stop(crate::language_model::StopReason::MaxTokens),
        ThreadEvent::Retry {
            attempt: 2,
            max_attempts: 5,
            delay_secs: 3,
            reason: "rate limited".into(),
            detail: Some("429".into()),
        },
        ThreadEvent::Error(anyhow::anyhow!("provider exploded")),
        ThreadEvent::AgentText("delta".into()),
        ThreadEvent::AgentThinking("think".into()),
        ThreadEvent::ToolCall {
            id: "tc-1".into(),
            name: "Bash".into(),
            title: "run ls".into(),
            status: ToolCallStatus::Running,
            input: Some(serde_json::json!({"command": "ls"})),
        },
        ThreadEvent::ToolResult {
            id: "tc-1".into(),
            output: "a b".into(),
            is_error: false,
        },
        ThreadEvent::ToolOutput {
            id: "tc-1".into(),
            chunk: "a".into(),
        },
        ThreadEvent::PlanUpdated {
            snapshot: crate::plan::PlanSnapshot {
                explanation: None,
                steps: vec![],
            },
        },
        ThreadEvent::GoalChanged { goal: None },
        ThreadEvent::TitleChanged { title: "t".into() },
        ThreadEvent::BrowserSuitesChanged {
            suites: vec![crate::engine::BrowserSuite::WebExplore],
        },
        // BackgroundTaskUpdated omitted: TaskSnapshot has no cheap test
        // constructor; its mapping is a mechanical to_value into a
        // JsonValue entry field covered by from_kind_payload tests.
        ThreadEvent::ToolCallAuthorization {
            id: "auth-1".into(),
            tool_name: "Bash".into(),
            summary: "run ls".into(),
            input: serde_json::json!({"command": "ls"}),
        },
        ThreadEvent::CompactionStarted { tokens_before: 42 },
        ThreadEvent::TokenUsageUpdated(Default::default()),
        ThreadEvent::PrefixStability {
            stability_pct: 90,
            system_changed: false,
            tools_changed: false,
        },
        ThreadEvent::CacheInvalidation {
            reprocessed_tokens: 10,
        },
        ThreadEvent::SideCallMetricsUpdated(vec![]),
        ThreadEvent::MainCallMetricsUpdated(Default::default()),
    ];
    for event in &events {
        let (kind, payload) = durable_journal_payload(event)
            .unwrap_or_else(|| panic!("{event:?} must map to a journal kind"));
        let entry = manox_harness::session::Event::from_kind_payload(
            &kind,
            "e-test".into(),
            None,
            chrono::Utc::now(),
            payload,
        )
        .unwrap_or_else(|err| panic!("kind {kind} payload must construct: {err}"));
        assert_eq!(entry.id(), "e-test");
    }
    // Events whose persistence/snapshot semantics belong to their
    // own flows must not double-enter the journal.
    let excluded = vec![
        ThreadEvent::ModelChanged {
            from: None,
            to: "m".into(),
        },
        ThreadEvent::ReasoningEffortChanged {
            effort: crate::language_model::ReasoningEffort::High,
        },
        ThreadEvent::CwdChanged { path: "/p".into() },
        ThreadEvent::HistoryProgress,
        ThreadEvent::HistoryRestored,
    ];
    for event in &excluded {
        assert!(
            durable_journal_payload(event).is_none(),
            "{event:?} must not journal (owned by another flow)"
        );
    }
}

#[test]
fn the_turn_start_payload_stamps_the_owning_process() {
    // The open edge is not journaled by the notice tap (it must be durable
    // before the run, so `run_turn` appends it synchronously) — the tap's
    // mapping must refuse it or the turn would get two `turn_start` rows.
    assert!(
        durable_journal_payload(&ThreadEvent::TurnStarted).is_none(),
        "the open edge is landed by the engine, not by the async notice tap"
    );
    let payload = turn_start_payload();
    assert_eq!(
        payload["owner"]["pid"],
        serde_json::json!(std::process::id()),
        "the row stamps this process as the turn owner: readers of the shared
         journal settle a dead owner's turn and never touch a live one's"
    );
}

/// The journal relay maps storage appends (and Lagged) into the thread
/// feed in order — the §C.3 host read face T4's follow streams ride.
#[tokio::test]
async fn journal_relay_feeds_storage_appends_in_seq_order() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let storage = manox_harness::session::jsonl::JsonlSessionStorage::create(
        &dir.path().join("s.jsonl"),
        manox_harness::session::jsonl::JsonlSessionMetadata {
            id: "s1".into(),
            cwd: "/t".into(),
            created_at: chrono::Utc::now(),
            parent_session_path: None,
            metadata: None,
        },
    )
    .await
    .unwrap();
    let session = manox_harness::session::Session::new(storage);
    let storage = session.storage();
    let state = test_engine_state();
    spawn_journal_relay_rx(storage.subscribe_journal(), state.journal_tx.clone());
    let mut feed = state.journal_tx.subscribe();

    use manox_harness::session::Event;
    for i in 0..3 {
        let parent = if i == 0 {
            None
        } else {
            Some(format!("e{}", i - 1))
        };
        let parent = parent.as_deref();
        session
            .append_verbatim(Event::TurnStart {
                id: format!("e{i}"),
                parent_id: parent.map(str::to_string),
                timestamp: chrono::Utc::now(),
                owner: None,
            })
            .await
            .unwrap();
    }
    for want in 0..3u64 {
        match feed.recv().await.expect("feed event") {
            JournalFeed::Event(ev) => assert_eq!(ev.seq, want),
            JournalFeed::Lagged(n) => panic!("unexpected lag {n}"),
        }
    }
}

/// F7 guard: the ask path journals as `question`, everything else as
/// `approval`. The vocabulary 1:1 tests only prove the entry exists; this
/// pins the split itself.
#[test]
fn ask_authorizations_journal_as_questions_not_approvals() {
    let kind_of = |tool_name: &str| {
        durable_journal_payload(&ThreadEvent::ToolCallAuthorization {
            id: "auth-1".into(),
            tool_name: tool_name.into(),
            summary: "card".into(),
            input: serde_json::json!({}),
        })
        .expect("authorizations are journaled")
        .0
    };
    assert_eq!(kind_of(crate::tools::ASK_USER_QUESTION), "question");
    assert_eq!(kind_of("Bash"), "approval");
}

fn test_engine_state() -> Arc<EngineState> {
    let cwd = std::env::temp_dir();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let model_slot = Arc::new(Mutex::new(None));
    let gate = Arc::new(ApprovalGate::new(
        notice_tx.clone(),
        Arc::clone(&model_slot),
    ));
    let question_gate = Arc::new(crate::questions::UserQuestionGate::new(notice_tx.clone()));
    Arc::new(EngineState {
        model_registry: OnceLock::new(),
        running: AtomicBool::new(false),
        session_start_fired: AtomicBool::new(false),
        history: Mutex::new(Vec::new()),
        notes: Mutex::new(Vec::new()),
        notes_gen: AtomicU64::new(0),
        pending_ui_notes: Mutex::new(Vec::new()),
        pending_journal: Mutex::new(Vec::new()),
        journal_tx: tokio::sync::broadcast::channel(JOURNAL_FEED_CAPACITY).0,
        request_usage: Mutex::new(HashMap::new()),
        per_model_last_usage: Mutex::new(HashMap::new()),
        last_turn_usage: Mutex::new(None),
        cumulative: Mutex::new(TokenUsage::default()),
        per_model: Mutex::new(HashMap::new()),
        cumulative_cost: Mutex::new(0.0),
        per_model_cost: Mutex::new(HashMap::new()),
        model: model_slot,
        sessions: Mutex::new(Vec::new()),
        active_path: Mutex::new(None),
        pending_browser_suite: Mutex::new(None),
        active_tool_mirror: ActiveToolMirror::default(),
        pending_session_cmds: Mutex::new(Vec::new()),
        current_appender: Mutex::new(None),
        current_resources: Mutex::new(None),
        gate,
        question_gate,
        held_settle: std::sync::Mutex::new(None),
        stale_questions: std::sync::Mutex::new(std::collections::HashSet::new()),
        awaiting_answers: std::sync::atomic::AtomicBool::new(false),
        awaiting_abort: std::sync::atomic::AtomicBool::new(false),
        #[cfg(feature = "goal")]
        goal_bridge: None,
        #[cfg(feature = "goal")]
        goal_continuation_reserved: AtomicBool::new(false),
        #[cfg(feature = "goal")]
        goal_continuation_round: Mutex::new(None),
        granted_roots: crate::granted_roots::GrantedRoots::new(cwd.clone()),
        last_cwd_note: Mutex::new(None),
        journaled_access_mode: Mutex::new(AccessMode::default()),
        journaled_thinking_level: Mutex::new(None),
        subagent_observer: Mutex::new(None),
        projection: Mutex::new(ProjectionFlight::default()),
        abort_grace_ms: AtomicU64::new(0),
        degraded: AtomicBool::new(false),
        degraded_reason: Mutex::new(None),
        tool_env: Default::default(),
    })
}

fn partial_assistant(text: &str) -> AgentMessage {
    AgentMessage::Assistant {
        content: vec![ContentBlock::Text {
            text: text.to_string(),
            signature: None,
        }],
        model: "test".into(),
        provider: "test".into(),
        api: "anthropic".into(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        stop_reason: None,
        raw_stop_reason: None,
        usage: Box::new(manox_harness::types::Usage::default()),
        error_message: None,
        timestamp: chrono::Utc::now(),
    }
}

/// The live-history mirror serves completed messages plus the streaming
/// partial (kernel `streaming_message` parity), and reports change only
/// when the snapshot actually moved (the idle-tick guard).
#[test]
fn sync_live_history_mirrors_completed_plus_streaming_and_reports_change() {
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    live.lock().unwrap().messages.push(AgentMessage::user("hi"));
    live.lock().unwrap().streaming = Some(partial_assistant("part"));

    assert!(sync_live_history(&live, &state));
    {
        let history = state.history.lock().unwrap();
        assert_eq!(history.len(), 2);
        assert!(matches!(
            &history[0],
            HistoryEntry::Message(m)
                if matches!(&m.content[0], crate::language_model::MessageContent::Text(t) if t == "hi")
        ));
        assert!(matches!(
            &history[1],
            HistoryEntry::Message(m)
                if matches!(&m.content[0], crate::language_model::MessageContent::Text(t) if t == "part")
        ));
    }

    // Identical snapshot: no change (a run parked on an approval verdict
    // streams nothing, so the facade notice is skipped).
    assert!(!sync_live_history(&live, &state));

    // The streaming partial growing re-syncs.
    live.lock().unwrap().streaming = Some(partial_assistant("partial-answer"));
    assert!(sync_live_history(&live, &state));
    let history = state.history.lock().unwrap();
    assert!(matches!(
        &history[1],
        HistoryEntry::Message(m)
            if matches!(&m.content[0], crate::language_model::MessageContent::Text(t) if t == "partial-answer")
    ));
}

/// A stream that issues one tool call then stops, recording the model of
/// every provider request and parking on barriers so the test can
/// interleave a mid-run model switch between the two turns.
struct MidRunModelStream {
    calls: std::sync::atomic::AtomicUsize,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    turn1_started: Arc<tokio::sync::Notify>,
    release1: Arc<tokio::sync::Notify>,
    turn2_started: Arc<tokio::sync::Notify>,
    release2: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for MidRunModelStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<manox_harness::types::AgentMessage, anyhow::Error> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.seen.lock().unwrap().push(context.model.id.clone());
        if n == 0 {
            self.turn1_started.notify_waiters();
            self.release1.notified().await;
            Ok(AgentMessage::Assistant {
                content: vec![ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "echo".into(),
                    input: serde_json::json!({"message": "hi"}),
                    thought_signature: None,
                }],
                model: context.model.id.clone(),
                provider: context.model.provider.clone(),
                api: context.model.api.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                raw_stop_reason: None,
                stop_reason: Some(manox_harness::types::StopReason::ToolUse),
                usage: Box::new(manox_harness::types::Usage {
                    input_tokens: 100,
                    output_tokens: 10,
                    ..Default::default()
                }),
                error_message: None,
                timestamp: chrono::Utc::now(),
            })
        } else {
            self.turn2_started.notify_waiters();
            self.release2.notified().await;
            Ok(AgentMessage::Assistant {
                content: vec![ContentBlock::Text {
                    text: "done".into(),
                    signature: None,
                }],
                model: context.model.id.clone(),
                provider: context.model.provider.clone(),
                api: context.model.api.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                raw_stop_reason: None,
                stop_reason: Some(manox_harness::types::StopReason::Stop),
                usage: Box::new(manox_harness::types::Usage {
                    input_tokens: 100,
                    output_tokens: 10,
                    ..Default::default()
                }),
                error_message: None,
                timestamp: chrono::Utc::now(),
            })
        }
    }
}

/// The `echo` tool the mid-run stream calls, so the run spans two turns.
struct EchoTool;

#[async_trait::async_trait]
impl manox_harness::tool::AgentTool for EchoTool {
    fn name(&self) -> &str {
        "echo"
    }
    fn description(&self) -> &str {
        "Echoes the input"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!(
            {"type": "object", "properties": {"message": {"type": "string"}}}
        )
    }
    async fn execute(
        &self,
        _id: &str,
        params: serde_json::Value,
        _signal: tokio_util::sync::CancellationToken,
        _ctx: &dyn manox_harness::tool::ToolContext,
    ) -> Result<manox_harness::tool::AgentToolResult, manox_harness::tool::ToolError> {
        Ok(manox_harness::tool::AgentToolResult::text(
            params["message"].as_str().unwrap_or("no message"),
        ))
    }
}

fn test_model_switched() -> HarnessModel {
    HarnessModel {
        provider: "test".into(),
        api: "test".into(),
        id: "new".into(),
        context_window: 100_000,
        max_tokens: 8_192,
        thinking: manox_harness::types::ThinkingKind::None,
        metadata: Default::default(),
    }
}

fn test_model() -> HarnessModel {
    HarnessModel {
        provider: "test".into(),
        api: "test".into(),
        id: "test".into(),
        context_window: 100_000,
        max_tokens: 8_192,
        thinking: manox_harness::types::ThinkingKind::None,
        metadata: Default::default(),
    }
}

/// A model switch arriving while a turn is in flight must reach the next
/// provider request: `drive_run` routes `SetModel` through the harness
/// handle (the turn runtime) instead of dropping it, so the turn after
/// the switch streams under the new model and the session attributes its
/// usage to it. Regression for the mid-conversation switch that showed
/// the new model in the UI while requests still ran the old one.
#[tokio::test]
async fn mid_run_model_switch_applies_to_next_turn_and_stats() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(MidRunModelStream {
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        turn1_started: Arc::new(tokio::sync::Notify::new()),
        release1: Arc::new(tokio::sync::Notify::new()),
        turn2_started: Arc::new(tokio::sync::Notify::new()),
        release2: Arc::new(tokio::sync::Notify::new()),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let runtime = ModelRuntime::new(resolver);

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(runtime)
        .with_model(test_model())
        .with_tools(vec![
            Arc::new(EchoTool) as Arc<dyn manox_harness::tool::AgentTool>
        ])
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    let handle = session.handle();
    let active_session_path = session.path().clone();
    let _journal_appender = session.journal_appender();
    let mut turn = TurnCommit::open(&session, &state, &notice_tx, &cwd);
    let run = drive_run(
        session.prompt("first turn"),
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        live,
        &state,
        &notice_tx,
        &mut harness_model,
        &active_session_path,
    );
    let new_model = test_model_switched();

    let (drive, ()) = tokio::join!(run, async {
        // Turn 1 in flight; switch the model before it resumes. While
        // the run parks on the barrier, drive_run's select polls the
        // command channel, so the switch lands before turn 1 returns.
        stream.turn1_started.notified().await;
        cmd_tx
            .send(SessionCmd::SetModel(new_model.clone()))
            .unwrap();
        // A re-pick of the model already in play changes nothing: the
        // second command must not append another entry.
        cmd_tx
            .send(SessionCmd::SetModel(new_model.clone()))
            .unwrap();
        for _ in 0..10_000 {
            if state.model.lock().unwrap().as_ref().map(|m| m.id.as_str()) == Some("new") {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            state.model.lock().unwrap().as_ref().map(|m| m.id.as_str()),
            Some("new"),
            "drive_run must apply the mid-run SetModel while the turn is in flight"
        );
        stream.release1.notify_waiters();
        // Turn 2 streams under the switched model; release it.
        stream.turn2_started.notified().await;
        stream.release2.notify_waiters();
    });
    drive.result.unwrap();

    assert_eq!(
        *stream.seen.lock().unwrap(),
        vec!["test".to_string(), "new".to_string()],
        "the turn after the mid-run switch must stream under the new model"
    );
    assert_eq!(
        harness_model.id, "new",
        "the actor's working model follows the switch"
    );
    // The session attributes the switched turn's usage to the new model:
    // the per-model breakdown now carries both identities.
    let stats = session.session_stats().await.unwrap();
    assert!(
        stats.per_model.iter().any(|e| e.key == "test/new"),
        "switched-turn usage must enter the per-model stats: {:?}",
        stats.per_model
    );
    // The mid-run switch is durable: the queued pick lands exactly one
    // `model_change` row at the turn boundary, and the re-pick of the model
    // already in play adds none.
    let jsonl = tokio::fs::read_to_string(session.path()).await.unwrap();
    assert_eq!(
        jsonl.matches("\"type\":\"model_change\"").count(),
        1,
        "the mid-run switch lands exactly one model_change row: {jsonl}"
    );
    assert!(
        jsonl.contains("\"modelId\":\"new\""),
        "the row names the switched model: {jsonl}"
    );
}

/// A stream that parks once mid-run (barrier), then answers with text —
/// lets a test interleave a mid-run journal append while the turn is
/// provably in flight.
struct ParkOnceStream {
    started: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for ParkOnceStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<manox_harness::types::AgentMessage, anyhow::Error> {
        self.started.notify_waiters();
        self.release.notified().await;
        Ok(AgentMessage::Assistant {
            content: vec![ContentBlock::Text {
                text: "done".into(),
                signature: None,
            }],
            model: context.model.id.clone(),
            provider: context.model.provider.clone(),
            api: context.model.api.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            raw_stop_reason: None,
            stop_reason: Some(manox_harness::types::StopReason::Stop),
            usage: Box::new(manox_harness::types::Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            }),
            error_message: None,
            timestamp: chrono::Utc::now(),
        })
    }
}

/// A scripted provider that walks `rounds` rounds of TWO PARALLEL
/// read-only tool calls before answering with plain text — the user's
/// round-11 stall shape (three completed Grep rounds, then the fourth
/// round's toolResult rows never landed and the turn spun forever).
struct ToolRoundsStream {
    rounds: usize,
    call: std::sync::atomic::AtomicUsize,
}

fn tool_rounds_assistant(
    context: &manox_harness::types::AgentContext,
    round: usize,
) -> AgentMessage {
    let tool_use = |suffix: char| ContentBlock::ToolUse {
        id: format!("r{round}-{suffix}"),
        name: "Grep".into(),
        input: serde_json::json!({ "pattern": format!("needle{round}{suffix}") }),
        thought_signature: None,
    };
    AgentMessage::Assistant {
        content: vec![tool_use('a'), tool_use('b')],
        model: context.model.id.clone(),
        provider: context.model.provider.clone(),
        api: context.model.api.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        raw_stop_reason: None,
        stop_reason: Some(manox_harness::types::StopReason::ToolUse),
        usage: Box::new(manox_harness::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        }),
        error_message: None,
        timestamp: chrono::Utc::now(),
    }
}

fn text_assistant(context: &manox_harness::types::AgentContext, text: &str) -> AgentMessage {
    AgentMessage::Assistant {
        content: vec![ContentBlock::Text {
            text: text.into(),
            signature: None,
        }],
        model: context.model.id.clone(),
        provider: context.model.provider.clone(),
        api: context.model.api.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        raw_stop_reason: None,
        stop_reason: Some(manox_harness::types::StopReason::Stop),
        usage: Box::new(manox_harness::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        }),
        error_message: None,
        timestamp: chrono::Utc::now(),
    }
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for ToolRoundsStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        let n = self.call.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n < self.rounds {
            Ok(tool_rounds_assistant(context, n))
        } else {
            Ok(text_assistant(context, "done"))
        }
    }
}

/// Round-11 regression: a multi-round turn of PARALLEL read-only tool
/// calls must land EVERY round's durable rows — each round's two
/// `tool_call` completions, their `tool_result` tap rows, AND the
/// persisted `ToolResult` messages (the persistence middleware). The
/// user's live stall: round 3's second Grep appended its success
/// `tool_call` row and then nothing — no `tool_result` row, no ToolResult
/// messages, turn frozen mid-flight forever. This test drives the real
/// three-writer stack (persistence middleware + notice tap → live
/// AppendJournal through drive_run's select) under a bounded timeout: a
/// stall fails the timeout with a journal dump instead of hanging.
#[tokio::test]
async fn parallel_tool_rounds_land_every_result() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ToolRoundsStream {
        rounds: 4,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // The engine's notice wiring, replicated: session events → ThreadEvent
    // notices → the tap queues durable AppendJournal cmds onto the actor
    // channel; drive_run services them live (mid-run arm).
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (tap_notice_tx, tap_notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let (facade_tx, _facade_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let _listener_sub = session.subscribe(Arc::new(move |event, _cancel| {
        let tx = tap_notice_tx.clone();
        Box::pin(async move {
            for te in crate::engine::adapt::agent_event_to_thread_events(&event) {
                let _ = tx.send(BackendNotice::Event(Box::new(te)));
            }
        })
    }));
    let tap_cmd_tx = cmd_tx.clone();
    let _tap = tokio::spawn(async move {
        let mut rx = tap_notice_rx;
        while let Some(notice) = rx.recv().await {
            if let BackendNotice::Event(event) = &notice
                && let Some((kind, payload)) = durable_journal_payload(event)
            {
                let _ = tap_cmd_tx.send(SessionCmd::AppendJournal { kind, payload });
            }
        }
    });

    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();
    let active_session_path = session.path().clone();
    let journal_appender = session.journal_appender();

    let mut turn = TurnCommit::open(&session, &state, &facade_tx, &cwd);

    let driven = drive_run(
        session.prompt("four rounds of parallel greps"),
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        live,
        &state,
        &facade_tx,
        &mut harness_model,
        &active_session_path,
    );
    let appender_for_dump = std::sync::Arc::clone(&journal_appender);
    // Production pressure the basic flow lacks: the foreground leaf fires
    // GetConversationInfo on every committed-message change, and each one
    // routes through SessionCmd::JournalSnapshot into drive_run's LIVE
    // arm (round-9). A concurrent snapshot storm rides the whole turn.
    let snapshot_cmd_tx = cmd_tx.clone();
    let snapshot_storm = tokio::spawn(async move {
        for _ in 0..2000u32 {
            let (tx, rx) = tokio::sync::oneshot::channel::<JournalSnapshotData>();
            if snapshot_cmd_tx
                .send(SessionCmd::JournalSnapshot { reply: tx })
                .is_err()
            {
                return;
            }
            let _ = rx.await;
            tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        }
    });
    let drive = match tokio::time::timeout(std::time::Duration::from_secs(60), driven).await {
        Ok(drive) => drive,
        Err(_) => {
            let rows = appender_for_dump
                .storage()
                .journal_range(0, u64::MAX)
                .await
                .unwrap_or_default();
            let kinds: Vec<String> = rows
                .iter()
                .map(|r| match &r.entry {
                    manox_harness::session::Event::ToolCall { name, status, .. } => {
                        format!("tool_call:{name}:{status}")
                    }
                    manox_harness::session::Event::ToolResult { .. } => "tool_result".into(),
                    manox_harness::session::Event::Message { .. } => "message".into(),
                    other => format!("{:?}", std::mem::discriminant(other)),
                })
                .collect();
            panic!("drive_run stalled mid-turn; journal tail: {kinds:?}");
        }
    };
    drive.result.unwrap();
    snapshot_storm.abort();

    // Post-run: the idle arm of the actor loop services any AppendJournal
    // cmds that raced past the run's completion (the tap task lags the
    // run by scheduler granularity).
    let appender_for_drain = std::sync::Arc::clone(&journal_appender);
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let SessionCmd::AppendJournal { kind, payload } = cmd
            && let Err(err) = appender_for_drain.append_typed(&kind, payload).await
        {
            tracing::warn!(%err, kind, "post-run journal append failed");
        }
    }

    let rows = journal_appender
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    // Every round's two tool calls must have BOTH their tap rows and their
    // persisted ToolResult messages.
    let tool_results = rows
        .iter()
        .filter(|r| matches!(&r.entry, manox_harness::session::Event::ToolResult { .. }))
        .count();
    let result_messages = rows
        .iter()
        .filter(|r| {
            matches!(
                &r.entry,
                manox_harness::session::Event::Message {
                    message: AgentMessage::ToolResult { .. },
                    ..
                }
            )
        })
        .count();
    let kinds: Vec<String> = rows
        .iter()
        .map(|r| match &r.entry {
            manox_harness::session::Event::ToolCall { name, status, .. } => {
                format!("tool_call:{name}:{status:?}")
            }
            manox_harness::session::Event::ToolResult { .. } => "tool_result".into(),
            manox_harness::session::Event::Message { .. } => "message".to_string(),
            other => format!("{:?}", std::mem::discriminant(other)),
        })
        .collect();
    assert_eq!(
        tool_results, 8,
        "every parallel Grep must land a durable tool_result row; journal: {kinds:?}"
    );
    assert_eq!(
        result_messages, 8,
        "every parallel Grep must land its persisted ToolResult message; journal: {kinds:?}"
    );
}

/// A facade-level journal append (the notice tap: subagent progress,
/// retries, background tasks) arriving while a turn is in flight must
/// land in the journal IMMEDIATELY — not park for settle. The round-8
/// repro: five dispatched Sailors failed fast and their rows sat in
/// `pending_journal` while the Captain worked for 20+ minutes, so
/// followers (follow streams, webui) saw nothing live.
#[tokio::test]
async fn mid_run_journal_append_lands_immediately() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ParkOnceStream {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    let handle = session.handle();
    let active_session_path = session.path().clone();
    let journal_appender = session.journal_appender();
    let mut turn = TurnCommit::open(&session, &state, &notice_tx, &cwd);
    let run = drive_run(
        session.prompt("first turn"),
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        live,
        &state,
        &notice_tx,
        &mut harness_model,
        &active_session_path,
    );

    let appender_for_probe = std::sync::Arc::clone(&journal_appender);
    let (drive, ()) = tokio::join!(run, async {
        // The turn is parked in flight; append a facade-level row.
        stream.started.notified().await;
        cmd_tx
            .send(SessionCmd::AppendJournal {
                kind: "subagent_progress".into(),
                payload: serde_json::json!({
                    "agentId": "review-kernel",
                    "agentType": "Sailor",
                    "toolUses": 0,
                    "tokenUsage": null,
                    "latestActivity": "failed: http 402",
                    "status": "error",
                }),
            })
            .unwrap();
        // Bounded wait: the row must be readable from the shared journal
        // handle WHILE the run is still parked (nothing has settled).
        for _ in 0..10_000 {
            let rows = appender_for_probe
                .storage()
                .journal_range(0, u64::MAX)
                .await
                .unwrap_or_default();
            let found = rows.iter().any(|r| {
                matches!(
                    &r.entry,
                    manox_harness::session::Event::SubagentProgress {
                        agent_id, status, ..
                    }
                        if agent_id == "review-kernel"
                            && status.eq_ignore_ascii_case("error")
                )
            });
            if found {
                // Release the parked run from INSIDE the probe: the join
                // below waits for the run too, so an outside release
                // would deadlock.
                stream.release.notify_waiters();
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the mid-run AppendJournal must land in the journal before settle");
    });
    drive.result.unwrap();

    // Post-settle: the chain stays linear — the foreign row is part of
    // the active chain and the run's own rows append after it.
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    let foreign_ix = rows
        .iter()
        .position(|r| {
            matches!(
                &r.entry,
                manox_harness::session::Event::SubagentProgress { agent_id, .. }
                    if agent_id == "review-kernel"
            )
        })
        .expect("foreign row present after settle");
    // The run's own settled tail (an assistant Message row) appends
    // AFTER the foreign row: the chain stayed linear through the
    // mid-run interleaving.
    let done_ix = rows
        .iter()
        .rposition(|r| matches!(&r.entry, manox_harness::session::Event::Message { .. }))
        .expect("the run's settled message rows present");
    assert!(
        foreign_ix < done_ix,
        "the mid-run row precedes the run's settled tail (linear chain)"
    );
}

/// K4 probe stream: the first call answers with a parallel tool round
/// (its assistant message materializes the deferred journal file), the
/// next call parks until the test releases it — ignoring the
/// cancellation signal like a provider stuck on the network.
struct StallAfterFirstStream {
    call: std::sync::atomic::AtomicUsize,
    parked: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for StallAfterFirstStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        let n = self.call.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            return Ok(tool_rounds_assistant(context, 0));
        }
        self.parked.notify_waiters();
        self.release.notified().await;
        Ok(text_assistant(context, "done"))
    }
}

/// K4 (P0) regression: a mid-run typed journal append that PERMANENTLY
/// fails must not drop its row with a warn — the audited asymmetry let
/// the state stand in effect while the journal silently lost its entry
/// (L3); the control group (a message append failure) aborts the whole
/// run. The fail-loud tail this pins: bounded retries, a durable `error`
/// record of the loss (parked while the storage is down, landed after
/// recovery), exactly ONE ThreadEvent::Error notice to the facade (the
/// tap re-queues the notice itself as an `error` row — the kind guard
/// must break that feedback loop, not storm), and a fail-closed turn
/// K9 regression: a permanently failing UI-note append must fail LOUD
/// like every typed-append face (K4 symmetry) — the durable loss record
/// (parked for the settle/idle drains while the storage is down) and
/// exactly one facade Error notice. Pre-fix a `tracing::warn` swallowed
/// the loss: the plan/approval card vanished on reload with no journal
/// trace.
#[tokio::test]
#[cfg(unix)]
async fn ui_note_permanent_append_failure_fails_loud() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    // build() resolves the model stream eagerly; this probe never runs a
    // turn, so the stream fn itself is never called.
    struct K9IdleStream;
    #[async_trait::async_trait]
    impl manox_harness::agent_loop::StreamFn for K9IdleStream {
        async fn stream(
            &self,
            _context: &manox_harness::types::AgentContext,
            _signal: tokio_util::sync::CancellationToken,
            _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
        ) -> Result<manox_harness::types::AgentMessage, anyhow::Error> {
            Err(anyhow::anyhow!("the k9 probe never streams"))
        }
    }
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(K9IdleStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();
    // Materialize the journal file (deferred until now): the durable
    // user append forces the header + row to disk.
    session
        .journal_appender()
        .append_message_durable(
            manox_harness::types::AgentMessage::User {
                content: vec![manox_harness::types::ContentBlock::Text {
                    text: "k9 probe".into(),
                    signature: None,
                }],
                timestamp: chrono::Utc::now(),
                id: None,
            },
            None,
        )
        .await
        .unwrap();
    let journal_path = session.path().to_path_buf();
    // Fence the journal file: appends (open O_APPEND) fail with EACCES
    // while reads keep working.
    let original = std::fs::metadata(&journal_path)
        .unwrap()
        .permissions()
        .mode();
    std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o400)).unwrap();
    struct PermGuard(std::path::PathBuf, u32);
    impl Drop for PermGuard {
        fn drop(&mut self) {
            let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
        }
    }
    let guard = PermGuard(journal_path.clone(), original);
    if std::fs::OpenOptions::new()
        .append(true)
        .open(&journal_path)
        .is_ok()
    {
        // Root ignores the file mode — the fence is inert; skip rather
        // than assert on a false setup.
        return;
    }
    let state = test_engine_state();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let landed = persist_ui_note(
        &session.journal_appender(),
        &state,
        &notice_tx,
        &UiNoteRecord {
            kind: crate::db::UiNoteKind::Notice,
            data: serde_json::json!({ "text": "doomed card" }),
        },
    )
    .await;
    assert!(!landed, "the fenced append must not report success");
    // The loss record parks for the drains (storage down ⇒
    // record_journal_loss cannot land it either).
    let parked = state.pending_journal.lock().unwrap().clone();
    assert_eq!(parked.len(), 1, "exactly one parked loss record");
    assert_eq!(parked[0].0, "error");
    let message = parked[0].1["message"].as_str().unwrap();
    assert!(
        message.contains("journal append permanently failed for `ui_note`"),
        "the loss record names the dropped face: {message}"
    );
    // Exactly one facade notice.
    match notice_rx.recv().await {
        Some(BackendNotice::Event(event)) => match *event {
            ThreadEvent::Error(err) => assert!(
                err.to_string().contains("ui_note"),
                "the facade notice names the face: {err}"
            ),
            _ => panic!("expected the Error notice, got a different event"),
        },
        None => panic!("expected the facade Error notice, got a channel close"),
        Some(_) => panic!("expected an Event notice, got a Settled/other notice"),
    }
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(100), notice_rx.recv())
            .await
            .is_err(),
        "the loss notice fires exactly once"
    );
    drop(guard);
}

/// cancel reported through drive_run's abort flag.
#[tokio::test]
#[cfg(unix)]
async fn mid_run_typed_append_permanent_failure_fails_loud_and_cancels() {
    use std::os::unix::fs::PermissionsExt;

    // The commit fires the (detached) plugin `Stop` hook through the
    // global runtime handle.
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(StallAfterFirstStream {
        call: std::sync::atomic::AtomicUsize::new(0),
        parked: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // Production notice wiring, replicated: every notice rides the tap,
    // which forwards to the facade FIRST and queues durable
    // AppendJournal cmds — including the `error` row for the serializer's
    // own fail-loud notice (the feedback loop the kind guard breaks).
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, tap_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let (tap_tx, mut facade_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let tap_cmd_tx = cmd_tx.clone();
    let _tap = tokio::spawn(async move {
        let mut tap_rx = tap_rx;
        while let Some(notice) = tap_rx.recv().await {
            if let BackendNotice::Event(event) = &notice
                && let Some((kind, payload)) = durable_journal_payload(event)
            {
                let _ = tap_cmd_tx.send(SessionCmd::AppendJournal { kind, payload });
            }
            let _ = tap_tx.send(notice);
        }
    });
    let listener_tx = notice_tx.clone();
    let _listener_sub = session.subscribe(Arc::new(move |event, _cancel| {
        let tx = listener_tx.clone();
        Box::pin(async move {
            for te in crate::engine::adapt::agent_event_to_thread_events(&event) {
                let _ = tx.send(BackendNotice::Event(Box::new(te)));
            }
        })
    }));

    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();
    let active_session_path = session.path().clone();
    let journal_appender = session.journal_appender();
    let journal_path = session.path().to_path_buf();

    let mut turn = TurnCommit::open(&session, &state, &notice_tx, &cwd);

    let run = drive_run(
        session.prompt("k4 fail-loud probe"),
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        live,
        &state,
        &notice_tx,
        &mut harness_model,
        &active_session_path,
    );

    let skipped = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (drive, ()) = tokio::join!(run, async {
        // Turn 2 is parked in the provider stream; turn 1's assistant
        // message materialized the journal file on disk.
        stream.parked.notified().await;
        // Let the serializer drain turn 1's tap rows (quiesce) so the
        // probe row is the only append in flight when the fence rises.
        let mut last = usize::MAX;
        for _ in 0..1000 {
            let rows = journal_appender
                .storage()
                .journal_range(0, u64::MAX)
                .await
                .unwrap_or_default()
                .len();
            if rows == last {
                break;
            }
            last = rows;
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // Fence the journal file: appends (open O_APPEND) now fail with
        // EACCES while reads and the in-memory index keep working.
        let original = std::fs::metadata(&journal_path)
            .unwrap()
            .permissions()
            .mode();
        std::fs::set_permissions(&journal_path, std::fs::Permissions::from_mode(0o400)).unwrap();
        // Restore the mode even on a panicking assert.
        struct PermGuard(std::path::PathBuf, u32);
        impl Drop for PermGuard {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(&self.0, std::fs::Permissions::from_mode(self.1));
            }
        }
        let guard = PermGuard(journal_path.clone(), original);
        // Root ignores the file mode; the fence would be inert, so skip
        // rather than assert on a false setup.
        if std::fs::OpenOptions::new()
            .append(true)
            .open(&journal_path)
            .is_ok()
        {
            skipped.store(true, Ordering::SeqCst);
            drop(guard);
            stream.release.notify_waiters();
            return;
        }
        cmd_tx
            .send(SessionCmd::AppendJournal {
                kind: "subagent_progress".into(),
                payload: serde_json::json!({
                    "agentId": "k4-loss-probe",
                    "agentType": "Sailor",
                    "toolUses": 0,
                    "tokenUsage": null,
                    "latestActivity": "working",
                    "status": "running",
                }),
            })
            .unwrap();
        // The fail-loud notice must reach the facade WHILE the run is
        // still parked (bounded retries: 3 attempts, ~150ms of backoff).
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(15);
        let mut saw_loss_notice = false;
        while tokio::time::Instant::now() < deadline && !saw_loss_notice {
            match tokio::time::timeout(std::time::Duration::from_millis(500), facade_rx.recv())
                .await
            {
                Ok(Some(BackendNotice::Event(ev))) => {
                    if let crate::thread::ThreadEvent::Error(err) = &*ev
                        && err.to_string().contains("subagent_progress")
                    {
                        saw_loss_notice = true;
                    }
                }
                Ok(Some(_)) => {}
                // The facade channel closed: no notice can still arrive.
                Ok(None) => break,
                // A quiet 500ms window is not the deadline; keep waiting
                // (the serializer's bounded retries plus scheduler load
                // can stretch the notice past one window).
                Err(_) => continue,
            }
        }
        assert!(
            saw_loss_notice,
            "a permanent mid-run append loss must notify the facade (K4 fail-loud)"
        );
        // Release the parked provider; the run converges (the serializer
        // already cancelled it fail-closed). The fence comes down right
        // after the release — on this runtime the woken stream cannot run
        // until this block yields — so the settle-side drains see a
        // healthy storage.
        stream.release.notify_waiters();
        drop(guard);
    });
    if skipped.load(Ordering::SeqCst) {
        eprintln!("skipping: running with write access despite 0o400 (root?)");
        return;
    }
    // (c) fail-closed convergence: the cancel reports through drive_run's
    // abort flag, so settle surfaces TurnFinished{cancelled}.
    assert!(
        drive.abort_requested,
        "a permanent journal loss must cancel the turn fail-closed (K4)"
    );

    // Post-run: settle drains the parked loss record (the storage is
    // healthy again) — the durable `error` entry lands now, the
    // "visible after recovery" half of the K4 contract.
    commit_for_test(
        &session,
        &drive.result,
        drive.abort_requested,
        turn.take_steers(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;
    // Idle-arm replication for cmds that raced past the run (the tap's
    // `error` mirror of the fail-loud notice, late convergence rows).
    while let Ok(cmd) = cmd_rx.try_recv() {
        if let SessionCmd::AppendJournal { kind, payload } = cmd
            && let Err(err) = append_typed_resilient(&journal_appender, &kind, payload).await
            && let Some(row) = record_journal_loss(&journal_appender, &kind, &err).await
        {
            state.pending_journal.lock().unwrap().push(row);
        }
    }

    // (a) the loss is recorded durably: an `error` entry on disk names
    // the dropped kind, and the dropped row itself never appears — the
    // journal never pretends the state change did not happen.
    let text = tokio::fs::read_to_string(&journal_path).await.unwrap();
    assert!(
        text.contains("journal append permanently failed for `subagent_progress`"),
        "the durable loss record must be on disk after recovery: {text}"
    );
    let rows = journal_appender
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    assert!(
        !rows.iter().any(|r| matches!(
            &r.entry,
            manox_harness::session::Event::SubagentProgress { agent_id, .. }
                if agent_id == "k4-loss-probe"
        )),
        "the permanently lost row must not appear in the journal"
    );

    // (b) exactly one fail-loud notice: the tap re-queued the notice as
    // an `error` AppendJournal whose own fenced append must NOT notify
    // again (kind guard) — no feedback storm.
    let mut loss_notices = 1; // the one observed inside the probe block
    while let Ok(notice) = facade_rx.try_recv() {
        if let BackendNotice::Event(ev) = notice
            && let crate::thread::ThreadEvent::Error(err) = &*ev
            && err
                .to_string()
                .contains("journal append permanently failed")
        {
            loss_notices += 1;
        }
    }
    assert_eq!(
        loss_notices, 1,
        "the fail-loud notice fires once per run; the error-kind guard breaks the tap loop"
    );
}

/// The user-message rows of a journal read: `(joined text blocks,
/// origin)` per entry — the K5 assertions' lens.
fn k5_user_entries(
    rows: &[manox_harness::session::jsonl::JournalRecord],
) -> Vec<(String, Option<String>)> {
    rows.iter()
        .filter_map(|r| match &r.entry {
            manox_harness::session::Event::Message {
                message: AgentMessage::User { content, .. },
                origin,
                ..
            } => {
                let text = content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::Text { text, .. } => Some(text.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("");
                Some((text, origin.clone()))
            }
            _ => None,
        })
        .collect()
}

/// Minimal drive_run wiring for the K5 tests: no tap (the assertions
/// look at message entries only), a kept-alive cmd sender so the select
/// never sees a closed channel, and a shared appender for the
/// acceptance-side writes.
struct K5Rig {
    cmd_rx: mpsc::UnboundedReceiver<SessionCmd>,
    _cmd_tx: mpsc::UnboundedSender<SessionCmd>,
    notice_tx: mpsc::UnboundedSender<BackendNotice>,
    state: Arc<EngineState>,
    live: Arc<Mutex<LiveTranscript>>,
    shutdown_after_run: bool,
    harness_model: HarnessModel,
    handle: manox_harness::harness::HarnessHandle,
    active_session_path: PathBuf,
}

impl K5Rig {
    fn new(session: &AgentSession) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
        let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
        K5Rig {
            cmd_rx,
            _cmd_tx: cmd_tx,
            notice_tx,
            state: test_engine_state(),
            live: Arc::new(Mutex::new(LiveTranscript::default())),
            shutdown_after_run: false,
            harness_model: test_model(),
            handle: session.handle(),
            active_session_path: session.path().clone(),
        }
    }
}

/// K5 (P0) regression, direct-submit path: a user entry persisted at
/// Submit acceptance (durable — a deferred session materializes on it)
/// is on disk BEFORE the run exists, the run's own user `MessageEnd`
/// records the accepted entry instead of appending a duplicate, and the
/// origin rides the accepted entry (echo retirement, §F.2).
#[tokio::test]
async fn accepted_user_entry_persists_before_the_run_and_the_middleware_skips_the_duplicate() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0, // first call answers "done": the run completes
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // Submit acceptance (the gateway side, replicated): the durable
    // append materializes the still-deferred session — the accepted
    // text is on disk before any run exists.
    let appender = session.journal_appender();
    let accepted_id = appender
        .append_message_durable(
            prompt_user_message("k5 accepted text", &[]),
            Some("rpc-k5".into()),
        )
        .await
        .unwrap();
    assert!(
        session.path().exists(),
        "acceptance must put the entry on disk (a deferred session materializes)"
    );

    // The actor's Prompt-cmd resolution for an accepted Submit: arm the
    // middleware skip from the accepted entry id.
    let pinned = persist_prompt_user_entry(
        &session,
        "k5 accepted text",
        &[],
        Some("rpc-k5".into()),
        Some(accepted_id.clone()),
    )
    .await
    .unwrap();
    assert_eq!(pinned.as_deref(), Some(accepted_id.as_str()));

    let mut rig = K5Rig::new(&session);
    let mut turn = TurnCommit::open(&session, &rig.state, &rig.notice_tx, &cwd);
    let drive = drive_run(
        session.prompt("k5 accepted text"),
        &rig.handle,
        &mut rig.cmd_rx,
        &mut turn,
        &mut rig.shutdown_after_run,
        Arc::clone(&rig.live),
        &rig.state,
        &rig.notice_tx,
        &mut rig.harness_model,
        &rig.active_session_path,
    )
    .await;
    drive.result.unwrap();

    let rows = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let users = k5_user_entries(&rows);
    assert_eq!(
        users.len(),
        1,
        "the accepted entry is the ONLY user row (the middleware skipped its duplicate): {users:?}"
    );
    assert_eq!(users[0].0, "k5 accepted text");
    assert_eq!(
        users[0].1.as_deref(),
        Some("rpc-k5"),
        "the origin rides the accepted entry (echo retirement)"
    );
    assert_eq!(
        rows.iter()
            .filter(|r| matches!(
                &r.entry,
                manox_harness::session::Event::Message {
                    message: AgentMessage::Assistant { .. },
                    ..
                }
            ))
            .count(),
        1,
        "the run completed and appended its assistant message"
    );
}

/// K5 regression, kill-after-receipt: while a turn is parked at a
/// barrier, an accepted Submit's user entry is ALREADY in the journal
/// (before the run continues); dropping everything right after the
/// acceptance — the crash window the receipt opened — leaves the entry
/// and its pinned origin on disk when the file is reopened.
#[tokio::test]
async fn kill_after_receipt_keeps_the_accepted_entry_and_origin() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ParkOnceStream {
        started: Arc::new(tokio::sync::Notify::new()),
        release: Arc::new(tokio::sync::Notify::new()),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // Acceptance: durable append + armed skip, exactly the direct-submit
    // mechanism.
    let appender = session.journal_appender();
    let accepted_id = appender
        .append_message_durable(prompt_user_message("k5b text", &[]), Some("rpc-k5b".into()))
        .await
        .unwrap();
    persist_prompt_user_entry(
        &session,
        "k5b text",
        &[],
        Some("rpc-k5b".into()),
        Some(accepted_id),
    )
    .await
    .unwrap();

    let journal_path = session.path().clone();
    let mut rig = K5Rig::new(&session);
    let mut turn = TurnCommit::open(&session, &rig.state, &rig.notice_tx, &cwd);
    // The probe wins the select and the drive_run future is dropped
    // WITHOUT releasing the park: everything after the receipt dies
    // mid-turn (the crash the receipt's window invited).
    tokio::select! {
        _ = drive_run(
            session.prompt("k5b text"),
            &rig.handle,
            &mut rig.cmd_rx,
            &mut turn,
            &mut rig.shutdown_after_run,
            Arc::clone(&rig.live),
            &rig.state,
            &rig.notice_tx,
            &mut rig.harness_model,
            &rig.active_session_path,
        ) => panic!("the parked run must not finish before the probe"),
        _ = async {
            stream.started.notified().await;
            // The turn is parked; the run never reached completion —
            // yet the accepted entry is already durable.
            let text = tokio::fs::read_to_string(&journal_path).await.unwrap();
            assert!(
                text.contains("k5b text") && text.contains(r#""origin":"rpc-k5b""#),
                "the accepted entry with its origin must be in the journal before the run continues: {text}"
            );
            assert_eq!(
                text.matches("k5b text").count(),
                1,
                "the middleware skip kept the announced message from duplicating the entry: {text}"
            );
        } => {}
    }

    // Kill-after-receipt: everything is dropped (the select consumed the
    // run future); reopen the file — the entry and origin survived.
    let text = tokio::fs::read_to_string(&journal_path).await.unwrap();
    assert!(
        text.contains("k5b text") && text.contains(r#""origin":"rpc-k5b""#),
        "the accepted entry must survive the killed run: {text}"
    );
    let reopened = manox_harness::session::jsonl::JsonlSessionStorage::open(&journal_path)
        .await
        .unwrap();
    let rows = reopened.journal_range(0, u64::MAX).await.unwrap();
    let users = k5_user_entries(&rows);
    assert_eq!(users.len(), 1, "reopened journal: {users:?}");
    assert_eq!(users[0].0, "k5b text");
    assert_eq!(users[0].1.as_deref(), Some("rpc-k5b"));
}

/// K5 regression, queued-submit path: a Submit whose acceptance did not
/// persist (the engine was running; the gateway queued it) persists at
/// drain — in the actor's Prompt handler, BEFORE the run starts, so
/// before model-visible — and the run's middleware skips the duplicate.
#[tokio::test]
async fn queued_submit_persists_at_drain_before_the_run() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // The actor's drain of a queued Submit: no accepted_entry, an
    // origin → persist NOW (durable), before drive_run exists.
    let drained_id =
        persist_prompt_user_entry(&session, "drained text", &[], Some("rpc-q".into()), None)
            .await
            .unwrap()
            .expect("an origin-carrying prompt persists at drain");

    let appender = session.journal_appender();
    let rows_before = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let users_before = k5_user_entries(&rows_before);
    assert_eq!(
        users_before,
        vec![("drained text".to_string(), Some("rpc-q".into()))],
        "the drained Submit must be in the journal BEFORE the run starts"
    );

    let mut rig = K5Rig::new(&session);
    let mut turn = TurnCommit::open(&session, &rig.state, &rig.notice_tx, &cwd);
    let drive = drive_run(
        session.prompt("drained text"),
        &rig.handle,
        &mut rig.cmd_rx,
        &mut turn,
        &mut rig.shutdown_after_run,
        Arc::clone(&rig.live),
        &rig.state,
        &rig.notice_tx,
        &mut rig.harness_model,
        &rig.active_session_path,
    )
    .await;
    drive.result.unwrap();

    let rows = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let users = k5_user_entries(&rows);
    assert_eq!(users.len(), 1, "no duplicate user row: {users:?}");
    assert_eq!(users[0].1.as_deref(), Some("rpc-q"));
    let ids: Vec<&str> = rows
        .iter()
        .filter(|r| {
            matches!(
                &r.entry,
                manox_harness::session::Event::Message {
                    message: AgentMessage::User { .. },
                    ..
                }
            )
        })
        .map(|r| r.entry.id())
        .collect();
    assert_eq!(
        ids,
        vec![drained_id.as_str()],
        "the surviving user row IS the drain-time entry (the middleware recorded it, never re-appended)"
    );
}

/// K5 guard: a pin no run consumed (its run died before announcing the
/// user message) must never leak the middleware skip into a later turn —
/// even when the later turn's user content matches the stale pin
/// exactly. The drain-time resolution clears the pin before arming (or
/// declining to arm) its own.
#[tokio::test]
async fn stale_accepted_pin_never_leaks_into_the_next_turn() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // A stale pin whose content MATCHES the next turn's user message
    // (the worst case for a leaked skip): a dead run left it armed.
    let appender = session.journal_appender();
    let stale_content = match prompt_user_message("fresh text", &[]) {
        AgentMessage::User { content, .. } => serde_json::to_value(content).unwrap(),
        _ => unreachable!("prompt_user_message builds a user message"),
    };
    appender.pin_accepted_user_entry("stale-entry-id".into(), stale_content);

    // An origin-less prompt: the drain-time resolution declines
    // to persist — and clears the stale pin on its way through.
    let pinned = persist_prompt_user_entry(&session, "fresh text", &[], None, None)
        .await
        .unwrap();
    assert!(
        pinned.is_none(),
        "an origin-less prompt keeps the middleware path"
    );

    let mut rig = K5Rig::new(&session);
    let mut turn = TurnCommit::open(&session, &rig.state, &rig.notice_tx, &cwd);
    let drive = drive_run(
        session.prompt("fresh text"),
        &rig.handle,
        &mut rig.cmd_rx,
        &mut turn,
        &mut rig.shutdown_after_run,
        Arc::clone(&rig.live),
        &rig.state,
        &rig.notice_tx,
        &mut rig.harness_model,
        &rig.active_session_path,
    )
    .await;
    drive.result.unwrap();

    let rows = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let users = k5_user_entries(&rows);
    assert_eq!(
        users.len(),
        1,
        "the origin-less turn appended its own user row"
    );
    assert_eq!(users[0].0, "fresh text");
    assert_eq!(users[0].1, None);
    let id = rows
        .iter()
        .find(|r| {
            matches!(
                &r.entry,
                manox_harness::session::Event::Message {
                    message: AgentMessage::User { .. },
                    ..
                }
            )
        })
        .map(|r| r.entry.id().to_string())
        .unwrap();
    assert_ne!(
        id, "stale-entry-id",
        "the surviving row is the middleware's fresh append, not the stale pin's id"
    );
}

/// The authorship pin is consumed by the turn's own append: the journal row
/// carries `ui` (the fact every fold reads), and no sidecar write records it.
#[tokio::test]
async fn an_attributed_turn_writes_its_author_on_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0, // first call answers "done": the run completes
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // What the actor's Prompt-cmd handler does with an agent-authored
    // prompt before the run announces its user message.
    session.set_pending_user_ui(Some(manox_harness::session::UserEntryUi {
        author: "harness".into(),
        peer: false,
        display_text: Some("[harness] the model switched".into()),
    }));

    let appender = session.journal_appender();
    let mut rig = K5Rig::new(&session);
    let mut turn = TurnCommit::open(&session, &rig.state, &rig.notice_tx, &cwd);
    let drive = drive_run(
        session.prompt("[harness] the model switched"),
        &rig.handle,
        &mut rig.cmd_rx,
        &mut turn,
        &mut rig.shutdown_after_run,
        Arc::clone(&rig.live),
        &rig.state,
        &rig.notice_tx,
        &mut rig.harness_model,
        &rig.active_session_path,
    )
    .await;
    drive.result.unwrap();

    let rows = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let ui = rows
        .iter()
        .find_map(|record| match &record.entry {
            manox_harness::session::Event::Message {
                message: AgentMessage::User { .. },
                ui,
                ..
            } => Some(ui.clone()),
            _ => None,
        })
        .expect("the turn appended its user row");
    assert_eq!(
        ui,
        Some(manox_harness::session::UserEntryUi {
            author: "harness".into(),
            peer: false,
            display_text: Some("[harness] the model switched".into()),
        }),
        "the row itself carries the author"
    );
}

/// `AppendUiNote` arriving while a turn is in flight must not be dropped
/// like the other unserviceable mid-run commands: the card merges into
/// the mirror immediately (a mid-run switch-back renders it) and parks
/// its persistence for the idle loop, which appends the `custom` entry
/// at the leaf once the run owns no borrow of the session.
#[tokio::test]
async fn mid_run_append_ui_note_mirrors_now_and_parks_persist() {
    // The settle path fires plugin hooks, and Registry::fire takes the
    // global runtime handle unconditionally — without this the test
    // only passes when an earlier test in the binary happened to init
    // the runtime (pre-existing isolation fragility, HEAD-verified:
    // alone it panics "tokio runtime not initialized").
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let stream = Arc::new(MidRunModelStream {
        calls: std::sync::atomic::AtomicUsize::new(0),
        seen: Arc::new(std::sync::Mutex::new(Vec::new())),
        turn1_started: Arc::new(tokio::sync::Notify::new()),
        release1: Arc::new(tokio::sync::Notify::new()),
        turn2_started: Arc::new(tokio::sync::Notify::new()),
        release2: Arc::new(tokio::sync::Notify::new()),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let runtime = ModelRuntime::new(resolver);

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(runtime)
        .with_model(test_model())
        .with_tools(vec![
            Arc::new(EchoTool) as Arc<dyn manox_harness::tool::AgentTool>
        ])
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let sessions_path = dir.path().join("sessions");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();

    let handle = session.handle();
    let active_session_path = session.path().clone();
    let _journal_appender = session.journal_appender();
    let mut turn = TurnCommit::open(&session, &state, &notice_tx, &cwd);
    let run = drive_run(
        session.prompt("first turn"),
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        live,
        &state,
        &notice_tx,
        &mut harness_model,
        &active_session_path,
    );
    let record = UiNoteRecord {
        kind: crate::db::UiNoteKind::Notice,
        data: serde_json::json!({ "text": "mid-run card" }),
    };

    let (drive, ()) = tokio::join!(run, async {
        stream.turn1_started.notified().await;
        cmd_tx.send(SessionCmd::AppendUiNote(record)).unwrap();
        // The mirror takes the card while the turn is still in flight.
        for _ in 0..10_000 {
            if state.notes.lock().unwrap().len() == 1 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(
            state.notes.lock().unwrap().len(),
            1,
            "mid-run AppendUiNote must merge into the mirror immediately"
        );
        assert!(
            matches!(
                state.history.lock().unwrap().last(),
                Some(HistoryEntry::Note(_))
            ),
            "the mirrored tail is the note"
        );
        stream.release1.notify_waiters();
        stream.turn2_started.notified().await;
        stream.release2.notify_waiters();
    });
    // Settlement persists the parked note BEFORE the authoritative
    // sync, so the rebuilt mirror retains it — no loss window between
    // the mid-run mirror and the next reload.
    commit_for_test(
        &session,
        &drive.result,
        false,
        turn.take_steers(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;
    drive.result.unwrap();

    // The close lands the durable row; the derived work (persisting the parked
    // note and rebuilding the mirror) is the detached projection's. Run one
    // pass inline so the assertions are deterministic.
    let projection = Projection {
        appender: session.journal_appender(),
        state: Arc::clone(&state),
        sessions_dir: sessions_path.clone(),
        session_path: session.path().clone(),
        notice_tx: notice_tx.clone(),
        fallback_cwd: cwd.clone(),
    };
    project_turn(&projection).await;

    assert!(
        state.pending_ui_notes.lock().unwrap().is_empty(),
        "the projection drains the parked queue"
    );
    assert!(
        matches!(
            state.history.lock().unwrap().last(),
            Some(HistoryEntry::Note(_))
        ),
        "the authoritative rebuild must retain the parked note"
    );
    assert_eq!(
        state.notes.lock().unwrap().len(),
        1,
        "the positioned-note mirror survives settlement"
    );
    let jsonl = tokio::fs::read_to_string(session.path()).await.unwrap();
    assert!(
        jsonl.contains("\"customType\":\"manox_ui_note\"") && jsonl.contains("mid-run card"),
        "the projection must persist the parked note"
    );
}

// ── turn ownership: open -> drive -> commit -> project ──────────────────────

/// The same session shape as `steer_test_session`, with the test's own
/// provider stream (panic / park / abort shapes live here).
async fn session_with_stream(
    dir: &tempfile::TempDir,
    stream: Arc<dyn manox_harness::agent_loop::StreamFn>,
) -> AgentSession {
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();
    let resolver: manox_harness::agent_loop::StreamResolver =
        Arc::new(move |_m: &HarnessModel| Ok(Arc::clone(&stream)));
    create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap()
}

/// A provider stream that panics on its first poll — the supervision case the
/// `run_turn` open -> commit guarantee exists for.
struct PanickingStream;

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for PanickingStream {
    async fn stream(
        &self,
        _context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        panic!("provider stream exploded")
    }
}

/// A provider stream that parks until its cancellation token fires, then
/// answers with an aborted assistant — an abort the run absorbs within the
/// grace.
struct ParkedStream;

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for ParkedStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        signal.cancelled().await;
        Ok(AgentMessage::Assistant {
            content: Vec::new(),
            model: context.model.id.clone(),
            provider: context.model.provider.clone(),
            api: context.model.api.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            stop_reason: Some(manox_harness::types::StopReason::Aborted),
            raw_stop_reason: None,
            usage: Box::new(manox_harness::types::Usage::default()),
            error_message: Some("aborted".into()),
            timestamp: chrono::Utc::now(),
        })
    }
}

/// A provider stream that never resolves and ignores the abort — the shape
/// that must cost the future its life at the grace deadline.
struct StuckStream;

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for StuckStream {
    async fn stream(
        &self,
        _context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        std::future::pending::<()>().await;
        unreachable!("the stuck stream never resolves")
    }
}

#[tokio::test]
async fn a_panicking_stream_closes_the_turn_failed() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_with_stream(&dir, Arc::new(PanickingStream)).await;
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    let cwd = dir.path().join("proj");
    let sessions = dir.path().join("sessions");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();

    let settlement = run_turn(
        &mut session,
        TurnInput::Continue,
        &handle,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions,
        &cwd,
    )
    .await;
    let _ = cmd_tx;

    match &settlement.outcome {
        RunOutcome::Failed {
            terminal: Some(terminal),
            cause: FailureCause::Terminal,
        } => assert!(
            terminal.contains("provider stream exploded"),
            "the terminal error names the panic: {terminal}"
        ),
        other => panic!("a panicking provider fails the turn: {other:?}"),
    }
    // Exactly one durable close, and it is the failed one.
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    let finishes: Vec<_> = rows
        .iter()
        .filter_map(|record| match &record.entry {
            manox_harness::session::Event::TurnFinish {
                cancelled, failed, ..
            } => Some((*cancelled, *failed)),
            _ => None,
        })
        .collect();
    assert_eq!(finishes, vec![(false, true)], "one failed close");
    let starts = rows
        .iter()
        .filter(|record| {
            matches!(
                record.entry,
                manox_harness::session::Event::TurnStart { .. }
            )
        })
        .count();
    assert_eq!(
        starts, 1,
        "the turn's open edge lands exactly once, before the run"
    );
    let start_at = rows
        .iter()
        .position(|record| {
            matches!(
                record.entry,
                manox_harness::session::Event::TurnStart { .. }
            )
        })
        .expect("the open edge is on the chain");
    let finish_at = rows
        .iter()
        .position(|record| {
            matches!(
                record.entry,
                manox_harness::session::Event::TurnFinish { .. }
            )
        })
        .expect("the close is on the chain");
    assert!(
        start_at < finish_at,
        "the open edge must land before the close (start {start_at}, finish {finish_at})"
    );
}

/// The run future itself panicking: the supervisor's `catch_unwind` turns it
/// into a normal failed close (with the panic payload as the terminal text),
/// and the guard still lands exactly one durable row.
#[tokio::test]
async fn a_panicking_run_future_is_caught_and_closes_failed() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let session = steer_test_session(&dir).await;
    let cwd = dir.path().join("proj");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();
    let session_path = session.path().clone();
    let mut turn = TurnCommit::open(&session, &state, &notice_tx, &cwd);

    let drive = drive_run(
        async { panic!("run future exploded") },
        &handle,
        &mut cmd_rx,
        &mut turn,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &session_path,
    )
    .await;
    let _ = cmd_tx;
    assert_eq!(drive.panic.as_deref(), Some("run future exploded"));
    let outcome = outcome_of_drive(&drive);
    assert_eq!(
        outcome,
        RunOutcome::Failed {
            terminal: Some("run future exploded".into()),
            cause: FailureCause::Panic,
        },
        "the panic is the turn's own failure verdict"
    );
    turn.commit_turn(outcome, drive.abort_requested).await;

    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    let finishes: Vec<_> = rows
        .iter()
        .filter_map(|record| match &record.entry {
            manox_harness::session::Event::TurnFinish {
                cancelled, failed, ..
            } => Some((*cancelled, *failed)),
            _ => None,
        })
        .collect();
    assert_eq!(finishes, vec![(false, true)], "exactly one failed close");
}

#[tokio::test]
async fn an_abort_within_the_grace_closes_the_turn_cancelled() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_with_stream(&dir, Arc::new(ParkedStream)).await;
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    let cwd = dir.path().join("proj");
    let sessions = dir.path().join("sessions");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();

    let abort_tx = cmd_tx.clone();
    let abort = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let _ = abort_tx.send(SessionCmd::Abort);
    });
    let settlement = run_turn(
        &mut session,
        TurnInput::Continue,
        &handle,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions,
        &cwd,
    )
    .await;
    abort.abort();
    let _ = cmd_tx;

    assert_eq!(settlement.outcome, RunOutcome::Aborted);
    assert!(settlement.abort_requested);
    assert!(
        !state.is_degraded(),
        "an orderly abort keeps the session usable"
    );
    let (_id, _parent, cancelled, failed, _stranded) = turn_finish_row(&session).await;
    assert!(cancelled, "the abort verdict rides the row");
    assert!(!failed, "an abort is not a failure");
}

#[tokio::test]
async fn an_abort_beyond_the_grace_drops_the_run_and_degrades() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = session_with_stream(&dir, Arc::new(StuckStream)).await;
    session
        .append_message(AgentMessage::user("seed"))
        .await
        .unwrap();
    let cwd = dir.path().join("proj");
    let sessions = dir.path().join("sessions");
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();
    state.abort_grace_ms.store(100, Ordering::Relaxed);
    let live = Arc::new(Mutex::new(LiveTranscript::default()));
    let mut run_steers: Vec<String> = Vec::new();
    let mut shutdown_after_run = false;
    let mut harness_model = test_model();
    let handle = session.handle();

    let abort_tx = cmd_tx.clone();
    let abort = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let _ = abort_tx.send(SessionCmd::Abort);
    });
    let settlement = run_turn(
        &mut session,
        TurnInput::Continue,
        &handle,
        &mut cmd_rx,
        &mut run_steers,
        &mut shutdown_after_run,
        Arc::clone(&live),
        &state,
        &notice_tx,
        &mut harness_model,
        &sessions,
        &cwd,
    )
    .await;
    abort.abort();
    let _ = cmd_tx;

    assert_eq!(
        settlement.outcome,
        RunOutcome::Aborted,
        "the grace expiry still closes the turn"
    );
    assert!(state.is_degraded(), "a dropped run degrades the session");
    let (_id, _parent, cancelled, failed, _stranded) = turn_finish_row(&session).await;
    assert!(cancelled && !failed, "the row records the cancelled close");
}

/// The close is the turn's only dependency: it lands before any derived work,
/// and a projection that never runs (or fails) leaves the mirror stale without
/// ever reopening the turn.
#[tokio::test]
async fn the_close_does_not_depend_on_the_projection() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = steer_test_session(&dir).await;
    session
        .append_message(AgentMessage::user("hello"))
        .await
        .unwrap();
    session
        .append_message(partial_assistant("hi"))
        .await
        .unwrap();
    let cwd = dir.path().join("proj");
    let sessions = dir.path().join("sessions");
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();

    commit_for_test(
        &session,
        &Ok(vec![AgentMessage::user("hello"), partial_assistant("hi")]),
        false,
        Vec::new(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    // The durable row is the journal tail and the mirror was never touched.
    let (_id, _parent, cancelled, failed, _stranded) = turn_finish_row(&session).await;
    assert!(!cancelled && !failed);
    assert!(
        state.history.lock().unwrap().is_empty(),
        "the close runs no derived work"
    );

    // The projection rebuilds the mirror afterwards and appends no lifecycle
    // row of its own.
    let projection = Projection {
        appender: session.journal_appender(),
        state: Arc::clone(&state),
        sessions_dir: sessions.clone(),
        session_path: session.path().clone(),
        notice_tx: notice_tx.clone(),
        fallback_cwd: cwd.clone(),
    };
    project_turn(&projection).await;
    assert!(
        !state.history.lock().unwrap().is_empty(),
        "the projection rebuilds the mirror"
    );
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    let finishes = rows
        .iter()
        .filter(|record| {
            matches!(
                record.entry,
                manox_harness::session::Event::TurnFinish { .. }
            )
        })
        .count();
    assert_eq!(finishes, 1, "the projection never appends a close");
}

/// A panicked projection pass frees the single-flight slot: the next commit
/// can schedule another pass instead of freezing the mirrors for the session.
#[tokio::test]
async fn a_panicked_projection_pass_does_not_wedge_the_slot() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let session = steer_test_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let projection = Projection {
        appender: session.journal_appender(),
        state: Arc::clone(&state),
        sessions_dir: dir.path().join("sessions"),
        session_path: session.path().clone(),
        notice_tx,
        fallback_cwd: dir.path().to_path_buf(),
    };
    panic_next_projection();
    spawn_projection(projection);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            let running = state
                .projection
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .running;
            if !running {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a panicked pass must free the slot");
}

/// The last-resort close: a `TurnCommit` dropped between open and commit still
/// lands exactly one failed `turn_finish` and marks the session degraded.
#[tokio::test]
async fn a_dropped_turn_commit_closes_its_turn_failed() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let session = steer_test_session(&dir).await;
    let cwd = dir.path().join("proj");
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let state = test_engine_state();
    drop(TurnCommit::open(&session, &state, &notice_tx, &cwd));

    // `Drop` spawns the detached close; wait for its durable row.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    loop {
        let rows = session
            .journal_appender()
            .storage()
            .journal_range(0, u64::MAX)
            .await
            .unwrap();
        let finishes: Vec<(bool, bool)> = rows
            .iter()
            .filter_map(|record| match &record.entry {
                manox_harness::session::Event::TurnFinish {
                    cancelled, failed, ..
                } => Some((*cancelled, *failed)),
                _ => None,
            })
            .collect();
        if !finishes.is_empty() {
            assert_eq!(
                finishes,
                vec![(false, true)],
                "exactly one failed close, no duplicate"
            );
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the drop's close never landed"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert!(
        state.is_degraded(),
        "a turn dropped before its commit marks the session degraded"
    );
}

/// A panic that poisons a mirror lock must not become a panic loop: the next
/// pass recovers through the unpoisoning lock and rebuilds the mirror.
#[tokio::test]
async fn a_poisoned_mirror_does_not_panic_loop_the_projection() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let session = steer_test_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let projection = Projection {
        appender: session.journal_appender(),
        state: Arc::clone(&state),
        sessions_dir: dir.path().join("sessions"),
        session_path: session.path().clone(),
        notice_tx,
        fallback_cwd: dir.path().to_path_buf(),
    };
    panic_next_projection_mid_pass();
    spawn_projection(projection.clone());
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if !lock_mirror(&state.projection).running {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("the first (panicking) pass frees the slot");
    assert!(
        state.notes.lock().is_err(),
        "the mid-pass panic poisons the notes mirror"
    );

    let before = state.notes_gen.load(Ordering::SeqCst);
    spawn_projection(projection);
    tokio::time::timeout(std::time::Duration::from_secs(2), async {
        loop {
            if !lock_mirror(&state.projection).running {
                break;
            }
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("a poisoned mirror must not wedge the next pass");
    assert!(
        state.notes_gen.load(Ordering::SeqCst) > before,
        "the recovering pass rebuilt the mirror"
    );
    let notes = lock_mirror(&state.notes);
    assert!(
        notes.is_empty(),
        "the poisoned lock stays readable through the unpoisoning guard"
    );
}

// ── restore reconciliation ──────────────────────────────────────────────────

/// The last durable close: `(cancelled, failed, reason)`.
async fn last_turn_finish(session: &AgentSession) -> Option<(bool, bool, Option<String>)> {
    let rows = session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap();
    rows.iter().rev().find_map(|record| match &record.entry {
        manox_harness::session::Event::TurnFinish {
            cancelled,
            failed,
            reason,
            ..
        } => Some((*cancelled, *failed, reason.clone())),
        _ => None,
    })
}

async fn turn_finish_count(session: &AgentSession) -> usize {
    session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap()
        .iter()
        .filter(|record| {
            matches!(
                record.entry,
                manox_harness::session::Event::TurnFinish { .. }
            )
        })
        .count()
}

/// A Submit while a turn is held commits the held turn and starts the new
/// one: the ask cards are withdrawn with the turn, the durable close lands,
/// and nothing is parked outside the engine (`dspo/manox#899`).
#[tokio::test]
async fn a_submit_while_held_commits_the_held_turn() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let session = steer_test_session(&dir).await;
    let cwd = dir.path().join("proj");
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let state = test_engine_state();

    // A clean run that ends on a delivered ask holds its turn.
    state.question_gate.register_if_absent(
        "ask-1",
        crate::permission::PendingAuthMeta {
            tool_name: crate::tools::ASK_USER_QUESTION.to_string(),
            summary: "pick one".into(),
            input: serde_json::json!({ "question": "which?" }),
        },
    );
    let facts = commit_for_test(
        &session,
        &Ok(vec![
            AgentMessage::user("hello"),
            partial_assistant("let me ask"),
        ]),
        false,
        Vec::new(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;
    assert!(facts.held, "a delivered ask holds the turn");
    assert!(state.awaiting_answers.load(Ordering::Relaxed));
    assert_eq!(
        turn_finish_count(&session).await,
        0,
        "a held turn is not closed yet"
    );

    // The Submit path: the open cards dismiss, the held turn commits, and the
    // new turn is free to open.
    withdraw_open_asks(&session.journal_appender(), &state, &notice_tx, "dismissed").await;
    let held = state
        .held_settle
        .lock()
        .unwrap()
        .take()
        .expect("the turn is held");
    finish_held_settle(
        held,
        false,
        &session.journal_appender(),
        &state,
        &cwd,
        &notice_tx,
    )
    .await;

    assert!(!state.awaiting_answers.load(Ordering::Relaxed));
    assert!(!state.running.load(Ordering::Relaxed));
    assert_eq!(
        last_turn_finish(&session).await,
        Some((false, false, None)),
        "the held turn closes complete, through the same durable tail"
    );
    assert!(
        state.question_gate.pending_entries().is_empty(),
        "the cards died with their turn"
    );
}

/// A restored chain that ends inside a turn gets the close its previous
/// process never wrote — `cancelled: true`, `failed: false`, reason
/// `"host exited"` — and the replayed fold sees it. This is the user-row
/// shape: no `turn_start` row, only the user row that opened the turn.
#[tokio::test]
async fn restore_closes_an_interrupted_unstamped_turn_as_host_exited() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions = dir.path().join("sessions");
    session
        .append_message(AgentMessage::user("hello"))
        .await
        .unwrap();
    session
        .append_message(partial_assistant("partial"))
        .await
        .unwrap();
    let before = session.journal_range(0, u64::MAX).await.unwrap();
    assert!(
        crate::replay::replay_thread_state(&before)
            .open_turn
            .is_some(),
        "a chain whose tail is an open turn must be detected without turn_start"
    );

    let _ = rebuild_restored_state(&session, &sessions).await;

    let after = session.journal_range(0, u64::MAX).await.unwrap();
    assert_eq!(
        crate::replay::replay_thread_state(&after).open_turn,
        None,
        "the reconciliation closes the chain"
    );
    assert_eq!(
        last_turn_finish(&session).await,
        Some((true, false, Some("host exited".to_string()))),
        "the durable close is the cold seed's verdict"
    );

    // Idempotent: a second restore finds nothing to close.
    let count = turn_finish_count(&session).await;
    let _ = rebuild_restored_state(&session, &sessions).await;
    assert_eq!(turn_finish_count(&session).await, count);
}

/// The same reconciliation on an engine-owned chain (`turn_start` row, no
/// finish).
#[tokio::test]
async fn restore_closes_an_interrupted_turn_start_chain() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions = dir.path().join("sessions");
    session
        .append_message(AgentMessage::user("hello"))
        .await
        .unwrap();
    session
        .journal_appender()
        .append_typed("turn_start", serde_json::json!({}))
        .await
        .unwrap();
    session
        .append_message(partial_assistant("partial"))
        .await
        .unwrap();

    let before = session.journal_range(0, u64::MAX).await.unwrap();
    assert!(
        crate::replay::replay_thread_state(&before)
            .open_turn
            .is_some()
    );
    let _ = rebuild_restored_state(&session, &sessions).await;
    assert_eq!(
        last_turn_finish(&session).await,
        Some((true, false, Some("host exited".to_string())))
    );
}

/// A turn another live process owns is left alone: the restore's owner check
/// says the lease is normally the backstop, but the reconcile must not close
/// a turn a live process is driving.
#[tokio::test]
async fn restore_leaves_a_turn_its_live_owner_is_running() {
    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let mut session = steer_test_session(&dir).await;
    let sessions = dir.path().join("sessions");
    session
        .append_message(AgentMessage::user("hello"))
        .await
        .unwrap();
    // pid 1 is alive (init/launchd) and is never this process, so the owner
    // reads as a live foreign process.
    session
        .journal_appender()
        .append_typed("turn_start", serde_json::json!({ "owner": { "pid": 1 } }))
        .await
        .unwrap();

    let records = session.journal_range(0, u64::MAX).await.unwrap();
    let replayed = crate::replay::replay_thread_state(&records);
    assert!(replayed.open_turn.is_some());
    assert_eq!(replayed.open_turn_owner.map(|owner| owner.pid), Some(1));

    let _ = rebuild_restored_state(&session, &sessions).await;
    assert_eq!(
        last_turn_finish(&session).await,
        None,
        "restore must not close a live owner's turn"
    );
}

/// A stream that answers every provider request immediately with a
/// terminal assistant message carrying the request's model identity.
struct StaticStream;

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for StaticStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<manox_harness::types::AgentMessage, anyhow::Error> {
        Ok(AgentMessage::Assistant {
            content: vec![ContentBlock::Text {
                text: "ok".into(),
                signature: None,
            }],
            model: context.model.id.clone(),
            provider: context.model.provider.clone(),
            api: context.model.api.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            raw_stop_reason: None,
            stop_reason: Some(manox_harness::types::StopReason::Stop),
            usage: Box::new(manox_harness::types::Usage::default()),
            error_message: None,
            timestamp: chrono::Utc::now(),
        })
    }
}

/// Restores the two test models from their session references.
struct TestModelCatalog;

impl manox_harness::coding_agent::model_runtime::ModelCatalog for TestModelCatalog {
    fn resolve(&self, provider: &str, model_id: &str) -> Option<HarnessModel> {
        match (provider, model_id) {
            ("test", "test") => Some(test_model()),
            ("test", "new") => Some(test_model_switched()),
            _ => None,
        }
    }
}

/// The adopt after a restore mirrors what the reopened session's own
/// projection carries: the actor's working model and the shared slot follow
/// the harness (the journal rows the kernel restore folded), no re-apply,
/// and a chain with no `model_change` row restores the build default.
#[tokio::test]
async fn adopt_session_model_keeps_the_sessions_model_without_a_row() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let sessions = dir.path().join("sessions");
    tokio::fs::create_dir_all(&sessions).await.unwrap();

    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(StaticStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let runtime = ModelRuntime::new(resolver).with_catalog(Arc::new(TestModelCatalog));

    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(&sessions)
        .with_model_runtime(runtime.clone())
        .with_model(test_model_switched())
        .with_tools(vec![
            Arc::new(EchoTool) as Arc<dyn manox_harness::tool::AgentTool>
        ])
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();
    let path = session.path().clone();
    let _ = session.prompt("first turn").await.unwrap();
    session.close().await.unwrap();

    let mut reopened = create_agent_session()
        .with_model_runtime(runtime)
        .with_tools(vec![
            Arc::new(EchoTool) as Arc<dyn manox_harness::tool::AgentTool>
        ])
        .with_system_prompt("You are a test assistant.")
        .open(path)
        .await
        .unwrap();

    let state = test_engine_state();
    let mut harness_model = test_model();
    adopt_session_model(&mut reopened, &mut harness_model, &state).await;
    assert_eq!(
        harness_model.id, "new",
        "the reopened session's own model stands when the chain has no row"
    );
    assert_eq!(
        state.model.lock().unwrap().as_ref().map(|m| m.id.as_str()),
        Some("new"),
        "the shared model slot follows it"
    );
}

fn assistant_usage(cache_read: u64) -> manox_harness::types::Usage {
    manox_harness::types::Usage {
        input_tokens: 10,
        cache_read_input_tokens: cache_read,
        ..Default::default()
    }
}

fn assistant_request(usage: manox_harness::types::Usage) -> AgentMessage {
    AgentMessage::Assistant {
        content: Vec::new(),
        model: "deepseek-v4-flash".into(),
        provider: "DeepSeek".into(),
        api: "anthropic".into(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        stop_reason: Some(manox_harness::types::StopReason::Stop),
        raw_stop_reason: None,
        usage: Box::new(usage),
        error_message: None,
        timestamp: chrono::Utc::now(),
    }
}

#[test]
fn request_attribution_keys_turns_and_keeps_only_latest_request_per_model() {
    let (u1, u2, u3) = (
        assistant_usage(100),
        assistant_usage(200),
        assistant_usage(300),
    );
    let user = |id: Option<&str>| AgentMessage::User {
        content: Vec::new(),
        timestamp: chrono::Utc::now(),
        id: id.map(str::to_string),
    };
    let messages = vec![
        user(Some("client-1")),
        assistant_request(u1.clone()),
        assistant_request(u2.clone()),
        // A hidden Custom row (model context only) sits between the turns:
        // the walk keys off the user messages themselves, so it cannot shift
        // the attribution of either turn.
        AgentMessage::Custom {
            custom_type: "hidden".into(),
            content: Vec::new(),
            display: false,
            details: None,
            timestamp: chrono::Utc::now(),
        },
        user(None),
        assistant_request(u3.clone()),
    ];
    let (per_turn, per_model_last, last_turn) = request_attribution(&messages);

    // Each turn accumulates under its own triggering user message: the
    // client id when the message carries one (S3), the user-message ordinal
    // otherwise.
    assert_eq!(per_turn.len(), 2);
    assert_eq!(
        per_turn["client-1"],
        to_token_usage(&u1) + to_token_usage(&u2)
    );
    assert_eq!(per_turn["user-1"], to_token_usage(&u3));

    // The budget numerator is the single latest request, never a sum.
    let last = per_model_last
        .get("DeepSeek/deepseek-v4-flash")
        .expect("latest request keyed by provider/model");
    assert_eq!(last.cache_read_input_tokens, 300);

    // The key-free footer stamp is the last turn's own total.
    assert_eq!(last_turn, Some(to_token_usage(&u3)));
}

/// #920: the walk reads the kernel transcript alone. A chain whose derived
/// display mirror diverges (a hidden `Custom` row, a note entry) must neither
/// panic nor mis-key the turn's usage.
#[test]
fn request_attribution_ignores_the_derived_display_shape() {
    let messages = vec![
        AgentMessage::User {
            content: Vec::new(),
            timestamp: chrono::Utc::now(),
            id: Some("turn-a".into()),
        },
        assistant_request(assistant_usage(42)),
    ];
    let (per_turn, _, last_turn) = request_attribution(&messages);
    assert_eq!(per_turn.len(), 1);
    assert_eq!(per_turn["turn-a"].cache_read_input_tokens, 42);
    assert_eq!(
        last_turn.map(|usage| usage.cache_read_input_tokens),
        Some(42)
    );
}

/// The unified Steer surface's description teaches the whole loop: the
/// fresh-context boundary, the background mode, the permission channel,
/// definition discovery, and the run-id address lifecycle.
#[test]
fn steer_description_teaches_the_dispatch_contract() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let tool = crate::steer_bus::SteerTool::new(
        crate::steer_bus::AgentBus::new("thread-1".into(), tx),
        manox_harness::steer_bus::AgentId::Captain,
    );
    let rendered = tool.description();
    assert!(
        rendered.contains("fresh-context"),
        "description declares the fresh-context boundary: {rendered}"
    );
    assert!(
        rendered.contains("run_in_background"),
        "description declares the background mode: {rendered}"
    );
    assert!(
        rendered.contains("narrow"),
        "description declares the permission-narrowing channel: {rendered}"
    );
    assert!(
        rendered.contains("ListAgents"),
        "description names the definition discovery entry point: {rendered}"
    );
    assert!(
        rendered.contains("permanent address"),
        "description teaches the run-id address lifecycle: {rendered}"
    );
    assert!(
        rendered.contains("counts as activity"),
        "description teaches that guidance resets the idle budget: {rendered}"
    );
    assert!(
        rendered.contains("NOT the child's answer"),
        "the Inject ack is delivery-only: {rendered}"
    );
    assert!(
        rendered.contains("keeps its full context"),
        "description teaches the continuation contract: {rendered}"
    );
}

/// The waiting contract tracks the definition's `background` declaration:
/// the flag's schema text states that a background-default definition
/// cannot be foregrounded.
#[test]
fn steer_schema_states_the_background_default_is_not_an_override() {
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    let tool = crate::steer_bus::SteerTool::new(
        crate::steer_bus::AgentBus::new("thread-1".into(), tx),
        manox_harness::steer_bus::AgentId::Captain,
    );
    let schema = tool.parameters_schema();
    let hint = schema["properties"]["run_in_background"]["description"]
        .as_str()
        .expect("the flag carries a description");
    assert!(
        hint.contains("cannot foreground it"),
        "the flag states it is not an override: {hint}"
    );
}

/// The capability tag distinguishes write+bash defs (Sailor) from
/// read-only defs (Explore), surfaced through the `ListAgents` catalog —
/// no per-definition tool description exists anymore.
#[test]
fn subagent_capability_tags_write_bash_vs_read_only() {
    let mut registry = manox_harness::ext_point_agent::AgentRegistry::new();
    manox_harness::subagent::spawn::register_defaults(&mut registry);
    let sailor = registry.get("Sailor").expect("Sailor registered");
    let explore = registry.get("Explore").expect("Explore registered");
    assert_eq!(subagent_capability(sailor), "write+bash");
    assert_ne!(
        subagent_capability(sailor),
        "read-only",
        "Sailor routes async (not read-only)"
    );
    assert_eq!(
        subagent_capability(explore),
        "read-only",
        "Explore stays synchronous"
    );
}

#[test]
fn subagent_bash_description_forbids_background_and_drops_host_claims() {
    // The subagent Bash wrapper rejects `run_in_background` (N1: no
    // bare-spawn escape hatch) and its description must not carry the
    // host-session BashTool's false claims (state persists / approval).
    assert!(
        SUBAGENT_BASH_DESCRIPTION.contains("run_in_background"),
        "description flags background refusal"
    );
    assert!(
        !SUBAGENT_BASH_DESCRIPTION.contains("State persists"),
        "no state-persistence claim"
    );
    assert!(
        !SUBAGENT_BASH_DESCRIPTION.contains("requires user approval"),
        "no approval-gating claim for the ungated subagent session"
    );
}

/// `SubagentBashTool` must reject `run_in_background` (N1: no bare-spawn
/// escape hatch) while leaving foreground calls untouched. Uses a marker
/// inner so the gate is exercised without constructing a real BashTool.
struct MarkerBash;
#[async_trait::async_trait]
impl manox_harness::tool::AgentTool for MarkerBash {
    fn name(&self) -> &str {
        "Bash"
    }
    fn description(&self) -> &str {
        "marker"
    }
    fn is_read_only(&self) -> bool {
        false
    }
    fn requires_approval(&self, _: &serde_json::Value) -> bool {
        false
    }
    fn parameters_schema(&self) -> serde_json::Value {
        // Mirror the kernel BashTool's shape so the wrapper's strip is
        // exercised (run_in_background + unsandboxed get removed).
        serde_json::json!({
            "type": "object",
            "properties": {
                "command": {"type": "string"},
                "run_in_background": {"type": "boolean"},
                "unsandboxed": {"type": "boolean"}
            },
            "required": ["command"]
        })
    }
    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: tokio_util::sync::CancellationToken,
        _: &dyn manox_harness::tool::ToolContext,
    ) -> Result<manox_harness::tool::AgentToolResult, manox_harness::tool::ToolError> {
        Ok(manox_harness::tool::AgentToolResult::text("foreground-ok"))
    }
}

#[tokio::test]
async fn subagent_bash_refuses_background_but_allows_foreground() {
    use std::path::PathBuf;
    let tool = SubagentBashTool {
        inner: Arc::new(MarkerBash),
        escalation: None,
    };
    let ctx = manox_harness::tool::LocalToolContext::new(
        Arc::new(manox_harness::env::TokioExecutionEnv::new(PathBuf::from(
            "/tmp",
        ))),
        PathBuf::from("/tmp"),
        Arc::new(manox_harness::tool::ToolState::new()),
    );
    // Background: refused at the gate; the inner is never reached.
    let bg = tool
        .execute(
            "c1",
            serde_json::json!({"command": "echo hi", "run_in_background": true}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await;
    let err = bg.unwrap_err().to_string();
    assert!(
        err.contains("not available inside a subagent"),
        "background refused: {err}"
    );
    // Foreground: the gate passes and the inner runs.
    let fg = tool
        .execute(
            "c2",
            serde_json::json!({"command": "echo hi"}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .expect("foreground gate passes");
    let fg_text: String = fg
        .content
        .iter()
        .filter_map(|b| {
            if let manox_harness::types::ContentBlock::Text { text, .. } = b {
                Some(text.as_str())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(fg_text, "foreground-ok", "foreground reached the inner");
}

/// #1030 (4): a Sailor's bash bytes ride the inner tool's tap slot and
/// route under the parent session id stamped at assembly — the child
/// conversation's output belongs to the parent's panel.
#[tokio::test]
async fn subagent_bash_output_tap_routes_under_the_parent_session() {
    struct TapFwdOps;
    #[async_trait::async_trait]
    impl manox_harness::tools::bash::BashOperations for TapFwdOps {
        async fn exec(
            &self,
            request: manox_harness::tools::bash::BashExecRequest<'_>,
        ) -> Result<manox_harness::env::CommandResult, manox_harness::env::ExecutionError> {
            if let Some(on_data) = request.on_data {
                on_data(request.command.as_bytes());
            }
            Ok(manox_harness::env::CommandResult {
                stdout: request.command.to_string(),
                stderr: String::new(),
                exit_code: 0,
            })
        }
    }
    // The process-wide recording tap: installed once per test binary,
    // records keyed by session id.
    type TapRecords = std::sync::Mutex<Vec<(Option<String>, String, Vec<u8>)>>;
    static STORE: std::sync::OnceLock<TapRecords> = std::sync::OnceLock::new();
    fn store() -> &'static TapRecords {
        STORE.get_or_init(|| std::sync::Mutex::new(Vec::new()))
    }
    std::sync::OnceLock::<()>::new().get_or_init(|| {
        let _ = manox_harness::install_bash_output_tap(std::sync::Arc::new(|id, bytes| {
            store().lock().unwrap().push((
                id.session_id.clone(),
                id.exec_id.clone(),
                bytes.to_vec(),
            ));
        }));
    });

    let inner = manox_harness::bash::BashTool::new(
        std::sync::Arc::new(TapFwdOps),
        std::sync::Arc::new(manox_harness::BackgroundRegistry::new()),
    )
    .with_output_tap_session("tap-subagent-parent".to_string());
    let tool = SubagentBashTool {
        inner: Arc::new(inner),
        escalation: None,
    };
    let ctx = manox_harness::tool::LocalToolContext::new(
        Arc::new(manox_harness::env::TokioExecutionEnv::new(PathBuf::from(
            "/tmp",
        ))),
        PathBuf::from("/tmp"),
        Arc::new(manox_harness::tool::ToolState::new()),
    );
    tool.execute(
        "call-sailor",
        serde_json::json!({"command": "tap-sailor-marker", "cwd": ["/tmp"]}),
        tokio_util::sync::CancellationToken::new(),
        &ctx,
    )
    .await
    .unwrap();
    let guard = store().lock().unwrap();
    let hits: Vec<_> = guard
        .iter()
        .filter(|(s, _, _)| s.as_deref() == Some("tap-subagent-parent"))
        .collect();
    assert!(
        hits.iter().any(|(_, exec, bytes)| exec == "call-sailor"
            && String::from_utf8_lossy(bytes).contains("tap-sailor-marker")),
        "the sailor's bytes route under the parent session: {hits:?}"
    );
}

#[test]
fn subagent_bash_schema_strips_background_and_escalation_fields() {
    let tool = SubagentBashTool {
        inner: Arc::new(MarkerBash),
        escalation: None,
    };
    let schema = tool.parameters_schema();
    let props = schema["properties"]
        .as_object()
        .expect("schema has properties");
    assert!(
        !props.contains_key("run_in_background"),
        "run_in_background stripped from the subagent schema"
    );
    assert!(
        !props.contains_key("require_escalated"),
        "require_escalated stripped from the subagent schema"
    );
    assert!(
        !props.contains_key("justification"),
        "justification stripped from the subagent schema"
    );
    assert!(props.contains_key("command"), "command still advertised");
}

/// A dispatched subagent session persists under the provider's
/// host-injected session directory, and the header carries the dispatch
/// lineage (definition name + parent) from the descriptor. Without an
/// injected directory the transcript lives in a provider-internal
/// tempdir removed at settle — the lifecycle is no longer the caller's
/// to manage.
#[tokio::test]
async fn subagent_session_persists_under_host_dir_with_metadata() {
    use manox_harness::subagent::{SpawnProvider, SubagentRuntime};

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(StaticStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let runtime = ModelRuntime::new(resolver);

    let tools: Vec<Arc<dyn manox_harness::tool::AgentTool>> = vec![
        Arc::new(manox_harness::tools::read::ReadTool),
        Arc::new(manox_harness::tools::grep::GrepTool),
        Arc::new(manox_harness::tools::glob::GlobTool),
        Arc::new(manox_harness::tools::ls::LsTool),
    ];

    // Host-injected directory: the transcript persists there and the
    // header carries the dispatch lineage.
    let subagents = dir.path().join("subagents");
    let subagent_runtime = SubagentRuntime::new();
    let provider = SpawnProvider::new(tools.clone())
        .with_model_runtime(runtime.clone())
        .with_model(test_model())
        .with_session_dir(subagents.clone());
    subagent_runtime.register_provider_permanent(Arc::new(provider));
    let mut request = manox_harness::subagent::test_request("explore the manifest", "hi");
    request.kind = "Explore".into();
    request.persona = Some("read-only codebase explorer".into());
    request.parent_session = Some("thread-parent".into());
    request.cwd = cwd.clone();
    request.env = Arc::new(manox_harness::env::TokioExecutionEnv::new(cwd.clone()));
    let run = subagent_runtime
        .start("spawn", request)
        .await
        .expect("dispatch starts");
    let result = run.result().await;
    assert_eq!(
        result.stop_reason,
        manox_harness::subagent::StopReason::Completed,
        "the child completes: {result:?}"
    );
    // The canonical layout under the host-injected root: one directory per
    // run, `session.jsonl` inside.
    let mut entries = tokio::fs::read_dir(&subagents).await.unwrap();
    let mut header = None;
    while let Some(entry) = entries.next_entry().await.unwrap() {
        let path = entry
            .path()
            .join(manox_harness::session::identity::JOURNAL_FILE);
        if !path.is_file() {
            continue;
        }
        let content = tokio::fs::read_to_string(&path).await.unwrap();
        header = Some(content.lines().next().unwrap().to_string());
    }
    let header = header.expect("one canonical transcript under the host root");
    assert!(
        header.contains("\"metadata\":{\"subagent\":{")
            && header.contains("\"type\":\"Explore\"")
            && header.contains("\"parent\":\"thread-parent\""),
        "header must carry the subagent lineage: {header}"
    );
}

// ── K3/K2/K1: decision-point entries, journal authority, replay gate ──

/// One entry per replay-supported journal kind, in the payload shapes
/// the production write faces emit (`durable_journal_payload` and the
/// typed-append call sites). The K1 regression drives these through the
/// real append face and asserts the coverage list below against the
/// resulting chain.
fn scripted_state_rows() -> Vec<(&'static str, serde_json::Value)> {
    use serde_json::json;
    vec![
        ("turn_start", json!({})),
        ("agent_text_delta", json!({ "delta": "hel" })),
        ("agent_thinking_delta", json!({ "delta": "thinking..." })),
        (
            "tool_call",
            json!({ "callId": "call-1", "name": "Read", "title": "Read a file", "status": "pending_approval", "input": { "path": "/tmp/x" } }),
        ),
        (
            "approval",
            json!({ "kind": "request", "authId": "call-1", "payload": { "toolName": "Read", "summary": "s", "input": {} } }),
        ),
        (
            "approval",
            json!({ "kind": "decision", "authId": "call-1", "payload": { "toolName": "Read", "verdict": "allow_once" } }),
        ),
        (
            "tool_result",
            json!({ "callId": "call-1", "output": "ok", "isError": false }),
        ),
        (
            "tool_output_chunk",
            json!({ "callId": "call-1", "chunk": "stream" }),
        ),
        (
            "subagent_child",
            json!({ "agentId": "agent-1", "event": { "type": "started", "subagentType": "Sailor", "description": "d", "childId": "c-1" } }),
        ),
        (
            "subagent_progress",
            json!({ "agentId": "agent-1", "agentType": "Sailor", "toolUses": 2, "tokenUsage": null, "latestActivity": "working", "status": "running" }),
        ),
        (
            "retry",
            json!({ "attempt": 1, "maxAttempts": 3, "delaySecs": 2, "reason": "overloaded", "detail": null }),
        ),
        (
            "model_change",
            json!({ "provider": "test", "modelId": "replay-model" }),
        ),
        ("access_mode_change", json!({ "mode": "full-access" })),
        ("cwd_change", json!({ "cwd": "/replay/work" })),
        ("project_change", json!({ "path": "/replay/proj" })),
        (
            "plan_update",
            json!({ "snapshot": [{ "content": "step one", "status": "pending", "activeForm": "stepping" }] }),
        ),
        ("goal", json!({ "goal": { "objective": "replay" } })),
        ("title", json!({ "title": "replayed title" })),
        // An unknown suite slug rides along: journal rows are
        // string-typed, so a stored session replays without a compat read.
        (
            "browser_suites",
            json!({ "suites": ["webexplore", "chromeuse"] }),
        ),
        (
            "background_task",
            json!({ "snapshot": { "taskId": "task-1", "status": "running" } }),
        ),
        (
            "pinned_archived",
            json!({ "pinned": true, "archived": false }),
        ),
        (
            "pinned_archived",
            json!({ "pinned": false, "archived": true }),
        ),
        ("compaction_started", json!({ "tokensBefore": 1234 })),
        (
            "metrics",
            json!({ "metricType": "prefix_stability", "data": { "stabilityPct": 99, "systemChanged": false, "toolsChanged": false } }),
        ),
        ("stop", json!({ "reason": "end_turn" })),
        (
            "turn_finish",
            json!({ "cancelled": false, "failed": false, "strandedSteerIds": [] }),
        ),
        ("error", json!({ "message": "scripted error row" })),
    ]
}

/// K5 edge: the middleware pin (and the queued-submit drain
/// persistence) carries the POST-expansion text — the shape the run
/// announces — so a slash-command prompt's content-match skip holds
/// and the journal never double-entries. The raw text must NOT match
/// the pin.
#[tokio::test]
async fn prompt_pin_carries_the_expanded_text() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let resources = manox_harness::harness::HarnessResources {
        prompt_templates: vec![manox_harness::harness::PromptTemplate {
            name: "deploy".into(),
            content: "deploy $ARGUMENTS now".into(),
        }],
        ..Default::default()
    };
    let session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .with_resources(resources)
        .build()
        .await
        .unwrap();

    let id =
        persist_prompt_user_entry(&session, "/deploy service", &[], Some("rpc-x".into()), None)
            .await
            .expect("the origin path persists")
            .expect("an entry id comes back");
    let expanded =
        manox_harness::harness::expand_prompt_with(session.resources(), "/deploy service");
    assert_eq!(expanded, "deploy service now");
    let content_of = |text: &str| {
        serde_json::to_value(match prompt_user_message(text, &[]) {
            manox_harness::types::AgentMessage::User { content, .. } => content,
            _ => unreachable!("prompt_user_message builds a user message"),
        })
        .unwrap()
    };
    let appender = session.journal_appender();
    assert!(
        appender
            .take_accepted_user_entry(&content_of("/deploy service"))
            .is_none(),
        "the raw text must not match the pin"
    );
    assert_eq!(
        appender
            .take_accepted_user_entry(&content_of(&expanded))
            .as_deref(),
        Some(id.as_str()),
        "the expanded announce consumes the pin"
    );
}

/// Every on-disk `type` tag the replay-consistency regression must
/// cover: the full state-change vocabulary the fold and restore
/// rebuild consume, the transcript + lifecycle + delta kinds the
/// display projection consumes, and the two kernel-written faces
/// (`thinking_level_change`, `active_tools_change`). Tree-management
/// kinds (`leaf`, `label`, `session_info`, `branch_summary`,
/// `custom_message`) and the dedicated-path kinds (`message` is
/// covered by the real turn; `compaction` owns a richer append path
/// the typed face refuses by design) are out of the scripted set.
const REPLAY_COVERAGE_KINDS: &[&str] = &[
    "message",
    "turn_start",
    "turn_finish",
    "stop",
    "retry",
    "error",
    "agent_text_delta",
    "agent_thinking_delta",
    "tool_call",
    "tool_result",
    "tool_output_chunk",
    "subagent_child",
    "subagent_progress",
    "model_change",
    "cwd_change",
    "project_change",
    "thinking_level_change",
    "access_mode_change",
    "plan_update",
    "goal",
    "title",
    "browser_suites",
    "background_task",
    "approval",
    "pinned_archived",
    "compaction_started",
    "metrics",
    "custom",
    "active_tools_change",
];

fn entry_type_tag(entry: &manox_harness::session::Event) -> String {
    serde_json::to_value(entry)
        .ok()
        .and_then(|value| {
            value
                .get("type")
                .and_then(|tag| tag.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default()
}

/// K1 (L10) replay-consistency gate: a scripted session covering every
/// replay-supported journal kind — the live state (replay fold, restore
/// rebuild, display projection, cursor, transcript) must equal, field
/// by field, the state rebuilt from the on-disk file through the
/// production reload path (`builder.open`, the same seam `run_actor`'s
/// restore uses). Timestamps inside message payloads are the one
/// as-built exception (K5): the journal is the authority and they are
/// not a byte-for-byte assertion face, so the transcript comparison
/// strips them.
#[tokio::test]
async fn journal_replay_is_consistent_across_disk_reload() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let sessions = dir.path().join("sessions");

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0, // first call answers "done": the turn completes
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver_for = |stream: Arc<ToolRoundsStream>| {
        let resolver: manox_harness::agent_loop::StreamResolver =
            Arc::new(move |_m: &HarnessModel| {
                Ok(Arc::clone(&stream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
            });
        resolver
    };
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(sessions.clone())
        .with_model_runtime(ModelRuntime::new(resolver_for(Arc::clone(&stream))))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // A real turn: the user + assistant `message` entries land through
    // the persistence middleware (the deferred session materializes).
    session.prompt("replay consistency turn").await.unwrap();

    // One entry per supported kind through the production typed-append
    // face — the same `append_typed` the serializer runs.
    let appender = session.journal_appender();
    for (kind, payload) in scripted_state_rows() {
        appender
            .append_typed(kind, payload)
            .await
            .unwrap_or_else(|err| panic!("typed append `{kind}` must land: {err:#}"));
    }
    // The kernel-written faces: the reasoning-effort entry in its
    // on-disk vocabulary (the `set_thinking_level` clamp against a
    // non-thinking test model would record "off", which is not an
    // effort — the clamp is kernel-owned and harness-tested) and the
    // active-tool set through the production kernel face.
    appender
        .append_typed(
            "thinking_level_change",
            serde_json::json!({ "thinkingLevel": "max" }),
        )
        .await
        .unwrap();
    session
        .set_active_tools(vec!["Read".into(), "Grep".into()])
        .await
        .unwrap();
    // A UI annotation card (the display projection's `custom` face) —
    // appended through the same storage face persist_ui_note uses (the
    // resilient wrapper needs the actor's state/notice sink, which this
    // storage-level replay test does not run).
    let note_record = UiNoteRecord {
        kind: crate::db::UiNoteKind::Notice,
        data: serde_json::json!({ "text": "scripted note" }),
    };
    session
        .append_custom(UI_NOTE_CUSTOM_TYPE, serde_json::to_value(&note_record).ok())
        .await
        .unwrap();

    // ── Live-state capture. ──────────────────────────────────────────
    let live_records = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    let live_replay = crate::replay::replay_thread_state(&live_records);
    let live_rebuilt = rebuild_restored_state(&session, &sessions).await;
    let live_entries = session.context_entries().await.unwrap();
    let (live_display, live_notes) = adapt::entries_to_display(&live_entries);
    let live_cursor = appender.storage().journal_cursor().await;
    let strip_timestamps = |messages: &[AgentMessage]| -> Vec<serde_json::Value> {
        messages
            .iter()
            .map(|message| {
                let mut value = serde_json::to_value(message).unwrap();
                if let Some(object) = value.as_object_mut() {
                    object.remove("timestamp");
                }
                value
            })
            .collect()
    };
    let live_transcript = strip_timestamps(session.harness_messages());
    let live_path = session.path().to_path_buf();

    // The fold reflects the scripted decisions (the entries are the
    // authority — not empty defaults), last-wins per field.
    assert_eq!(live_replay.title.as_deref(), Some("replayed title"));
    assert_eq!(live_replay.pinned, Some(false));
    assert_eq!(live_replay.archived, Some(true));
    assert_eq!(live_replay.project, Some(Some("/replay/proj".into())));
    assert_eq!(live_replay.cwd.as_deref(), Some("/replay/work"));
    assert_eq!(
        live_replay.goal,
        Some(serde_json::json!({ "objective": "replay" }))
    );
    assert_eq!(
        live_rebuilt.title.as_deref(),
        Some("replayed title"),
        "restore rebuild must read the journal title"
    );
    assert!(!live_rebuilt.pinned && live_rebuilt.archived);
    assert_eq!(live_rebuilt.project, Some(PathBuf::from("/replay/proj")));
    assert_eq!(
        live_rebuilt.access_mode,
        AccessMode::FullAccess,
        "the chain's own access_mode_change row is the mode's authority"
    );
    assert_eq!(
        live_rebuilt.reasoning_effort,
        ReasoningEffort::Max,
        "the chain's own thinking_level_change row is the effort's authority"
    );

    // K2 cache repair: the diverging (here: empty) sidecar converges
    // toward the journal authority — INCLUDING the title (the repair
    // is enabled by the rename-route decision: a thread's sidecar
    // title is written only via the journaled rename route; the
    // direct writer `set_external_title` serves external TUI sessions,
    // which carry no journal chain and never reach this rebuild).
    let repaired = manox_harness::session_meta::load(&sessions, &live_path)
        .await
        .unwrap();
    assert_eq!(repaired.title.as_deref(), Some("replayed title"));
    assert!(!repaired.pinned && repaired.archived);
    assert_eq!(repaired.project.as_deref(), Some("/replay/proj"));
    // Plan state has no sidecar mirror anymore (W4): the journal is the
    // single source, so there is nothing to repair or assert here.

    // Coverage guard: every supported kind is actually on the chain —
    // a silently skipped kind would make the round-trip assertions
    // vacuous.
    let live_tags: std::collections::HashSet<String> = live_records
        .iter()
        .map(|record| entry_type_tag(&record.entry))
        .collect();
    for kind in REPLAY_COVERAGE_KINDS {
        assert!(
            live_tags.contains(*kind),
            "the scripted session must cover `{kind}`; on chain: {live_tags:?}"
        );
    }

    // ── Reload through the production path and re-capture. ──────────
    session.close().await.unwrap();
    let reloaded = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(sessions.clone())
        .with_model_runtime(ModelRuntime::new(resolver_for(Arc::clone(&stream))))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .open(live_path)
        .await
        .unwrap();
    let reloaded_records = reloaded.journal_range(0, u64::MAX).await.unwrap();
    let reloaded_replay = crate::replay::replay_thread_state(&reloaded_records);
    let reloaded_rebuilt = rebuild_restored_state(&reloaded, &sessions).await;
    let reloaded_entries = reloaded.context_entries().await.unwrap();
    let (reloaded_display, reloaded_notes) = adapt::entries_to_display(&reloaded_entries);
    let reloaded_cursor = reloaded.journal_cursor().await;
    let reloaded_transcript = strip_timestamps(reloaded.harness_messages());

    // ── Disk reload == live memory, field by field (§J.2). ──────────
    assert_eq!(
        live_replay, reloaded_replay,
        "the replay fold diverged across the disk round trip"
    );
    assert_eq!(
        live_rebuilt, reloaded_rebuilt,
        "the restore rebuild diverged across the disk round trip"
    );
    assert_eq!(
        live_records.len(),
        reloaded_records.len(),
        "the reloaded chain lost or gained entries"
    );
    for (live, reloaded) in live_records.iter().zip(&reloaded_records) {
        assert_eq!(live.seq, reloaded.seq, "seq diverged on the round trip");
        assert_eq!(
            serde_json::to_value(&live.entry).unwrap(),
            serde_json::to_value(&reloaded.entry).unwrap(),
            "entry `{}` diverged on the round trip",
            entry_type_tag(&live.entry)
        );
    }
    // The display comparison strips the per-message `id`: the mapping
    // mints a fresh UUID on every rebuild (it is not journal-derived),
    // so like message-payload timestamps (the K5 as-built note) it is
    // not a byte-for-byte assertion face. Everything else — roles,
    // content, note cards, ordering — must round-trip exactly. `timestamp`
    // is stripped for the same reason: the projection stamps wall-clock
    // time at rebuild, so the live and reloaded faces differ by whatever
    // seconds elapsed between them (the second-boundary flake this once
    // shipped as a CI-red).
    let display_shape = |display: &[HistoryEntry]| -> Vec<serde_json::Value> {
        display
            .iter()
            .map(|entry| {
                let mut value = serde_json::to_value(entry).unwrap();
                if let Some(message) = value.get_mut("Message").and_then(|m| m.as_object_mut()) {
                    message.remove("id");
                    message.remove("timestamp");
                }
                value
            })
            .collect()
    };
    assert_eq!(
        display_shape(&live_display),
        display_shape(&reloaded_display),
        "the display projection diverged across the disk round trip"
    );
    let note_shape = |notes: &[crate::db::PositionedNote]| -> Vec<serde_json::Value> {
        notes
            .iter()
            .map(|note| {
                serde_json::json!({
                    "afterMessage": note.after_message,
                    "note": serde_json::to_value(&note.note).unwrap(),
                })
            })
            .collect()
    };
    assert_eq!(
        note_shape(&live_notes),
        note_shape(&reloaded_notes),
        "the UI-note positions diverged across the disk round trip"
    );
    assert_eq!(
        live_cursor, reloaded_cursor,
        "the journal cursor diverged across the disk round trip"
    );
    assert_eq!(
        live_transcript, reloaded_transcript,
        "the transcript diverged across the disk round trip"
    );
    // The reloaded chain stays dense (L4): contiguous seq from 0 and
    // the cursor sits on the last record.
    for (index, record) in reloaded_records.iter().enumerate() {
        assert_eq!(record.seq, index as u64, "the reloaded chain is not dense");
    }
    assert_eq!(
        reloaded_cursor,
        reloaded_records
            .last()
            .map(|record| record.seq)
            .unwrap_or(0)
    );
}

/// K2 authority: the journal rebuild WINS over a diverging sidecar, and
/// the sidecar cache is repaired toward the journal. The session-mutable
/// config keys answer from the chain alone — a chain with no mode row
/// restores the bounded default, and a sidecar's stale config copy is
/// never read.
#[tokio::test]
async fn restored_state_repairs_the_cache_without_resurrecting_a_config_copy() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let sessions = dir.path().join("sessions");
    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(sessions.clone())
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    // A stale sidecar: the cache says one thing …
    manox_harness::session_meta::update(&sessions, session.path(), |meta| {
        meta.title = Some("stale sidecar title".into());
        meta.pinned = true;
        meta.archived = false;
        meta.project = Some("/stale/project".into());
    })
    .await
    .unwrap();
    // … the journal says another (K3's decision-point entries).
    let appender = session.journal_appender();
    appender
        .append_typed("title", serde_json::json!({ "title": "journal title" }))
        .await
        .unwrap();
    appender
        .append_typed(
            "pinned_archived",
            serde_json::json!({ "pinned": false, "archived": true }),
        )
        .await
        .unwrap();
    appender
        .append_typed(
            "project_change",
            serde_json::json!({ "path": "/journal/project" }),
        )
        .await
        .unwrap();
    appender
        .append_typed(
            "goal",
            serde_json::json!({ "goal": { "objective": "restored goal" } }),
        )
        .await
        .unwrap();

    let rebuilt = rebuild_restored_state(&session, &sessions).await;
    assert_eq!(rebuilt.title.as_deref(), Some("journal title"));
    assert!(!rebuilt.pinned);
    assert!(rebuilt.archived);
    assert_eq!(
        rebuilt.access_mode,
        AccessMode::Sandbox,
        "no mode row on the chain: the bounded default stands — the sidecar \
         holds no config answer anymore"
    );
    assert_eq!(rebuilt.project, Some(PathBuf::from("/journal/project")));
    // The rebuild passes the replayed journal snapshot through to the Ready
    // chain (the bridge seed's authority).
    assert_eq!(
        rebuilt
            .goal
            .as_ref()
            .and_then(|g| g.get("objective"))
            .and_then(|o| o.as_str()),
        Some("restored goal")
    );

    // The cache converged toward the authority in the same pass —
    // the title INCLUDED (the rename-route decision: the thread
    // sidecar title's only writer is the journaled rename route
    // scheduler, so a divergence is a stale cache, not a newer user
    // decision; external-session titles never reach this rebuild).
    let repaired = manox_harness::session_meta::load(&sessions, session.path())
        .await
        .unwrap();
    assert_eq!(repaired.title.as_deref(), Some("journal title"));
    assert!(!repaired.pinned && repaired.archived);
    assert_eq!(repaired.project.as_deref(), Some("/journal/project"));
    session.close().await.unwrap();
}

/// The sidecar fills only the fields the chain has never seen (title /
/// plan / project). The session-mutable config keys are NOT among them:
/// a chain without config rows restores the defaults — stale sidecar
/// copies are dead, no fallback read survives.
#[test]
fn restored_state_falls_back_to_the_sidecar_only_for_its_cache_fields() {
    let replayed = crate::replay::ReplayedThreadState::default();
    let meta = manox_harness::session_meta::SessionMeta {
        title: Some("sidecar title".into()),
        project: Some("/sidecar/project".into()),
        plan_snapshot: Some(serde_json::json!([{ "content": "step" }])),
        pinned: true,
        archived: true,
        ..Default::default()
    };
    let merged = merge_restored_state(&replayed, &meta);
    assert_eq!(merged.title.as_deref(), Some("sidecar title"));
    assert_eq!(merged.project, Some(PathBuf::from("/sidecar/project")));
    assert_eq!(
        merged.access_mode,
        AccessMode::Sandbox,
        "no mode row: the bounded default, never a sidecar answer"
    );
    assert_eq!(
        merged.reasoning_effort,
        ReasoningEffort::High,
        "no effort row: the bounded default, never a sidecar answer"
    );
    assert_eq!(
        merged.plan_snapshot,
        Some(serde_json::json!([{ "content": "step" }]))
    );
    assert!(merged.pinned && merged.archived);
}

/// The chain's own config rows are the sole authority: wherever the replay
/// carries a pick, the merge answers with it — a sidecar or an object row
/// has no vote.
#[test]
fn the_chains_config_rows_resolve_the_merge() {
    let replayed = crate::replay::ReplayedThreadState {
        access_mode: Some("sandbox".into()),
        reasoning_effort: Some("max".into()),
        ..Default::default()
    };
    let meta = manox_harness::session_meta::SessionMeta::default();
    let merged = merge_restored_state(&replayed, &meta);
    assert_eq!(merged.access_mode, AccessMode::Sandbox);
    assert_eq!(merged.reasoning_effort, ReasoningEffort::Max);
}

/// A cleared plan (the empty `plan_update` snapshot the facade
/// persists on clear) normalizes to the sidecar's absence semantics —
/// the rebuild must not resurrect an empty plan rail.
#[test]
fn cleared_plan_snapshot_normalizes_to_absence() {
    let replayed = crate::replay::ReplayedThreadState {
        plan_snapshot: Some(serde_json::json!([])),
        ..Default::default()
    };
    let meta = manox_harness::session_meta::SessionMeta::default();
    let merged = merge_restored_state(&replayed, &meta);
    assert_eq!(merged.plan_snapshot, None);
}

/// K3 (L3): the effort pick's durable row through the converged idle
/// apply — a real change lands one `thinking_level_change` carrying the
/// wire tier (the exact string the AHP fold reads back), a restate (the
/// restore seed's re-apply shape) lands none.
#[tokio::test]
async fn set_thinking_level_lands_one_row_and_a_restate_lands_none() {
    let dir = tempfile::tempdir().unwrap();
    let session = decision_rig_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let mut session = session;

    async fn effort_rows(session: &AgentSession) -> Vec<String> {
        session
            .journal_range(0, u64::MAX)
            .await
            .unwrap()
            .into_iter()
            .filter_map(|record| match record.entry {
                manox_harness::session::Event::ThinkingLevelChange { thinking_level, .. } => {
                    Some(thinking_level)
                }
                _ => None,
            })
            .collect()
    }

    apply_thinking_level(&mut session, &state, &notice_tx, Some("max".to_string())).await;
    assert_eq!(
        effort_rows(&session).await,
        vec!["max".to_string()],
        "the pick lands exactly one durable row in the wire form"
    );

    // Restating the level in force lands no duplicate (the restore seed
    // re-applies the replayed value the same way).
    apply_thinking_level(&mut session, &state, &notice_tx, Some("max".to_string())).await;
    assert_eq!(effort_rows(&session).await.len(), 1);
    session.close().await.unwrap();
}

/// K3 routing: a store-level decision row reaches the live actor's
/// command queue through the registry route, and the shutdown claim
/// lands queued rows in the journal even when they arrive behind the
/// actor's `Shutdown` break (the gateway archives right after dispose).
#[tokio::test]
async fn store_journal_rows_route_to_the_actor_and_the_shutdown_claim_lands_them() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let thread_id = format!("route-test-{}", uuid::Uuid::new_v4());

    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    register_engine_route(&thread_id, &cmd_tx);

    // Live route: the dispatch lands on the actor queue (send order =
    // persist order, §C.3).
    dispatch_store_journal_row(
        thread_id.clone(),
        None,
        "pinned_archived".into(),
        serde_json::json!({ "pinned": true, "archived": false }),
    );
    let queued = tokio::time::timeout(std::time::Duration::from_secs(5), cmd_rx.recv())
        .await
        .expect("the routed row must reach the actor queue")
        .expect("the channel stays open");
    match queued {
        SessionCmd::AppendJournal { kind, payload } => {
            assert_eq!(kind, "pinned_archived");
            assert_eq!(payload["pinned"], serde_json::json!(true));
        }
        _other => panic!("expected an AppendJournal row, got a different SessionCmd variant"),
    }

    // Shutdown claim: a row queued while the actor is exiting is
    // claimed under the registry lock and appended before close.
    let appender = session.journal_appender();
    dispatch_store_journal_row(
        thread_id.clone(),
        None,
        "pinned_archived".into(),
        serde_json::json!({ "pinned": false, "archived": true }),
    );
    let claimed = retire_and_claim_journal_rows(&thread_id, &mut cmd_rx);
    assert_eq!(claimed.len(), 1, "the queued row must be claimed");
    for (kind, payload) in claimed {
        append_row_fail_loud(&appender, kind, payload).await;
    }
    let rows = appender.storage().journal_range(0, u64::MAX).await.unwrap();
    assert!(
        rows.iter().any(|record| matches!(
            &record.entry,
            manox_harness::session::Event::PinnedArchived { pinned, archived, .. }
                if !*pinned && *archived
        )),
        "the claimed row must land in the journal"
    );

    // An unregistered route never accepts new rows: the dispatch waits for
    // the route's removal, then takes the cold path (no file here —
    // the row is skipped, which the wait+removal must not hang on).
    unregister_engine_route(&thread_id, &cmd_tx);
    dispatch_store_journal_row(
        thread_id.clone(),
        None,
        "pinned_archived".into(),
        serde_json::json!({ "pinned": true, "archived": true }),
    );
    // Give the spawned waiter a beat; the assertion is that the route
    // table stays clean (the test's global-state hygiene) and nothing
    // panics or hangs.
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert!(
        engine_routes().lock().unwrap().get(&thread_id).is_none(),
        "the test must leave the engine-route registry clean"
    );
    session.close().await.unwrap();
}

/// A minimal session for the K3 decision-point tests: a real jsonl
/// storage (deferred until first write), a scripted stream that is
/// never exercised, and the production builder path.
async fn decision_rig_session(dir: &tempfile::TempDir) -> AgentSession {
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let stream = Arc::new(ToolRoundsStream {
        rounds: 0,
        call: std::sync::atomic::AtomicUsize::new(0),
    });
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap()
}

/// K3 (L3) regression: the project-binding decision journals a
/// `project_change` entry alongside the sidecar cache write — pre-fix
/// the binding was written to the sidecar only, leaving the chain
/// without the authority K2 rebuilds from.
#[tokio::test]
async fn project_binding_journals_project_change_entry() {
    let dir = tempfile::tempdir().unwrap();
    let sessions = dir.path().join("sessions");
    let session = decision_rig_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    bind_project(
        &sessions,
        &session,
        Path::new("/bound/project"),
        &state,
        &notice_tx,
    )
    .await;

    let rows = session.journal_range(0, u64::MAX).await.unwrap();
    assert!(
        rows.iter().any(|record| matches!(
            &record.entry,
            manox_harness::session::Event::ProjectChange { path, .. }
                if path.as_deref() == Some("/bound/project")
        )),
        "the binding must journal a project_change entry; chain kinds: {:?}",
        rows.iter()
            .map(|record| entry_type_tag(&record.entry))
            .collect::<Vec<_>>()
    );
    // The sidecar cache follows (fast-list mirror, K2).
    let meta = manox_harness::session_meta::load(&sessions, session.path())
        .await
        .unwrap();
    assert_eq!(meta.project.as_deref(), Some("/bound/project"));
    session.close().await.unwrap();
}

/// K3 (L3): the access-mode decision settles the gate, notifies the UI,
/// and lands its durable row — one `access_mode_change` per real change,
/// nothing for a restate. The journal is the mode's authority; a second
/// copy in the chain or the sidecar would only give "which one is in
/// force" a second answer.
#[tokio::test]
async fn access_mode_decision_lands_one_row_and_restates_land_none() {
    let dir = tempfile::tempdir().unwrap();
    let session = decision_rig_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    apply_access_mode(&session, &state, AccessMode::FullAccess, &notice_tx).await;

    assert_eq!(state.gate.mode(), AccessMode::FullAccess);
    {
        let records = session.journal_range(0, u64::MAX).await.unwrap();
        let modes: Vec<_> = records
            .iter()
            .filter_map(|record| match &record.entry {
                manox_harness::session::Event::AccessModeChange { mode, .. } => Some(mode.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            modes,
            vec!["full-access"],
            "the decision lands exactly one durable row"
        );
    }

    // The decision still notifies — that is how the UI learns the switch.
    // Bounded: a missing emission must fail the test, not hang it.
    let notice = tokio::time::timeout(std::time::Duration::from_secs(5), notice_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the mode decision must reach the notice face"))
        .expect("the notice channel must stay open");
    let BackendNotice::Event(event) = notice else {
        panic!("the mode decision must ride a ThreadEvent notice");
    };
    let ThreadEvent::AccessModeChanged { mode } = *event else {
        panic!("expected AccessModeChanged");
    };
    assert_eq!(mode, AccessMode::FullAccess);
    assert!(
        durable_journal_payload(&ThreadEvent::AccessModeChanged { mode }).is_none(),
        "the actor's apply lands the row; the notice tap must not add a second one"
    );

    // A restate of the mode the journal already carries is silent: no
    // second row, the durable baseline having moved.
    apply_access_mode(&session, &state, AccessMode::FullAccess, &notice_tx).await;
    let records = session.journal_range(0, u64::MAX).await.unwrap();
    let mode_rows = records
        .iter()
        .filter(|record| {
            matches!(
                &record.entry,
                manox_harness::session::Event::AccessModeChange { .. }
            )
        })
        .count();
    assert_eq!(mode_rows, 1, "a restate lands no duplicate row");
    session.close().await.unwrap();
}

/// A fresh session chain establishment journals exactly one
/// `cwd_change` witness for the effective working directory (the
/// follow stream's projection fold never sees the session file's
/// header), plus one `CwdChanged` on the notice face.
#[tokio::test]
async fn establishment_journals_one_cwd_witness() {
    let dir = tempfile::tempdir().unwrap();
    let session = decision_rig_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, mut notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    announce_established_cwd(&session, &state, &notice_tx).await;

    let projected_str = session.projected_cwd().await.to_string_lossy().into_owned();
    let rows = session.journal_range(0, u64::MAX).await.unwrap();
    let witnesses = rows
        .iter()
        .filter(|record| {
            matches!(
                &record.entry,
                manox_harness::session::Event::CwdChange { cwd, .. }
                    if *cwd == projected_str
            )
        })
        .count();
    assert_eq!(
        witnesses,
        1,
        "establishment journals exactly one cwd_change witness; chain kinds: {:?}",
        rows.iter()
            .map(|record| entry_type_tag(&record.entry))
            .collect::<Vec<_>>()
    );
    let notice = tokio::time::timeout(std::time::Duration::from_secs(5), notice_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("the establishment must reach the notice face"))
        .expect("the notice channel must stay open");
    let BackendNotice::Event(event) = notice else {
        panic!("the establishment must ride a ThreadEvent notice");
    };
    let ThreadEvent::CwdChanged { path } = *event else {
        panic!("expected CwdChanged");
    };
    assert_eq!(path, projected_str);
    session.close().await.unwrap();
}

/// The working-directory switch onto the already-projected tail is
/// witness-free (the establishment announcement stays the chain's
/// single `cwd_change`); a switch onto a different directory lands its
/// own durable move.
#[tokio::test]
async fn bind_order_leaves_exactly_one_cwd_witness_on_the_new_chain() {
    let dir = tempfile::tempdir().unwrap();
    let mut session = decision_rig_session(&dir).await;
    let state = test_engine_state();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();

    let project = session.projected_cwd().await;
    announce_established_cwd(&session, &state, &notice_tx).await;
    handle_set_cwd(&mut session, &state, &notice_tx, &project).await;

    let rows = session.journal_range(0, u64::MAX).await.unwrap();
    let witnesses = rows
        .iter()
        .filter(|record| {
            matches!(
                &record.entry,
                manox_harness::session::Event::CwdChange { .. }
            )
        })
        .count();
    assert_eq!(
        witnesses, 1,
        "the no-op switch must not stack atop the establishment witness"
    );

    let other = dir.path().to_path_buf();
    handle_set_cwd(&mut session, &state, &notice_tx, &other).await;
    let rows = session.journal_range(0, u64::MAX).await.unwrap();
    let tail = rows.iter().rev().find_map(|record| match &record.entry {
        manox_harness::session::Event::CwdChange { cwd, .. } => Some(cwd.clone()),
        _ => None,
    });
    assert_eq!(
        tail.as_deref(),
        Some(other.to_string_lossy().as_ref()),
        "a switch onto a different directory still lands its own durable move"
    );
    session.close().await.unwrap();
}

/// Hot-switch contract: `set_access_mode` lands the mode on the live
/// gate before the actor ever drains its queue, so a mid-turn switch
/// governs the very next tool call (every resolver reads the gate per
/// call). The queued command below still carries the durable half.
#[tokio::test]
async fn set_access_mode_writes_the_gate_before_the_actor_drains() {
    let state = test_engine_state();
    assert_eq!(state.gate.mode(), AccessMode::default());
    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SessionCmd>();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let bus = crate::steer_bus::AgentBus::new("test-thread".into(), notice_tx);
    let engine = Engine {
        cmd_tx,
        state: Arc::clone(&state),
        bus,
    };

    ThreadEngine::set_access_mode(&engine, AccessMode::FullAccess);

    // The gate flipped with no actor running at all.
    assert_eq!(state.gate.mode(), AccessMode::FullAccess);
    // The durable command is still queued, in order, with the same value.
    match cmd_rx.try_recv() {
        Ok(SessionCmd::SetAccessMode(mode)) => {
            assert_eq!(mode, AccessMode::FullAccess)
        }
        Ok(_) => panic!("a different command rode the queue for one switch"),
        Err(_) => panic!("the switch must still queue its durable command"),
    }
    assert!(
        cmd_rx.try_recv().is_err(),
        "nothing else may ride the queue for one switch"
    );
}

// ── #805 companion: embedder tools registered AFTER session assembly
// must reach the live tool table. The VS Code host registers only once
// it learns the session id — i.e. after Open/Create spawned the engine
// — so the one-time `build_tools` snapshot is stale by construction:
// the adapters reach neither the model's schema nor `execute_one`'s
// dispatch table, and the model's call fails with
// `Tool not found: <name>`. These tests pin the per-Prompt
// refresh (`refresh_embedder_tools`, the call the actor makes before
// every run) at the exact breakage point: a real AgentSession, the
// real process provider slot, and a stub model that streams a
// `tool_use` for the registered name — dispatch must reach the
// adapter (the in-engine stand-in for the server's `InvokeClientTool`
// round trip) instead of the not-found error. The register-before-
// assembly order stays covered by `build_tools` itself (plus the
// napi-edge test in manox-napi); register-after is the shipping VS
// Code flow.

/// Guard for the process-wide provider slot across the tests here
/// (mirrors session-core's `lock_globals`; the slot is last-wins).
static EMBEDDER_SLOT_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// A client tool that records its own executions — the in-engine
/// stand-in for the `EmbedderToolAdapter`'s `InvokeClientTool` call.
#[derive(Clone)]
struct ProbeClientTool {
    invocations: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl manox_harness::tool::AgentTool for ProbeClientTool {
    fn name(&self) -> &str {
        "probe"
    }
    fn description(&self) -> &str {
        "registered after the session was assembled"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    // The GenCodeChain registration is `read_only: true`; a gated
    // probe would park the run on an approval card.
    fn is_read_only(&self) -> bool {
        true
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: tokio_util::sync::CancellationToken,
        _ctx: &dyn manox_harness::tool::ToolContext,
    ) -> Result<manox_harness::tool::AgentToolResult, manox_harness::tool::ToolError> {
        self.invocations
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(manox_harness::tool::AgentToolResult::text("probe-ok"))
    }
}

/// Provider standing in for `AgentServerEmbedderTools`: hands out the
/// probe tool for one session id only once the test "registers" it —
/// mirroring `RegisterSessionTools` landing into the server map.
struct ProbeProvider {
    registered: Arc<std::sync::atomic::AtomicBool>,
    tool: ProbeClientTool,
    session_id: &'static str,
}

impl crate::embedder_tools::EmbedderToolProvider for ProbeProvider {
    fn tools_for(&self, session_id: &str) -> Vec<Arc<dyn manox_harness::tool::AgentTool>> {
        if self.registered.load(std::sync::atomic::Ordering::SeqCst)
            && session_id == self.session_id
        {
            vec![Arc::new(self.tool.clone()) as Arc<dyn manox_harness::tool::AgentTool>]
        } else {
            Vec::new()
        }
    }
}

/// Scripted provider: round 1 emits a `probe` tool_use (and
/// records whether the mounted schema advertised the tool); round 2
/// settles with plain text.
struct ProbeRoundStream {
    calls: std::sync::atomic::AtomicUsize,
    advertised: Arc<std::sync::atomic::AtomicBool>,
}

fn probe_tool_use(context: &manox_harness::types::AgentContext) -> AgentMessage {
    AgentMessage::Assistant {
        content: vec![ContentBlock::ToolUse {
            id: "probe-1".into(),
            name: "probe".into(),
            input: serde_json::json!({}),
            thought_signature: None,
        }],
        model: context.model.id.clone(),
        provider: context.model.provider.clone(),
        api: context.model.api.clone(),
        response_model: None,
        response_id: None,
        diagnostics: None,
        raw_stop_reason: None,
        stop_reason: Some(manox_harness::types::StopReason::ToolUse),
        usage: Box::new(manox_harness::types::Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        }),
        error_message: None,
        timestamp: chrono::Utc::now(),
    }
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for ProbeRoundStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if n == 0 {
            if context.tools.iter().any(|t| t.name() == "probe") {
                self.advertised
                    .store(true, std::sync::atomic::Ordering::SeqCst);
            }
            return Ok(probe_tool_use(context));
        }
        Ok(text_assistant(context, "settled"))
    }
}

/// Register-after-assembly, full end to end: the provider slot exists
/// but returns NOTHING at session build (the map is empty when the
/// engine spawns), the registration lands afterwards, and the refresh
/// must surface the tool in the model's schema AND dispatch the
/// stub's tool_use into the adapter (not `Tool not found`).
// The std guard only serializes tests against each other on the
// process-wide provider slot; a current-thread test runtime has no
// re-entrant taker, so holding it across the test's own awaits is safe.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn embedder_tool_registered_after_assembly_reaches_schema_and_dispatch() {
    let _slot = EMBEDDER_SLOT_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let advertised = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::embedder_tools::set_provider(Arc::new(ProbeProvider {
        registered: Arc::clone(&registered),
        tool: ProbeClientTool {
            invocations: Arc::clone(&invocations),
        },
        session_id: "embedder-after",
    }));

    let stream = Arc::new(ProbeRoundStream {
        calls: std::sync::atomic::AtomicUsize::new(0),
        advertised: Arc::clone(&advertised),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();
    // The buggy state, pinned: at assembly the registration has not
    // landed, so the mounted table carries no client adapter — the
    // model never sees it and its call fails with `Tool not found`.
    assert!(
        !session.tools().iter().any(|n| n == "probe"),
        "precondition: assembly must NOT contain the late registration"
    );

    let state = test_engine_state();
    // The host registers — the `RegisterSessionTools` write landing
    // into the AgentServer map after the engine spawned.
    registered.store(true, std::sync::atomic::Ordering::SeqCst);

    // What the actor does at the start of every `Prompt`.
    refresh_embedder_tools(
        &mut session,
        "embedder-after",
        &state.gate,
        &state.active_tool_mirror,
    )
    .await;
    assert!(
        session.tools().iter().any(|n| n == "probe"),
        "refresh must surface the late registration in the tool table: {:?}",
        session.tools()
    );

    // And the round trip proves dispatch (not just the schema): the
    // stub's tool_use must land in the adapter, not in the
    // `Tool not found` arm of `execute_one`.
    let messages = session
        .prompt("use the host tool")
        .await
        .expect("the stub run completes");
    assert!(
        advertised.load(std::sync::atomic::Ordering::SeqCst),
        "the provider request schema must advertise probe"
    );
    assert_eq!(
        invocations.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the tool_use must dispatch into the registered adapter"
    );
    let serialized = serde_json::to_string(&messages).unwrap();
    assert!(
        !serialized.contains("Tool not found"),
        "dispatch must not answer with the not-found error: {serialized}"
    );
    assert!(serialized.contains("probe-ok"));

    crate::embedder_tools::drop_provider_for_test();
}

/// The narrowed-selection timing variant: a session whose active set
/// was narrowed (browser-suite-toggle shape) BEFORE the registration
/// lands must still dispatch the late tool — the refresh must widen
/// the selection, since `apply_active_tools` would otherwise filter
/// the freshly mounted adapter out again (schema present, dispatch
/// still `Tool not found` — the exact split the bug report showed).
// The std guard only serializes tests against each other on the
// process-wide provider slot; a current-thread test runtime has no
// re-entrant taker, so holding it across the test's own awaits is safe.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn late_registration_lands_in_the_active_selection_of_a_narrowed_session() {
    let _slot = EMBEDDER_SLOT_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let advertised = Arc::new(std::sync::atomic::AtomicBool::new(false));
    crate::embedder_tools::set_provider(Arc::new(ProbeProvider {
        registered: Arc::clone(&registered),
        tool: ProbeClientTool {
            invocations: Arc::clone(&invocations),
        },
        session_id: "embedder-narrowed",
    }));

    let stream = Arc::new(ProbeRoundStream {
        calls: std::sync::atomic::AtomicUsize::new(0),
        advertised: Arc::clone(&advertised),
    });
    let stream_for_resolver = Arc::clone(&stream);
    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();
    // Narrowed selection with no client tool in it.
    session.set_active_tools(vec![]).await.unwrap();
    registered.store(true, std::sync::atomic::Ordering::SeqCst);

    let state = test_engine_state();
    refresh_embedder_tools(
        &mut session,
        "embedder-narrowed",
        &state.gate,
        &state.active_tool_mirror,
    )
    .await;

    assert!(
        session.tools().iter().any(|n| n == "probe"),
        "the adapter must be mounted: {:?}",
        session.tools()
    );
    let active = session.active_tool_names().expect("selection stays Some");
    assert!(
        active.iter().any(|n| n == "probe"),
        "the narrowed selection must widen to the fresh registration: {active:?}"
    );

    let messages = session
        .prompt("use the host tool")
        .await
        .expect("the stub run completes");
    assert!(
        advertised.load(std::sync::atomic::Ordering::SeqCst),
        "the provider request schema must advertise probe"
    );
    assert_eq!(
        invocations.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the tool_use must dispatch into the registered adapter"
    );
    let serialized = serde_json::to_string(&messages).unwrap();
    assert!(
        !serialized.contains("Tool not found"),
        "dispatch must not answer with the not-found error: {serialized}"
    );

    crate::embedder_tools::drop_provider_for_test();
}

/// A withdrawn registration must leave the table AND a narrowed active
/// selection: the refresh replaces the recorded old set with the fresh
/// one, and an empty fresh set is a full removal. This pins the
/// record-based discriminator — with no name prefix to match on, the
/// removal path is exactly the record drifting to empty.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn withdrawn_registration_leaves_the_table_and_the_active_selection() {
    let _slot = EMBEDDER_SLOT_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    crate::embedder_tools::set_provider(Arc::new(ProbeProvider {
        registered: Arc::clone(&registered),
        tool: ProbeClientTool {
            invocations: Arc::clone(&invocations),
        },
        session_id: "embedder-withdraw",
    }));

    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(StaticStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    registered.store(true, std::sync::atomic::Ordering::SeqCst);
    let state = test_engine_state();
    refresh_embedder_tools(
        &mut session,
        "embedder-withdraw",
        &state.gate,
        &state.active_tool_mirror,
    )
    .await;
    assert!(
        session.tools().iter().any(|n| n == "probe"),
        "the registration must mount: {:?}",
        session.tools()
    );
    // Narrow WITH the embedder name in the selection, then withdraw.
    session
        .set_active_tools(vec!["Read".into(), "probe".into()])
        .await
        .unwrap();

    registered.store(false, std::sync::atomic::Ordering::SeqCst);
    refresh_embedder_tools(
        &mut session,
        "embedder-withdraw",
        &state.gate,
        &state.active_tool_mirror,
    )
    .await;

    assert!(
        !session.tools().iter().any(|n| n == "probe"),
        "the withdrawal must remove the adapter: {:?}",
        session.tools()
    );
    let active = session.active_tool_names().expect("selection stays Some");
    assert_eq!(
        active,
        vec!["Read"],
        "the narrowed selection must drop the withdrawn name: {active:?}"
    );
    assert_eq!(
        invocations.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the probe was never dispatched in this test"
    );

    crate::embedder_tools::drop_provider_for_test();
}

/// The refresh's rewritten selection must reach the ToolsPipeTool's
/// nested-call admission source in the same breath: after the embedder
/// refresh widens a narrowed selection, the engine's [`ActiveToolMirror`]
/// reads exactly what `session.active_tool_names()` reports. Seeding the
/// mirror with the PRE-refresh set pins that the sync lives inside the
/// refresh itself — a caller-side or absent sync would leave the stale
/// narrowed set in the mirror and let the gap reopen.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn embedder_refresh_syncs_the_active_tool_mirror() {
    let _slot = EMBEDDER_SLOT_LOCK.lock().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let registered = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let invocations = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    crate::embedder_tools::set_provider(Arc::new(ProbeProvider {
        registered: Arc::clone(&registered),
        tool: ProbeClientTool {
            invocations: Arc::clone(&invocations),
        },
        session_id: "embedder-mirror",
    }));

    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(|_m: &HarnessModel| {
        Ok(Arc::new(StaticStream) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();
    // Narrowed selection with no client tool in it — the browser-suite
    // toggle shape — and the mirror seeded from that pre-refresh truth
    // (the actor's post-open sync shape).
    session.set_active_tools(vec![]).await.unwrap();
    let mirror = ActiveToolMirror::default();
    mirror.sync_from(&session);
    assert_eq!(
        mirror.getter()(),
        session.active_tool_names(),
        "precondition: the mirror tracks the narrowed selection"
    );

    // The registration lands and the refresh widens the authoritative set.
    registered.store(true, std::sync::atomic::Ordering::SeqCst);
    let state = test_engine_state();
    refresh_embedder_tools(&mut session, "embedder-mirror", &state.gate, &mirror).await;

    let active = session.active_tool_names().expect("selection stays Some");
    assert!(
        active.iter().any(|n| n == "probe"),
        "the refresh widened the authoritative set: {active:?}"
    );
    assert_eq!(
        mirror.getter()(),
        session.active_tool_names(),
        "the mirror must read exactly the session's authoritative selection \
         after the refresh: mirror={:?} session={active:?}",
        mirror.getter()()
    );

    crate::embedder_tools::drop_provider_for_test();
}

/// A stale (restore-reparked) ask card never holds a turn: only cards a
/// run of this process delivered count toward the hold, so a restart with
/// an open card cannot wedge the next clean run's settle.
#[test]
fn stale_reparked_ask_never_holds_a_turn() {
    let state = test_engine_state();
    // The stale card: registered by restore AND marked stale.
    {
        let mut stale = state.stale_questions.lock().unwrap();
        stale.insert("stale-1".into());
    }
    let meta = crate::permission::PendingAuthMeta {
        tool_name: crate::tools::ASK_USER_QUESTION.to_string(),
        summary: "t".into(),
        input: serde_json::json!({}),
    };
    assert!(
        state
            .question_gate
            .register_if_absent("stale-1", meta.clone())
    );
    assert!(
        !run::live_ask_pending(&state),
        "a lone stale card must not hold"
    );
    // A live card (delivered by a run of this process) holds.
    assert!(state.question_gate.register_if_absent("live-1", meta));
    assert!(
        run::live_ask_pending(&state),
        "a live card holds even beside stale ones"
    );
}

/// Every `model_change` row's model id, in chain order — the durable view
/// of the model history, deferred file included.
async fn session_model_changes(session: &AgentSession) -> Vec<String> {
    session
        .journal_appender()
        .storage()
        .journal_range(0, u64::MAX)
        .await
        .unwrap()
        .iter()
        .filter_map(|r| match &r.entry {
            manox_harness::session::Event::ModelChange { model_id, .. } => Some(model_id.clone()),
            _ => None,
        })
        .collect()
}

/// The idle `SetModel` landing's durable half: a servable pick appends
/// its `model_change` row synchronously — the exact link the silent-switch
/// bug broke (an accepted echo with no journal row meant every reopen
/// snapped back to the old model). The journal is the pick's durable
/// authority; a re-pick of the model already in force lands no second row.
#[tokio::test]
async fn an_idle_set_model_lands_its_row() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    let resolver: manox_harness::agent_loop::StreamResolver = Arc::new(
        |_m: &HarnessModel| -> Result<Arc<dyn manox_harness::agent_loop::StreamFn>, anyhow::Error> {
            // Construction-time resolution must succeed; no request ever
            // runs in this test.
            Ok(Arc::new(manox_harness::AnthropicStreamFn::new("test-key")))
        },
    );
    let runtime = ModelRuntime::new(resolver);
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(runtime)
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let state = test_engine_state();
    let mut harness_model = test_model();
    land_set_model(
        &mut session,
        &mut harness_model,
        &state,
        test_model_switched(),
    )
    .await;

    assert_eq!(harness_model.id, "new", "the mirrors follow the landing");
    assert_eq!(
        state.model.lock().unwrap().as_ref().map(|m| m.id.clone()),
        Some("new".to_string())
    );
    assert_eq!(
        session_model_changes(&session).await,
        vec!["new".to_string()],
        "the pick's durable home is the journal: one row naming the switch"
    );

    // A restate of the model already in force is a no-op at the actor's
    // own guard (the working mirror), let alone a second row.
    land_set_model(
        &mut session,
        &mut harness_model,
        &state,
        test_model_switched(),
    )
    .await;
    assert_eq!(session_model_changes(&session).await.len(), 1);
}

/// The idle `SetModel` landing's fallback: when the session refuses the
/// switch (here: its resolver cannot serve the pick), the queueing semantics
/// of the mid-run arm take over — the mirrors land, effective at the next
/// request boundary — instead of the switch dying after the dispatch was
/// already echoed as accepted. A durable refusal journals nothing: the
/// queued switch's row, if any, is the boundary's business.
#[tokio::test]
async fn an_idle_set_model_refused_by_the_durable_path_lands_via_the_queue() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();

    // The resolver serves the construction model and refuses the switch
    // target — the credential-vanished shape between the dispatch-time
    // preflight and the actor.
    let resolver: manox_harness::agent_loop::StreamResolver =
        Arc::new(move |m: &HarnessModel| -> Result<Arc<dyn manox_harness::agent_loop::StreamFn>, anyhow::Error> {
            if m.id == "new" {
                Err(anyhow::anyhow!("credential gone"))
            } else {
                Ok(Arc::new(manox_harness::AnthropicStreamFn::new("test-key")))
            }
        });
    let runtime = ModelRuntime::new(resolver);
    let mut session = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("sessions"))
        .with_model_runtime(runtime)
        .with_model(test_model())
        .with_system_prompt("You are a test assistant.")
        .build()
        .await
        .unwrap();

    let state = test_engine_state();
    let mut harness_model = test_model();
    land_set_model(
        &mut session,
        &mut harness_model,
        &state,
        test_model_switched(),
    )
    .await;

    assert_eq!(
        harness_model.id, "new",
        "a refused durable path falls back to the queued switch"
    );
    assert_eq!(
        state.model.lock().unwrap().as_ref().map(|m| m.id.clone()),
        Some("new".to_string())
    );
    assert!(
        session_model_changes(&session).await.is_empty(),
        "a durable refusal queues only: the switch stays out of the journal"
    );
}

// ── subagent permission inheritance (the read-only-jail regression) ─────────
//
// The incident: a full-access Captain dispatched Sailors whose Bash ran in a
// deny-default seatbelt with no writable root (a full-disk read-only jail),
// while the same Sailor's Write tool wrote freely. The pins below are the two
// halves of the fix: one authority behind both layers, and a fence on the fs
// side that reads that same authority.

/// Backend that records which of the Captain's two backends served a call.
struct TaggedBashOps {
    tag: &'static str,
    calls: Arc<Mutex<Vec<&'static str>>>,
}

#[async_trait::async_trait]
impl manox_harness::tools::bash::BashOperations for TaggedBashOps {
    async fn exec(
        &self,
        _request: manox_harness::tools::bash::BashExecRequest<'_>,
    ) -> Result<manox_harness::env::CommandResult, manox_harness::env::ExecutionError> {
        self.calls.lock().unwrap().push(self.tag);
        Ok(manox_harness::env::CommandResult {
            stdout: format!("ran={}", self.tag),
            stderr: String::new(),
            exit_code: 0,
        })
    }
}

fn subagent_test_ctx(dir: &Path) -> manox_harness::tool::LocalToolContext {
    manox_harness::tool::LocalToolContext::new(
        Arc::new(manox_harness::env::TokioExecutionEnv::new(
            dir.to_path_buf(),
        )),
        dir.to_path_buf(),
        Arc::new(manox_harness::tool::ToolState::new()),
    )
}

fn subagent_test_gate() -> Arc<ApprovalGate> {
    let (tx, _rx) = mpsc::unbounded_channel();
    Arc::new(ApprovalGate::new(tx, Arc::new(Mutex::new(None))))
}

/// The child snapshot's Bash reads the Captain's live mode through the shared
/// resolver: full access selects the unsandboxed backend, and a mid-turn flip
/// back to sandbox selects the confined one on the very next call.
#[tokio::test]
async fn child_bash_inherits_the_captains_live_mode() {
    let gate = subagent_test_gate();
    gate.set_mode(AccessMode::FullAccess);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let sandboxed: Arc<dyn manox_harness::tools::bash::BashOperations> = Arc::new(TaggedBashOps {
        tag: "sandboxed",
        calls: Arc::clone(&calls),
    });
    let unsandboxed: Arc<dyn manox_harness::tools::bash::BashOperations> =
        Arc::new(TaggedBashOps {
            tag: "unsandboxed",
            calls: Arc::clone(&calls),
        });
    let mode_gate = Arc::clone(&gate);
    let tool = SubagentBashTool {
        inner: Arc::new(subagent_bash_tool(
            sandboxed,
            Arc::new(BackgroundRegistry::new()),
            "test-session".to_string(),
            true,
            Arc::new(move || mode_gate.mode()),
            Arc::new(manox_harness::sandbox::NetworkAccess::default),
            Some(unsandboxed),
        )),
        escalation: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = subagent_test_ctx(dir.path());

    tool.execute(
        "c1",
        serde_json::json!({"command": "echo hi", "cwd": [""]}),
        tokio_util::sync::CancellationToken::new(),
        &ctx,
    )
    .await
    .expect("full-access call runs");
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["unsandboxed"],
        "a full-access Captain's Sailor runs unconfined"
    );

    // The live flip governs the next call: the shared resolver is the same
    // authority, not an assembly-time snapshot.
    gate.set_mode(AccessMode::Sandbox);
    tool.execute(
        "c2",
        serde_json::json!({"command": "echo hi", "cwd": [""]}),
        tokio_util::sync::CancellationToken::new(),
        &ctx,
    )
    .await
    .expect("sandboxed call runs");
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["unsandboxed", "sandboxed"],
        "a sandboxed Captain's Sailor is confined identically"
    );
}

/// The child Bash refuses the schema-stripped `require_escalated`: the
/// subagent session has no approver, so the retry could only fail closed.
#[tokio::test]
async fn child_bash_refuses_require_escalated() {
    let tool = SubagentBashTool {
        inner: Arc::new(MarkerBash),
        escalation: None,
    };
    let dir = tempfile::tempdir().unwrap();
    let ctx = subagent_test_ctx(dir.path());
    let err = tool
        .execute(
            "c1",
            serde_json::json!({
                "command": "echo hi",
                "require_escalated": true,
                "justification": "x",
            }),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("no approval channel"),
        "the refusal names the missing channel: {err}"
    );
}

/// Inner tool standing in for a file tool: records that it ran so the fence
/// can be asserted independently of the real filesystem.
struct CountingWriteTool {
    name: &'static str,
    ran: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl manox_harness::tool::AgentTool for CountingWriteTool {
    fn name(&self) -> &str {
        self.name
    }
    fn description(&self) -> &str {
        "counting"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    async fn execute(
        &self,
        _: &str,
        _: serde_json::Value,
        _: tokio_util::sync::CancellationToken,
        _: &dyn manox_harness::tool::ToolContext,
    ) -> Result<manox_harness::tool::AgentToolResult, manox_harness::tool::ToolError> {
        self.ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(manox_harness::tool::AgentToolResult::text("ok"))
    }
}

type RunCount = Arc<std::sync::atomic::AtomicUsize>;

fn fenced_write_tool(mode: AccessMode, workspace: &Path) -> (SubagentWriteFence, RunCount) {
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence = SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Write",
            ran: Arc::clone(&ran),
        }),
        mode_resolver: Arc::new(move || mode),
        granted_roots: crate::granted_roots::GrantedRoots::new(workspace),
        escalation: None,
    };
    (fence, ran)
}

/// The Sailor's Write rides the same fence as the Captain's: inside the
/// writable roots it runs, outside it is refused with the shared marker and
/// no escalation hint (there is no channel to answer one).
#[tokio::test]
async fn child_write_fence_admits_the_workspace_and_refuses_outside() {
    let dir = tempfile::tempdir().unwrap();
    let (fence, ran) = fenced_write_tool(AccessMode::Sandbox, dir.path());
    let ctx = subagent_test_ctx(dir.path());

    fence
        .execute(
            "c1",
            serde_json::json!({"path": dir.path().join("inside.txt"), "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .expect("a write inside the workspace passes");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);

    let err = fence
        .execute(
            "c2",
            serde_json::json!({"path": "/usr/local/manox-sailor-fence-probe/x.txt", "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[sandbox: file access denied under sandbox mode]"),
        "shared denial marker: {err}"
    );
    assert!(
        err.contains("no escalation channel in this session"),
        "the refusal names the dead end: {err}"
    );
    assert!(
        !err.contains("require_escalated"),
        "no hint for a channel that does not exist: {err}"
    );
    assert_eq!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the refused call never reached the tool"
    );
}

/// A full-access Captain's Sailor writes where the Captain writes: the fence
/// passes the call straight through.
#[tokio::test]
async fn child_write_fence_passes_through_under_full_access() {
    let dir = tempfile::tempdir().unwrap();
    let (fence, ran) = fenced_write_tool(AccessMode::FullAccess, dir.path());
    let ctx = subagent_test_ctx(dir.path());
    fence
        .execute(
            "c1",
            serde_json::json!({"path": "/usr/local/manox-sailor-fence-probe/x.txt", "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .expect("full access is unfenced");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
}

/// The Edit fence classifies every patch target, the same way the Captain's
/// gate does (one path per file header).
#[tokio::test]
async fn child_edit_fence_judges_every_patch_target() {
    let dir = tempfile::tempdir().unwrap();
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence = SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Edit",
            ran: Arc::clone(&ran),
        }),
        mode_resolver: Arc::new(|| AccessMode::Sandbox),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()),
        escalation: None,
    };
    let ctx = subagent_test_ctx(dir.path());
    let patch = "*** Begin Patch\n[inside.rs#1A2B3C]\nDEL 1\n[/usr/local/manox-sailor-fence-probe/x.rs#1A2B3C]\nDEL 1\n*** End Patch";
    let err = fence
        .execute(
            "c1",
            serde_json::json!({"patch": patch, "cwd": [""]}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("[sandbox: file access denied"), "{err}");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 0);
}

// ── subagent effective access mode observability (#968) ─────────────────────
//
// #965 made the inheritance real; #968 makes it legible: the child journal
// declares the mode it inherits, and a parent mid-turn flip appends the
// matching row to every live child. The journal is the durable authority —
// the AHP session channel folds these rows into `configChanged{accessMode}`
// (projection's `AccessModeChange` arm), so a subscriber answers "what mode
// does this Sailor run under" without a probe sequence.

/// A stream that parks the child's turn until released, so a dispatch is
/// observably live while the propagation lands.
struct HeldStream(Arc<tokio::sync::Notify>);

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for HeldStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<manox_harness::types::AgentMessage, anyhow::Error> {
        tokio::select! {
            _ = self.0.notified() => Ok(AgentMessage::Assistant {
                content: vec![ContentBlock::Text {
                    text: "ok".into(),
                    signature: None,
                }],
                model: context.model.id.clone(),
                provider: context.model.provider.clone(),
                api: context.model.api.clone(),
                response_model: None,
                response_id: None,
                diagnostics: None,
                raw_stop_reason: None,
                stop_reason: Some(manox_harness::types::StopReason::Stop),
                usage: Box::new(manox_harness::types::Usage::default()),
                error_message: None,
                timestamp: chrono::Utc::now(),
            }),
            _ = signal.cancelled() => Err(anyhow::anyhow!("aborted")),
        }
    }
}

/// Every `access_mode_change` row of a journal file, in append order —
/// parsed off the wire lines, the same bytes a fold or a restore reads.
async fn access_mode_rows(path: &Path) -> Vec<serde_json::Value> {
    let content = tokio::fs::read_to_string(path)
        .await
        .expect("journal file reads");
    content
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|row| row["type"] == "access_mode_change")
        .collect()
}

/// The wire row types of a journal file, in order — the shape a fold walks.
async fn journal_row_types(path: &Path) -> Vec<String> {
    let content = tokio::fs::read_to_string(path)
        .await
        .expect("journal file reads");
    content
        .lines()
        .filter_map(|line| {
            serde_json::from_str::<serde_json::Value>(line)
                .ok()?
                .get("type")?
                .as_str()
                .map(str::to_string)
        })
        .collect()
}

/// The parent session's carried mode rows via the read face (a fresh chain
/// is deferred — its rows are in the in-memory chain before any file
/// exists).
async fn parent_mode_rows(session: &manox_harness::coding_agent::AgentSession) -> Vec<String> {
    session
        .context_entries()
        .await
        .expect("context entries read")
        .into_iter()
        .filter_map(|entry| match entry {
            manox_harness::session::Event::AccessModeChange { mode, .. } => Some(mode),
            _ => None,
        })
        .collect()
}

/// Poll until the child's registry entries clear (the drive task drops its
/// guard after the result resolves — settle and teardown are two steps).
async fn wait_for_feed_clearance(run_id: &str) {
    for _ in 0..500 {
        if !manox_harness::subagent::feeds::child_journal_feed(run_id).is_some() {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    panic!("the child registry entries never cleared after settle");
}

/// A dispatch declares the mode it inherits, a real mid-turn flip appends to
/// the live child's journal, a restate spreads nothing, and a settled child
/// takes no rows. This is the #968 contract end to end: the gate flip rides
/// the actor's own `apply_access_mode` (the path the `SetAccessMode` command
/// drives), against the state's real gate and a provider wired to the real
/// observer.
#[tokio::test]
async fn child_journal_opens_with_the_inherited_mode_and_follows_a_live_flip() {
    use manox_harness::subagent::{SpawnProvider, SubagentRuntime};

    // The run task's settle path reads the process-global runtime handle;
    // hermetic HOME keeps the journal roots out of the developer's own.
    crate::runtime::init_hermetic_for_test();

    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    tokio::fs::create_dir_all(&cwd).await.unwrap();
    let subagents = dir.path().join("subagents");

    let state = test_engine_state();
    let gate = Arc::clone(&state.gate);
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let observer = crate::subagent::SubagentRunObserver::new(
        "thread-observers".to_string(),
        notice_tx.clone(),
    );
    *state.subagent_observer.lock().unwrap() = Some(Arc::clone(&observer));

    let release = Arc::new(tokio::sync::Notify::new());
    let held = Arc::new(HeldStream(Arc::clone(&release)));
    let stream_for_resolver = Arc::clone(&held);
    let resolver: manox_harness::agent_loop::StreamResolver =
        Arc::new(move |_m: &HarnessModel| Ok(stream_for_resolver.clone()));
    let runtime = ModelRuntime::new(resolver);

    let resolver_gate = Arc::clone(&gate);
    let provider =
        SpawnProvider::new(vec![Arc::new(manox_harness::tools::read::ReadTool)
            as Arc<dyn manox_harness::tool::AgentTool>])
        .with_model_runtime(runtime.clone())
        .with_model(test_model())
        .with_session_dir(subagents.clone())
        .with_access_mode_resolver(Arc::new(move || resolver_gate.mode()))
        .with_observer(Arc::clone(&observer) as Arc<dyn manox_harness::subagent::RunObserver>);
    let subagent_runtime = SubagentRuntime::new();
    subagent_runtime.register_provider_permanent(Arc::new(provider));

    let mut request = manox_harness::subagent::test_request("probe the mode", "work");
    request.cwd = cwd.clone();
    request.env = Arc::new(manox_harness::env::TokioExecutionEnv::new(cwd.clone()));
    let run = subagent_runtime
        .start("spawn", request)
        .await
        .expect("dispatch starts");
    let run_id = run.id.clone();
    let journal = subagents
        .join(&run_id)
        .join(manox_harness::session::identity::JOURNAL_FILE);

    // The registry entries (feed + writer) are live the moment the dispatch
    // returns — the guard rides the run task, not the dispatch return. The
    // opening declaration materializes the child journal at dispatch (the
    // K5 shape): the durable file already carries it while the run is live.
    assert!(
        manox_harness::subagent::feeds::child_journal_writer(&run_id),
        "the child writer is registered for the run's whole life"
    );
    // The opening batch is a PREFIX invariant, not an exact snapshot: the
    // read races the live run, which may already have appended turn rows
    // by the time the file lands on disk. Only the first two rows are
    // ordered by construction.
    let row_types = journal_row_types(&journal).await;
    assert!(
        row_types.starts_with(&["session".to_string(), "access_mode_change".to_string()]),
        "the journal's first batch is the header then the inherited mode, got {row_types:?}"
    );
    assert_eq!(
        access_mode_rows(&journal).await[0]["mode"],
        "sandbox",
        "the declared mode is the gate's standing mode at dispatch"
    );

    // Real flip through the actor's apply: the state's gate is the live
    // authority the child's resolvers read, the parent journal takes its own
    // row, and the live child's chain takes the propagated one.
    let parent = create_agent_session()
        .with_cwd(&cwd)
        .with_session_dir(dir.path().join("parent"))
        .with_model_runtime(runtime.clone())
        .with_model(test_model())
        .build()
        .await
        .unwrap();
    apply_access_mode(&parent, &state, AccessMode::FullAccess, &notice_tx).await;
    assert_eq!(
        parent_mode_rows(&parent).await,
        ["full-access"],
        "the parent journal carries the flip once"
    );

    // A restate (the facade re-stamping the same mode) spreads nothing.
    apply_access_mode(&parent, &state, AccessMode::FullAccess, &notice_tx).await;
    assert_eq!(
        parent_mode_rows(&parent).await,
        ["full-access"],
        "a restate lands no duplicate parent row"
    );

    // Settle the run; its first assistant message materializes the child
    // journal with every buffered row in append order, and the registry
    // entries clear with it.
    release.notify_one();
    let result = run.result().await;
    assert_eq!(
        result.stop_reason,
        manox_harness::subagent::StopReason::Completed,
        "the released child completes: {result:?}"
    );
    wait_for_feed_clearance(&run_id).await;

    // The child journal opens with the mode it inherited (before the run's
    // own turn_start — first batch), and the mid-turn flip's row follows.
    let row_types = journal_row_types(&journal).await;
    assert_eq!(
        row_types.first().map(String::as_str),
        Some("session"),
        "the header leads: {row_types:?}"
    );
    assert_eq!(
        row_types.get(1).map(String::as_str),
        Some("access_mode_change"),
        "the inherited mode is the journal's first fact: {row_types:?}"
    );
    assert_eq!(
        access_mode_rows(&journal)
            .await
            .iter()
            .map(|r| r["mode"].clone())
            .collect::<Vec<_>>(),
        ["sandbox", "full-access"],
        "the live child gained the propagated row"
    );
    let start_row = &access_mode_rows(&journal).await[0];
    assert!(
        start_row["id"].is_string() && start_row["timestamp"].is_string(),
        "the row carries the same envelope fields the parent's rows do"
    );

    // A later flip reaches no settled child — the parent still journals.
    apply_access_mode(&parent, &state, AccessMode::Sandbox, &notice_tx).await;
    assert_eq!(
        access_mode_rows(&journal).await.len(),
        2,
        "a settled child takes no propagation rows"
    );
    assert_eq!(
        parent_mode_rows(&parent).await,
        ["full-access", "sandbox"],
        "the parent's own durable row lands regardless"
    );

    // Replay consistency: a restore (the continuation's `builder.open`, the
    // AHP cold read) reopens the settled file through the storage face and
    // reads the same rows the wire lines showed — the mode history survives
    // the process, in order.
    let replayed = manox_harness::session::jsonl::JsonlSessionStorage::open(&journal)
        .await
        .expect("settled child journal reopens")
        .journal_range(0, u64::MAX)
        .await
        .expect("entries read");
    let replayed_modes: Vec<&str> = replayed
        .iter()
        .filter_map(|record| match &record.entry {
            manox_harness::session::Event::AccessModeChange { mode, .. } => Some(mode.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(
        replayed_modes,
        ["sandbox", "full-access"],
        "the restore replays the same mode rows in append order: {replayed:?}"
    );
}

/// The declared-permission pin: a definition declaring
/// `permissions: {mode: sandbox}` yields a child whose Bash stays on the
/// confined backend even while the Captain runs — and mid-turn flips
/// to — full access. The pin is structural, not a live mirror: the build
/// mounts a dedicated confined backend, so neither the shared (#965)
/// backend nor the unsandboxed escape hatch ever serves a pinned call —
/// the tagged mocks below must stay silent while the real confinement
/// denies an outside-workspace write the Captain itself could make.
#[tokio::test]
async fn a_sandbox_pinned_child_stays_confined_under_a_full_access_captain() {
    use manox_harness::ext_point_agent::{AgentPermissions, NetworkPermission, PermissionMode};

    let gate = subagent_test_gate();
    gate.set_mode(AccessMode::FullAccess);
    // The route stays open so the denial below classifies on the file face:
    // with the network closed, a bare EPERM reads as the socket face on
    // Linux (the network-pin test owns that face).
    gate.set_network_access(manox_harness::sandbox::NetworkAccess::On);
    let calls = Arc::new(Mutex::new(Vec::new()));
    let tagged = |tag: &'static str| {
        Arc::new(TaggedBashOps {
            tag,
            calls: Arc::clone(&calls),
        }) as Arc<dyn manox_harness::tools::bash::BashOperations>
    };
    let dir = tempfile::tempdir().unwrap();
    let assembly = ChildAssembly {
        gate: Arc::clone(&gate),
        standing_resolver: {
            let gate = Arc::clone(&gate);
            Arc::new(move || gate.mode())
        },
        shared_ops: tagged("shared"),
        unsandboxed_ops: Some(tagged("unsandboxed")),
        sandbox_available: true,
        cwd: dir.path().to_path_buf(),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()),
        session_id: "test-session".to_string(),
        tool_env: Default::default(),
    };
    let declared = AgentPermissions {
        mode: PermissionMode::Sandbox,
        network: NetworkPermission::Inherit,
    };
    let tools = assembly.build(Some(&declared));
    let bash = tools
        .iter()
        .find(|t| t.name() == "Bash")
        .expect("the child snapshot carries Bash")
        .clone();
    let ctx = subagent_test_ctx(dir.path());
    async fn text_of(
        tool: &Arc<dyn manox_harness::tool::AgentTool>,
        ctx: &manox_harness::tool::LocalToolContext,
        command: &str,
    ) -> String {
        let result = tool
            .execute(
                "c1",
                serde_json::json!({"command": command, "cwd": [""]}),
                tokio_util::sync::CancellationToken::new(),
                ctx,
            )
            .await
            .expect("the pinned call runs (confined)");
        match &result.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        }
    }
    // Confined under a full-access Captain; the pin does not follow the
    // Captain's mid-turn flips in either direction.
    assert_eq!(
        text_of(&bash, &ctx, "echo hi").await.trim(),
        "hi",
        "the pinned child's ordinary commands still run"
    );
    gate.set_mode(AccessMode::Sandbox);
    text_of(&bash, &ctx, "echo still-confined").await;
    gate.set_mode(AccessMode::FullAccess);
    // An outside-workspace write is denied by the OS confinement and
    // classified as a policy refusal — while the Captain's own Bash runs
    // bare at this very mode.
    let denied = text_of(&bash, &ctx, "touch /usr/local/manox-pin-bash-probe.txt").await;
    assert!(
        denied.contains(&manox_harness::sandbox::sandbox_denial_marker(
            AccessMode::Sandbox,
            &[]
        )),
        "the pinned child's Bash stays confined under a full-access Captain: {denied}"
    );
    assert!(
        !denied.contains("require_escalated"),
        "no escalation hint without a channel: {denied}"
    );
    assert!(
        calls.lock().unwrap().is_empty(),
        "neither the shared backend nor the unsandboxed escape hatch served a pinned call"
    );

    // The same shape for the write fence: outside-workspace writes are
    // refused while the Captain itself runs unfenced.
    let write = tools
        .iter()
        .find(|t| t.name() == "Write")
        .expect("the child snapshot carries Write")
        .clone();
    let err = write
        .execute(
            "c2",
            serde_json::json!({"path": "/usr/local/manox-pinned-probe/x.txt", "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            &subagent_test_ctx(dir.path()),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[sandbox: file access denied under sandbox mode]"),
        "the pin fences the write: {err}"
    );
}

/// The two-path tool resolution — `resolve_definition_filters` filters
/// definitions against `build(None)` at assembly, `validate_filter_names`
/// checks the request against `build(Some(decl))` at dispatch — is only
/// safe while the child snapshot's NAME set is invariant across the
/// permission declaration. A declaration-dependent name set would turn a
/// definition's resolved allow/deny name into a per-dispatch failure naming
/// a tool the author spelled correctly. Pin the invariant.
#[test]
fn child_snapshot_name_set_is_invariant_across_permission_declarations() {
    use manox_harness::ext_point_agent::{AgentPermissions, NetworkPermission, PermissionMode};

    let gate = subagent_test_gate();
    let dir = tempfile::tempdir().unwrap();
    let ops = Arc::new(TaggedBashOps {
        tag: "shared",
        calls: Arc::new(Mutex::new(Vec::new())),
    }) as Arc<dyn manox_harness::tools::bash::BashOperations>;
    let assembly = ChildAssembly {
        gate: Arc::clone(&gate),
        standing_resolver: {
            let gate = Arc::clone(&gate);
            Arc::new(move || gate.mode())
        },
        shared_ops: Arc::clone(&ops),
        unsandboxed_ops: Some(Arc::clone(&ops)),
        sandbox_available: true,
        cwd: dir.path().to_path_buf(),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()),
        session_id: "test-session".to_string(),
        tool_env: Default::default(),
    };
    let names = |declaration: Option<AgentPermissions>| {
        let mut set: Vec<String> = assembly
            .build(declaration.as_ref())
            .iter()
            .map(|tool| tool.name().to_string())
            .collect();
        set.sort();
        set
    };
    assert!(
        !names(None).is_empty(),
        "the undeclared snapshot carries the fixed child universe"
    );
    assert_eq!(
        names(None),
        names(Some(AgentPermissions::default())),
        "an inherit declaration names the same tools as no declaration"
    );
    assert_eq!(
        names(None),
        names(Some(AgentPermissions {
            mode: PermissionMode::Sandbox,
            network: NetworkPermission::Off,
        })),
        "the tightest pin narrows resolver wiring only — never the name set"
    );
}

/// The `network: off` pin closes the pinned child's confined calls even
/// while the Captain's own switch is on: the denial classifier answers on
/// the network face (with no escalation hint — the child has no channel),
/// and without the pin the same output is an ordinary failure.
#[tokio::test]
async fn a_network_off_pinned_child_runs_confined_calls_with_the_network_closed() {
    use manox_harness::ext_point_agent::{AgentPermissions, NetworkPermission, PermissionMode};

    struct CurlFailureOps;
    #[async_trait::async_trait]
    impl manox_harness::tools::bash::BashOperations for CurlFailureOps {
        async fn exec(
            &self,
            _request: manox_harness::tools::bash::BashExecRequest<'_>,
        ) -> Result<manox_harness::env::CommandResult, manox_harness::env::ExecutionError> {
            Ok(manox_harness::env::CommandResult {
                stdout: String::new(),
                stderr: "curl: (7) Connection refused".into(),
                exit_code: 7,
            })
        }
    }

    let gate = subagent_test_gate();
    gate.set_mode(AccessMode::Sandbox);
    gate.set_network_access(manox_harness::sandbox::NetworkAccess::On);
    let dir = tempfile::tempdir().unwrap();
    let assembly = ChildAssembly {
        gate: Arc::clone(&gate),
        standing_resolver: {
            let gate = Arc::clone(&gate);
            Arc::new(move || gate.mode())
        },
        shared_ops: Arc::new(CurlFailureOps),
        unsandboxed_ops: None,
        sandbox_available: true,
        cwd: dir.path().to_path_buf(),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()),
        session_id: "test-session".to_string(),
        tool_env: Default::default(),
    };
    let ctx = subagent_test_ctx(dir.path());
    let net_off = AgentPermissions {
        mode: PermissionMode::Inherit,
        network: NetworkPermission::Off,
    };
    let bash_of = |tools: &[Arc<dyn HarnessAgentTool>]| {
        tools
            .iter()
            .find(|t| t.name() == "Bash")
            .expect("the child snapshot carries Bash")
            .clone()
    };
    async fn output_of(
        tool: &Arc<dyn manox_harness::tool::AgentTool>,
        ctx: &manox_harness::tool::LocalToolContext,
    ) -> String {
        let result = tool
            .execute(
                "c1",
                serde_json::json!({"command": "curl http://example.test", "cwd": [""]}),
                tokio_util::sync::CancellationToken::new(),
                ctx,
            )
            .await
            .expect("the call runs");
        match &result.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        }
    }
    let pinned = output_of(&bash_of(&assembly.build(Some(&net_off))), &ctx).await;
    assert!(
        pinned.contains(&manox_harness::sandbox::network_denial_marker(
            AccessMode::Sandbox
        )),
        "the closed pin classifies the failure as a network denial: {pinned}"
    );
    assert!(
        !pinned.contains("require_escalated"),
        "no escalation hint without a channel: {pinned}"
    );
    let inherited = output_of(&bash_of(&assembly.build(None)), &ctx).await;
    assert!(
        !inherited.contains("[sandbox: "),
        "the open inherited route keeps the failure unclassified: {inherited}"
    );
}

/// An armed gate whose notice channel stays readable, so a test can observe
/// the escalation card a child parks on the parent session and answer it.
fn subagent_gate_with_notices() -> (
    Arc<ApprovalGate>,
    tokio::sync::mpsc::UnboundedReceiver<crate::thread_engine::BackendNotice>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    (
        Arc::new(ApprovalGate::new(tx, Arc::new(Mutex::new(None)))),
        rx,
    )
}

/// Pull the next escalation card off the parent's notice channel.
async fn next_escalation_card(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<crate::thread_engine::BackendNotice>,
) -> (String, String, String, serde_json::Value) {
    let notice = tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("a card parks on the parent channel")
        .expect("the channel stays open");
    let crate::thread_engine::BackendNotice::Event(event) = notice else {
        panic!("expected an event notice");
    };
    match *event {
        crate::thread::ThreadEvent::ToolCallAuthorization {
            id,
            tool_name,
            summary,
            input,
        } => (id, tool_name, summary, input),
        other => panic!("expected a tool-call authorization, got {other:?}"),
    }
}

/// An armed fence refuses a plain out-of-roots call with the shared marker
/// plus the sanctioned escalation retry — the one widening road this run
/// has — and never reaches the inner tool.
#[tokio::test]
async fn armed_child_fence_refuses_outside_with_the_escalation_hint() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, _rx) = subagent_gate_with_notices();
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence = SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Write",
            ran: Arc::clone(&ran),
        }),
        mode_resolver: Arc::new(|| AccessMode::Sandbox),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()),
        escalation: Some(ChildEscalation::new(
            gate,
            "run-1".into(),
            "Sailor".into(),
            "fix tests".into(),
        )),
    };
    let ctx = subagent_test_ctx(dir.path());
    let err = fence
        .execute(
            "c1",
            serde_json::json!({"path": "/usr/local/manox-sailor-fence-probe/x.txt", "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            &ctx,
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[sandbox: file access denied under sandbox mode]"),
        "shared denial marker: {err}"
    );
    assert!(
        err.contains("require_escalated"),
        "the armed refusal teaches the retry: {err}"
    );
    assert_eq!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the refused call never reached the tool"
    );
}

/// The escalation round trip on the armed fence: an out-of-roots write
/// re-issued with `require_escalated` parks a card attributed to the run on
/// the PARENT session; an approval admits the call and records the covered
/// root into THIS run's overlay (a plain write under it never re-asks); a
/// sibling run armed from the same parent roots stays closed at that root
/// and escalates — and is named — on its own card.
#[tokio::test]
async fn armed_child_fence_escalates_outside_through_the_parent_gate() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, mut rx) = subagent_gate_with_notices();
    let parent_roots = crate::granted_roots::GrantedRoots::new(dir.path());
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence = Arc::new(SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Write",
            ran: Arc::clone(&ran),
        }),
        mode_resolver: Arc::new(|| AccessMode::Sandbox),
        granted_roots: parent_roots.child_overlay(),
        escalation: Some(ChildEscalation::new(
            Arc::clone(&gate),
            "run-7".into(),
            "Sailor".into(),
            "export the report".into(),
        )),
    });
    let sibling = Arc::new(SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Write",
            ran: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }),
        mode_resolver: Arc::new(|| AccessMode::Sandbox),
        granted_roots: parent_roots.child_overlay(),
        escalation: Some(ChildEscalation::new(
            Arc::clone(&gate),
            "run-8".into(),
            "Sailor".into(),
            "other errand".into(),
        )),
    });
    let ctx = Arc::new(subagent_test_ctx(dir.path()));
    // A temp path cannot stand in for "outside" — platform temp is a
    // writable scratch root under sandbox. The probe lives under /usr/local;
    // the escalation covers its nearest existing ancestor (/usr/local).
    let target = PathBuf::from("/usr/local/manox-sailor-escalation-probe/report.txt");
    let root_display = "/usr/local".to_string();

    // The escalated ask parks its card on the parent session, named for the
    // run that raised it and the root it would widen.
    let ask = {
        let (fence, ctx, target) = (Arc::clone(&fence), Arc::clone(&ctx), target.clone());
        tokio::spawn(async move {
            fence.execute(
                "c1",
                serde_json::json!({"path": target, "cwd": [""], "content": "x", "require_escalated": true, "justification": "the report must land next to the dataset"}),
                tokio_util::sync::CancellationToken::new(),
                ctx.as_ref(),
            )
            .await
        })
    };
    let (id, tool_name, summary, input) = next_escalation_card(&mut rx).await;
    assert_eq!(tool_name, "Write", "the card names the real tool");
    assert!(
        summary.contains("Sailor")
            && summary.contains("export the report")
            && summary.contains("run-7"),
        "the card names the run: {summary}"
    );
    assert!(
        summary.contains(&root_display),
        "the card names the covered root: {summary}"
    );
    assert_eq!(
        input["subagent"]["runId"],
        serde_json::json!("run-7"),
        "the input carries the structured attribution"
    );
    gate.respond(
        &id,
        crate::permission::ToolAuthorizationResponse::Decision(
            crate::permission::PermissionDecision::AllowOnce,
        ),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), ask)
        .await
        .expect("resolves once answered")
        .expect("join")
        .expect("an approved escalation admits the call");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);

    // The covered root joined THIS run's overlay: a plain write under it
    // passes without a card (approve once for this run, never re-ask).
    fence.execute(
        "c2",
        serde_json::json!({"path": "/usr/local/manox-sailor-escalation-probe/more.txt", "cwd": [""], "content": "x"}),
        tokio_util::sync::CancellationToken::new(),
        ctx.as_ref(),
    )
    .await
    .expect("the approved root admits plain writes for this run");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 2);
    assert!(
        rx.try_recv().is_err(),
        "no card is raised for an already-approved root"
    );

    // The sibling's overlay never saw the approval: the same target is still
    // fenced for it, and its own escalation raises ITS OWN card.
    let err = sibling
        .execute(
            "c3",
            serde_json::json!({"path": target, "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            ctx.as_ref(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("[sandbox: file access denied under sandbox mode]"),
        "one run's approval never widens a sibling: {err}"
    );
    let sibling_ask = {
        let (sibling, ctx, target) = (Arc::clone(&sibling), Arc::clone(&ctx), target.clone());
        tokio::spawn(async move {
            sibling.execute(
                "c4",
                serde_json::json!({"path": target, "cwd": [""], "content": "x", "require_escalated": true, "justification": "same report, other run"}),
                tokio_util::sync::CancellationToken::new(),
                ctx.as_ref(),
            )
            .await
        })
    };
    let (id, _, summary, _) = next_escalation_card(&mut rx).await;
    assert!(
        summary.contains("run-8") && summary.contains("other errand"),
        "the sibling's card names the sibling: {summary}"
    );
    gate.respond(
        &id,
        crate::permission::ToolAuthorizationResponse::Decision(
            crate::permission::PermissionDecision::AllowOnce,
        ),
    );
    tokio::time::timeout(std::time::Duration::from_secs(5), sibling_ask)
        .await
        .expect("resolves once answered")
        .expect("join")
        .expect("the sibling's own approval admits its call");
}

/// A rejected escalation denies the call, never reaches the inner tool, and
/// leaves the root closed — the next plain attempt still teaches the retry.
#[tokio::test]
async fn armed_child_fence_denied_escalation_keeps_the_root_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (gate, mut rx) = subagent_gate_with_notices();
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let fence = Arc::new(SubagentWriteFence {
        inner: Arc::new(CountingWriteTool {
            name: "Write",
            ran: Arc::clone(&ran),
        }),
        mode_resolver: Arc::new(|| AccessMode::Sandbox),
        granted_roots: crate::granted_roots::GrantedRoots::new(dir.path()).child_overlay(),
        escalation: Some(ChildEscalation::new(
            Arc::clone(&gate),
            "run-2".into(),
            "Sailor".into(),
            "export the report".into(),
        )),
    });
    let ctx = Arc::new(subagent_test_ctx(dir.path()));
    // Temp scratch is writable under sandbox; the probe is genuinely outside.
    let target = PathBuf::from("/usr/local/manox-sailor-escalation-probe/report.txt");
    let ask = {
        let (fence, ctx, target) = (Arc::clone(&fence), Arc::clone(&ctx), target.clone());
        tokio::spawn(async move {
            fence.execute(
                "c1",
                serde_json::json!({"path": target, "cwd": [""], "content": "x", "require_escalated": true, "justification": "need it"}),
                tokio_util::sync::CancellationToken::new(),
                ctx.as_ref(),
            )
            .await
        })
    };
    let (id, _, _, _) = next_escalation_card(&mut rx).await;
    gate.respond(
        &id,
        crate::permission::ToolAuthorizationResponse::Decision(
            crate::permission::PermissionDecision::Deny,
        ),
    );
    let err = tokio::time::timeout(std::time::Duration::from_secs(5), ask)
        .await
        .expect("resolves once answered")
        .expect("join")
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("rejected"),
        "the denial says the user rejected it: {err}"
    );
    assert_eq!(
        ran.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the denied call never reached the tool"
    );
    // The root stayed closed: a plain attempt is refused again, with the
    // retry hint — the road stays open, the verdict stays the user's.
    let err = fence
        .execute(
            "c2",
            serde_json::json!({"path": target, "cwd": [""], "content": "x"}),
            tokio_util::sync::CancellationToken::new(),
            ctx.as_ref(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("require_escalated"), "{err}");
}

/// The armed Bash routes its `require_escalated` retry through the parent
/// gate: the card parks attributed, an approval runs exactly that call on
/// the unsandboxed backend, and the stamp is this call's alone.
#[tokio::test]
async fn armed_child_bash_escalates_one_call_through_the_parent_gate() {
    use manox_harness::subagent::ChildAuthority as _;
    let dir = tempfile::tempdir().unwrap();
    let (gate, mut rx) = subagent_gate_with_notices();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let unsandboxed: Arc<dyn manox_harness::tools::bash::BashOperations> =
        Arc::new(TaggedBashOps {
            tag: "unsandboxed",
            calls: Arc::clone(&calls),
        });
    let authority = SubagentChildAuthority::new(
        Arc::clone(&gate),
        dir.path().to_path_buf(),
        crate::granted_roots::GrantedRoots::new(dir.path()),
        true,
        Some(unsandboxed),
        "test-session".to_string(),
        Default::default(),
    );
    // arm() replaces the placeholder by name; what comes back is the armed
    // SubagentBashTool carrying this run's approver and grant cell.
    let armed = authority.arm(
        "run-9",
        "Sailor",
        "publish the branch",
        vec![Arc::new(CountingWriteTool {
            name: "Bash",
            ran: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }) as Arc<dyn manox_harness::tool::AgentTool>],
    );
    let bash = armed
        .iter()
        .find(|t| t.name() == "Bash")
        .expect("the armed set still carries Bash")
        .clone();
    assert!(
        bash.parameters_schema()["properties"]["require_escalated"].is_object(),
        "the armed bash advertises the escalation fields"
    );
    let ctx = Arc::new(subagent_test_ctx(dir.path()));
    let ask = {
        let (bash, ctx) = (Arc::clone(&bash), Arc::clone(&ctx));
        tokio::spawn(async move {
            bash.execute(
                "c1",
                serde_json::json!({"command": "git push", "cwd": [""], "require_escalated": true, "justification": "publish the branch"}),
                tokio_util::sync::CancellationToken::new(),
                ctx.as_ref(),
            )
            .await
        })
    };
    let (id, tool_name, summary, _) = next_escalation_card(&mut rx).await;
    assert_eq!(tool_name, "Bash");
    assert!(
        summary.contains("Sailor")
            && summary.contains("publish the branch")
            && summary.contains("run-9"),
        "the card names the run: {summary}"
    );
    gate.respond(
        &id,
        crate::permission::ToolAuthorizationResponse::Decision(
            crate::permission::PermissionDecision::AllowOnce,
        ),
    );
    let result = tokio::time::timeout(std::time::Duration::from_secs(5), ask)
        .await
        .expect("resolves once answered")
        .expect("join")
        .expect("an approved escalation runs the command");
    let text = result
        .content
        .iter()
        .filter_map(|block| match block {
            manox_harness::types::ContentBlock::Text { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        text.contains("ran=unsandboxed"),
        "the approved call ran unconfined: {text}"
    );
    assert_eq!(
        calls.lock().unwrap().as_slice(),
        ["unsandboxed"],
        "exactly the approved call selected the unsandboxed backend"
    );
}

/// The escalation budget bounds the cards one child run raises: every ask
/// within budget parks a card and an approval runs the call; past the
/// budget the tool refuses informatively and parks nothing.
#[tokio::test]
async fn armed_child_bash_budget_spent_refuses_without_a_card() {
    use manox_harness::subagent::ChildAuthority as _;
    let dir = tempfile::tempdir().unwrap();
    let (gate, mut rx) = subagent_gate_with_notices();
    let unsandboxed: Arc<dyn manox_harness::tools::bash::BashOperations> =
        Arc::new(TaggedBashOps {
            tag: "unsandboxed",
            calls: Arc::new(Mutex::new(Vec::new())),
        });
    let authority = SubagentChildAuthority::new(
        Arc::clone(&gate),
        dir.path().to_path_buf(),
        crate::granted_roots::GrantedRoots::new(dir.path()),
        true,
        Some(unsandboxed),
        "test-session".to_string(),
        Default::default(),
    );
    let armed = authority.arm(
        "run-10",
        "Sailor",
        "l",
        vec![Arc::new(CountingWriteTool {
            name: "Bash",
            ran: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }) as Arc<dyn manox_harness::tool::AgentTool>],
    );
    let bash = armed
        .iter()
        .find(|t| t.name() == "Bash")
        .expect("the armed set still carries Bash")
        .clone();
    let ctx = Arc::new(subagent_test_ctx(dir.path()));
    for _ in 0..MAX_ESCALATIONS_PER_RUN {
        let ask = {
            let (bash, ctx) = (Arc::clone(&bash), Arc::clone(&ctx));
            tokio::spawn(async move {
                bash.execute(
                    "c",
                    serde_json::json!({"command": "git push", "cwd": [""], "require_escalated": true, "justification": "j"}),
                    tokio_util::sync::CancellationToken::new(),
                    ctx.as_ref(),
                )
                .await
            })
        };
        let (id, _, _, _) = next_escalation_card(&mut rx).await;
        gate.respond(
            &id,
            crate::permission::ToolAuthorizationResponse::Decision(
                crate::permission::PermissionDecision::AllowOnce,
            ),
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), ask)
            .await
            .expect("resolves once answered")
            .expect("join")
            .expect("within budget the approved call runs");
    }
    // Past the budget the refusal is informative and parks nothing.
    let err = bash
        .execute(
            "c-final",
            serde_json::json!({"command": "git push", "cwd": [""], "require_escalated": true, "justification": "j"}),
            tokio_util::sync::CancellationToken::new(),
            ctx.as_ref(),
        )
        .await
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("budget is spent"),
        "the refusal names the spent budget: {err}"
    );
    assert!(
        rx.try_recv().is_err(),
        "a spent budget never parks another card"
    );
}

// ── Steer unified scheduling surface: the full loop on a real child ──────

/// A stream that parks on barriers so the test can inject mid-run, and
/// records the user-message texts of every provider request — the witness
/// that a Steer Inject lands inside the child's current turn.
struct SteerGuidanceStream {
    calls: std::sync::atomic::AtomicUsize,
    seen_user_text: Arc<std::sync::Mutex<Vec<String>>>,
    parked: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
}

/// The e2e rig: the stream the child runs on plus the barrier/receipt
/// handles the test interleaves through.
struct SteerGuidanceRig {
    stream: SteerGuidanceStream,
    parked: Arc<tokio::sync::Notify>,
    release: Arc<tokio::sync::Notify>,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
}

impl SteerGuidanceStream {
    fn rig() -> SteerGuidanceRig {
        let stream = Self {
            calls: std::sync::atomic::AtomicUsize::new(0),
            seen_user_text: Arc::new(std::sync::Mutex::new(Vec::new())),
            parked: Arc::new(tokio::sync::Notify::new()),
            release: Arc::new(tokio::sync::Notify::new()),
        };
        SteerGuidanceRig {
            stream: Self {
                calls: std::sync::atomic::AtomicUsize::new(0),
                seen_user_text: Arc::clone(&stream.seen_user_text),
                parked: Arc::clone(&stream.parked),
                release: Arc::clone(&stream.release),
            },
            parked: stream.parked,
            release: stream.release,
            seen: stream.seen_user_text,
        }
    }
}

#[async_trait::async_trait]
impl manox_harness::agent_loop::StreamFn for SteerGuidanceStream {
    async fn stream(
        &self,
        context: &manox_harness::types::AgentContext,
        _signal: tokio_util::sync::CancellationToken,
        _event_tx: tokio::sync::mpsc::Sender<manox_harness::types::AgentEvent>,
    ) -> Result<AgentMessage, anyhow::Error> {
        let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let users: Vec<String> = context
            .messages
            .iter()
            .filter_map(|m| match m {
                AgentMessage::User { content, .. } => Some(
                    content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text, .. } => Some(text.clone()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            })
            .collect();
        self.seen_user_text.lock().unwrap().push(users.join(" | "));
        let _ = self.parked.notify_waiters();
        self.release.notified().await;
        Ok(AgentMessage::Assistant {
            content: if n == 0 {
                // A tool call keeps the one-shot run alive across a request
                // boundary — the drain point queued steering injects at.
                vec![ContentBlock::ToolUse {
                    id: "t1".into(),
                    name: "echo".into(),
                    input: serde_json::json!({"message": "hi"}),
                    thought_signature: None,
                }]
            } else {
                vec![ContentBlock::Text {
                    text: "done".into(),
                    signature: None,
                }]
            },
            model: context.model.id.clone(),
            provider: context.model.provider.clone(),
            api: context.model.api.clone(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            raw_stop_reason: None,
            stop_reason: Some(if n == 0 {
                manox_harness::types::StopReason::ToolUse
            } else {
                manox_harness::types::StopReason::Stop
            }),
            usage: Box::new(manox_harness::types::Usage {
                input_tokens: 100,
                output_tokens: 10,
                ..Default::default()
            }),
            error_message: None,
            timestamp: chrono::Utc::now(),
        })
    }
}

/// The whole loop on a real child: `Steer` Dispatch creates the run (the ack
/// carries the run id), Inject lands the guidance inside the child's live
/// turn (the second request's context carries it), and Abort cancels it.
/// The old per-definition delegation tools and InterruptAgent are gone from
/// the surface — the Captain drives everything through Steer.
#[tokio::test]
async fn steer_surface_drives_the_full_run_lifecycle() {
    use crate::steer_bus::{AgentBus, SubagentDelegation};
    use crate::subagent::{SubagentCatalog, SubagentDispatcher, SubagentRunObserver};
    use manox_harness::agent_loop::StreamResolver;
    use manox_harness::subagent::{SpawnProvider, SubagentDefConfig, SubagentRuntime};

    crate::runtime::init_hermetic_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().join("proj");
    std::fs::create_dir_all(&cwd).unwrap();

    let rig = SteerGuidanceStream::rig();
    let stream_for_resolver = Arc::new(rig.stream);
    let parked = rig.parked;
    let release = rig.release;
    let seen = rig.seen;
    let resolver: StreamResolver = Arc::new(move |_m: &HarnessModel| {
        Ok(Arc::clone(&stream_for_resolver) as Arc<dyn manox_harness::agent_loop::StreamFn>)
    });

    let (notice_tx, _notice_rx) = mpsc::unbounded_channel::<BackendNotice>();
    let observer = SubagentRunObserver::new("thread-steer".into(), notice_tx.clone());
    let runtime = SubagentRuntime::new();
    let provider = SpawnProvider::new(vec![Arc::new(EchoTool)])
        .with_model_runtime(ModelRuntime::new(resolver))
        .with_model(test_model())
        .with_session_dir(dir.path().join("subagents"))
        .with_observer(Arc::clone(&observer) as Arc<dyn manox_harness::subagent::RunObserver>);
    runtime.register_provider_permanent(Arc::new(provider));

    let bus = AgentBus::new("thread-steer".into(), notice_tx);
    bus.install_delegation(SubagentDelegation {
        runtime: Arc::clone(&runtime),
        observer: Arc::clone(&observer),
        dispatcher: Arc::new(SubagentDispatcher {
            observer: Arc::clone(&observer),
            provider_registry: None,
            env: Arc::new(manox_harness::env::TokioExecutionEnv::new(cwd.clone())),
            cwd,
            parent_depth: 0,
            parent_session: Some("thread-steer".into()),
        }),
        catalog: Arc::new(SubagentCatalog::new(vec![SubagentDefConfig {
            provider: "spawn".into(),
            name: "Scout".into(),
            capability: "read-only".into(),
            description: "explores".into(),
            persona: "read-only explorer".into(),
            default_tools: vec![],
            default_denied_tools: vec![],
            frontmatter_model_spec: None,
            config_model_spec: None,
            frontmatter_effort: None,
            frontmatter_isolation: None,
            frontmatter_background: false,
            frontmatter_max_turns: None,
            color: None,
            declared_permissions: Default::default(),
            max_depth: 1,
        }])),
    });

    let params = |extra: serde_json::Value| {
        let mut base = serde_json::json!({"description": "survey", "prompt": "work"});
        for (k, v) in extra.as_object().unwrap() {
            base[k.as_str()] = v.clone();
        }
        base
    };
    let call = |params: serde_json::Value| crate::steer_bus::SteerCall {
        tool_call_id: "call-1".into(),
        signal: tokio_util::sync::CancellationToken::new(),
        dispatch_params: params,
    };
    let to = |addr: &str, spawn: Option<&str>| manox_harness::steer_bus::ToSpec {
        agent_address: addr.into(),
        spawn: spawn.map(String::from),
    };

    // ── create: Dispatch + to.spawn, background so the call returns now.
    let ack = bus
        .steer(
            manox_harness::steer_bus::AgentId::Captain,
            to("", Some("Scout")),
            manox_harness::steer_bus::SteerReason::Dispatch,
            manox_harness::steer_bus::SteerPayload {
                text: "survey the widget".into(),
            },
            call(params(serde_json::json!({"run_in_background": true}))),
        )
        .await
        .expect("the run starts");
    let ack_json: serde_json::Value = serde_json::from_str(&{
        match &ack.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        }
    })
    .unwrap();
    let run_id = ack_json["run_id"]
        .as_str()
        .expect("the ack carries the run id")
        .to_string();
    assert!(run_id.starts_with("sub-"), "{ack_json}");

    // The child's first request is parked mid-turn.
    let _ = parked.notified().await;

    // ── guide: Inject into the live run. The ack is the delivery receipt.
    let guided = bus
        .steer(
            manox_harness::steer_bus::AgentId::Captain,
            to(&run_id, None),
            manox_harness::steer_bus::SteerReason::Inject,
            manox_harness::steer_bus::SteerPayload {
                text: "focus on the widget's edge cases".into(),
            },
            call(serde_json::json!({})),
        )
        .await
        .expect("the guidance delivers");
    let guided_json: serde_json::Value = serde_json::from_str(&{
        match &guided.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        }
    })
    .unwrap();
    assert_eq!(guided_json["delivered"], true, "{guided_json}");

    // The guidance lands inside the child's turn: the second request's
    // context (after the tool call drained the steering queue) carries it.
    release.notify_waiters();
    for _ in 0..200 {
        if seen.lock().unwrap().len() >= 2 {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    {
        let seen_text = seen.lock().unwrap();
        assert!(
            seen_text.len() >= 2,
            "the child made a second request: {seen_text:?}"
        );
        assert!(
            seen_text[1].contains("focus on the widget's edge cases"),
            "the guidance reached the child's turn: {seen_text:?}"
        );
    }

    // ── stop: Abort cancels the still-live run (the second response is
    // parked again).
    let aborted = bus
        .steer(
            manox_harness::steer_bus::AgentId::Captain,
            to(&run_id, None),
            manox_harness::steer_bus::SteerReason::Abort,
            manox_harness::steer_bus::SteerPayload {
                text: String::new(),
            },
            call(serde_json::json!({})),
        )
        .await
        .expect("the abort lands");
    let aborted_json: serde_json::Value = serde_json::from_str(&{
        match &aborted.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        }
    })
    .unwrap();
    assert_eq!(aborted_json["interrupted"], true, "{aborted_json}");
    for _ in 0..200 {
        if !bus.is_live_run(&run_id) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert!(!bus.is_live_run(&run_id), "the run left the table");
    assert!(
        observer.has_settled(&run_id),
        "the abort landed the durable settlement row"
    );
}

// ── ToolsPipe: the script tool's host-side contract ─────────────────────────
//
// D4/D18: the tool itself is ungated (it mutates nothing — every nested call
// rides the wrapped sibling instance, so the gate sees the nested call like
// any top-level call), and the escalation round trip — the one park this
// channel keeps — works from inside a script under the nested
// `<parent>:<script id>` call id.

/// A mutating probe whose execution records itself: the stand-in for a
/// gated tool a script may only reach through the host's verdict.
struct ToolsPipeProbeTool {
    ran: Arc<std::sync::atomic::AtomicUsize>,
}

#[async_trait::async_trait]
impl manox_harness::tool::AgentTool for ToolsPipeProbeTool {
    fn name(&self) -> &str {
        "Probe"
    }
    fn description(&self) -> &str {
        "mutating probe; reachable only through the host's verdict"
    }
    fn parameters_schema(&self) -> serde_json::Value {
        serde_json::json!({"type": "object"})
    }
    fn is_read_only(&self) -> bool {
        false
    }
    async fn execute(
        &self,
        _tool_call_id: &str,
        _params: serde_json::Value,
        _signal: tokio_util::sync::CancellationToken,
        _ctx: &dyn manox_harness::tool::ToolContext,
    ) -> Result<manox_harness::tool::AgentToolResult, manox_harness::tool::ToolError> {
        self.ran.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(manox_harness::tool::AgentToolResult::text("probe-ran"))
    }
}

#[tokio::test]
async fn toolspipe_nested_escalation_round_trip_inherits_the_gate() {
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let model_slot = Arc::new(Mutex::new(None));
    let gate = Arc::new(ApprovalGate::new(
        notice_tx.clone(),
        Arc::clone(&model_slot),
    ));
    // Sandbox is the standing default; the script's nested call carries
    // `require_escalated` and must park a card on THIS gate under the
    // nested id before anything runs.
    assert_eq!(gate.mode(), AccessMode::default());
    let ran = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let approver = Arc::new(crate::approval::GateEscalationApprover::new(Arc::clone(
        &gate,
    )));
    let standing_gate = Arc::clone(&gate);
    let standing: Arc<dyn Fn() -> AccessMode + Send + Sync> =
        Arc::new(move || standing_gate.mode());
    let gated = crate::approval::ApprovalGatedTool::new(
        Arc::new(ToolsPipeProbeTool {
            ran: Arc::clone(&ran),
        }),
        Arc::clone(&gate),
    )
    .with_escalation(approver, standing);
    let toolspipe = manox_harness::tools::toolspipe::ToolsPipeTool::new(
        vec![Arc::new(gated) as Arc<dyn HarnessAgentTool>],
        Default::default(),
        std::sync::Arc::new(|| None::<Vec<String>>),
    );
    let ctx = manox_harness::tool::LocalToolContext::new(
        Arc::new(manox_harness::env::TokioExecutionEnv::new(
            std::env::temp_dir(),
        )),
        std::env::temp_dir(),
        Arc::new(manox_harness::tool::ToolState::new()),
    );

    let code = "const r = await tools.Probe({ require_escalated: true, \
                justification: 'the probe needs full access' }); text(r.output);";
    // The execution runs as a real task: the runtime must keep polling the
    // script (a local pinned future would starve while this test polls the
    // gate) so the nested call actually reaches the gate.
    let toolspipe = Arc::new(toolspipe);
    let execution = {
        let toolspipe = Arc::clone(&toolspipe);
        tokio::spawn(async move {
            toolspipe
                .execute(
                    "parent-call-1",
                    serde_json::json!({ "code": code }),
                    tokio_util::sync::CancellationToken::new(),
                    &ctx,
                )
                .await
                .unwrap()
        })
    };

    // The park arrives with the nested id: <parent>:<script call id>.
    let mut nested_id = None;
    for _ in 0..400 {
        if let Some((id, _meta)) = gate.pending_entries().first() {
            nested_id = Some(id.clone());
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }
    let nested_id = nested_id.expect("the nested escalation parked an approval card");
    assert_eq!(nested_id, "parent-call-1:1", "{nested_id}");

    // The verdict releases the parked future and the script continues.
    gate.respond(
        &nested_id,
        crate::permission::ToolAuthorizationResponse::Decision(
            crate::permission::PermissionDecision::AllowOnce,
        ),
    );
    let result = execution.await.unwrap();
    assert!(!result.is_error, "{result:?}");
    let manox_harness::types::ContentBlock::Text { text, .. } = &result.content[1] else {
        panic!("expected the script body block: {:?}", result.content);
    };
    assert_eq!(text, "probe-ran");
    assert_eq!(ran.load(std::sync::atomic::Ordering::SeqCst), 1);
    assert!(gate.pending_entries().is_empty(), "the card settled");
}

#[tokio::test]
async fn toolspipe_mounts_ungated_exactly_once_and_excludes_itself() {
    // build_tools reads the process provider registry snapshot; tests run
    // without a full `manox_agent::init`, so seed the empty registry.
    crate::provider_glue::init_for_test();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_path_buf();
    let (notice_tx, _notice_rx) = mpsc::unbounded_channel();
    let model_slot = Arc::new(Mutex::new(None));
    let gate = Arc::new(ApprovalGate::new(
        notice_tx.clone(),
        Arc::clone(&model_slot),
    ));
    let question_gate = Arc::new(crate::questions::UserQuestionGate::new(notice_tx.clone()));
    let bus = crate::steer_bus::AgentBus::new("toolspipe-assembly".into(), notice_tx.clone());
    let granted = crate::granted_roots::GrantedRoots::new(cwd.clone());
    let resolver: manox_harness::agent_loop::StreamResolver =
        Arc::new(|_m: &HarnessModel| Err(anyhow::anyhow!("assembly smoke; nothing streams")));
    let runtime = ModelRuntime::new(resolver);
    let (tools, _background, _observer) = build_tools(
        &cwd,
        &runtime,
        Some(&test_model()),
        "toolspipe-assembly",
        &gate,
        &question_gate,
        &notice_tx,
        None,
        &granted,
        &Default::default(),
        &bus,
        Default::default(),
        ActiveToolMirror::default().getter(),
    );

    assert_eq!(
        tools
            .iter()
            .filter(|t| t.name() == crate::tools::TOOLS_PIPE)
            .count(),
        1,
        "ToolsPipe mounts exactly once"
    );
    let toolspipe = tools
        .iter()
        .find(|t| t.name() == crate::tools::TOOLS_PIPE)
        .unwrap();
    // The ungated proof, behaviorally: an ApprovalGatedTool around a
    // mutating tool answers `needs_gate` (requires_approval || !read_only)
    // — a wrapped ToolsPipe would answer true. The mounted tool answers
    // false, so it is the bare tool, not a wrapped one.
    assert!(!toolspipe.requires_approval(&serde_json::json!({})));
    // The sibling exclusion is visible in the rendered declarations: a
    // `ToolsPipe(` member would mean the tool nested itself.
    assert!(
        !toolspipe.description().contains("ToolsPipe("),
        "ToolsPipe must not appear among the script-callable declarations"
    );
    // The mounted table's gated built-ins are all script-callable: spot one
    // wrapped instance the sandbox surface exposes.
    assert!(
        toolspipe.description().contains("Write("),
        "the gated Write sibling must be script-callable"
    );
    // The mounted order keeps Glob/Ls ahead of Bash: the Bash hoist is the
    // script surface's declaration-pool priority only.
    let position = |needle: &str| {
        tools
            .iter()
            .position(|t| t.name() == needle)
            .unwrap_or_else(|| panic!("{needle} must mount"))
    };
    assert!(position(crate::tools::GLOB) < position(crate::tools::BASH));
    // The script surface declares Bash first among the file helpers: the
    // shared 3000-token pool is first come, first served, and the bash
    // fan-out scenario must not lose Bash's declaration to the tools that
    // mount earlier.
    let description = toolspipe.description();
    let bash_declaration = description
        .find("Bash(")
        .expect("the hoisted Bash sibling must keep its declaration");
    assert!(
        description
            .find("Glob(")
            .is_none_or(|at| bash_declaration < at),
        "Bash must declare ahead of Glob when both fit"
    );
}
