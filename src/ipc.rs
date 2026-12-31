use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::service::{App, AskOpts};
use crate::state::{AskRecord, Shared};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case")]
pub enum Request {
    #[serde(alias = "send")]
    Notify {
        text: String,
        #[serde(default)]
        role: Option<String>,
        #[serde(default)]
        chat_id: Option<i64>,
        /// Answer this guest query (answerGuestQuery) instead of sending to a chat.
        #[serde(default)]
        guest_query_id: Option<String>,
    },
    Ask {
        text: String,
        #[serde(default)]
        role: Option<String>,
        #[serde(default = "default_timeout")]
        timeout_sec: u64,
        /// Multiple-choice options. Empty/omitted ⇒ free-text ask.
        #[serde(default)]
        choices: Option<Vec<AskChoice>>,
        /// Override destination chat; omit ⇒ settings.chatIds[0].
        #[serde(default)]
        chat_id: Option<i64>,
        /// When set and not yet consumed, first ask uses answerGuestQuery.
        #[serde(default)]
        guest_query_id: Option<String>,
        /// Store the ask and return its id at once (see `answer`).
        #[serde(default, rename = "async")]
        is_async: bool,
        /// Orca bot to hand the result to when the ask settles.
        #[serde(default)]
        wake_bot: Option<String>,
        /// Orca chat id of the wake bot to land the handoff in (default: its Home chat).
        #[serde(default)]
        wake_chat: Option<String>,
    },
    /// State of a stored ask; with `wait_sec`, blocks until it settles or the wait ends.
    Answer {
        id: String,
        #[serde(default)]
        wait_sec: u64,
    },
    /// Send (or edit) a plain message with optional callback buttons. Does not
    /// block; button presses are routed to the instance `callbackCommand`.
    Post {
        text: String,
        #[serde(default)]
        chat_id: Option<i64>,
        #[serde(default)]
        buttons: Vec<Button>,
        /// Edit this message instead of sending a new one.
        #[serde(default)]
        edit_message_id: Option<i32>,
        /// Answer this guest query; no buttons or edits.
        #[serde(default)]
        guest_query_id: Option<String>,
    },
    /// Upload a local file (photo for jpeg/png/webp unless `as_document`, else document).
    SendFile {
        path: String,
        #[serde(default)]
        caption: Option<String>,
        #[serde(default)]
        chat_id: Option<i64>,
        #[serde(default)]
        as_document: bool,
    },
    /// Show the typing indicator in a chat.
    Typing {
        #[serde(default)]
        chat_id: Option<i64>,
    },
    Ping,
}

/// Inline button whose `data` is delivered to `callbackCommand` (max 64 bytes).
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Button {
    pub label: String,
    pub data: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AskChoice {
    pub id: String,
    pub label: String,
}

/// Orca bot names: letters, digits, `.`, `_`, `-`.
fn valid_bot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

fn default_timeout() -> u64 {
    600
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Response {
    pub ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ask_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// `answer` reply: pending | answered | expired | cancelled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
}

impl Response {
    fn ok_notify(message_id: Option<i32>) -> Self {
        Self {
            ok: true,
            error: None,
            message_id,
            ask_id: None,
            answer: None,
            status: None,
        }
    }

    fn ok_async(ask_id: String) -> Self {
        Self {
            ok: true,
            error: None,
            message_id: None,
            ask_id: Some(ask_id),
            answer: None,
            status: None,
        }
    }

    fn ok_status(ask: &AskRecord) -> Self {
        Self {
            ok: true,
            error: None,
            message_id: None,
            ask_id: Some(ask.id.clone()),
            answer: ask.result.clone(),
            status: Some(ask.status.as_str().to_string()),
        }
    }

    fn ok_ask(ask_id: String, answer: String) -> Self {
        Self {
            ok: true,
            error: None,
            message_id: None,
            ask_id: Some(ask_id),
            answer: Some(answer),
            status: None,
        }
    }

    fn err(msg: impl Into<String>) -> Self {
        Self {
            ok: false,
            error: Some(msg.into()),
            message_id: None,
            ask_id: None,
            answer: None,
            status: None,
        }
    }
}

pub fn listen(socket: &Path, app: Arc<App>, state: Arc<Shared>) -> Result<(), String> {
    if socket.exists() {
        std::fs::remove_file(socket).map_err(|err| format!("removing old socket: {err}"))?;
    }
    if let Some(parent) = socket.parent() {
        std::fs::create_dir_all(parent).map_err(|err| format!("creating socket dir: {err}"))?;
    }
    let listener =
        UnixListener::bind(socket).map_err(|err| format!("binding control socket: {err}"))?;
    // Allow the same user (and root via runuser) to connect.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o660));
    }
    log::info!("control socket listening on {}", socket.display());

    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                let app = Arc::clone(&app);
                let state = Arc::clone(&state);
                thread::spawn(move || {
                    if let Err(err) = handle_client(stream, &app, &state) {
                        log::error!("ipc client failed: {err}");
                    }
                });
            }
            Err(err) => {
                log::error!("accept failed: {err}");
                thread::sleep(Duration::from_secs(1));
            }
        }
    }
}

fn handle_client(stream: UnixStream, app: &Arc<App>, state: &Arc<Shared>) -> Result<(), String> {
    let mut reader = BufReader::new(stream.try_clone().map_err(|e| e.to_string())?);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| format!("reading request: {err}"))?;
    if line.trim().is_empty() {
        return Ok(());
    }
    let request: Request =
        serde_json::from_str(line.trim()).map_err(|err| format!("parsing request: {err}"))?;
    let response = match request {
        Request::Ping => Response {
            ok: true,
            error: None,
            message_id: None,
            ask_id: None,
            answer: None,
            status: None,
        },
        Request::Typing { chat_id } => match app.typing(chat_id) {
            Ok(()) => Response {
                ok: true,
                error: None,
                message_id: None,
                ask_id: None,
                answer: None,
                status: None,
            },
            Err(err) => Response::err(err),
        },
        Request::Notify {
            text,
            role,
            chat_id,
            guest_query_id,
        } => match app.notify(
            state,
            chat_id,
            guest_query_id.as_deref(),
            role.as_deref(),
            &text,
        ) {
            Ok(message_id) => Response::ok_notify(message_id),
            Err(err) => Response::err(err),
        },
        Request::Post {
            text,
            chat_id,
            buttons,
            edit_message_id,
            guest_query_id,
        } => match app.send_raw(
            state,
            chat_id,
            guest_query_id.as_deref(),
            &text,
            &buttons,
            edit_message_id,
        ) {
            Ok(message_id) => Response::ok_notify(message_id),
            Err(err) => Response::err(err),
        },
        Request::SendFile {
            path,
            caption,
            chat_id,
            as_document,
        } => match app.send_file(state, chat_id, &path, caption.as_deref(), as_document) {
            Ok(message_id) => Response::ok_notify(Some(message_id)),
            Err(err) => Response::err(err),
        },
        Request::Answer { id, wait_sec } => {
            match app.answer(state, &id, Duration::from_secs(wait_sec)) {
                Ok(ask) => Response::ok_status(&ask),
                Err(err) => Response::err(err),
            }
        }
        Request::Ask {
            text,
            role,
            timeout_sec,
            choices,
            chat_id,
            guest_query_id,
            is_async,
            wake_bot,
            wake_chat,
        } => {
            let choices = choices.unwrap_or_default();
            // Guest asks keep the blocking path: their reply goes through answerGuestQuery.
            let opts = AskOpts {
                role: role.as_deref(),
                text: &text,
                timeout: Duration::from_secs(timeout_sec),
                chat_id,
                choices: &choices,
                guest_query_id: guest_query_id.as_deref(),
                is_async,
                wake_bot: wake_bot.as_deref(),
                wake_chat: wake_chat.as_deref(),
            };
            if let Some(bad) = wake_bot.as_deref().filter(|b| !valid_bot_name(b)) {
                Response::err(format!("invalid --wake-bot name {bad:?}"))
            } else if let Some(bad) = wake_chat.as_deref().filter(|c| !valid_bot_name(c)) {
                Response::err(format!("invalid --wake-chat id {bad:?}"))
            } else if wake_chat.is_some() && wake_bot.is_none() {
                Response::err("--wake-chat requires --wake-bot")
            } else if wake_bot.is_some() && !is_async {
                Response::err("--wake-bot requires --async")
            } else if is_async {
                match app.ask_async(state, opts) {
                    Ok(ask_id) => Response::ok_async(ask_id),
                    Err(err) => Response::err(err),
                }
            } else if app.orca_enabled() && !choices.is_empty() && guest_query_id.is_none() {
                // Non-blocking: the press reaches the Orca bot as a new message.
                match app.post_choices(
                    state,
                    chat_id,
                    &text,
                    &choices,
                    Duration::from_secs(timeout_sec),
                ) {
                    Ok(message_id) => Response::ok_notify(Some(message_id)),
                    Err(err) => Response::err(err),
                }
            } else {
                match app.ask(state, opts) {
                    Ok((ask_id, answer)) => Response::ok_ask(ask_id, answer),
                    Err(err) => Response::err(err),
                }
            }
        }
    };
    let mut writer = stream;
    let body = serde_json::to_string(&response).map_err(|e| e.to_string())?;
    writeln!(writer, "{body}").map_err(|err| format!("writing response: {err}"))?;
    Ok(())
}

pub fn call(socket: &Path, request: &Request) -> Result<Response, String> {
    let mut stream = UnixStream::connect(socket)
        .map_err(|err| format!("connecting to {}: {err}", socket.display()))?;
    let body = serde_json::to_string(request).map_err(|e| e.to_string())?;
    writeln!(stream, "{body}").map_err(|err| format!("writing request: {err}"))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|err| format!("reading response: {err}"))?;
    serde_json::from_str(line.trim()).map_err(|err| format!("parsing response: {err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_notify_round_trip() {
        let request = Request::Notify {
            text: "hello".into(),
            role: Some("agent".into()),
            chat_id: None,
            guest_query_id: Some("gq".into()),
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""cmd":"notify""#));
        let parsed: Request = serde_json::from_str(&json).unwrap();
        match parsed {
            Request::Notify {
                text,
                role,
                guest_query_id,
                ..
            } => {
                assert_eq!(guest_query_id.as_deref(), Some("gq"));
                assert_eq!(text, "hello");
                assert_eq!(role.as_deref(), Some("agent"));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_post_round_trip_defaults() {
        let parsed: Request = serde_json::from_str(r#"{"cmd":"post","text":"hi"}"#).unwrap();
        assert!(matches!(
            parsed,
            Request::Post {
                edit_message_id: None,
                ..
            }
        ));
        let request = Request::Post {
            text: "hi".into(),
            chat_id: Some(1),
            buttons: vec![Button {
                label: "Undo".into(),
                data: "u:abc".into(),
            }],
            edit_message_id: Some(7),
            guest_query_id: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""cmd":"post""#));
        let parsed: Request = serde_json::from_str(&json).unwrap();
        match parsed {
            Request::Post {
                buttons,
                edit_message_id,
                ..
            } => {
                assert_eq!(buttons[0].data, "u:abc");
                assert_eq!(edit_message_id, Some(7));
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_accepts_legacy_send_alias() {
        let parsed: Request =
            serde_json::from_str(r#"{"cmd":"send","text":"hi","role":"agent"}"#).unwrap();
        match parsed {
            Request::Notify { text, .. } => assert_eq!(text, "hi"),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_typing_round_trip() {
        let json = serde_json::to_string(&Request::Typing { chat_id: Some(7) }).unwrap();
        assert!(json.contains(r#""cmd":"typing""#));
        match serde_json::from_str::<Request>(r#"{"cmd":"typing"}"#).unwrap() {
            Request::Typing { chat_id } => assert_eq!(chat_id, None),
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_ask_default_timeout() {
        let parsed: Request =
            serde_json::from_str(r#"{"cmd":"ask","text":"Ship it?","role":"agent"}"#).unwrap();
        match parsed {
            Request::Ask {
                text,
                role,
                timeout_sec,
                choices,
                chat_id,
                guest_query_id,
                is_async,
                wake_bot,
                wake_chat,
            } => {
                assert!(!is_async && wake_bot.is_none() && wake_chat.is_none());
                assert_eq!(text, "Ship it?");
                assert_eq!(role.as_deref(), Some("agent"));
                assert_eq!(timeout_sec, 600);
                assert!(choices.is_none());
                assert!(chat_id.is_none());
                assert!(guest_query_id.is_none());
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_ask_with_choices_and_chat_id() {
        let request = Request::Ask {
            text: "Ship it?".into(),
            role: Some("agent".into()),
            timeout_sec: 120,
            choices: Some(vec![
                AskChoice {
                    id: "confirm".into(),
                    label: "Confirm".into(),
                },
                AskChoice {
                    id: "cancel".into(),
                    label: "Cancel".into(),
                },
            ]),
            chat_id: Some(42),
            guest_query_id: Some("gq-1".into()),
            is_async: false,
            wake_bot: None,
            wake_chat: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(json.contains(r#""cmd":"ask""#));
        assert!(json.contains(r#""id":"confirm""#));
        assert!(json.contains(r#""label":"Confirm""#));
        assert!(json.contains(r#""chat_id":42"#));
        assert!(json.contains(r#""guest_query_id":"gq-1""#));
        let parsed: Request = serde_json::from_str(&json).unwrap();
        match parsed {
            Request::Ask {
                choices,
                chat_id,
                guest_query_id,
                timeout_sec,
                ..
            } => {
                assert_eq!(timeout_sec, 120);
                assert_eq!(chat_id, Some(42));
                assert_eq!(guest_query_id.as_deref(), Some("gq-1"));
                let choices = choices.expect("choices");
                assert_eq!(choices.len(), 2);
                assert_eq!(choices[0].id, "confirm");
                assert_eq!(choices[1].label, "Cancel");
            }
            other => panic!("unexpected {other:?}"),
        }
    }

    #[test]
    fn request_ask_async_and_answer_round_trip() {
        let parsed: Request = serde_json::from_str(
            r#"{"cmd":"ask","text":"q","async":true,"wake_bot":"Pax","timeout_sec":86400}"#,
        )
        .unwrap();
        match parsed {
            Request::Ask {
                is_async,
                wake_bot,
                timeout_sec,
                ..
            } => {
                assert!(is_async);
                assert_eq!(wake_bot.as_deref(), Some("Pax"));
                assert_eq!(timeout_sec, 86400);
            }
            other => panic!("unexpected {other:?}"),
        }
        let json = serde_json::to_string(&Request::Answer {
            id: "abc".into(),
            wait_sec: 5,
        })
        .unwrap();
        assert!(json.contains(r#""cmd":"answer""#));
        assert!(matches!(
            serde_json::from_str::<Request>(r#"{"cmd":"answer","id":"x"}"#).unwrap(),
            Request::Answer { wait_sec: 0, .. }
        ));
    }

    #[test]
    fn bot_names_are_validated() {
        assert!(valid_bot_name("Pax-2.x_y"));
        assert!(!valid_bot_name(""));
        assert!(!valid_bot_name("a b"));
        assert!(!valid_bot_name("a;rm"));
    }

    #[test]
    fn response_ok_ask_serializes_camel_case() {
        let response = Response::ok_ask("abcd1234".into(), "yes".into());
        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains(r#""askId":"abcd1234""#));
        assert!(json.contains(r#""answer":"yes""#));
        assert!(!json.contains("message_id"));
    }

    #[test]
    fn response_err_omits_optional_fields() {
        let response = Response::err("nope");
        let json = serde_json::to_string(&response).unwrap();
        assert_eq!(json, r#"{"ok":false,"error":"nope"}"#);
    }
}
