//! Provider login from the chat: `/login`, its pickers and the `omp login` process it drives.
//!
//! A sibling `impl Transport`: it uses the transport's `api`, `config`, `agent_for`, `gate` and
//! `deny`, the way the Python mixin used the transport's attributes.

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::catalog::{Provider, credential_snapshot_at, list_providers};
use crate::format::now_wib;
use crate::login::{LoginOptions, LoginSession};
use crate::telegram::{ChatMessage, Transport, command_args, login_line_wanted, message_of};
use crate::tg_html::{card, esc, paginate, two_columns};
use crate::tg_surface::{Button, Keyboard, SendOptions};

pub const LOGIN_PAGE: usize = 10;
/// How long a provider list stays good enough to show without asking omp again.
pub const PROVIDER_CACHE_SECONDS: f64 = 600.0;
/// The signed-in / not-signed-in marks the picker puts in front of a provider.
pub const SIGNED_IN: &str = "✅ ";
pub const NOT_SIGNED_IN: &str = "⚪ ";

/// What one screen of the login picker shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoginView {
    pub text: String,
    pub rows: Vec<Vec<Button>>,
}

/// One screen of the provider list. `page` is 1-based, as `/login 2` reads.
pub fn login_view(providers: &[Provider], page: i64) -> (LoginView, i64, i64) {
    let (window, index, pages) = paginate(providers, page.max(1) - 1, LOGIN_PAGE);
    let buttons: Vec<Button> = window
        .iter()
        .map(|provider| {
            let mark = if provider.logged_in {
                SIGNED_IN
            } else {
                NOT_SIGNED_IN
            };
            Button::callback(
                format!("{mark}{}", clip(&provider.label, 24)),
                format!("lgv:{}", provider.index),
            )
        })
        .collect();
    let mut rows = two_columns(buttons);
    let nav = crate::tg_skills::page_nav(index, pages, "lgl", "lg:noop");
    if !nav.is_empty() {
        rows.push(nav);
    }
    let signed = providers
        .iter()
        .filter(|provider| provider.logged_in)
        .count();
    let view = LoginView {
        text: card(
            "🔐 login",
            &format!(
                "{signed} signed in · {} providers · page {}/{}",
                providers.len(),
                index + 1,
                pages
            ),
            [],
            "✅ signed in · ⚪ not signed in",
        ),
        rows,
    };
    (view, index, pages)
}

impl Transport {
    /// Draw one page of the provider list into a message that already exists.
    pub async fn render_login(&self, chat_id: i64, page: i64, message: Option<ChatMessage>) {
        let providers = self
            .login_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if providers.is_empty() {
            return;
        }
        let Some(message) = message else {
            return;
        };
        let (view, _, _) = login_view(&providers, page);
        let options = SendOptions {
            html: true,
            keyboard: Some(Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self
            .api()
            .edit_message(chat_id, message.message_id, &view.text, &options)
            .await
        {
            tracing::debug!("login page edit failed: {error}");
        }
    }

    /// The providers omp knows, cached for ten minutes: `omp login` is a subprocess.
    pub async fn provider_list(&self, force: bool) -> Vec<Provider> {
        let cached = self
            .login_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        let fresh = now()
            - *self
                .login_cache_at
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
            < PROVIDER_CACHE_SECONDS;
        if !cached.is_empty() && fresh && !force {
            return cached;
        }
        let command = self.s("acp", "command", "omp");
        let providers = tokio::task::spawn_blocking(move || list_providers(&command))
            .await
            .unwrap_or_default();
        *self
            .login_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = providers.clone();
        *self
            .login_cache_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = now();
        tracing::info!(
            "providers loaded: {} entries, {} signed in",
            providers.len(),
            providers
                .iter()
                .filter(|provider| provider.logged_in)
                .count()
        );
        providers
    }

    pub(crate) async fn cmd_login(self: &Arc<Self>, update: &frankenstein::updates::Update) {
        let gate = self.gate(update);
        if !self.authorized(&gate) {
            return self.deny(update);
        }
        let chat_id = gate.chat_id;
        let placeholder = match self
            .api()
            .send_message(
                chat_id,
                "reading the provider list from omp…",
                &SendOptions::default(),
            )
            .await
        {
            Ok(sent) => ChatMessage {
                chat_id,
                message_id: sent.message_id,
                group: gate.kind != crate::audience::PRIVATE,
            },
            Err(error) => {
                tracing::warn!("login placeholder failed chat={chat_id}: {error}");
                return;
            }
        };
        let providers = self.provider_list(true).await;
        if providers.is_empty() {
            let options = SendOptions::default();
            let _ = self
                .api()
                .edit_message(
                    chat_id,
                    placeholder.message_id,
                    "omp returned an empty provider list",
                    &options,
                )
                .await;
            return;
        }
        let text = message_of(update).and_then(|message| message.text.clone());
        let args = command_args(text.as_deref().unwrap_or(""));
        let page = args
            .first()
            .filter(|value| value.chars().all(|next| next.is_ascii_digit()))
            .and_then(|value| value.parse::<i64>().ok())
            .unwrap_or(1);
        let (view, _, _) = login_view(&providers, page);
        let options = SendOptions {
            html: true,
            keyboard: Some(Keyboard::new(view.rows)),
            ..Default::default()
        };
        if let Err(error) = self
            .api()
            .edit_message(chat_id, placeholder.message_id, &view.text, &options)
            .await
        {
            tracing::warn!("login card failed chat={chat_id}: {error}");
        }
    }

    /// Start `omp login` for one provider, streaming its output into this chat.
    pub async fn start_login(self: &Arc<Self>, chat_id: i64, index: u32) {
        let mut providers = self
            .login_cache
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone();
        if providers.is_empty() {
            providers = self.provider_list(false).await;
        }
        let Some(provider) = providers
            .iter()
            .find(|provider| provider.index == index)
            .cloned()
        else {
            let _ = self
                .api()
                .send_message(chat_id, "unknown provider", &SendOptions::default())
                .await;
            return;
        };
        let target = provider.provider_id.clone(); // empty -> choose from omp's menu
        self.close_login(chat_id);
        let handle = match tokio::runtime::Handle::try_current() {
            Ok(handle) => handle,
            Err(error) => {
                tracing::warn!("no runtime for the login pump: {error}");
                return;
            }
        };

        let emit = {
            let transport = Arc::clone(self);
            let label = provider.label.clone();
            let handle = handle.clone();
            move |line: &str| {
                let transport = Arc::clone(&transport);
                let label = label.clone();
                let line = line.to_string();
                handle.spawn(async move {
                    transport.login_line(chat_id, &label, &line).await;
                });
            }
        };
        let done = {
            let transport = Arc::clone(self);
            let label = provider.label.clone();
            let handle = handle.clone();
            move |ok: bool, output: &str| {
                let transport = Arc::clone(&transport);
                let label = label.clone();
                let output = output.to_string();
                handle.spawn(async move {
                    transport.login_done(chat_id, &label, ok, &output).await;
                });
            }
        };
        let code_prompt = {
            let api = Arc::clone(self.api());
            let handle = handle.clone();
            move || {
                let api = Arc::clone(&api);
                handle.spawn(async move {
                    let options = SendOptions::default();
                    let _ = api
                        .send_message(
                            chat_id,
                            "🔑 omp is waiting for the key/code — paste it here.",
                            &options,
                        )
                        .await;
                });
            }
        };

        let mut options = LoginOptions::new(self.s("acp", "command", "omp"), emit, done);
        options.target = if target.is_empty() {
            None
        } else {
            Some(target.clone())
        };
        options.menu_index = if target.is_empty() {
            Some(provider.index)
        } else {
            None
        };
        let session = match LoginSession::start(options) {
            Ok(session) => Arc::new(session),
            Err(error) => {
                tracing::warn!("could not start omp login: {error}");
                let _ = self
                    .api()
                    .send_message(
                        chat_id,
                        &format!("could not start omp login: {error}"),
                        &SendOptions::default(),
                    )
                    .await;
                return;
            }
        };
        session.set_on_code_prompt(code_prompt);
        let before = credential_snapshot_at(&self.credential_db);
        {
            let mut logins = self
                .logins
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            logins.insert(chat_id, Arc::clone(&session));
        }
        self.login_seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat_id, Vec::new());
        self.login_before
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .insert(chat_id, before.clone());
        tracing::info!(
            "login started chat={chat_id} provider={} target={target} (credentials before: {})",
            provider.label,
            before.len()
        );
        let rows = if target.is_empty() {
            vec![("via".to_string(), format!("omp menu #{}", provider.index))]
        } else {
            Vec::new()
        };
        let body = card(
            "🔐 login started",
            &provider.label,
            rows,
            "follow the steps below, then paste the code or API key into this chat",
        );
        let _ = self
            .api()
            .send_message(chat_id, &body, &SendOptions::html())
            .await;
    }

    /// One line of `omp login` output, if the chat needs it.
    pub async fn login_line(&self, chat_id: i64, label: &str, line: &str) {
        let text = line.trim().to_string();
        let seen = self
            .login_seen
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned()
            .unwrap_or_default();
        if !login_line_wanted(&text, &seen) {
            return;
        }
        {
            // omp redraws the same prompt on every step; the chat does not need it twice
            let mut all = self
                .login_seen
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            let seen = all.entry(chat_id).or_default();
            seen.push(text.clone());
            let keep = seen.len().saturating_sub(40);
            seen.drain(..keep);
        }
        let session = self
            .logins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(&chat_id)
            .cloned();
        if let Some(session) = &session {
            let url = session.url();
            if !url.is_empty() && text.contains(&url) {
                let keyboard = Keyboard::new(vec![vec![Button::url("open login page", url)]]);
                let body = card(
                    "🔗 open this URL",
                    label,
                    [],
                    "after approving, paste the code or redirect URL here",
                );
                let options = SendOptions {
                    html: true,
                    keyboard: Some(keyboard),
                    ..Default::default()
                };
                let _ = self.api().send_message(chat_id, &body, &options).await;
                return;
            }
            if session.awaiting_code() {
                // on_code_prompt already told the chat; a redraw must not say it again
                return;
            }
        }
        let options = SendOptions::html();
        let _ = self
            .api()
            .send_message(chat_id, &format!("<code>{}</code>", esc(&text)), &options)
            .await;
    }

    /// `omp login` is gone: say what changed in the credential store, then let the agent pick the
    /// new provider up.
    pub async fn login_done(&self, chat_id: i64, label: &str, ok: bool, output: &str) {
        self.logins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id);
        // force a status refresh on the next /login
        *self
            .login_cache_at
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = 0.0;
        let before = self
            .login_before
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id)
            .unwrap_or_default();
        let after: BTreeMap<String, (String, String)> = credential_snapshot_at(&self.credential_db);
        let added: Vec<String> = after
            .keys()
            .filter(|key| !before.contains_key(*key))
            .cloned()
            .collect();
        let refreshed: Vec<String> = after
            .keys()
            .filter(|key| {
                before
                    .get(*key)
                    .map(|value| value != &after[*key])
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        let stored = if !added.is_empty() {
            format!("new credential: {}", added.join(", "))
        } else if !refreshed.is_empty() {
            format!("credential refreshed: {}", refreshed.join(", "))
        } else {
            format!("no change detected ({} in store)", after.len())
        };
        tracing::info!(
            "login finished chat={chat_id} provider={label} ok={ok} added={} refreshed={} total={}",
            if added.is_empty() {
                "-".to_string()
            } else {
                added.join(", ")
            },
            if refreshed.is_empty() {
                "-".to_string()
            } else {
                refreshed.join(", ")
            },
            after.len()
        );
        let rows = [
            ("provider".to_string(), label.to_string()),
            (
                "result".to_string(),
                if ok { "ok" } else { "failed" }.to_string(),
            ),
            ("store".to_string(), stored),
            ("db".to_string(), self.credential_db.display().to_string()),
        ];
        let note = if ok {
            "credential is in omp's store; the agent restarts so the new provider appears in /model"
        } else {
            "see the output below"
        };
        let body = card(
            if ok {
                "✅ login complete"
            } else {
                "⛔ login failed"
            },
            &now_wib(),
            rows,
            note,
        );
        let _ = self
            .api()
            .send_message(chat_id, &body, &SendOptions::html())
            .await;
        if !output.is_empty() && !ok {
            let tail: String = output
                .chars()
                .rev()
                .take(400)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            let options = SendOptions::html();
            let _ = self
                .api()
                .send_message(chat_id, &format!("<pre>{}</pre>", esc(tail)), &options)
                .await;
        }
        if ok {
            let agent = self.agent_for(chat_id);
            let yolo = agent.yolo();
            if let Err(error) = agent.respawn(yolo).await {
                tracing::warn!("respawn after login failed chat={chat_id}: {error}");
            } else {
                tracing::info!("agent respawned after login chat={chat_id}");
            }
        }
    }

    pub fn close_login(&self, chat_id: i64) {
        let session = self
            .logins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .remove(&chat_id);
        if let Some(session) = session {
            session.close();
            tracing::info!("login session closed chat={chat_id}");
        }
    }

    pub fn close_logins(&self) {
        let chats: Vec<i64> = self
            .logins
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .keys()
            .copied()
            .collect();
        for chat_id in chats {
            self.close_login(chat_id);
        }
    }
}

fn now() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs_f64())
        .unwrap_or(0.0)
}

/// Python's `text[:limit]`.
fn clip(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::telegram::is_menu_line;

    fn providers(count: u32) -> Vec<Provider> {
        (0..count)
            .map(|index| Provider {
                index,
                label: format!("provider-{index}"),
                provider_id: String::new(),
                logged_in: index % 2 == 0,
            })
            .collect()
    }

    #[test]
    fn the_picker_marks_signed_in_providers_and_counts_them() {
        let (view, index, pages) = login_view(&providers(3), 1);
        assert_eq!((index, pages), (0, 1));
        assert!(
            view.text.contains("2 signed in · 3 providers"),
            "{}",
            view.text
        );
        let labels: Vec<String> = view
            .rows
            .iter()
            .flatten()
            .map(|button| button.text().to_string())
            .collect();
        assert_eq!(labels, ["✅ provider-0", "⚪ provider-1", "✅ provider-2"]);
    }

    #[test]
    fn a_tap_carries_the_provider_index_omp_reported() {
        let (view, _, _) = login_view(&providers(12), 2);
        let data: Vec<String> = view
            .rows
            .iter()
            .flatten()
            .filter_map(|button| match button {
                Button::Callback { data, .. } => Some(data.clone()),
                Button::Url { .. } => None,
            })
            .collect();
        assert_eq!(data.first().map(String::as_str), Some("lgv:10"));
        assert_eq!(data.last().map(String::as_str), Some("lg:noop"));
    }

    #[test]
    fn the_console_noise_and_the_numbered_menu_never_reach_the_chat() {
        assert!(is_menu_line("  3. Anthropic"));
        assert!(is_menu_line("12. Google"));
        assert!(!is_menu_line("Use your browser"));
        assert!(!is_menu_line("3.Anthropic"));
        assert!(!login_line_wanted("  Select a provider", &[]));
        assert!(!login_line_wanted("", &[]));
        assert!(!login_line_wanted("1. Anthropic", &[]));
        assert!(!login_line_wanted(
            "already said",
            &["already said".to_string()]
        ));
        assert!(login_line_wanted("Paste the authorization code:", &[]));
    }

    #[test]
    fn a_console_trace_longer_than_a_screen_is_not_a_step() {
        let long = "x".repeat(201);
        assert!(!login_line_wanted(&long, &[]));
        assert!(login_line_wanted(&"x".repeat(200), &[]));
    }
}
