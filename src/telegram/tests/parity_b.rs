//! Parity slice B: the Telegram commands, media, groups, buttons and catalog screens.
//!
//! Ported from the Python suite (`test_callbacks_and_guards.py`, `test_tg_commands.py`,
//! `test_telegram_media.py`, `test_telegram_groups.py`, `test_catalog.py`). Python monkeypatched
//! `transport.enqueue` and the agent's methods; the same seam here is a scripted [`FakeAgent`], so
//! each test asserts the same two things the Python one did: what the chat was told, and what the
//! agent was asked to do.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use frankenstein::updates::Update as TgUpdate;
use serde_json::{Value, json};

use super::update;
use crate::config::Config;
use crate::engine::{AgentConn, ChatAgent, Display};
use crate::paths::Sandbox;
use crate::rpc::{AgentError, PromptResult, Update as AgentUpdate};
use crate::telegram::{COMMANDS, Payload, Transport};
use crate::tg_surface::fake::{Call, FakeApi};
use crate::tg_surface::{Button, SendOptions, TgApi};

// ------------------------------------------------------------------ the scripted agent

/// A stand-in for the agent process: every call the transport makes is recorded, nothing spawns.
#[derive(Default)]
struct FakeAgent {
    prompts: std::sync::Mutex<Vec<String>>,
    renames: std::sync::Mutex<Vec<String>>,
    handoffs: std::sync::Mutex<Vec<String>>,
    asked: std::sync::Mutex<Vec<String>>,
    btw_answer: std::sync::Mutex<String>,
    export_error: std::sync::Mutex<Option<String>>,
    stats: std::sync::Mutex<Option<Value>>,
    stats_error: std::sync::Mutex<Option<String>>,
    news: std::sync::Mutex<usize>,
    session: std::sync::Mutex<String>,
    agent: std::sync::Mutex<Option<std::sync::Weak<ChatAgent>>>,
}

impl FakeAgent {
    fn prompts(&self) -> Vec<String> {
        self.prompts.lock().unwrap().clone()
    }

    fn renames(&self) -> Vec<String> {
        self.renames.lock().unwrap().clone()
    }

    fn handoffs(&self) -> Vec<String> {
        self.handoffs.lock().unwrap().clone()
    }

    fn asked(&self) -> Vec<String> {
        self.asked.lock().unwrap().clone()
    }

    fn news(&self) -> usize {
        *self.news.lock().unwrap()
    }

    fn answer_btw_with(&self, answer: &str) {
        *self.btw_answer.lock().unwrap() = answer.to_string();
    }

    fn fail_stats(&self, why: &str) {
        *self.stats_error.lock().unwrap() = Some(why.to_string());
    }

    fn fail_export(&self, why: &str) {
        *self.export_error.lock().unwrap() = Some(why.to_string());
    }

    fn with_stats(&self, stats: Value) {
        *self.stats.lock().unwrap() = Some(stats);
    }

    /// Point the scripted agent at the chat agent it answers for, so a `btw` record can be fed
    /// back the way omp's stream feeds it.
    fn link(&self, agent: &Arc<ChatAgent>) {
        *self.agent.lock().unwrap() = Some(Arc::downgrade(agent));
    }
}

#[async_trait::async_trait]
impl AgentConn for FakeAgent {
    fn alive(&self) -> bool {
        true
    }

    async fn state(&self) -> Result<Value, AgentError> {
        Ok(json!({"sessionId": self.session.lock().unwrap().clone()}))
    }

    async fn set_model(&self, _provider: &str, _model: &str) -> Result<Value, AgentError> {
        Ok(json!({}))
    }

    async fn set_thinking(&self, _level: &str) -> Result<(), AgentError> {
        Ok(())
    }

    async fn new_session(&self) -> Result<String, AgentError> {
        *self.news.lock().unwrap() += 1;
        Ok("fresh".to_string())
    }

    async fn fork(&self) -> Result<String, AgentError> {
        Ok("forked".to_string())
    }

    async fn compact(&self, _instructions: &str) -> Result<Value, AgentError> {
        Ok(json!({}))
    }

    async fn abort(&self) {}

    async fn steer(
        &self,
        _text: &str,
        _images: Vec<Value>,
        _timeout: Duration,
    ) -> (String, String) {
        ("injected".to_string(), String::new())
    }

    async fn follow_up(
        &self,
        _text: &str,
        _images: Vec<Value>,
        _timeout: Duration,
    ) -> (String, String) {
        ("injected".to_string(), String::new())
    }

    async fn session_stats(&self) -> Result<Value, AgentError> {
        if let Some(why) = self.stats_error.lock().unwrap().clone() {
            return Err(AgentError::Failed(why));
        }
        Ok(self
            .stats
            .lock()
            .unwrap()
            .clone()
            .unwrap_or_else(|| json!({})))
    }

    async fn set_session_name(&self, name: &str) -> Result<(), AgentError> {
        self.renames.lock().unwrap().push(name.to_string());
        Ok(())
    }

    async fn export_html(&self, path: &str) -> Result<String, AgentError> {
        if let Some(why) = self.export_error.lock().unwrap().clone() {
            return Err(AgentError::Failed(why));
        }
        std::fs::write(path, "<html>done</html>")
            .map_err(|error| AgentError::Failed(error.to_string()))?;
        Ok(path.to_string())
    }

    async fn btw(&self, question: &str) -> Result<Value, AgentError> {
        self.asked.lock().unwrap().push(question.to_string());
        let answer = self.btw_answer.lock().unwrap().clone();
        let pending = self
            .agent
            .lock()
            .unwrap()
            .as_ref()
            .and_then(std::sync::Weak::upgrade);
        if let Some(agent) = pending {
            // omp sends the record on its own stream; the answer can land before the waiter exists
            agent
                .on_update(AgentUpdate {
                    kind: "btw".into(),
                    session_id: "s".into(),
                    raw: json!({"type": "btw_record",
                                "record": {"id": "r1", "status": "complete", "answer": answer}}),
                })
                .await;
        }
        Ok(json!({"record": {"id": "r1", "status": "running"}}))
    }

    async fn handoff(&self, instructions: &str) -> Result<Value, AgentError> {
        self.handoffs.lock().unwrap().push(instructions.to_string());
        Ok(json!({"savedPath": "/tmp/handoff.md"}))
    }

    async fn prompt(
        &self,
        text: &str,
        _images: Vec<Value>,
        _timeout: Duration,
    ) -> Result<PromptResult, AgentError> {
        self.prompts.lock().unwrap().push(text.to_string());
        Ok(PromptResult {
            stop_reason: "end_turn".to_string(),
            usage: json!({}),
            text: String::new(),
            updates: Vec::new(),
        })
    }

    async fn close(&self) {}
}

// -------------------------------------------------------------------------- the harness

/// A transport over a sandboxed install: a real store, a recording Bot API, a scripted agent.
struct Harness {
    _sandbox: Sandbox,
    data: serde_json::Map<String, Value>,
    dir: PathBuf,
    api: Arc<FakeApi>,
    transport: Arc<Transport>,
    agent: Arc<ChatAgent>,
    client: Arc<FakeAgent>,
}

fn config_for(data: serde_json::Map<String, Value>) -> Config {
    Config {
        data,
        path: None,
        warnings: Vec::new(),
        overrides_path: None,
    }
}

/// The config every harness test runs on: one allowed user (7), a store and an incoming folder in
/// the sandbox, and an agent command that is not installed so nothing can be spawned by accident.
fn base_data(dir: &std::path::Path) -> serde_json::Map<String, Value> {
    let mut config = config_for(crate::config::defaults());
    config.set("acp", "command", json!("/nonexistent-omp-for-tests"));
    config.set("gateway", "name", json!("telegram"));
    config.set(
        "session",
        "store",
        json!(dir.join("s.db").to_string_lossy().to_string()),
    );
    config.set(
        "files",
        "incoming_dir",
        json!(dir.join("incoming").to_string_lossy().to_string()),
    );
    config.set("gateway", "allowed_users", json!(["7"]));
    config.data
}

fn build(data: serde_json::Map<String, Value>) -> (Arc<Transport>, Arc<FakeApi>) {
    let api = FakeApi::new();
    let transport = Arc::new(Transport::new(
        config_for(data),
        Arc::clone(&api) as Arc<dyn TgApi>,
    ));
    (transport, api)
}

impl Harness {
    fn new() -> Harness {
        let sandbox = Sandbox::new();
        let dir = sandbox.path().join("case");
        std::fs::create_dir_all(&dir).unwrap();
        let data = base_data(&dir);
        let (transport, api) = build(data.clone());
        let agent = transport.agent_for(7);
        let client = Arc::new(FakeAgent::default());
        client.link(&agent);
        agent.set_client(Some(client.clone() as Arc<dyn AgentConn>));
        agent.set_session_id("abcdef12");
        Harness {
            _sandbox: sandbox,
            data,
            dir,
            api,
            transport,
            agent,
            client,
        }
    }

    /// A second process over the same install: nothing lives in memory any more.
    fn restart(&self) -> (Arc<Transport>, Arc<FakeApi>, Arc<ChatAgent>, Arc<FakeAgent>) {
        let (transport, api) = build(self.data.clone());
        let agent = transport.agent_for(7);
        let client = Arc::new(FakeAgent::default());
        client.link(&agent);
        agent.set_client(Some(client.clone() as Arc<dyn AgentConn>));
        (transport, api, agent, client)
    }

    fn texts(&self) -> Vec<String> {
        self.api.texts()
    }

    fn answers(&self) -> Vec<String> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Answer { text, .. } => Some(text),
                _ => None,
            })
            .collect()
    }

    fn edits(&self) -> Vec<(String, bool)> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Edit {
                    text, has_keyboard, ..
                } => Some((text, has_keyboard)),
                _ => None,
            })
            .collect()
    }

    fn keys(&self) -> Vec<(String, String)> {
        self.api
            .calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Send {
                    keyboard: Some(keyboard),
                    ..
                } => Some(
                    keyboard
                        .rows
                        .iter()
                        .flatten()
                        .map(|button| match button {
                            Button::Callback { text, data } => (text.clone(), data.clone()),
                            Button::Url { text, url } => (text.clone(), url.clone()),
                        })
                        .collect::<Vec<(String, String)>>(),
                ),
                _ => None,
            })
            .flatten()
            .collect()
    }
}

/// An update carrying a pressed button, from `user`.
fn pressed(data: &str, user: u64) -> TgUpdate {
    update(json!({"update_id": 90, "callback_query": {
        "id": "cb-1",
        "from": {"id": user, "is_bot": false, "first_name": "Pandu"},
        "chat_instance": "ci",
        "data": data,
        "message": {
            "message_id": 30, "date": 0,
            "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": true, "first_name": "vidura"},
            "text": "card",
        },
    }}))
}

/// A message a person typed, as `/stop` reads it.
fn typed(text: &str) -> TgUpdate {
    update(json!({"update_id": 91, "message": {
        "message_id": 31, "date": 0,
        "chat": {"id": 7, "type": "private"},
        "from": {"id": 7, "is_bot": false, "first_name": "Pandu"},
        "text": text,
    }}))
}

/// A prompt as a message carries it: where the answer goes, as a chat message would.
fn submitted(text: &str) -> Payload {
    Payload::new(
        text,
        Some(crate::telegram::ChatMessage {
            chat_id: 7,
            message_id: 31,
            group: false,
        }),
    )
}

/// Give the spawned worker a moment to take what was queued, without a fixed sleep.
async fn settle() {
    for _ in 0..50 {
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
}

async fn wait_for(mut ready: impl FnMut() -> bool) {
    for _ in 0..400 {
        if ready() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(4)).await;
    }
    panic!("the condition never held");
}

// ------------------------------------------------------------------ option buttons

#[tokio::test]
async fn an_option_button_sends_the_option_text_as_the_next_prompt() {
    let h = Harness::new();
    h.agent
        .set_pending_options(vec!["postgres".to_string(), "mysql".to_string()]);
    h.transport.on_callback(&pressed("qo:1", 7)).await;
    wait_for(|| h.client.prompts() == vec!["mysql".to_string()]).await;

    assert_eq!(h.client.prompts(), vec!["mysql".to_string()]);
    // a second tap on the same card cannot send it again
    assert!(h.agent.pending_options().is_empty());
    let edits = h.edits();
    assert!(
        edits.iter().any(|(body, _)| body.contains("mysql")),
        "{edits:?}"
    );
}

#[tokio::test]
async fn an_option_offered_before_a_restart_still_answers_after_it() {
    // Seen live: the bot asked with options, the gateway restarted, and the tap said "that option
    // expired" because the choices lived only in memory.
    let h = Harness::new();
    h.agent
        .offer_options(&["postgres".to_string(), "mysql".to_string()], "")
        .await
        .unwrap();

    let (transport, api, _agent, client) = h.restart();
    transport.on_callback(&pressed("qo:1", 7)).await;
    wait_for(|| client.prompts() == vec!["mysql".to_string()]).await;
    let answers: Vec<String> = api
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Answer { text, .. } => Some(text),
            _ => None,
        })
        .collect();
    assert_eq!(answers, vec!["sent".to_string()]);

    // the card is spent once answered
    let spent: Vec<String> = {
        let before = answers.len();
        transport.on_callback(&pressed("qo:0", 7)).await;
        api.calls()
            .into_iter()
            .filter_map(|call| match call {
                Call::Answer { text, .. } => Some(text),
                _ => None,
            })
            .skip(before)
            .collect()
    };
    assert_eq!(spent, vec!["that option expired".to_string()]);
    assert_eq!(client.prompts(), vec!["mysql".to_string()]);
}

#[tokio::test]
async fn other_answer_removes_the_buttons() {
    let h = Harness::new();
    h.agent
        .offer_options(&["postgres".to_string(), "mysql".to_string()], "")
        .await
        .unwrap();
    h.agent
        .set_pending_options(vec!["postgres".to_string(), "mysql".to_string()]);

    h.transport.on_callback(&pressed("qo:other", 7)).await;
    let edits = h.edits();
    assert_eq!(edits.len(), 1, "{edits:?}");
    assert!(!edits[0].1, "no keyboard left: {edits:?}");
    assert!(edits[0].0.contains("postgres"), "the options stay readable");

    // a late tap on the retired card sends nothing
    h.transport.on_callback(&pressed("qo:0", 7)).await;
    settle().await;
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
}

#[tokio::test]
async fn a_message_about_something_else_waits_for_the_open_question() {
    let h = Harness::new();
    h.agent
        .set_pending_options(vec!["fix it".to_string(), "change the format".to_string()]);
    h.transport
        .submit(7, submitted("one more issue: CI is red"))
        .await;
    settle().await;
    assert!(
        h.client.prompts().is_empty(),
        "it did not run ahead of the answer"
    );
    assert!(
        h.texts().iter().any(|text| text.starts_with("⏸️ held #1")),
        "{:?}",
        h.texts()
    );

    h.transport.on_callback(&pressed("qo:0", 7)).await;
    wait_for(|| h.client.prompts().len() == 2).await;
    assert_eq!(
        h.client.prompts(),
        vec![
            "fix it".to_string(),
            "one more issue: CI is red".to_string()
        ]
    );
    assert!(h.agent.pending_options().is_empty());
}

#[tokio::test]
async fn other_answer_takes_the_next_message_as_the_answer() {
    let h = Harness::new();
    h.agent
        .set_pending_options(vec!["a".to_string(), "b".to_string()]);
    h.transport.submit(7, submitted("unrelated thing")).await;
    h.transport.on_callback(&pressed("qo:other", 7)).await;
    h.transport.submit(7, submitted("neither, use c")).await;
    h.transport.submit(7, submitted("after the answer")).await;
    wait_for(|| h.client.prompts().len() == 3).await;
    assert_eq!(
        h.client.prompts(),
        vec![
            "neither, use c".to_string(),
            "unrelated thing".to_string(),
            "after the answer".to_string()
        ]
    );
}

#[tokio::test]
async fn skip_releases_what_was_held() {
    let h = Harness::new();
    h.agent.set_pending_options(vec!["a".to_string()]);
    h.transport.submit(7, submitted("do this instead")).await;
    settle().await;
    assert!(h.client.prompts().is_empty());

    h.transport.on_callback(&pressed("qo:skip", 7)).await;
    wait_for(|| h.client.prompts() == vec!["do this instead".to_string()]).await;
    assert!(h.agent.pending_options().is_empty());
}

// ------------------------------------------------------------------- omp's own ask

#[tokio::test]
async fn an_ask_option_button_answers_the_question_instead_of_sending_its_label() {
    let h = Harness::new();
    let answer = h.agent.push_ask_for_test("ask-1", 1, &["teh", "kopi"]);
    h.transport.on_callback(&pressed("qo:1", 7)).await;

    let taken = answer.await.expect("the answer reached omp");
    // the index omp offered, not "kopi" as a prompt
    assert_eq!(taken["answers"][0]["selectedOptions"][0], "kopi");
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
    h.agent.close_ask_for_test();
    assert!(h.agent.pending_ask().is_none());
}

#[tokio::test]
async fn an_ask_skip_cancels_the_question() {
    let h = Harness::new();
    let answer = h.agent.push_ask_for_test("ask-1", 1, &["teh", "kopi"]);
    h.transport.on_callback(&pressed("qo:skip", 7)).await;

    let taken = answer.await.expect("the skip reached omp");
    // a bare `cancelled` aborts the whole turn; `timedOut` answers with omp's recommendation
    assert_eq!(taken["timedOut"], true);
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
    h.agent.close_ask_for_test();
    assert!(h.agent.pending_ask().is_none());
}

#[tokio::test]
async fn a_typed_message_answers_the_open_ask() {
    let h = Harness::new();
    let answer = h.agent.push_ask_for_test("ask-1", 1, &["teh", "kopi"]);
    h.transport.submit(7, submitted("es teh tanpa gula")).await;

    let taken = answer.await.expect("the typed answer reached omp");
    assert_eq!(taken["answers"][0]["customInput"], "es teh tanpa gula");
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
}

#[tokio::test]
async fn a_message_typed_after_the_answer_becomes_a_prompt_again() {
    let h = Harness::new();
    h.agent.push_ask_for_test("ask-1", 1, &["teh"]);
    h.transport.submit(7, submitted("teh")).await;
    settle().await;
    // the reader hands the answer over and clears the question
    h.agent.close_ask_for_test();
    h.transport.submit(7, submitted("lanjut yang tadi")).await;
    wait_for(|| h.client.prompts() == vec!["lanjut yang tadi".to_string()]).await;
    assert_eq!(h.client.prompts(), vec!["lanjut yang tadi".to_string()]);
}

#[tokio::test]
async fn what_was_held_goes_out_only_after_the_ask_closes() {
    // A multi-question ask keeps `pending_ask` set: releasing early would run a second turn.
    let h = Harness::new();
    let _pending = h.agent.push_ask_for_test("ask-1", 2, &["pagi", "sore"]);
    // something is already waiting on the question, the way a held message does
    h.transport
        .held
        .lock()
        .unwrap()
        .insert(7, vec![submitted("abaikan, jawab pertanyaan tadi")]);

    h.transport.on_callback(&pressed("qo:0", 7)).await;
    // the first answer went to omp and it moved on to its next question: still open, nothing runs
    assert!(h.agent.pending_ask().is_some());
    settle().await;
    assert!(
        h.client.prompts().is_empty(),
        "released while the ask was open: {:?}",
        h.client.prompts()
    );

    // the last answer lands
    h.agent.close_ask_for_test();
    wait_for(|| h.client.prompts() == vec!["abaikan, jawab pertanyaan tadi".to_string()]).await;
}

#[tokio::test]
async fn an_ask_that_closed_before_the_tap_reports_the_stale_card() {
    let h = Harness::new();
    h.agent.push_ask_for_test("ask-1", 1, &["teh"]);
    h.transport.on_callback(&pressed("qo:3", 7)).await;
    settle().await;
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
    assert_eq!(h.answers(), vec!["that option expired".to_string()]);
}

#[tokio::test]
async fn a_stale_option_button_says_so_instead_of_sending() {
    let h = Harness::new();
    h.transport.on_callback(&pressed("qo:3", 7)).await;
    settle().await;
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
    assert_eq!(h.answers(), vec!["that option expired".to_string()]);
}

#[tokio::test]
async fn page_counter_buttons_do_nothing() {
    let h = Harness::new();
    let mut seen: Vec<Vec<String>> = Vec::new();
    for data in ["sk:noop", "lg:noop"] {
        let before = h.answers().len();
        h.transport.on_callback(&pressed(data, 7)).await;
        seen.push(
            h.answers()
                .into_iter()
                .skip(before)
                .collect::<Vec<String>>(),
        );
    }
    // answered quietly, no "bad callback"
    assert_eq!(seen, vec![vec![String::new()], vec![String::new()]]);
}

#[tokio::test]
async fn a_button_from_someone_else_is_ignored() {
    let h = Harness::new();
    h.agent.set_pending_options(vec!["yes".to_string()]);
    h.transport.on_callback(&pressed("qo:0", 99)).await;
    settle().await;
    assert!(h.client.prompts().is_empty(), "{:?}", h.client.prompts());
    assert!(h.api.calls().is_empty(), "{:?}", h.api.calls());
}

// ------------------------------------------------------- commands during a turn

#[tokio::test]
async fn new_and_yolo_wait_for_a_running_turn() {
    let h = Harness::new();
    h.agent.set_busy(true);
    h.transport.cmd_new(&typed("/new")).await;
    h.transport.cmd_yolo(&typed("/yolo")).await;
    settle().await;
    assert_eq!(h.client.news(), 0, "the running turn was not cut");
    let texts = h.texts();
    assert!(
        texts
            .iter()
            .filter(|text| text.contains("still running"))
            .count()
            >= 2,
        "{texts:?}"
    );
}

// ---------------------------------------------------------------------- /stop

#[tokio::test]
async fn stop_closes_a_question_that_would_have_held_every_later_message() {
    // Seen live (chat 749994884, 2026-11-11): a stale options card from a process that had been
    // replaced held "continue", /stop cancelled nothing and left the card, so the next "continue"
    // was held too.
    let h = Harness::new();
    h.agent.set_busy(true);
    h.agent.set_pending_options(vec![
        "merge now".to_string(),
        "merge and release".to_string(),
        "review first".to_string(),
    ]);
    h.transport.submit(7, submitted("continue")).await;
    settle().await;
    assert!(
        !h.agent.pending_options().is_empty(),
        "the question is still open, so nothing ran yet"
    );
    assert!(h.client.prompts().is_empty());

    h.transport.cmd_stop(&typed("/stop")).await;
    wait_for(|| h.client.prompts() == vec!["continue".to_string()]).await;
    // the card is settled, so the next message is not held behind it
    assert!(h.agent.pending_options().is_empty());
}

#[tokio::test]
async fn stop_says_so_when_it_closed_a_question() {
    let h = Harness::new();
    h.agent.set_busy(true);
    h.agent
        .set_pending_options(vec!["yes".to_string(), "no".to_string()]);
    h.transport.cmd_stop(&typed("/stop")).await;
    assert!(h.agent.pending_options().is_empty());
    let texts = h.texts();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("question was closed")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn stop_with_no_open_question_still_reports_the_cancel() {
    // The common case must not grow a misleading sentence about a question.
    let h = Harness::new();
    h.transport.cmd_stop(&typed("/stop")).await;
    assert_eq!(h.texts(), vec!["nothing running".to_string()]);
}

// ----------------------------------------------------------------------- /busy

#[tokio::test]
async fn busy_without_an_argument_offers_the_three_modes() {
    let h = Harness::new();
    h.transport.cmd_busy(&typed("/busy")).await;
    let data: Vec<String> = h.keys().into_iter().map(|(_, data)| data).collect();
    assert_eq!(data, ["busy:steer", "busy:followup", "busy:queue"]);
    assert_eq!(h.agent.busy_mode(), "steer");
}

#[tokio::test]
async fn busy_with_an_argument_stores_the_chat_preference() {
    let h = Harness::new();
    h.transport.cmd_busy(&typed("/busy followup")).await;
    assert_eq!(h.agent.busy_mode(), "followup");
    let stored = h
        .agent
        .store()
        .prefs(h.agent.key())
        .unwrap()
        .get("busy")
        .cloned();
    assert_eq!(stored.as_deref(), Some("followup"));
    let texts = h.texts();
    assert!(
        !texts.is_empty() && texts[0].contains("followup"),
        "{texts:?}"
    );
}

#[tokio::test]
async fn a_busy_button_changes_the_mode_and_marks_it() {
    let h = Harness::new();
    h.transport.on_callback(&pressed("busy:queue", 7)).await;
    assert_eq!(h.agent.busy_mode(), "queue");
    assert_eq!(h.answers(), vec!["busy: queue".to_string()]);
    let edits = h.edits();
    assert!(
        edits.iter().any(|(body, _)| body.contains("queue")),
        "{edits:?}"
    );

    // the card that comes back marks the mode
    h.transport.cmd_busy(&typed("/busy")).await;
    let labels = h.keys();
    let queue = labels
        .iter()
        .find(|(_, data)| data == "busy:queue")
        .map(|(label, _)| label.clone())
        .expect("a queue button");
    assert!(queue.starts_with("• "), "{queue}");
    let steer = labels
        .iter()
        .find(|(_, data)| data == "busy:steer")
        .map(|(label, _)| label.clone())
        .expect("a steer button");
    assert!(!steer.starts_with("• "), "{steer}");
}

#[tokio::test]
async fn busy_rejects_a_mode_it_does_not_know() {
    let h = Harness::new();
    h.transport.cmd_busy(&typed("/busy sometimes")).await;
    assert_eq!(h.agent.busy_mode(), "steer"); // the old mode stands
    let texts = h.texts();
    assert!(!texts.is_empty() && texts[0].contains("/busy"), "{texts:?}");
}

#[tokio::test]
async fn setting_the_mode_it_already_has_answers_anyway() {
    let h = Harness::new();
    h.transport.cmd_busy(&typed("/busy steer")).await; // steer is the default
    assert_eq!(h.agent.busy_mode(), "steer");
    // nothing was written for a no-op
    let stored = h
        .agent
        .store()
        .prefs(h.agent.key())
        .unwrap()
        .get("busy")
        .cloned();
    assert_eq!(stored, None);
    let texts = h.texts();
    assert!(
        !texts.is_empty() && texts[0].contains("already"),
        "{texts:?}"
    );
}

// ------------------------------------------------------------------- /sessions

/// One omp transcript in the sandbox, so `/sessions` has something to list.
fn session_file(h: &Harness, id: &str, cwd: &str, bytes: usize) {
    let folder = h._sandbox.path().join("home/.omp/agent/sessions/slug");
    std::fs::create_dir_all(&folder).unwrap();
    let header = json!({"type": "session", "id": id, "cwd": cwd}).to_string();
    let mut body = format!("{header}\n");
    body.push_str(&"x".repeat(bytes));
    std::fs::write(folder.join(format!("2026-10-26T04-00-00_{id}.jsonl")), body).unwrap();
}

#[tokio::test]
async fn sessions_offers_a_resume_button_per_session() {
    let h = Harness::new();
    let cwd = h.agent.cwd();
    session_file(&h, "aaa11111", &cwd, 12);
    std::thread::sleep(Duration::from_millis(10));
    session_file(&h, "bbb22222", &cwd, 34);
    h.agent.set_session_id("bbb22222");
    h.transport.cmd_sessions(&typed("/sessions")).await;
    let labels = h.keys();
    let data: Vec<String> = labels.iter().map(|(_, data)| data.clone()).collect();
    assert_eq!(
        data,
        ["ses:bbb22222", "ses:aaa11111"],
        "the full id travels, newest first"
    );
    let aaa = labels
        .iter()
        .find(|(_, data)| data == "ses:aaa11111")
        .map(|(label, _)| label.clone())
        .unwrap();
    assert!(aaa.starts_with("aaa11111 · "), "{aaa}");
    assert!(labels.iter().all(|(label, data)| {
        // this chat's own session is marked and the other is not
        if data == "ses:aaa11111" {
            label.starts_with("aaa11111")
        } else {
            label.starts_with("• ")
        }
    }));
}

#[tokio::test]
async fn a_session_button_resumes_that_session() {
    let h = Harness::new();
    let resumed: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let seen = Arc::clone(&resumed);
    let client: Arc<dyn AgentConn> = h.client.clone();
    h.agent.set_connector(Arc::new(move |request| {
        seen.lock().unwrap().push(request.resume.clone());
        let client = Arc::clone(&client);
        Box::pin(async move { Ok(client) })
    }));

    h.transport
        .on_callback(&pressed("ses:aaa11111-full-id", 7))
        .await;
    assert_eq!(h.answers(), vec!["resuming…".to_string()]);
    wait_for(|| !resumed.lock().unwrap().is_empty()).await;
    assert_eq!(
        *resumed.lock().unwrap(),
        vec!["aaa11111-full-id".to_string()]
    );
    wait_for(|| h.texts().iter().any(|text| text.contains("resumed"))).await;
}

#[tokio::test]
async fn sessions_and_resume_wait_for_a_running_turn() {
    let h = Harness::new();
    h.agent.set_busy(true);
    h.transport.cmd_sessions(&typed("/sessions")).await;
    h.transport.on_callback(&pressed("ses:aaa11111", 7)).await;
    let texts = h.texts();
    assert!(
        texts.iter().any(|text| text.contains("still running")),
        "{texts:?}"
    );
    assert_eq!(h.answers(), vec!["a turn is running".to_string()]);
    assert!(
        !texts.iter().any(|text| text.contains("resumed")),
        "{texts:?}"
    );
}

// ---------------------------------------------------------------------- /stats

#[tokio::test]
async fn stats_reports_the_counters_omp_reports() {
    let h = Harness::new();
    h.client.with_stats(json!({
        "sessionId": "s", "userMessages": 3, "assistantMessages": 4, "toolCalls": 7,
        "totalMessages": 7, "premiumRequests": 2, "cost": 0.25,
        "tokens": {"input": 1200, "output": 800, "cacheRead": 300, "cacheWrite": 40,
                   "total": 2040},
    }));
    h.transport.cmd_stats(&typed("/stats")).await;
    let body = h.texts().first().cloned().unwrap_or_default();
    assert!(body.contains("abcdef12"), "{body}");
    assert!(body.contains("1.2k") && body.contains("800"), "{body}");
    assert!(body.contains("7 calls"), "{body}");
    assert!(body.contains("$0.2500"), "{body}");
    assert!(body.contains("2 requests"), "{body}");
}

#[tokio::test]
async fn stats_says_what_went_wrong_instead_of_raising() {
    let h = Harness::new();
    h.client.fail_stats("agent is not running");
    h.transport.cmd_stats(&typed("/stats")).await;
    let texts = h.texts();
    assert!(
        texts
            .iter()
            .any(|text| text.contains("agent is not running")),
        "{texts:?}"
    );
}

// ----------------------------------------------------------------------- /name

#[tokio::test]
async fn name_renames_the_session() {
    let h = Harness::new();
    h.transport
        .cmd_name(&typed("/name deploy the hotfix"))
        .await;
    assert_eq!(h.client.renames(), vec!["deploy the hotfix".to_string()]);
    let texts = h.texts();
    assert!(
        texts.iter().any(|text| text.contains("deploy the hotfix")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn name_without_a_name_only_says_how_to_use_it() {
    let h = Harness::new();
    h.transport.cmd_name(&typed("/name")).await;
    assert!(h.client.renames().is_empty());
    let texts = h.texts();
    assert!(texts.iter().any(|text| text.contains("/name")), "{texts:?}");
}

// --------------------------------------------------------------------- /export

#[tokio::test]
async fn export_sends_the_html_file_as_a_document() {
    let h = Harness::new();
    h.transport.cmd_export(&typed("/export")).await;
    wait_for(|| {
        h.api
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Document { .. }))
    })
    .await;
    let documents: Vec<String> = h
        .api
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::Document { path, .. } => Some(path),
            _ => None,
        })
        .collect();
    assert_eq!(documents.len(), 1, "{documents:?}");
    assert!(documents[0].ends_with("abcdef12.html"), "{}", documents[0]);
    // a document, not a photo
    assert!(
        !h.api
            .calls()
            .iter()
            .any(|call| matches!(call, Call::Photo { .. }))
    );
    assert!(h.texts().is_empty(), "{:?}", h.texts());
}

#[tokio::test]
async fn export_says_what_went_wrong_instead_of_raising() {
    let h = Harness::new();
    h.client.fail_export("export refused");
    h.transport.cmd_export(&typed("/export")).await;
    let texts = h.texts();
    assert!(
        texts.iter().any(|text| text.contains("export refused")),
        "{texts:?}"
    );
}

#[tokio::test]
async fn export_that_cannot_be_sent_still_says_where_the_file_is() {
    let h = Harness::new();
    h.api.fail_next_file(crate::tg_surface::TgError::Rejected(
        "file is too big".to_string(),
    ));
    h.transport.cmd_export(&typed("/export")).await;
    let texts = h.texts();
    let body = texts.first().cloned().unwrap_or_default();
    assert!(body.contains("file is too big"), "{texts:?}");
    assert!(body.contains(".html"), "the path is named: {texts:?}");
}

// -------------------------------------------------------------------- /handoff

#[tokio::test]
async fn handoff_passes_the_instructions_and_reports_the_session() {
    let h = Harness::new();
    h.transport
        .cmd_handoff(&typed("/handoff keep the plan"))
        .await;
    assert_eq!(h.client.handoffs(), vec!["keep the plan".to_string()]);
    let texts = h.texts();
    let body = texts.first().cloned().unwrap_or_default();
    assert!(
        body.contains("abcdef12"),
        "the session card names the session: {body}"
    );
    assert!(body.contains("/tmp/handoff.md"), "{body}");
}

#[tokio::test]
async fn handoff_waits_for_a_running_turn() {
    let h = Harness::new();
    h.agent.set_busy(true);
    h.transport.cmd_handoff(&typed("/handoff go")).await;
    assert!(h.client.handoffs().is_empty());
    let texts = h.texts();
    assert!(
        texts.iter().any(|text| text.contains("still running")),
        "{texts:?}"
    );
}

// ------------------------------------------------------------------------ /btw

#[tokio::test]
async fn btw_answers_while_a_turn_is_running() {
    let h = Harness::new();
    h.agent.set_busy(true);
    h.client.answer_btw_with("Di Jakarta, 31 derajat.");
    h.transport.cmd_btw(&typed("/btw cuaca jakarta?")).await;
    assert_eq!(h.client.asked(), vec!["cuaca jakarta?".to_string()]);
    let texts = h.texts();
    let body = texts.first().cloned().unwrap_or_default();
    assert!(body.contains("Di Jakarta, 31 derajat."), "{body}");
    // the question is quoted above the answer
    assert!(body.contains("cuaca jakarta?"), "{body}");
}

#[tokio::test]
async fn btw_without_a_question_only_says_how_to_use_it() {
    let h = Harness::new();
    h.transport.cmd_btw(&typed("/btw")).await;
    assert!(h.client.asked().is_empty());
    let texts = h.texts();
    assert!(texts.iter().any(|text| text.contains("/btw")), "{texts:?}");
}

// ------------------------------------------------------------- the command catalog

#[tokio::test]
async fn every_command_in_the_menu_has_its_own_handler() {
    // /reasoning was listed once while its handler was gone: the agent got it and nothing answered.
    for (name, _) in COMMANDS {
        let h = Harness::new();
        let before = h.api.calls().len();
        h.transport
            .run_command(name, &typed(&format!("/{name}")))
            .await;
        settle().await;
        // an answer, or work handed to the agent (/context and /compact are prompts)
        assert!(
            h.api.calls().len() > before || !h.client.prompts().is_empty(),
            "/{name} answered nothing at all"
        );
    }
}

#[tokio::test]
async fn skills_command_is_the_grid_not_the_command_search() {
    // A second `cmd_skills` once shadowed the catalog grid: the grid must not answer the command
    // search, and the search must not replace the grid.
    let h = Harness::new();
    let folder = h._sandbox.path().join("home/.omp/agent/skills/demo");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(
        folder.join("SKILL.md"),
        "---\nname: demo\ndescription: demo skill\n---\n\n## Heading\n\nbody text\n",
    )
    .unwrap();

    h.agent
        .set_advertised_commands(vec!["compact".to_string(), "fork".to_string()]);
    h.transport.cmd_commands(&typed("/commands")).await;
    let search = h.texts().first().cloned().unwrap_or_default();
    assert!(search.contains("2 match(es)"), "{search}");
    assert!(search.contains("compact"), "{search}");

    h.transport.cmd_skills(&typed("/skills")).await;
    let grid = h.texts().last().cloned().unwrap_or_default();
    assert!(grid.contains("🧩 skills"), "{grid}");
    let data: Vec<String> = h.keys().into_iter().map(|(_, data)| data).collect();
    assert_eq!(data, ["skv:0"], "{data:?}");
}

#[tokio::test]
async fn show_skill_sends_the_card_and_the_body() {
    // Transport once lacked the html helpers, so tapping a skill crashed.
    let h = Harness::new();
    let folder = h._sandbox.path().join("home/.omp/agent/skills/demo");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join("SKILL.md");
    std::fs::write(
        &path,
        "---\nname: demo\ndescription: demo skill\n---\n\n## Heading\n\nbody text\n",
    )
    .unwrap();
    let skills = crate::catalog::list_skills(&crate::catalog::skill_dirs(), Some(&h.dir));
    h.transport.skill_cache.lock().unwrap().insert(42, skills);

    h.transport.show_skill(42, 0).await;
    let texts = h.texts();
    assert!(!texts.is_empty(), "nothing was sent");
    assert!(texts[0].contains("demo"), "{:?}", texts[0]);
    let html_head = h
        .api
        .calls()
        .into_iter()
        .any(|call| matches!(call, Call::Send { html: true, text, .. } if text == texts[0]));
    assert!(html_head, "the card goes out as HTML: {:?}", h.api.calls());
    assert!(
        texts.iter().skip(1).any(|text| text.contains("Heading")),
        "{texts:?}"
    );
}

// ----------------------------------------------------------------- login noise

#[test]
fn login_noise_is_not_forwarded_to_the_chat() {
    for noise in [
        "Local shortcut (this machine only): http://localhost:1/launch",
        "Preferred port 54545 unavailable, using port 39865",
        "Waiting for browser authentication...",
    ] {
        assert!(
            crate::telegram::LOGIN_NOISE
                .iter()
                .any(|part| noise.contains(part)),
            "{noise:?} is not named as noise"
        );
        assert!(
            !crate::telegram::login_line_wanted(noise, &[]),
            "{noise:?} would reach the chat"
        );
    }
}

// ------------------------------------------------------------- groups and channels

#[tokio::test]
async fn groups_are_quiet_until_they_ask() {
    // The tool trace and the reasoning stay out of a chat other people read.
    let sandbox = Sandbox::new();
    let dir = sandbox.path().join("case");
    std::fs::create_dir_all(&dir).unwrap();
    let mut data = base_data(&dir);
    data.get_mut("stream")
        .and_then(Value::as_object_mut)
        .expect("the stream section")
        .insert("show_tool_calls".to_string(), json!(true));
    data.get_mut("stream")
        .and_then(Value::as_object_mut)
        .expect("the stream section")
        .insert("show_reasoning".to_string(), json!(true));

    let (transport, _api) = build(data.clone());
    let private = transport.agent_for(7);
    assert!(private.verbose());
    assert!(private.reasoning());

    let group = transport.agent_for(-1001111);
    assert!(!group.reasoning(), "reasoning is quiet in a shared chat");
    group.set_display(Display::Verbose, true);

    // a new process reads the choice back
    let (again, _api2) = build(data);
    let group = again.agent_for(-1001111);
    assert!(group.verbose());
}

#[test]
fn the_bot_sends_every_message_without_a_link_preview() {
    // A URL in an answer became a preview card, which read as a file the bot had attached
    // (api.github.com/meta showed up as meta.json under an options card).
    let params = crate::tg_surface::BotApi::message_params(
        7,
        "see https://api.github.com/meta",
        &SendOptions::default(),
    );
    let preview = params.link_preview_options.expect("a preview setting");
    assert_eq!(preview.is_disabled, Some(true));
}

// ------------------------------------------------------------------- media

fn media_message(field: &str, media: Value) -> TgUpdate {
    let mut message = json!({
        "message_id": 40, "date": 0,
        "chat": {"id": 7, "type": "private"},
        "from": {"id": 7, "is_bot": false, "first_name": "Pandu"},
    });
    message[field] = media;
    update(json!({"update_id": 41, "message": message}))
}

fn video() -> Value {
    json!({"file_id": "v", "file_unique_id": "u", "width": 1920, "height": 1080,
           "duration": 7, "mime_type": "video/mp4", "file_size": 10})
}

#[tokio::test]
async fn a_video_is_saved_and_handed_to_the_agent_as_a_path() {
    // The silence that started this: a clip arrived, no handler took it, nothing was answered.
    let h = Harness::new();
    *h.api.bytes.lock().unwrap() = b"clip-bytes".to_vec();
    h.transport.on_media(&media_message("video", video())).await;
    wait_for(|| !h.client.prompts().is_empty()).await;

    let prompts = h.client.prompts();
    assert_eq!(prompts.len(), 1, "{prompts:?}");
    let prompt = &prompts[0];
    assert!(prompt.starts_with("[video] "), "{prompt}");
    assert!(prompt.contains("video/mp4"), "{prompt}");
    assert!(
        prompt.contains("7s") && prompt.contains("1920x1080"),
        "{prompt}"
    );

    let saved: Vec<PathBuf> = std::fs::read_dir(h.dir.join("incoming/7"))
        .expect("the incoming folder")
        .flatten()
        .map(|entry| entry.path())
        .collect();
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(std::fs::read(&saved[0]).unwrap(), b"clip-bytes");
    assert!(prompt.contains(&saved[0].display().to_string()), "{prompt}");
}

#[tokio::test]
async fn a_voice_note_and_a_sticker_are_read_as_their_own_kind() {
    let h = Harness::new();
    *h.api.bytes.lock().unwrap() = b"clip-bytes".to_vec();
    for (field, media, kind, mime) in [
        (
            "voice",
            json!({"file_id": "a", "file_unique_id": "u", "duration": 3,
                   "mime_type": "audio/ogg", "file_size": 10}),
            "voice note",
            "audio/ogg",
        ),
        (
            "sticker",
            json!({"file_id": "s", "file_unique_id": "u", "type": "regular",
                   "width": 512, "height": 512, "is_animated": false, "is_video": false,
                   "emoji": "🔥", "file_size": 10}),
            "sticker",
            "image/webp",
        ),
    ] {
        h.client.prompts.lock().unwrap().clear();
        h.transport.on_media(&media_message(field, media)).await;
        wait_for(|| !h.client.prompts().is_empty()).await;
        let prompts = h.client.prompts();
        assert!(
            prompts
                .first()
                .map(|prompt| prompt.starts_with(&format!("[{kind}] ")))
                .unwrap_or(false),
            "{kind}: {prompts:?} texts={:?}",
            h.texts()
        );
        assert!(prompts[0].contains(mime), "{kind}: {}", prompts[0]);
    }
}

#[tokio::test]
async fn a_caption_travels_with_the_clip() {
    let h = Harness::new();
    *h.api.bytes.lock().unwrap() = b"clip-bytes".to_vec();
    let mut media = video();
    media["caption"] = json!("cek detik ke-3");
    let mut message = json!({
        "message_id": 40, "date": 0,
        "chat": {"id": 7, "type": "private"},
        "from": {"id": 7, "is_bot": false, "first_name": "Pandu"},
        "video": media,
        "caption": "cek detik ke-3",
    });
    message["caption"] = json!("cek detik ke-3");
    h.transport
        .on_media(&update(json!({"update_id": 42, "message": message})))
        .await;
    wait_for(|| !h.client.prompts().is_empty()).await;
    assert!(
        h.client.prompts()[0].contains("cek detik ke-3"),
        "{:?}",
        h.client.prompts()
    );
}

#[test]
fn none_of_these_handlers_take_a_plain_text_message() {
    // The text path must not be stolen: neither media nor the unsupported handler takes prose.
    let plain = super::private_text("halo");
    let message = match &plain.content {
        frankenstein::updates::UpdateContent::Message(message) => message,
        other => panic!("{other:?}"),
    };
    assert!(crate::telegram::media_of(message).is_none());
    assert!(crate::telegram::unreadable_kind(message).is_none());
}

#[test]
fn the_update_log_names_what_arrived() {
    // `text=''` read the same as an empty message; the kind is what made this hard to spot.
    use tracing_subscriber::layer::SubscriberExt;

    let sandbox = Sandbox::new();
    let dir = sandbox.path().join("case");
    std::fs::create_dir_all(&dir).unwrap();
    let (transport, _api) = build(base_data(&dir));

    let lines: Arc<std::sync::Mutex<Vec<String>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let subscriber = tracing_subscriber::registry().with(CaptureLines(Arc::clone(&lines)));
    let upd = media_message("video", video());
    tracing::subscriber::with_default(subscriber, || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async { transport.log_update(&upd).await });
    });
    let lines = lines.lock().unwrap().clone();
    assert!(
        lines.iter().any(|line| line.contains("attachment=video")),
        "{lines:?}"
    );
}

/// Keeps every event's message text, so the update log can be read back.
struct CaptureLines(Arc<std::sync::Mutex<Vec<String>>>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for CaptureLines {
    fn on_event(
        &self,
        event: &tracing::Event<'_>,
        _context: tracing_subscriber::layer::Context<'_, S>,
    ) {
        struct Grab(String);
        impl tracing::field::Visit for Grab {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                if field.name() == "message" {
                    self.0 = format!("{value:?}");
                }
            }
        }
        let mut grab = Grab(String::new());
        event.record(&mut grab);
        self.0.lock().unwrap().push(grab.0);
    }
}

#[test]
fn every_kind_of_message_is_ignored_once_it_is_edited() {
    // An edit must not run a turn a second time. Python probed a photo, an image document and a
    // video through the registered handlers; `route` decides on the edit before it looks at the
    // content, so this pins the kinds its own table does not carry.
    use crate::telegram::{Route, route};

    let kinds = [
        (
            "photo",
            json!({"photo": [{"file_id": "p", "file_unique_id": "p", "width": 9, "height": 9}]}),
        ),
        (
            "image document",
            json!({"document": {"file_id": "d", "file_unique_id": "u",
                                "mime_type": "image/png"}}),
        ),
        (
            "sticker",
            json!({"sticker": {"file_id": "s", "file_unique_id": "u", "type": "regular",
                               "width": 1, "height": 1, "is_animated": false,
                               "is_video": false}}),
        ),
        (
            "voice note",
            json!({"voice": {"file_id": "v", "file_unique_id": "u", "duration": 3}}),
        ),
    ];
    for (label, extra) in kinds {
        let mut message = json!({
            "message_id": 50, "date": 0,
            "chat": {"id": 7, "type": "private"},
            "from": {"id": 7, "is_bot": false, "first_name": "Pandu"},
        });
        if let (Some(target), Some(source)) = (message.as_object_mut(), extra.as_object()) {
            for (key, value) in source {
                target.insert(key.clone(), value.clone());
            }
        }
        let fresh = update(json!({"update_id": 51, "message": message}));
        let edited = update(json!({"update_id": 52, "edited_message": message}));
        assert_ne!(route(&fresh), Route::Ignore, "a new {label} is handled");
        assert_eq!(
            route(&edited),
            Route::Ignore,
            "an edited {label} runs nothing"
        );
    }
}
