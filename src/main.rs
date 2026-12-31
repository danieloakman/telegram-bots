mod commands;
mod files;
mod ipc;
mod orca;
mod proc;
mod service;
mod settings;
mod state;
mod telegram;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use clap::{Parser, Subcommand};

use crate::ipc::{AskChoice, Button, Request, Response};
use crate::service::App;
use crate::settings::Settings;
use crate::state::Shared;
use crate::telegram::Telegram;

#[derive(Debug, Parser)]
#[command(
    name = "telegram-bots",
    about = "Nix-configured Telegram bots (notify / ask / optional commands)"
)]
struct Cli {
    /// Instance id (matches services.telegram-bots.instances.<name>).
    #[arg(long, env = "TELEGRAM_BOTS_INSTANCE")]
    instance: Option<String>,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Long-poll Telegram and serve the control socket (systemd default).
    Daemon,
    /// Fire-and-forget notice.
    Notify {
        /// Optional role tag shown as a `[role]` line before the message (none by default).
        #[arg(long)]
        role: Option<String>,
        /// Destination chat (default: TELEGRAM_BOTS_CHAT_ID, else settings chatIds[0]).
        #[arg(long, env = "TELEGRAM_BOTS_CHAT_ID")]
        chat_id: Option<i64>,
        /// Answer a guest query instead of sending to a chat (default: TELEGRAM_BOTS_GUEST_QUERY_ID).
        #[arg(long, env = "TELEGRAM_BOTS_GUEST_QUERY_ID")]
        guest_query_id: Option<String>,
        /// Message body. If omitted, read stdin.
        text: Option<String>,
    },
    /// Ask a question and block until a Telegram reply (or timeout). With `--choice` on an
    /// Orca instance it returns at once (prints the message id); the press arrives as a message.
    Ask {
        #[arg(long, default_value = "agent")]
        role: String,
        /// Seconds until the ask expires (default 600; use a large value with --async).
        /// On an Orca instance with --choice, how long the buttons work before the message
        /// loses them and late presses are ignored.
        #[arg(long, default_value_t = 600)]
        timeout: u64,
        /// Send the question, print the ask id and return. Fetch the result with `answer <id>`.
        /// Not available on Orca instances.
        #[arg(long = "async")]
        is_async: bool,
        /// With --async: also hand the result to this Orca bot (plain handoff) when answered
        /// or expired. Needs the `orca` CLI for the daemon (TELEGRAM_BOTS_ORCA_CLI or PATH).
        #[arg(long, value_name = "BOT", requires = "is_async")]
        wake_bot: Option<String>,
        /// With --wake-bot: land the handoff in this Orca chat of the bot (an id from
        /// `orca bot chats`) instead of its Home chat.
        #[arg(long, value_name = "CHAT_ID", requires = "wake_bot")]
        wake_chat: Option<String>,
        /// Destination chat (default: TELEGRAM_BOTS_CHAT_ID, else settings chatIds[0]).
        #[arg(long, env = "TELEGRAM_BOTS_CHAT_ID")]
        chat_id: Option<i64>,
        /// Inline-keyboard choice as `id=Label` (repeatable). Answer is the id.
        #[arg(long = "choice", value_name = "ID=LABEL", value_parser = parse_choice)]
        choices: Vec<AskChoice>,
        /// Guest query id for answerGuestQuery (default: TELEGRAM_BOTS_GUEST_QUERY_ID).
        #[arg(long, env = "TELEGRAM_BOTS_GUEST_QUERY_ID")]
        guest_query_id: Option<String>,
        text: Option<String>,
    },
    /// Result of a stored ask: prints `pending`, `answered <key|text>`, `expired` or `cancelled`.
    /// Exit code 0 answered, 2 pending, 3 expired or cancelled, 1 error.
    Answer {
        /// Ask id printed by `ask --async`.
        id: String,
        /// Block up to this many seconds for the ask to settle (default: check once).
        #[arg(long, default_value_t = 0)]
        wait: u64,
    },
    /// Send or edit a message with callback buttons; prints the message id.
    /// Button presses run the instance `callbackCommand`.
    Post {
        /// Destination chat (default: TELEGRAM_BOTS_CHAT_ID, else settings chatIds[0]).
        #[arg(long, env = "TELEGRAM_BOTS_CHAT_ID")]
        chat_id: Option<i64>,
        /// Edit this message id instead of sending a new message.
        #[arg(long)]
        edit_message_id: Option<i32>,
        /// Answer a guest query (no buttons/edit; default: TELEGRAM_BOTS_GUEST_QUERY_ID).
        #[arg(long, env = "TELEGRAM_BOTS_GUEST_QUERY_ID")]
        guest_query_id: Option<String>,
        /// Button as `Label=callback-data` (repeatable, data max 64 bytes).
        #[arg(long = "button", value_name = "LABEL=DATA", value_parser = parse_button)]
        buttons: Vec<Button>,
        text: Option<String>,
    },
    /// Upload a local file to a chat (photo for jpeg/png/webp, else document). The file must
    /// be under the attachments dir or `orca.sendDirs`; max 50 MB.
    SendFile {
        /// Destination chat (default: TELEGRAM_BOTS_CHAT_ID, else settings chatIds[0]).
        #[arg(long, env = "TELEGRAM_BOTS_CHAT_ID", allow_hyphen_values = true)]
        chat_id: Option<i64>,
        /// Caption (max 1024 chars).
        #[arg(long)]
        caption: Option<String>,
        /// Send images as a document (uncompressed) instead of a photo.
        #[arg(long)]
        document: bool,
        /// Absolute path of the file.
        path: String,
    },
    /// Show the "typing..." indicator in a chat (about 5 seconds).
    Typing {
        /// Destination chat (default: TELEGRAM_BOTS_CHAT_ID, else settings chatIds[0]).
        #[arg(long, env = "TELEGRAM_BOTS_CHAT_ID")]
        chat_id: Option<i64>,
    },
    /// Check the daemon control socket.
    Ping,
    /// Print the `telegram-msg` agent skill (SKILL.md) to stdout.
    Skill,
}

/// Agent skill describing how to read and answer Orca-routed Telegram messages.
const SKILL_MD: &str = include_str!("../skills/telegram-msg/SKILL.md");

fn parse_button(raw: &str) -> Result<Button, String> {
    let (label, data) = raw
        .rsplit_once('=')
        .ok_or_else(|| String::from("expected Label=data"))?;
    let (label, data) = (label.trim(), data.trim());
    if label.is_empty() || data.is_empty() {
        return Err("expected non-empty Label=data".into());
    }
    if data.len() > 64 {
        return Err("button data must be at most 64 bytes".into());
    }
    Ok(Button {
        label: label.to_string(),
        data: data.to_string(),
    })
}

fn parse_choice(raw: &str) -> Result<AskChoice, String> {
    let (id, label) = raw
        .split_once('=')
        .ok_or_else(|| String::from("expected id=Label"))?;
    let id = id.trim();
    let label = label.trim();
    if id.is_empty() || label.is_empty() {
        return Err("expected non-empty id=Label".into());
    }
    if id.contains(':') {
        return Err("choice id must not contain ':'".into());
    }
    Ok(AskChoice {
        id: id.to_string(),
        label: label.to_string(),
    })
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("info")).init();
    if let Err(err) = run() {
        eprintln!("{err}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), String> {
    let cli = Cli::parse();
    let instance = cli.instance.clone();
    match cli.command.unwrap_or(Command::Daemon) {
        Command::Daemon => run_daemon(instance),
        Command::Notify {
            role,
            chat_id,
            guest_query_id,
            text,
        } => {
            let text = message_text(text)?;
            client_call(
                instance.as_deref(),
                Request::Notify {
                    text,
                    role,
                    chat_id,
                    guest_query_id,
                },
            )
        }
        Command::Ask {
            role,
            timeout,
            chat_id,
            choices,
            guest_query_id,
            is_async,
            wake_bot,
            wake_chat,
            text,
        } => {
            let text = message_text(text)?;
            let response = raw_call(
                instance.as_deref(),
                Request::Ask {
                    text,
                    role: Some(role),
                    timeout_sec: timeout,
                    choices: if choices.is_empty() {
                        None
                    } else {
                        Some(choices)
                    },
                    chat_id,
                    guest_query_id,
                    is_async,
                    wake_bot,
                    wake_chat,
                },
            )?;
            if !response.ok {
                return Err(response.error.unwrap_or_else(|| "ask failed".into()));
            }
            if is_async {
                println!("{}", response.ask_id.unwrap_or_default());
                return Ok(());
            }
            match (response.answer, response.message_id) {
                (Some(answer), _) => println!("{answer}"),
                // Orca mode with choices: posted, answer arrives as a message.
                (None, Some(message_id)) => println!("{message_id}"),
                (None, None) => println!(),
            }
            Ok(())
        }
        Command::Answer { id, wait } => {
            let response = raw_call(instance.as_deref(), Request::Answer { id, wait_sec: wait })?;
            if !response.ok {
                return Err(response.error.unwrap_or_else(|| "answer failed".into()));
            }
            let (line, code) = answer_line(
                response.status.as_deref().unwrap_or("pending"),
                response.answer.as_deref(),
            );
            println!("{line}");
            std::process::exit(code);
        }
        Command::Post {
            chat_id,
            edit_message_id,
            guest_query_id,
            buttons,
            text,
        } => {
            let text = message_text(text)?;
            let response = raw_call(
                instance.as_deref(),
                Request::Post {
                    text,
                    chat_id,
                    buttons,
                    edit_message_id,
                    guest_query_id,
                },
            )?;
            if !response.ok {
                return Err(response.error.unwrap_or_else(|| "post failed".into()));
            }
            if let Some(message_id) = response.message_id {
                println!("{message_id}");
            }
            Ok(())
        }
        Command::SendFile {
            chat_id,
            caption,
            document,
            path,
        } => {
            let response = raw_call(
                instance.as_deref(),
                Request::SendFile {
                    path,
                    caption,
                    chat_id,
                    as_document: document,
                },
            )?;
            if !response.ok {
                return Err(response.error.unwrap_or_else(|| "send-file failed".into()));
            }
            if let Some(message_id) = response.message_id {
                println!("{message_id}");
            }
            Ok(())
        }
        Command::Typing { chat_id } => {
            let response = raw_call(instance.as_deref(), Request::Typing { chat_id })?;
            if response.ok {
                Ok(())
            } else {
                Err(response.error.unwrap_or_else(|| "typing failed".into()))
            }
        }
        Command::Ping => client_call(instance.as_deref(), Request::Ping),
        Command::Skill => {
            print!("{SKILL_MD}");
            Ok(())
        }
    }
}

/// Output line and exit code for an ask status.
fn answer_line(status: &str, result: Option<&str>) -> (String, i32) {
    match status {
        "answered" => (
            format!("answered {}", result.unwrap_or_default())
                .trim_end()
                .to_string(),
            0,
        ),
        "expired" | "cancelled" => (status.to_string(), 3),
        _ => ("pending".to_string(), 2),
    }
}

fn message_text(arg: Option<String>) -> Result<String, String> {
    if let Some(text) = arg {
        if text.trim().is_empty() {
            return Err("message text is empty".into());
        }
        return Ok(text);
    }
    let mut buf = String::new();
    std::io::Read::read_to_string(&mut std::io::stdin(), &mut buf)
        .map_err(|err| format!("reading stdin: {err}"))?;
    let text = buf.trim_end().to_string();
    if text.is_empty() {
        return Err("message text is empty".into());
    }
    Ok(text)
}

fn client_call(instance: Option<&str>, request: Request) -> Result<(), String> {
    let response = raw_call(instance, request)?;
    if !response.ok {
        return Err(response.error.unwrap_or_else(|| "request failed".into()));
    }
    if let Some(answer) = response.answer {
        println!("{answer}");
    } else if let Some(message_id) = response.message_id {
        log::info!("sent message_id={message_id}");
    }
    Ok(())
}

fn raw_call(instance: Option<&str>, request: Request) -> Result<Response, String> {
    // CLI must not inherit a foreign STATE_DIRECTORY (e.g. another systemd unit).
    let socket = socket_path(instance, /* prefer_state_directory */ false)?;
    ipc::call(&socket, &request)
}

fn run_daemon(instance: Option<String>) -> Result<(), String> {
    let instance = instance
        .or_else(|| std::env::var("TELEGRAM_BOTS_INSTANCE").ok())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| String::from("daemon requires --instance or TELEGRAM_BOTS_INSTANCE"))?;
    let token_path = env_var("TELEGRAM_BOTS_TOKEN_FILE")?;
    let token = std::fs::read_to_string(&token_path)
        .map_err(|err| format!("reading telegram token: {err}"))?;
    let token = token.trim();
    if token.is_empty() || token == "REPLACE_ME" {
        return Err("telegram bot token is missing (set tokenFile / sops secret)".into());
    }
    let settings = Settings::load(Path::new(&env_var("TELEGRAM_BOTS_SETTINGS")?))?;
    if settings.instance != instance {
        log::warn!(
            "TELEGRAM_BOTS_INSTANCE={instance} differs from settings.instance={}",
            settings.instance
        );
    }
    let state_dir = env_var("STATE_DIRECTORY")?;
    if let Some(orca) = &settings.orca {
        let mut protected = vec![PathBuf::from(&state_dir), PathBuf::from(&token_path)];
        protected.extend(
            std::env::var("TELEGRAM_BOTS_SETTINGS")
                .ok()
                .map(PathBuf::from),
        );
        let attachments = Path::new(&state_dir).join("attachments");
        for dir in &orca.send_dirs {
            files::check_send_dir(dir, &protected, &attachments)?;
        }
    }
    let state = Shared::load(Path::new(&state_dir))?;
    let socket = socket_path(Some(&instance), /* prefer_state_directory */ true)?;
    let orca = match &settings.orca {
        Some(cfg) => Some(orca::Orca::new(cfg, &instance)?),
        None => None,
    };
    let app = Arc::new(App::new(settings, Telegram::new(token), orca));

    let app_ipc = Arc::clone(&app);
    let state_ipc = Arc::clone(&state);
    let socket_ipc = socket.clone();
    thread::spawn(move || {
        if let Err(err) = ipc::listen(&socket_ipc, app_ipc, state_ipc) {
            log::error!("ipc listener exited: {err}");
            std::process::exit(1);
        }
    });

    log::info!(
        "starting daemon instance={instance} socket={}",
        socket.display()
    );
    app.run_poll(state)
}

fn socket_path(instance: Option<&str>, prefer_state_directory: bool) -> Result<PathBuf, String> {
    if let Ok(path) = std::env::var("TELEGRAM_BOTS_SOCKET") {
        return Ok(PathBuf::from(path));
    }
    if prefer_state_directory {
        if let Ok(state) = std::env::var("STATE_DIRECTORY") {
            return Ok(PathBuf::from(state).join("telegram-bots.sock"));
        }
    }
    let instance = instance.ok_or_else(|| {
        String::from("CLI requires --instance (or TELEGRAM_BOTS_INSTANCE / TELEGRAM_BOTS_SOCKET)")
    })?;
    let home = std::env::var("HOME").map_err(|_| String::from("HOME is not set"))?;
    let state_home =
        std::env::var("XDG_STATE_HOME").unwrap_or_else(|_| format!("{home}/.local/state"));
    Ok(PathBuf::from(state_home).join(format!("telegram-bots-{instance}/telegram-bots.sock")))
}

fn env_var(key: &str) -> Result<String, String> {
    std::env::var(key).map_err(|_| format!("{key} is not set"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_button_label_data() {
        let b = parse_button("Auto-confirm=w:abc").unwrap();
        assert_eq!(b.label, "Auto-confirm");
        assert_eq!(b.data, "w:abc");
        assert!(parse_button("nodata").is_err());
        assert!(parse_button(&format!("x={}", "d".repeat(65))).is_err());
    }

    #[test]
    fn answer_line_statuses_and_exit_codes() {
        assert_eq!(answer_line("pending", None), ("pending".into(), 2));
        assert_eq!(
            answer_line("answered", Some("yes")),
            ("answered yes".into(), 0)
        );
        assert_eq!(answer_line("expired", None), ("expired".into(), 3));
        assert_eq!(
            answer_line("cancelled", Some("cancel")),
            ("cancelled".into(), 3)
        );
    }

    #[test]
    fn parse_choice_id_label() {
        let choice = parse_choice("confirm=Confirm").unwrap();
        assert_eq!(choice.id, "confirm");
        assert_eq!(choice.label, "Confirm");
        assert!(parse_choice("nocolon").is_err());
        assert!(parse_choice("=Label").is_err());
        assert!(parse_choice("a:b=Label").is_err());
    }
}
