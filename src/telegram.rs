use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::time::Duration;

use frankenstein::client_ureq::Bot;
use frankenstein::inline_mode::{
    InlineQueryResult, InlineQueryResultArticle, InputTextMessageContent,
};
use frankenstein::methods::{
    AnswerCallbackQueryParams, AnswerGuestQueryParams, EditMessageTextParams, GetFileParams,
    GetUpdatesParams, SendChatActionParams, SendDocumentParams, SendMessageParams, SendPhotoParams,
};
use frankenstein::types::{
    AllowedUpdate, ChatAction, InlineKeyboardButton, InlineKeyboardMarkup, ReplyMarkup,
};
use frankenstein::updates::Update;
use frankenstein::TelegramApi;

use crate::ipc::{AskChoice, Button};

const TEXT_LIMIT: usize = 3500;
/// Telegram caps media captions at 1024 characters.
const CAPTION_LIMIT: usize = 1024;
const HTTP_TIMEOUT: Duration = Duration::from_secs(70);

/// Bot API origin. `TELEGRAM_BOTS_API_URL` redirects the daemon to a fake server in tests;
/// only loopback origins are accepted so the bot token cannot be sent to another host.
fn api_base() -> String {
    const DEFAULT: &str = "https://api.telegram.org";
    let Some(url) = std::env::var("TELEGRAM_BOTS_API_URL")
        .ok()
        .map(|url| url.trim().trim_end_matches('/').to_string())
        .filter(|url| !url.is_empty())
    else {
        return DEFAULT.into();
    };
    if is_loopback_origin(&url) {
        log::warn!("TELEGRAM_BOTS_API_URL active: Bot API calls go to {url}");
        url
    } else {
        log::error!("ignoring TELEGRAM_BOTS_API_URL={url:?}: only http://127.0.0.1 or http://localhost allowed");
        DEFAULT.into()
    }
}

fn is_loopback_origin(url: &str) -> bool {
    let Some(rest) = url.strip_prefix("http://") else {
        return false;
    };
    // Origin only: host[:port], no path, userinfo or query.
    let (host, port) = rest.split_once(':').unwrap_or((rest, ""));
    (host == "127.0.0.1" || host == "localhost")
        && (port.is_empty() || port.bytes().all(|b| b.is_ascii_digit()))
}

pub struct Telegram {
    bot: Bot,
    agent: ureq::Agent,
    token: String,
}

/// Why a file could not be fetched.
#[derive(Debug, PartialEq, Eq)]
pub enum FetchError {
    TooLarge,
    Failed(String),
}

/// Where an ask message lives (private chat or guest/inline).
#[derive(Clone, Debug)]
pub enum EditTarget {
    Chat { chat_id: i64, message_id: i32 },
    Inline(String),
}

impl Telegram {
    pub fn new(token: &str) -> Self {
        let agent = ureq::Agent::new_with_config(
            ureq::config::Config::builder()
                .http_status_as_error(false)
                .timeout_global(Some(HTTP_TIMEOUT))
                .build(),
        );
        Self {
            bot: Bot::builder()
                .api_url(format!("{}/bot{token}", api_base()))
                .request_agent(agent.clone())
                .build(),
            agent,
            token: token.to_string(),
        }
    }

    /// Download a file (getFile, then the file endpoint) into `dest`, at most `max` bytes.
    /// Returns the byte count. `dest` is removed on failure.
    pub fn fetch_file(&self, file_id: &str, dest: &Path, max: u64) -> Result<u64, FetchError> {
        let params = GetFileParams::builder().file_id(file_id).build();
        let file = self.bot.get_file(&params).map_err(|err| {
            let err = err.to_string();
            if err.contains("too big") {
                FetchError::TooLarge
            } else {
                FetchError::Failed(format!("getFile: {err}"))
            }
        })?;
        let file = file.result;
        if file.file_size.is_some_and(|size| size > max) {
            return Err(FetchError::TooLarge);
        }
        let path = file
            .file_path
            .ok_or_else(|| FetchError::Failed("getFile returned no file_path".into()))?;
        let url = format!("{}/file/bot{}/{path}", api_base(), self.token);
        let result = self.download(&url, dest, max);
        if result.is_err() {
            let _ = std::fs::remove_file(dest);
        }
        result
    }

    fn download(&self, url: &str, dest: &Path, max: u64) -> Result<u64, FetchError> {
        // Errors are described without the URL, which carries the bot token.
        let failed = |what: &str| FetchError::Failed(what.to_string());
        let mut response = self
            .agent
            .get(url)
            .call()
            .map_err(|_| failed("file download request failed"))?;
        if !response.status().is_success() {
            return Err(FetchError::Failed(format!(
                "file download returned HTTP {}",
                response.status().as_u16()
            )));
        }
        let mut out = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dest)
            .map_err(|err| FetchError::Failed(format!("creating file: {err}")))?;
        let mut reader = response.body_mut().as_reader().take(max + 1);
        let written = std::io::copy(&mut reader, &mut out)
            .map_err(|err| FetchError::Failed(format!("writing file: {err}")))?;
        if written > max {
            return Err(FetchError::TooLarge);
        }
        Ok(written)
    }

    pub fn updates(&self, offset: Option<i64>, guest_mode: bool) -> Result<Vec<Update>, String> {
        let mut allowed = vec![AllowedUpdate::Message, AllowedUpdate::CallbackQuery];
        if guest_mode {
            allowed.push(AllowedUpdate::GuestMessage);
        }
        let params = GetUpdatesParams::builder()
            .maybe_offset(offset)
            .timeout(50u32)
            .allowed_updates(allowed)
            .build();
        self.bot
            .get_updates(&params)
            .map(|response| response.result)
            .map_err(|err| err.to_string())
    }

    pub fn send(
        &self,
        chat_id: i64,
        text: &str,
        markup: Option<InlineKeyboardMarkup>,
    ) -> Result<i32, String> {
        let params = SendMessageParams::builder()
            .chat_id(chat_id)
            .text(clip(text))
            .maybe_reply_markup(markup.map(ReplyMarkup::InlineKeyboardMarkup))
            .build();
        self.bot
            .send_message(&params)
            .map(|response| response.result.message_id)
            .map_err(|err| err.to_string())
    }

    /// Upload a local file as a photo or document; returns the message id.
    pub fn send_file(
        &self,
        chat_id: i64,
        path: &Path,
        caption: Option<&str>,
        photo: bool,
    ) -> Result<i32, String> {
        let upload = frankenstein::input_file::FileUpload::InputFile(path.to_path_buf().into());
        let caption = caption.map(|c| clip_chars(c, CAPTION_LIMIT));
        let result = if photo {
            let params = SendPhotoParams::builder()
                .chat_id(chat_id)
                .photo(upload)
                .maybe_caption(caption)
                .build();
            self.bot.send_photo(&params).map(|r| r.result.message_id)
        } else {
            let params = SendDocumentParams::builder()
                .chat_id(chat_id)
                .document(upload)
                .maybe_caption(caption)
                .build();
            self.bot.send_document(&params).map(|r| r.result.message_id)
        };
        result.map_err(|err| err.to_string())
    }

    /// The bot's own id and username (getMe).
    pub fn me(&self) -> Result<(u64, String), String> {
        let user = self.bot.get_me().map_err(|err| err.to_string())?.result;
        let username = user.username.ok_or("getMe returned no username")?;
        Ok((user.id, username))
    }

    /// Show the "typing..." indicator in a chat (lasts about 5 seconds).
    pub fn typing(&self, chat_id: i64) -> Result<(), String> {
        let params = SendChatActionParams::builder()
            .chat_id(chat_id)
            .action(ChatAction::Typing)
            .build();
        self.bot
            .send_chat_action(&params)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn answer_guest(
        &self,
        query_id: &str,
        text: &str,
        markup: Option<InlineKeyboardMarkup>,
    ) -> Result<String, String> {
        let article = InlineQueryResultArticle::builder()
            .id("1")
            .title("telegram-bots")
            .input_message_content(
                InputTextMessageContent::builder()
                    .message_text(clip(text))
                    .build(),
            )
            .maybe_reply_markup(markup)
            .build();
        let params = AnswerGuestQueryParams::builder()
            .guest_query_id(query_id)
            .result(InlineQueryResult::from(article))
            .build();
        self.bot
            .answer_guest_query(&params)
            .map(|response| response.result.inline_message_id)
            .map_err(|err| err.to_string())
    }

    pub fn answer_callback(&self, callback_id: &str, text: Option<&str>) -> Result<(), String> {
        let params = AnswerCallbackQueryParams::builder()
            .callback_query_id(callback_id)
            .maybe_text(text.map(|t| clip_chars(t, 200)))
            .build();
        self.bot
            .answer_callback_query(&params)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }

    pub fn edit(
        &self,
        target: &EditTarget,
        text: &str,
        markup: Option<InlineKeyboardMarkup>,
    ) -> Result<(), String> {
        let params = match target {
            EditTarget::Inline(id) => EditMessageTextParams::builder()
                .text(clip(text))
                .maybe_reply_markup(markup.clone())
                .inline_message_id(id)
                .build(),
            EditTarget::Chat {
                chat_id,
                message_id,
            } => EditMessageTextParams::builder()
                .text(clip(text))
                .maybe_reply_markup(markup)
                .chat_id(*chat_id)
                .message_id(*message_id)
                .build(),
        };
        self.bot
            .edit_message_text(&params)
            .map(|_| ())
            .map_err(|err| err.to_string())
    }
}

pub fn empty_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::builder()
        .inline_keyboard(Vec::new())
        .build()
}

pub fn choice_keyboard(ask_id: &str, choices: &[AskChoice]) -> InlineKeyboardMarkup {
    let row = choices
        .iter()
        .map(|choice| {
            InlineKeyboardButton::builder()
                .text(choice.label.clone())
                .callback_data(callback_data(ask_id, &choice.id))
                .build()
        })
        .collect();
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![row])
        .build()
}

/// One row of buttons carrying raw callback data (routed to `callbackCommand`).
pub fn data_keyboard(buttons: &[Button]) -> InlineKeyboardMarkup {
    let row = buttons
        .iter()
        .map(|button| {
            InlineKeyboardButton::builder()
                .text(button.label.clone())
                .callback_data(button.data.clone())
                .build()
        })
        .collect();
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![row])
        .build()
}

/// Telegram rejects answerCallbackQuery text over 200 chars.
fn clip_chars(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}

/// Prefix of callback data on buttons whose presses go to the Orca bot.
const ORCA_PREFIX: &str = "o:";

/// Longest choice id that fits Telegram's 64-byte callback data with the Orca prefix
/// and a 10-digit unix expiry: `o:` + 10 digits + `:`.
pub const ORCA_ID_MAX: usize = 64 - ORCA_PREFIX.len() - 11;

/// Callback data for one Orca choice button: `o:<expires_at>:<choice_id>`.
fn orca_callback_data(choice_id: &str, expires_at: u64) -> String {
    format!("{ORCA_PREFIX}{expires_at}:{choice_id}")
}

/// One row of stateless buttons whose presses are handed to the Orca bot.
/// `expires_at` (unix seconds) is embedded in the callback data so late presses
/// are refused even after a daemon restart.
pub fn orca_keyboard(choices: &[AskChoice], expires_at: u64) -> InlineKeyboardMarkup {
    let row = choices
        .iter()
        .map(|choice| {
            InlineKeyboardButton::builder()
                .text(choice.label.clone())
                .callback_data(orca_callback_data(&choice.id, expires_at))
                .build()
        })
        .collect();
    InlineKeyboardMarkup::builder()
        .inline_keyboard(vec![row])
        .build()
}

/// Choice id and optional expiry from `o:[<expires_at>:]<choice_id>` callback payloads.
/// Legacy payloads without the expiry never expire.
pub fn parse_orca_callback(data: &str) -> Option<(&str, Option<u64>)> {
    let rest = data.strip_prefix(ORCA_PREFIX)?;
    if let Some((expires, id)) = rest.split_once(':') {
        if let Ok(expires) = expires.parse::<u64>() {
            if !id.is_empty() {
                return Some((id, Some(expires)));
            }
            return None;
        }
    }
    (!rest.is_empty()).then_some((rest, None))
}

/// Label of the button carrying `data` on the message the press came from.
pub fn button_label(markup: &InlineKeyboardMarkup, data: &str) -> Option<String> {
    markup
        .inline_keyboard
        .iter()
        .flatten()
        .find(|b| b.callback_data.as_deref() == Some(data))
        .map(|b| b.text.clone())
}

pub fn callback_data(ask_id: &str, choice_id: &str) -> String {
    format!("a:{ask_id}:{choice_id}")
}

/// Parse `a:{ask_id}:{choice_id}` callback payloads.
pub fn parse_choice_callback(data: &str) -> Option<(String, String)> {
    let rest = data.strip_prefix("a:")?;
    let (ask_id, choice_id) = rest.split_once(':')?;
    if ask_id.is_empty() || choice_id.is_empty() {
        return None;
    }
    Some((ask_id.to_string(), choice_id.to_string()))
}

fn clip(text: &str) -> String {
    let mut clipped: String = text.chars().take(TEXT_LIMIT).collect();
    if text.chars().count() > TEXT_LIMIT {
        clipped.push('…');
    }
    clipped
}

#[cfg(test)]
mod tests {
    #[test]
    fn api_override_accepts_only_loopback_origins() {
        use super::is_loopback_origin as ok;
        assert!(ok("http://127.0.0.1:8080"));
        assert!(ok("http://localhost:9"));
        assert!(ok("http://localhost"));
        assert!(!ok("https://127.0.0.1:8080"));
        assert!(!ok("http://evil.example"));
        assert!(!ok("http://127.0.0.1.evil.example"));
        assert!(!ok("http://127.0.0.1:80@evil.example"));
        assert!(!ok("http://localhost:80/x"));
        assert!(!ok("http://127.0.0.1:80?x=1"));
    }

    use super::*;

    #[test]
    fn clip_chars_is_char_safe() {
        assert_eq!(clip_chars(&"é".repeat(250), 200).chars().count(), 200);
        assert_eq!(clip_chars("ok", 200), "ok");
    }

    #[test]
    fn clip_leaves_short_text() {
        assert_eq!(clip("hello"), "hello");
    }

    #[test]
    fn clip_truncates_long_text() {
        let long: String = "あ".repeat(TEXT_LIMIT + 10);
        let clipped = clip(&long);
        assert_eq!(clipped.chars().count(), TEXT_LIMIT + 1);
        assert!(clipped.ends_with('…'));
    }

    #[test]
    fn orca_keyboard_round_trip() {
        let choices = [AskChoice {
            id: "yes".into(),
            label: "Confirm".into(),
        }];
        let markup = orca_keyboard(&choices, 1_700_000_000);
        let data = markup.inline_keyboard[0][0].callback_data.clone().unwrap();
        assert_eq!(data, "o:1700000000:yes");
        assert_eq!(
            parse_orca_callback(&data),
            Some(("yes", Some(1_700_000_000)))
        );
        assert_eq!(button_label(&markup, &data).as_deref(), Some("Confirm"));
        assert_eq!(button_label(&markup, "o:1700000000:no"), None);
        // Legacy payloads without expiry still parse.
        assert_eq!(parse_orca_callback("o:yes"), Some(("yes", None)));
        assert_eq!(parse_orca_callback("o:"), None);
        assert_eq!(parse_orca_callback("o:123:"), None);
        assert_eq!(parse_orca_callback("o:nope:yes"), Some(("nope:yes", None)));
        assert_eq!(parse_orca_callback("a:x:y"), None);
        // A max-length id with a 10-digit expiry fits in 64 bytes.
        let id = "x".repeat(ORCA_ID_MAX);
        let long = orca_callback_data(&id, 9_999_999_999);
        assert_eq!(long.len(), 64);
    }

    #[test]
    fn choice_callback_round_trip() {
        let data = callback_data("abcd1234", "confirm");
        assert_eq!(
            parse_choice_callback(&data),
            Some(("abcd1234".into(), "confirm".into()))
        );
        assert!(parse_choice_callback("nope").is_none());
        assert!(parse_choice_callback("a:only").is_none());
    }

    #[test]
    fn data_keyboard_carries_raw_data() {
        let markup = data_keyboard(&[Button {
            label: "Undo".into(),
            data: "u:abc".into(),
        }]);
        assert_eq!(
            markup.inline_keyboard[0][0].callback_data.as_deref(),
            Some("u:abc")
        );
        assert_eq!(markup.inline_keyboard[0][0].text, "Undo");
    }

    #[test]
    fn choice_keyboard_encodes_ids() {
        let markup = choice_keyboard(
            "abcd1234",
            &[
                AskChoice {
                    id: "confirm".into(),
                    label: "Confirm".into(),
                },
                AskChoice {
                    id: "cancel".into(),
                    label: "Cancel".into(),
                },
            ],
        );
        assert_eq!(markup.inline_keyboard.len(), 1);
        assert_eq!(markup.inline_keyboard[0].len(), 2);
        assert_eq!(
            markup.inline_keyboard[0][0].callback_data.as_deref(),
            Some("a:abcd1234:confirm")
        );
        assert_eq!(markup.inline_keyboard[0][1].text, "Cancel");
    }
}
