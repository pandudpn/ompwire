//! A scheduled run's report for a WhatsApp gateway, sent by the gateway that is running.
//!
//! A timer runs `ompwire schedule _run` as its own process. On Telegram that process calls the Bot
//! API directly. A WhatsApp link is one device with one connection, and a second process opening the
//! same session would knock the running gateway off. So the scheduled run writes its report to the
//! gateway's outbox directory and the running gateway, which already holds the connection, sends it
//! within a couple of seconds and deletes it.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use serde_json::{Value, json};

use crate::attachments::Outgoing;
use crate::delivery::{self, Delivery};
use crate::gateways::{self, Gateway};
use crate::wa_client::{PHONE_SERVER, markdown_messages};
use crate::wa_surface::{Channel, WHATSAPP_LIMIT, card};

/// how long a report may wait for a gateway that is down before it is dropped as stale
pub const MAX_AGE: f64 = 6.0 * 3600.0;

pub fn outbox_dir(gateway: &str) -> PathBuf {
    gateways::state_dir(gateway).join("outbox")
}

/// One report as the gateway reads it back: the chat, the messages, and the files to attach.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Report {
    pub path: PathBuf,
    pub chat: String,
    pub messages: Vec<String>,
    pub files: Vec<Value>,
}

/// The report as WhatsApp messages: the card, the answer cut on its markdown so a code block split
/// across messages stays code, and the footer.
#[allow(clippy::too_many_arguments)]
pub fn render(
    title: &str,
    when: &str,
    ok: bool,
    word: &str,
    rows: &[(String, String)],
    body_markdown: &str,
    error: &str,
    footer: &str,
) -> Vec<String> {
    let status = format!("{} *{word}*", if ok { "✅" } else { "⛔" });
    let mut messages = vec![card(
        &format!("🗓️ {title}"),
        &format!("{when} · {status}"),
        rows,
        "",
    )];
    let body: Vec<String> = if !error.is_empty() {
        vec![format!("```{}```", clip_chars(error, 400))]
    } else if !body_markdown.trim().is_empty() {
        markdown_messages(body_markdown, WHATSAPP_LIMIT)
    } else {
        Vec::new()
    };
    let mut parts = body;
    if !footer.is_empty() {
        parts.push(format!("_{footer}_"));
    }
    for part in parts {
        // parts share a message while they fit, as the single text they used to be
        let last = messages
            .last()
            .map(|text| text.chars().count())
            .unwrap_or(0);
        if last + 2 + part.chars().count() <= WHATSAPP_LIMIT {
            if let Some(last) = messages.last_mut() {
                last.push_str("\n\n");
                last.push_str(&part);
            }
        } else {
            messages.push(part);
        }
    }
    messages
}

/// Queues the report for the running gateway; returns how many messages it will send.
pub struct WhatsAppDelivery {
    gateway: String,
}

impl WhatsAppDelivery {
    pub fn new(gateway: impl Into<String>) -> WhatsAppDelivery {
        WhatsAppDelivery {
            gateway: gateway.into(),
        }
    }
}

#[async_trait]
impl Delivery for WhatsAppDelivery {
    async fn deliver(&self, target: &str, report: &delivery::Report) -> anyhow::Result<usize> {
        if crate::service::state(&self.gateway) != "active" {
            // nothing would send it; say so on the schedule instead of piling up reports
            anyhow::bail!(
                "gateway '{}' is not running, so the report cannot be sent (start it: ompwire \
                 gateway start {})",
                self.gateway,
                self.gateway
            );
        }
        let mut messages = render(
            &report.title,
            &report.when,
            report.ok,
            &report.word,
            &report.rows,
            &report.body_markdown,
            &report.error,
            &report.footer,
        );
        if !report.rejected.is_empty() {
            let skipped: Vec<&str> = report.rejected.iter().take(4).map(String::as_str).collect();
            if let Some(last) = messages.last_mut() {
                last.push_str("\n\nskipped: ");
                last.push_str(&skipped.join(" · "));
            }
        }
        let directory = outbox_dir(&self.gateway);
        std::fs::create_dir_all(&directory)?;
        let files: Vec<Value> = report
            .files
            .iter()
            .map(|item: &Outgoing| json!({"path": item.path.to_string_lossy(), "photo": item.as_photo()}))
            .collect();
        let payload = json!({
            "chat": format!("{target}@{PHONE_SERVER}"),
            "messages": messages,
            "at": now(),
            "files": files,
        });
        // written aside, then renamed: the gateway never reads half a report
        let name = format!("{}-{}.json", now_nanos(), std::process::id());
        let partial = directory.join(format!(".{name}"));
        std::fs::write(&partial, serde_json::to_string(&payload)?)?;
        std::fs::rename(&partial, directory.join(name))?;
        Ok(messages.len() + report.files.len())
    }
}

/// Install the WhatsApp delivery for `schedule_run` to find.
pub fn register_delivery() {
    delivery::register("whatsapp", |gateway: &Gateway| {
        Ok(Box::new(WhatsAppDelivery::new(gateway.name.clone())))
    });
}

/// The reports waiting in the gateway's outbox, oldest first.
pub fn pending(gateway: &str) -> Vec<Report> {
    let directory = outbox_dir(gateway);
    if !directory.is_dir() {
        return Vec::new();
    }
    let Ok(entries) = std::fs::read_dir(&directory) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str().map(str::to_string))
        .filter(|name| is_report_name(name))
        .collect();
    names.sort();

    let mut reports: Vec<Report> = Vec::new();
    for name in names {
        let path = directory.join(&name);
        let data = match std::fs::read_to_string(&path)
            .map_err(|exc| exc.to_string())
            .and_then(|text| serde_json::from_str::<Value>(&text).map_err(|exc| exc.to_string()))
        {
            Ok(data) => data,
            Err(exc) => {
                tracing::warn!("unreadable outbox report {name}: {exc}");
                let _ = std::fs::rename(&path, replace_suffix(&path, ".bad"));
                continue;
            }
        };
        let at = data.get("at").and_then(Value::as_f64).unwrap_or(0.0);
        if now() - at > MAX_AGE {
            tracing::warn!("outbox report {name} is older than {MAX_AGE}s, dropped");
            let _ = std::fs::remove_file(&path);
            continue;
        }
        let Some(chat) = data.get("chat").map(text_of) else {
            tracing::warn!("unreadable outbox report {name}: no chat");
            let _ = std::fs::rename(&path, replace_suffix(&path, ".bad"));
            continue;
        };
        let messages = data
            .get("messages")
            .and_then(Value::as_array)
            .map(|parts| parts.iter().map(text_of).collect())
            .unwrap_or_default();
        let files = data
            .get("files")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        reports.push(Report {
            path,
            chat,
            messages,
            files,
        });
    }
    reports
}

/// Send one report; the file leaves the outbox only once every part went out.
pub async fn send(channel: &dyn Channel, report: &Report) -> anyhow::Result<()> {
    for part in &report.messages {
        if channel.send_text(&report.chat, part).await.is_none() {
            anyhow::bail!("WhatsApp refused the message");
        }
    }
    for item in &report.files {
        let path = PathBuf::from(item.get("path").map(text_of).unwrap_or_default());
        if path.is_file() {
            let photo = item.get("photo").and_then(Value::as_bool).unwrap_or(false);
            channel.send_file(&report.chat, &path, photo).await;
        }
    }
    let _ = std::fs::remove_file(&report.path);
    tracing::info!("outbox report sent chat={}", report.chat);
    Ok(())
}

/// Keep a report that could not be sent out of the loop, with the reason next to it.
pub fn fail(report: &Report, reason: &str) {
    let failed = replace_suffix(&report.path, ".failed");
    let why = replace_suffix(&report.path, ".reason");
    if std::fs::rename(&report.path, &failed).is_ok() {
        let _ = std::fs::write(&why, reason);
    } else {
        let _ = std::fs::remove_file(&report.path);
    }
}

/// Python's `Path.with_suffix`, which replaces the last dot in the name.
fn replace_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    stem.push_str(suffix);
    path.with_file_name(stem)
}

/// Python glob's `[0-9]*.json`: a report starts with a digit and ends in `.json`.
fn is_report_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some(first) if first.is_ascii_digit()) && name.ends_with(".json")
}

fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

fn now_nanos() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0)
}

/// `str(value)` from a JSON payload, as Python turned every part into text.
fn text_of(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::paths::Sandbox;
    use std::sync::{Arc, Mutex};

    #[derive(Default)]
    struct Recorder {
        sent: Mutex<Vec<(String, String)>>,
        files: Mutex<Vec<(String, String, bool)>>,
        refuse: bool,
    }

    #[async_trait]
    impl Channel for Recorder {
        async fn send_text(&self, chat: &str, text: &str) -> Option<String> {
            if self.refuse {
                return None;
            }
            let mut sent = self.sent.lock().unwrap();
            sent.push((chat.to_string(), text.to_string()));
            Some(format!("m{}", sent.len()))
        }

        async fn edit_text(&self, _chat: &str, _message_id: &str, _text: &str) {}

        async fn send_file(&self, chat: &str, path: &Path, as_photo: bool) {
            self.files.lock().unwrap().push((
                chat.to_string(),
                path.to_string_lossy().into_owned(),
                as_photo,
            ));
        }

        async fn presence(&self, _chat: &str, _typing: bool) {}
        fn open_question(&self, _chat: &str, _size: usize) {}
        fn open_approval(&self, _chat: &str, _token: &str, _size: usize) {}
        fn close_approval(&self, _chat: &str) {}
        fn open_schedule(&self, _chat: &str, _name: &str) {}
    }

    fn gateway(name: &str) -> Gateway {
        let mut gateway = Gateway::new(name);
        gateway.kind = "whatsapp".into();
        gateway
    }

    fn report() -> delivery::Report {
        delivery::Report {
            title: "morning".into(),
            when: "every day at 07:00 · Asia/Jakarta".into(),
            ok: true,
            word: "done".into(),
            rows: vec![("took".into(), "0.4s".into())],
            body_markdown: "**ringkasan** selesai".into(),
            error: String::new(),
            footer: "07:00:04 WIB · 0.4s · morning".into(),
            files: Vec::new(),
            rejected: Vec::new(),
        }
    }

    #[test]
    fn a_report_starts_with_its_card_then_the_answer_and_the_footer() {
        let messages = render(
            "morning",
            "every day at 07:00 · Asia/Jakarta",
            true,
            "done",
            &[("took".to_string(), "0.4s".to_string())],
            "**ringkasan** selesai",
            "",
            "07:00 · 1s",
        );
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert!(
            messages[0]
                .starts_with("*🗓️ morning* · _every day at 07:00 · Asia/Jakarta · ✅ *done*_")
        );
        assert!(messages[0].contains("```took  0.4s```"));
        assert!(messages[0].contains("\n\n*ringkasan* selesai"));
        assert!(messages[0].ends_with("\n\n_07:00 · 1s_"));
    }

    #[test]
    fn a_failed_run_shows_the_reason_not_a_half_answer() {
        let messages = render(
            "nightly",
            "every day at 23:00",
            false,
            "agent failed",
            &[],
            "half an answer",
            "ACP command not found: omp",
            "",
        );
        assert!(messages[0].contains("⛔ *agent failed*"));
        assert!(messages[0].contains("```ACP command not found: omp```"));
        assert!(!messages[0].contains("half an answer"));
    }

    #[tokio::test]
    async fn delivering_refuses_when_no_gateway_is_running() {
        let _sb = Sandbox::new();
        let error = WhatsAppDelivery::new("wa")
            .deliver("6282122274139", &report())
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "gateway 'wa' is not running, so the report cannot be sent (start it: ompwire gateway \
             start wa)"
        );
    }

    #[test]
    fn pending_reads_what_deliver_wrote_and_sorts_it() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let older = json!({
            "chat": "628@s.whatsapp.net",
            "messages": ["satu"],
            "at": now(),
            "files": [],
        });
        let newer = json!({
            "chat": "629@s.whatsapp.net",
            "messages": ["dua", 2],
            "at": now(),
            "files": [{"path": "/tmp/x.csv", "photo": false}],
        });
        std::fs::write(
            directory.join("2-1.json"),
            serde_json::to_string(&older).unwrap(),
        )
        .unwrap();
        std::fs::write(
            directory.join("1-1.json"),
            serde_json::to_string(&newer).unwrap(),
        )
        .unwrap();
        // a partial write and a report kept out of the loop are not picked up
        std::fs::write(directory.join(".3-1.json"), "{}").unwrap();
        std::fs::write(directory.join("4-1.failed"), "{}").unwrap();

        let reports = pending("wa");
        assert_eq!(reports.len(), 2);
        assert_eq!(reports[0].chat, "629@s.whatsapp.net");
        assert_eq!(reports[0].messages, vec!["dua", "2"]);
        assert_eq!(reports[1].chat, "628@s.whatsapp.net");
        assert_eq!(reports[0].files.len(), 1);
    }

    #[test]
    fn a_report_older_than_six_hours_is_dropped() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let stale =
            json!({"chat": "628@s.whatsapp.net", "messages": [], "at": now() - MAX_AGE - 1.0});
        let path = directory.join("1-1.json");
        std::fs::write(&path, serde_json::to_string(&stale).unwrap()).unwrap();
        assert!(pending("wa").is_empty());
        assert!(!path.exists());
    }

    #[test]
    fn an_unreadable_report_is_kept_as_bad() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("9-1.json");
        std::fs::write(&path, "{not json").unwrap();
        assert!(pending("wa").is_empty());
        assert!(directory.join("9-1.bad").exists());
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn send_posts_every_part_and_the_files_then_clears_the_report() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let attachment = directory.join("attachment.csv");
        std::fs::write(&attachment, "a,b\n").unwrap();
        let path = directory.join("1-1.json");
        std::fs::write(&path, "{}").unwrap();
        let item = Report {
            path: path.clone(),
            chat: "628@s.whatsapp.net".into(),
            messages: vec!["satu".into(), "dua".into()],
            files: vec![json!({"path": attachment.to_string_lossy(), "photo": false})],
        };
        let recorder = Arc::new(Recorder::default());
        send(recorder.as_ref(), &item).await.unwrap();
        assert_eq!(
            recorder.sent.lock().unwrap().clone(),
            vec![
                ("628@s.whatsapp.net".to_string(), "satu".to_string()),
                ("628@s.whatsapp.net".to_string(), "dua".to_string()),
            ]
        );
        assert_eq!(recorder.files.lock().unwrap().len(), 1);
        assert!(
            !path.exists(),
            "the report leaves the outbox once it went out"
        );
    }

    #[tokio::test]
    async fn a_refused_message_keeps_the_report_in_the_outbox() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("1-1.json");
        std::fs::write(&path, "{}").unwrap();
        let item = Report {
            path: path.clone(),
            chat: "628@s.whatsapp.net".into(),
            messages: vec!["satu".into()],
            files: Vec::new(),
        };
        let recorder = Recorder {
            refuse: true,
            ..Recorder::default()
        };
        let error = send(&recorder, &item).await.unwrap_err();
        assert_eq!(error.to_string(), "WhatsApp refused the message");
        assert!(path.exists());
    }

    #[test]
    fn a_failed_report_keeps_its_reason_beside_it() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("1-1.json");
        std::fs::write(&path, "{}").unwrap();
        let item = Report {
            path: path.clone(),
            chat: "628@s.whatsapp.net".into(),
            messages: Vec::new(),
            files: Vec::new(),
        };
        fail(&item, "WhatsApp refused the message");
        assert!(!path.exists());
        assert!(directory.join("1-1.failed").exists());
        assert_eq!(
            std::fs::read_to_string(directory.join("1-1.reason")).unwrap(),
            "WhatsApp refused the message"
        );
    }

    #[test]
    fn the_delivery_registers_under_the_whatsapp_kind() {
        let _sb = Sandbox::new();
        register_delivery();
        assert!(delivery::registered().contains(&"whatsapp".to_string()));
        assert!(delivery::for_gateway(&gateway("wa")).is_ok());
    }

    #[test]
    fn a_map_with_no_chat_is_not_a_report() {
        let _sb = Sandbox::new();
        let directory = outbox_dir("wa");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(
            directory.join("1-1.json"),
            json!({"messages": [], "at": now()}).to_string(),
        )
        .unwrap();
        assert!(pending("wa").is_empty());
        assert!(directory.join("1-1.bad").exists());
    }
}
