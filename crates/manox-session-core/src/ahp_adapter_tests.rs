//! Fold tests: a seeded journal on disk must reach the AHP chat/session
//! states the same host-and-client fold produces (§C, L10).

use ahp_types::state::{ResponsePart, ToolCallState, ToolResultContent, TurnState};
use ahp_types::state::{SessionLifecycle, SessionStatus};
use chrono::{DateTime, Utc};
use manox_ahp_runtime::ahp::{chat_state, session_state};
use manox_harness::session::Event as E;
use manox_harness::session::jsonl::{JsonlSessionMetadata, JsonlSessionStorage};
use manox_harness::types::{AgentMessage, ContentBlock, Usage};
use serde_json::json;
use std::sync::Arc;

/// A fixed stamp so the folded `modifiedAt` is assertable (a pure fold
/// must not observe wall-clock time).
fn stamp() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2025-01-02T03:04:05.123Z")
        .unwrap()
        .with_timezone(&Utc)
}

fn wire_stamp() -> String {
    stamp().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

/// Install the hermetic globals + a fresh standalone store, and point the
/// thread registry at a scratch file. Serialized by the suite's global
/// locks, exactly like the `journal_query` cold-read tests; the returned
/// guards keep the store override and the registry path effective for the
/// duration of the test.
pub(super) fn install() -> (
    std::sync::MutexGuard<'static, ()>,
    std::sync::MutexGuard<'static, ()>,
) {
    let outer = crate::test_support::lock_globals();
    let store_lock = manox_agent::thread_store::store_test_lock()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    crate::test_support::hermetic_home();
    crate::test_support::init_globals();
    let tmp = std::env::temp_dir().join(format!(
        "manox-ahp-fold-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&tmp).unwrap();
    manox_agent::thread_store::init_for_test();
    manox_agent::thread_registry::set_registry_path_for_test(Some(
        tmp.join("threads.registry.json"),
    ));
    std::fs::create_dir_all(manox_agent::thread_store::global_sessions_dir()).unwrap();
    (outer, store_lock)
}

/// Tear the installed overrides back down: suites outside this module may
/// run expecting "no store" (the `journal_query` fallback cold read), so a
/// leaked `TEST_OVERRIDE` is cross-suite red, not just local noise.
pub(super) fn uninstall() {
    manox_agent::thread_registry::set_registry_path_for_test(None);
    manox_agent::thread_store::drop_for_test();
}

/// Rebuild one sample entry with the chain id/parent the seed needs. The
/// sample constructors below pass placeholders; only id/parent matter to
/// the fold (all samples share the fixed [`stamp`]).
fn with_chain(id: &str, parent_id: Option<String>, event: E) -> E {
    let mut e = event;
    match &mut e {
        E::Message {
            id: i,
            parent_id: p,
            ..
        }
        | E::TurnStart {
            id: i,
            parent_id: p,
            ..
        }
        | E::TurnFinish {
            id: i,
            parent_id: p,
            ..
        }
        | E::RunStarted {
            id: i,
            parent_id: p,
            ..
        }
        | E::RunSettled {
            id: i,
            parent_id: p,
            ..
        }
        | E::AgentTextDelta {
            id: i,
            parent_id: p,
            ..
        }
        | E::AgentThinkingDelta {
            id: i,
            parent_id: p,
            ..
        }
        | E::Question {
            id: i,
            parent_id: p,
            ..
        }
        | E::Stop {
            id: i,
            parent_id: p,
            ..
        }
        | E::ToolCall {
            id: i,
            parent_id: p,
            ..
        }
        | E::ToolResult {
            id: i,
            parent_id: p,
            ..
        }
        | E::Title {
            id: i,
            parent_id: p,
            ..
        }
        | E::ModelChange {
            id: i,
            parent_id: p,
            ..
        }
        | E::CwdChange {
            id: i,
            parent_id: p,
            ..
        }
        | E::PinnedArchived {
            id: i,
            parent_id: p,
            ..
        }
        | E::PlanUpdate {
            id: i,
            parent_id: p,
            ..
        }
        | E::AnnotationSet {
            id: i,
            parent_id: p,
            ..
        }
        | E::AnnotationRemoved {
            id: i,
            parent_id: p,
            ..
        }
        | E::AccessModeChange {
            id: i,
            parent_id: p,
            ..
        }
        | E::ThinkingLevelChange {
            id: i,
            parent_id: p,
            ..
        } => {
            *i = id.to_string();
            *p = parent_id;
        }
        other => panic!("unrechained sample variant: {other:?}"),
    }
    e
}

/// A session journal's path in the core layout (bucket over per-session
/// directories, `session.jsonl` inside) under the store's root.
fn core_journal(id: &str) -> std::path::PathBuf {
    manox_agent::thread_store::global_sessions_dir()
        .join("t")
        .join(id)
        .join(manox_harness::session::identity::JOURNAL_FILE)
}

/// Write one session journal (the core layout under the store's root,
/// header stamped with its thread) with a linear entry chain.
async fn seed_session(id: &str, thread: &str, cwd: &str, events: Vec<(&str, E)>) {
    let path = core_journal(id);
    let mut entries = Vec::with_capacity(events.len());
    let mut parent: Option<String> = None;
    for (eid, event) in events {
        entries.push(with_chain(eid, parent.take(), event));
        parent = Some(eid.to_string());
    }
    let storage = JsonlSessionStorage::create(
        &path,
        JsonlSessionMetadata {
            id: id.into(),
            cwd: cwd.into(),
            created_at: stamp(),
            parent_session_path: None,
            metadata: Some(json!({ "thread": thread })),
        },
    )
    .await
    .unwrap();
    manox_harness::session::Session::new(storage)
        .append_entries(entries)
        .await
        .unwrap();
}

/// Write one delegated child session journal (header-only): the
/// `metadata.subagent` stamp (the parent join key + the dispatch label) is
/// what lands the row in the scan's child partition. No thread stamp —
/// child rows never group.
async fn seed_child_session(id: &str, parent: &str) {
    let path = core_journal(id);
    JsonlSessionStorage::create(
        &path,
        JsonlSessionMetadata {
            id: id.into(),
            cwd: "/".into(),
            created_at: stamp(),
            parent_session_path: None,
            metadata: Some(json!({
                "subagent": {"parent": parent, "label": id},
            })),
        },
    )
    .await
    .unwrap();
}

// ── sample entry constructors (chain fields filled by `with_chain`) ─────

fn user(text: &str) -> E {
    E::Message {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        message: AgentMessage::User {
            content: vec![ContentBlock::Text {
                text: text.into(),
                signature: None,
            }],
            timestamp: stamp(),
            id: None,
        },
        origin: Some("rpc-1".into()),
        ui: None,
    }
}

fn assistant(text: &str, input: u64, output: u64) -> E {
    E::Message {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        message: AgentMessage::Assistant {
            content: vec![ContentBlock::Text {
                text: text.into(),
                signature: None,
            }],
            model: "x-model".into(),
            provider: "newprov".into(),
            api: "anthropic".into(),
            response_model: None,
            response_id: None,
            diagnostics: None,
            stop_reason: None,
            raw_stop_reason: None,
            usage: Box::new(Usage {
                input_tokens: input,
                output_tokens: output,
                ..Default::default()
            }),
            error_message: None,
            timestamp: stamp(),
        },
        origin: None,
        ui: None,
    }
}

fn turn_start() -> E {
    E::TurnStart {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        owner: None,
    }
}

fn turn_finish() -> E {
    E::TurnFinish {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        cancelled: false,
        failed: false,
        stranded_steer_ids: Vec::new(),
        reason: None,
    }
}

fn delta(text: &str) -> E {
    E::AgentTextDelta {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        delta: text.into(),
    }
}

fn tool_call() -> E {
    E::ToolCall {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        call_id: "c1".into(),
        name: "bash".into(),
        title: "run ls".into(),
        status: "running".into(),
        input: Some(json!({ "command": "ls" })),
    }
}

fn tool_result() -> E {
    E::ToolResult {
        id: String::new(),
        parent_id: None,
        timestamp: stamp(),
        call_id: "c1".into(),
        output: "ok".into(),
        is_error: false,
    }
}

/// The transcript used by both fold tests: two turns, the first streamed
/// (deltas + a settled tool call), the second settled-only (no deltas).
fn transcript() -> Vec<(&'static str, E)> {
    vec![
        ("e1", user("hello")),
        ("e2", turn_start()),
        ("e3", delta("Hi ")),
        ("e4", delta("there")),
        ("e5", tool_call()),
        ("e6", tool_result()),
        ("e7", assistant("all done", 10, 5)),
        ("e8", turn_finish()),
        ("e9", turn_start()),
        ("e10", assistant("bye", 1, 2)),
        ("e11", turn_finish()),
    ]
}

/// Part kinds in stream order, for shape assertions.
fn kinds(parts: &[ResponsePart]) -> Vec<&'static str> {
    parts
        .iter()
        .map(|p| match p {
            ResponsePart::Markdown(_) => "markdown",
            ResponsePart::Reasoning(_) => "reasoning",
            ResponsePart::ToolCall(_) => "toolCall",
            ResponsePart::SystemNotification(_) => "systemNotification",
            _ => "other",
        })
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn chat_fold_replays_the_journal_transcript() {
    let _guards = install();
    seed_session("chatfold-1", "thread-A", "/", transcript()).await;
    let state = chat_state("chatfold-1").await.expect("chat state");

    assert_eq!(state.resource, manox_ahp::channels::chat::uri("chatfold-1"));
    assert!(state.active_turn.is_none(), "the journal closed both turns");
    assert!(state.queued_messages.as_ref().is_none_or(|q| q.is_empty()));
    // Determinism: the stamp is the journal's last entry, not "now".
    assert_eq!(state.modified_at, wire_stamp());

    assert_eq!(state.turns.len(), 2);
    let first = &state.turns[0];
    assert_eq!(first.message.text, "hello");
    assert_eq!(first.state, TurnState::Complete);
    // Deltas opened one markdown run; the tool call closed it; the
    // settled assistant row is silent (first-writer-wins on streamed
    // text), so the turn carries exactly [markdown, toolCall].
    assert_eq!(kinds(&first.response_parts), vec!["markdown", "toolCall"]);
    let ResponsePart::Markdown(md) = &first.response_parts[0] else {
        panic!("markdown first");
    };
    assert_eq!(md.content, "Hi there");
    let ResponsePart::ToolCall(call) = &first.response_parts[1] else {
        panic!("tool call second");
    };
    match &call.tool_call {
        ToolCallState::Completed(done) => {
            assert_eq!(done.tool_call_id, "c1");
            assert!(done.success, "the tool result reported success");
            let content = done.content.as_ref().expect("result content");
            assert!(
                content.iter().any(|c| matches!(
                    c,
                    ToolResultContent::Text(t) if t.text == "ok"
                )),
                "the tool result text reaches the completed call: {content:?}"
            );
        }
        other => panic!("expected a completed tool call, got {other:?}"),
    }
    // Usage rides the turn the assistant row settled.
    let usage = first.usage.as_ref().expect("turn usage");
    assert_eq!(usage.input_tokens, Some(10));
    assert_eq!(usage.output_tokens, Some(5));

    let second = &state.turns[1];
    // A turn with no user row carries the empty `noUserRow` message.
    assert_eq!(second.message.text, "");
    assert_eq!(kinds(&second.response_parts), vec!["markdown"]);
    let ResponsePart::Markdown(md) = &second.response_parts[0] else {
        panic!("markdown");
    };
    assert_eq!(md.content, "bye");
    uninstall();
}

/// A manox journal's first turn still open — no `turnStart`, no `turnFinish`
/// — with deltas, a settled tool round and a stop row. The live bridge and
/// every fresh subscriber's snapshot depend on this fold carrying the active
/// turn with ALL its parts (the desktop attached to exactly this shape and
/// rendered only the user bubble when the fold lost them).
#[tokio::test(flavor = "multi_thread")]
async fn a_running_manox_turn_folds_all_its_parts() {
    let _guards = install();
    let events = vec![
        ("e1", user("review dspo/manox pr #824")),
        (
            "e2",
            E::AgentThinkingDelta {
                id: String::new(),
                parent_id: None,
                timestamp: stamp(),
                delta: "thinking".into(),
            },
        ),
        ("e3", delta("partial answer")),
        ("e4", assistant("settled", 10, 5)),
        (
            "e5",
            E::Stop {
                id: String::new(),
                parent_id: None,
                timestamp: stamp(),
                reason: Some("tool_use".into()),
            },
        ),
        ("e6", tool_call()),
        ("e7", tool_result()),
        (
            "e8",
            E::AgentThinkingDelta {
                id: String::new(),
                parent_id: None,
                timestamp: stamp(),
                delta: "more".into(),
            },
        ),
    ];
    seed_session("probe-1", "thread-P", "/", events).await;
    let state = chat_state("probe-1").await.expect("chat state");
    let active = state.active_turn.as_ref().expect("the turn is open");
    assert_eq!(active.message.text, "review dspo/manox pr #824");
    assert_eq!(
        kinds(&active.response_parts),
        vec!["reasoning", "markdown", "toolCall", "reasoning"],
        "every streamed part survives the fold"
    );
    uninstall();
}

/// TEMP device probe: fold a real journal (PROBE_JOURNAL=path) and print the
/// active turn's inventory. `#[ignore]`d — run explicitly with
/// `cargo test -p manox-session-core probe_real_journal -- --ignored --nocapture`.
#[tokio::test(flavor = "multi_thread")]
#[ignore]
async fn probe_real_journal_fold() {
    let src = std::path::PathBuf::from(std::env::var("PROBE_JOURNAL").expect("PROBE_JOURNAL"));
    let _guards = install();
    let dst = manox_agent::thread_store::global_sessions_dir().join(src.file_name().unwrap());
    std::fs::copy(&src, &dst).unwrap();
    // The core layout: `session.jsonl` inside a directory named by the
    // session's id.
    let session_id = src.parent().unwrap().file_name().unwrap().to_str().unwrap();
    match chat_state(session_id).await {
        Some(state) => {
            assert!(
                state.active_turn.is_some() || !state.turns.is_empty(),
                "a journal with content must fold to a non-empty chat"
            );
            println!(
                "PROBE turns={} active={} title={:?}",
                state.turns.len(),
                state.active_turn.is_some(),
                state.title
            );
            if let Some(active) = &state.active_turn {
                println!(
                    "PROBE active id={} parts={}",
                    active.id,
                    active.response_parts.len()
                );
                for p in active.response_parts.iter().take(8) {
                    println!(
                        "PROBE part {}",
                        match p {
                            ResponsePart::Markdown(m) =>
                                format!("markdown len={}", m.content.len()),
                            ResponsePart::Reasoning(r) =>
                                format!("reasoning len={}", r.content.len()),
                            ResponsePart::ToolCall(t) => format!(
                                "toolCall {:?}",
                                match &t.tool_call {
                                    ToolCallState::Streaming(_) => "streaming",
                                    ToolCallState::PendingConfirmation(_) => "pending",
                                    ToolCallState::Running(_) => "running",
                                    ToolCallState::AuthRequired(_) => "auth-required",
                                    ToolCallState::PendingResultConfirmation(_) => "pending-result",
                                    ToolCallState::Completed(_) => "completed",
                                    ToolCallState::Cancelled(_) => "cancelled",
                                    ToolCallState::Unknown(_) => "unknown",
                                }
                            ),
                            ResponsePart::InputRequest(i) =>
                                format!("ask id={} answered={}", i.request.id, i.response.is_some()),
                            _ => "other".into(),
                        }
                    );
                }
            }
            for turn in state.turns.iter().rev().take(2) {
                println!(
                    "PROBE settled turn id={} parts={} text={:?}",
                    turn.id,
                    turn.response_parts.len(),
                    turn.message.text.chars().take(40).collect::<String>()
                );
            }
        }
        None => println!("PROBE no chat state"),
    }
    uninstall();
}

#[tokio::test(flavor = "multi_thread")]
async fn session_fold_merges_thread_metadata_and_journal_facts() {
    let _guards = install();
    let store = manox_agent::thread_store::global();
    store.with_mut(|s| {
        s.insert_summary_for_test("thread-A", None);
        s.mark_running("thread-A");
    });
    manox_agent::thread_registry::set_active("thread-A", "chatfold-1").await;
    seed_session("chatfold-1", "thread-A", "/tmp/seed", transcript()).await;
    // Session-channel facts arrive on a sibling journal of the thread…
    seed_session(
        "chatfold-2",
        "thread-A",
        "/",
        vec![
            (
                "f1",
                E::Title {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    title: "Renamed thread".into(),
                },
            ),
            (
                "f2",
                E::ModelChange {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    provider: "newprov".into(),
                    model_id: "x-model".into(),
                },
            ),
            (
                "f3",
                E::CwdChange {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    cwd: "/work/x".into(),
                },
            ),
            (
                "f4",
                E::PinnedArchived {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    pinned: false,
                    archived: true,
                },
            ),
        ],
    )
    .await;
    // …and a foreign thread's journal must stay out of the catalogue.
    seed_session("other-sess", "thread-B", "/", transcript()).await;

    let state = session_state("thread-A").await.expect("session state");
    assert_eq!(
        state.title, "Renamed thread",
        "the journalled title beats the store mirror"
    );
    assert_eq!(state.provider, "newprov", "derived from the model ref");
    assert_eq!(state.lifecycle, SessionLifecycle::Ready);
    let active_chat = manox_ahp::channels::chat::uri("chatfold-1");
    assert_eq!(
        state.default_chat.as_deref(),
        Some(active_chat.as_str()),
        "the registry's active-session pointer is defaultChat"
    );
    let mut resources: Vec<&str> = state.chats.iter().map(|c| c.resource.as_str()).collect();
    resources.sort();
    assert_eq!(
        resources,
        vec![
            manox_ahp::channels::chat::uri("chatfold-1").as_str(),
            manox_ahp::channels::chat::uri("chatfold-2").as_str(),
        ],
        "the catalogue lists exactly this thread's journals"
    );
    let dirs = state.working_directories.as_ref().expect("granted dirs");
    assert!(
        dirs.contains(&"file:///tmp/seed".to_string()),
        "the active session's creation cwd is seeded: {dirs:?}"
    );
    assert!(
        dirs.contains(&"file:///work/x".to_string()),
        "a journalled cwdChange grants membership: {dirs:?}"
    );
    let config = state.config.expect("config container");
    assert_eq!(
        config.values.get("model").and_then(|v| v.as_str()),
        Some("newprov/x-model"),
        "model / effort / approval values fold from their rows"
    );
    assert_eq!(
        config
            .values
            .get("workingDirectory")
            .and_then(|v| v.as_str()),
        Some("/work/x")
    );
    let want = SessionStatus::Idle.bits()
        | SessionStatus::IsRead.bits()
        | SessionStatus::InProgress.bits()
        | SessionStatus::IsArchived.bits();
    assert_eq!(
        state.status & want,
        want,
        "live flags + the journalled archive bit are set"
    );
    assert_eq!(
        state.status & SessionStatus::Error.bits(),
        0,
        "no error flag on a clean thread"
    );
    uninstall();
}

#[tokio::test(flavor = "multi_thread")]
async fn folds_answer_none_for_absent_inputs() {
    let _guards = install();
    let store = manox_agent::thread_store::global();
    store.with_mut(|s| s.insert_summary_for_test("thread-A", None));
    assert!(chat_state("ghost-session").await.is_none());
    assert!(session_state("ghost-thread").await.is_none());
    // A known thread whose journals are all absent still answers:
    // empty catalogue, defaultChat pinned to the registry's pointer.
    let state = session_state("thread-A").await.expect("empty fold");
    assert!(state.chats.is_empty());
    assert_eq!(
        state.default_chat.as_deref(),
        Some(manox_ahp::channels::chat::uri("thread-A").as_str())
    );
    uninstall();
}

// ── dispatch: an accepted action reaches its runtime intent ────────────────
//
// The write path is host-generic (acceptance table → reducer → echo); what is
// manox-specific is that an accepted action must land on the *existing*
// runtime intent rather than a second implementation. These tests pin that
// wiring: each action is dispatched against a real session and the runtime
// side of the effect is observed.
//
// Every action here is built as its **typed** variant rather than parsed from
// JSON: AHP's `StateAction` ends in an untagged `Unknown(Value)` catch-all, so
// a malformed literal would deserialize "successfully" into an action no arm
// matches and the test would assert about the fallback instead of the mapping.

mod dispatch {
    use super::core_journal;
    use super::install;
    use super::uninstall;
    use super::{
        JsonlSessionStorage, assistant, delta, seed_session, stamp, tool_call, turn_finish,
        turn_start, user, with_chain,
    };
    use crate::agent_server::AgentServer;
    use ahp_types::actions::{
        ActionOrigin, ChatPendingMessageRemovedAction, ChatToolCallConfirmedAction,
        ChatTurnStartedAction, SessionConfigChangedAction, StateAction,
    };
    use ahp_types::common::JsonObject;
    use ahp_types::state::{Message, MessageKind, MessageOrigin, PendingMessageKind, ResponsePart};
    use ahp_types::state::{SessionStatus, TurnState};
    use ahp_types::version::PROTOCOL_VERSION;
    use manox_ahp::backend::{Backend, DispatchOutcome};
    use manox_ahp::channels::{chat, session};
    use manox_harness::session::Event as E;
    use serde_json::json;
    use std::sync::Arc;

    /// A server holding one live session, plus the backend under test.
    async fn fixture() -> (
        Arc<AgentServer>,
        Arc<manox_ahp_runtime::ahp::backend::RuntimeBackend>,
    ) {
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let intent = crate::agent_server::SessionIntent {
            session_id: Some("s-dispatch".to_string()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");
        (server, backend)
    }

    /// Append rows to a seeded session's journal — the durable half of what a
    /// live engine's own writes do, without the broadcast. The bridge's
    /// cold read is the reader these tests exercise.
    async fn append_session(id: &str, events: Vec<(&str, Option<&str>, E)>) {
        let path = core_journal(id);
        let storage = JsonlSessionStorage::open(&path)
            .await
            .expect("the seeded journal opens");
        let entries: Vec<E> = events
            .into_iter()
            .map(|(eid, parent, event)| with_chain(eid, parent.map(str::to_string), event))
            .collect();
        manox_harness::session::Session::new(storage)
            .append_entries(entries)
            .await
            .expect("appends");
    }

    /// The full host assembly (AhpRuntime over a gateway) seeded with one
    /// session's journal, plus a connected SDK client subscribed to that
    /// session's chat channel — so the bridge runs against the journal and the
    /// host state it folds to is inspectable.
    async fn host_fixture(
        session_id: &str,
        thread_id: &str,
        events: Vec<(&str, E)>,
    ) -> (
        Arc<manox_ahp_runtime::ahp::runtime::AhpRuntime>,
        ahp::Client,
        ahp::SessionSubscription,
    ) {
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        // Register the session, so a dispatch routes through the gateway's
        // session table (the device always has a session by then).
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(session_id.to_string()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");
        let _ = std::fs::remove_file(core_journal(session_id));
        seed_session(session_id, thread_id, "/", events).await;

        let transport = runtime.inproc();
        let client = ahp::Client::connect(transport, ahp::ClientConfig::default())
            .await
            .expect("client connects");
        client
            .initialize(
                "probe".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes");
        let (result, sub) = client
            .subscribe(manox_ahp::channels::chat::uri(session_id))
            .await
            .expect("subscribes");
        assert!(result.snapshot.is_some(), "the fold answers a snapshot");
        (runtime, client, sub)
    }

    /// The annotations channel's WIRE face (#884 review round 1): a real
    /// SDK client subscribes to `ahp-session:/<id>/annotations` (the exact
    /// `ensure_annotations` → `Backend::annotations_state` path the first
    /// review found dead) and receives the fold of the journal's annotation
    /// rows; a dispatch writes a durable row and the fold answers it back.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_annotations_channel_answers_on_the_wire() {
        let _guards = install();
        let annotation = serde_json::json!({
            "id": "wire-1",
            "origin": {"session": session::uri("s-wire")},
            "resource": "file:///src/wire.rs",
            "resolved": false,
            "entries": [{"id": "e-1", "text": "wire-level note"}],
        });
        // The journal row shape the store route writes (kind + payload
        // object), as a kernel record on the chain.
        let (_runtime, client, _sub) = host_fixture(
            "s-wire",
            "s-wire",
            vec![(
                "a-1",
                E::AnnotationSet {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    annotation: annotation.clone(),
                },
            )],
        )
        .await;

        let (result, _annotation_sub) = client
            .subscribe(manox_ahp::channels::annotations::uri("s-wire"))
            .await
            .expect("the annotations channel subscribes");
        let snapshot = match result.snapshot.as_ref().map(|s| &s.state) {
            Some(ahp_types::state::SnapshotState::Annotations(state)) => state.as_ref().clone(),
            other => panic!("the fold answers an annotations snapshot: {other:?}"),
        };
        assert_eq!(snapshot.annotations.len(), 1);
        assert_eq!(snapshot.annotations[0].id, "wire-1");
        assert_eq!(
            snapshot.annotations[0].entries[0].text,
            ahp_types::common::StringOrMarkdown::Plain("wire-level note".to_string())
        );
    }

    /// The markdown runs the host's chat holds for the open turn, by content.
    fn open_markdown(
        runtime: &Arc<manox_ahp_runtime::ahp::runtime::AhpRuntime>,
        id: &str,
    ) -> Vec<String> {
        runtime
            .host()
            .chat_state(id)
            .and_then(|chat| chat.active_turn.map(|turn| turn.response_parts))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|part| match part {
                ResponsePart::Markdown(m) => Some(m.content),
                _ => None,
            })
            .collect()
    }

    /// Start a fresh turn from the client — the dispatch that restarts the
    /// session's bridge (the engine materialization swaps the journal
    /// broadcast channel, so the bridge must re-subscribe).
    async fn dispatch_turn_start(client: &ahp::Client, session_id: &str, text: &str) {
        let started = ahp_types::actions::ChatTurnStartedAction {
            turn_id: format!("t-{text}"),
            started_at: stamp().to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
            message: Message {
                text: text.to_string(),
                origin: MessageOrigin {
                    kind: MessageKind::User,
                },
                attachments: None,
                model: None,
                agent: None,
                meta: None,
            },
            queued_message_id: None,
            meta: None,
        };
        client
            .dispatch(
                manox_ahp::channels::chat::uri(session_id),
                StateAction::ChatTurnStarted(started),
            )
            .await
            .expect("the turn start is dispatched");
    }

    /// The full host assembly plus the journal of a turn whose AskUserQuestion
    /// is still open — the exact shape the desktop attaches to when it answers
    /// an ask.
    async fn answered_ask_fixture() -> (
        Arc<manox_ahp_runtime::ahp::runtime::AhpRuntime>,
        ahp::Client,
        ahp::SessionSubscription,
    ) {
        // The journal the engine writes for an open ask: content, the
        // pending-approval tool call, and the question row itself.
        let events = vec![
            ("e1", user("用 AskUserQuestion 随便问我个问题")),
            ("e2", delta("working")),
            ("e3", assistant("settled", 10, 5)),
            (
                "e4",
                E::Stop {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    reason: Some("tool_use".into()),
                },
            ),
            ("e5", tool_call()),
            (
                "e6",
                E::Question {
                    id: String::new(),
                    parent_id: None,
                    timestamp: stamp(),
                    kind: "request".into(),
                    auth_id: "toolu_probe".into(),
                    payload: json!({
                        "toolName": "AskUserQuestion",
                        "summary": "Clarifying question",
                        "input": {"questions": [
                            {"header": "方向", "multiSelect": false,
                             "options": [{"label": "A", "description": "a"},
                                         {"label": "B", "description": "b"}]},
                        ]},
                    }),
                },
            ),
        ];
        host_fixture("s-ask", "thread-ask", events).await
    }

    /// A bridge start must resume ABOVE the seed's snapshot tail. That row was
    /// already folded into the state the subscriber's snapshot came from, and a
    /// streamed delta's part id is `p-<entry id>` — so forwarding it twice
    /// appends the same text onto the part the fold already filled, and the
    /// transcript shows the chunk twice behind a stray empty part.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bridge_start_never_refolds_the_seeded_tail_row() {
        let _guards = install();
        let (runtime, _client, _sub) = host_fixture(
            "s-tail",
            "thread-tail",
            vec![("e1", user("hello")), ("e2", delta("AAA"))],
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert_eq!(
            open_markdown(&runtime, "s-tail"),
            vec!["AAA".to_string()],
            "the tail row is folded once, not replayed on top of itself"
        );
        uninstall();
    }

    /// A restarted bridge resumes above everything the previous one accounted
    /// for. The resume point rides the watermark, which the replay must move
    /// with its cursor — a replay that advanced only the tail left a restart
    /// re-forwarding rows the client had already been shown.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_restarted_bridge_resumes_above_what_it_forwarded() {
        let _guards = install();
        let (runtime, client, _sub) = host_fixture(
            "s-resume",
            "thread-resume",
            vec![("e1", user("hello")), ("e2", delta("AAA"))],
        )
        .await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;

        // A row the bridge has not seen (no broadcast accompanies a test's own
        // write), then the restart that must deliver it.
        append_session("s-resume", vec![("e3", Some("e2"), delta("BBB"))]).await;
        dispatch_turn_start(&client, "s-resume", "first").await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        assert!(
            open_markdown(&runtime, "s-resume")
                .iter()
                .any(|content| content.contains("BBB")),
            "the replay delivers the row the dead bridge never forwarded"
        );

        // A second row and a second restart: the resume point is what the first
        // replay accounted for, so only the new row is forwarded.
        append_session("s-resume", vec![("e4", Some("e3"), delta("CCC"))]).await;
        dispatch_turn_start(&client, "s-resume", "second").await;
        tokio::time::sleep(std::time::Duration::from_millis(800)).await;
        let markdown = open_markdown(&runtime, "s-resume");
        assert!(
            !markdown.iter().any(|content| content.contains("BBB")),
            "the second replay must not re-forward what the first already did: {markdown:?}"
        );
        assert!(
            markdown.iter().any(|content| content.contains("CCC")),
            "the second replay delivers its own row: {markdown:?}"
        );
        uninstall();
    }

    /// A dispatched answer must fold into the host chat (and broadcast the
    /// completion back) — the desktop's card retirement rides exactly that
    /// echo. Found on the device: every answer reduced to NoOp on the host
    /// and the card never cleared.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dispatched_answer_folds_into_the_host_chat() {
        let _guards = install();
        let (_runtime, client, mut sub) = answered_ask_fixture().await;
        let mut answers = std::collections::HashMap::new();
        answers.insert(
            "方向".to_string(),
            ahp_types::state::ChatInputAnswer::Submitted(ahp_types::state::ChatInputAnswered {
                value: ahp_types::state::ChatInputAnswerValue::Selected(
                    ahp_types::state::ChatInputSelectedAnswerValue {
                        value: "A".to_string(),
                        freeform_values: None,
                    },
                ),
            }),
        );
        client
            .dispatch(
                manox_ahp::channels::chat::uri("s-ask"),
                StateAction::ChatInputCompleted(ahp_types::actions::ChatInputCompletedAction {
                    request_id: "toolu_probe".to_string(),
                    response: ahp_types::state::ChatInputResponseKind::Accept,
                    answers: Some(answers),
                }),
            )
            .await
            .expect("dispatch accepted");
        // The replay ahead of the answer re-delivers the ask itself; wait for
        // the completion echo through whatever precedes it.
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let echoed = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, sub.recv())
                .await
                .expect("an echo arrives")
                .expect("subscription open");
            if let ahp::SubscriptionEvent::Action(envelope) = event
                && let StateAction::ChatInputCompleted(done) = &envelope.action
            {
                assert_eq!(done.request_id, "toolu_probe");
                break true;
            }
            if tokio::time::Instant::now() >= deadline {
                break false;
            }
        };
        assert!(echoed, "the inputCompleted echo reached the subscriber");
        // The echo alone proves nothing (a NoOp fold still broadcasts): the
        // HOST fold must have recorded the answer on the ask's part — that
        // recorded state is what a card's retirement reads back.
        let host_chat = _runtime
            .host()
            .chat_state("s-ask")
            .expect("the host holds the chat state");
        let active = host_chat.active_turn.as_ref().expect("the turn is open");
        let answered = active.response_parts.iter().find_map(|p| match p {
            ResponsePart::InputRequest(input) if input.request.id == "toolu_probe" => {
                Some(input.response)
            }
            _ => None,
        });
        let verdict = answered.expect("the ask's part recorded a response");
        assert_eq!(
            verdict.as_ref(),
            Some(&ahp_types::state::ChatInputResponseKind::Accept),
            "the host fold recorded the verdict on the ask's part"
        );
        uninstall();
    }

    fn origin() -> ActionOrigin {
        ActionOrigin {
            client_id: "client-a".to_string(),
            client_seq: 1,
        }
    }

    fn user_message(text: &str) -> Message {
        Message {
            text: text.to_string(),
            origin: MessageOrigin {
                kind: MessageKind::User,
            },
            attachments: None,
            model: None,
            agent: None,
            meta: None,
        }
    }

    /// `chat/turnStarted` is the turn intent: the runtime is handed the text.
    #[tokio::test(flavor = "multi_thread")]
    async fn turn_started_reaches_the_submit_intent() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = StateAction::ChatTurnStarted(ChatTurnStartedAction {
            turn_id: "t-1".to_string(),
            started_at: "2025-01-02T03:04:05.123Z".to_string(),
            message: user_message("hello"),
            queued_message_id: None,
            meta: None,
        });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        uninstall();
    }

    /// A tool-call confirmation settles the gate under the `authId` the
    /// translator stamped — a guess here would answer a different call.
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_confirmation_settles_under_the_stamped_auth_id() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let mut meta = JsonObject::new();
        meta.insert(
            "x-manox".to_string(),
            json!({"authId": "auth-7", "summary": "run a command"}),
        );
        let action = StateAction::ChatToolCallConfirmed(ChatToolCallConfirmedAction {
            turn_id: "t-1".to_string(),
            tool_call_id: "call-1".to_string(),
            meta: Some(meta),
            approved: true,
            confirmed: Some(ahp_types::state::ToolCallConfirmationReason::UserAction),
            reason: None,
            edited_tool_input: None,
            user_suggestion: None,
            reason_message: None,
            selected_option_id: None,
        });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        // Without the authId the confirmation is unattributable: it must not
        // settle anything, and must not be reported as runtime work.
        let mut unattributed = action.clone();
        if let StateAction::ChatToolCallConfirmed(confirmed) = &mut unattributed {
            confirmed.meta = None;
        }
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &unattributed, &origin())
                .await,
            DispatchOutcome::Ignored
        );
        uninstall();
    }

    /// `session/configChanged` fans out onto the selection intents.
    #[tokio::test(flavor = "multi_thread")]
    async fn session_config_changed_reaches_the_selection_intents() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert("accessMode".to_string(), json!("full-access"));
        config.insert("reasoningEffort".to_string(), json!("high"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        uninstall();
    }

    /// The deterministic registry the model-dispatch tests install: two
    /// anthropic-wire providers, one with a literal key (resolves offline)
    /// and one whose key references an env var the test never sets — so a
    /// pick can be made to fail stream resolution without touching the
    /// network, the keychain, or the developer's real provider config. The
    /// scoped install restores the process global on exit, so the fixtures
    /// never leak into the binary's other suites.
    fn install_two_provider_registry() -> impl Drop {
        let registry = Arc::new(manox_harness::ProviderRegistry::new());
        let model = |id: &str| manox_harness::ProviderModelConfig {
            id: id.to_string(),
            name: id.to_string(),
            reasoning: false,
            input: vec![manox_harness::InputModality::Text],
            context_window: 8192,
            max_tokens: 1024,
            cost: manox_harness::Cost::default(),
            api: None,
            base_url: None,
            metadata: Default::default(),
        };
        for (name, key) in [
            ("okreg-anthropic", "test-key-literal"),
            (
                "badkeyreg-anthropic",
                "${MANOX_TEST_ABSENT_KEY_FOR_PREFLIGHT}",
            ),
        ] {
            registry
                .register_provider(
                    name,
                    manox_harness::ProviderConfig {
                        name: None,
                        base_url: Some(format!("https://{name}.invalid")),
                        api_key: Some(key.to_string()),
                        api: Some(manox_harness::Api::AnthropicMessages),
                        headers: None,
                        auth_header: false,
                        models: vec![model(&format!("{name}-model"))],
                    },
                )
                .expect("test provider registers");
        }
        manox_agent::provider_glue::install_for_test_scoped(registry)
    }

    /// A model pick the runtime cannot serve (its credential reference
    /// resolves to nothing) is REJECTED with a reason naming it: an echo
    /// without `rejectionReason` must mean the switch will run — the
    /// write-ahead client rolls its optimistic chip back on the rejection
    /// and never converges on a model the session is not running.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_config_model_the_runtime_cannot_serve_is_rejected() {
        let _guards = install();
        let _registry = install_two_provider_registry();
        let (_server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert(
            "model".to_string(),
            json!("badkeyreg-anthropic/badkeyreg-anthropic-model"),
        );
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("cannot be served"),
                    "the rejection names the failure: {reason}"
                );
            }
            other => panic!("an unservable pick must be rejected, got {other:?}"),
        }
        uninstall();
    }

    /// A servable pick is accepted and lands synchronously on the thread
    /// mirror — the seat every later engine materialization reads back (an
    /// engine-less session persists the pick when its engine spawns, a live
    /// one journals it at the switch; both durable halves are pinned by the
    /// harness suite's `set_model_reclamps_thinking_and_persists`).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_servable_config_model_pick_lands_on_the_thread() {
        let _guards = install();
        let _registry = install_two_provider_registry();
        let (server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert(
            "model".to_string(),
            json!("okreg-anthropic/okreg-anthropic-model"),
        );
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let thread = server
            .ahp_inner()
            .session_thread("s-dispatch")
            .expect("live session");
        assert_eq!(
            thread.read(|t| t.model().map(|m| m.id.clone())),
            Some("okreg-anthropic-model".to_string()),
            "the accepted echo must mean the switch landed on the thread"
        );
        uninstall();
    }

    /// A multi-key write whose model key cannot be served is rejected
    /// WHOLE: the accessMode half must not land under the rejection —
    /// the write-ahead client rolls back every key of the action, so a
    /// half-applied write would strand the session on a mode its own chip
    /// no longer shows.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_rejected_multi_key_config_write_lands_nothing() {
        let _guards = install();
        let _registry = install_two_provider_registry();
        let (server, backend) = fixture().await;
        let thread = server
            .ahp_inner()
            .session_thread("s-dispatch")
            .expect("live session");
        let before = (
            thread.read(|t| t.model().map(|m| m.id.clone())),
            thread.read(|t| t.access_mode()),
        );
        let mut config = JsonObject::new();
        config.insert(
            "model".to_string(),
            json!("badkeyreg-anthropic/badkeyreg-anthropic-model"),
        );
        config.insert("accessMode".to_string(), json!("full-access"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("cannot be served"),
                    "the rejection names the failing key: {reason}"
                );
            }
            other => panic!("an unservable pick must be rejected, got {other:?}"),
        }
        assert_eq!(
            (
                thread.read(|t| t.model().map(|m| m.id.clone())),
                thread.read(|t| t.access_mode())
            ),
            before,
            "the rejected multi-key write landed nothing (neither half)"
        );
        uninstall();
    }

    /// `replace: true` is refused: the runtime has no replacement half, and
    /// an accepted replace would wipe the server-owned keys out of every
    /// client's fold (the reducer swaps the whole values bag).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_full_config_replacement_is_refused() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert("accessMode".to_string(), json!("full-access"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: Some(true),
        });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("replacement is not supported"),
                    "the refusal names the unsupported semantics: {reason}"
                );
            }
            other => panic!("a full replacement must be refused, got {other:?}"),
        }
        uninstall();
    }

    /// A non-string value for a declared key is rejected (the schema types
    /// every mutable key as a string); silently ignoring it would answer
    /// Accepted for a no-op.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_non_string_config_value_is_rejected() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert("model".to_string(), json!(3));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("must be a string"),
                    "the refusal names the type violation: {reason}"
                );
            }
            other => panic!("a non-string value must be rejected, got {other:?}"),
        }
        uninstall();
    }

    /// A config key outside the declared session-mutable set is rejected:
    /// the server-owned keys (`workingDirectory` rides its dedicated
    /// `session/workingDirectorySet` action) are host→client facts, and an
    /// undeclared key folding silently would advertise a contract the host
    /// refuses to honor.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_undeclared_config_key_is_rejected() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let mut config = JsonObject::new();
        config.insert("workingDirectory".to_string(), json!("/nope"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("not session-mutable"),
                    "the rejection names the key's status: {reason}"
                );
            }
            other => panic!("an undeclared key must be rejected, got {other:?}"),
        }
        uninstall();
    }

    /// A submit that lands mid-turn is handed to the engine, never parked in
    /// the gateway: the actor owns the ordering (a held turn is committed
    /// before the new one starts, a running one queues the submit as its
    /// follow-up). Parking it here is `dspo/manox#899` — a held turn cleared
    /// the gateway's running flag never, so every later submit stranded in a
    /// queue nothing drained.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_mid_turn_submit_reaches_the_engine_without_parking() {
        let _guards = install();
        let (server, _backend) = fixture().await;
        let engine = attach_engine(&server);

        // Park the session as busy the way the kernel does — the watcher's
        // own `TurnStarted` arm is what makes the gateway see a running turn.
        let inner = Arc::clone(server.ahp_inner());
        let thread = inner.session_thread("s-dispatch").expect("live session");
        thread.handle_notice(manox_agent::thread_engine::BackendNotice::Event(Box::new(
            manox_agent::ThreadEvent::TurnStarted,
        )));
        await_until(|| server.turn_active_for_test("s-dispatch")).await;

        let receipt = inner
            .submit(
                "owner",
                "s-dispatch",
                "queued text".to_string(),
                Vec::new(),
                None,
                None,
            )
            .await
            .expect("a mid-turn submit still answers a receipt");
        assert_eq!(receipt["accepted"], serde_json::json!(true));
        await_until(|| !engine.prompts.lock().is_empty()).await;
        assert_eq!(
            engine.prompts.lock().as_slice(),
            ["queued text"],
            "the submit reaches the engine at once; the actor orders it"
        );

        // The settle edge re-sends nothing: the text is not parked anywhere.
        thread.handle_notice(manox_agent::thread_engine::BackendNotice::Settled {
            cancelled: false,
            failed: false,
            steered: Vec::new(),
            stranded: Vec::new(),
        });
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert_eq!(
            engine.prompts.lock().len(),
            1,
            "no second run of the same text at settle"
        );
        uninstall();
    }

    /// Withdrawing a parked follow-up is real runtime work (the runtime holds
    /// the queue), so it is accepted rather than merely echoed.
    #[tokio::test(flavor = "multi_thread")]
    async fn withdrawing_a_pending_message_reaches_the_queue() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = StateAction::ChatPendingMessageRemoved(ChatPendingMessageRemovedAction {
            kind: PendingMessageKind::Steering,
            id: "p-1".to_string(),
        });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        uninstall();
    }

    /// A client-side action the runtime does not own is echoed as accepted
    /// (`Ignored`) rather than refused: every subscriber must observe one
    /// sequence, and a refusal would contradict state they can already see.
    #[tokio::test(flavor = "multi_thread")]
    async fn client_owned_actions_are_echoed_without_runtime_work() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = StateAction::ChatDraftChanged(ahp_types::actions::ChatDraftChangedAction {
            draft: None,
        });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Ignored
        );
        uninstall();
    }

    /// A client names the chat URI up front, so a fork must land on *that*
    /// id — not on one the runtime minted behind its back. A client that
    /// subscribes to the chat it asked for must find it there.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_chat_lands_on_the_client_chosen_id() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        // A second chat in the same session needs a source to fork from, and
        // the source needs a completed turn on disk.
        let source = seed_fork_source().await;
        let params = ahp_types::commands::CreateChatParams {
            channel: session::uri("s-dispatch"),
            meta: None,
            chat: chat::uri("client-chosen"),
            initial_message: None,
            source: Some(ahp_types::commands::ChatSource::Fork(
                ahp_types::commands::ForkChatSource {
                    chat: chat::uri(&source),
                    // AHP turn ids are the journal entry id with the
                    // translator's `t-` prefix.
                    turn_id: "t-e-turn".to_string(),
                },
            )),
            working_directories: None,
        };
        backend
            .create_chat("s-dispatch", "client-chosen", &params)
            .await
            .expect("the fork lands on the requested id");

        // The same id used twice must be refused, not silently truncated over
        // the journal that already lives there.
        let again = backend
            .create_chat("s-dispatch", "client-chosen", &params)
            .await;
        assert!(
            again.is_err(),
            "a colliding chat id must not overwrite the existing journal"
        );
        uninstall();
    }

    /// `moveChat{newSession}` re-homes the journal wholesale (#876): the
    /// whole chain lands on a fresh session id, the source session retires
    /// as archived, and the result names the new home. A `session`
    /// destination is refused with the one-journal-one-session reason.
    #[tokio::test(flavor = "multi_thread")]
    async fn move_chat_rehomes_the_journal_to_a_new_session() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        // A richer source than the fork fixture's: a completed turn with its
        // opening rows, so the re-homed fold holds a settled turn.
        super::seed_session(
            "s-move",
            "s-move",
            "/work/src",
            vec![
                ("m-start", super::turn_start()),
                ("m-user", super::user("move me")),
                ("m-finish", super::turn_finish()),
            ],
        )
        .await;
        manox_agent::thread_store::global().with_mut(|s| s.insert_summary_for_test("s-move", None));
        let source = "s-move".to_string();

        let result = backend
            .move_chat(&ahp_types::commands::MoveChatParams {
                channel: chat::uri(&source),
                meta: None,
                destination: ahp_types::commands::ChatMoveDestination::NewSession(
                    ahp_types::commands::ChatMoveToNewSessionDestination {},
                ),
            })
            .await
            .expect("the re-home lands");
        let new_session = session::id(&result.session).expect("the result names a session");
        assert_ne!(new_session, source, "the move mints a fresh session id");
        let new_state = backend
            .chat_state(new_session)
            .await
            .expect("the re-homed chat is foldable on its new id");
        assert!(
            !new_state.turns.is_empty(),
            "the whole chain moved with the chat"
        );
        let archived = manox_agent::thread_store::global().with_mut(|s| {
            s.summary_by_id(&source)
                .map(|row| row.archived)
                .unwrap_or(false)
        });
        assert!(archived, "the source session retires as moved");

        // A `session` destination is the merge manox cannot do: one journal
        // is one session, and merging two journals is not a row-level
        // operation. The refusal names the alternative.
        let refused = backend
            .move_chat(&ahp_types::commands::MoveChatParams {
                channel: chat::uri(new_session),
                meta: None,
                destination: ahp_types::commands::ChatMoveDestination::Session(
                    ahp_types::commands::ChatMoveToSessionDestination {
                        session: session::uri("elsewhere"),
                        after: None,
                    },
                ),
            })
            .await;
        assert!(
            matches!(&refused, Err(e) if matches!(e, manox_ahp::error::HostError::Unimplemented(reason)
                if reason.contains("one journal is one session"))),
            "the merge destination is refused with the architecture reason: {refused:?}"
        );
        uninstall();
    }

    /// A session with a live turn is not movable (#887): the move retires
    /// the source, and retiring a running engine's journal is the divergence
    /// the write-lease model exists to prevent. The refusal is a Conflict
    /// that names the condition.
    #[tokio::test(flavor = "multi_thread")]
    async fn move_chat_refuses_a_session_with_a_live_turn() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let source = seed_fork_source().await;
        // A live turn is the store's `is_running` bit — the same fact the
        // dispatch path consults.
        manox_agent::thread_store::global().with_mut(|s| s.mark_running(&source));

        let refused = backend
            .move_chat(&ahp_types::commands::MoveChatParams {
                channel: chat::uri(&source),
                meta: None,
                destination: ahp_types::commands::ChatMoveDestination::NewSession(
                    ahp_types::commands::ChatMoveToNewSessionDestination {},
                ),
            })
            .await;
        assert!(
            matches!(&refused, Err(manox_ahp::error::HostError::Conflict(reason))
                if reason.contains("live turn")),
            "a running session refuses the move as a Conflict: {refused:?}"
        );
        uninstall();
    }

    /// A `sideChat` keeps its source out of the visible history — a policy the
    /// journal has no row for, so it is refused rather than faked as a fork.
    #[tokio::test(flavor = "multi_thread")]
    async fn create_chat_refuses_a_side_chat_rather_than_faking_one() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let params = ahp_types::commands::CreateChatParams {
            channel: session::uri("s-dispatch"),
            meta: None,
            chat: chat::uri("side-1"),
            initial_message: None,
            source: Some(ahp_types::commands::ChatSource::SideChat(
                ahp_types::commands::SideChatSource {
                    chat: chat::uri("s-dispatch"),
                    turn_id: "t-1".to_string(),
                    selection: None,
                },
            )),
            working_directories: None,
        };
        assert!(
            backend
                .create_chat("s-dispatch", "side-1", &params)
                .await
                .is_err()
        );
        uninstall();
    }

    /// A seeded source session with one completed turn, for the fork tests.
    ///
    /// The fork reads the source journal off disk, so the fixture is a real
    /// `.jsonl` under the store's sessions dir rather than an in-memory state.
    async fn seed_fork_source() -> String {
        super::seed_session(
            "s-source",
            "s-source",
            "/work/src",
            vec![
                ("e-user", super::user("hi")),
                ("e-turn", super::turn_finish()),
            ],
        )
        .await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-source", None));
        "s-source".to_string()
    }

    /// An `x-manox` command the runtime performs reaches its intent; one it
    /// only declares answers `-32080` rather than pretending to work.
    #[tokio::test(flavor = "multi_thread")]
    async fn extension_commands_split_performed_from_declared() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let params = json!({"channel": session::uri("s-dispatch"), "instructions": "tighten"});
        assert_eq!(
            backend
                .extension(manox_ahp::ext::commands::COMPACT, &params)
                .await
                .expect("compact is performed"),
            serde_json::Value::Null
        );

        // An undeclared name answers "unsupported" rather than pretending: a
        // client that guessed a method this build does not serve learns so.
        let err = backend
            .extension("x-manox/notAServedCommand", &params)
            .await
            .expect_err("an unserved name is refused");
        assert_eq!(err.code(), manox_ahp::codes::X_MANOX_UNSUPPORTED);

        // Every DECLARED command must be performed by this build: the
        // declaration is a promise, and a client cannot tell a promise the host
        // breaks from one it never made. This is the gate that keeps the two
        // lists from drifting — the drift is what let five commands sit in the
        // declaration with nothing behind them.
        //
        // "Performed" means the runtime reached its own params validation, not
        // that these *borrowed* params happened to satisfy it: `InvalidParams`
        // is it working. `Unimplemented` is the tell for a name with nothing
        // behind it.
        for command in manox_ahp::ext::commands::ALL {
            if let Err(error) = backend.extension(command, &params).await {
                assert_ne!(
                    error.code(),
                    manox_ahp::codes::X_MANOX_UNSUPPORTED,
                    "declared command {command} has nothing behind it"
                );
            }
        }

        // A session-scoped command on a non-session channel is a client bug.
        let wrong = json!({"channel": chat::uri("s-dispatch")});
        assert!(
            backend
                .extension(manox_ahp::ext::commands::COMPACT, &wrong)
                .await
                .is_err()
        );
        uninstall();
    }

    /// A rename is real work, not a fold-and-forget: the session's title
    /// actually changes, and a blank title is refused instead of echoed (an
    /// echo would fold an empty name while the session kept its old one).
    #[tokio::test(flavor = "multi_thread")]
    async fn title_changed_renames_the_session() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        // A rename is only durable against a session that has a journal, so the
        // happy path needs one (the refusal case is its own test below).
        let session_file = core_journal("s-dispatch");
        std::fs::create_dir_all(session_file.parent().unwrap()).unwrap();
        std::fs::write(
            &session_file,
            "{\"type\":\"session\",\"version\":4,\"id\":\"s-dispatch\",\
         \"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/p\",\
         \"metadata\":{\"host\":\"manox\"}}\n",
        )
        .unwrap();
        manox_agent::thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-dispatch", None);
            s.note_session_path("s-dispatch", &session_file);
        });

        let action =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "  a better name  ".to_string(),
            });
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let stored = manox_agent::thread_store::global().read(|s| {
            s.summary_by_id("s-dispatch")
                .map(|row| row.display_title().to_string())
        });
        assert_eq!(
            stored.as_deref(),
            Some("a better name"),
            "the rename lands, trimmed"
        );

        let blank =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "   ".to_string(),
            });
        assert!(
            matches!(
                backend
                    .dispatch(&session::uri("s-dispatch"), &blank, &origin())
                    .await,
                DispatchOutcome::Rejected(_)
            ),
            "a blank title must not be echoed as accepted"
        );
        uninstall();
    }

    /// A scripted engine that records the intents a dispatch reaches.
    ///
    /// The mappings below matter because their failure is *silent*: a
    /// confirmation that never settles leaves a turn parked forever, and a
    /// cancelled turn that never cancels keeps running. Asserting the dispatch
    /// outcome alone would not catch either — the outcome is `Accepted` even
    /// if the intent is dropped on the floor — so this records the calls.
    #[derive(Default)]
    struct RecordingEngine {
        cancelled: std::sync::atomic::AtomicUsize,
        /// Every prompt the facade handed to a run, in order.
        prompts: parking_lot::Mutex<Vec<String>>,
        /// The origin pinned on each run, in `prompts` order (`None` when
        /// the facade pinned nothing).
        run_origins: parking_lot::Mutex<Vec<Option<String>>>,
        questions: parking_lot::Mutex<Vec<(String, String)>>,
        auth: parking_lot::Mutex<Vec<(String, bool)>>,
        cwds: parking_lot::Mutex<Vec<std::path::PathBuf>>,
        steers: parking_lot::Mutex<Vec<String>>,
    }

    impl RecordingEngine {
        fn question_ids(&self) -> Vec<String> {
            self.questions
                .lock()
                .iter()
                .map(|(id, _)| id.clone())
                .collect()
        }
        fn auth_verdicts(&self) -> Vec<(String, bool)> {
            self.auth.lock().clone()
        }
        /// The steer ids the server threaded through (the engine records the
        /// facade's `steer` argument, which carries the client's id).
        fn steer_ids(&self) -> Vec<String> {
            self.steers.lock().clone()
        }
        fn run_origins(&self) -> Vec<Option<String>> {
            self.run_origins.lock().clone()
        }
    }

    impl manox_agent::thread_engine::ThreadEngine for RecordingEngine {
        fn is_running(&self) -> bool {
            false
        }
        fn history(&self) -> Vec<manox_agent::db::HistoryEntry> {
            Vec::new()
        }
        // `ThreadHandle::cancel` reaches the engine through `abort`.
        fn abort(&self) {
            self.cancelled
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        fn respond_question(&self, id: &str, outcome: manox_agent::questions::AskOutcome) {
            self.questions
                .lock()
                .push((id.to_string(), format!("{outcome:?}")));
        }
        fn respond_tool_authorization(
            &self,
            id: &str,
            response: manox_agent::permission::ToolAuthorizationResponse,
        ) {
            let allowed = matches!(
                response,
                manox_agent::permission::ToolAuthorizationResponse::Decision(
                    manox_agent::permission::PermissionDecision::AllowOnce
                )
            );
            self.auth.lock().push((id.to_string(), allowed));
        }
        fn set_cwd(&self, path: std::path::PathBuf) {
            self.cwds.lock().push(path);
        }
        fn request_token_usage(
            &self,
        ) -> std::collections::HashMap<String, manox_agent::language_model::TokenUsage> {
            std::collections::HashMap::new()
        }
        fn model(&self) -> Option<manox_harness::types::Model> {
            None
        }
        fn run(&self, prompt: String, _content: Vec<manox_harness::types::ContentBlock>) {
            self.prompts.lock().push(prompt);
        }
        fn run_with_origin(
            &self,
            prompt: String,
            content: Vec<manox_harness::types::ContentBlock>,
            origin: Option<String>,
            _accepted_entry: Option<String>,
            _ui: Option<manox_harness::session::UserEntryUi>,
        ) {
            self.run_origins.lock().push(origin);
            self.run(prompt, content);
        }
        fn steer(
            &self,
            _prompt: String,
            _content: Vec<manox_harness::types::ContentBlock>,
            origin: Option<String>,
        ) -> String {
            let id = origin.unwrap_or_default();
            self.steers.lock().push(id.clone());
            id
        }
        fn cancel_steer(&self, _id: &str) -> bool {
            false
        }
        fn set_model(&self, _model: manox_harness::types::Model) {}
        fn set_thinking_level(&self, _level: Option<String>) {}
        fn open_session(&self, _path: std::path::PathBuf) {}
        fn active_session_path(&self) -> Option<std::path::PathBuf> {
            None
        }
        fn session_list(&self) -> Vec<manox_agent::db::ThreadSummary> {
            Vec::new()
        }
    }

    /// Poll `condition` to a deadline, yielding to the runtime between checks.
    ///
    /// The watcher and the drain run on the agent runtime, so a test that
    /// asserts on their effect has to wait for a task it does not own; a bare
    /// sleep would either be flaky or needlessly slow.
    async fn await_until(condition: impl Fn() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !condition() {
            assert!(
                std::time::Instant::now() < deadline,
                "condition never became true"
            );
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
    }

    /// Attach a recording engine to the fixture's session.
    fn attach_engine(server: &Arc<AgentServer>) -> Arc<RecordingEngine> {
        let engine = Arc::new(RecordingEngine::default());
        let (_tx, rx) = tokio::sync::mpsc::unbounded_channel();
        server.set_session_engine_for_test("s-dispatch", engine.clone(), rx);
        engine
    }

    /// A sub-agent child's chat channel subscribes without its session
    /// channel, and declares its lineage while doing it.
    ///
    /// The drill-down attaches the child by run id; the child is not a
    /// sidebar session (no store row, no live engine in this process), so
    /// the resolution may not depend on a list scan or on the session
    /// channel having been subscribed first — the journal on disk is the
    /// fact, and `thread_of_session` now reads it. The snapshot is also
    /// where the reverse half of the lineage pair lives: the child chat
    /// names the tool call that spawned it and is read-only to the user.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_child_chats_channel_subscribes_on_its_own_journal() {
        let _guards = install();
        let id = format!("sub-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let cwd_string = cwd.to_string_lossy().into_owned();
        let path = core_journal(&id);
        let storage = JsonlSessionStorage::create(
            &path,
            manox_harness::session::jsonl::JsonlSessionMetadata {
                id: id.clone(),
                cwd: cwd_string,
                created_at: stamp(),
                parent_session_path: None,
                metadata: Some(json!({
                    "subagent": { "parent": "s-parent", "toolCallId": "tu_1" }
                })),
            },
        )
        .await
        .unwrap();
        manox_harness::session::Session::new(storage)
            .append_entries(vec![with_chain("e-1", None, user("child prompt"))])
            .await
            .unwrap();

        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let transport = runtime.inproc();
        let client = ahp::Client::connect(transport, ahp::ClientConfig::default())
            .await
            .expect("client connects");
        client
            .initialize(
                "probe".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes");
        let (result, _sub) = client
            .subscribe(manox_ahp::channels::chat::uri(&id))
            .await
            .expect("a child chat subscribes off its own journal");
        let snapshot = result.snapshot.expect("the child chat answers a snapshot");
        let ahp_types::state::SnapshotState::Chat(state) = &snapshot.state else {
            panic!("the child chat's snapshot is a chat state: {snapshot:?}");
        };
        assert!(
            matches!(
                state.origin,
                Some(ahp_types::state::ChatOrigin::Tool { .. })
            ),
            "the child chat declares its lineage: {:?}",
            state.origin
        );
        assert_eq!(
            state.interactivity,
            Some(ahp_types::state::ChatInteractivity::ReadOnly),
            "a worker chat is read-only"
        );
        uninstall();
    }

    /// `chat/inputCompleted` must settle the parked question card. A dropped
    /// settle is silent: the card stays up and the turn never resumes.
    #[tokio::test(flavor = "multi_thread")]
    async fn input_completed_settles_the_question_card() {
        let _guards = install();
        let (server, backend) = fixture().await;
        let engine = attach_engine(&server);

        let action =
            StateAction::ChatInputCompleted(ahp_types::actions::ChatInputCompletedAction {
                request_id: "auth-q1".to_string(),
                response: ahp_types::state::ChatInputResponseKind::Accept,
                answers: None,
            });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        assert_eq!(
            engine.question_ids(),
            vec!["auth-q1".to_string()],
            "the card is settled under the id the request was surfaced with"
        );
        uninstall();
    }

    /// `chat/turnCancelled` must reach the engine's cancel. A dropped cancel is
    /// silent: the UI says stopped while the turn keeps running.
    #[tokio::test(flavor = "multi_thread")]
    async fn turn_cancelled_reaches_the_engine_cancel() {
        let _guards = install();
        let (server, backend) = fixture().await;
        let engine = attach_engine(&server);

        let action = StateAction::ChatTurnCancelled(ahp_types::actions::ChatTurnCancelledAction {
            turn_id: "t-1".to_string(),
            duration: 5,
            meta: None,
        });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        assert_eq!(
            engine.cancelled.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "the running turn is cancelled exactly once"
        );
        uninstall();
    }

    /// `session/workingDirectorySet` must reach the engine's cwd. A dropped one
    /// is silent *and* dangerous: every later tool call would be fenced against
    /// the wrong root.
    ///
    /// Identity never follows the directory: both interaction states move the
    /// cwd in place and synchronously under the same session id. The
    /// not-yet-interacted leg is asserted first (the previous model handed
    /// that one to a successor session on a spawned task), then the
    /// interacted leg.
    #[tokio::test(flavor = "multi_thread")]
    async fn working_directory_set_reaches_the_engine_cwd() {
        let _guards = install();
        let (server, backend) = fixture().await;
        let engine = attach_engine(&server);

        let action = StateAction::SessionWorkingDirectorySet(
            ahp_types::actions::SessionWorkingDirectorySetAction {
                directory: "file:///work/granted".to_string(),
            },
        );
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        assert_eq!(
            engine.cwds.lock().clone(),
            vec![std::path::PathBuf::from("/work/granted")],
            "a blank session relocates in place: the new root reaches the engine's fence"
        );
        assert!(
            server.ahp_inner().session_thread("s-dispatch").is_some(),
            "the session keeps its id — no successor is minted"
        );

        if let Some(thread) = server.ahp_inner().session_thread("s-dispatch") {
            thread.with_mut(|t| t.insert_user_message_with_ui_metadata("first".into(), None));
        }
        let again = StateAction::SessionWorkingDirectorySet(
            ahp_types::actions::SessionWorkingDirectorySetAction {
                directory: "file:///work/granted-later".to_string(),
            },
        );
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &again, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        assert_eq!(
            engine.cwds.lock().clone(),
            vec![
                std::path::PathBuf::from("/work/granted"),
                std::path::PathBuf::from("/work/granted-later"),
            ],
            "an interacted session moves its working directory in place"
        );

        // A non-file URI cannot name a grant, and must not be accepted as one.
        let bogus = StateAction::SessionWorkingDirectorySet(
            ahp_types::actions::SessionWorkingDirectorySetAction {
                directory: "https://example.com/dir".to_string(),
            },
        );
        assert!(matches!(
            backend
                .dispatch(&session::uri("s-dispatch"), &bogus, &origin())
                .await,
            DispatchOutcome::Rejected(_)
        ));
        assert_eq!(engine.cwds.lock().len(), 2, "the bogus grant never landed");
        uninstall();
    }

    /// A confirmation's verdict must reach the engine as the user's decision —
    /// both directions, since a deny that arrives as an allow is the worst
    /// possible silent failure.
    #[tokio::test(flavor = "multi_thread")]
    async fn tool_call_verdicts_reach_the_engine_both_ways() {
        let _guards = install();
        let (server, backend) = fixture().await;
        let engine = attach_engine(&server);

        for (auth_id, approved) in [("auth-allow", true), ("auth-deny", false)] {
            let mut meta = JsonObject::new();
            meta.insert("x-manox".to_string(), json!({"authId": auth_id}));
            let action = StateAction::ChatToolCallConfirmed(ChatToolCallConfirmedAction {
                turn_id: "t-1".to_string(),
                tool_call_id: format!("call-{auth_id}"),
                meta: Some(meta),
                approved,
                confirmed: None,
                reason: None,
                edited_tool_input: None,
                user_suggestion: None,
                reason_message: None,
                selected_option_id: None,
            });
            assert_eq!(
                backend
                    .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                    .await,
                DispatchOutcome::Accepted
            );
        }
        assert_eq!(
            engine.auth_verdicts(),
            vec![
                ("auth-allow".to_string(), true),
                ("auth-deny".to_string(), false),
            ],
        );
        uninstall();
    }

    /// `chat/pendingMessageSet` must park the steer under the id the client
    /// chose — that id is what the journal row and the echo retirement share,
    /// so a mismatch would leave a phantom pending message behind.
    ///
    /// The injection's consumption receipt rides the outcome
    /// (`AcceptedThen`), not a mid-dispatch publish: the router echoes the
    /// accepted Set first, so the removal folds against the slot the echo
    /// filled instead of NoOp-ing against an empty one (dspo/manox#945).
    #[tokio::test(flavor = "multi_thread")]
    async fn pending_message_set_parks_the_steer_under_its_id() {
        let _guards = install();
        let (server, backend) = fixture().await;
        let engine = attach_engine(&server);
        // A turn must be in flight for the facade to steer rather than send a
        // fresh prompt, and the flag that decides is the *facade's*, not the
        // engine's.
        if let Some(thread) = server.ahp_inner().session_thread("s-dispatch") {
            thread.with_mut(|t| t.set_running_for_test(true));
        }

        let action =
            StateAction::ChatPendingMessageSet(ahp_types::actions::ChatPendingMessageSetAction {
                kind: ahp_types::state::PendingMessageKind::Steering,
                id: "steer-1".to_string(),
                message: user_message("change course"),
            });
        assert_eq!(
            backend
                .dispatch(&chat::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::AcceptedThen(vec![StateAction::ChatPendingMessageRemoved(
                ChatPendingMessageRemovedAction {
                    kind: PendingMessageKind::Steering,
                    id: "steer-1".to_string(),
                }
            )]),
            "an injected steer is consumed by the running turn: the removal follows the echo"
        );
        // The injected steer carries the client's id through to the engine.
        let steer_ids = engine.steer_ids();
        assert_eq!(
            steer_ids,
            vec!["steer-1".to_string()],
            "the steer id is threaded, not re-minted"
        );

        // The receipt has to say the text went into the RUNNING turn, because
        // that is what the host keys the pending-message removal off: AHP clears
        // `steeringMessage` only on a matching removal, so a receipt that hides
        // the difference leaves the client rendering a steer whose text is
        // already in the transcript.
        let receipt = server
            .ahp_inner()
            .steer(
                "s-dispatch",
                "steer-2".to_string(),
                "keep going".to_string(),
                Vec::new(),
                None,
            )
            .expect("a steer into a running turn is accepted");
        assert_eq!(
            receipt["injected"],
            serde_json::json!(true),
            "a steer into a running turn reports that it was injected: {receipt}"
        );
        assert_eq!(receipt["message_id"], serde_json::json!("steer-2"));

        // And a steer with no turn running reports the opposite: it opens a
        // turn of its own, so its pending entry is carried by that turn rather
        // than cleared.
        server
            .ahp_inner()
            .session_thread("s-dispatch")
            .expect("live session")
            .with_mut(|t| t.set_running_for_test(false));
        let opened = server
            .ahp_inner()
            .steer(
                "s-dispatch",
                "steer-3".to_string(),
                "start fresh".to_string(),
                Vec::new(),
                None,
            )
            .expect("a steer with no turn running opens one");
        assert_eq!(
            opened["injected"],
            serde_json::json!(false),
            "a steer that opens its own turn is not an injection: {opened}"
        );
        // The woken run carries the steer id as its origin: that is what
        // lands on the opening user row, so the projection's `turnStarted`
        // names the steer (`queuedMessageId`) and the client retires it by
        // id rather than by matching row text (#945). A steer dispatched to
        // an idle session is otherwise indistinguishable from a submit whose
        // row carries no client id.
        assert_eq!(
            engine.prompts.lock().as_slice(),
            ["start fresh"],
            "the idle steer ran as its own turn"
        );
        assert_eq!(
            engine.run_origins(),
            vec![Some("steer-3".to_string())],
            "the woken run is pinned to the steer id"
        );

        // A bodyless steer starts no run and must not leave the pin armed:
        // the next run the facade starts on its own carries no origin.
        server
            .ahp_inner()
            .session_thread("s-dispatch")
            .expect("live session")
            .with_mut(|t| t.set_running_for_test(false));
        let empty = server
            .ahp_inner()
            .steer(
                "s-dispatch",
                "steer-4".to_string(),
                "   ".to_string(),
                Vec::new(),
                None,
            )
            .expect("a bodyless steer is accepted");
        assert_eq!(empty["injected"], serde_json::json!(false));
        assert_eq!(
            engine.prompts.lock().len(),
            1,
            "a bodyless steer starts no run"
        );
        server
            .ahp_inner()
            .session_thread("s-dispatch")
            .expect("live session")
            .with_mut(|t| {
                t.insert_user_message_with_content_and_ui_metadata(
                    vec![manox_agent::language_model::MessageContent::Text(
                        "unpinned".to_string(),
                    )],
                    None,
                );
                t.run_turn();
            });
        assert_eq!(
            engine.run_origins(),
            vec![Some("steer-3".to_string()), None],
            "the bodyless steer left no origin behind for the next run to inherit"
        );
        uninstall();
    }

    /// `session/isArchivedChanged` must move the row's archived bit. A dropped
    /// archive is silent: the sidebar keeps showing a session the client was
    /// told is gone.
    #[tokio::test(flavor = "multi_thread")]
    async fn is_archived_changed_moves_the_row() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-dispatch", None));

        let action = StateAction::SessionIsArchivedChanged(
            ahp_types::actions::SessionIsArchivedChangedAction { is_archived: false },
        );
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let archived = manox_agent::thread_store::global()
            .read(|s| s.summary_by_id("s-dispatch").map(|row| row.archived));
        assert_eq!(
            archived,
            Some(false),
            "unarchiving the seeded row is a real, observable state change"
        );
        uninstall();
    }

    /// The rename's **durable** half: the journal row, which is the only route
    /// the AHP face takes.
    ///
    /// The in-memory summary is not the contract. The AHP translator reads the
    /// journal, while the live `TitleChanged` event sits on `translate.rs`'s
    /// `Skip` list — so a rename that only flipped the summary would pass a
    /// summary-only assertion and still be invisible to every client following
    /// the session. This is the client-visibility hole, pinned.
    ///
    /// A **unique session id** is load-bearing: engine routes are a
    /// process-global map keyed by thread id (`engine::engine_routes`), so
    /// reusing the shared fixture's `s-dispatch` would route this append to
    /// whatever actor an earlier test registered for that id and the row would
    /// never be written.
    #[tokio::test(flavor = "multi_thread")]
    async fn title_changed_appends_the_journal_row() {
        let _guards = install();
        let session_id = format!("s-title-{}", uuid::Uuid::new_v4().simple());
        let session_file = core_journal(&session_id);
        std::fs::create_dir_all(session_file.parent().unwrap()).unwrap();
        // The store's cold append (no live engine drives this session) writes to
        // an existing journal, opened through its header row.
        std::fs::write(
            &session_file,
            format!(
                "{{\"type\":\"session\",\"version\":4,\"id\":\"{session_id}\",\
             \"timestamp\":\"2026-01-01T00:00:00Z\",\"cwd\":\"/p\",\
             \"metadata\":{{\"host\":\"manox\"}}}}\n"
            ),
        )
        .unwrap();

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(session_id.clone()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");
        manox_agent::thread_store::global().with_mut(|s| {
            s.insert_summary_for_test(&session_id, None);
            s.note_session_path(&session_id, &session_file);
        });

        let action =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "durable name".to_string(),
            });
        assert_eq!(
            backend
                .dispatch(&session::uri(&session_id), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        let mut titles: Vec<String> = Vec::new();
        for _ in 0..500 {
            let storage = manox_harness::session::jsonl::JsonlSessionStorage::open(&session_file)
                .await
                .expect("session file opens");
            titles = storage
                .journal_range(0, u64::MAX)
                .await
                .expect("journal reads")
                .into_iter()
                .filter_map(|record| match record.entry {
                    manox_harness::session::Event::Title { title, .. } => Some(title),
                    _ => None,
                })
                .collect();
            if !titles.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        assert_eq!(
            titles,
            vec!["durable name".to_string()],
            "the rename must land a journal title row, not only the summary"
        );
        uninstall();
    }

    /// The two refusal reasons are distinct, and the blank one is the one a
    /// client can act on.
    ///
    /// A rename fails for two unrelated causes — an empty title (the client's
    /// fault) and a title that cannot be made durable (the environment's) — and
    /// a two-valued return reported the second as the first, so a client asking
    /// to rename to a perfectly good string was told its title was blank. This
    /// pins the blank reason here; the undurable one is pinned at the store,
    /// where it can be produced deterministically (`rename_thread`'s own test),
    /// because whether a live engine route exists is process-global state this
    /// suite cannot control.
    #[tokio::test(flavor = "multi_thread")]
    async fn title_changed_refusal_names_the_blank_title() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-dispatch", None));

        let action =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "   ".to_string(),
            });
        match backend
            .dispatch(&session::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => assert!(
                reason.contains("blank"),
                "a blank title names itself as the cause: {reason}"
            ),
            other => panic!("a blank title must be refused, got {other:?}"),
        }

        // An unknown session is its own reason again, not "blank".
        let unknown =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "fine".to_string(),
            });
        match backend
            .dispatch(&session::uri("s-absent-entirely"), &unknown, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => assert!(
                reason.contains("unknown session"),
                "an unknown session names itself: {reason}"
            ),
            other => panic!("an unknown session must be refused, got {other:?}"),
        }
        uninstall();
    }

    /// A brand-new session must be seedable before any list refresh has scanned
    /// its file.
    ///
    /// `createSession` seeds the session it just created, and its store row only
    /// appears once a refresh scans the new file. Requiring that row made the
    /// host answer `session not found` for the session it had itself created —
    /// and it is the very next step of the same request, so the command failed
    /// on its own subject. The empty state is what such a session is.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_session_seeds_before_its_store_row_exists() {
        let _guards = install();
        let session_id = format!("s-fresh-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(session_id.clone()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");

        // No store row was inserted: this is the state `createSession` seeds in.
        let seeded = backend.session_state(&session_id).await;
        assert!(
            seeded.is_some(),
            "a fresh session seeds from an empty state, not `None`"
        );
        assert_eq!(
            seeded.unwrap().default_chat.as_deref(),
            Some(chat::uri(&session_id).as_str()),
            "the fresh session's active pointer is itself"
        );
        uninstall();
    }

    /// A session the client created is addressable by the id it chose, and a
    /// rename on it reports the truth about durability.
    ///
    /// Two defects met here. `createSession` seeds what it just created, and a
    /// fresh session's store row only appears after a list refresh scans its
    /// new file — so the seed must tolerate the missing row (it answered
    /// `session not found` for the session it had itself created). The rename
    /// then hit the same gap from the other side: the store knows the session by
    /// path (the create path notes it) but has no summary row, which the store
    /// read as "unknown session".
    ///
    /// The remaining refusal is correct and is the point: a fresh session's
    /// `.jsonl` materializes lazily at its first turn, so until then the rename
    /// has no journal to be durable in — and saying so is the honest answer.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_created_session_is_addressable_and_reports_durability() {
        let _guards = install();
        let id = format!("s-created-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let params = ahp_types::commands::CreateSessionParams {
            channel: session::uri(&id),
            meta: None,
            provider: None,
            working_directories: Some(vec!["file:///tmp".to_string()]),
            config: None,
            active_client: None,
            progress_token: None,
        };
        backend.create_session(&id, &params).await.expect("creates");
        assert!(
            server.ahp_inner().session_thread(&id).is_some(),
            "the runtime addresses the session by the client's chosen id"
        );
        assert!(
            backend.chat_state(&id).await.is_some(),
            "the AHP chat channel resolves for the created session"
        );

        let action =
            StateAction::SessionTitleChanged(ahp_types::actions::SessionTitleChangedAction {
                title: "created rename".to_string(),
            });
        match backend
            .dispatch(&session::uri(&id), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => assert!(
                reason.contains("not writable"),
                "the reason is durability, not identity: {reason}"
            ),
            DispatchOutcome::Accepted => {
                // Acceptable only when the journal really exists — an accepted
                // rename must have a durable row behind it, and a live engine
                // route alone is not that (a queued append to an engine that
                // never opened a file is dropped without a trace).
                assert!(
                    core_journal(&id).exists(),
                    "an accepted rename must have a journal behind it"
                );
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        uninstall();
    }

    /// The claim table on the wire, one arm per test: the id the answer
    /// carries is the id the client drives, and the guard arms refuse
    /// instead of opening something else.
    fn create_params(id: &str, cwd: Option<&str>) -> ahp_types::commands::CreateSessionParams {
        ahp_types::commands::CreateSessionParams {
            channel: session::uri(id),
            meta: None,
            provider: None,
            working_directories: cwd.map(|dir| vec![format!("file://{dir}")]),
            config: None,
            active_client: None,
            progress_token: None,
        }
    }

    /// A retry of the client's own create drives the session it already
    /// owns: the same id answers, the journal is never re-minted, and the
    /// restore lands on the materialized conversation. Minting a second log
    /// for one intent is the double-row accident the claim exists to
    /// prevent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_retried_create_restores_the_session_it_already_owns() {
        let _guards = install();
        let id = format!("s-retry-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let cwd_string = cwd.to_string_lossy().into_owned();
        seed_session(&id, &id, &cwd_string, vec![("e-1", user("first prompt"))]).await;

        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        backend
            .create_session(&id, &create_params(&id, Some(&cwd_string)))
            .await
            .expect("the retry drives the id it already owns");
        assert!(
            server.ahp_inner().session_thread(&id).is_some(),
            "the retry restored the materialized session"
        );
        assert!(
            core_journal(&id).exists(),
            "the retry never re-minted over the journal"
        );
        uninstall();
    }

    /// A materialized session lives where it was created: a create naming
    /// another directory is an explicit conflict — never a silent redirect,
    /// never a fresh session over the id.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_naming_another_directory_is_an_explicit_conflict() {
        let _guards = install();
        let id = format!("s-conflict-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let cwd_string = cwd.to_string_lossy().into_owned();
        seed_session(&id, &id, &cwd_string, vec![("e-1", user("first prompt"))]).await;

        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let err = backend
            .create_session(&id, &create_params(&id, Some("/definitely/elsewhere")))
            .await
            .expect_err("a create naming another directory is refused");
        assert!(
            format!("{err:?}").contains("lives in"),
            "the conflict names both directories: {err:?}"
        );
        assert!(
            server.ahp_inner().session_thread(&id).is_none(),
            "the refusal opens nothing"
        );
        uninstall();
    }

    /// A subagent session belongs to its parent's run: the claim refuses it
    /// outright, however the client learned the id. Without the ownership
    /// guard a create would open the child's journal as a user session and
    /// let a client drive a run's private log.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_subagent_session_cannot_be_claimed() {
        let _guards = install();
        let id = format!("sub-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let cwd_string = cwd.to_string_lossy().into_owned();
        // The child journal the spawn writes: lineage in the header metadata.
        let path = core_journal(&id);
        let storage = JsonlSessionStorage::create(
            &path,
            manox_harness::session::jsonl::JsonlSessionMetadata {
                id: id.clone(),
                cwd: cwd_string.clone(),
                created_at: stamp(),
                parent_session_path: None,
                metadata: Some(json!({
                    "subagent": { "parent": "s-parent", "toolCallId": "tu_1" }
                })),
            },
        )
        .await
        .unwrap();
        drop(storage);

        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let err = backend
            .create_session(&id, &create_params(&id, Some(&cwd_string)))
            .await
            .expect_err("a subagent session is never claimed");
        assert!(
            format!("{err:?}").contains("cannot be claimed"),
            "the refusal names the ownership: {err:?}"
        );
        assert!(
            server.ahp_inner().session_thread(&id).is_none(),
            "the refusal opens nothing"
        );
        uninstall();
    }

    /// The chat channel of a live-but-blank session must resolve on the wire.
    ///
    /// A claim (`createSession`) writes nothing durable — the journal
    /// materializes lazily at the first turn — so every durable leg of
    /// `thread_of_session` (the registry's active pointer, the journal
    /// header's thread stamp, the store row) misses for the session the host
    /// itself just created. `ensure_chat` consulted only those legs, so the
    /// client's chat subscribe answered `not found` and the session's first
    /// `ChatTurnStarted` dispatch was rejected before the runtime ever saw
    /// it — a silent black hole for the first message of every fresh
    /// session. The live session table is a first-class leg now (backend
    /// `session_state_for_chat`); this drives the same wire path the client
    /// drove (subscribe on `ahp-chat:/<id>`), not the seed's own seam.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_blank_claimed_sessions_chat_channel_answers_on_the_wire() {
        let _guards = install();
        let id = format!("s-blank-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(id.clone()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");
        assert!(
            !core_journal(&id).exists(),
            "the claim materializes nothing: this is the state under test"
        );

        let transport = runtime.inproc();
        let client = ahp::Client::connect(transport, ahp::ClientConfig::default())
            .await
            .expect("client connects");
        client
            .initialize(
                "probe".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes");
        let (result, _sub) = client
            .subscribe(manox_ahp::channels::chat::uri(&id))
            .await
            .expect("a live blank session's chat channel subscribes");
        assert!(
            result.snapshot.is_some(),
            "the empty chat answers a snapshot, not `not found`"
        );
        uninstall();
    }

    /// An open `run/started` whose host died folds settled on the cold seed.
    ///
    /// The roster entry is opened by `run/started` and closed by
    /// `run/settled`; a process that died mid-run leaves the pair unclosed, so
    /// a cold fold would list a sub-agent that can never finish — the phantom
    /// the turn-level settlement already clears, one level down. The live path
    /// reports a cancelled turn's in-flight runs as removals (#812), and the
    /// cold fold reports the same instead of inventing a settlement kind the
    /// journal never recorded.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_orphaned_run_folds_settled_on_the_cold_seed() {
        let _guards = install();
        seed_session(
            "s-orphanrun",
            "thread-orphanrun",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                (
                    "e3",
                    E::RunStarted {
                        id: String::new(),
                        parent_id: None,
                        timestamp: stamp(),
                        run_id: "sub-orphan".into(),
                        kind: "Explore".into(),
                        label: "survey the fold".into(),
                        child_session: "sub-orphan".into(),
                        tool_call_id: "tu_1".into(),
                        budgets: Default::default(),
                        depth: 1,
                        color: None,
                    },
                ),
                ("e4", turn_finish()),
                // No run/settled: the host that owed it died.
            ],
        )
        .await;
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let state = backend
            .chat_state("s-orphanrun")
            .await
            .expect("the cold seed answers");
        assert!(
            state
                .background_work
                .as_deref()
                .unwrap_or_default()
                .is_empty(),
            "an orphaned run folds settled: {:?}",
            state.background_work
        );
        uninstall();
    }

    /// The mirror: while the child's journal feed is registered the run is
    /// live, so the same fold keeps its roster entry — the synthesis must
    /// never clear work a running child can still settle.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_childs_run_stays_listed_on_the_cold_seed() {
        let _guards = install();
        seed_session(
            "s-liverun",
            "thread-liverun",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                (
                    "e3",
                    E::RunStarted {
                        id: String::new(),
                        parent_id: None,
                        timestamp: stamp(),
                        run_id: "sub-live".into(),
                        kind: "Explore".into(),
                        label: "survey the fold".into(),
                        child_session: "sub-live".into(),
                        tool_call_id: "tu_1".into(),
                        budgets: Default::default(),
                        depth: 1,
                        color: None,
                    },
                ),
                ("e4", turn_finish()),
            ],
        )
        .await;
        let (feed, _rx) = tokio::sync::broadcast::channel(8);
        let activation = manox_harness::subagent::feeds::mint_activation();
        manox_harness::subagent::feeds::register_child_feed("sub-live", &feed, activation);
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let state = backend
            .chat_state("s-liverun")
            .await
            .expect("the cold seed answers");
        let listed = state.background_work.as_deref().unwrap_or_default().len();
        manox_harness::subagent::feeds::remove_child_feed("sub-live", activation);
        assert_eq!(listed, 1, "a live child keeps its roster entry: {state:?}");
        uninstall();
    }

    /// A turn the journal shows as started but never settled is dead by
    /// construction on a cold read: the engine that owed the settlement
    /// died with its process, and nothing will ever complete it. The cold
    /// seed must fold the settlement itself (cancelled, "host exited") —
    /// restoring the turn as running left a phantom spinner no stop could
    /// clear (real-device round, 2026-10-20: a killed host's session
    /// re-opened showing InProgress forever).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_dead_hosts_open_turn_folds_settled_on_the_cold_seed() {
        let _guards = install();
        seed_session(
            "s-deadturn",
            "thread-dead",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                ("e3", delta("partial")),
                // No turn_finish: the process died mid-run.
            ],
        )
        .await;
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let state = backend
            .chat_state("s-deadturn")
            .await
            .expect("the cold seed answers");
        assert!(
            state.active_turn.is_none(),
            "a dead host's turn must not fold as running"
        );
        assert_eq!(state.turns.len(), 1, "the turn itself stays visible");
        assert_eq!(
            state.turns[0].state,
            TurnState::Cancelled,
            "the synthetic settlement reads as cancelled"
        );
        assert_eq!(
            state.status & SessionStatus::InProgress.bits(),
            0,
            "the chat status does not claim InProgress"
        );
        uninstall();
    }

    /// A turn another process is running must not fold as settled.
    ///
    /// The state root is shared: the cx CLI (or a second desktop) can be
    /// driving a journal this process only folds. The `turnStart` row's owner
    /// stamp is the documented way to tell a dead owner from one running
    /// elsewhere — the same stamp `x-manox/openTurn` serves to clients — so a
    /// cold fold that settles without consulting it cancels a live turn and
    /// contradicts the contract it hands clients.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_live_owners_open_turn_stays_open_on_the_cold_seed() {
        let _guards = install();
        let mut start = turn_start();
        if let E::TurnStart { owner, .. } = &mut start {
            *owner = Some(manox_harness::session::TurnOwner::for_current_process());
        }
        seed_session(
            "s-liveowner",
            "thread-liveowner",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", start),
                ("e3", delta("partial")),
                // No turn_finish: the owner is still running it.
            ],
        )
        .await;
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let state = backend
            .chat_state("s-liveowner")
            .await
            .expect("the cold seed answers");
        assert!(
            state.active_turn.is_some(),
            "a live owner's turn stays open across the cold seed"
        );
        assert_eq!(
            state.status & SessionStatus::InProgress.bits(),
            SessionStatus::InProgress.bits(),
            "the chat still reads InProgress"
        );
        uninstall();
    }

    /// Cancelling a cold session (journal on disk, no live engine in this
    /// process) must open it and answer Ok — the cancel is a no-op settle
    /// on the loaded thread. Refusing "unknown session" left a restored
    /// dead turn unstoppable (the client's stop surfaced the rejection).
    #[tokio::test(flavor = "multi_thread")]
    async fn cancelling_a_cold_restored_session_opens_it_instead_of_refusing() {
        let _guards = install();
        seed_session(
            "s-coldcancel",
            "thread-cold",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                ("e3", turn_finish()),
            ],
        )
        .await;
        // The scan is what teaches the store the id→path map on the real
        // device (verified live: a refreshed store resolves the cold id);
        // the test store's reconcile doesn't index direct file writes, so
        // the note lands the same mapping the established idiom uses.
        manox_agent::thread_store::global()
            .with_mut(|s| s.note_session_path("s-coldcancel", &core_journal("s-coldcancel")));
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let action = StateAction::ChatTurnCancelled(ahp_types::actions::ChatTurnCancelledAction {
            turn_id: "t-irrelevant".to_string(),
            duration: 0,
            meta: None,
        });
        match backend
            .dispatch(&chat::uri("s-coldcancel"), &action, &origin())
            .await
        {
            DispatchOutcome::Accepted => {}
            other => panic!("a cold session's cancel must open and settle, got {other:?}"),
        }
        assert!(
            server.ahp_inner().session_thread("s-coldcancel").is_some(),
            "the cancel's cold open loaded the session"
        );
        uninstall();
    }

    /// A cold session's `session/configChanged` must open it instead of
    /// refusing: the desktop's first model/approval change on a restored
    /// session died as `unknown session` while the client
    /// had already folded the change into its chips (real-device round).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cold_restored_sessions_config_write_opens_it_instead_of_refusing() {
        let _guards = install();
        let _registry = install_two_provider_registry();
        seed_session(
            "s-coldconfig",
            "thread-coldconfig",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                ("e3", turn_finish()),
            ],
        )
        .await;
        // The scan is what teaches the store the id→path map on the real
        // device; the test store's reconcile doesn't index direct file
        // writes, so the note lands the same mapping the established idiom
        // uses.
        manox_agent::thread_store::global()
            .with_mut(|s| s.note_session_path("s-coldconfig", &core_journal("s-coldconfig")));
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let mut config = JsonObject::new();
        config.insert(
            "model".to_string(),
            json!("okreg-anthropic/okreg-anthropic-model"),
        );
        config.insert("accessMode".to_string(), json!("full-access"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-coldconfig"), &action, &origin())
            .await
        {
            DispatchOutcome::Accepted => {}
            other => panic!("a cold session's config write must open and land, got {other:?}"),
        }
        // The open alone is not the fix: the write must land on the restored
        // thread's own config — the value the client's chip already shows.
        let thread = server
            .ahp_inner()
            .session_thread("s-coldconfig")
            .expect("the config write's cold open loaded the session");
        let (model, mode) = thread.read(|t| (t.model().map(|m| m.id.clone()), t.access_mode()));
        assert_eq!(
            model.as_deref(),
            Some("okreg-anthropic-model"),
            "the model change landed on the restored thread"
        );
        assert_eq!(
            mode,
            manox_agent::thread::AccessMode::FullAccess,
            "the access-mode change landed on the restored thread"
        );
        uninstall();
    }

    /// A cold session's `session/activeClientSet` — the claim every client
    /// dispatches on attach — must open it instead of refusing: the
    /// registration answered "no live engine to register tools on" for a
    /// session the journal proves exists, surfacing a bogus error
    /// notification on every restore.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cold_restored_sessions_active_client_claim_opens_it_instead_of_refusing() {
        let _guards = install();
        seed_session(
            "s-coldclaim",
            "thread-coldclaim",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                ("e3", turn_finish()),
            ],
        )
        .await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.note_session_path("s-coldclaim", &core_journal("s-coldclaim")));
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let action =
            StateAction::SessionActiveClientSet(ahp_types::actions::SessionActiveClientSetAction {
                active_client: active_client("client-a", vec![tool_definition("cold_claim_tool")]),
            });
        match backend
            .dispatch(&session::uri("s-coldclaim"), &action, &origin())
            .await
        {
            DispatchOutcome::Accepted => {}
            other => panic!("a cold session's claim must open and register, got {other:?}"),
        }
        assert!(
            server.ahp_inner().session_thread("s-coldclaim").is_some(),
            "the claim's cold open loaded the session"
        );
        // …and the registration the claim carries reached the runtime's tool
        // store, which is the only reason the open was owed an answer.
        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        let mounted: Vec<String> = provider
            .tools_for("s-coldclaim")
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        assert_eq!(
            mounted,
            vec!["cold_claim_tool"],
            "the claim's tool landed on the just-opened thread"
        );
        uninstall();
    }

    /// A cold session's `session/workingDirectorySet` must open it too — the
    /// same restored-journal shape, the same bare lookup downstream, the same
    /// refusal the client already folded.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cold_restored_sessions_cwd_write_opens_it_instead_of_refusing() {
        let _guards = install();
        // The engine only runs with a model configured: its actor retires at
        // startup otherwise, and the queued `SetCwd` would never land. The
        // registry's first visible model is the deliberately unservable one,
        // so the settings pin the servable pick.
        let _registry = install_two_provider_registry();
        let settings = manox_agent::paths::settings_file().expect("the hermetic settings path");
        std::fs::create_dir_all(settings.parent().expect("a parent")).expect("the home");
        std::fs::write(
            &settings,
            "default_model = \"okreg-anthropic/okreg-anthropic-model\"\n",
        )
        .expect("the settings file");
        seed_session(
            "s-coldcwd",
            "thread-coldcwd",
            "/",
            vec![
                ("e1", user("hello")),
                ("e2", turn_start()),
                ("e3", turn_finish()),
            ],
        )
        .await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.note_session_path("s-coldcwd", &core_journal("s-coldcwd")));
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd.clone());
        // The engine refuses a directory that does not exist, so the write
        // moves the session to a real one under the hermetic home.
        let target = cwd.join("cold-cwd-target");
        std::fs::create_dir_all(&target).expect("the target directory");
        let target = target.to_string_lossy().into_owned();
        let action = StateAction::SessionWorkingDirectorySet(
            ahp_types::actions::SessionWorkingDirectorySetAction {
                directory: format!("file://{target}"),
            },
        );
        match backend
            .dispatch(&session::uri("s-coldcwd"), &action, &origin())
            .await
        {
            DispatchOutcome::Accepted => {}
            other => panic!("a cold session's cwd write must open and land, got {other:?}"),
        }
        // The open alone is not the fix: the move must reach the engine, whose
        // `CwdChanged` is what the client's directory chip mirrors.
        let thread = server
            .ahp_inner()
            .session_thread("s-coldcwd")
            .expect("the cwd write's cold open loaded the session");
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let observed = thread.read(|t| t.cwd_path().map(str::to_string));
            if observed.as_deref() == Some(target.as_str()) {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the engine never applied the cwd write (saw {observed:?})"
            );
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        // The settings file is shared by every test in this process: leave the
        // hermetic home as the next suite expects to find it.
        let _ = std::fs::remove_file(&settings);
        uninstall();
    }

    /// A genuinely unknown id keeps its not-found refusal: the cold-open
    /// resurrects only sessions the journal proves exist; an id nothing on
    /// disk answers is refused by name, with the stable code the client
    /// branches on.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_for_an_id_unknown_on_disk_stays_not_found() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        let mut config = JsonObject::new();
        config.insert("accessMode".to_string(), json!("full-access"));
        let action = StateAction::SessionConfigChanged(SessionConfigChangedAction {
            config,
            replace: None,
        });
        match backend
            .dispatch(&session::uri("s-nothing"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("unknown session"),
                    "the refusal names the missing session: {reason}"
                );
            }
            other => panic!("an id unknown on disk must stay not-found, got {other:?}"),
        }
        uninstall();
    }

    /// The `x-manox` command face must accept a cold session too: `compact`
    /// and `goal` are the command face of the compaction and goal actions, and
    /// a restored session is exactly where a user reaches for them. Each arm
    /// cold-opens through the runtime instead of refusing first.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_cold_restored_sessions_commands_open_it_instead_of_refusing() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let ids = ["s-coldcompact", "s-coldgoal"];
        for id in ids {
            seed_session(
                id,
                id,
                "/",
                vec![
                    ("e1", user("hello")),
                    ("e2", turn_start()),
                    ("e3", turn_finish()),
                ],
            )
            .await;
            manox_agent::thread_store::global()
                .with_mut(|s| s.note_session_path(id, &core_journal(id)));
        }
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        let compact = backend
            .extension(
                manox_ahp::ext::commands::COMPACT,
                &json!({"channel": session::uri("s-coldcompact"), "instructions": "tighten"}),
            )
            .await;
        assert_eq!(
            compact.expect("a cold session compacts"),
            serde_json::Value::Null
        );
        assert!(
            server.ahp_inner().session_thread("s-coldcompact").is_some(),
            "the compact command's cold open loaded the session"
        );

        let goal = backend
            .extension(
                manox_ahp::ext::commands::GOAL,
                &json!({"channel": session::uri("s-coldgoal"), "action": "clear"}),
            )
            .await;
        assert_eq!(
            goal.expect("a cold session clears its goal"),
            serde_json::Value::Null
        );
        assert!(
            server.ahp_inner().session_thread("s-coldgoal").is_some(),
            "the goal command's cold open loaded the session"
        );

        // An id nothing on disk answers keeps the host-level not-found code:
        // the cold-open widened the command face, not the unknown one.
        let err = backend
            .extension(
                manox_ahp::ext::commands::COMPACT,
                &json!({"channel": session::uri("s-nothing-cold")}),
            )
            .await
            .expect_err("an unknown id stays not-found");
        assert_eq!(err.code(), manox_ahp::codes::ahp::SESSION_NOT_FOUND);
        assert!(
            server
                .ahp_inner()
                .session_thread("s-nothing-cold")
                .is_none(),
            "an unknown id is never opened"
        );
        uninstall();
    }

    /// Subscribing to a declared extension channel must deliver its state, not
    /// silence.
    ///
    /// `_meta["x-manox"]` advertises six channels; none is state-bearing, so
    /// `subscribe` has no snapshot and the baseline is the only thing a client
    /// can receive. Returning nothing made the declaration a promise the host
    /// did not keep — the failure mode is a subscriber that waits forever with
    /// no error to report.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_declared_extension_channel_answers_with_a_baseline() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-dispatch", None));

        // Every declared channel answers. The per-session ones carry the
        // session id; the catalogue ones describe the host and take none.
        for prefix in manox_ahp::ext::channels::ALL {
            let channel = if prefix.ends_with(":/") {
                format!("{prefix}s-dispatch")
            } else {
                (*prefix).to_string()
            };
            let baseline = backend
                .extension_baseline(&channel)
                .await
                .unwrap_or_else(|| panic!("{channel} is declared and must answer"));
            assert!(
                baseline.is_object(),
                "the baseline carries the channel state for {channel}"
            );
        }

        // A session-scoped channel names its session in the URI; the baseline
        // echoes the channel so a client can correlate it. (Existence is the
        // subscribe path's job — `ensure_session` runs before this — so a
        // baseline is not the place to re-litigate it.)

        // A channel that is not ours is not answered here (the standard
        // channels take the snapshot path).
        assert!(
            backend
                .extension_baseline("ahp-session:/s-dispatch")
                .await
                .is_none()
        );
        assert!(
            backend
                .extension_baseline("ahp-chat:/s-dispatch")
                .await
                .is_none()
        );
        uninstall();
    }

    /// The command catalogue carries the registry, not an empty list.
    ///
    /// `a_declared_extension_channel_answers_with_a_baseline` only proves a
    /// channel *answers* — and an empty list answers too, which is how
    /// `x-manox-commands://` served `{commands: []}` while the slash-command
    /// registry behind it was fully populated. This pins the content a client
    /// renders its palette from.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_command_catalogue_lists_the_registry() {
        let _guards = install();
        let (_server, backend) = fixture().await;

        let baseline = backend
            .extension_baseline(manox_ahp::ext::channels::COMMANDS)
            .await
            .expect("the command catalogue is declared and must answer");
        let commands = baseline["commands"]
            .as_array()
            .expect("the catalogue carries a commands array");
        assert!(
            !commands.is_empty(),
            "the built-in slash commands must appear; an empty palette would be a bug"
        );
        let names: Vec<&str> = commands.iter().filter_map(|c| c["name"].as_str()).collect();
        assert!(
            names.contains(&"compact") || names.contains(&"goal"),
            "expected a built-in slash command in {names:?}"
        );
        for command in commands {
            assert!(
                command["name"].as_str().is_some_and(|n| !n.is_empty()),
                "a catalogue row without a name: {command}"
            );
            assert!(
                command["kind"].is_string(),
                "a catalogue row without a kind: {command}"
            );
        }
        uninstall();
    }

    /// The baseline is the journal's own fold, so it carries the state a live
    /// subscriber would have reached — not an empty placeholder.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_extension_baseline_carries_the_folded_state() {
        use manox_harness::session::Event as E;
        let _guards = install();
        let session_id = "s-ext-baseline";
        super::seed_session(
            session_id,
            session_id,
            "/work/src",
            vec![
                (
                    "e-1",
                    E::PlanUpdate {
                        id: String::new(),
                        parent_id: None,
                        timestamp: super::stamp(),
                        snapshot: serde_json::json!({"steps": []}),
                    },
                ),
                (
                    "e-2",
                    E::Title {
                        id: String::new(),
                        parent_id: None,
                        timestamp: super::stamp(),
                        title: "extension baseline".to_string(),
                    },
                ),
            ],
        )
        .await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test(session_id, None));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        let channel = format!("{}{session_id}", manox_ahp::ext::channels::PLAN);
        let payload = backend
            .extension_baseline(&channel)
            .await
            .expect("the plan channel answers");
        assert_eq!(
            payload["plan"],
            serde_json::json!({"steps": []}),
            "the baseline is the journal's fold, not an empty placeholder: {payload}"
        );
        uninstall();
    }

    /// The terminal channel answers even without terminal support: the
    /// actions reject loudly (never a silent wait) and no state is
    /// fabricated for a terminal that does not exist.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_terminal_channel_rejects_when_unbuilt() {
        let _guards = install();
        let (_, backend) = fixture().await;

        assert!(matches!(
            backend
                .dispatch(
                    &manox_ahp::channels::terminal::uri("no-such-terminal"),
                    &StateAction::TerminalInput(ahp_types::actions::TerminalInputAction {
                        data: "x".to_string(),
                    }),
                    &origin(),
                )
                .await,
            DispatchOutcome::Rejected(_)
        ));
        assert!(backend.terminal_state("no-such-terminal").is_none());
    }

    /// The capability router's AHP leg declines cleanly when the transport has
    /// no capable client, so the router falls through to the next leg.
    ///
    /// The positive half — an AHP client that declared a capability is the one
    /// asked — is pinned in `manox-ahp`'s `only_declared_client_requests_select_a_connection`,
    /// where a `Conn` is reachable. What this covers is the other direction: a
    /// subscription without a declaration must not make the AHP host look like
    /// the owner, because the router would then ask a client that never claimed
    /// the capability and wait out the deadline for an answer that cannot come.
    #[tokio::test(flavor = "multi_thread")]
    async fn capability_routing_declines_when_no_ahp_client_declared_it() {
        use ahp::ClientConfig;
        let _guards = install();
        let (server, _backend) = fixture().await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-dispatch", None));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);

        // A client that subscribes without declaring anything.
        let client = ahp::Client::connect(runtime.inproc(), ClientConfig::default())
            .await
            .expect("connects");
        client
            .initialize(
                "silent".to_string(),
                vec![ahp_types::version::PROTOCOL_VERSION.to_string()],
                vec![session::uri("s-dispatch")],
            )
            .await
            .expect("initializes");

        for method in [
            manox_ahp::ext::requests::CLIPBOARD_READ,
            manox_ahp::ext::requests::BROWSER_OP,
            manox_ahp::ext::requests::OPEN_EXTERNAL,
        ] {
            assert!(
                !runtime.has_capable_client("s-dispatch", method),
                "an undeclared capability must not select this transport: {method}"
            );
        }
        uninstall();
    }

    /// Pin and manual ordering are user-visible features with no AHP slot, so
    /// they ride the declared extension surface. Both must reach their durable
    /// layer — a pin the sidebar shows and a cold restore forgets would be the
    /// worst of both.
    #[tokio::test(flavor = "multi_thread")]
    async fn pin_and_order_reach_their_durable_layers() {
        use manox_agent::thread_store;
        let _guards = install();
        let (_server, backend) = fixture().await;
        thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-dispatch", None);
            s.insert_summary_for_test("s-other", None);
        });

        // Pin: the store row is the read-back surface.
        let pin = StateAction::Unknown(json!({
            "type": manox_ahp::ext::actions::PINNED_CHANGED,
            "pinned": true,
        }));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &pin, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let pinned =
            thread_store::global().read(|s| s.summary_by_id("s-dispatch").map(|row| row.pinned));
        assert_eq!(pinned, Some(true), "the pin lands on the durable row");

        // Order: `before` names an anchor; null means the head.
        let order = StateAction::Unknown(json!({
            "type": manox_ahp::ext::actions::ORDER_CHANGED,
            "before": "s-other",
        }));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &order, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        // Both refuse an unknown session rather than reporting a success the
        // sidebar would not show.
        assert!(matches!(
            backend
                .dispatch(&session::uri("s-absent"), &pin, &origin())
                .await,
            DispatchOutcome::Rejected(_)
        ));
        assert!(matches!(
            backend
                .dispatch(&session::uri("s-absent"), &order, &origin())
                .await,
            DispatchOutcome::Rejected(_)
        ));

        // A malformed payload is refused by name, not folded.
        assert!(matches!(
            backend
                .dispatch(
                    &session::uri("s-dispatch"),
                    &StateAction::Unknown(json!({
                        "type": manox_ahp::ext::actions::PINNED_CHANGED,
                        "pinned": "yes",
                    })),
                    &origin(),
                )
                .await,
            DispatchOutcome::Rejected(_)
        ));
        assert!(matches!(
            backend
                .dispatch(
                    &session::uri("s-dispatch"),
                    &StateAction::Unknown(json!({
                        "type": manox_ahp::ext::actions::ORDER_CHANGED,
                        "before": 42,
                    })),
                    &origin(),
                )
                .await,
            DispatchOutcome::Rejected(_)
        ));
        uninstall();
    }

    /// PR-U3's wire contract: one `listSessions` walk answers the container
    /// question — ranked rows first (their order untouched), child rows
    /// appended as ordinary rows carrying the container edges in
    /// `_meta.x-manox`. No chat-channel read, no roster face.
    #[tokio::test(flavor = "multi_thread")]
    async fn list_sessions_returns_child_runs_annotated_with_parent_and_kind() {
        use ahp_types::commands::ListSessionsParams;
        use manox_agent::thread_store;
        let _guards = install();
        let (_server, _backend) = fixture().await;
        thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-captain", None);
            s.insert_summary_for_test("s-captain-2", None);
            s.insert_child_summary_for_test("run-child", "s-captain");
        });

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let transport = runtime.inproc();
        let client = ahp::Client::connect(transport, ahp::ClientConfig::default())
            .await
            .expect("client connects");
        client
            .initialize(
                "probe".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes");

        let listed: ahp_types::commands::ListSessionsResult = client
            .request(
                "listSessions",
                ListSessionsParams {
                    channel: ahp_types::common::ROOT_RESOURCE_URI.to_string(),
                    meta: None,
                    limit: None,
                    cursor: None,
                },
            )
            .await
            .expect("lists sessions");
        let ids: Vec<&str> = listed.items.iter().map(|s| s.resource.as_str()).collect();
        assert_eq!(
            ids,
            vec![
                "ahp-session:/s-captain",
                "ahp-session:/s-captain-2",
                "ahp-session:/run-child",
            ],
            "ranked rows first, the child appended as an ordinary row"
        );
        let meta_of = |resource: &str| {
            listed
                .items
                .iter()
                .find(|s| s.resource == resource)
                .map(|s| {
                    s.meta
                        .as_ref()
                        .and_then(|m| m.get(manox_ahp::ext::META_KEY))
                        .cloned()
                        .expect("the summary carries the x-manox slot")
                })
                .expect("the row is listed")
        };
        let captain = meta_of("ahp-session:/s-captain");
        assert_eq!(captain["memberKind"], "captain");
        assert!(captain.get("parentSessionId").is_none());
        let child = meta_of("ahp-session:/run-child");
        assert_eq!(child["memberKind"], "subagent");
        assert_eq!(child["parentSessionId"], "s-captain");
        uninstall();
    }

    /// PR-U2's wire contract: a FRESH client that subscribes to the
    /// captain's work channel receives the whole child-run roster in the
    /// baseline — live and settled runs alike, the settled one keeping its
    /// verdict. The D12 boundary rides along in the same journal: the
    /// chat's live-only background work removed the settled run, the
    /// persistent roster keeps it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_fresh_clients_work_baseline_carries_the_full_child_run_roster() {
        let _guards = install();
        seed_session(
            "s-roster",
            "thread-roster",
            "/",
            vec![
                ("e1", user("dispatch the crew")),
                ("e2", turn_start()),
                (
                    "e3",
                    E::RunStarted {
                        id: String::new(),
                        parent_id: None,
                        timestamp: stamp(),
                        run_id: "sub-live".into(),
                        kind: "Explore".into(),
                        label: "survey the fold".into(),
                        child_session: "sub-live".into(),
                        tool_call_id: "tu_1".into(),
                        budgets: Default::default(),
                        depth: 1,
                        color: Some("#aabbcc".into()),
                    },
                ),
                (
                    "e4",
                    E::RunStarted {
                        id: String::new(),
                        parent_id: None,
                        timestamp: stamp(),
                        run_id: "sub-done".into(),
                        kind: "Write".into(),
                        label: "draft the report".into(),
                        child_session: "sub-done".into(),
                        tool_call_id: "tu_2".into(),
                        budgets: Default::default(),
                        depth: 1,
                        color: None,
                    },
                ),
                (
                    "e5",
                    E::RunSettled {
                        id: String::new(),
                        parent_id: None,
                        timestamp: stamp(),
                        run_id: "sub-done".into(),
                        settlement: manox_harness::session::event::SettlementKind::Completed,
                        verdict: "done".into(),
                        salvage: None,
                        turns: 2,
                        tool_calls: 3,
                        gated_denials: None,
                    },
                ),
                ("e6", turn_finish()),
            ],
        )
        .await;

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let transport = runtime.inproc();
        let client = ahp::Client::connect(transport, ahp::ClientConfig::default())
            .await
            .expect("client connects");
        client
            .initialize(
                "probe".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes");

        // The work channel is thread-scoped; the roster lives there.
        let (_result, mut sub) = client
            .subscribe(format!("{}thread-roster", manox_ahp::ext::channels::WORK))
            .await
            .expect("the work channel subscribes");
        assert!(
            _result.snapshot.is_none(),
            "extension channels answer no typed snapshot"
        );
        // The baseline rides an action envelope targeted at this connection.
        let mut baseline = None;
        for _ in 0..16 {
            match sub.recv().await {
                Some(ahp::SubscriptionEvent::Action(envelope)) => {
                    let action = serde_json::to_value(&envelope.action).unwrap();
                    if action["type"] == manox_ahp::ext::actions::BASELINE {
                        baseline = Some(action["state"].clone());
                        break;
                    }
                }
                Some(_) => continue,
                None => break,
            }
        }
        let state = baseline.expect("the work channel answers a baseline");
        let roster = state["childRuns"]
            .as_object()
            .expect("the roster view rides the baseline")
            .clone();
        assert_eq!(roster.len(), 2, "live and settled alike: {state}");
        let live = &roster["sub-live"];
        assert_eq!(live["status"], "running");
        assert_eq!(live["kind"], "Explore");
        assert_eq!(live["label"], "survey the fold");
        assert_eq!(live["color"], "#aabbcc");
        assert_eq!(live["chat"], "ahp-chat:/sub-live");
        assert!(live.get("verdict").is_none());
        let done = &roster["sub-done"];
        assert_eq!(done["status"], "settled");
        assert_eq!(done["verdict"], "completed");
        assert_eq!(done["kind"], "Write");
        assert_eq!(done["chat"], "ahp-chat:/sub-done");

        // The same journal, the live-only face: the settle removed the run
        // there — the two faces are distinct by design (D12).
        let chat = manox_ahp_runtime::ahp::chat_state("s-roster")
            .await
            .expect("the captain's fold answers");
        let work_ids: Vec<&str> = chat
            .background_work
            .as_deref()
            .unwrap_or_default()
            .iter()
            .filter_map(|w| match w {
                ahp_types::state::BackgroundWork::Subagent(sub) => Some(sub.id.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            work_ids,
            vec!["sub-live"],
            "the live face removed the settled run, the roster kept it"
        );
        uninstall();
    }

    /// `x-manox/archivedChanged` is the batch archive write: the ids ride the
    /// payload, so the dispatch lands on the catalogue root (the channel every
    /// client holds) instead of paying a session-channel subscription — a
    /// whole-journal fold — per row. All ids validate before the first write,
    /// and the durable rows move partitions.
    #[tokio::test(flavor = "multi_thread")]
    async fn archived_changed_moves_the_durable_rows_in_one_dispatch() {
        use manox_agent::thread_store;
        use manox_ahp::channels::root;
        let _guards = install();
        let (_server, backend) = fixture().await;
        thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-keep", None);
            s.insert_summary_for_test("s-gone", None);
        });

        let archive = StateAction::Unknown(json!({
            "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
            "sessions": ["s-keep", "s-gone"],
            "archived": true,
        }));
        assert_eq!(
            backend.dispatch(root::URI, &archive, &origin()).await,
            DispatchOutcome::Accepted,
            "the batch rides the root channel"
        );
        let archived: Vec<String> = thread_store::global().read(|s| {
            s.archived_summaries()
                .iter()
                .map(|row| row.id.clone())
                .collect()
        });
        assert!(
            archived.contains(&"s-keep".to_string()) && archived.contains(&"s-gone".to_string()),
            "every named row crosses to the archived partition: {archived:?}"
        );

        // Unarchive is the same write in the other direction.
        let unarchive = StateAction::Unknown(json!({
            "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
            "sessions": ["s-gone"],
            "archived": false,
        }));
        assert_eq!(
            backend.dispatch(root::URI, &unarchive, &origin()).await,
            DispatchOutcome::Accepted
        );
        let gone_is_back =
            thread_store::global().read(|s| s.summaries().iter().any(|row| row.id == "s-gone"));
        assert!(
            gone_is_back,
            "the unarchived row returns to the active partition"
        );

        // All-or-nothing: one unknown id refuses the batch and nothing moves.
        thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-guarded", None);
        });
        assert!(matches!(
            backend
                .dispatch(
                    root::URI,
                    &StateAction::Unknown(json!({
                        "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                        "sessions": ["s-guarded", "s-absent"],
                        "archived": true,
                    })),
                    &origin(),
                )
                .await,
            DispatchOutcome::Rejected(_)
        ));
        let guarded_archived =
            thread_store::global().read(|s| s.summary_by_id("s-guarded").map(|row| row.archived));
        assert_eq!(
            guarded_archived,
            Some(false),
            "a refused batch writes nothing"
        );

        // A malformed payload is refused by name, not folded.
        for payload in [
            json!({
                "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                "sessions": [],
                "archived": true,
            }),
            json!({
                "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                "sessions": ["s-guarded"],
            }),
            json!({
                "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                "sessions": "s-guarded",
                "archived": true,
            }),
            json!({
                "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                "sessions": ["s-guarded"],
                "archived": "yes",
            }),
        ] {
            assert!(
                matches!(
                    backend
                        .dispatch(root::URI, &StateAction::Unknown(payload.clone()), &origin())
                        .await,
                    DispatchOutcome::Rejected(_)
                ),
                "malformed payload refused: {payload}"
            );
        }
        // One frame cannot ask the host for unbounded journal + dispose work:
        // the batch has a ceiling and it is refused by name, never truncated.
        let oversized: Vec<String> = (0..1025).map(|i| format!("s-bulk-{i}")).collect();
        match backend
            .dispatch(
                root::URI,
                &StateAction::Unknown(json!({
                    "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                    "sessions": oversized,
                    "archived": true,
                })),
                &origin(),
            )
            .await
        {
            // The refusal must name the ceiling: every id here is also
            // unknown, so a reason about sessions would let a missing cap
            // pass this assertion.
            DispatchOutcome::Rejected(reason) => assert!(
                reason.contains("at most 1024"),
                "the oversized batch is refused by the cap, not by the ids: {reason}"
            ),
            other => panic!("a batch past the ceiling must be refused: {other:?}"),
        }
        uninstall();
    }

    /// The batch write's reason to exist is its *route*: the native
    /// `session/isArchivedChanged` resolves its target from the session
    /// channel, and the router refuses a dispatch on a channel the connection
    /// does not hold — the sidebar archive that silently did nothing. The
    /// desktop holds only the catalogue root at initialize, so the batch must
    /// land from there through the real router, not just through the backend's
    /// dispatch seam.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_batch_archive_lands_from_the_root_through_the_router() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        manox_agent::thread_store::global().with_mut(|store| {
            store.insert_summary_for_test("s-root-a", None);
            store.insert_summary_for_test("s-root-b", None);
        });

        let client = ahp::Client::connect(runtime.inproc(), ahp::ClientConfig::default())
            .await
            .expect("the in-process client connects");
        client
            .initialize(
                "desktop".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes holding only the catalogue root");
        let mut root_sub = client
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;

        client
            .dispatch(
                ahp_types::common::ROOT_RESOURCE_URI.to_string(),
                StateAction::Unknown(json!({
                    "type": manox_ahp::ext::actions::ARCHIVED_CHANGED,
                    "sessions": ["s-root-a", "s-root-b"],
                    "archived": true,
                })),
            )
            .await
            .expect("the batch rides the root");

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let echo = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, root_sub.recv())
                .await
                .expect("the root echo arrives")
                .expect("the subscription stays open");
            if let ahp::SubscriptionEvent::Action(envelope) = event
                && manox_ahp::wire::action_tag(&envelope.action)
                    == manox_ahp::ext::actions::ARCHIVED_CHANGED
            {
                break envelope;
            }
        };
        assert!(
            echo.rejection_reason.is_none(),
            "the router accepts the batch on the root every client holds: {:?}",
            echo.rejection_reason
        );

        let archived: Vec<String> = manox_agent::thread_store::global().read(|state| {
            state
                .archived_summaries()
                .iter()
                .map(|row| row.id.clone())
                .collect()
        });
        for id in ["s-root-a", "s-root-b"] {
            assert!(
                archived.iter().any(|row| row == id),
                "every named row crossed partitions through the wire: {archived:?}"
            );
        }
        uninstall();
    }

    /// An action with no intent at all is refused loudly — the trait contract
    /// is that a refused write never looks accepted.
    #[tokio::test(flavor = "multi_thread")]
    async fn unwired_actions_are_refused_with_a_reason() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        // `chat/truncated` is on the acceptance table (a client may dispatch it)
        // but has no runtime intent yet, so it must be refused by name rather
        // than folded and echoed as if something had happened.
        let action = StateAction::ChatTruncated(ahp_types::actions::ChatTruncatedAction {
            turn_id: Some("t-1".to_string()),
        });
        match backend
            .dispatch(&chat::uri("s-dispatch"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("chat/truncated"),
                    "names the action: {reason}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        uninstall();
    }

    // ── client-contributed tools (`session/activeClientSet`) ───────────────
    //
    // The AHP face of client-tool registration. The registration lands in
    // the runtime's embedder-tool store (so the model can call the tool) while
    // `activeClients` carries it on the protocol surface (so every subscriber
    // reads it). Both halves are asserted here, because either alone is a
    // half-built capability.

    /// One contributed tool definition, built typed rather than from JSON.
    fn tool_definition(name: &str) -> ahp_types::state::ToolDefinition {
        ahp_types::state::ToolDefinition {
            name: name.to_string(),
            title: None,
            description: Some(format!("the {name} tool")),
            input_schema: Some(json!({
                "type": "object",
                "properties": { "q": { "type": "string" } },
            })),
            output_schema: None,
            annotations: None,
            meta: None,
        }
    }

    /// An active-client entry as a registering client dispatches it.
    fn active_client(
        client_id: &str,
        tools: Vec<ahp_types::state::ToolDefinition>,
    ) -> ahp_types::state::SessionActiveClient {
        ahp_types::state::SessionActiveClient {
            client_id: client_id.to_string(),
            display_name: Some("Test Client".to_string()),
            tools,
            customizations: None,
        }
    }

    fn active_client_set(client: ahp_types::state::SessionActiveClient) -> StateAction {
        StateAction::SessionActiveClientSet(ahp_types::actions::SessionActiveClientSetAction {
            active_client: client,
        })
    }

    /// A registration reaches the runtime's tool store, so the model can call
    /// the tool: the AHP action and client-tool registration fill the same
    /// registration the engine consults at assembly.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_registers_tools_the_runtime_will_mount() {
        let _guards = install();
        let (server, backend) = fixture().await;
        manox_agent::embedder_tools::drop_provider_for_test();

        let action = active_client_set(active_client(
            "client-a",
            vec![tool_definition("get_selection")],
        ));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        // The runtime half: the engine-facing provider now hands out the tool,
        // under the sanitized model-facing name the engine mounts it as.
        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        let mounted = provider.tools_for("s-dispatch");
        assert_eq!(mounted.len(), 1, "the registration reached the provider");
        assert_eq!(mounted[0].name(), "get_selection");
        assert_eq!(mounted[0].description(), "the get_selection tool");
        assert_eq!(
            mounted[0].parameters_schema(),
            json!({"type": "object", "properties": { "q": { "type": "string" } }}),
            "the registrant's schema is carried verbatim"
        );
        uninstall();
    }

    /// Re-registering replaces the set (full replacement per client), which is
    /// both the AHP upsert contract and the client-tool contract.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_replaces_a_previous_registration() {
        let _guards = install();
        let (server, backend) = fixture().await;
        manox_agent::embedder_tools::drop_provider_for_test();

        let first = active_client_set(active_client("client-a", vec![tool_definition("old")]));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &first, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let second = active_client_set(active_client("client-a", vec![tool_definition("new")]));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &second, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        let mounted = provider.tools_for("s-dispatch");
        assert_eq!(
            mounted.iter().map(|t| t.name()).collect::<Vec<_>>(),
            vec!["new"],
            "the previous set is replaced, not merged"
        );
        uninstall();
    }

    /// Two clients keep their own sets: `activeClients` is keyed by `clientId`,
    /// so one client's re-registration must not evict another's tools.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_is_scoped_to_the_registering_client() {
        let _guards = install();
        let (server, backend) = fixture().await;
        manox_agent::embedder_tools::drop_provider_for_test();

        for (client, tool) in [("client-a", "alpha"), ("client-b", "beta")] {
            let action = active_client_set(active_client(client, vec![tool_definition(tool)]));
            assert_eq!(
                backend
                    .dispatch(&session::uri("s-dispatch"), &action, &origin())
                    .await,
                DispatchOutcome::Accepted
            );
        }

        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        let mut names: Vec<String> = provider
            .tools_for("s-dispatch")
            .iter()
            .map(|t| t.name().to_string())
            .collect();
        names.sort();
        assert_eq!(names, vec!["alpha", "beta"]);
        uninstall();
    }

    /// A registration against a session this runtime does not drive is refused
    /// loudly. Accepting it would fold a tool set into every subscriber's view
    /// of a session whose engine will never mount it, so the model would be
    /// offered a tool that cannot run.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_on_an_unknown_session_is_refused() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = active_client_set(active_client("client-a", vec![tool_definition("t")]));
        match backend
            .dispatch(&session::uri("no-such-session"), &action, &origin())
            .await
        {
            DispatchOutcome::Rejected(reason) => {
                assert!(
                    reason.contains("no-such-session"),
                    "names the session: {reason}"
                );
            }
            other => panic!("expected a refusal, got {other:?}"),
        }
        uninstall();
    }

    /// A malformed registration is refused rather than stored: a nameless tool
    /// cannot be called, and a blank name would sanitize into a collision with
    /// another client's tool.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_with_a_nameless_tool_is_refused() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = active_client_set(active_client("client-a", vec![tool_definition("  ")]));
        assert!(
            matches!(
                backend
                    .dispatch(&session::uri("s-dispatch"), &action, &origin())
                    .await,
                DispatchOutcome::Rejected(_)
            ),
            "a tool definition without a name is not registrable"
        );
        uninstall();
    }

    /// A registration with no client id is refused: it would land in the store
    /// under an empty key, where nothing can route a subsequent invocation back
    /// to the client that contributed the tool.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_without_a_client_id_is_refused() {
        let _guards = install();
        let (_server, backend) = fixture().await;
        let action = active_client_set(active_client("", vec![tool_definition("t")]));
        assert!(matches!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Rejected(_)
        ));
        uninstall();
    }

    /// A tool with no declared schema is still registrable — AHP makes the
    /// schema optional for client tools — and defaults to the permissive object
    /// schema rather than being refused.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_accepts_a_tool_without_a_schema() {
        let _guards = install();
        let (server, backend) = fixture().await;
        manox_agent::embedder_tools::drop_provider_for_test();
        let mut tool = tool_definition("schemaless");
        tool.input_schema = None;
        let action = active_client_set(active_client("client-a", vec![tool]));

        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );
        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        assert_eq!(
            provider.tools_for("s-dispatch")[0].parameters_schema(),
            json!({ "type": "object" })
        );
        uninstall();
    }

    /// The `readOnlyHint` annotation survives registration: the approval gate
    /// reads it, so losing it would silently gate a read-only contributor.
    #[tokio::test(flavor = "multi_thread")]
    async fn active_client_set_carries_the_read_only_hint() {
        let _guards = install();
        let (server, backend) = fixture().await;
        manox_agent::embedder_tools::drop_provider_for_test();
        let mut tool = tool_definition("reader");
        tool.annotations = Some(ahp_types::state::ToolAnnotations {
            title: None,
            read_only_hint: Some(true),
            destructive_hint: None,
            idempotent_hint: None,
            open_world_hint: None,
        });
        let action = active_client_set(active_client("client-a", vec![tool]));
        assert_eq!(
            backend
                .dispatch(&session::uri("s-dispatch"), &action, &origin())
                .await,
            DispatchOutcome::Accepted
        );

        let provider = crate::agent_server::AgentServerEmbedderTools::new(&server);
        use manox_agent::embedder_tools::EmbedderToolProvider as _;
        let mounted = provider.tools_for("s-dispatch");
        assert!(mounted[0].is_read_only());
        assert!(!mounted[0].requires_approval(&json!({})));
        uninstall();
    }
}

/// The two-transport parity test (see its own docs).
mod transport_parity {
    use super::*;
    use crate::agent_server::AgentServer;
    use ahp::ClientConfig;
    use ahp_types::version::PROTOCOL_VERSION;
    use manox_ahp_runtime::ahp::runtime::AhpRuntime;
    use std::path::PathBuf;

    /// Both legs serve one host: a root action published once arrives at the
    /// in-process subscriber and the WebSocket subscriber with the same
    /// `serverSeq` — the property that lets a local window and a remote client
    /// share a session without a second gateway in the process.
    #[cfg(feature = "ws-gateway")]
    #[tokio::test(flavor = "multi_thread")]
    async fn in_process_and_websocket_legs_share_one_host() {
        // The crate's established test scaffolding (same shape as the fold
        // suite): a hermetic HOME, a standalone threads db and a scratch
        // registry file, guarded so the overrides cannot leak across suites.
        let outer = crate::test_support::lock_globals();
        let store_lock = manox_agent::thread_store::store_test_lock()
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        crate::test_support::hermetic_home();
        crate::test_support::init_globals();
        let scratch = std::env::temp_dir().join(format!(
            "manox-ahp-parity-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::thread_store::init_for_test();
        manox_agent::thread_registry::set_registry_path_for_test(Some(
            scratch.join("threads.registry.json"),
        ));
        let _guards = (outer, store_lock);

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = AhpRuntime::new(gateway, cwd);

        // Leg one: over channel (in-process).
        let inproc = ahp::Client::connect(runtime.inproc(), ClientConfig::default())
            .await
            .expect("in-process client connects");
        let inproc_init = inproc
            .initialize(
                "desktop".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("in-process initialize");
        let mut inproc_root = inproc
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;

        // Leg two: over websocket, through the gateway-shaped router.
        let app = runtime.router("/ahp");
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("binds loopback");
        let addr = listener.local_addr().expect("bound address");
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        let client_transport = ahp_ws::WebSocketTransport::connect(&format!("ws://{addr}/ahp"))
            .await
            .expect("websocket client connects");
        let remote = ahp::Client::connect(client_transport, ClientConfig::default())
            .await
            .expect("websocket client ready");
        let remote_init = remote
            .initialize(
                "remote".to_string(),
                vec![PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("websocket initialize");
        let mut remote_root = remote
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;

        // Same host, same snapshot.
        assert_eq!(
            serde_json::to_value(&inproc_init.snapshots[0].state).unwrap(),
            serde_json::to_value(&remote_init.snapshots[0].state).unwrap(),
        );
        let meta = remote_init
            .meta
            .expect("the extension surface is advertised");
        assert_eq!(meta["x-manox"]["version"], manox_ahp::ext::VERSION);

        // One publish, two subscribers, one sequence number.
        let published = runtime.host().publish(
            ahp_types::common::ROOT_RESOURCE_URI,
            ahp_types::actions::StateAction::RootAgentsChanged(
                ahp_types::actions::RootAgentsChangedAction {
                    agents: runtime.host().backend().root_state().agents,
                },
            ),
            None,
        );
        let inproc_envelope = next_action(&mut inproc_root).await;
        let remote_envelope = next_action(&mut remote_root).await;
        assert_eq!(inproc_envelope.server_seq, published.server_seq);
        assert_eq!(remote_envelope.server_seq, published.server_seq);

        manox_agent::thread_registry::set_registry_path_for_test(None);
        manox_agent::thread_store::drop_for_test();
    }

    async fn next_action(sub: &mut ahp::SessionSubscription) -> ahp_types::actions::ActionEnvelope {
        let event = tokio::time::timeout(std::time::Duration::from_secs(5), sub.recv())
            .await
            .expect("action arrives")
            .expect("subscription open");
        match event {
            ahp::SubscriptionEvent::Action(envelope) => envelope,
            other => panic!("expected an action envelope, got {other:?}"),
        }
    }
}

/// The create intent's durable closure: belonging resolved from the object
/// row (W1) and the session-mutable picks landing their journal rows (W2).
///
/// Both defects had the same shape — a create-time fact never reached the
/// journal, so the journal's own fold disagreed with what the client showed:
/// a filed conversation ran in `unfiled_workspace(id)` and sharded into
/// `--unfiled--` (sidebar "Chats"), and a create carrying config dropped the
/// picks, leaving the config seat empty until the user re-picked.
mod create_intent {
    use super::{install, uninstall};
    use crate::agent_server::AgentServer;
    use ahp_types::commands::CreateSessionParams;
    use manox_ahp::backend::Backend;
    use manox_ahp::channels::session;
    use manox_harness::provider_registry::ProviderRegistry;
    use manox_harness::provider_registry::{Api, Cost, ProviderConfig, ProviderModelConfig};
    use manox_harness::session::Event;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::Duration;

    fn create_params(
        id: &str,
        cwd: Option<&str>,
        config: Option<serde_json::Value>,
    ) -> CreateSessionParams {
        CreateSessionParams {
            channel: session::uri(id),
            meta: None,
            provider: None,
            working_directories: cwd.map(|dir| vec![format!("file://{dir}")]),
            config: config.map(|value| value.as_object().cloned().unwrap_or_default()),
            active_client: None,
            progress_token: None,
        }
    }

    fn model_config(id: &str) -> ProviderModelConfig {
        ProviderModelConfig {
            id: id.into(),
            name: id.into(),
            reasoning: true,
            input: vec![],
            context_window: 200_000,
            max_tokens: 8_192,
            cost: Cost::default(),
            api: None,
            base_url: None,
            metadata: Default::default(),
        }
    }

    /// Two providers, one model each: the first registered model is the
    /// registry default, so a create picking the second proves the intent
    /// travelled (a dropped intent would silently run the default).
    fn two_model_registry() -> Arc<ProviderRegistry> {
        let registry = Arc::new(ProviderRegistry::new());
        for (provider, model) in [("p-alpha", "alpha"), ("p-beta", "beta")] {
            registry
                .register_provider(
                    provider,
                    ProviderConfig {
                        name: Some(provider.into()),
                        base_url: Some("https://p.example".into()),
                        api_key: Some("k".into()),
                        api: Some(Api::AnthropicMessages),
                        headers: None,
                        auth_header: false,
                        models: vec![model_config(model)],
                    },
                )
                .expect("provider registers");
        }
        registry
    }

    fn journal_of(id: &str, project: Option<&Path>) -> PathBuf {
        manox_agent::paths::core_session_file(project, id).expect("a journal path")
    }

    /// Drive the first Submit acceptance: the durable user append is what
    /// materializes a deferred session, exactly as a real first turn does.
    ///
    /// The poll is only for engine boot, and it is complete when it answers:
    /// the engine publishes its acceptance-time appender (`run_actor`) only
    /// AFTER the create facts — the project binding and the established-cwd
    /// witness — are on the chain (buffered by the deferred storage), and
    /// the materializing append flushes that buffer under the append lock.
    /// So the first successful `Some(id)` here cannot produce a journal that
    /// was born without the create facts, and reading the rows right after
    /// needs no further wait.
    async fn materialize(server: &Arc<AgentServer>, id: &str) {
        let thread = server
            .ahp_inner()
            .session_thread(id)
            .expect("the created session has a thread");
        let engine = thread
            .read(|t| t.engine_handle())
            .expect("the fresh create spawned an engine");
        for _ in 0..500 {
            if engine
                .persist_user_submission("materialize", Vec::new(), None)
                .await
                .expect("the durable append runs")
                .is_some()
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the engine never assembled its appender");
    }

    async fn rows(path: &Path) -> Vec<Event> {
        manox_harness::session::jsonl::JsonlSessionStorage::open(path)
            .await
            .expect("the journal opens")
            .journal_range(0, u64::MAX)
            .await
            .expect("the journal reads")
            .into_iter()
            .map(|record| record.entry)
            .collect()
    }

    /// Wait until the journal carries every row kind the create should have
    /// landed (the actor applies queued config commands asynchronously).
    async fn wait_for_config_rows(path: &Path) {
        for _ in 0..500 {
            if path.exists() {
                let entries = rows(path).await;
                let has = |want: fn(&Event) -> bool| entries.iter().any(want);
                if has(|e| matches!(e, Event::ModelChange { .. }))
                    && has(|e| matches!(e, Event::ThinkingLevelChange { .. }))
                    && has(|e| matches!(e, Event::AccessModeChange { .. }))
                {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let entries = rows(path).await;
        panic!("the create's config rows never landed: {entries:?}");
    }

    /// W1: a conversation row naming a project is the belonging authority for
    /// the create. The engine runs in the project directory (not the unfiled
    /// per-id workspace), the journal shards into the project bucket, and the
    /// thread row/sidecar carries the project — so the sidebar grouping and
    /// the composer's project chip cannot disagree.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_resolves_its_project_from_the_object_row() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project_string = project.to_string_lossy().into_owned();

        let id = format!("s-project-{}", uuid::Uuid::new_v4().simple());
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&project_string));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        backend
            .create_session(&id, &create_params(&id, None, None))
            .await
            .expect("the create resolves its project");

        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the session is live");
        assert_eq!(
            thread.read(|t| t.cwd().to_path_buf()),
            project,
            "the engine runs in the project directory, not the unfiled workspace"
        );
        assert_eq!(
            thread.read(|t| t.project().cloned()),
            Some(project.clone()),
            "the thread binding is the object row's project"
        );

        materialize(&server, &id).await;
        let expected = journal_of(&id, Some(&project));
        for _ in 0..500 {
            if expected.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            expected.exists(),
            "the journal shards into the project bucket: {}",
            expected.display()
        );
        assert!(
            !journal_of(&id, None).exists(),
            "no journal is written into the unfiled bucket"
        );
        let entries = rows(&expected).await;
        assert!(
            entries.iter().any(|e| matches!(
                e,
                Event::ProjectChange { path, .. }
                    if path.as_deref() == Some(project_string.as_str())
            )),
            "the thread row's project binding is journaled: {entries:?}"
        );
        let meta = manox_harness::session_meta::load(
            &manox_agent::thread_store::global_sessions_dir(),
            &expected,
        )
        .await
        .expect("the sidecar loads");
        assert_eq!(meta.project.as_deref(), Some(project_string.as_str()));

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// W1 seeded leg: a seeded create materializes its journal synchronously,
    /// so the shard choice is visible before the response returns. It must
    /// follow the object row too — the seeds belong in the project bucket the
    /// conversation actually lives in.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_seeded_create_lands_in_its_project_bucket() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project_string = project.to_string_lossy().into_owned();

        let id = format!("s-seeded-project-{}", uuid::Uuid::new_v4().simple());
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&project_string));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(id.clone()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: Some(vec![serde_json::json!({"type": "text", "text": "hidden"})]),
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("the seeded create opens");

        let expected = journal_of(&id, Some(&project));
        assert!(
            expected.exists(),
            "the seeded journal lands in the project bucket synchronously: {}",
            expected.display()
        );
        assert!(
            !journal_of(&id, None).exists(),
            "no seeded journal is written into the unfiled bucket"
        );
        let first = std::fs::read_to_string(&expected).expect("the journal reads");
        let header: serde_json::Value =
            serde_json::from_str(first.lines().next().expect("the header line"))
                .expect("the header parses");
        assert_eq!(
            header.get("cwd").and_then(|v| v.as_str()),
            Some(project_string.as_str()),
            "the header cwd is the project directory"
        );
        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the seeded session is live");
        assert_eq!(thread.read(|t| t.project().cloned()), Some(project));

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// W1 reverse leg: a create with no object row keeps the unfiled special
    /// project — its own per-id workspace and the shared `--unfiled--` bucket.
    /// A non-desktop client only ever had this shape; resolving belonging must
    /// not invent one.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_without_an_object_row_keeps_the_unfiled_workspace() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        // The store may still hold another test's scratch db; drop it so this
        // is the "no row" shape.
        manox_agent::object_store::set_path_for_test(None);

        let id = format!("s-unfiled-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        backend
            .create_session(&id, &create_params(&id, Some("/tmp"), None))
            .await
            .expect("the create lands");

        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the session is live");
        assert_eq!(
            thread.read(|t| t.cwd().to_path_buf()),
            manox_agent::paths::unfiled_workspace(&id),
            "no project means the per-id unfiled workspace, not the requested cwd"
        );
        assert_eq!(thread.read(|t| t.project().cloned()), None);

        materialize(&server, &id).await;
        let expected = journal_of(&id, None);
        for _ in 0..500 {
            if expected.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            expected.exists(),
            "the unfiled journal lands in the shared bucket: {}",
            expected.display()
        );
        uninstall();
    }

    /// W1 + the claim: a retried create still takes the claim's Reuse early
    /// return. The id's journal is restored as-is; resolving belonging after
    /// the claim must not re-mint or move it.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_retried_create_still_restores_before_project_resolution() {
        let _guards = install();
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");

        let id = format!("s-retry-project-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let cwd_string = cwd.to_string_lossy().into_owned();
        super::seed_session(
            &id,
            &id,
            &cwd_string,
            vec![("e-1", super::user("first prompt"))],
        )
        .await;
        let seeded_path = super::core_journal(&id);
        // `seed_session` appends through the storage's fenced write, which
        // flushes before returning — the row is on disk when this snapshots,
        // and a Reuse restore appends nothing, so the comparison is exact.
        let before = std::fs::read(&seeded_path).expect("the seeded journal reads");
        // The row names a project the seeded journal knows nothing about; the
        // claim's Reuse must answer before belonging is ever consulted.
        manox_agent::object_store::ObjectStore
            .create_conversation(&id, Some(&project.to_string_lossy()));

        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        backend
            .create_session(&id, &create_params(&id, Some(&cwd_string), None))
            .await
            .expect("the retry restores the id it already owns");
        assert_eq!(
            std::fs::read(&seeded_path).expect("the journal reads"),
            before,
            "the Reuse path never re-mints over the existing journal"
        );
        assert!(
            server.ahp_inner().session_thread(&id).is_some(),
            "the retry opened the restored session"
        );

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// W2 soul test (L10): a create carrying the three session-mutable picks
    /// seats all of them from the journal alone. The first turn materializes
    /// the chain; a cold fold (a fresh backend, no live seed) must resolve
    /// model / access mode / reasoning effort from the rows — not from the
    /// defaults chips snap back to when the intent was dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_create_intent_config_seats_all_three_keys_on_a_cold_fold() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        manox_agent::object_store::set_path_for_test(None);

        let id = format!("s-createcfg-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd.clone());
        let params = create_params(
            &id,
            None,
            Some(serde_json::json!({
                "model": "p-beta/beta",
                "accessMode": "full-access",
                "reasoningEffort": "max",
            })),
        );
        backend
            .create_session(&id, &params)
            .await
            .expect("the create lands");

        materialize(&server, &id).await;
        let path = journal_of(&id, None);
        wait_for_config_rows(&path).await;
        let entries = rows(&path).await;
        assert!(
            entries.iter().any(|e| matches!(
                e,
                Event::ModelChange { provider, model_id, .. }
                    if provider == "p-beta" && model_id == "beta"
            )),
            "the model pick journals its row: {entries:?}"
        );

        // The cold fold: a fresh backend has no live seed, so the config seat
        // comes from the journal's own rows. The session half of the fold
        // reads the store row (a real boot has it from the list scan).
        manox_agent::thread_store::global().with_mut(|s| {
            s.insert_summary_for_test(&id, None);
            s.note_session_path(&id, &path);
        });
        let cold_gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let cold = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(cold_gateway, cwd);
        let state = cold
            .session_state(&id)
            .await
            .expect("the cold fold answers");
        let values = state
            .config
            .expect("the fold carries the config seat")
            .values;
        assert_eq!(
            values.get("model"),
            Some(&serde_json::Value::String("p-beta/beta".into())),
            "the model seats from its row: {values:?}"
        );
        assert_eq!(
            values.get("accessMode"),
            Some(&serde_json::Value::String("full-access".into())),
            "the access mode seats from its row: {values:?}"
        );
        assert_eq!(
            values.get("reasoningEffort"),
            Some(&serde_json::Value::String("max".into())),
            "the reasoning effort seats from its row: {values:?}"
        );

        uninstall();
    }

    /// W2 reverse leg: a create with no config writes nothing durable — the
    /// lazy-materialization contract still holds (no journal file until the
    /// first turn).
    #[tokio::test(flavor = "multi_thread")]
    async fn a_create_without_config_writes_no_journal() {
        let _guards = install();
        manox_agent::object_store::set_path_for_test(None);

        let id = format!("s-noconfig-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        backend
            .create_session(&id, &create_params(&id, None, None))
            .await
            .expect("the create lands");
        // Let the actor drain any queued command before asserting silence.
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(
            !journal_of(&id, None).exists(),
            "an unconfigured create materializes nothing"
        );
        uninstall();
    }

    /// W2 refusal leg: a bad pick refuses the WHOLE create before anything is
    /// created. An unresolvable model, an unknown key and a non-string value
    /// each answer the client's error and leave zero durable state.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_bad_create_config_refuses_the_create_without_writing() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        manox_agent::object_store::set_path_for_test(None);

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        let unresolvable = format!("s-badmodel-{}", uuid::Uuid::new_v4().simple());
        let err = backend
            .create_session(
                &unresolvable,
                &create_params(
                    &unresolvable,
                    None,
                    Some(serde_json::json!({ "model": "p-nope/nope" })),
                ),
            )
            .await
            .expect_err("an unresolvable model refuses the create");
        assert!(
            matches!(
                &err,
                manox_ahp::error::HostError::InvalidParams(message)
                    if message.contains("unknown model")
            ),
            "an unresolvable model is a bad request: {err:?}"
        );
        assert!(
            !journal_of(&unresolvable, None).exists(),
            "the refusal writes nothing"
        );

        let unknown = format!("s-badkey-{}", uuid::Uuid::new_v4().simple());
        backend
            .create_session(
                &unknown,
                &create_params(
                    &unknown,
                    None,
                    Some(serde_json::json!({ "networkAccess": "on" })),
                ),
            )
            .await
            .expect_err("a non-create key refuses the create");
        assert!(!journal_of(&unknown, None).exists());

        let nonstring = format!("s-badtype-{}", uuid::Uuid::new_v4().simple());
        backend
            .create_session(
                &nonstring,
                &create_params(&nonstring, None, Some(serde_json::json!({ "model": 42 }))),
            )
            .await
            .expect_err("a non-string value refuses the create");
        assert!(!journal_of(&nonstring, None).exists());
        assert!(
            server.ahp_inner().session_thread(&nonstring).is_none(),
            "no half-created session is left live"
        );
        uninstall();
    }

    /// Soul test: a deferred create's session channel answers with its intent
    /// before any journal row exists.
    ///
    /// The desktop writes the conversation row (project plus the three picks)
    /// before `createSession`, and the composer chips must show those values
    /// from the first subscribe — the engine buffers the create facts in
    /// memory and writes nothing until the first turn, so while the session is
    /// deferred the object row and the accepted create intent are the only
    /// honest sources.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_deferred_create_seeds_its_channel_from_its_intent() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project_string = project.to_string_lossy().into_owned();

        let id = format!("s-deferred-{}", uuid::Uuid::new_v4().simple());
        // The client's draft intent, written BEFORE the create (the desktop
        // sidebar does exactly this).
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&project_string));
        manox_agent::object_store::ObjectStore.set_model(&id, Some("p-beta"), Some("beta"));
        manox_agent::object_store::ObjectStore.set_access_mode(&id, Some("full-access"));
        manox_agent::object_store::ObjectStore.set_reasoning_effort(&id, Some("max"));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);

        backend
            .create_session(
                &id,
                &create_params(
                    &id,
                    Some(&project_string),
                    Some(serde_json::json!({
                        "model": "p-beta/beta",
                        "accessMode": "full-access",
                        "reasoningEffort": "max",
                    })),
                ),
            )
            .await
            .expect("the create lands");

        // No Submit, no materialization wait: this is exactly the state the
        // desktop's first subscribe sees.
        let state = backend
            .session_state(&id)
            .await
            .expect("the deferred seed answers");
        let values = state
            .config
            .expect("the seed carries the config seat")
            .values;
        assert_eq!(
            values.get("model"),
            Some(&serde_json::Value::String("p-beta/beta".into())),
            "the model pick is the intent's: {values:?}"
        );
        assert_eq!(
            values.get("accessMode"),
            Some(&serde_json::Value::String("full-access".into())),
            "the access pick is the intent's: {values:?}"
        );
        assert_eq!(
            values.get("reasoningEffort"),
            Some(&serde_json::Value::String("max".into())),
            "the effort pick is the intent's: {values:?}"
        );
        assert_eq!(
            values.get("workingDirectory"),
            Some(&serde_json::Value::String(project_string.clone())),
            "the effective cwd is the create intent's: {values:?}"
        );
        let project_uri = format!("file:///{}", project_string.trim_start_matches('/'));
        assert_eq!(
            state.project.as_ref().map(|info| info.uri.as_str()),
            Some(project_uri.as_str()),
            "the project chip shows the object row's project"
        );
        let dirs = state.working_directories.expect("granted dirs");
        assert!(
            dirs.contains(&project_uri),
            "the create's granted set seats the intent: {dirs:?}"
        );

        // Lazy materialization is untouched: no journal file until the first
        // turn, in either the project or the unfiled bucket.
        assert!(
            !journal_of(&id, Some(&project)).exists(),
            "the create writes no journal"
        );
        assert!(
            !journal_of(&id, None).exists(),
            "and nothing in the unfiled bucket"
        );

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// Authority order: the object row is intent, the journal is truth.
    ///
    /// The same session row that seeds a deferred channel is no match for a
    /// journal row that says otherwise: the overlay is applied first and the
    /// fold after it, so the journal is always the last writer.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_journal_overrides_the_object_row_once_it_has_rows() {
        let _guards = install();
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project_string = project.to_string_lossy().into_owned();

        let id = format!("s-authority-{}", uuid::Uuid::new_v4().simple());
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&project_string));
        manox_agent::object_store::ObjectStore.set_model(&id, Some("p-beta"), Some("beta"));
        manox_agent::object_store::ObjectStore.set_access_mode(&id, Some("full-access"));
        manox_agent::object_store::ObjectStore.set_reasoning_effort(&id, Some("max"));

        // A materialized journal that disagrees with every pick.
        super::seed_session(
            &id,
            &id,
            &project_string,
            vec![
                (
                    "e-model",
                    super::E::ModelChange {
                        id: String::new(),
                        parent_id: None,
                        timestamp: super::stamp(),
                        provider: "p-alpha".into(),
                        model_id: "alpha".into(),
                    },
                ),
                (
                    "e-access",
                    super::E::AccessModeChange {
                        id: String::new(),
                        parent_id: None,
                        timestamp: super::stamp(),
                        mode: "sandbox".into(),
                    },
                ),
                (
                    "e-effort",
                    super::E::ThinkingLevelChange {
                        id: String::new(),
                        parent_id: None,
                        timestamp: super::stamp(),
                        thinking_level: "high".into(),
                    },
                ),
            ],
        )
        .await;
        manox_agent::thread_store::global().with_mut(|state| {
            state.insert_summary_for_test(&id, None);
            state.note_session_path(&id, &super::core_journal(&id));
        });

        let state = super::session_state(&id)
            .await
            .expect("the materialized fold answers");
        let values = state.config.expect("config seat").values;
        assert_eq!(
            values.get("model"),
            Some(&serde_json::Value::String("p-alpha/alpha".into())),
            "the journal's model row wins over the object row: {values:?}"
        );
        assert_eq!(
            values.get("accessMode"),
            Some(&serde_json::Value::String("sandbox".into())),
            "the journal's access row wins over the object row: {values:?}"
        );
        assert_eq!(
            values.get("reasoningEffort"),
            Some(&serde_json::Value::String("high".into())),
            "the journal's effort row wins over the object row: {values:?}"
        );

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// The overlay survives a re-seed without any process-scoped memory.
    ///
    /// Disposing the session drops the live engine, the thread store's
    /// pending grants and the in-memory create intent — everything but the
    /// durable object row. A fresh backend (the host-restart shape: no
    /// `Seeded` cache, no live thread) must still answer with the intent.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_reseed_answers_from_the_durable_object_row() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-create-intent-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let project = scratch.join("project");
        std::fs::create_dir_all(&project).expect("project dir");
        let project_string = project.to_string_lossy().into_owned();

        let id = format!("s-reseed-{}", uuid::Uuid::new_v4().simple());
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&project_string));
        manox_agent::object_store::ObjectStore.set_model(&id, Some("p-beta"), Some("beta"));
        manox_agent::object_store::ObjectStore.set_access_mode(&id, Some("full-access"));
        manox_agent::object_store::ObjectStore.set_reasoning_effort(&id, Some("max"));

        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd.clone());
        backend
            .create_session(
                &id,
                &create_params(
                    &id,
                    Some(&project_string),
                    Some(serde_json::json!({
                        "model": "p-beta/beta",
                        "accessMode": "full-access",
                        "reasoningEffort": "max",
                    })),
                ),
            )
            .await
            .expect("the create lands");
        // Drop every process-scoped trace of the deferred session.
        backend
            .dispose_session(&id)
            .await
            .expect("the session disposes");

        let reseeded_gateway =
            Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let reseeded = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(reseeded_gateway, cwd);
        let state = reseeded
            .session_state(&id)
            .await
            .expect("the durable intent still answers");
        let values = state.config.expect("config seat").values;
        assert_eq!(
            values.get("model"),
            Some(&serde_json::Value::String("p-beta/beta".into())),
            "the model survives from the object row: {values:?}"
        );
        assert_eq!(
            values.get("accessMode"),
            Some(&serde_json::Value::String("full-access".into())),
            "the access pick survives from the object row: {values:?}"
        );
        assert_eq!(
            values.get("reasoningEffort"),
            Some(&serde_json::Value::String("max".into())),
            "the effort pick survives from the object row: {values:?}"
        );
        assert_eq!(
            values.get("workingDirectory"),
            Some(&serde_json::Value::String(project_string.clone())),
            "the project still seats the effective cwd: {values:?}"
        );
        assert_eq!(
            state.project.as_ref().map(|info| info.uri.clone()),
            Some(format!(
                "file:///{}",
                project_string.trim_start_matches('/')
            )),
            "the project chip survives from the object row"
        );

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// A non-desktop client has no object row: the create intent this process
    /// accepted is the seed's source for the session it just created.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_client_without_an_object_row_sees_its_create_intent() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        manox_agent::object_store::set_path_for_test(None);

        let id = format!("s-intent-only-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        backend
            .create_session(
                &id,
                &create_params(
                    &id,
                    Some("/tmp"),
                    Some(serde_json::json!({
                        "model": "p-beta/beta",
                        "accessMode": "full-access",
                        "reasoningEffort": "max",
                    })),
                ),
            )
            .await
            .expect("the create lands");

        let state = backend
            .session_state(&id)
            .await
            .expect("the create intent seeds the session");
        let values = state.config.expect("config seat").values;
        assert_eq!(
            values.get("model"),
            Some(&serde_json::Value::String("p-beta/beta".into())),
            "the model pick travels from the create intent: {values:?}"
        );
        assert_eq!(
            values.get("accessMode"),
            Some(&serde_json::Value::String("full-access".into())),
            "the access pick travels from the create intent: {values:?}"
        );
        assert_eq!(
            values.get("reasoningEffort"),
            Some(&serde_json::Value::String("max".into())),
            "the effort pick travels from the create intent: {values:?}"
        );
        // No project: the engine runs a fresh session in its own unfiled
        // workspace, and the seed states exactly that.
        let unfiled = manox_agent::paths::unfiled_workspace(&id)
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            values.get("workingDirectory"),
            Some(&serde_json::Value::String(unfiled)),
            "a project-less create seeds the unfiled workspace: {values:?}"
        );
        let dirs = state.working_directories.expect("granted dirs");
        assert!(
            dirs.contains(&"file:///tmp".to_string()),
            "the create's working directory is granted: {dirs:?}"
        );
        assert!(
            state.project.is_none(),
            "no object row means no project, not an invented one"
        );

        uninstall();
    }

    /// The desktop's multi-root create: the conversation row names the
    /// primary as its project, the create intent carries the FULL grant
    /// group — primary first — and the fold plus the live engine's
    /// granted-root fence both hold every root, with the declared primary
    /// as the effective cwd.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_multi_root_create_grants_every_root_with_the_primary_first() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-multi-root-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(Some(scratch.join("objects.db")));
        manox_agent::object_store::init();
        let primary = scratch.join("primary");
        let secondary = scratch.join("secondary");
        std::fs::create_dir_all(&primary).expect("primary dir");
        std::fs::create_dir_all(&secondary).expect("secondary dir");
        let primary_string = primary.to_string_lossy().into_owned();
        let secondary_string = secondary.to_string_lossy().into_owned();

        let id = format!("s-multi-root-{}", uuid::Uuid::new_v4().simple());
        manox_agent::object_store::ObjectStore.create_conversation(&id, Some(&primary_string));
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd.clone());
        let params = CreateSessionParams {
            channel: session::uri(&id),
            meta: None,
            provider: None,
            working_directories: Some(vec![
                format!("file://{primary_string}"),
                format!("file://{secondary_string}"),
            ]),
            config: None,
            active_client: None,
            progress_token: None,
        };
        backend
            .create_session(&id, &params)
            .await
            .expect("the create lands");

        // The channel state carries the full grant group, insertion order
        // preserved (the declared primary seats first, as the effective cwd).
        let state = backend
            .session_state(&id)
            .await
            .expect("the create seeds the session");
        let dirs = state.working_directories.expect("granted dirs");
        let primary_uri = format!("file://{primary_string}");
        let secondary_uri = format!("file://{secondary_string}");
        assert_eq!(
            dirs.first().map(String::as_str),
            Some(primary_uri.as_str()),
            "the declared primary seats first: {dirs:?}"
        );
        assert!(
            dirs.contains(&secondary_uri),
            "the secondary is granted: {dirs:?}"
        );
        assert_eq!(
            state
                .config
                .expect("config seat")
                .values
                .get("workingDirectory"),
            Some(&serde_json::Value::String(primary_string.clone())),
            "the effective cwd is the declared primary"
        );

        // The live engine's fence holds the whole root set the moment the
        // thread exists — construction-time grants, no spawn race.
        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the create seats the thread");
        let granted = thread.with_mut(|t| t.granted_working_directories());
        let canon_primary = manox_harness::sandbox::canonicalize_best_effort(&primary);
        let canon_secondary = manox_harness::sandbox::canonicalize_best_effort(&secondary);
        assert!(
            granted.contains(&canon_primary) && granted.contains(&canon_secondary),
            "every declared root is granted on the engine: {granted:?}"
        );

        manox_agent::object_store::set_path_for_test(None);
        uninstall();
    }

    /// The seeded create (hidden context blocks) opens through the
    /// cold-restore path, and its sidecar write is asynchronous — the
    /// declared grant group must ride the open itself, or the fence spawns
    /// without the roots and stays blind to them for the session's whole
    /// life (the sidecar never re-reads into a live engine).
    ///
    /// The AHP `CreateSessionParams` carry no `seed`, so only a direct
    /// `create_session_request` reaches this branch.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_seeded_multi_root_create_grants_every_root_on_the_cold_open() {
        let _guards = install();
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        let scratch = std::env::temp_dir().join(format!(
            "manox-seeded-multi-root-{}-{}",
            std::process::id(),
            uuid::Uuid::new_v4()
        ));
        std::fs::create_dir_all(&scratch).expect("scratch dir");
        manox_agent::object_store::set_path_for_test(None);
        let primary = scratch.join("primary");
        let secondary = scratch.join("secondary");
        std::fs::create_dir_all(&primary).expect("primary dir");
        std::fs::create_dir_all(&secondary).expect("secondary dir");
        let primary_string = primary.to_string_lossy().into_owned();
        let secondary_string = secondary.to_string_lossy().into_owned();

        let id = format!("s-seeded-multi-root-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(id.clone()),
            cwd: Some(primary_string.clone()),
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: Some(vec![serde_json::json!({
                "type": "text",
                "text": "hidden context the client dropped before the first turn"
            })]),
            working_directories: vec![primary_string.clone(), secondary_string.clone()],
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("the seeded create lands");

        // The live engine's fence holds the whole root set the moment the
        // thread exists — the declared group rode the cold open, not the
        // sidecar write that is still in flight.
        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the seeded create seats the thread");
        let granted = thread.with_mut(|t| t.granted_working_directories());
        let canon_primary = manox_harness::sandbox::canonicalize_best_effort(&primary);
        let canon_secondary = manox_harness::sandbox::canonicalize_best_effort(&secondary);
        assert!(
            granted.contains(&canon_primary) && granted.contains(&canon_secondary),
            "every declared root is granted on the engine: {granted:?}"
        );

        uninstall();
    }

    /// A seed that arrives after a deferred session's rows were appended
    /// still folds them.
    ///
    /// The rows exist only in the engine's in-memory storage (no journal
    /// until the first turn), and a broadcast subscriber only sees what is
    /// appended after it subscribes. The seed therefore takes its snapshot
    /// from the engine itself, which is what closes the window between
    /// `createSession`'s answer and the bridge's attach.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_late_seed_folds_a_deferred_sessions_in_memory_rows() {
        let _guards = install();
        // The engine exits without a model; the note only lands when the
        // actor boots, so this needs a resolvable default.
        let _registry = manox_agent::provider_glue::install_for_test_scoped(two_model_registry());
        manox_agent::object_store::set_path_for_test(None);

        let id = format!("s-late-seed-{}", uuid::Uuid::new_v4().simple());
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let first =
            manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway.clone(), cwd.clone());
        first
            .create_session(&id, &create_params(&id, Some("/tmp"), None))
            .await
            .expect("the create lands");

        // Append a chat row that lands in the deferred storage only.
        let thread = server
            .ahp_inner()
            .session_thread(&id)
            .expect("the created session is live");
        thread.with_mut(|t| {
            t.append_ui_note(manox_agent::db::UiNoteRecord {
                kind: manox_agent::db::UiNoteKind::Notice,
                data: serde_json::json!({"text": "in-memory note"}),
            })
        });
        let mut landed = false;
        for _ in 0..500 {
            if let Some(snapshot) = thread.journal_snapshot().await
                && snapshot.records.iter().any(|record| {
                    matches!(
                        &record.entry,
                        Event::Custom { custom_type, .. }
                            if custom_type == manox_agent::db::UI_NOTE_CUSTOM_TYPE
                    )
                })
            {
                landed = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(landed, "the note lands in the engine's journal");
        assert!(
            !journal_of(&id, None).exists(),
            "still deferred: the row exists only in memory"
        );

        // A fresh backend = a subscriber arriving after those rows landed.
        let late_gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let late = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(late_gateway, cwd);
        let chat = late.chat_state(&id).await.expect("the late seed answers");
        assert!(
            serde_json::to_string(&chat)
                .expect("the chat serializes")
                .contains("in-memory note"),
            "the deferred row reaches the seed: {chat:?}"
        );

        uninstall();
    }

    /// The catalogue publishes a DIFF against what the host last announced,
    /// not a replay: a quiet pass announces nothing, a new row lands exactly
    /// one lifecycle `sessionAdded`, a moved field (the derived read bit's
    /// flip) lands exactly one delta, a departed row lands one
    /// `sessionRemoved`. The peer sweep polls on this licence — a replaying
    /// catalogue is a 0.2Hz re-announce storm (re-ranked sidebars,
    /// resurrected rows).
    #[tokio::test(flavor = "multi_thread")]
    async fn the_catalogue_publishes_a_diff_not_a_replay() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let store = manox_agent::thread_store::global();

        let client = ahp::Client::connect(runtime.inproc(), ahp::ClientConfig::default())
            .await
            .expect("the in-process client connects");
        client
            .initialize(
                "desktop".to_string(),
                vec![ahp_types::version::PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes holding the catalogue root");
        let mut root_sub = client
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;

        // A row the host never announced: exactly one lifecycle event.
        store.with_mut(|st| st.insert_summary_for_test("s-diff", None));
        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(
            matches!(event, ahp::SubscriptionEvent::SessionAdded(_)),
            "a new row is a lifecycle announcement: {event:?}"
        );

        // A pass that changes nothing announces nothing.
        runtime.catalogue_changed();
        let quiet =
            tokio::time::timeout(std::time::Duration::from_millis(300), root_sub.recv()).await;
        assert!(quiet.is_err(), "a quiet pass is silent: {quiet:?}");

        // The derived read bit's flip rides one delta.
        store.with_mut(|st| {
            assert!(st.note_settled("s-diff", chrono::Utc::now().timestamp()));
        });
        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(
            matches!(event, ahp::SubscriptionEvent::SessionSummaryChanged(_)),
            "a known row's move is a delta: {event:?}"
        );

        // A row that leaves the active catalogue (an archive) is announced
        // as removed — a diff-gated subscriber would keep it forever.
        store.with_mut(|st| st.archive_thread("s-diff", true));
        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(
            matches!(event, ahp::SubscriptionEvent::SessionRemoved(_)),
            "the departure is announced: {event:?}"
        );
        uninstall();
    }

    /// The blocking seam the parked summary cannot cover: an ATTACHED
    /// session (the host holds folded state) reads its fold FIRST, so a
    /// derived read flip must (a) ride the root delta with the fresh bits
    /// and (b) reach the session channel as `session/isReadChanged` — a
    /// fold that never sees it keeps the bit it subscribed with, and the
    /// badge never lights for exactly the sessions the user has open.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_derived_read_flip_reaches_the_folded_session() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let store = manox_agent::thread_store::global();

        store.with_mut(|st| st.insert_summary_for_test("s-fold", None));
        // The host holds folded state for the session (the subscribe-time
        // seed), status carrying IsRead — the fold's standing assumption.
        // The seed MUST carry it: a bare `Idle` seed would make the
        // "folded IsRead came down" assertion below vacuous (it was
        // already down), and a regression that skipped the flip publish
        // would still pass.
        let mut seeded = manox_ahp::channels::session::initial("manox", None, None);
        seeded.status |= ahp_types::state::SessionStatus::IsRead.bits();
        runtime.host().seed_session("s-fold", seeded);
        assert!(runtime.host().has_session("s-fold"));

        let client = ahp::Client::connect(runtime.inproc(), ahp::ClientConfig::default())
            .await
            .expect("the in-process client connects");
        // The connection HOLDS the session channel (as a desktop does for
        // an attached session): channel actions only fan out to holders.
        client
            .initialize(
                "desktop".to_string(),
                vec![ahp_types::version::PROTOCOL_VERSION.to_string()],
                vec![
                    ahp_types::common::ROOT_RESOURCE_URI.to_string(),
                    manox_ahp::channels::session::uri("s-fold"),
                ],
            )
            .await
            .expect("initializes holding the root and the session channel");
        let mut root_sub = client
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;
        let mut session_sub = client
            .attach_subscription(&manox_ahp::channels::session::uri("s-fold"))
            .await;

        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(
            matches!(event, ahp::SubscriptionEvent::SessionAdded(_)),
            "the announce: {event:?}"
        );

        // A settle flips the derived bit: the root delta carries IsRead
        // DOWN, and the session channel carries the flip itself.
        store.with_mut(|st| {
            assert!(st.note_settled("s-fold", 42));
        });
        runtime.catalogue_changed();

        let event = next_root_event(&mut root_sub).await;
        let ahp::SubscriptionEvent::SessionSummaryChanged(params) = event else {
            panic!("the flip rides a summary delta: {event:?}");
        };
        let carries_read = params
            .changes
            .status
            .is_some_and(|status| status & ahp_types::state::SessionStatus::IsRead.bits() != 0);
        assert!(
            !carries_read,
            "the delta's status carries the DERIVED bit (IsRead down): {:?}",
            params.changes.status
        );

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let envelope = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, session_sub.recv())
                .await
                .expect("the session-channel flip arrives")
                .expect("the subscription stays open");
            let ahp::SubscriptionEvent::Action(envelope) = event else {
                continue;
            };
            if matches!(
                envelope.action,
                ahp_types::actions::StateAction::SessionIsReadChanged(_)
            ) {
                break envelope;
            }
        };
        let ahp_types::actions::StateAction::SessionIsReadChanged(changed) = &envelope.action
        else {
            unreachable!("matched above");
        };
        assert!(
            !changed.is_read,
            "the flip publishes as the derived value: is_read=false"
        );
        // The host's own reducer folded the publish: a client joining (or
        // re-folding) now reads the session with IsRead down.
        let folded = runtime
            .host()
            .session_state("s-fold")
            .expect("the host holds the session");
        assert!(
            folded.status & ahp_types::state::SessionStatus::IsRead.bits() == 0,
            "the folded state's IsRead came down: {:?}",
            folded.status
        );

        // The reverse direction: a view declaration on the store row
        // re-derives the bit and publishes the flip back up.
        store.with_mut(|st| {
            assert!(st.mark_viewed("s-fold", 100));
        });
        runtime.catalogue_changed();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        let envelope = loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, session_sub.recv())
                .await
                .expect("the reverse flip arrives")
                .expect("the subscription stays open");
            let ahp::SubscriptionEvent::Action(envelope) = event else {
                continue;
            };
            if matches!(
                envelope.action,
                ahp_types::actions::StateAction::SessionIsReadChanged(_)
            ) {
                break envelope;
            }
        };
        let ahp_types::actions::StateAction::SessionIsReadChanged(changed) = &envelope.action
        else {
            unreachable!("matched above");
        };
        assert!(
            changed.is_read,
            "the view declaration publishes as is_read=true"
        );

        // ...and the fold is back up: read.
        let folded = runtime
            .host()
            .session_state("s-fold")
            .expect("the host holds the session");
        assert!(
            folded.status & ahp_types::state::SessionStatus::IsRead.bits() != 0,
            "the reverse flip folded IsRead back up: {:?}",
            folded.status
        );
        uninstall();
    }

    /// A dispose must FORGET the published entry: a rebuild of the same id
    /// announces as the lifecycle event again, not as a delta for a row the
    /// client dropped — and the diff's departure sweep must not remove it a
    /// second time.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_disposed_then_rebuilt_session_announces_added_again() {
        let _guards = install();
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let runtime = manox_ahp_runtime::ahp::runtime::AhpRuntime::new(gateway, cwd);
        let store = manox_agent::thread_store::global();

        let client = ahp::Client::connect(runtime.inproc(), ahp::ClientConfig::default())
            .await
            .expect("the in-process client connects");
        client
            .initialize(
                "desktop".to_string(),
                vec![ahp_types::version::PROTOCOL_VERSION.to_string()],
                vec![ahp_types::common::ROOT_RESOURCE_URI.to_string()],
            )
            .await
            .expect("initializes holding the catalogue root");
        let mut root_sub = client
            .attach_subscription(ahp_types::common::ROOT_RESOURCE_URI)
            .await;

        store.with_mut(|st| st.insert_summary_for_test("s-rebuild", None));
        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(matches!(event, ahp::SubscriptionEvent::SessionAdded(_)));

        // Dispose: the removal forgets the published entry.
        runtime.catalogue_removed("s-rebuild");
        let event = next_root_event(&mut root_sub).await;
        assert!(matches!(event, ahp::SubscriptionEvent::SessionRemoved(_)));

        // Rebuild on the same id: a lifecycle announcement again.
        store.with_mut(|st| st.insert_summary_for_test("s-rebuild", None));
        runtime.catalogue_changed();
        let event = next_root_event(&mut root_sub).await;
        assert!(
            matches!(event, ahp::SubscriptionEvent::SessionAdded(_)),
            "a rebuilt id announces as added, not as a delta: {event:?}"
        );
        uninstall();
    }

    async fn next_root_event(sub: &mut ahp::SessionSubscription) -> ahp::SubscriptionEvent {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            let event = tokio::time::timeout(remaining, sub.recv())
                .await
                .expect("the event arrives")
                .expect("the subscription stays open");
            // Dispatch echoes land on the root sub too; the catalogue
            // assertions care about the notification vocabulary only.
            if !matches!(event, ahp::SubscriptionEvent::Action(_)) {
                return event;
            }
        }
    }
}

// ── the container teardown (`x-manox/teardown`) ──────────────────────────

mod teardown {
    use super::install;
    use super::seed_child_session;
    use super::seed_session;
    use super::uninstall;
    use super::{turn_finish, user};
    use crate::agent_server::AgentServer;
    use manox_ahp::backend::Backend;
    use manox_ahp::ext;
    use serde_json::json;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A server plus the backend under test. The session table starts
    /// empty: the teardown fixtures seed the store rows (and, for the live
    /// waterfall, attach a scripted engine) themselves.
    async fn backend_fixture() -> (
        Arc<AgentServer>,
        Arc<manox_ahp_runtime::ahp::backend::RuntimeBackend>,
    ) {
        let cwd = manox_agent::paths::home_dir().unwrap_or_else(|| std::path::PathBuf::from("."));
        let server = Arc::new(AgentServer::new_without_store_watcher(cwd.clone()));
        let gateway = Arc::new(crate::ahp_gateway::GatewayRuntime::new(Arc::clone(&server)));
        let backend = manox_ahp_runtime::ahp::backend::RuntimeBackend::new(gateway, cwd);
        (server, backend)
    }

    /// One live session with the given id on the server (the teardown's
    /// stop-all leg needs a session the process drives).
    async fn create_session(server: &Arc<AgentServer>, session_id: &str) {
        let intent = crate::agent_server::SessionIntent {
            session_id: Some(session_id.to_string()),
            cwd: None,
            project: None,
            initial_model: None,
            access_mode: None,
            reasoning_effort: None,
            seed: None,
            working_directories: Vec::new(),
            tool_env: None,
        };
        let inner = Arc::clone(server.ahp_inner());
        crate::agent_server::AgentServerInner::create_session_request(&inner, "owner", intent)
            .await
            .expect("session opens");
    }

    /// A scripted engine that answers the stop-all face with a canned
    /// live-run table and records the turn abort, so the test sees each
    /// waterfall leg land.
    struct StopAllEngine {
        aborted: AtomicUsize,
        interrupted: parking_lot::Mutex<Vec<String>>,
    }

    impl StopAllEngine {
        fn new(runs: &[&str]) -> Arc<Self> {
            Arc::new(Self {
                aborted: AtomicUsize::new(0),
                interrupted: parking_lot::Mutex::new(
                    runs.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
                ),
            })
        }

        fn abort_count(&self) -> usize {
            self.aborted.load(Ordering::SeqCst)
        }
    }

    impl manox_agent::thread_engine::ThreadEngine for StopAllEngine {
        fn is_running(&self) -> bool {
            false
        }
        fn history(&self) -> Vec<manox_agent::db::HistoryEntry> {
            Vec::new()
        }
        fn abort(&self) {
            self.aborted.fetch_add(1, Ordering::SeqCst);
        }
        fn interrupt_live_runs(&self) -> Vec<String> {
            self.interrupted.lock().clone()
        }
        fn run(&self, _prompt: String, _content: Vec<manox_harness::types::ContentBlock>) {}
        fn steer(
            &self,
            _prompt: String,
            _content: Vec<manox_harness::types::ContentBlock>,
            _origin: Option<String>,
        ) -> String {
            String::new()
        }
        fn cancel_steer(&self, _id: &str) -> bool {
            false
        }
        fn set_model(&self, _model: manox_harness::types::Model) {}
        fn set_thinking_level(&self, _level: Option<String>) {}
        fn open_session(&self, _path: std::path::PathBuf) {}
        fn active_session_path(&self) -> Option<std::path::PathBuf> {
            None
        }
        fn session_list(&self) -> Vec<manox_agent::db::ThreadSummary> {
            Vec::new()
        }
        fn request_token_usage(
            &self,
        ) -> std::collections::HashMap<String, manox_agent::language_model::TokenUsage> {
            std::collections::HashMap::new()
        }
        fn model(&self) -> Option<manox_harness::types::Model> {
            None
        }
        fn set_cwd(&self, _path: std::path::PathBuf) {}
    }

    /// Poll `condition` until it holds or `budget` passes, yielding to the
    /// runtime between checks (the work these waits observe is spawned onto a
    /// runtime the test does not own).
    ///
    /// The budget is the caller's choice on purpose: the durability waits
    /// below observe rows landed by fire-and-forget cold appends, and one
    /// append may spend up to 5 s on the journal's shared read fence plus 2 s
    /// on its exclusive write fence. A fixed 10 s wall clock therefore left
    /// almost no headroom on a loaded CI runner and flaked once as
    /// "condition never became true"; in-memory conditions keep a short
    /// budget.
    async fn wait_until(condition: impl Fn() -> bool, budget: std::time::Duration) -> bool {
        let deadline = std::time::Instant::now() + budget;
        while !condition() {
            if std::time::Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        true
    }

    /// The last journal lines, for a failed durability wait's diagnostics:
    /// enough to tell a missing row from a different vocabulary.
    fn journal_tail(path: &std::path::Path) -> String {
        let Ok(content) = std::fs::read_to_string(path) else {
            return format!("<unreadable: {}>", path.display());
        };
        let lines: Vec<&str> = content.lines().collect();
        let tail = lines[lines.len().saturating_sub(4)..].join("\n");
        format!("{tail}\n({} bytes total)", content.len())
    }

    /// Stop-all on a live container: the turn abort lands, every canned
    /// live run is interrupted, the background task settles Stopped — and
    /// the command returns once issued, before the task's settlement has
    /// necessarily drained.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_all_cancels_turn_runs_and_tasks_without_waiting() {
        let _guards = install();
        let (server, backend) = backend_fixture().await;
        create_session(&server, "s-teardown").await;
        // The store row a scanned session carries (the batch gate checks it)
        // and the row-id → active-session-path map entry the live leg
        // resolves through (the scanned rows always have one).
        manox_agent::thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-teardown", None);
            s.note_session_path("s-teardown", &super::core_journal("s-teardown"));
        });
        let engine = StopAllEngine::new(&["sub-1", "sub-2"]);
        let (_notice_tx, notice_rx) = tokio::sync::mpsc::unbounded_channel();
        server
            .ahp_inner()
            .session_thread("s-teardown")
            .expect("session is live")
            .with_mut(|t| t.set_engine_for_test(Arc::clone(&engine) as _, notice_rx));
        // A real background task owned by the container.
        let (task_id, task) = manox_agent::background_task::register(
            "s-teardown".to_string(),
            "long job".to_string(),
            tokio_util::sync::CancellationToken::new(),
        );

        let params = json!({
            "channel": manox_ahp::channels::session::uri("s-teardown"),
            "sessions": ["s-teardown"],
            "mode": "stop-all",
        });
        let receipt = backend
            .extension(ext::commands::TEARDOWN, &params)
            .await
            .expect("stop-all is performed");
        assert_eq!(
            receipt,
            json!({
                "containers": [{
                    "session": "s-teardown",
                    "interruptedRuns": ["sub-1", "sub-2"],
                    "stoppedTasks": 1,
                    "archived": [],
                }]
            }),
            "the receipt names every cancellation issued: {receipt:?}"
        );
        assert!(
            engine.abort_count() >= 1,
            "the active-turn leg reached the engine"
        );
        // No waiting on delivery: the command returned while the task stop
        // (spawned onto the runtime inside `cancel`) drains on its own. The
        // settlement still lands, with TaskStop semantics — Stopped, the
        // user-cancel verdict, not the thread-teardown SessionEnded.
        assert!(
            wait_until(
                || task.status().is_terminal(),
                std::time::Duration::from_secs(10)
            )
            .await,
            "the background task never settled: {:?}",
            task.status()
        );
        assert_eq!(
            task.status(),
            manox_agent::background_task::TaskStatus::Stopped,
            "the dispose token settled the task with TaskStop semantics"
        );
        let _ = task_id;
        uninstall();
    }

    /// The REAL stop-all chain: a subagent run dispatched through the Steer
    /// tool's `AgentBus` (the model-facing surface, not a canned interrupt
    /// list), then `x-manox/teardown` `mode: "stop-all"` — the run settles
    /// out of the runtime's live table and the parent journal carries the
    /// `run/settled` row with the `aborted` vocabulary.
    #[tokio::test(flavor = "multi_thread")]
    async fn stop_all_settles_a_really_dispatched_run_with_the_aborted_vocabulary() {
        use manox_harness::subagent::RunObserver as _;
        use manox_harness::subagent::{
            Capabilities, RunEndInfo, RunInfo, StopReason, SubagentProvider, SubagentRun,
            SubagentRuntime,
        };

        // A scripted provider that holds the run live until cancelled, then
        // settles Aborted and fires the host observer — the same shape the
        // real spawn drive wires.
        struct HeldProvider {
            observer: Arc<manox_agent::subagent::SubagentRunObserver>,
        }
        #[async_trait::async_trait]
        impl SubagentProvider for HeldProvider {
            fn name(&self) -> &str {
                "held"
            }
            fn capabilities(&self) -> Capabilities {
                Capabilities {
                    agent_options: true,
                    output_schema: false,
                    depth_limit: true,
                    tool_filter: true,
                    permissions: true,
                    persona: true,
                    max_turns: true,
                }
            }
            async fn start(
                &self,
                request: manox_harness::subagent::types::ResolvedStartRequest,
            ) -> Result<SubagentRun, manox_harness::subagent::SubagentError> {
                self.observer.on_start(&RunInfo {
                    run_id: request.run_id.clone(),
                    provider: "held".to_string(),
                    label: request.inner.label.clone(),
                    kind: request.inner.kind.clone(),
                    model: None,
                    local: true,
                    budgets: request.inner.budgets,
                    tool_call_id: request.inner.tool_call_id.clone(),
                });
                let cancel = request.inner.cancel.clone();
                let run_id = request.run_id.clone();
                let label = request.inner.label.clone();
                let observer = Arc::clone(&self.observer);
                Ok(SubagentRun::new(
                    request.run_id,
                    cancel.clone(),
                    Box::pin(async move {
                        cancel.cancelled().await;
                        let result = manox_harness::subagent::RunResult {
                            output: String::new(),
                            structured: None,
                            diagnostic: None,
                            stop_reason: StopReason::Aborted,
                        };
                        observer.on_settled(&RunEndInfo {
                            run_id,
                            provider: "held".to_string(),
                            label,
                            local: true,
                            stop_reason: result.stop_reason.clone(),
                            output: result.output.clone(),
                        });
                        result
                    }),
                ))
            }
        }

        let _guards = install();
        let (server, backend) = backend_fixture().await;
        // A live container this process drives (fresh mint — no journal yet,
        // so the create cannot trip the cold-restore claim).
        create_session(&server, "s-teardown").await;
        // The container's journal exists on disk (the observer's run rows
        // cold-append into it: the test engine owns no journal route), and
        // the store row + path map give the batch gate and the live leg
        // their resolution inputs.
        seed_session(
            "s-teardown",
            "s-teardown",
            "/",
            vec![("e1", user("hi")), ("e2", turn_finish())],
        )
        .await;
        manox_agent::thread_store::global().with_mut(|s| {
            s.insert_summary_for_test("s-teardown", None);
            s.note_session_path("s-teardown", &super::core_journal("s-teardown"));
        });

        let journal = super::core_journal("s-teardown");
        let (notice_tx, _notice_rx) = tokio::sync::mpsc::unbounded_channel();
        let bus = Arc::new(manox_agent::steer_bus::AgentBus::new(
            "s-teardown".into(),
            notice_tx,
        ));
        let runtime = SubagentRuntime::new();
        let observer = Arc::new(manox_agent::subagent::SubagentRunObserver::new(
            "s-teardown".into(),
            tokio::sync::mpsc::unbounded_channel().0,
        ));
        runtime.register_provider_permanent(Arc::new(HeldProvider {
            observer: Arc::clone(&observer),
        }));
        bus.install_delegation_for_test(
            runtime,
            Arc::clone(&observer),
            vec![manox_harness::subagent::SubagentDefConfig {
                provider: "held".into(),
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
            }],
        );
        // The engine the stop-all waterfall reaches: its interrupt leg is
        // the bus's interrupt-all (the real production wiring).
        struct BusEngine {
            bus: Arc<manox_agent::steer_bus::AgentBus>,
            aborted: AtomicUsize,
        }
        impl manox_agent::thread_engine::ThreadEngine for BusEngine {
            fn is_running(&self) -> bool {
                false
            }
            fn history(&self) -> Vec<manox_agent::db::HistoryEntry> {
                Vec::new()
            }
            fn abort(&self) {
                self.aborted.fetch_add(1, Ordering::SeqCst);
            }
            fn interrupt_live_runs(&self) -> Vec<String> {
                self.bus.interrupt_all_runs()
            }
            fn run(&self, _prompt: String, _content: Vec<manox_harness::types::ContentBlock>) {}
            fn steer(
                &self,
                _prompt: String,
                _content: Vec<manox_harness::types::ContentBlock>,
                _origin: Option<String>,
            ) -> String {
                String::new()
            }
            fn cancel_steer(&self, _id: &str) -> bool {
                false
            }
            fn set_model(&self, _model: manox_harness::types::Model) {}
            fn set_thinking_level(&self, _level: Option<String>) {}
            fn open_session(&self, _path: std::path::PathBuf) {}
            fn active_session_path(&self) -> Option<std::path::PathBuf> {
                None
            }
            fn session_list(&self) -> Vec<manox_agent::db::ThreadSummary> {
                Vec::new()
            }
            fn request_token_usage(
                &self,
            ) -> std::collections::HashMap<String, manox_agent::language_model::TokenUsage>
            {
                std::collections::HashMap::new()
            }
            fn model(&self) -> Option<manox_harness::types::Model> {
                None
            }
            fn set_cwd(&self, _path: std::path::PathBuf) {}
        }
        let engine = Arc::new(BusEngine {
            bus: Arc::clone(&bus),
            aborted: AtomicUsize::new(0),
        });
        let (_engine_notice_tx, engine_notice_rx) = tokio::sync::mpsc::unbounded_channel();
        server
            .ahp_inner()
            .session_thread("s-teardown")
            .expect("session is live")
            .with_mut(|t| t.set_engine_for_test(Arc::clone(&engine) as _, engine_notice_rx));

        // Dispatch through the model-facing Steer tool, background so the
        // call returns now.
        use manox_harness::tool::AgentTool as _;
        let tool = manox_agent::steer_bus::SteerTool::new(
            Arc::clone(&bus),
            manox_harness::steer_bus::AgentId::Captain,
        );
        let ctx = manox_harness::tool::LocalToolContext::new(
            Arc::new(manox_harness::env::TokioExecutionEnv::new(
                std::env::temp_dir(),
            )),
            std::env::temp_dir(),
            Arc::new(manox_harness::tool::ToolState::default()),
        );
        let ack = tool
            .execute(
                "call-1",
                serde_json::json!({
                    "to": {"spawn": "Scout"},
                    "reason": "Dispatch",
                    "prompt": "work",
                    "description": "survey",
                    "run_in_background": true,
                }),
                tokio_util::sync::CancellationToken::new(),
                &ctx,
            )
            .await
            .expect("the dispatch starts");
        let ack_text = match &ack.content[0] {
            manox_harness::types::ContentBlock::Text { text, .. } => text.clone(),
            other => panic!("expected text: {other:?}"),
        };
        let ack_json: serde_json::Value = serde_json::from_str(&ack_text).unwrap();
        let run_id = ack_json["run_id"].as_str().unwrap().to_string();

        // The durable start row is the readiness signal.
        assert!(
            wait_until(
                || {
                    std::fs::read_to_string(&journal)
                        .map(|content| content.contains("run/started") && content.contains(&run_id))
                        .unwrap_or(false)
                },
                std::time::Duration::from_secs(30)
            )
            .await,
            "the run/started row never landed for {run_id}; journal tail:\n{}",
            journal_tail(&journal)
        );

        let params = serde_json::json!({
            "channel": manox_ahp::channels::session::uri("s-teardown"),
            "sessions": ["s-teardown"],
            "mode": "stop-all",
        });
        let receipt = backend
            .extension(ext::commands::TEARDOWN, &params)
            .await
            .expect("stop-all is performed");
        assert_eq!(
            receipt["containers"][0]["interruptedRuns"],
            serde_json::json!([run_id]),
            "the receipt names the run the bus actually interrupted: {receipt:?}"
        );

        // The settlement lands through the real chain: run/settled with the
        // aborted vocabulary, in the parent journal.
        assert!(
            wait_until(
                || {
                    std::fs::read_to_string(&journal).is_ok_and(|content| {
                        content.contains("run/settled")
                            && content.contains(&run_id)
                            && content.contains("\"settlement\":\"aborted\"")
                    })
                },
                std::time::Duration::from_secs(30)
            )
            .await,
            "the run/settled (aborted) row never landed for {run_id}; journal tail:\n{}",
            journal_tail(&journal)
        );
        uninstall();
    }

    /// Archive mode cascades the container tree through the catalogue's
    /// parent edges — children first, then the captain — and the archived
    /// children leave the catalogue walk's unarchived child partition.
    /// Another container's tree is untouched.
    #[tokio::test(flavor = "multi_thread")]
    async fn archive_mode_cascades_the_whole_tree() {
        let _guards = install();
        let (_server, backend) = backend_fixture().await;
        // Two containers, one with a materialized journal. `s-teardown`
        // carries two delegated children; `s-other` one — the cascade must
        // not cross the parent edge. The children live ON DISK (the
        // subagent stamp is the scan's child-partition classifier): the
        // teardown awaits a store refresh before resolving the cascade set,
        // so the set is computed against what the scan sees.
        seed_session(
            "s-teardown",
            "s-teardown",
            "/",
            vec![("e1", user("hi")), ("e2", turn_finish())],
        )
        .await;
        seed_child_session("sub-a", "s-teardown").await;
        seed_child_session("sub-b", "s-teardown").await;
        let store = manox_agent::thread_store::global();
        store.with_mut(|s| {
            s.insert_summary_for_test("s-teardown", None);
            s.insert_summary_for_test("s-other", None);
        });
        seed_session(
            "s-other",
            "s-other",
            "/",
            vec![("e1", user("hi")), ("e2", turn_finish())],
        )
        .await;
        seed_child_session("sub-other", "s-other").await;

        let params = json!({
            "channel": manox_ahp::channels::session::uri("s-teardown"),
            "sessions": ["s-teardown"],
            "mode": "archive",
        });
        let receipt = backend
            .extension(ext::commands::TEARDOWN, &params)
            .await
            .expect("archive is performed");
        assert_eq!(
            receipt,
            json!({
                "containers": [{
                    "session": "s-teardown",
                    "interruptedRuns": [],
                    "stoppedTasks": 0,
                    "archived": ["sub-a", "sub-b", "s-teardown"],
                }]
            }),
            "children archive before the captain: {receipt:?}"
        );

        // The whole tree reaches the archived state in the store: the
        // captain sits in the archived partition, the children carry the
        // flag, and the sibling container is untouched.
        store.read(|s| {
            let captain = s
                .summary_by_id("s-teardown")
                .expect("a materialized row survives the archive");
            assert!(captain.archived);
            for child in ["sub-a", "sub-b"] {
                let row = s.summary_by_id(child).expect("child row survives");
                assert!(row.archived, "{child} must be archived");
            }
            assert!(
                !s.summary_by_id("sub-other")
                    .expect("sibling child")
                    .archived
                    && !s
                        .summary_by_id("s-other")
                        .expect("sibling captain")
                        .archived,
                "another container's tree is untouched"
            );
        });

        // The catalogue reflects it: the archived rows leave the walk (the
        // captain from the ranked partition, the children from the
        // unarchived child partition); the sibling tree stays.
        let listed: Vec<String> = backend
            .list_sessions()
            .iter()
            .map(|s| s.resource.as_str().to_string())
            .collect();
        assert!(
            !listed.iter().any(|uri| {
                uri.ends_with("/s-teardown") || uri.ends_with("/sub-a") || uri.ends_with("/sub-b")
            }),
            "the archived tree left the catalogue: {listed:?}"
        );
        assert!(
            listed.iter().any(|uri| uri.ends_with("/s-other"))
                && listed.iter().any(|uri| uri.ends_with("/sub-other")),
            "the sibling container stays listed: {listed:?}"
        );
        uninstall();
    }

    /// The batch validates before the first write: an unknown id refuses
    /// the whole dispatch and nothing lands — no half-teared-down tree.
    #[tokio::test(flavor = "multi_thread")]
    async fn teardown_refuses_a_batch_with_an_unknown_session_without_partial_writes() {
        let _guards = install();
        let (_server, backend) = backend_fixture().await;
        seed_session("s-known", "s-known", "/", vec![("e1", user("hi"))]).await;
        manox_agent::thread_store::global()
            .with_mut(|s| s.insert_summary_for_test("s-known", None));

        let params = json!({
            "channel": manox_ahp::channels::session::uri("s-known"),
            "sessions": ["s-known", "s-ghost"],
            "mode": "archive",
        });
        let error = backend
            .extension(ext::commands::TEARDOWN, &params)
            .await
            .expect_err("an unknown id refuses the batch");
        assert_eq!(error.code(), manox_ahp::codes::ahp::SESSION_NOT_FOUND);
        // Nothing landed: the known row is still unarchived and listed.
        let listed: Vec<String> = backend
            .list_sessions()
            .iter()
            .map(|s| s.resource.as_str().to_string())
            .collect();
        assert!(
            listed.iter().any(|uri| uri.ends_with("/s-known")),
            "the known row never archived: {listed:?}"
        );
        uninstall();
    }

    /// A bad mode is an invalid argument, not a silent stop-all.
    #[tokio::test(flavor = "multi_thread")]
    async fn teardown_refuses_an_unknown_mode() {
        let _guards = install();
        let (_server, backend) = backend_fixture().await;
        for mode in ["", "delete", "Stop-All"] {
            let params = json!({
                "channel": manox_ahp::channels::session::uri("s-any"),
                "sessions": ["s-any"],
                "mode": mode,
            });
            let error = backend
                .extension(ext::commands::TEARDOWN, &params)
                .await
                .expect_err("an unknown mode refuses");
            assert_eq!(error.code(), manox_ahp::codes::rpc::INVALID_PARAMS);
        }
        // So does a payload with no sessions at all.
        let empty = json!({
            "channel": manox_ahp::channels::session::uri("s-any"),
            "mode": "stop-all",
        });
        let error = backend
            .extension(ext::commands::TEARDOWN, &empty)
            .await
            .expect_err("an empty batch refuses");
        assert_eq!(error.code(), manox_ahp::codes::rpc::INVALID_PARAMS);
        uninstall();
    }
}
