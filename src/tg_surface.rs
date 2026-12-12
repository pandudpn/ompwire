//! The Telegram output side: how one chat shows a turn, asks a question and gets a file.
//!
//! [`TelegramSurface`] is what the engine posts through for one chat; [`TelegramDelivery`] sends a
//! scheduled run's report while no poller is running. Neither routes messages: that is
//! `telegram.rs`, which owns polling, commands and buttons.
//!
//! [`TgApi`] is the Bot API as this crate uses it: twelve calls, so the transport can be driven by a
//! recording fake in tests and by `frankenstein` over the network in production.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;

use crate::attachments::Outgoing;
use crate::delivery::{self, Delivery, Report};
use crate::engine::{self, FloodWait, PostKind, SentId, TypingGuard};
use crate::format::now_wib;
use crate::gateways::{self, Gateway};
use crate::mdrender::{
    fit_markdown, has_table, split_html, strip_html, to_html, to_plain, to_rich_html,
};
use crate::tg_html::{
    advisor_block, card, esc, job_block, job_group, plan_card, run_card, run_status, tool_block,
};

/// Leave headroom under the 4096 hard cap.
pub const TELEGRAM_LIMIT: usize = 4000;
/// Telegram answers over the same network the agent works on: three tries ride out a blip.
pub const NETWORK_ATTEMPTS: usize = 3;
/// A button label longer than this shows its number alone; the card lists the option in full.
pub const OPTION_LABEL: usize = 64;

pub const STEERED: &str = "↪️ steered · the agent reads this at its next step in the running turn";

pub fn held_text(position: usize) -> String {
    format!("⏸️ held #{position} · answer the question above first, or tap Skip")
}

pub fn queued_text(position: usize) -> String {
    format!("📥 queued #{position} · runs after the current turn")
}

// --------------------------------------------------------------------------------- the Bot API

/// One inline keyboard button.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Button {
    /// A press this bot answers with `callback_data`.
    Callback { text: String, data: String },
    /// A link the phone opens by itself.
    Url { text: String, url: String },
}

impl Button {
    pub fn callback(text: impl Into<String>, data: impl Into<String>) -> Button {
        Button::Callback {
            text: text.into(),
            data: data.into(),
        }
    }

    pub fn url(text: impl Into<String>, url: impl Into<String>) -> Button {
        Button::Url {
            text: text.into(),
            url: url.into(),
        }
    }

    pub fn text(&self) -> &str {
        match self {
            Button::Callback { text, .. } | Button::Url { text, .. } => text,
        }
    }
}

/// Rows of buttons under a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Keyboard {
    pub rows: Vec<Vec<Button>>,
}

impl Keyboard {
    pub fn new(rows: Vec<Vec<Button>>) -> Keyboard {
        Keyboard { rows }
    }

    /// Every button, row by row, as [`Button::callback`] data and label.
    pub fn buttons(&self) -> impl Iterator<Item = &Button> {
        self.rows.iter().flatten()
    }
}

/// What one message is sent with.
#[derive(Clone, Debug, Default)]
pub struct SendOptions {
    /// the body is already Telegram HTML
    pub html: bool,
    pub keyboard: Option<Keyboard>,
    /// the message this one answers, quoted
    pub reply_to: Option<i32>,
}

impl SendOptions {
    pub fn html() -> SendOptions {
        SendOptions {
            html: true,
            ..Default::default()
        }
    }
}

/// One sent message: the id is what a later edit addresses.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sent {
    pub message_id: i32,
}

/// The bot, as this bot identifies itself.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Me {
    pub id: u64,
    pub username: String,
}

/// Why a Bot API call did not happen.
#[derive(Clone, Debug, thiserror::Error, PartialEq)]
pub enum TgError {
    /// the platform is rate limiting; `retry_after` is its own window in seconds
    #[error("flood control: retry in {retry_after:.0}s")]
    Flood { retry_after: f64 },
    /// the API refused the request (a 400, a message too long, markup it cannot parse)
    #[error("{0}")]
    Rejected(String),
    /// the network between here and Telegram failed
    #[error("{0}")]
    Network(String),
    /// the token is gone: retrying it forever is a silent never-ready
    #[error("unauthorized")]
    Unauthorized,
    /// another process polls this bot: updates are being dropped
    #[error("conflict")]
    Conflict,
}

impl TgError {
    pub fn is_flood(&self) -> bool {
        matches!(self, TgError::Flood { .. })
    }

    pub fn is_network(&self) -> bool {
        matches!(self, TgError::Network(_))
    }

    pub fn retry_after(&self) -> f64 {
        match self {
            TgError::Flood { retry_after } => *retry_after,
            // PTB's default window when the API does not name one
            _ => 5.0,
        }
    }
}

/// The Bot API as this crate uses it.
///
/// Every method is one call the transport makes; nothing here composes messages, so a recording
/// fake can stand in for the network and the tests can assert on wire-level facts.
#[async_trait]
pub trait TgApi: Send + Sync {
    async fn get_me(&self) -> Result<Me, TgError>;

    async fn set_my_commands(&self, commands: &[(String, String)]) -> Result<(), TgError>;

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        options: &SendOptions,
    ) -> Result<Sent, TgError>;

    /// A native rich message (Bot API 10.1): Telegram draws the table instead of a mono block.
    async fn send_rich(&self, chat_id: i64, html: &str) -> Result<Sent, TgError>;

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        text: &str,
        options: &SendOptions,
    ) -> Result<(), TgError>;

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<(), TgError>;

    async fn chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError>;

    /// One long poll. `offset` is the next update this bot has not seen.
    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: u32,
    ) -> Result<Vec<frankenstein::updates::Update>, TgError>;

    async fn send_photo(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError>;

    async fn send_document(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError>;

    /// The bytes of a photo, a document or a clip, with time to arrive.
    async fn download(&self, file_id: &str) -> Result<Vec<u8>, TgError>;
}

/// How long a download gets: a photo arrives while the bot long-polls and the agent is mid-turn,
/// and PTB's five-second read ran out on a 100 KB photo.
pub const DOWNLOAD_TIMEOUT: f64 = 60.0;
/// How long an upload gets: a photo or a report streams megabytes in one call, so five seconds
/// would time out a real send.
const UPLOAD_TIMEOUT: f64 = DOWNLOAD_TIMEOUT;
/// PTB's default for an ordinary call; a long poll gets the poll timeout plus its grace.
const API_TIMEOUT: f64 = 5.0;
const POLL_GRACE: f64 = 5.0;

fn client(timeout: f64) -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs_f64(timeout))
        .build()
        .unwrap_or_default()
}

/// The real Bot API over `frankenstein`.
#[derive(Clone, Debug)]
pub struct BotApi {
    /// ordinary calls: PTB's five-second read, so a dead bot fails fast
    api: frankenstein::client_reqwest::Bot,
    /// long polls: the poll timeout plus a grace, or every poll would time out client-side
    poller: frankenstein::client_reqwest::Bot,
    /// photo and file downloads, which get a minute
    downloader: reqwest::Client,
    /// photo and file uploads: the same minute, or a real file times out and is sent again
    uploader: frankenstein::client_reqwest::Bot,
    token: String,
}

impl BotApi {
    pub fn new(token: impl Into<String>) -> BotApi {
        let token = token.into();
        let url = format!("{}{}", frankenstein::BASE_API_URL, token);
        BotApi {
            api: frankenstein::client_reqwest::Bot::builder()
                .api_url(url.clone())
                .client(client(API_TIMEOUT))
                .build(),
            poller: frankenstein::client_reqwest::Bot::builder()
                .api_url(url.clone())
                .client(client(DOWNLOAD_TIMEOUT + POLL_GRACE))
                .build(),
            downloader: client(DOWNLOAD_TIMEOUT),
            uploader: frankenstein::client_reqwest::Bot::builder()
                .api_url(url)
                .client(client(UPLOAD_TIMEOUT))
                .build(),
            token,
        }
    }

    fn classify(error: frankenstein::Error) -> TgError {
        match error {
            frankenstein::Error::Api(response) => match response.error_code {
                401 | 404 => TgError::Unauthorized,
                409 => TgError::Conflict,
                429 => TgError::Flood {
                    retry_after: response
                        .parameters
                        .and_then(|parameters| parameters.retry_after)
                        .map(f64::from)
                        .unwrap_or(5.0),
                },
                _ => TgError::Rejected(response.description),
            },
            other => TgError::Network(crate::logs::redact_error(other)),
        }
    }

    fn reply_markup(options: &SendOptions) -> Option<frankenstein::types::ReplyMarkup> {
        let keyboard = options.keyboard.as_ref()?;
        let rows = keyboard
            .rows
            .iter()
            .map(|row| {
                row.iter()
                    .map(|button| {
                        let (text, url, data) = match button {
                            Button::Callback { text, data } => (text, None, Some(data.clone())),
                            Button::Url { text, url } => (text, Some(url.clone()), None),
                        };
                        frankenstein::types::InlineKeyboardButton {
                            text: text.clone(),
                            icon_custom_emoji_id: None,
                            url,
                            login_url: None,
                            callback_data: data,
                            web_app: None,
                            switch_inline_query: None,
                            switch_inline_query_current_chat: None,
                            switch_inline_query_chosen_chat: None,
                            copy_text: None,
                            callback_game: None,
                            pay: None,
                            style: None,
                            disabled: None,
                        }
                    })
                    .collect()
            })
            .collect();
        Some(frankenstein::types::ReplyMarkup::InlineKeyboardMarkup(
            frankenstein::types::InlineKeyboardMarkup {
                inline_keyboard: rows,
                force_reply: None,
            },
        ))
    }

    fn parse_mode(options: &SendOptions) -> Option<frankenstein::ParseMode> {
        options.html.then_some(frankenstein::ParseMode::Html)
    }

    /// The request one chat message becomes.
    ///
    /// Every send disables the link preview, the way Python set it once through the builder's
    /// `Defaults`: a URL in an answer became a preview card, which read as a file the bot had
    /// attached (`api.github.com/meta` showed up as `meta.json` under an options card).
    pub(crate) fn message_params(
        chat_id: i64,
        text: &str,
        options: &SendOptions,
    ) -> frankenstein::methods::SendMessageParams {
        frankenstein::methods::SendMessageParams {
            business_connection_id: None,
            chat_id: Some(frankenstein::types::ChatId::Integer(chat_id)),
            message_thread_id: None,
            direct_messages_topic_id: None,
            ephemeral_message_parameters: None,
            text: text.to_string(),
            parse_mode: BotApi::parse_mode(options),
            entities: None,
            link_preview_options: Some(frankenstein::types::LinkPreviewOptions {
                is_disabled: Some(true),
                url: None,
                prefer_small_media: None,
                prefer_large_media: None,
                show_above_text: None,
            }),
            disable_notification: None,
            protect_content: None,
            allow_paid_broadcast: None,
            message_effect_id: None,
            suggested_post_parameters: None,
            reply_parameters: options.reply_to.map(|message_id| {
                frankenstein::types::ReplyParameters {
                    message_id: Some(message_id),
                    chat_id: None,
                    ephemeral_message_id: None,
                    allow_sending_without_reply: None,
                    quote: None,
                    quote_parse_mode: None,
                    quote_entities: None,
                    quote_rich_texts: None,
                    quote_position: None,
                    checklist_task_id: None,
                    poll_option_id: None,
                }
            }),
            reply_markup: BotApi::reply_markup(options),
        }
    }
}

/// `frankenstein`'s `MethodResponse` carries the payload in `result`.
fn unwrap_message(
    response: frankenstein::response::MethodResponse<frankenstein::types::Message>,
) -> Result<Sent, TgError> {
    Ok(Sent {
        message_id: response.result.message_id,
    })
}

#[async_trait]
impl TgApi for BotApi {
    async fn get_me(&self) -> Result<Me, TgError> {
        use frankenstein::AsyncTelegramApi;
        let response = self.api.get_me().await.map_err(BotApi::classify)?;
        Ok(Me {
            id: response.result.id,
            username: response.result.username.unwrap_or_default(),
        })
    }

    async fn set_my_commands(&self, commands: &[(String, String)]) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        let commands = commands
            .iter()
            .map(|(command, description)| frankenstein::types::BotCommand {
                command: command.clone(),
                description: description.clone(),
                is_ephemeral: None,
            })
            .collect();
        self.api
            .set_my_commands(&frankenstein::methods::SetMyCommandsParams {
                commands,
                scope: None,
                language_code: None,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        options: &SendOptions,
    ) -> Result<Sent, TgError> {
        use frankenstein::AsyncTelegramApi;
        let params = BotApi::message_params(chat_id, text, options);
        let response = self
            .api
            .send_message(&params)
            .await
            .map_err(BotApi::classify)?;
        unwrap_message(response)
    }

    async fn send_rich(&self, chat_id: i64, html: &str) -> Result<Sent, TgError> {
        use frankenstein::AsyncTelegramApi;
        let response = self
            .api
            .send_rich_message(&frankenstein::methods::SendRichMessageParams {
                business_connection_id: None,
                chat_id: Some(frankenstein::types::ChatId::Integer(chat_id)),
                message_thread_id: None,
                direct_messages_topic_id: None,
                ephemeral_message_parameters: None,
                rich_message: frankenstein::rich_message::InputRichMessage {
                    blocks: None,
                    html: Some(html.to_string()),
                    markdown: None,
                    media: None,
                    is_rtl: None,
                    skip_entity_detection: None,
                },
                disable_notification: None,
                protect_content: None,
                allow_paid_broadcast: None,
                message_effect_id: None,
                suggested_post_parameters: None,
                reply_parameters: None,
                reply_markup: None,
            })
            .await
            .map_err(BotApi::classify)?;
        unwrap_message(response)
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        text: &str,
        options: &SendOptions,
    ) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        let markup = BotApi::reply_markup(options);
        let inline = match markup {
            Some(frankenstein::types::ReplyMarkup::InlineKeyboardMarkup(keyboard)) => {
                Some(keyboard)
            }
            _ => None,
        };
        self.api
            .edit_message_text(&frankenstein::methods::EditMessageTextParams {
                business_connection_id: None,
                chat_id: Some(frankenstein::types::ChatId::Integer(chat_id)),
                message_id: Some(message_id),
                inline_message_id: None,
                text: Some(text.to_string()),
                parse_mode: BotApi::parse_mode(options),
                entities: None,
                link_preview_options: None,
                rich_message: None,
                reply_markup: inline,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        self.api
            .answer_callback_query(&frankenstein::methods::AnswerCallbackQueryParams {
                callback_query_id: callback_id.to_string(),
                text: (!text.is_empty()).then(|| text.to_string()),
                show_alert: show_alert.then_some(true),
                url: None,
                cache_time: None,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn chat_action(&self, chat_id: i64, _action: &str) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        // the only action this crate asks for is `typing`
        let action = frankenstein::types::ChatAction::Typing;
        self.api
            .send_chat_action(&frankenstein::methods::SendChatActionParams {
                business_connection_id: None,
                chat_id: frankenstein::types::ChatId::Integer(chat_id),
                message_thread_id: None,
                action,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: u32,
    ) -> Result<Vec<frankenstein::updates::Update>, TgError> {
        use frankenstein::AsyncTelegramApi;
        let response = self
            .poller
            .get_updates(&frankenstein::methods::GetUpdatesParams {
                offset,
                limit: Some(100),
                timeout: Some(timeout),
                allowed_updates: None,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(response.result)
    }

    async fn send_photo(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        self.uploader
            .send_photo(&frankenstein::methods::SendPhotoParams {
                business_connection_id: None,
                chat_id: Some(frankenstein::types::ChatId::Integer(chat_id)),
                message_thread_id: None,
                direct_messages_topic_id: None,
                ephemeral_message_parameters: None,
                photo: frankenstein::input_file::FileUpload::from(path.to_path_buf()),
                caption: caption.map(str::to_string),
                parse_mode: None,
                caption_entities: None,
                show_caption_above_media: None,
                has_spoiler: None,
                disable_notification: None,
                protect_content: None,
                allow_paid_broadcast: None,
                message_effect_id: None,
                suggested_post_parameters: None,
                reply_parameters: None,
                reply_markup: None,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn send_document(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        use frankenstein::AsyncTelegramApi;
        self.uploader
            .send_document(&frankenstein::methods::SendDocumentParams {
                business_connection_id: None,
                chat_id: Some(frankenstein::types::ChatId::Integer(chat_id)),
                message_thread_id: None,
                direct_messages_topic_id: None,
                ephemeral_message_parameters: None,
                document: frankenstein::input_file::FileUpload::from(path.to_path_buf()),
                thumbnail: None,
                caption: caption.map(str::to_string),
                parse_mode: None,
                caption_entities: None,
                disable_content_type_detection: None,
                disable_notification: None,
                protect_content: None,
                allow_paid_broadcast: None,
                message_effect_id: None,
                suggested_post_parameters: None,
                reply_parameters: None,
                reply_markup: None,
            })
            .await
            .map_err(BotApi::classify)?;
        Ok(())
    }

    async fn download(&self, file_id: &str) -> Result<Vec<u8>, TgError> {
        use frankenstein::AsyncTelegramApi;
        let file = self
            .api
            .get_file(&frankenstein::methods::GetFileParams {
                file_id: file_id.to_string(),
            })
            .await
            .map_err(BotApi::classify)?;
        let path = file.result.file_path.unwrap_or_default();
        if path.is_empty() {
            return Err(TgError::Rejected("the file has no path".to_string()));
        }
        let url = format!("https://api.telegram.org/file/bot{}/{}", self.token, path);
        let response = self
            .downloader
            .get(url)
            .send()
            .await
            .map_err(|error| TgError::Network(crate::logs::redact_error(error)))?;
        if !response.status().is_success() {
            return Err(TgError::Rejected(format!(
                "download failed with {}",
                response.status()
            )));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|error| TgError::Network(crate::logs::redact_error(error)))?;
        Ok(bytes.to_vec())
    }
}

// ----------------------------------------------------------------------------------- sending

/// Retries a transient network error on every message send, keyboards and cards included, and
/// passes everything else to the wrapped API untouched: a file upload, a callback answer and a long
/// poll get exactly one attempt.
///
/// Three tries with a growing pause, then the error goes up so the caller can say what happened. A
/// rate limit is never retried here: it carries its own window and the caller turns it into a
/// `FloodWait`. Before this sat under every caller, only answer text was retried, and a card with
/// buttons that timed out once was gone (2026-12-11 09:18: an options card never arrived and every
/// later message waited behind a question nobody saw).
pub struct Retrying<A>(pub A);

async fn retrying<T, F, Fut>(mut send: F) -> Result<T, TgError>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T, TgError>>,
{
    let mut attempt = 0;
    loop {
        match send().await {
            Err(error) if error.is_network() && attempt + 1 < NETWORK_ATTEMPTS => {
                let pause = 1.5 * (attempt as f64 + 1.0);
                tracing::warn!(
                    "telegram network error ({error}); retry {} in {pause:.1}s",
                    attempt + 1
                );
                tokio::time::sleep(Duration::from_secs_f64(pause)).await;
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

#[async_trait]
impl<A: TgApi> TgApi for Retrying<A> {
    async fn get_me(&self) -> Result<Me, TgError> {
        self.0.get_me().await
    }

    async fn set_my_commands(&self, commands: &[(String, String)]) -> Result<(), TgError> {
        self.0.set_my_commands(commands).await
    }

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        options: &SendOptions,
    ) -> Result<Sent, TgError> {
        retrying(|| self.0.send_message(chat_id, text, options)).await
    }

    async fn send_rich(&self, chat_id: i64, html: &str) -> Result<Sent, TgError> {
        retrying(|| self.0.send_rich(chat_id, html)).await
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        text: &str,
        options: &SendOptions,
    ) -> Result<(), TgError> {
        retrying(|| self.0.edit_message(chat_id, message_id, text, options)).await
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<(), TgError> {
        self.0.answer_callback(callback_id, text, show_alert).await
    }

    async fn chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError> {
        self.0.chat_action(chat_id, action).await
    }

    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: u32,
    ) -> Result<Vec<frankenstein::updates::Update>, TgError> {
        self.0.get_updates(offset, timeout).await
    }

    async fn send_photo(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        // a file send is one shot: a retry streams the whole upload again while the first attempt
        // may still be going, and the chat can end up with the same attachment twice
        self.0.send_photo(chat_id, path, caption).await
    }

    async fn send_document(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        self.0.send_document(chat_id, path, caption).await
    }

    async fn download(&self, file_id: &str) -> Result<Vec<u8>, TgError> {
        self.0.download(file_id).await
    }
}

/// A shared API is still the API, so `Retrying(Arc::clone(&api))` works for a shared fake.
#[async_trait]
impl<A: TgApi + ?Sized> TgApi for Arc<A> {
    async fn get_me(&self) -> Result<Me, TgError> {
        (**self).get_me().await
    }

    async fn set_my_commands(&self, commands: &[(String, String)]) -> Result<(), TgError> {
        (**self).set_my_commands(commands).await
    }

    async fn send_message(
        &self,
        chat_id: i64,
        text: &str,
        options: &SendOptions,
    ) -> Result<Sent, TgError> {
        (**self).send_message(chat_id, text, options).await
    }

    async fn send_rich(&self, chat_id: i64, html: &str) -> Result<Sent, TgError> {
        (**self).send_rich(chat_id, html).await
    }

    async fn edit_message(
        &self,
        chat_id: i64,
        message_id: i32,
        text: &str,
        options: &SendOptions,
    ) -> Result<(), TgError> {
        (**self)
            .edit_message(chat_id, message_id, text, options)
            .await
    }

    async fn answer_callback(
        &self,
        callback_id: &str,
        text: &str,
        show_alert: bool,
    ) -> Result<(), TgError> {
        (**self)
            .answer_callback(callback_id, text, show_alert)
            .await
    }

    async fn chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError> {
        (**self).chat_action(chat_id, action).await
    }

    async fn get_updates(
        &self,
        offset: Option<i64>,
        timeout: u32,
    ) -> Result<Vec<frankenstein::updates::Update>, TgError> {
        (**self).get_updates(offset, timeout).await
    }

    async fn send_photo(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        (**self).send_photo(chat_id, path, caption).await
    }

    async fn send_document(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
    ) -> Result<(), TgError> {
        (**self).send_document(chat_id, path, caption).await
    }

    async fn download(&self, file_id: &str) -> Result<Vec<u8>, TgError> {
        (**self).download(file_id).await
    }
}

/// The Bot API this process talks to: [`BotApi`] behind [`Retrying`].
pub fn bot_api(token: impl Into<String>) -> Arc<dyn TgApi> {
    Arc::new(Retrying(BotApi::new(token)))
}

async fn send_one(
    api: &dyn TgApi,
    chat_id: i64,
    body: &str,
    html: bool,
    rich: bool,
) -> Result<Sent, TgError> {
    let outcome = if rich {
        api.send_rich(chat_id, body).await
    } else {
        let options = SendOptions {
            html,
            ..Default::default()
        };
        api.send_message(chat_id, body, &options).await
    };
    send_trace(
        chat_id,
        outcome.as_ref().ok().map(|s| s.message_id),
        body,
        html,
        rich,
    );
    outcome
}

/// TEMPORARY (debugging duplicate tool cards on personal-agent-bot): one journal line per message
/// that reaches Telegram, behind OMPWIRE_SEND_TRACE=1. Remove once the duplicate is understood.
fn send_trace(chat_id: i64, message_id: Option<i32>, body: &str, html: bool, rich: bool) {
    if std::env::var_os("OMPWIRE_SEND_TRACE").is_none() {
        return;
    }
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    body.hash(&mut hasher);
    let head: String = body.chars().filter(|c| !c.is_control()).take(60).collect();
    tracing::info!(
        "send-trace chat={chat_id} msg={} html={html} rich={rich} len={} hash={:016x} head={head:?}",
        message_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "ERR".into()),
        body.chars().count(),
        hasher.finish()
    );
}

/// Send pre-rendered Telegram HTML, cut into as many messages as the cap needs.
///
/// A card is rendered before the transport sees it, so nothing upstream can be trusted to have kept
/// it short: sixty todos in one plan card are one string over the limit, and the plain-text fallback
/// is just as long. The fallback stays here, one part at a time.
pub async fn send_html(api: &dyn TgApi, chat_id: i64, body: &str) -> Result<Option<Sent>, TgError> {
    let mut sent = None;
    for part in split_html(body, TELEGRAM_LIMIT) {
        match send_one(api, chat_id, &part, true, false).await {
            Ok(message) => sent = Some(message),
            Err(TgError::Rejected(why)) => {
                tracing::warn!("html send rejected ({why}); falling back to plain text");
                sent = Some(send_one(api, chat_id, &strip_html(&part), false, false).await?);
            }
            Err(other) => return Err(other),
        }
    }
    Ok(sent)
}

/// Send agent markdown as Telegram HTML, cut so every message fits what Telegram counts.
///
/// A part holding a table goes out as a rich message, where Telegram draws a real table; when that
/// is refused, the part falls back to the plain HTML path with the table in a mono block.
pub async fn send_md(api: &dyn TgApi, chat_id: i64, text: &str) -> Result<Option<Sent>, TgError> {
    let mut sent = None;
    for part in fit_markdown(text, TELEGRAM_LIMIT) {
        if has_table(&part) {
            match send_one(api, chat_id, &to_rich_html(&part), false, true).await {
                Ok(message) => {
                    sent = Some(message);
                    continue;
                }
                Err(TgError::Rejected(why)) => {
                    tracing::warn!("rich send rejected ({why}); falling back to html");
                }
                Err(other) => return Err(other),
            }
        }
        match send_one(api, chat_id, &to_html(&part), true, false).await {
            Ok(message) => sent = Some(message),
            Err(TgError::Rejected(why)) => {
                tracing::warn!("html send rejected ({why}); falling back to plain text");
                sent = Some(send_one(api, chat_id, &to_plain(&part), false, false).await?);
            }
            Err(other) => return Err(other),
        }
    }
    Ok(sent)
}

/// The text a choice's button carries: the option itself when it fits, its number when not.
pub fn option_label(index: usize, option: &str) -> String {
    let label = format!("{}. {option}", index + 1);
    if label.chars().count() <= OPTION_LABEL {
        label
    } else {
        format!("{}.", index + 1)
    }
}

/// PTB gives seconds today and a timedelta from v23; both mean the same wait.
pub fn retry_window(error: &TgError) -> f64 {
    match error {
        TgError::Flood { retry_after } if *retry_after > 0.0 => *retry_after,
        _ => 5.0,
    }
}

// ------------------------------------------------------------------------------------ surface

/// The question card still open, so its buttons can be taken away later.
#[derive(Clone, Debug, Default)]
struct OptionsCard {
    message_id: Option<i32>,
    listed: String,
    question: String,
}

/// The engine's output side for one Telegram chat: posting, cards, buttons, files.
pub struct TelegramSurface {
    api: Arc<dyn TgApi>,
    chat_id: i64,
    label: String,
    options: Mutex<OptionsCard>,
}

impl TelegramSurface {
    pub fn new(api: Arc<dyn TgApi>, chat_id: i64) -> TelegramSurface {
        TelegramSurface {
            api,
            chat_id,
            label: chat_id.to_string(),
            options: Mutex::new(OptionsCard::default()),
        }
    }

    pub fn chat_id(&self) -> i64 {
        self.chat_id
    }

    pub fn api(&self) -> &Arc<dyn TgApi> {
        &self.api
    }

    pub async fn send_html(&self, body: &str) -> Result<Option<Sent>, TgError> {
        send_html(&*self.api, self.chat_id, body).await
    }

    pub async fn send_md(&self, text: &str) -> Result<Option<Sent>, TgError> {
        send_md(&*self.api, self.chat_id, text).await
    }

    fn options(&self) -> std::sync::MutexGuard<'_, OptionsCard> {
        self.options
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

#[async_trait]
impl engine::Surface for TelegramSurface {
    fn label(&self) -> &str {
        &self.label
    }

    fn limit(&self) -> usize {
        TELEGRAM_LIMIT
    }

    async fn post(&self, body: &str, kind: PostKind) -> Result<Option<SentId>, FloodWait> {
        let outcome = if kind == PostKind::Text {
            send_md(&*self.api, self.chat_id, body).await
        } else {
            send_html(&*self.api, self.chat_id, body).await
        };
        match outcome {
            Ok(sent) => Ok(sent.map(|message| SentId::id(i64::from(message.message_id)))),
            Err(TgError::Flood { retry_after }) => Err(FloodWait::new(retry_after)),
            // the answer is written; only Telegram refused it. The engine has already recorded the
            // turn, and a send failure must not read as a failed turn.
            Err(error) => {
                tracing::warn!("post failed chat={}: {error}", self.chat_id);
                Ok(None)
            }
        }
    }

    fn trace(&self, trace: &crate::tg_html::ToolTrace) -> String {
        tool_block(
            if trace.tool.is_empty() {
                &trace.kind
            } else {
                &trace.tool
            },
            &trace.title,
            &trace.command,
            &trace.output,
            &trace.status,
            &trace.subagent,
            &trace.steps,
            &trace.brief,
        )
    }

    fn plan(&self, items: &[crate::tg_html::PlanItem]) -> String {
        plan_card(items)
    }

    fn reasoning(&self, text: &str) -> String {
        // in a code block like every other card the agent's activity produces, so it reads apart
        // from the answer at a glance
        format!("🧠 <b>reasoning</b>\n<pre>{}</pre>", esc(text))
    }

    fn advisor(&self, notes: &[crate::tg_html::AdvisorNote]) -> String {
        advisor_block(notes)
    }

    fn dropped(&self, count: i64) -> String {
        format!("<i>… {count} tool call(s) not shown (Telegram flood control)</i>")
    }

    fn join(&self, blocks: &[String]) -> String {
        blocks.join("\n\n")
    }

    fn job(&self, card: &crate::tg_html::JobCard) -> String {
        job_block(card)
    }

    fn jobs(&self, group: &[crate::tg_html::JobCard], spawned: i64) -> String {
        job_group(group, spawned)
    }

    async fn typing(&self) -> TypingGuard {
        let api = Arc::clone(&self.api);
        let chat_id = self.chat_id;
        let handle = tokio::spawn(async move {
            let mut failed = false;
            loop {
                if let Err(error) = api.chat_action(chat_id, "typing").await {
                    if !failed {
                        // once per stretch; the loop retries every 4s
                        tracing::warn!("typing indicator failed chat={chat_id}: {error}");
                    }
                    failed = true;
                }
                tokio::time::sleep(Duration::from_secs_f64(4.0)).await;
            }
        });
        TypingGuard::from_handle(handle)
    }

    async fn offer_options(&self, options: &[String], question: &str) -> anyhow::Result<()> {
        // A button label is one line on a phone: a long option used to be cut mid-word. The card
        // body lists every option in full, so a label that would not fit shows its number alone.
        let mut rows: Vec<Vec<Button>> = options
            .iter()
            .enumerate()
            .map(|(index, option)| {
                vec![Button::callback(
                    option_label(index, option),
                    format!("qo:{index}"),
                )]
            })
            .collect();
        rows.push(vec![
            Button::callback("✏️ Other answer", "qo:other"),
            Button::callback("⏭️ Skip", "qo:skip"),
        ]);
        let listed = options
            .iter()
            .enumerate()
            .map(|(index, option)| format!("<b>{}.</b> {}", index + 1, esc(option)))
            .collect::<Vec<_>>()
            .join("\n");
        let asked = question.trim();
        let head = card(
            &(if asked.is_empty() {
                "❓ pick an answer".to_string()
            } else {
                format!("❓ {asked}")
            }),
            "tap one, Other to type it, or Skip",
            [],
            "messages sent before you answer wait for it",
        );
        let sent = self
            .api
            .send_message(
                self.chat_id,
                &format!("{head}\n\n{listed}"),
                &SendOptions {
                    html: true,
                    keyboard: Some(Keyboard::new(rows)),
                    ..Default::default()
                },
            )
            .await?;
        let mut open = self.options();
        open.message_id = Some(sent.message_id);
        open.listed = listed;
        open.question = asked.to_string();
        Ok(())
    }

    async fn retire_options(&self, note: &str) -> anyhow::Result<()> {
        let (message_id, listed, question) = {
            let mut open = self.options();
            let message_id = open.message_id.take();
            (message_id, open.listed.clone(), open.question.clone())
        };
        let Some(message_id) = message_id else {
            return Ok(());
        };
        let asked = if question.is_empty() {
            "question".to_string()
        } else {
            question
        };
        let body = format!("{}\n\n{listed}", card(&format!("❓ {asked}"), note, [], ""));
        if let Err(error) = self
            .api
            .edit_message(self.chat_id, message_id, &body, &SendOptions::html())
            .await
        {
            tracing::debug!("could not retire the options card: {error}");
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
        let rows = labels
            .iter()
            .enumerate()
            .map(|(index, label)| vec![Button::callback(label.clone(), format!("{token}:{index}"))])
            .collect();
        let head = card(
            "🛡️ approval needed",
            kind,
            [],
            "pick one · the run is paused until you answer",
        );
        let body = if detail.is_empty() {
            head
        } else {
            format!("{head}\n<pre>{}</pre>", esc(clip_chars(detail, 1200)))
        };
        let sent = self
            .api
            .send_message(
                self.chat_id,
                &body,
                &SendOptions {
                    html: true,
                    keyboard: Some(Keyboard::new(rows)),
                    ..Default::default()
                },
            )
            .await?;
        Ok(Some(SentId::id(i64::from(sent.message_id))))
    }

    async fn settle_permission(
        &self,
        handle: Option<&SentId>,
        kind: &str,
        detail: &str,
        outcome: &str,
        expired: bool,
    ) -> anyhow::Result<()> {
        let Some(handle) = handle else {
            return Ok(());
        };
        let Some(message_id) = handle.as_i64().map(|id| id as i32) else {
            return Ok(());
        };
        let head = if expired {
            card(
                "🛡️ approval",
                &format!("expired · {}", now_wib()),
                [("tool".to_string(), kind.to_string())],
                "no answer in time, the tool call was denied",
            )
        } else {
            card(
                "🛡️ approval",
                &format!("{outcome} · {}", now_wib()),
                [("tool".to_string(), kind.to_string())],
                "decision recorded",
            )
        };
        let mut body = head;
        if !detail.is_empty() {
            body.push_str(&format!("\n<pre>{}</pre>", esc(clip_chars(detail, 800))));
        }
        if let Err(error) = self
            .api
            .edit_message(self.chat_id, message_id, &body, &SendOptions::html())
            .await
            && !expired
        {
            tracing::debug!("approval edit failed: {error}");
        }
        Ok(())
    }

    async fn send_file(&self, path: &Path, as_photo: bool) -> anyhow::Result<()> {
        if as_photo {
            self.api.send_photo(self.chat_id, path, None).await?;
        } else {
            self.api.send_document(self.chat_id, path, None).await?;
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
        let keyboard = Keyboard::new(vec![vec![
            Button::callback("Create schedule", format!("sched:new:{name}")),
            Button::callback("Cancel", format!("sched:cancel:{name}")),
        ]]);
        let body = card(
            "schedule",
            expression,
            [
                ("delivers to".to_string(), gateway.to_string()),
                ("prompt".to_string(), clip_chars(prompt, 200)),
            ],
            "nothing runs until you press Create",
        );
        self.api
            .send_message(
                self.chat_id,
                &body,
                &SendOptions {
                    html: true,
                    keyboard: Some(keyboard),
                    ..Default::default()
                },
            )
            .await?;
        Ok(())
    }

    async fn notice(&self, text: &str) -> anyhow::Result<Option<SentId>> {
        Ok(send_md(&*self.api, self.chat_id, text)
            .await?
            .map(|sent| SentId::id(i64::from(sent.message_id))))
    }
}

/// Python's `text[:n]`, counted the way a person counts characters.
fn clip_chars(text: &str, limit: usize) -> String {
    text.chars().take(limit).collect()
}

// ----------------------------------------------------------------------------------- delivery

/// A scheduled run's report, sent straight to the Bot API with this gateway's token.
///
/// It does not go through [`TelegramSurface`]: a timer runs with no poller and no chat object
/// around, so all a finished run needs is the one call that reaches the person.
pub struct TelegramDelivery {
    api: Arc<dyn TgApi>,
}

impl TelegramDelivery {
    pub fn new(token: impl Into<String>) -> TelegramDelivery {
        TelegramDelivery {
            api: bot_api(token),
        }
    }

    pub fn with_api(api: Arc<dyn TgApi>) -> TelegramDelivery {
        TelegramDelivery { api }
    }
}

#[async_trait]
impl Delivery for TelegramDelivery {
    async fn deliver(&self, target: &str, report: &Report) -> anyhow::Result<usize> {
        let chat_id: i64 = target
            .parse()
            .map_err(|_| anyhow::anyhow!("not a Telegram chat id: {target}"))?;
        // a failure carries the reason, not a half answer: the card is read hours later
        let body_html = if report.error.is_empty() {
            to_html(&report.body_markdown)
        } else {
            format!("<pre>{}</pre>", esc(clip_chars(&report.error, 400)))
        };
        let run = run_card(
            &report.title,
            &report.when,
            &run_status(report.ok, &report.word),
            report.rows.clone(),
            &body_html,
            &report.footer,
        );
        let mut sent = 0;
        for chunk in split_html(&run, TELEGRAM_LIMIT) {
            self.api
                .send_message(chat_id, &chunk, &SendOptions::html())
                .await?;
            sent += 1;
        }
        for outgoing in &report.files {
            send_outgoing(&*self.api, chat_id, outgoing).await?;
            sent += 1;
        }
        if !report.rejected.is_empty() {
            let skipped = report.rejected.iter().take(4).cloned().collect::<Vec<_>>();
            self.api
                .send_message(
                    chat_id,
                    &format!("skipped: {}", skipped.join(" · ")),
                    &SendOptions::default(),
                )
                .await?;
        }
        Ok(sent)
    }
}

/// One file the agent asked to send: a photo when the platform draws it, else a document.
async fn send_outgoing(api: &dyn TgApi, chat_id: i64, outgoing: &Outgoing) -> Result<(), TgError> {
    if outgoing.as_photo() {
        api.send_photo(chat_id, &outgoing.path, None).await
    } else {
        api.send_document(chat_id, &outgoing.path, None).await
    }
}

/// Install this transport as a scheduled run's delivery.
pub fn register_delivery() {
    delivery::register("telegram", |gateway: &Gateway| {
        Ok(Box::new(TelegramDelivery::new(gateways::token(gateway))))
    });
}

#[cfg(test)]
pub(crate) mod fake {
    //! A recording Bot API: every call is kept, and each one can be scripted to fail.

    use std::collections::VecDeque;
    use std::path::Path;
    use std::sync::Mutex;

    use async_trait::async_trait;

    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    pub enum Call {
        Send {
            chat_id: i64,
            text: String,
            html: bool,
            keyboard: Option<Keyboard>,
            reply_to: Option<i32>,
        },
        Rich {
            chat_id: i64,
            html: String,
        },
        Edit {
            chat_id: i64,
            message_id: i32,
            text: String,
            html: bool,
            has_keyboard: bool,
        },
        Answer {
            id: String,
            text: String,
        },
        Action {
            chat_id: i64,
            action: String,
        },
        Poll {
            offset: Option<i64>,
        },
        Photo {
            chat_id: i64,
            path: String,
        },
        Document {
            chat_id: i64,
            path: String,
        },
        Download {
            file_id: String,
        },
        Commands {
            commands: Vec<(String, String)>,
        },
        Me,
    }

    /// A stand-in for the Bot API: nothing leaves the process.
    #[derive(Default)]
    pub struct FakeApi {
        pub calls: Mutex<Vec<Call>>,
        /// failures to hand back from `send_message`, one per call
        pub send_errors: Mutex<VecDeque<TgError>>,
        /// failures to hand back from `send_rich`
        pub rich_errors: Mutex<VecDeque<TgError>>,
        /// failures to hand back from `download`
        pub download_errors: Mutex<VecDeque<TgError>>,
        /// failures to hand back from `send_photo`/`send_document`, one per call
        pub file_errors: Mutex<VecDeque<TgError>>,
        pub me: Mutex<Option<Me>>,
        pub bytes: Mutex<Vec<u8>>,
        next_id: Mutex<i32>,
    }

    impl FakeApi {
        pub fn new() -> std::sync::Arc<FakeApi> {
            std::sync::Arc::new(FakeApi {
                me: Mutex::new(Some(Me {
                    id: 555,
                    username: "vidura_bot".to_string(),
                })),
                next_id: Mutex::new(1),
                ..Default::default()
            })
        }

        pub fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        pub fn texts(&self) -> Vec<String> {
            self.calls()
                .into_iter()
                .filter_map(|call| match call {
                    Call::Send { text, .. } | Call::Edit { text, .. } => Some(text),
                    _ => None,
                })
                .collect()
        }

        pub fn fail_next_send(&self, error: TgError) {
            self.send_errors.lock().unwrap().push_back(error);
        }

        pub fn fail_next_rich(&self, error: TgError) {
            self.rich_errors.lock().unwrap().push_back(error);
        }

        pub fn fail_next_download(&self, error: TgError) {
            self.download_errors.lock().unwrap().push_back(error);
        }

        pub fn fail_next_file(&self, error: TgError) {
            self.file_errors.lock().unwrap().push_back(error);
        }

        fn id(&self) -> i32 {
            let mut next = self.next_id.lock().unwrap();
            let id = *next;
            *next += 1;
            id
        }
    }

    #[async_trait]
    impl TgApi for FakeApi {
        async fn get_me(&self) -> Result<Me, TgError> {
            self.calls.lock().unwrap().push(Call::Me);
            Ok(self.me.lock().unwrap().clone().unwrap_or_default())
        }

        async fn set_my_commands(&self, commands: &[(String, String)]) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Commands {
                commands: commands.to_vec(),
            });
            Ok(())
        }

        async fn send_message(
            &self,
            chat_id: i64,
            text: &str,
            options: &SendOptions,
        ) -> Result<Sent, TgError> {
            self.calls.lock().unwrap().push(Call::Send {
                chat_id,
                text: text.to_string(),
                html: options.html,
                keyboard: options.keyboard.clone(),
                reply_to: options.reply_to,
            });
            if let Some(error) = self.send_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(Sent {
                message_id: self.id(),
            })
        }

        async fn send_rich(&self, chat_id: i64, html: &str) -> Result<Sent, TgError> {
            self.calls.lock().unwrap().push(Call::Rich {
                chat_id,
                html: html.to_string(),
            });
            if let Some(error) = self.rich_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(Sent {
                message_id: self.id(),
            })
        }

        async fn edit_message(
            &self,
            chat_id: i64,
            message_id: i32,
            text: &str,
            options: &SendOptions,
        ) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Edit {
                chat_id,
                message_id,
                text: text.to_string(),
                html: options.html,
                has_keyboard: options.keyboard.is_some(),
            });
            Ok(())
        }

        async fn answer_callback(
            &self,
            callback_id: &str,
            text: &str,
            _show_alert: bool,
        ) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Answer {
                id: callback_id.to_string(),
                text: text.to_string(),
            });
            Ok(())
        }

        async fn chat_action(&self, chat_id: i64, action: &str) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Action {
                chat_id,
                action: action.to_string(),
            });
            Ok(())
        }

        async fn get_updates(
            &self,
            offset: Option<i64>,
            _timeout: u32,
        ) -> Result<Vec<frankenstein::updates::Update>, TgError> {
            self.calls.lock().unwrap().push(Call::Poll { offset });
            Ok(Vec::new())
        }

        async fn send_photo(
            &self,
            chat_id: i64,
            path: &Path,
            _caption: Option<&str>,
        ) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Photo {
                chat_id,
                path: path.display().to_string(),
            });
            if let Some(error) = self.file_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(())
        }

        async fn send_document(
            &self,
            chat_id: i64,
            path: &Path,
            _caption: Option<&str>,
        ) -> Result<(), TgError> {
            self.calls.lock().unwrap().push(Call::Document {
                chat_id,
                path: path.display().to_string(),
            });
            if let Some(error) = self.file_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(())
        }

        async fn download(&self, file_id: &str) -> Result<Vec<u8>, TgError> {
            self.calls.lock().unwrap().push(Call::Download {
                file_id: file_id.to_string(),
            });
            if let Some(error) = self.download_errors.lock().unwrap().pop_front() {
                return Err(error);
            }
            Ok(self.bytes.lock().unwrap().clone())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fake::{Call, FakeApi};
    use super::*;
    use crate::engine::Surface;
    use crate::tg_html::{AdvisorNote, JobCard};

    #[test]
    fn a_network_error_never_carries_the_bot_token() {
        // reqwest appends `for url (https://api.telegram.org/bot<id>:<secret>/…)` to its errors,
        // and a network error is shown in the chat as well as logged
        let error = frankenstein::Error::ReadFile(std::io::Error::other(
            "error sending request for url (https://api.telegram.org/bot123456789:AAtest-not-real_abcdefghij/getFile)",
        ));
        match BotApi::classify(error) {
            TgError::Network(text) => {
                assert!(!text.contains("AAtest-not-real"), "{text}");
                assert!(text.contains("bot123456789:***"), "{text}");
            }
            other => panic!("expected a network error, got {other:?}"),
        }
    }

    #[test]
    fn a_long_option_button_shows_its_number_alone() {
        assert_eq!(option_label(0, "postgres"), "1. postgres");
        let long = "x".repeat(OPTION_LABEL);
        assert_eq!(option_label(2, &long), "3.");
    }

    #[test]
    fn the_held_and_queued_lines_name_the_position() {
        assert_eq!(
            held_text(3),
            "⏸️ held #3 · answer the question above first, or tap Skip"
        );
        assert_eq!(queued_text(2), "📥 queued #2 · runs after the current turn");
    }

    #[test]
    fn a_retry_window_defaults_to_five_seconds() {
        assert_eq!(retry_window(&TgError::Rejected("x".into())), 5.0);
        assert_eq!(retry_window(&TgError::Flood { retry_after: 12.0 }), 12.0);
    }

    #[tokio::test]
    async fn a_markup_rejection_falls_back_to_plain_text() {
        let api = FakeApi::new();
        api.fail_next_send(TgError::Rejected("can't parse entities".into()));
        let sent = send_html(&*api, 7, "<b>hi</b>").await.unwrap();
        assert!(sent.is_some());
        assert_eq!(
            api.calls(),
            vec![
                Call::Send {
                    chat_id: 7,
                    text: "<b>hi</b>".into(),
                    html: true,
                    keyboard: None,
                    reply_to: None,
                },
                Call::Send {
                    chat_id: 7,
                    text: "hi".into(),
                    html: false,
                    keyboard: None,
                    reply_to: None,
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_table_goes_out_as_a_rich_message() {
        let api = FakeApi::new();
        send_md(&*api, 7, "| a | b |\n| - | - |\n| 1 | 2 |")
            .await
            .unwrap();
        assert!(
            api.calls()
                .iter()
                .any(|call| matches!(call, Call::Rich { .. })),
            "{:?}",
            api.calls()
        );
    }

    #[tokio::test]
    async fn a_refused_rich_message_falls_back_to_html() {
        let api = FakeApi::new();
        api.fail_next_rich(TgError::Rejected("no rich messages".into()));
        send_md(&*api, 7, "| a | b |\n| - | - |\n| 1 | 2 |")
            .await
            .unwrap();
        let calls = api.calls();
        assert!(matches!(calls[0], Call::Rich { .. }), "{calls:?}");
        assert!(
            matches!(&calls[1], Call::Send { html: true, .. }),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn a_network_error_is_retried_before_it_is_reported() {
        let fake = FakeApi::new();
        fake.fail_next_send(TgError::Network("timed out".into()));
        let api = Retrying(fake.clone());
        let sent = send_html(&api, 7, "hello").await.unwrap();
        assert!(sent.is_some());
        assert_eq!(fake.calls().len(), 2);
    }

    #[tokio::test]
    async fn an_options_card_survives_a_network_timeout() {
        // 2026-12-11 09:18: the card went out once, timed out, and was never seen; every later
        // message was then held behind a question the person could not answer.
        let fake = FakeApi::new();
        fake.fail_next_send(TgError::Network("timed out".into()));
        let surface = TelegramSurface::new(Arc::new(Retrying(fake.clone())), 7);
        surface
            .offer_options(&["a".to_string(), "b".to_string()], "Which?")
            .await
            .expect("the card is retried, not lost");
        let calls = fake.calls();
        assert_eq!(calls.len(), 2, "one failed try, then the card");
        let Call::Send { keyboard, .. } = &calls[1] else {
            panic!("expected a send");
        };
        assert!(
            keyboard.is_some(),
            "the retried send still carries the buttons"
        );
    }

    #[tokio::test]
    async fn a_rejection_is_not_retried() {
        let fake = FakeApi::new();
        fake.fail_next_send(TgError::Rejected("bad markup".into()));
        let api = Retrying(fake.clone());
        let outcome = api.send_message(7, "x", &SendOptions::default()).await;
        assert!(matches!(outcome, Err(TgError::Rejected(_))));
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_file_send_is_not_retried_after_a_network_error() {
        // A retry streams the whole file again while the first attempt may still be going, so one
        // attachment could land twice or three times.
        let fake = FakeApi::new();
        fake.fail_next_file(TgError::Network("timed out".into()));
        let api = Retrying(fake.clone());
        let path = Path::new("report.zip");
        let outcome = api.send_document(7, path, None).await;
        assert!(matches!(outcome, Err(TgError::Network(_))), "{outcome:?}");
        assert_eq!(fake.calls().len(), 1, "an upload gets one attempt");
    }

    #[tokio::test]
    async fn a_photo_send_is_not_retried_after_a_network_error() {
        let fake = FakeApi::new();
        fake.fail_next_file(TgError::Network("timed out".into()));
        let api = Retrying(fake.clone());
        let outcome = api.send_photo(7, Path::new("shot.png"), None).await;
        assert!(matches!(outcome, Err(TgError::Network(_))), "{outcome:?}");
        assert_eq!(fake.calls().len(), 1, "an upload gets one attempt");
    }

    #[tokio::test]
    async fn a_flood_wait_reaches_the_engine_as_its_own_window() {
        let api = FakeApi::new();
        api.fail_next_send(TgError::Flood { retry_after: 9.0 });
        let surface = TelegramSurface::new(api, 7);
        let outcome = surface.post("hello", PostKind::Text).await;
        assert_eq!(outcome.err(), Some(FloodWait::new(9.0)));
    }

    #[tokio::test]
    async fn a_rejected_post_is_not_a_failed_turn() {
        let api = FakeApi::new();
        api.fail_next_send(TgError::Rejected("message is too long".into()));
        api.fail_next_send(TgError::Rejected("still too long".into()));
        let surface = TelegramSurface::new(api, 7);
        assert_eq!(surface.post("hello", PostKind::Text).await.ok(), Some(None));
    }

    #[tokio::test]
    async fn the_options_card_lists_every_option_and_retires_without_buttons() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface
            .offer_options(&["postgres".to_string(), "mysql".to_string()], "Which one?")
            .await
            .unwrap();
        let first = api.calls().remove(0);
        let Call::Send { text, keyboard, .. } = first else {
            panic!("expected a send");
        };
        assert!(text.contains("❓ Which one?"), "{text}");
        assert!(text.contains("<b>2.</b> mysql"), "{text}");
        let keyboard = keyboard.unwrap();
        let data: Vec<String> = keyboard
            .buttons()
            .map(|button| match button {
                Button::Callback { data, .. } => data.clone(),
                Button::Url { url, .. } => url.clone(),
            })
            .collect();
        assert_eq!(data, ["qo:0", "qo:1", "qo:other", "qo:skip"]);

        surface.retire_options("skipped").await.unwrap();
        let edit = api.calls().remove(1);
        let Call::Edit {
            text, has_keyboard, ..
        } = edit
        else {
            panic!("expected an edit");
        };
        assert!(!has_keyboard);
        assert!(
            text.contains("skipped") && text.contains("<b>1.</b> postgres"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn an_approval_card_carries_a_button_per_label_and_is_settled_in_place() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        let handle = surface
            .ask_permission(
                "tok",
                "bash",
                "rm -rf /tmp/x",
                &["Allow".to_string(), "Reject".to_string()],
            )
            .await
            .unwrap();
        let handle = handle.expect("a card");
        let Call::Send { text, keyboard, .. } = api.calls().remove(0) else {
            panic!("expected a send");
        };
        assert!(
            text.contains("🛡️ approval needed") && text.contains("rm -rf /tmp/x"),
            "{text}"
        );
        assert_eq!(keyboard.unwrap().buttons().count(), 2);

        surface
            .settle_permission(Some(&handle), "bash", "", "allowed", false)
            .await
            .unwrap();
        let Call::Edit { text, .. } = api.calls().remove(1) else {
            panic!("expected an edit");
        };
        assert!(
            text.contains("allowed") && text.contains("decision recorded"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_file_goes_out_as_a_document_unless_it_is_a_photo() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface
            .send_file(std::path::Path::new("/tmp/session.html"), false)
            .await
            .unwrap();
        surface
            .send_file(std::path::Path::new("/tmp/chart.png"), true)
            .await
            .unwrap();
        assert_eq!(
            api.calls(),
            vec![
                Call::Document {
                    chat_id: 7,
                    path: "/tmp/session.html".into()
                },
                Call::Photo {
                    chat_id: 7,
                    path: "/tmp/chart.png".into()
                },
            ]
        );
    }

    #[tokio::test]
    async fn a_schedule_proposal_waits_for_create_or_cancel() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface
            .offer_schedule(
                "morning",
                "every day at 07:00",
                "telegram",
                "summarise the repo",
            )
            .await
            .unwrap();
        let Call::Send { text, keyboard, .. } = api.calls().remove(0) else {
            panic!("expected a send");
        };
        assert!(
            text.contains("nothing runs until you press Create"),
            "{text}"
        );
        let data: Vec<String> = keyboard
            .unwrap()
            .buttons()
            .map(|button| match button {
                Button::Callback { data, .. } => data.clone(),
                Button::Url { url, .. } => url.clone(),
            })
            .collect();
        assert_eq!(data, ["sched:new:morning", "sched:cancel:morning"]);
    }

    #[tokio::test]
    async fn a_delivery_marks_a_failure_with_its_reason_and_sends_the_files() {
        let api = FakeApi::new();
        let delivery = TelegramDelivery::with_api(api.clone());
        let report = Report {
            title: "morning".into(),
            when: "every day at 07:00 · Asia/Jakarta".into(),
            ok: false,
            word: "agent failed".into(),
            rows: vec![("took".into(), "0.4s".into())],
            body_markdown: String::new(),
            error: "ACP command not found: omp".into(),
            footer: "07:00:04 WIB".into(),
            files: vec![Outgoing {
                path: std::path::PathBuf::from("/tmp/out.csv"),
                size: 12,
            }],
            rejected: vec!["/etc/shadow: outside the working directory".into()],
        };
        let sent = delivery.deliver("7", &report).await.unwrap();
        assert_eq!(sent, 2);
        let calls = api.calls();
        let Call::Send { text, .. } = &calls[0] else {
            panic!("expected a send");
        };
        assert!(
            text.contains("agent failed") && text.contains("ACP command not found"),
            "{text}"
        );
        assert!(matches!(&calls[1], Call::Document { .. }), "{calls:?}");
        let Call::Send { text, .. } = &calls[2] else {
            panic!("expected the skipped note");
        };
        assert!(text.starts_with("skipped: "), "{text}");
    }

    #[tokio::test]
    async fn a_delivery_needs_a_numeric_chat_id() {
        let api = FakeApi::new();
        let delivery = TelegramDelivery::with_api(api);
        let error = delivery
            .deliver("chat-7", &Report::default())
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("not a Telegram chat id"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn the_typing_guard_stops_its_loop_when_dropped() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        let guard = surface.typing().await;
        tokio::task::yield_now().await;
        assert!(matches!(
            api.calls().first(),
            Some(Call::Action { action, .. }) if action == "typing"
        ));
        drop(guard);
    }

    #[tokio::test]
    async fn a_dead_connection_gives_up_after_three_tries() {
        let fake = FakeApi::new();
        for _ in 0..NETWORK_ATTEMPTS {
            fake.fail_next_send(TgError::Network("timed out".into()));
        }
        let api = Retrying(fake.clone());
        match send_html(&api, 7, "<b>x</b>").await {
            Err(TgError::Network(why)) => assert_eq!(why, "timed out"),
            other => panic!("expected the error to go up, got {other:?}"),
        }
        assert_eq!(fake.calls().len(), NETWORK_ATTEMPTS);
    }

    #[tokio::test]
    async fn a_rate_limit_is_not_retried() {
        // its window is the caller's to wait out
        let fake = FakeApi::new();
        fake.fail_next_send(TgError::Flood { retry_after: 7.0 });
        let api = Retrying(fake.clone());
        let outcome = send_html(&api, 7, "<b>x</b>").await;
        assert!(matches!(outcome, Err(TgError::Flood { retry_after }) if retry_after == 7.0));
        assert_eq!(fake.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_refused_rich_message_falls_back_to_a_mono_block() {
        let api = FakeApi::new();
        api.fail_next_rich(TgError::Rejected("method not found".into()));
        send_md(&*api, 7, "| a |\n|---|\n| 1 |").await.unwrap();
        let calls = api.calls();
        assert!(matches!(calls[0], Call::Rich { .. }), "{calls:?}");
        let Call::Send { text, html, .. } = &calls[1] else {
            panic!("expected the plain send");
        };
        assert!(*html, "the fallback is html, not a raw text send");
        assert!(text.contains("<pre>"), "{text}");
    }

    #[tokio::test]
    async fn options_card_has_a_free_text_button() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface
            .offer_options(&["postgres".to_string(), "mysql".to_string()], "")
            .await
            .unwrap();
        let first = api.calls().remove(0);
        let Call::Send { text, keyboard, .. } = first else {
            panic!("expected a send");
        };
        let keyboard = keyboard.expect("the card carries buttons");
        let labels: Vec<&str> = keyboard.buttons().map(Button::text).collect();
        assert_eq!(
            labels,
            ["1. postgres", "2. mysql", "✏️ Other answer", "⏭️ Skip"]
        );
        let data: Vec<&str> = keyboard
            .buttons()
            .map(|button| match button {
                Button::Callback { data, .. } => data.as_str(),
                Button::Url { url, .. } => url.as_str(),
            })
            .collect();
        assert_eq!(data, ["qo:0", "qo:1", "qo:other", "qo:skip"]);
        assert!(
            text.contains("<b>1.</b> postgres") && text.contains("<b>2.</b> mysql"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_long_option_is_shown_whole_in_the_message() {
        // a button label is cut to one line on the phone; the message body carries the text
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        let long =
            "Teks per segmen + 1 pesan per tool call, dengan timestamp asli untuk setiap langkah";
        surface
            .offer_options(&[long.to_string(), "pendek".to_string()], "")
            .await
            .unwrap();
        let Call::Send { text, keyboard, .. } = api.calls().remove(0) else {
            panic!("expected a send");
        };
        assert!(text.contains(long), "{text}");
        let buttons = keyboard.expect("the card carries buttons");
        let labels: Vec<&str> = buttons.buttons().map(Button::text).collect();
        assert_eq!(labels[0], "1."); // the label alone would lose the option
    }

    // ------------------------------------------------ job cards (test_job_cards.py)

    /// What a Telegram card shows inside its code block, unescaped.
    fn pre(body: &str) -> String {
        assert_eq!(body.matches("<pre>").count(), 1, "{body}");
        assert!(body.ends_with("</pre>"), "{body}");
        let inner = body.split_once("<pre>").expect("a code block").1;
        unescape(&inner[..inner.len() - "</pre>".len()])
    }

    /// Python's `html.unescape`, enough of it for the card assertions.
    fn unescape(text: &str) -> String {
        text.replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&#x27;", "'")
            .replace("&amp;", "&")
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
    async fn telegram_posts_every_job_card_update_as_a_new_message() {
        // Asked for in chat: a card edited in place changed out of sight; each update is a message.
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface.job_card("job:1", "first").await.unwrap();
        surface.job_card("job:1", "second").await.unwrap();
        surface.job_card("job:2", "other").await.unwrap();
        let mut sent: Vec<String> = Vec::new();
        for call in api.calls() {
            match call {
                Call::Send { text, .. } => sent.push(text),
                Call::Edit { .. } => panic!("a job card must never be edited in place"),
                _ => {}
            }
        }
        assert_eq!(sent, ["first", "second", "other"]);
    }

    #[test]
    fn telegram_renders_the_job_card() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api, 7);
        let card = running_card(|card| {
            card.task = "List the Go modules and their entry points".into();
            card.thinking = "high".into();
            card.model = "omniroute/coding-worker".into();
            card.requests = 4;
            card.tokens = 58_600;
            card.cost = 0.12;
        });
        let body = surface.job(&card);
        assert_eq!(
            body.lines().next().unwrap(),
            "🤖 <b>subagent</b> - CountPy · <i>running · 1m20s · 3 tools</i>"
        );
        let rows: std::collections::BTreeMap<String, String> = pre(&body)
            .lines()
            .filter_map(|line| line.split_once("  "))
            .map(|(label, value)| (label.trim().to_string(), value.trim().to_string()))
            .collect();
        assert_eq!(
            rows.get("Task").map(String::as_str),
            Some("List the Go modules and their entry points")
        );
        assert_eq!(rows.get("Type").map(String::as_str), Some("task"));
        assert_eq!(
            rows.get("Model").map(String::as_str),
            Some("omniroute/coding-worker · thinking high")
        );
        assert_eq!(
            rows.get("Usage").map(String::as_str),
            Some("4 requests · 58.6k tokens · $0.12")
        );
        assert_eq!(
            rows.get("Last action").map(String::as_str),
            Some("Counting py files · bash: find . -name '*.py'")
        );
    }

    #[test]
    fn telegram_renders_the_summary_with_each_task_and_the_totals() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api, 7);
        let done = running_card(|card| {
            card.name = "DateNow".into();
            card.status = "completed".into();
            card.tool_count = 1;
            card.tokens = 2_000;
        });
        let running = running_card(|card| {
            card.task = "Count the python files".into();
            card.tokens = 10_000;
        });
        let body = surface.jobs(&[running, done], 2);
        assert_eq!(
            body.lines().next().unwrap(),
            "🤖 <b>subagent</b> (spawned 2 background agents)"
        );
        assert_eq!(
            pre(&body).lines().collect::<Vec<_>>(),
            [
                "CountPy · task · running · 1m20s · 3 tools",
                "  Count the python files",
                "DateNow · task · ✅ done · 1 tool",
                "",
                "1 running · 1 done · 4 tools · 12k tokens",
            ]
        );
    }

    #[test]
    fn telegram_marks_a_job_without_known_type_and_model() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api, 7);
        let body = surface.job(&JobCard {
            name: "<odd&name>".into(),
            status: "running".into(),
            ..JobCard::default()
        });
        assert!(
            body.contains("&lt;odd&amp;name&gt;"),
            "a job name is escaped like any other text: {body}"
        );
        let shown = pre(&body);
        // the line is always there: a job that has not called a tool yet says it is starting
        let first_words: Vec<&str> = shown
            .lines()
            .map(|line| line.split_whitespace().next().unwrap_or(""))
            .collect();
        assert_eq!(first_words, ["Type", "Model", "Last"]);
        assert!(shown.contains("starting…"), "{shown}");
        assert!(shown.contains('?'), "{shown}");
    }

    #[test]
    fn telegram_shows_each_advisor_note_with_its_severity_in_a_code_block() {
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api, 7);
        let body = surface.advisor(&[
            AdvisorNote {
                severity: "blocker".into(),
                note: "`rm -rf /usr` would <destroy> the system".into(),
            },
            AdvisorNote {
                severity: "nit".into(),
                note: "say which file".into(),
            },
        ]);
        assert!(body.starts_with("⚖️ <b>advisor</b>"), "{body}");
        assert!(
            body.contains(
                "🛑 <i>blocker</i>\n<pre>`rm -rf /usr` would &lt;destroy&gt; the system</pre>"
            ),
            "{body}"
        );
        assert!(
            body.contains("💡 <i>nit</i>\n<pre>say which file</pre>"),
            "{body}"
        );
    }

    #[tokio::test]
    async fn answering_with_other_keeps_the_question_on_the_card() {
        // The question is up the chat once the card changes; the card has to carry it.
        let api = FakeApi::new();
        let surface = TelegramSurface::new(api.clone(), 7);
        surface
            .offer_options(&["a".to_string(), "b".to_string()], "Which one?")
            .await
            .unwrap();
        surface
            .retire_options("type your answer; your next message is it")
            .await
            .unwrap();
        let mut edits: Vec<String> = Vec::new();
        for call in api.calls() {
            if let Call::Edit { text, .. } = call {
                edits.push(text);
            }
        }
        assert!(!edits.is_empty(), "the card was retired in place");
        assert!(edits[0].contains("❓ Which one?"), "{}", edits[0]);
        assert!(edits[0].contains("type your answer"), "{}", edits[0]);
    }
}
