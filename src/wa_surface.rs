//! The WhatsApp output side: how one chat (a person or a group) shows a turn.
//!
//! WhatsApp has no inline buttons for a linked device, so every choice is a numbered list and the
//! answer is the number typed back. The transport reads that number; this module only writes. A sent
//! message can be edited, which is how a question or an approval turns into its outcome instead of
//! leaving a stale list that still looks open.

use std::path::Path;
use std::sync::{Mutex, Weak};
use std::time::Duration;

use async_trait::async_trait;

use crate::engine::{self, FloodWait, PlanItem, PostKind, SentId, Surface, TypingGuard};
use crate::format::{self, TOOL_LINE_WIDTH, now_wib};
use crate::tg_html::{self, JobCard, ToolTrace};
use crate::wa_client::{chunks, markdown_messages};

pub const WHATSAPP_LIMIT: usize = 4000; // WhatsApp takes ~65k; past a screen a phone stops being readable

pub const STEERED: &str = "↪️ steered · the agent reads this at its next step";
pub const FOLLOWED_UP: &str = "📥 follow-up queued · it runs right after this turn";
pub const SKIP_WORDS: [&str; 3] = ["0", "skip", "lewati"];

pub fn held_text(position: usize) -> String {
    format!(
        "⏸️ held #{position} · answer the question above first (a number, your own words, or 0 to skip)"
    )
}

pub fn queued_text(position: usize) -> String {
    format!("📥 queued #{position} · runs after the current turn")
}

/// A status card in WhatsApp markup: bold title, aligned rows in a code block, footer.
pub fn card(title: &str, subtitle: &str, rows: &[(String, String)], footer: &str) -> String {
    let head = if subtitle.is_empty() {
        format!("*{title}*")
    } else {
        format!("*{title}* · _{subtitle}_")
    };
    let mut parts = vec![head];
    let pairs: Vec<(&str, &str)> = rows
        .iter()
        .filter(|(_, value)| !value.is_empty())
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect();
    if !pairs.is_empty() {
        let width = pairs
            .iter()
            .map(|(key, _)| key.chars().count())
            .max()
            .unwrap_or(0);
        let body = pairs
            .iter()
            .map(|(key, value)| {
                format!("{key}{}  {value}", " ".repeat(width - key.chars().count()))
            })
            .collect::<Vec<_>>()
            .join("\n");
        parts.push(format!("```{body}```"));
    }
    if !footer.is_empty() {
        parts.push(format!("_{footer}_"));
    }
    parts.join("\n")
}

pub fn numbered(options: &[String]) -> String {
    options
        .iter()
        .enumerate()
        .map(|(index, option)| format!("*{}.* {option}", index + 1))
        .collect::<Vec<_>>()
        .join("\n")
}

/// One tool call as a WhatsApp message: a header line and one fenced block of detail.
pub fn tool_text(trace: &ToolTrace) -> String {
    let tool = if trace.tool.is_empty() {
        trace.kind.as_str()
    } else {
        trace.tool.as_str()
    };
    let tool = if tool.is_empty() { "tool" } else { tool };
    let mut head = format!(
        "{} *{}*",
        tg_html::tool_icon(tool),
        tg_html::tool_label(tool)
    );
    if trace.status == "in_progress" {
        head.push_str(" · _running_");
    } else if !trace.status.is_empty() && trace.status != "completed" && trace.status != "pending" {
        head.push_str(&format!(" · _{}_", trace.status));
    }

    let width = TOOL_LINE_WIDTH + 40;
    let mut lines: Vec<String> = Vec::new();
    let command: Vec<&str> = trace.command.split('\n').collect();
    if !trace.command.is_empty() {
        lines.push(format!("$ {}", format::clip(command[0], 1, width)));
        lines.extend(
            command
                .iter()
                .skip(1)
                .take(5)
                .map(|line| format!("  {}", format::clip(line, 1, width))),
        );
        if command.len() > 6 {
            lines.push("  …".to_string());
        }
    } else if !trace.title.is_empty() {
        lines.push(format::clip(&trace.title, 1, width));
    }
    if !trace.subagent.is_empty() {
        lines.push(format::clip(
            &format!("subagent: {}", trace.subagent),
            1,
            width,
        ));
    }
    if !trace.brief.is_empty() {
        lines.push(format::clip(&format!("task: {}", trace.brief), 1, width));
    }
    let tail = trace.steps.len().saturating_sub(4);
    lines.extend(
        trace.steps[tail..]
            .iter()
            .map(|step| format::clip(&format!("  · {step}"), 1, width)),
    );
    if !trace.output.trim().is_empty() {
        lines.push(format::clip(
            &trace.output,
            format::TOOL_OUTPUT_LINES,
            TOOL_LINE_WIDTH,
        ));
    }
    if lines.is_empty() {
        return head;
    }
    // a fence keeps the command and its output monospace and stops WhatsApp reading *x* in it
    head + "\n```" + &lines.join("\n").replace("```", "'''") + "```"
}

/// What a WhatsApp surface needs from the transport: one chat, one sender.
#[async_trait]
pub trait Channel: Send + Sync {
    async fn send_text(&self, chat: &str, text: &str) -> Option<String>;
    async fn edit_text(&self, chat: &str, message_id: &str, text: &str);
    async fn send_file(&self, chat: &str, path: &Path, as_photo: bool);
    async fn presence(&self, chat: &str, typing: bool);
    fn open_question(&self, chat: &str, size: usize);
    fn open_approval(&self, chat: &str, token: &str, size: usize);
    fn close_approval(&self, chat: &str);
    fn open_schedule(&self, chat: &str, name: &str);
}

/// One chat on WhatsApp. The transport is held weakly: a chat agent holds its surface, the
/// transport holds every chat agent, and an owning reference here would keep the pair alive for the
/// life of the process.
pub struct WhatsAppSurface {
    channel: Weak<dyn Channel>,
    chat: String,
    options_message: Mutex<Option<String>>,
    options_listed: Mutex<String>,
    options_question: Mutex<String>,
}

impl WhatsAppSurface {
    pub fn new(channel: Weak<dyn Channel>, chat: impl Into<String>) -> WhatsAppSurface {
        WhatsAppSurface {
            channel,
            chat: chat.into(),
            options_message: Mutex::new(None),
            options_listed: Mutex::new(String::new()),
            options_question: Mutex::new(String::new()),
        }
    }

    pub fn chat(&self) -> &str {
        &self.chat
    }

    fn channel_of(&self) -> Option<std::sync::Arc<dyn Channel>> {
        self.channel.upgrade()
    }
}

#[async_trait]
impl Surface for WhatsAppSurface {
    fn label(&self) -> &str {
        &self.chat
    }

    fn limit(&self) -> usize {
        WHATSAPP_LIMIT
    }

    async fn post(&self, body: &str, kind: PostKind) -> Result<Option<SentId>, FloodWait> {
        // an answer is cut on its markdown, so a code block split across messages stays code
        let parts = if kind == PostKind::Text {
            markdown_messages(body, WHATSAPP_LIMIT)
        } else {
            chunks(body, WHATSAPP_LIMIT)
        };
        let Some(channel) = self.channel_of() else {
            return Ok(None);
        };
        let mut sent: Option<String> = None;
        for part in parts {
            sent = channel.send_text(&self.chat, &part).await;
        }
        Ok(sent.map(SentId::key))
    }

    fn trace(&self, trace: &ToolTrace) -> String {
        tool_text(trace)
    }

    fn plan(&self, items: &[PlanItem]) -> String {
        let done = items
            .iter()
            .filter(|item| item.status == "completed")
            .count();
        let mut lines = vec![format!("📋 *Todo* · _{done}/{} done_", items.len())];
        for item in items {
            let text = match item.status.as_str() {
                "completed" => format!("~{}~", item.content),
                "in_progress" => format!("*{}*", item.content),
                _ => item.content.clone(),
            };
            let mark = match item.status.as_str() {
                "completed" => "☑️",
                "in_progress" => "▶️",
                _ => "⬜",
            };
            lines.push(format!("{mark} {text}"));
        }
        lines.join("\n")
    }

    fn reasoning(&self, text: &str) -> String {
        format!("🧠 *reasoning*\n```{text}```")
    }

    fn advisor(&self, notes: &[crate::tg_html::AdvisorNote]) -> String {
        let body = notes
            .iter()
            .map(|note| {
                format!(
                    "{} {}\n{}",
                    engine::severity_mark(&note.severity),
                    note.severity,
                    note.note
                )
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        format!("⚖️ *advisor*\n```{body}```")
    }

    fn dropped(&self, count: i64) -> String {
        format!("_… {count} tool call(s) not shown_")
    }

    fn join(&self, blocks: &[String]) -> String {
        blocks.join("\n\n")
    }

    fn job(&self, card: &JobCard) -> String {
        let details = engine::job_details(card);
        let width = details
            .iter()
            .map(|(label, _)| label.chars().count())
            .max()
            .unwrap_or(0);
        let body = details
            .iter()
            .map(|(label, value)| {
                format!(
                    "{label}{}  {value}",
                    " ".repeat(width - label.chars().count())
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "🤖 *subagent* - {} · _{}_\n```{body}```",
            card.name,
            engine::job_line(card)
        )
    }

    fn jobs(&self, group: &[JobCard], spawned: i64) -> String {
        let word = if spawned == 1 { "agent" } else { "agents" };
        let background = if group.iter().any(|card| card.detached) {
            "background "
        } else {
            ""
        };
        let mut lines: Vec<String> = Vec::new();
        for card in group {
            lines.push(engine::job_row(card));
            if !card.task.is_empty() {
                lines.push(format!("  {}", card.task));
            }
        }
        let totals = engine::group_totals(group);
        if !totals.is_empty() {
            lines.push(String::new());
            lines.push(totals);
        }
        format!(
            "🤖 *subagent* (spawned {spawned} {background}{word})\n```{}```",
            lines.join("\n")
        )
    }

    async fn typing(&self) -> TypingGuard {
        let Some(channel) = self.channel_of() else {
            return TypingGuard::none();
        };
        let chat = self.chat.clone();
        let (stop_sender, mut stop) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
            // WhatsApp drops the "typing…" state after ~25s; refresh it while the turn runs
            loop {
                channel.presence(&chat, true).await;
                tokio::select! {
                    _ = &mut stop => break,
                    () = tokio::time::sleep(Duration::from_secs_f64(10.0)) => {}
                }
            }
            channel.presence(&chat, false).await;
        });
        // the task pauses presence itself once it is told to stop
        TypingGuard::new(move || {
            let _ = stop_sender.send(());
        })
    }

    async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
        let listed = numbered(options);
        let asked = question.trim().to_string();
        *lock(&self.options_listed) = listed.clone();
        *lock(&self.options_question) = asked.clone();
        let title = format!(
            "❓ {}",
            if asked.is_empty() {
                "pick an answer"
            } else {
                &asked
            }
        );
        let body = card(
            &title,
            "reply with a number, your own words, or 0 to skip",
            &[],
            "",
        ) + &format!("\n\n{listed}\n\n_messages sent before you answer wait for it_");
        let Some(channel) = self.channel_of() else {
            return Ok(());
        };
        let sent = channel.send_text(&self.chat, &body).await;
        *lock(&self.options_message) = sent;
        channel.open_question(&self.chat, options.len());
        Ok(())
    }

    async fn retire_options(&self, note: &str) -> anyhow::Result<()> {
        let message = lock(&self.options_message).take();
        let Some(message) = message else {
            return Ok(());
        };
        let asked = lock(&self.options_question).clone();
        let listed = lock(&self.options_listed).clone();
        let title = format!("❓ {}", if asked.is_empty() { "question" } else { &asked });
        let body = card(&title, note, &[], "") + &format!("\n\n{listed}");
        if let Some(channel) = self.channel_of() {
            channel.edit_text(&self.chat, &message, &body).await;
        }
        Ok(())
    }

    async fn ask_permission(
        &self,
        token: &str,
        kind: &str,
        detail: &str,
        labels: &[String],
    ) -> anyhow::Result<Option<SentId>> {
        let mut body = card(
            "🛡️ approval needed",
            kind,
            &[],
            "reply with the number · the run waits",
        );
        if !detail.is_empty() {
            body.push_str(&format!(
                "\n```{}```",
                clip_chars(detail, 1200).replace("```", "'''")
            ));
        }
        body.push_str("\n\n");
        body.push_str(&numbered(labels));
        let Some(channel) = self.channel_of() else {
            return Ok(None);
        };
        let sent = channel.send_text(&self.chat, &body).await;
        channel.open_approval(&self.chat, token, labels.len());
        Ok(sent.map(SentId::key))
    }

    async fn settle_permission(
        &self,
        handle: Option<&SentId>,
        kind: &str,
        detail: &str,
        outcome: &str,
        expired: bool,
    ) -> anyhow::Result<()> {
        let Some(channel) = self.channel_of() else {
            return Ok(());
        };
        channel.close_approval(&self.chat);
        let body = if expired {
            card(
                "🛡️ approval",
                &format!("expired · {}", now_wib()),
                &[("tool".to_string(), kind.to_string())],
                "no answer in time, the tool call was denied",
            )
        } else {
            card(
                "🛡️ approval",
                &format!("{outcome} · {}", now_wib()),
                &[("tool".to_string(), kind.to_string())],
                "decision recorded",
            )
        };
        let mut body = body;
        if !detail.is_empty() {
            body.push_str(&format!(
                "\n```{}```",
                clip_chars(detail, 800).replace("```", "'''")
            ));
        }
        if let Some(handle) = handle.and_then(SentId::as_str) {
            channel.edit_text(&self.chat, handle, &body).await;
        }
        Ok(())
    }

    async fn send_file(&self, path: &Path, as_photo: bool) -> anyhow::Result<()> {
        if let Some(channel) = self.channel_of() {
            channel.send_file(&self.chat, path, as_photo).await;
        }
        Ok(())
    }

    async fn offer_schedule(
        &self,
        name: &str,
        expression: &str,
        gateway: &str,
        prompt: &str,
    ) -> anyhow::Result<()> {
        let body = card(
            "🗓️ schedule",
            expression,
            &[
                ("delivers to".to_string(), gateway.to_string()),
                ("prompt".to_string(), clip_chars(prompt, 200)),
            ],
            "nothing runs until you confirm",
        ) + "\n\n*1.* Create schedule\n*2.* Cancel";
        if let Some(channel) = self.channel_of() {
            channel.send_text(&self.chat, &body).await;
            channel.open_schedule(&self.chat, name);
        }
        Ok(())
    }

    async fn notice(&self, text: &str) -> anyhow::Result<Option<SentId>> {
        self.post(text, PostKind::Text)
            .await
            .map_err(|flood| anyhow::anyhow!("flood control, wait {:.0}s", flood.window))
    }
}

fn lock<T>(cell: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    cell.lock().unwrap_or_else(|poison| poison.into_inner())
}

/// Python's `text[:n]`, by characters rather than bytes.
fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<(String, String)>>,
        edits: Mutex<Vec<(String, String, String)>>,
        files: Mutex<Vec<(String, String, bool)>>,
        typing: Mutex<Vec<(String, bool)>>,
        questions: Mutex<Vec<(String, usize)>>,
        approvals: Mutex<Vec<(String, String, usize)>>,
        approvals_closed: Mutex<Vec<String>>,
        schedules: Mutex<Vec<(String, String)>>,
    }

    #[async_trait]
    impl Channel for Recorder {
        async fn send_text(&self, chat: &str, text: &str) -> Option<String> {
            let mut sent = self.sent.lock().unwrap();
            sent.push((chat.to_string(), text.to_string()));
            Some(format!("m{}", sent.len()))
        }

        async fn edit_text(&self, chat: &str, message_id: &str, text: &str) {
            self.edits.lock().unwrap().push((
                chat.to_string(),
                message_id.to_string(),
                text.to_string(),
            ));
        }

        async fn send_file(&self, chat: &str, path: &Path, as_photo: bool) {
            self.files.lock().unwrap().push((
                chat.to_string(),
                path.to_string_lossy().into_owned(),
                as_photo,
            ));
        }

        async fn presence(&self, chat: &str, typing: bool) {
            self.typing.lock().unwrap().push((chat.to_string(), typing));
        }

        fn open_question(&self, chat: &str, size: usize) {
            self.questions
                .lock()
                .unwrap()
                .push((chat.to_string(), size));
        }

        fn open_approval(&self, chat: &str, token: &str, size: usize) {
            self.approvals
                .lock()
                .unwrap()
                .push((chat.to_string(), token.to_string(), size));
        }

        fn close_approval(&self, chat: &str) {
            self.approvals_closed.lock().unwrap().push(chat.to_string());
        }

        fn open_schedule(&self, chat: &str, name: &str) {
            self.schedules
                .lock()
                .unwrap()
                .push((chat.to_string(), name.to_string()));
        }
    }

    const CHAT: &str = "6282122274139@s.whatsapp.net";

    fn surface() -> (Arc<Recorder>, WhatsAppSurface) {
        let recorder = Arc::new(Recorder::default());
        let channel: Arc<dyn Channel> = recorder.clone();
        (
            recorder,
            WhatsAppSurface::new(Arc::downgrade(&channel), CHAT),
        )
    }

    fn texts(recorder: &Recorder) -> Vec<String> {
        recorder
            .sent
            .lock()
            .unwrap()
            .iter()
            .map(|(_, text)| text.clone())
            .collect()
    }

    #[test]
    fn a_card_aligns_its_rows_in_a_fence() {
        let body = card(
            "📊 status",
            "",
            &[
                ("turns".to_string(), "3".to_string()),
                ("tools".to_string(), "9".to_string()),
            ],
            "send /help",
        );
        assert_eq!(body, "*📊 status*\n```turns  3\ntools  9```\n_send /help_");
    }

    #[test]
    fn a_card_skips_empty_rows_and_puts_the_subtitle_underline() {
        assert_eq!(card("t", "sub", &[], ""), "*t* · _sub_");
        assert_eq!(
            card("t", "", &[("a".to_string(), String::new())], ""),
            "*t*"
        );
    }

    #[test]
    fn answers_are_numbered_in_whatsapp_bold() {
        assert_eq!(
            numbered(&["teh".to_string(), "kopi".to_string()]),
            "*1.* teh\n*2.* kopi"
        );
    }

    #[test]
    fn a_tool_trace_keeps_its_command_and_output_in_one_fence() {
        let trace = ToolTrace {
            tool: "bash".to_string(),
            command: "ls -la".to_string(),
            output: "total 0".to_string(),
            status: "in_progress".to_string(),
            ..ToolTrace::default()
        };
        let body = tool_text(&trace);
        assert!(body.contains("*bash* · _running_"), "{body}");
        assert!(body.contains("```$ ls -la\ntotal 0```"), "{body}");
    }

    #[test]
    fn a_trace_with_nothing_to_show_is_only_its_head() {
        let trace = ToolTrace {
            tool: "todo".to_string(),
            ..ToolTrace::default()
        };
        assert_eq!(
            tool_text(&trace),
            format!("{} *todo*", tg_html::tool_icon("todo"))
        );
    }

    #[test]
    fn the_plan_marks_each_status_and_counts_what_is_done() {
        let items = vec![
            PlanItem {
                content: "baca".into(),
                status: "completed".into(),
            },
            PlanItem {
                content: "tulis".into(),
                status: "in_progress".into(),
            },
            PlanItem {
                content: "uji".into(),
                status: "pending".into(),
            },
        ];
        let body = surface().1.plan(&items);
        assert_eq!(
            body,
            "📋 *Todo* · _1/3 done_\n☑️ ~baca~\n▶️ *tulis*\n⬜ uji"
        );
    }

    #[tokio::test]
    async fn an_answer_is_cut_on_its_markdown() {
        let (recorder, surface) = surface();
        let code = (0..700)
            .map(|index| format!("line {index}"))
            .collect::<Vec<_>>()
            .join("\n");
        let body = format!("Intro.\n\n```bash\n{code}\n```");
        surface.post(&body, PostKind::Text).await.unwrap();
        let sent = texts(&recorder);
        assert!(sent.len() > 1);
        for part in &sent {
            assert_eq!(part.matches("```").count() % 2, 0);
        }
    }

    #[tokio::test]
    async fn a_notice_is_converted_and_a_rendered_trace_is_not() {
        let (recorder, surface) = surface();
        surface.post("**penting**", PostKind::Text).await.unwrap();
        surface.post("*penting*", PostKind::Trace).await.unwrap();
        assert_eq!(
            texts(&recorder),
            vec!["*penting*".to_string(), "*penting*".to_string()]
        );
    }

    #[tokio::test]
    async fn asking_a_question_posts_the_heading_and_opens_the_slot() {
        let (recorder, surface) = surface();
        surface
            .offer_options(&["teh".to_string(), "kopi".to_string()], "Minum apa?")
            .await
            .unwrap();
        let asked = texts(&recorder).pop().unwrap();
        assert!(asked.contains("Minum apa?"), "{asked}");
        assert!(
            asked.contains("*1.* teh") && asked.contains("*2.* kopi"),
            "{asked}"
        );
        assert_eq!(
            recorder.questions.lock().unwrap().clone(),
            vec![(CHAT.to_string(), 2)]
        );

        surface
            .offer_options(&["satu".to_string()], "")
            .await
            .unwrap();
        assert!(texts(&recorder).pop().unwrap().contains("pick an answer"));
    }

    #[tokio::test]
    async fn answering_a_question_edits_the_card_instead_of_leaving_it_open() {
        let (recorder, surface) = surface();
        surface
            .offer_options(&["teh".to_string(), "kopi".to_string()], "Minum apa?")
            .await
            .unwrap();
        surface.retire_options("answered: kopi").await.unwrap();
        let edits = recorder.edits.lock().unwrap().clone();
        assert_eq!(edits.len(), 1);
        assert_eq!(edits[0].0, CHAT);
        assert_eq!(edits[0].1, "m1");
        assert!(edits[0].2.contains("Minum apa?"));
        assert!(edits[0].2.contains("_answered: kopi_"));
        assert!(edits[0].2.contains("*2.* kopi"));
        // a second retire has nothing left to edit
        surface.retire_options("again").await.unwrap();
        assert_eq!(recorder.edits.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn an_approval_card_lists_its_labels_and_opens_the_slot() {
        let (recorder, surface) = surface();
        let sent = surface
            .ask_permission(
                "perm-1",
                "bash",
                "rm -rf /tmp/x",
                &["allow".to_string(), "deny".to_string()],
            )
            .await
            .unwrap();
        assert_eq!(
            sent.and_then(|id| id.as_str().map(str::to_string)),
            Some("m1".to_string())
        );
        let body = texts(&recorder).pop().unwrap();
        assert!(body.contains("*🛡️ approval needed* · _bash_"));
        assert!(body.contains("rm -rf /tmp/x"));
        assert!(body.contains("*1.* allow"));
        assert_eq!(
            recorder.approvals.lock().unwrap().clone(),
            vec![(CHAT.to_string(), "perm-1".to_string(), 2)]
        );
    }

    #[tokio::test]
    async fn settling_an_approval_says_whether_it_expired() {
        let (recorder, surface) = surface();
        let handle = SentId::key("m7");
        surface
            .settle_permission(Some(&handle), "bash", "", "allow", true)
            .await
            .unwrap();
        let edits = recorder.edits.lock().unwrap().clone();
        assert_eq!(edits[0].1, "m7");
        assert!(edits[0].2.contains("_expired · "), "{}", edits[0].2);
        assert!(
            edits[0]
                .2
                .contains("no answer in time, the tool call was denied")
        );
        assert_eq!(
            recorder.approvals_closed.lock().unwrap().clone(),
            vec![CHAT.to_string()]
        );

        surface
            .settle_permission(None, "bash", "", "allow", false)
            .await
            .unwrap();
        let edits = recorder.edits.lock().unwrap();
        assert_eq!(edits.len(), 1, "a settle with no handle edits nothing");
        assert_eq!(recorder.approvals_closed.lock().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn a_schedule_offer_numbers_create_and_cancel() {
        let (recorder, surface) = surface();
        surface
            .offer_schedule("morning", "every day at 07:00", "wa", &"p".repeat(300))
            .await
            .unwrap();
        let body = texts(&recorder).pop().unwrap();
        assert!(body.contains("*🗓️ schedule* · _every day at 07:00_"));
        assert!(body.contains("*1.* Create schedule\n*2.* Cancel"));
        assert!(body.contains(&format!("{}…", "p".repeat(200))) || body.contains(&"p".repeat(200)));
        assert_eq!(
            recorder.schedules.lock().unwrap().clone(),
            vec![(CHAT.to_string(), "morning".to_string())]
        );
    }

    #[tokio::test]
    async fn typing_is_refreshed_while_the_turn_runs_and_paused_at_its_end() {
        let (recorder, surface) = surface();
        let guard = surface.typing().await;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(
            recorder.typing.lock().unwrap().clone(),
            vec![(CHAT.to_string(), true)]
        );
        drop(guard);
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert_eq!(
            recorder.typing.lock().unwrap().clone(),
            vec![(CHAT.to_string(), true), (CHAT.to_string(), false)]
        );
    }

    #[tokio::test]
    async fn a_file_goes_through_the_transport() {
        let (recorder, surface) = surface();
        surface
            .send_file(Path::new("/tmp/x.html"), false)
            .await
            .unwrap();
        assert_eq!(
            recorder.files.lock().unwrap().clone(),
            vec![(CHAT.to_string(), "/tmp/x.html".to_string(), false)]
        );
    }

    #[test]
    fn a_subagent_card_keeps_the_reference_layout() {
        let card = JobCard {
            name: "researcher".into(),
            agent: "explore".into(),
            model: "sonnet".into(),
            status: "completed".into(),
            task: "find the answer".into(),
            tool_count: 3,
            ..JobCard::default()
        };
        let body = surface().1.job(&card);
        assert!(body.starts_with("🤖 *subagent* - researcher · _"), "{body}");
        assert!(body.contains("```Task"));
        let group = surface().1.jobs(std::slice::from_ref(&card), 1);
        assert!(
            group.starts_with("🤖 *subagent* (spawned 1 agent)"),
            "{group}"
        );
        assert!(group.contains("researcher · explore"), "{group}");
    }

    #[test]
    fn reasoning_and_advisor_notes_stay_inside_a_fence() {
        let surface = surface().1;
        assert_eq!(surface.reasoning("hmm"), "🧠 *reasoning*\n```hmm```");
        let notes = vec![crate::tg_html::AdvisorNote {
            severity: "concern".into(),
            note: "the test is flaky".into(),
        }];
        assert_eq!(
            surface.advisor(&notes),
            "⚖️ *advisor*\n```⚠️ concern\nthe test is flaky```"
        );
        assert_eq!(surface.dropped(3), "_… 3 tool call(s) not shown_");
        assert_eq!(surface.join(&["a".to_string(), "b".to_string()]), "a\n\nb");
    }

    fn running_card(extra: impl FnOnce(&mut JobCard)) -> JobCard {
        let mut card = JobCard {
            name: "CountPy".into(),
            agent: "task".into(),
            model: "omniroute/coding-worker:xhigh".into(),
            status: "running".into(),
            last_intent: "Counting py files".into(),
            last_tool: "bash: find . -name '*.py'".into(),
            tool_count: 3,
            duration_ms: 80_000,
            parent: "toolu_parent".into(),
            detached: true,
            ..JobCard::default()
        };
        extra(&mut card);
        card
    }

    #[tokio::test]
    async fn whatsapp_posts_every_job_card_update_as_a_new_message() {
        // A card edited in place changed out of sight; each update is its own message.
        let (recorder, surface) = surface();
        surface.job_card("job:1", "first").await.unwrap();
        surface.job_card("job:1", "second").await.unwrap();
        surface.job_card("job:2", "other").await.unwrap();
        assert_eq!(
            texts(&recorder),
            vec![
                "first".to_string(),
                "second".to_string(),
                "other".to_string()
            ]
        );
        assert!(recorder.edits.lock().unwrap().is_empty());
    }

    #[test]
    fn whatsapp_renders_the_card_in_its_own_markup() {
        let surface = surface().1;
        let body = surface.job(&running_card(|card| {
            card.task = "Count the python files".into();
            card.tokens = 7_274;
        }));
        assert_eq!(
            body.lines().next().unwrap(),
            "🤖 *subagent* - CountPy · _running · 1m20s · 3 tools_"
        );
        assert_eq!(body.matches("```").count(), 2);
        assert!(body.ends_with("```"), "{body}");
        assert!(
            body.contains("Task         Count the python files"),
            "{body}"
        );
        assert!(body.contains("Usage        7.27k tokens"), "{body}");
        let summary = surface.jobs(&[running_card(|_| {})], 1);
        assert_eq!(
            summary.lines().next().unwrap(),
            "🤖 *subagent* (spawned 1 background agent)"
        );
        assert_eq!(summary.matches("```").count(), 2);
        assert!(summary.ends_with("1 running · 3 tools```"), "{summary}");
        assert_eq!(
            surface.advisor(&[crate::tg_html::AdvisorNote {
                severity: "concern".into(),
                note: "check the exit code".into(),
            }]),
            "⚖️ *advisor*\n```⚠️ concern\ncheck the exit code```"
        );
    }
}
