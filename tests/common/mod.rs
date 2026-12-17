//! Fake Telegram Bot API plus a daemon harness for end-to-end bridge tests.
#![allow(dead_code)]

use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

pub const BOT_USERNAME: &str = "BrownFamBot";
pub const ALLOWED: i64 = 42;
pub const STRANGER: i64 = 7;
pub const DM_CHAT: i64 = 42;
pub const GROUP_CHAT: i64 = -100;

#[derive(Default)]
struct Inner {
    updates: Vec<(i64, Value)>,
    next_update: i64,
    next_message: i64,
    calls: Vec<(String, Value)>,
    /// (chat_id, message_id) -> the bot's message as Telegram currently shows it.
    messages: HashMap<(i64, i64), Value>,
    /// file_id -> (bytes, whether getFile reports the size).
    files: HashMap<String, (Vec<u8>, bool)>,
    /// file_ids whose bytes were actually fetched from the file endpoint.
    downloads: Vec<String>,
    /// Make sendChatAction fail (ok:false).
    fail_chat_action: bool,
}

/// In-process Bot API: serves getUpdates/getMe/send*/edit*/answer*, records every call.
#[derive(Clone)]
pub struct FakeTelegram {
    inner: Arc<(Mutex<Inner>, Condvar)>,
    pub url: String,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn chat(id: i64) -> Value {
    let kind = if id < 0 { "supergroup" } else { "private" };
    json!({"id": id, "type": kind})
}

fn user(id: i64) -> Value {
    json!({"id": id, "is_bot": false, "first_name": format!("u{id}")})
}

impl FakeTelegram {
    pub fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let fake = Self {
            inner: Arc::new((Mutex::new(Inner::default()), Condvar::new())),
            url,
        };
        let server = fake.clone();
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let server = server.clone();
                thread::spawn(move || server.serve(stream));
            }
        });
        fake
    }

    fn serve(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().unwrap());
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
            let is_get = line.starts_with("GET ");
            let mut len = 0usize;
            let mut ctype = String::new();
            let mut chunked = false;
            loop {
                let mut header = String::new();
                reader.read_line(&mut header).unwrap();
                let raw = header.trim_end().to_string();
                let header = raw.to_ascii_lowercase();
                if header.is_empty() {
                    break;
                }
                if header.starts_with("transfer-encoding:") && header.contains("chunked") {
                    chunked = true;
                }
                if header.starts_with("content-type:") {
                    ctype = raw["content-type:".len()..].trim().to_string();
                }
                if let Some(v) = header.strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            if chunked {
                body.clear();
                loop {
                    let mut size = String::new();
                    reader.read_line(&mut size).unwrap();
                    let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                    let mut chunk = vec![0; n + 2];
                    reader.read_exact(&mut chunk).unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&chunk[..n]);
                }
            } else {
                reader.read_exact(&mut body).unwrap();
            }
            let params: Value = match ctype.split("boundary=").nth(1) {
                Some(boundary) => parse_multipart(&body, boundary.trim_matches('"')),
                None => serde_json::from_slice(&body).unwrap_or(Value::Null),
            };
            if is_get {
                let id = path.rsplit('/').next().unwrap_or("").to_string();
                let bytes = {
                    let mut g = self.inner.0.lock().unwrap();
                    g.downloads.push(id.clone());
                    g.files.get(&id).map(|f| f.0.clone())
                };
                let (status, bytes) = match bytes {
                    Some(b) => ("200 OK", b),
                    None => ("404 Not Found", Vec::new()),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\ncontent-length: {}\r\n\r\n",
                    bytes.len()
                );
                if stream.write_all(head.as_bytes()).is_err() || stream.write_all(&bytes).is_err() {
                    return;
                }
                continue;
            }
            let method = path.rsplit('/').next().unwrap_or("").to_string();
            let reply = self.handle(&method, params);
            let failing =
                method == "sendChatAction" && self.inner.0.lock().unwrap().fail_chat_action;
            let out = if failing {
                json!({"ok": false, "error_code": 400, "description": "Bad Request: nope"})
            } else {
                json!({"ok": true, "result": reply})
            }
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\n\r\n{out}",
                out.len()
            );
            if stream.write_all(resp.as_bytes()).is_err() {
                return;
            }
        }
    }

    fn handle(&self, method: &str, params: Value) -> Value {
        let (lock, cv) = &*self.inner;
        if method == "getUpdates" {
            let offset = params["offset"].as_i64().unwrap_or(0);
            let deadline = Instant::now() + Duration::from_millis(300);
            let mut g = lock.lock().unwrap();
            g.updates.retain(|(id, _)| *id >= offset);
            while g.updates.is_empty() && Instant::now() < deadline {
                g = cv.wait_timeout(g, Duration::from_millis(50)).unwrap().0;
            }
            return Value::Array(g.updates.iter().map(|(_, u)| u.clone()).collect());
        }
        let mut g = lock.lock().unwrap();
        g.calls.push((method.to_string(), params.clone()));
        cv.notify_all();
        match method {
            "getMe" => {
                json!({"id": 99, "is_bot": true, "first_name": "Fam", "username": BOT_USERNAME})
            }
            "sendMessage" => {
                g.next_message += 1;
                let id = g.next_message;
                let chat_id = params["chat_id"].as_i64().unwrap();
                let msg = json!({
                    "message_id": id, "date": now(), "chat": chat(chat_id),
                    "from": {"id": 99, "is_bot": true, "first_name": "Fam", "username": BOT_USERNAME},
                    "text": params["text"], "reply_markup": params.get("reply_markup"),
                });
                g.messages.insert((chat_id, id), msg.clone());
                msg
            }
            "editMessageText" => {
                let key = (
                    params["chat_id"].as_i64().unwrap_or(0),
                    params["message_id"].as_i64().unwrap_or(0),
                );
                if let Some(msg) = g.messages.get_mut(&key) {
                    msg["text"] = params["text"].clone();
                    msg["reply_markup"] =
                        params.get("reply_markup").cloned().unwrap_or(Value::Null);
                    return msg.clone();
                }
                json!(true)
            }
            "getFile" => {
                let id = params["file_id"].as_str().unwrap_or("").to_string();
                match g.files.get(&id) {
                    Some((bytes, report_size)) => {
                        let mut f = json!({
                            "file_id": id, "file_unique_id": id, "file_path": format!("files/{id}"),
                        });
                        if *report_size {
                            f["file_size"] = json!(bytes.len());
                        }
                        f
                    }
                    None => Value::Null,
                }
            }
            "sendPhoto" | "sendDocument" => {
                g.next_message += 1;
                let id = g.next_message;
                let chat_id = params["chat_id"].as_i64().unwrap();
                json!({
                    "message_id": id, "date": now(), "chat": chat(chat_id),
                    "from": {"id": 99, "is_bot": true, "first_name": "Fam", "username": BOT_USERNAME},
                })
            }
            "answerGuestQuery" => json!({"inline_message_id": "inl1"}),
            _ => json!(true),
        }
    }

    fn push(&self, mut update: Value) {
        let (lock, cv) = &*self.inner;
        let mut g = lock.lock().unwrap();
        g.next_update += 1;
        update["update_id"] = json!(g.next_update);
        let id = g.next_update;
        g.updates.push((id, update));
        cv.notify_all();
    }

    fn message(&self, chat_id: i64, from: i64, text: &str, extra: Value) -> Value {
        let mut m = json!({
            "message_id": 1000 + self.inner.0.lock().unwrap().updates.len() as i64 + rand_bump(),
            "date": now(), "chat": chat(chat_id), "from": user(from), "text": text,
        });
        for (k, v) in extra.as_object().into_iter().flatten() {
            m[k] = v.clone();
        }
        m
    }

    /// A text message in a private chat (chat id = user id) or group (negative chat id).
    pub fn say(&self, chat_id: i64, from: i64, text: &str) {
        self.push(json!({"message": self.message(chat_id, from, text, json!({}))}));
    }

    pub fn dm(&self, from: i64, text: &str) {
        self.say(from, from, text);
    }

    /// Group message replying to a message the bot sent.
    pub fn reply_to_bot(&self, chat_id: i64, from: i64, text: &str, bot_message_id: i64) {
        let reply = self
            .inner
            .0
            .lock()
            .unwrap()
            .messages
            .get(&(chat_id, bot_message_id))
            .cloned()
            .expect("known bot message");
        let m = self.message(chat_id, from, text, json!({"reply_to_message": reply}));
        self.push(json!({"message": m}));
    }

    /// Make `bytes` downloadable as `file_id`. `report_size` false hides the size from getFile.
    pub fn add_file(&self, file_id: &str, bytes: &[u8], report_size: bool) {
        self.inner
            .0
            .lock()
            .unwrap()
            .files
            .insert(file_id.into(), (bytes.to_vec(), report_size));
    }

    /// File ids fetched from the file endpoint so far.
    pub fn downloads(&self) -> Vec<String> {
        self.inner.0.lock().unwrap().downloads.clone()
    }

    /// A message carrying files (`fields` like `{"document": {...}}`) plus extra message keys
    /// such as `media_group_id` or `reply_to_message`.
    pub fn media(&self, chat_id: i64, from: i64, caption: &str, fields: Value, extra: Value) {
        let mut m = self.message(chat_id, from, "", extra);
        m.as_object_mut().unwrap().remove("text");
        if !caption.is_empty() {
            m["caption"] = json!(caption);
        }
        for (k, v) in fields.as_object().into_iter().flatten() {
            m[k] = v.clone();
        }
        self.push(json!({"message": m}));
    }

    /// Like `media`, but delivered as a guest-mode query.
    pub fn media_guest(&self, chat_id: i64, from: i64, caption: &str, fields: Value, extra: Value) {
        let mut m = self.message(chat_id, from, "", extra);
        m.as_object_mut().unwrap().remove("text");
        m["caption"] = json!(caption);
        for (k, v) in fields.as_object().into_iter().flatten() {
            m[k] = v.clone();
        }
        self.push(json!({"guest_message": m}));
    }

    /// Message from the bot, as Telegram would embed it in a reply.
    pub fn bot_message_for_reply(&self, chat_id: i64, message_id: i64) -> Value {
        self.bot_message(chat_id, message_id)
    }

    /// Guest-mode query: the user @mentions the bot in a chat it is not in.
    pub fn guest(&self, chat_id: i64, from: i64, text: &str, query_id: &str) {
        let m = self.message(chat_id, from, text, json!({"guest_query_id": query_id}));
        self.push(json!({"guest_message": m}));
    }

    /// Press a button on the bot's message as Telegram shows it now (keyboard as currently set).
    pub fn press(&self, chat_id: i64, message_id: i64, from: i64, data: &str) {
        let msg = self.bot_message(chat_id, message_id);
        self.press_with(msg, from, data);
    }

    /// Press with a snapshot taken earlier (a stale client that still shows the keyboard).
    pub fn press_with(&self, message: Value, from: i64, data: &str) {
        let id = format!("cb{}", self.inner.0.lock().unwrap().next_update + 1);
        self.push(json!({"callback_query": {
            "id": id, "from": user(from), "chat_instance": "ci", "data": data, "message": message,
        }}));
    }

    pub fn last_message_id(&self) -> i64 {
        self.inner.0.lock().unwrap().next_message
    }

    pub fn bot_message(&self, chat_id: i64, message_id: i64) -> Value {
        self.inner
            .0
            .lock()
            .unwrap()
            .messages
            .get(&(chat_id, message_id))
            .cloned()
            .expect("known bot message")
    }

    pub fn fail_chat_actions(&self) {
        self.inner.0.lock().unwrap().fail_chat_action = true;
    }

    /// All recorded calls to `method`, oldest first.
    pub fn calls(&self, method: &str) -> Vec<Value> {
        self.inner
            .0
            .lock()
            .unwrap()
            .calls
            .iter()
            .filter(|(m, _)| m == method)
            .map(|(_, p)| p.clone())
            .collect()
    }

    pub fn wait_calls(&self, method: &str, n: usize) -> Vec<Value> {
        poll(|| {
            let c = self.calls(method);
            (c.len() >= n).then_some(c)
        })
        .unwrap_or_else(|| panic!("timed out waiting for {n} {method} call(s)"))
    }
}

/// Multipart body to JSON: text fields as strings (chat_id as a number); a file part as
/// `{"filename", "content"}` (content lossy UTF-8).
fn parse_multipart(body: &[u8], boundary: &str) -> Value {
    let delim = format!("--{boundary}").into_bytes();
    let mut out = serde_json::Map::new();
    let mut rest = body;
    let find = |hay: &[u8], needle: &[u8]| hay.windows(needle.len()).position(|w| w == needle);
    while let Some(i) = find(rest, &delim) {
        rest = &rest[i + delim.len()..];
        let Some(end) = find(rest, b"\r\n\r\n") else {
            break;
        };
        let head = String::from_utf8_lossy(&rest[..end]).to_string();
        let data = &rest[end + 4..];
        let next = find(data, &delim).unwrap_or(data.len());
        let content = &data[..next.saturating_sub(2)];
        let attr = |key: &str| {
            head.split(&format!("{key}=\""))
                .nth(1)
                .and_then(|r| r.split('"').next())
                .map(str::to_string)
        };
        if let Some(name) = attr("name") {
            let text = String::from_utf8_lossy(content).to_string();
            let value = match attr("filename") {
                Some(filename) => json!({"filename": filename, "content": text}),
                None if name == "chat_id" => json!(text.parse::<i64>().unwrap_or(0)),
                None => json!(text),
            };
            out.insert(name, value);
        }
        rest = &data[next..];
    }
    Value::Object(out)
}

fn rand_bump() -> i64 {
    use std::sync::atomic::{AtomicI64, Ordering};
    static N: AtomicI64 = AtomicI64::new(0);
    N.fetch_add(1, Ordering::Relaxed)
}

/// Poll every 25ms for up to 30s. A ready condition returns on the next slice;
/// the window covers a daemon stalled behind a heavy Nix build.
pub fn poll<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline {
        if let Some(v) = f() {
            return Some(v);
        }
        thread::sleep(Duration::from_millis(25));
    }
    None
}

const FAKE_ORCA: &str = r#"#!/bin/sh
D="$FAKE_ORCA_DIR"
echo "$*" >> "$D/orca-args"
cat > "$D/stdin"
{ cat "$D/stdin"; echo "-----"; } >> "$D/handoffs"
echo '{"ok":true,"result":{"chatId":"c1"}}'
"#;

fn shared_orca() -> &'static Path {
    static SCRIPT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    SCRIPT.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("tb-fake-orca-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("orca");
        fs::write(&path, FAKE_ORCA).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    })
}

fn spawn_daemon(tg: &FakeTelegram, dir: &Path, instance: &str, env: &[(&str, &str)]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
        .args(["--instance", instance, "daemon"])
        .env("TELEGRAM_BOTS_API_URL", &tg.url)
        .env("TELEGRAM_BOTS_TOKEN_FILE", dir.join("token"))
        .env("TELEGRAM_BOTS_SETTINGS", dir.join("settings.json"))
        .env("STATE_DIRECTORY", dir.join("state"))
        .env("TELEGRAM_BOTS_SOCKET", dir.join("sock"))
        .env("TELEGRAM_BOTS_ORCA_CLI", shared_orca())
        .env("FAKE_ORCA_DIR", dir)
        .envs(env.iter().copied())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

/// A real daemon process wired to a `FakeTelegram` and a fake Orca CLI.
pub struct Bridge {
    pub tg: FakeTelegram,
    dir: PathBuf,
    child: Child,
    instance: &'static str,
}

impl Bridge {
    pub fn start() -> Self {
        Self::start_with(true)
    }

    pub fn start_with(guest_mode: bool) -> Self {
        Self::start_seeded(guest_mode, |_| {})
    }

    /// Like `start_with`, but `seed` can prepare the state dir before the daemon starts.
    pub fn start_seeded(guest_mode: bool, seed: impl FnOnce(&Path)) -> Self {
        Self::start_full(guest_mode, &[], seed)
    }

    /// Like `start_seeded`, with extra `orca.sendDirs`.
    pub fn start_full(guest_mode: bool, send_dirs: &[&Path], seed: impl FnOnce(&Path)) -> Self {
        Self::start_ack(guest_mode, send_dirs, "none", &[], seed)
    }

    /// Like `start_full`, with `orca.ack` set (`"typing"` shows the typing indicator).
    pub fn start_ack(
        guest_mode: bool,
        send_dirs: &[&Path],
        ack: &str,
        env: &[(&str, &str)],
        seed: impl FnOnce(&Path),
    ) -> Self {
        let tg = FakeTelegram::start();
        let dir = std::env::temp_dir().join(format!(
            "tb-bridge-{}-{}",
            std::process::id(),
            rand_bump() + now() as i64
        ));
        fs::create_dir_all(dir.join("state")).unwrap();
        seed(&dir.join("state"));
        fs::write(dir.join("token"), "TESTTOKEN").unwrap();
        let settings = json!({
            "instance": "fam", "chatIds": [DM_CHAT], "allowedUserIds": [ALLOWED],
            // 30s is the production default. 10s can kill the fake CLI under a loaded
            // Nix build before it records the handoff.
            "guestMode": guest_mode, "orca": {"bot": "BrownFam", "timeoutSec": 30, "sendDirs": send_dirs, "ack": ack},
        });
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        let child = spawn_daemon(&tg, &dir, "fam", env);
        let bridge = Self {
            tg,
            dir,
            child,
            instance: "fam",
        };
        poll(|| bridge.dir.join("sock").exists().then_some(())).expect("daemon control socket");
        bridge.tg.wait_calls("getMe", 1);
        bridge
    }

    /// A plain (non-Orca) `agent` instance: no orca block, so `ask --async` is allowed.
    pub fn start_agent() -> Self {
        let tg = FakeTelegram::start();
        let dir = std::env::temp_dir().join(format!(
            "tb-agent-{}-{}",
            std::process::id(),
            rand_bump() + now() as i64
        ));
        fs::create_dir_all(dir.join("state")).unwrap();
        fs::write(dir.join("token"), "TESTTOKEN").unwrap();
        let settings = json!({
            "instance": "agent", "chatIds": [DM_CHAT], "allowedUserIds": [ALLOWED],
        });
        fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        let child = spawn_daemon(&tg, &dir, "agent", &[]);
        let bridge = Self {
            tg,
            dir,
            child,
            instance: "agent",
        };
        poll(|| bridge.dir.join("sock").exists().then_some(())).expect("daemon control socket");
        bridge
    }

    /// Kill the daemon and start it again on the same state dir and fake API.
    pub fn restart(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(self.dir.join("sock"));
        self.child = spawn_daemon(&self.tg, &self.dir, self.instance, &[]);
        poll(|| self.dir.join("sock").exists().then_some(())).expect("daemon control socket");
    }

    /// Run the CLI; returns (exit code, stdout, stderr).
    pub fn cli_code(&self, args: &[&str]) -> (i32, String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
            .args(["--instance", self.instance])
            .args(args)
            .env("TELEGRAM_BOTS_SOCKET", self.socket())
            .output()
            .unwrap();
        (
            out.status.code().unwrap_or(-1),
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }

    /// Arguments of every fake `orca` invocation so far.
    pub fn orca_args(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("orca-args"))
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub fn state_dir(&self) -> PathBuf {
        self.dir.join("state")
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("sock")
    }

    /// Run the CLI against the daemon (e.g. `post`, `notify`); returns stdout.
    pub fn cli(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
            .args(["--instance", self.instance])
            .args(args)
            .env("TELEGRAM_BOTS_SOCKET", self.dir.join("sock"))
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "cli {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    /// Handoffs delivered to the Orca bot so far.
    pub fn handoffs(&self) -> Vec<String> {
        fs::read_to_string(self.dir.join("handoffs"))
            .unwrap_or_default()
            .split("-----\n")
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    }

    pub fn wait_handoffs(&self, n: usize) -> Vec<String> {
        poll(|| {
            let h = self.handoffs();
            (h.len() >= n).then_some(h)
        })
        .unwrap_or_else(|| {
            panic!(
                "timed out waiting for {n} handoff(s), have {:?}",
                self.handoffs()
            )
        })
    }

    /// For negative checks: send a sentinel from an allowed user through `via` (same Orca
    /// queue as the action under test), wait for its handoff, and return every other handoff.
    /// Updates are handled in order, so the sentinel arriving means earlier ones are done.
    pub fn settled_handoffs(&self, via: Via) -> Vec<String> {
        let tag = format!("sentinel-{}", rand_bump());
        match via {
            Via::Dm => self.tg.dm(ALLOWED, &tag),
            Via::Group => self
                .tg
                .say(GROUP_CHAT, ALLOWED, &format!("@{BOT_USERNAME} {tag}")),
            Via::Guest => self
                .tg
                .guest(555, ALLOWED, &format!("@{BOT_USERNAME} {tag}"), &tag),
        }
        poll(|| {
            let h = self.handoffs();
            h.iter().any(|m| m.contains(&tag)).then_some(h)
        })
        .expect("sentinel handoff")
        .into_iter()
        .filter(|m| !m.contains(&tag))
        .collect()
    }

    /// Run the CLI expecting failure; returns stderr.
    pub fn cli_fail(&self, args: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
            .args(["--instance", self.instance])
            .args(args)
            .env("TELEGRAM_BOTS_SOCKET", self.socket())
            .output()
            .unwrap();
        assert!(!out.status.success(), "cli {args:?} unexpectedly succeeded");
        String::from_utf8(out.stderr).unwrap()
    }
}

/// Which Orca queue a sentinel uses.
#[derive(Clone, Copy)]
pub enum Via {
    Dm,
    Group,
    Guest,
}

impl Drop for Bridge {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
