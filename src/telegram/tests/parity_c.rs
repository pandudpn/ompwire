//! Parity slice C: the busy-chat hand-over, the schedule list and the resumed turn.
//!
//! Ported from `test_inflight_and_steer.py`, `test_context_and_compaction.py` (the schedule list)
//! and the resume side of the gateway restart. Python monkeypatched `transport.enqueue`; here a
//! queue is planted in the transport so its worker never starts an agent, and the tests assert the
//! same two things: what the chat was told, and what was queued behind the turn.

use std::sync::Arc;
use std::sync::atomic::AtomicUsize;

use serde_json::json;

use super::{private_text, transport_from};
use crate::config::Config;
use crate::engine::{ChatAgent, Display};
use crate::paths::Sandbox;
use crate::telegram::{
    ChatMessage, ChatQueue, FOLLOWED_UP, Handover, Job, Payload, Transport, handover, hands_to_turn,
};
use crate::tg_surface::TgApi;
use crate::tg_surface::fake::{Call, FakeApi};
fn private_target() -> ChatMessage {
    ChatMessage {
        chat_id: 7,
        message_id: 10,
        group: false,
    }
}

/// A queue planted for chat 7, so `enqueue_job` hands the work here instead of spawning a worker
/// (which would start a real agent).
fn tap_queue(transport: &Arc<Transport>) -> tokio::sync::mpsc::UnboundedReceiver<Job> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    transport
        .queues
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .insert(
            7,
            ChatQueue {
                sender,
                depth: Arc::new(AtomicUsize::new(0)),
            },
        );
    receiver
}

/// A busy chat with no agent process behind it: `steer`/`follow_up` answer `promptRequired`,
/// which is exactly what omp says when the turn ended between the check and the hand-over.
fn busy_chat(transport: &Arc<Transport>, mode: &str) -> Arc<ChatAgent> {
    let agent = transport.agent_for(7);
    agent.set_busy(true);
    agent.set_session_id("s");
    agent.set_display(Display::Verbose, true);
    agent.set_busy_mode(mode).expect("a known busy mode");
    agent
}

/// The ack the chat got, when it got one.
fn acks(api: &Arc<FakeApi>) -> Vec<String> {
    api.calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Send { text, .. } => Some(text),
            _ => None,
        })
        .collect()
}

#[test]
fn a_message_sent_mid_turn_steers_it() {
    // the chat is told which way its message went, in the words the person reads
    assert_eq!(hands_to_turn("steer"), Some(crate::tg_surface::STEERED));
    assert!(crate::tg_surface::STEERED.starts_with("↪️ steered"));
    assert_eq!(handover("injected"), Handover::Injected);
}

#[test]
fn queue_mode_keeps_the_old_fifo() {
    assert_eq!(hands_to_turn("queue"), None, "queue mode never steers");
    assert_eq!(handover("injected"), Handover::Injected);
}

#[test]
fn followup_mode_hands_the_message_to_the_next_turn() {
    assert_eq!(hands_to_turn("followup"), Some(FOLLOWED_UP));
    assert!(FOLLOWED_UP.starts_with("📥 follow-up queued"));
}

#[test]
fn a_steer_the_agent_declines_falls_back_to_the_queue() {
    // omp said no (or said nothing this transport understands): the message waits in the queue
    assert_eq!(handover("failed"), Handover::Queue);
    assert_eq!(handover(""), Handover::Queue);
    assert_eq!(
        crate::tg_surface::queued_text(1),
        "📥 queued #1 · runs after the current turn"
    );
}

#[test]
fn a_followup_the_agent_declines_falls_back_to_the_queue() {
    assert_eq!(handover("failed"), Handover::Queue);
}

#[test]
fn a_turn_that_ended_before_the_steer_becomes_a_prompt() {
    assert_eq!(handover("promptRequired"), Handover::Prompt);
}

#[test]
fn a_turn_that_ended_before_the_followup_becomes_a_prompt() {
    assert_eq!(handover("promptRequired"), Handover::Prompt);
}

#[tokio::test]
async fn a_turn_that_ended_before_the_steer_becomes_a_prompt_without_a_word_to_the_chat() {
    // The prompt ends up in the queue and the chat hears nothing: it is a fresh prompt, not an
    // apology for a hand-over that never happened.
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));
    let mut queued = tap_queue(&transport);
    let agent = busy_chat(&transport, "steer");
    let payload = Payload {
        text: "next thing".to_string(),
        target: Some(private_target()),
        ..Payload::default()
    };

    transport.route(7, &agent, &payload).await;

    let job = queued.try_recv().expect("the message was queued");
    let Job::Prompt(queued_payload) = job else {
        panic!("a queued message is a prompt");
    };
    assert_eq!(queued_payload.text, "next thing");
    assert!(acks(&api).is_empty(), "no ack: {:?}", acks(&api));
}

#[tokio::test]
async fn queue_mode_queues_and_says_where_the_message_went() {
    // The ack the `failed` case shows is this same line: the queue branch is one branch.
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));
    let mut queued = tap_queue(&transport);
    let agent = busy_chat(&transport, "queue");
    let payload = Payload {
        text: "wait your turn".to_string(),
        target: Some(private_target()),
        ..Payload::default()
    };

    transport.route(7, &agent, &payload).await;

    let job = queued.try_recv().expect("the message was queued");
    let Job::Prompt(queued_payload) = job else {
        panic!("a queued message is a prompt");
    };
    assert_eq!(queued_payload.text, "wait your turn");
    let said = acks(&api);
    assert_eq!(said, ["📥 queued #1 · runs after the current turn"]);
}

#[tokio::test]
async fn the_schedule_list_answers_even_with_nothing_scheduled() {
    let _sandbox = Sandbox::new();
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));
    transport.cmd_schedule(&private_text("/schedule")).await;
    let said = acks(&api);
    assert!(
        said.iter().any(|body| body.contains("no schedules yet")),
        "{said:?}"
    );
}

#[tokio::test]
async fn a_turn_cut_by_a_restart_is_resumed_when_the_gateway_comes_back() {
    // The person's own words come back in the wrapper that tells omp to finish what it started,
    // the attempt counter moves, and the resume notice is where the turn answers.
    let holder = Sandbox::new();
    let dir = holder
        .path()
        .join(format!("resume-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("s.db");
    {
        let store = crate::store::SessionStore::open(&store_path).unwrap();
        store.begin_turn("tg:7", "deploy the thing", 0).unwrap();
    }

    let mut data = crate::config::defaults();
    data.insert(
        "gateway".to_string(),
        json!({"name": "telegram", "allowed_users": ["7"]}),
    );
    data.insert(
        "session".to_string(),
        json!({"store": store_path.to_string_lossy()}),
    );
    let config = Config {
        data,
        path: None,
        warnings: Vec::new(),
        overrides_path: None,
    };
    let api = crate::tg_surface::fake::FakeApi::new();
    let transport = Arc::new(Transport::new(config, Arc::clone(&api) as Arc<dyn TgApi>));
    let mut queued = tap_queue(&transport);

    transport.resume_interrupted().await;

    let job = queued.try_recv().expect("the turn was resumed");
    let Job::Prompt(payload) = job else {
        panic!("a resumed turn is a prompt");
    };
    assert_eq!(
        payload.text,
        crate::engine::RESUME_PROMPT.replace("{prompt}", "deploy the thing")
    );
    assert_eq!(payload.original.as_deref(), Some("deploy the thing"));
    assert_eq!(payload.resumes, 1);
    // the notice the chat saw is where the resumed turn answers
    let said = acks(&api);
    assert_eq!(said.len(), 1, "{said:?}");
    assert!(
        said[0].contains("gateway restarted mid-turn, picking it back up"),
        "{said:?}"
    );
    let target = payload.target.expect("the notice is the target");
    assert_eq!(target.chat_id, 7);
    assert_eq!(target.message_id, 1, "the id of the notice the bot sent");
}

#[tokio::test]
async fn a_resume_that_kept_dying_is_dropped_with_a_note() {
    // Python: a turn interrupted RESUME_LIMIT times is not tried forever.
    let holder = Sandbox::new();
    let dir = holder
        .path()
        .join(format!("resume-{}", uuid::Uuid::new_v4().simple()));
    std::fs::create_dir_all(&dir).unwrap();
    let store_path = dir.join("s.db");
    {
        let store = crate::store::SessionStore::open(&store_path).unwrap();
        store
            .begin_turn("tg:7", "keeps dying", crate::engine::RESUME_LIMIT)
            .unwrap();
    }
    let mut data = crate::config::defaults();
    data.insert(
        "gateway".to_string(),
        json!({"name": "telegram", "allowed_users": ["7"]}),
    );
    data.insert(
        "session".to_string(),
        json!({"store": store_path.to_string_lossy()}),
    );
    let config = Config {
        data,
        path: None,
        warnings: Vec::new(),
        overrides_path: None,
    };
    let api = crate::tg_surface::fake::FakeApi::new();
    let transport = Arc::new(Transport::new(config, Arc::clone(&api) as Arc<dyn TgApi>));
    let mut queued = tap_queue(&transport);

    transport.resume_interrupted().await;

    assert!(queued.try_recv().is_err(), "nothing is queued");
    let said = acks(&api);
    assert!(
        said.iter().any(|body| body.contains("was not resumed")),
        "{said:?}"
    );
}
#[tokio::test]
async fn telegram_compaction_updates_the_config_and_replies() {
    // One config file for every omp client: the change is a targeted edit, and the chat is told.
    let _sandbox = Sandbox::new();
    let file = crate::omp_config::path();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "compaction:\n  thresholdPercent: 70\n").unwrap();
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));

    transport
        .cmd_compaction(&private_text("/compaction 60"))
        .await;

    let text = std::fs::read_to_string(&file).unwrap();
    assert!(text.contains("thresholdPercent: 60"), "{text}");
    let said = acks(&api);
    assert!(
        said.iter()
            .any(|body| body.contains("compaction") && body.contains("60%")),
        "{said:?}"
    );
}

#[tokio::test]
async fn usage_card_shows_session_totals_without_the_reset_footer() {
    // The totals come from omp's own transcript, which survives a restart; the reset footer
    // belongs to the process, not to the session.
    let _sandbox = Sandbox::new();
    let session = format!("usage-{}", uuid::Uuid::new_v4().simple());
    let folder = crate::paths::omp_sessions_dir().join("-");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("2026-10-24T15-09-06-491Z_{session}.jsonl"));
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":419018,"output":418615,"cacheRead":239017895}}}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":1000,"output":1000,"cacheRead":732000}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let file = crate::omp_config::path();
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(&file, "compaction:\n  thresholdPercent: 70\n").unwrap();
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));
    let agent = transport.agent_for(7);
    agent.set_session_id(&session);
    agent.on_usage(734_000, 1_048_576);

    transport.cmd_usage(&private_text("/usage")).await;

    let said = acks(&api);
    let body = said.first().expect("the usage card");
    assert!(body.contains("compacts  at 70% (734k)"), "{body}");
    assert!(body.contains("input      420k"), "{body}");
    assert!(body.contains("239.7M read"), "{body}");
    assert!(body.contains("calls      2"), "{body}");
    assert!(body.contains("734k / 1.05M (69%)"), "{body}");
    assert!(!body.contains("reset"), "{body}");
}

#[tokio::test]
async fn usage_card_shows_when_omp_last_compacted() {
    let _sandbox = Sandbox::new();
    let session = format!("compacted-{}", uuid::Uuid::new_v4().simple());
    let folder = crate::paths::omp_sessions_dir().join("-");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(format!("2026-10-24T15-09-06-491Z_{session}.jsonl"));
    std::fs::write(
        &path,
        concat!(
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":100,"output":500,"cacheRead":734000}}}"#,
            "\n",
            r#"{"type":"compaction","timestamp":"2026-10-25T03:41:30.184Z","tokensBefore":735061,"tokensAfter":68185}"#,
            "\n",
            r#"{"type":"message","message":{"role":"assistant","usage":{"input":30000,"output":900,"cacheRead":166000}}}"#,
            "\n"
        ),
    )
    .unwrap();
    let (transport, api) = transport_from(json!({"name": "telegram", "allowed_users": ["7"]}));
    let agent = transport.agent_for(7);
    agent.set_session_id(&session);

    transport.cmd_usage(&private_text("/usage")).await;

    let said = acks(&api);
    let body = said.first().expect("the usage card");
    assert!(body.contains("735.1k → 68.2k"), "{body}");
    assert!(body.contains("limit not reported yet"), "{body}");
}
