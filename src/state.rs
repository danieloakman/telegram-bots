use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ipc::AskChoice;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum AskStatus {
    Pending,
    Answered,
    Expired,
    Cancelled,
}

impl AskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Answered => "answered",
            Self::Expired => "expired",
            Self::Cancelled => "cancelled",
        }
    }
}

/// A question sent to Telegram, persisted as `asks/<id>.json` in the state dir.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AskRecord {
    pub id: String,
    pub role: String,
    pub chat_id: i64,
    /// Chat message id when sent via sendMessage; absent for guest/inline asks.
    pub message_id: Option<i32>,
    /// Inline message id when sent via answerGuestQuery.
    pub inline_message_id: Option<String>,
    /// Non-empty => only callback choices complete this ask.
    pub choice_ids: Vec<String>,
    /// Labels parallel to `choice_ids` (for settle text).
    #[serde(default)]
    pub choice_labels: Vec<String>,
    /// Message text as sent (used when the expired message is edited).
    #[serde(default)]
    pub body: String,
    /// Created by `ask --async`: nobody blocks on it.
    #[serde(default)]
    pub is_async: bool,
    /// Orca bot to hand the result to when the ask settles.
    #[serde(default)]
    pub wake_bot: Option<String>,
    /// Orca chat of `wake_bot` that gets the handoff; `None` means its Home chat.
    #[serde(default)]
    pub wake_chat: Option<String>,
    /// Wake handoff still owed (set on settle, cleared once delivered).
    #[serde(default)]
    pub wake_pending: bool,
    pub created: u64,
    pub expires_at: u64,
    pub status: AskStatus,
    /// Answer text or choice key once settled.
    #[serde(default)]
    pub result: Option<String>,
    #[serde(default)]
    pub settled_at: Option<u64>,
}

/// Settled asks are kept this long so late `answer` polls still find them.
const ASK_RETENTION_SECS: u64 = 24 * 3600;

pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

impl AskRecord {
    pub fn choice_label(&self, choice_id: &str) -> Option<&str> {
        self.choice_ids
            .iter()
            .position(|id| id == choice_id)
            .and_then(|i| self.choice_labels.get(i).map(String::as_str))
    }

    pub fn from_choices(choices: &[AskChoice]) -> (Vec<String>, Vec<String>) {
        let ids = choices.iter().map(|c| c.id.clone()).collect();
        let labels = choices.iter().map(|c| c.label.clone()).collect();
        (ids, labels)
    }
}

pub struct Shared {
    dir: PathBuf,
    offset: Mutex<Option<i64>>,
    /// Telegram chat id → Orca chat id (persisted in `orca-chats.json`).
    orca_chats: Mutex<HashMap<i64, String>>,
    /// Telegram chat id → nonce of a `--chat new` send whose Orca chat is not linked yet
    /// (persisted in `orca-pending.json`).
    orca_pending: Mutex<HashMap<i64, String>>,
    /// Daemon start (unix secs). Without a readable `orca-last-update`, older messages are skipped.
    started_at: u64,
    /// Highest update_id already handed to the Orca route (persisted).
    orca_last_update: Mutex<Option<i64>>,
    /// Button messages (chat_id, message_id) whose single press was claimed; oldest first.
    orca_pressed: Mutex<Vec<(i64, i32)>>,
    /// Orca choice-button messages that must lose their keyboard at `expires_at`.
    orca_expiring: Mutex<Vec<OrcaExpiry>>,
    /// All known asks (pending and recently settled), mirrored in `asks/<id>.json`.
    asks: Mutex<HashMap<String, AskRecord>>,
    /// Notified whenever an ask settles.
    asks_cv: Condvar,
    /// Wake handoffs in flight or backing off: ask id → (failed attempts, not before).
    wakes: Mutex<HashMap<String, (u32, Instant)>>,
    /// Guest query ids already answered (answerGuestQuery is one-shot); oldest first, persisted.
    consumed_guest_queries: Mutex<Vec<String>>,
    /// Chat ids seen as guest chats (bot not a member); cleared by a normal message there.
    guest_chats: Mutex<HashSet<i64>>,
}

/// An Orca choice-button message whose keyboard must be removed at `expires_at`.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct OrcaExpiry {
    pub chat_id: i64,
    pub message_id: i32,
    pub expires_at: u64,
    pub text: String,
}

/// Write via a temp file in the same dir, fsync, then rename, so readers never see a torn file.
const MAX_PRESSED: usize = 1000;
const MAX_GUEST_QUERIES: usize = 1000;
const MAX_EXPIRING: usize = 1000;

fn load_orca_expiring(dir: &Path) -> Vec<OrcaExpiry> {
    let path = dir.join("orca-expiring.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    match serde_json::from_str(&text) {
        Ok(list) => list,
        Err(err) => {
            log::warn!("ignoring bad orca-expiring.json: {err}");
            Vec::new()
        }
    }
}

fn load_guest_queries(dir: &Path) -> Vec<String> {
    fs::read_to_string(dir.join("guest-answered"))
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
}

fn load_pressed(dir: &Path) -> Vec<(i64, i32)> {
    fs::read_to_string(dir.join("orca-pressed"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let (c, m) = l.split_once(' ')?;
            Some((c.parse().ok()?, m.parse().ok()?))
        })
        .collect()
}

fn asks_dir(dir: &Path) -> PathBuf {
    dir.join("asks")
}

/// Load `asks/*.json`; unreadable, unparsable or misnamed files are moved aside to
/// `<id>.corrupt-<unix secs>`,
/// settled asks past retention are deleted.
fn load_asks(dir: &Path) -> HashMap<String, AskRecord> {
    let mut out = HashMap::new();
    let Ok(entries) = fs::read_dir(asks_dir(dir)) else {
        return out;
    };
    let now = unix_now();
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
        let record = fs::read_to_string(&path)
            .map_err(|e| e.to_string())
            .and_then(|t| serde_json::from_str::<AskRecord>(&t).map_err(|e| e.to_string()))
            .and_then(|r| {
                if valid_ask_id(&r.id) && r.id == stem {
                    Ok(r)
                } else {
                    Err(format!("id {:?} does not match file name", r.id))
                }
            });
        match record {
            Ok(r) if ask_retention_over(&r, now) => {
                let _ = fs::remove_file(&path);
            }
            Ok(r) => {
                out.insert(r.id.clone(), r);
            }
            Err(err) => {
                let aside = path.with_extension(format!("corrupt-{}", unix_now()));
                log::warn!("moving bad ask file {} aside: {err}", path.display());
                let _ = fs::rename(&path, aside);
            }
        }
    }
    out
}

/// Ask ids are short alphanumeric strings (8 hex chars in practice); nothing else may become a path.
fn valid_ask_id(id: &str) -> bool {
    (1..=16).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_alphanumeric())
}

fn ask_retention_over(ask: &AskRecord, now: u64) -> bool {
    ask.status != AskStatus::Pending
        && ask
            .settled_at
            .is_some_and(|t| now >= t.saturating_add(ASK_RETENTION_SECS))
}

fn write_atomic(path: &Path, data: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let tmp = path.with_extension("tmp");
    let mut file = fs::File::create(&tmp)?;
    file.write_all(data)?;
    file.sync_all()?;
    fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent() {
        if let Ok(dir) = fs::File::open(dir) {
            let _ = dir.sync_all();
        }
    }
    Ok(())
}

/// Load a persisted `i64 → String` map. Missing file ⇒ empty. A file that does not parse is
/// moved aside to `<name>.corrupt-<unix nanos>` and the map starts empty; any other read
/// error (permissions, I/O) is returned so the daemon refuses to start instead of
/// overwriting good data later.
fn load_map(dir: &Path, name: &str) -> Result<HashMap<i64, String>, String> {
    let path = dir.join(name);
    let text = match fs::read_to_string(&path) {
        Ok(text) => text,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(HashMap::new()),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            return Ok(set_aside_corrupt(dir, name, &err.to_string()))
        }
        Err(err) => return Err(format!("reading {name}: {err}")),
    };
    match serde_json::from_str(&text) {
        Ok(map) => Ok(map),
        Err(err) => Ok(set_aside_corrupt(dir, name, &err.to_string())),
    }
}

fn set_aside_corrupt(dir: &Path, name: &str, detail: &str) -> HashMap<i64, String> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let aside = format!("{name}.corrupt-{nanos}");
    log::warn!("{name} is corrupt ({detail}); moving it to {aside}");
    if let Err(err) = fs::rename(dir.join(name), dir.join(&aside)) {
        log::warn!("could not move corrupt {name}: {err}");
    }
    HashMap::new()
}

fn save_map(dir: &Path, name: &str, map: &HashMap<i64, String>) -> Result<(), String> {
    let json = serde_json::to_string(map).map_err(|err| err.to_string())?;
    write_atomic(&dir.join(name), json.as_bytes()).map_err(|err| format!("writing {name}: {err}"))
}

impl Shared {
    pub fn load(dir: &Path) -> Result<Arc<Self>, String> {
        fs::create_dir_all(dir).map_err(|err| format!("creating state dir: {err}"))?;
        let offset_path = dir.join("offset");
        let offset = if offset_path.exists() {
            let text =
                fs::read_to_string(&offset_path).map_err(|err| format!("reading offset: {err}"))?;
            let text = text.trim();
            if text.is_empty() {
                None
            } else {
                Some(
                    text.parse::<i64>()
                        .map_err(|err| format!("parsing offset: {err}"))?,
                )
            }
        } else {
            None
        };
        let orca_chats = load_map(dir, "orca-chats.json")?;
        let orca_pending = load_map(dir, "orca-pending.json")?;
        let orca_last_update = fs::read_to_string(dir.join("orca-last-update"))
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        Ok(Arc::new(Self {
            dir: dir.to_path_buf(),
            offset: Mutex::new(offset),
            orca_chats: Mutex::new(orca_chats),
            orca_pending: Mutex::new(orca_pending),
            started_at: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            orca_last_update: Mutex::new(orca_last_update),
            orca_pressed: Mutex::new(load_pressed(dir)),
            orca_expiring: Mutex::new(load_orca_expiring(dir)),
            asks: Mutex::new(load_asks(dir)),
            asks_cv: Condvar::new(),
            wakes: Mutex::new(HashMap::new()),
            consumed_guest_queries: Mutex::new(load_guest_queries(dir)),
            guest_chats: Mutex::new(HashSet::new()),
        }))
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn offset(&self) -> Option<i64> {
        *self.offset.lock().expect("offset lock")
    }

    pub fn set_offset(&self, offset: i64) -> Result<(), String> {
        *self.offset.lock().expect("offset lock") = Some(offset);
        write_atomic(&self.dir.join("offset"), offset.to_string().as_bytes())
            .map_err(|err| format!("writing offset: {err}"))
    }

    pub fn orca_chat(&self, telegram_chat: i64) -> Option<String> {
        self.orca_chats
            .lock()
            .expect("orca_chats lock")
            .get(&telegram_chat)
            .cloned()
    }

    /// Link (or with `None`, unlink) a Telegram chat. The in-memory map is updated even if
    /// the save fails.
    pub fn set_orca_chat(&self, telegram_chat: i64, orca_chat: Option<&str>) -> Result<(), String> {
        let mut chats = self.orca_chats.lock().expect("orca_chats lock");
        match orca_chat {
            Some(id) => chats.insert(telegram_chat, id.to_string()),
            None => chats.remove(&telegram_chat),
        };
        save_map(&self.dir, "orca-chats.json", &chats)
    }

    pub fn orca_pending(&self, telegram_chat: i64) -> Option<String> {
        self.orca_pending
            .lock()
            .expect("orca_pending lock")
            .get(&telegram_chat)
            .cloned()
    }

    pub fn set_orca_pending(&self, telegram_chat: i64, nonce: Option<&str>) -> Result<(), String> {
        let mut pending = self.orca_pending.lock().expect("orca_pending lock");
        match nonce {
            Some(n) => pending.insert(telegram_chat, n.to_string()),
            None => pending.remove(&telegram_chat),
        };
        save_map(&self.dir, "orca-pending.json", &pending)
    }

    /// Atomically claim the single press of button message `(chat_id, message_id)`.
    /// False if it was already claimed. Persisted (bounded to the newest `MAX_PRESSED`).
    pub fn claim_orca_press(&self, chat_id: i64, message_id: i32) -> Result<bool, String> {
        let mut pressed = self.orca_pressed.lock().expect("orca_pressed lock");
        if pressed.contains(&(chat_id, message_id)) {
            return Ok(false);
        }
        let mut next = pressed.clone();
        next.push((chat_id, message_id));
        if next.len() > MAX_PRESSED {
            next.drain(..next.len() - MAX_PRESSED);
        }
        let text: String = next.iter().map(|(c, m)| format!("{c} {m}\n")).collect();
        write_atomic(&self.dir.join("orca-pressed"), text.as_bytes())
            .map_err(|err| format!("writing orca-pressed: {err}"))?;
        *pressed = next;
        Ok(true)
    }

    /// Remember an Orca choice-button message whose keyboard must be removed at expiry.
    /// Bounded to the newest `MAX_EXPIRING` records.
    pub fn add_orca_expiry(&self, rec: OrcaExpiry) -> Result<(), String> {
        let mut list = self.orca_expiring.lock().expect("orca_expiring lock");
        let mut next = list.clone();
        next.push(rec);
        if next.len() > MAX_EXPIRING {
            next.drain(..next.len() - MAX_EXPIRING);
        }
        self.save_orca_expiring(&next)?;
        *list = next;
        Ok(())
    }

    /// Remove and return every remembered button message due at `now`.
    pub fn take_due_orca_expiring(&self, now: u64) -> Vec<OrcaExpiry> {
        let mut list = self.orca_expiring.lock().expect("orca_expiring lock");
        if !list.iter().any(|r| now >= r.expires_at) {
            return Vec::new();
        }
        let (due, keep): (Vec<_>, Vec<_>) = list.iter().cloned().partition(|r| now >= r.expires_at);
        if let Err(err) = self.save_orca_expiring(&keep) {
            log::error!("saving orca-expiring.json: {err}");
        }
        *list = keep;
        due
    }

    fn save_orca_expiring(&self, list: &[OrcaExpiry]) -> Result<(), String> {
        let json = serde_json::to_string(list).map_err(|err| err.to_string())?;
        write_atomic(&self.dir.join("orca-expiring.json"), json.as_bytes())
            .map_err(|err| format!("writing orca-expiring.json: {err}"))
    }

    /// True when a persisted `update_id` high-water mark is loaded, so duplicates are detectable.
    pub fn orca_dedupe_known(&self) -> bool {
        self.orca_last_update
            .lock()
            .expect("orca_last_update lock")
            .is_some()
    }

    /// True if a message dated `date` (unix secs) predates this daemon run.
    pub fn predates_start(&self, date: u64) -> bool {
        date < self.started_at
    }

    /// Records `update_id` as handled; false if it (or a later one) was already handled.
    pub fn claim_orca_update(&self, update_id: i64) -> Result<bool, String> {
        let mut last = self.orca_last_update.lock().expect("orca_last_update lock");
        if last.is_some_and(|seen| update_id <= seen) {
            return Ok(false);
        }
        write_atomic(
            &self.dir.join("orca-last-update"),
            update_id.to_string().as_bytes(),
        )
        .map_err(|err| format!("writing orca-last-update: {err}"))?;
        *last = Some(update_id);
        Ok(true)
    }

    /// Record whether `chat_id` is a guest chat (the bot cannot send to it).
    pub fn set_guest_chat(&self, chat_id: i64, guest: bool) {
        let mut chats = self.guest_chats.lock().expect("guest_chats lock");
        if guest {
            chats.insert(chat_id);
        } else {
            chats.remove(&chat_id);
        }
    }

    pub fn is_guest_chat(&self, chat_id: i64) -> bool {
        self.guest_chats
            .lock()
            .expect("guest_chats lock")
            .contains(&chat_id)
    }

    /// Ok(true) the first time `guest_query_id` is seen (caller should answerGuestQuery);
    /// Ok(false) if already answered. Persisted (newest `MAX_GUEST_QUERIES` kept) so a
    /// restart cannot allow a re-answer. Fails closed: if it cannot be saved, nothing is
    /// consumed and the caller must not answer.
    pub fn consume_guest_query(&self, guest_query_id: &str) -> Result<bool, String> {
        if guest_query_id.is_empty() || guest_query_id.chars().any(|c| !c.is_ascii_graphic()) {
            return Err("invalid guest query id".into());
        }
        let mut seen = self
            .consumed_guest_queries
            .lock()
            .expect("consumed_guest_queries lock");
        if seen.iter().any(|q| q == guest_query_id) {
            return Ok(false);
        }
        let mut next = seen.clone();
        next.push(guest_query_id.to_string());
        if next.len() > MAX_GUEST_QUERIES {
            next.drain(..next.len() - MAX_GUEST_QUERIES);
        }
        let text: String = next.iter().map(|q| format!("{q}\n")).collect();
        write_atomic(&self.dir.join("guest-answered"), text.as_bytes())
            .map_err(|err| format!("writing guest-answered: {err}"))?;
        *seen = next;
        Ok(true)
    }

    fn save_ask(&self, ask: &AskRecord) {
        let dir = asks_dir(&self.dir);
        let result = (|| {
            use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
            if !valid_ask_id(&ask.id) {
                return Err(std::io::Error::other("invalid ask id"));
            }
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(&dir)?;
            let json = serde_json::to_vec(ask).map_err(std::io::Error::other)?;
            let path = dir.join(format!("{}.json", ask.id));
            let tmp = path.with_extension("tmp");
            let mut file = fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?;
            std::io::Write::write_all(&mut file, &json)?;
            file.sync_all()?;
            fs::rename(&tmp, &path)
        })();
        if let Err(err) = result {
            log::error!("could not persist ask {}: {err}", ask.id);
        }
    }

    pub fn register_ask(&self, ask: AskRecord) {
        self.save_ask(&ask);
        self.asks
            .lock()
            .expect("asks lock")
            .insert(ask.id.clone(), ask);
    }

    /// Record where the ask's DM landed (the ask is registered before the send so an early
    /// press finds it).
    pub fn set_ask_message(&self, ask_id: &str, message_id: Option<i32>, inline: Option<String>) {
        let mut asks = self.asks.lock().expect("asks lock");
        if let Some(ask) = asks.get_mut(ask_id) {
            ask.message_id = message_id;
            ask.inline_message_id = inline;
            let saved = ask.clone();
            self.save_ask(&saved);
        }
    }

    /// Forget an ask whose DM could not be sent.
    pub fn discard_ask(&self, ask_id: &str) {
        if self
            .asks
            .lock()
            .expect("asks lock")
            .remove(ask_id)
            .is_some()
        {
            let _ = fs::remove_file(asks_dir(&self.dir).join(format!("{ask_id}.json")));
        }
    }

    /// Settle a pending ask (first caller wins). `Ok(key_or_text)` answers it (a choice key of
    /// `cancel` makes it `cancelled`); `Err` expires it. Returns the settled record, or `None`
    /// if unknown or already settled.
    pub fn complete_ask(&self, ask_id: &str, result: Result<String, String>) -> Option<AskRecord> {
        let mut asks = self.asks.lock().expect("asks lock");
        let ask = asks.get_mut(ask_id)?;
        if ask.status != AskStatus::Pending {
            return None;
        }
        match result {
            Ok(answer) => {
                ask.status = if !ask.choice_ids.is_empty() && answer == "cancel" {
                    AskStatus::Cancelled
                } else {
                    AskStatus::Answered
                };
                ask.result = Some(answer);
            }
            Err(_) => ask.status = AskStatus::Expired,
        }
        ask.settled_at = Some(unix_now());
        ask.wake_pending = ask.wake_bot.is_some();
        let settled = ask.clone();
        self.save_ask(&settled);
        self.asks_cv.notify_all();
        Some(settled)
    }

    /// Expire every pending ask past its deadline and delete settled asks past retention.
    pub fn expire_due(&self, now: u64) -> Vec<AskRecord> {
        let due: Vec<String> = {
            let asks = self.asks.lock().expect("asks lock");
            asks.values()
                .filter(|a| a.status == AskStatus::Pending && now >= a.expires_at)
                .map(|a| a.id.clone())
                .collect()
        };
        let expired = due
            .iter()
            .filter_map(|id| self.complete_ask(id, Err("ask timed out".into())))
            .collect();
        let mut asks = self.asks.lock().expect("asks lock");
        let old: Vec<String> = asks
            .values()
            .filter(|a| ask_retention_over(a, now))
            .map(|a| a.id.clone())
            .collect();
        for id in old {
            asks.remove(&id);
            let _ = fs::remove_file(asks_dir(&self.dir).join(format!("{id}.json")));
        }
        expired
    }

    /// Claim the wake for `ask_id`: false if one is in flight or still backing off.
    pub fn claim_wake(&self, ask_id: &str) -> bool {
        // Lock order is asks then wakes everywhere (see `clear_wake`).
        let asks = self.asks.lock().expect("asks lock");
        let mut wakes = self.wakes.lock().expect("wakes lock");
        // A sweeper snapshot can predate the delivery: never re-wake a delivered ask.
        if asks.get(ask_id).is_some_and(|a| !a.wake_pending) {
            return false;
        }
        let now = Instant::now();
        match wakes.get(ask_id) {
            Some((_, not_before)) if *not_before > now => false,
            entry => {
                let attempts = entry.map_or(0, |(n, _)| *n);
                // In flight until `wake_failed` or `clear_wake` says otherwise.
                wakes.insert(
                    ask_id.to_string(),
                    (attempts, now + Duration::from_secs(3600)),
                );
                true
            }
        }
    }

    /// A wake attempt failed: retry after an exponential backoff (5s, 10s, ... capped at 5min).
    pub fn wake_failed(&self, ask_id: &str) {
        let mut wakes = self.wakes.lock().expect("wakes lock");
        let attempts = wakes.get(ask_id).map_or(0, |(n, _)| *n) + 1;
        let delay = (5u64 << attempts.min(6)).min(300);
        wakes.insert(
            ask_id.to_string(),
            (attempts, Instant::now() + Duration::from_secs(delay)),
        );
    }

    /// Mark the wake handoff for `ask_id` as delivered.
    pub fn clear_wake(&self, ask_id: &str) {
        // Flag and claim change together under the asks lock (asks then wakes).
        let mut asks = self.asks.lock().expect("asks lock");
        if let Some(ask) = asks.get_mut(ask_id) {
            ask.wake_pending = false;
            let saved = ask.clone();
            self.save_ask(&saved);
        }
        self.wakes.lock().expect("wakes lock").remove(ask_id);
    }

    /// Settled asks whose wake handoff was never delivered (e.g. daemon died first).
    pub fn unwoken_asks(&self) -> Vec<AskRecord> {
        self.asks
            .lock()
            .expect("asks lock")
            .values()
            .filter(|a| a.wake_pending && a.status != AskStatus::Pending)
            .cloned()
            .collect()
    }

    /// The ask in any status.
    pub fn ask(&self, ask_id: &str) -> Option<AskRecord> {
        self.asks.lock().expect("asks lock").get(ask_id).cloned()
    }

    /// The ask only while it is still pending.
    pub fn pending_ask(&self, ask_id: &str) -> Option<AskRecord> {
        self.ask(ask_id).filter(|a| a.status == AskStatus::Pending)
    }

    pub fn ask_id_for_message(&self, message_id: i32) -> Option<String> {
        self.asks
            .lock()
            .expect("asks lock")
            .values()
            .find(|a| a.status == AskStatus::Pending && a.message_id == Some(message_id))
            .map(|a| a.id.clone())
    }

    /// Block until the ask settles or `timeout` passes; returns the ask as last seen
    /// (`None` if unknown).
    pub fn wait_settled(&self, ask_id: &str, timeout: Duration) -> Option<AskRecord> {
        // Clamp so absurd waits cannot overflow `Instant`.
        let timeout = timeout.min(Duration::from_secs(10 * 365 * 86400));
        let deadline = Instant::now() + timeout;
        let mut asks = self.asks.lock().expect("asks lock");
        loop {
            let ask = asks.get(ask_id)?;
            let now = Instant::now();
            if ask.status != AskStatus::Pending || now >= deadline {
                return Some(ask.clone());
            }
            asks = self
                .asks_cv
                .wait_timeout(asks, deadline - now)
                .expect("asks wait")
                .0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::thread;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("time")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("agent-telegram-bot-state-{nanos}"));
        fs::create_dir_all(&dir).expect("create temp state dir");
        dir
    }

    fn sample_ask(id: &str, message_id: i32) -> AskRecord {
        AskRecord {
            id: id.into(),
            role: "agent".into(),
            chat_id: 1,
            message_id: Some(message_id),
            inline_message_id: None,
            choice_ids: vec![],
            choice_labels: vec![],
            body: "q".into(),
            is_async: false,
            wake_bot: None,
            wake_chat: None,
            wake_pending: false,
            created: 0,
            expires_at: unix_now() + 600,
            status: AskStatus::Pending,
            result: None,
            settled_at: None,
        }
    }

    #[test]
    fn offset_persists() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert_eq!(state.offset(), None);
        state.set_offset(42).unwrap();
        assert_eq!(state.offset(), Some(42));

        let reloaded = Shared::load(&dir).unwrap();
        assert_eq!(reloaded.offset(), Some(42));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_complete_and_wait() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.register_ask(sample_ask("abc", 10));
        assert_eq!(state.ask_id_for_message(10).as_deref(), Some("abc"));

        assert!(state.complete_ask("abc", Ok("yes".into())).is_some());
        assert!(
            state.complete_ask("abc", Ok("no".into())).is_none(),
            "first wins"
        );
        let done = state.wait_settled("abc", Duration::from_secs(1)).unwrap();
        assert_eq!(done.status, AskStatus::Answered);
        assert_eq!(done.result.as_deref(), Some("yes"));
        assert!(state.ask_id_for_message(10).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orca_state_persists() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(state.orca_chat(5).is_none());
        assert!(!state.orca_dedupe_known());
        state.set_orca_chat(5, Some("chat-a")).unwrap();
        state.set_orca_pending(6, Some("nonce6")).unwrap();
        assert!(state.claim_orca_update(10).unwrap());
        assert!(!state.claim_orca_update(10).unwrap());
        assert!(!state.claim_orca_update(9).unwrap());
        let reloaded = Shared::load(&dir).unwrap();
        assert_eq!(reloaded.orca_chat(5).as_deref(), Some("chat-a"));
        assert_eq!(reloaded.orca_pending(6).as_deref(), Some("nonce6"));
        assert!(reloaded.orca_dedupe_known());
        assert!(!reloaded.claim_orca_update(10).unwrap());
        assert!(reloaded.claim_orca_press(5, 7).unwrap());
        assert!(!reloaded.claim_orca_press(5, 7).unwrap());
        assert!(!Shared::load(&dir).unwrap().claim_orca_press(5, 7).unwrap());
        assert!(reloaded.claim_orca_update(11).unwrap());
        reloaded.set_orca_chat(5, None).unwrap();
        reloaded.set_orca_pending(6, None).unwrap();
        let again = Shared::load(&dir).unwrap();
        assert!(again.orca_chat(5).is_none() && again.orca_pending(6).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    fn corrupt_files(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .filter(|n| n.contains(".corrupt-"))
            .collect()
    }

    #[test]
    fn corrupt_orca_chats_is_moved_aside_without_overwriting_evidence() {
        let dir = temp_dir();
        fs::write(dir.join("orca-chats.json"), "{\"5\": \"chat-a\"").unwrap();
        let state = Shared::load(&dir).unwrap();
        assert!(state.orca_chat(5).is_none());
        assert!(!dir.join("orca-chats.json").exists());
        assert_eq!(corrupt_files(&dir).len(), 1);
        state.set_orca_chat(5, Some("chat-b")).unwrap();
        assert_eq!(
            Shared::load(&dir).unwrap().orca_chat(5).as_deref(),
            Some("chat-b")
        );
        // A second corruption keeps both pieces of evidence.
        fs::write(dir.join("orca-chats.json"), "garbage").unwrap();
        Shared::load(&dir).unwrap();
        assert_eq!(corrupt_files(&dir).len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn unreadable_orca_chats_fails_loudly() {
        let dir = temp_dir();
        // A directory in place of the file: read fails with a non-NotFound, non-parse error.
        fs::create_dir(dir.join("orca-chats.json")).unwrap();
        let err = Shared::load(&dir).err().expect("load must fail");
        assert!(err.contains("orca-chats.json"), "{err}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orca_writes_leave_no_temp_files() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.set_orca_chat(1, Some("a")).unwrap();
        state.set_orca_pending(1, Some("n")).unwrap();
        state.set_offset(4).unwrap();
        assert!(state.claim_orca_update(3).unwrap());
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        assert!(names.iter().all(|n| !n.ends_with(".tmp")), "{names:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orca_chat_kept_in_memory_when_save_fails() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        fs::remove_dir_all(&dir).unwrap();
        assert!(state.set_orca_chat(1, Some("a")).is_err());
        assert_eq!(state.orca_chat(1).as_deref(), Some("a"));
    }

    #[test]
    fn predates_start_compares_message_date() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(state.predates_start(0));
        assert!(!state.predates_start(u64::MAX));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orca_pressed_is_bounded_keeping_newest() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        for m in 0..(MAX_PRESSED as i32 + 5) {
            assert!(state.claim_orca_press(1, m).unwrap());
        }
        let reloaded = Shared::load(&dir).unwrap();
        assert!(!reloaded
            .claim_orca_press(1, MAX_PRESSED as i32 + 4)
            .unwrap());
        assert!(reloaded.claim_orca_press(1, 0).unwrap(), "oldest evicted");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wait_times_out() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.register_ask(sample_ask("slow", 11));
        let ask = state
            .wait_settled("slow", Duration::from_millis(20))
            .unwrap();
        assert_eq!(ask.status, AskStatus::Pending);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn guest_chat_tracking() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(!state.is_guest_chat(5));
        state.set_guest_chat(5, true);
        assert!(state.is_guest_chat(5));
        state.set_guest_chat(5, false);
        assert!(!state.is_guest_chat(5));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn consume_guest_query_once() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(state.consume_guest_query("gq1").unwrap());
        assert!(!state.consume_guest_query("gq1").unwrap());
        assert!(state.consume_guest_query("bad id").is_err());
        let reloaded = Shared::load(&dir).unwrap();
        assert!(
            !reloaded.consume_guest_query("gq1").unwrap(),
            "survives restart"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn register_inline_ask() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut ask = sample_ask("inl", 0);
        ask.message_id = None;
        ask.inline_message_id = Some("inline-1".into());
        ask.choice_ids = vec!["confirm".into()];
        ask.choice_labels = vec!["Confirm".into()];
        state.register_ask(ask);
        assert!(state.pending_ask("inl").is_some());
        assert!(state.complete_ask("inl", Ok("confirm".into())).is_some());
        assert!(state.pending_ask("inl").is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn asks_persist_across_reload() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.register_ask(sample_ask("keep", 1));
        state.register_ask(sample_ask("done", 2));
        state.complete_ask("done", Ok("yes".into()));
        let reloaded = Shared::load(&dir).unwrap();
        assert_eq!(reloaded.ask("keep").unwrap().status, AskStatus::Pending);
        assert_eq!(reloaded.ask_id_for_message(1).as_deref(), Some("keep"));
        let done = reloaded.ask("done").unwrap();
        assert_eq!(done.status, AskStatus::Answered);
        assert_eq!(done.result.as_deref(), Some("yes"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancel_key_maps_to_cancelled_only_for_choices() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut choice = sample_ask("c", 1);
        choice.choice_ids = vec!["cancel".into()];
        state.register_ask(choice);
        state.register_ask(sample_ask("t", 2));
        state.complete_ask("c", Ok("cancel".into()));
        state.complete_ask("t", Ok("cancel".into()));
        assert_eq!(state.ask("c").unwrap().status, AskStatus::Cancelled);
        assert_eq!(state.ask("t").unwrap().status, AskStatus::Answered);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn expire_due_expires_then_deletes_after_retention() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut ask = sample_ask("old", 1);
        ask.expires_at = 100;
        state.register_ask(ask);
        state.register_ask(sample_ask("live", 2));
        let expired = state.expire_due(101);
        assert_eq!(expired.len(), 1);
        assert_eq!(state.ask("old").unwrap().status, AskStatus::Expired);
        assert_eq!(state.ask("live").unwrap().status, AskStatus::Pending);
        assert!(state.complete_ask("old", Ok("late".into())).is_none());
        let settled = state.ask("old").unwrap().settled_at.unwrap();
        state.expire_due(settled + ASK_RETENTION_SECS);
        assert!(state.ask("old").is_none());
        assert!(!dir.join("asks/old.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn bad_ask_files_are_moved_aside_and_never_deleted_via_their_id() {
        let dir = temp_dir();
        let victim = dir.join("victim");
        fs::write(&victim, "keep").unwrap();
        fs::create_dir_all(dir.join("asks")).unwrap();
        fs::write(dir.join("asks/bad.json"), "{nope").unwrap();
        let mut evil = sample_ask("../victim", 1);
        evil.status = AskStatus::Expired;
        evil.settled_at = Some(0);
        fs::write(
            dir.join("asks/aaaaaaaa.json"),
            serde_json::to_vec(&evil).unwrap(),
        )
        .unwrap();
        let state = Shared::load(&dir).unwrap();
        assert!(state.ask("bad").is_none() && state.ask("../victim").is_none());
        assert!(victim.exists());
        assert!(!dir.join("asks/bad.json").exists());
        assert!(!dir.join("asks/aaaaaaaa.json").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.register_ask(sample_ask("0a1b2c3d", 1));
        let mode = |p: PathBuf| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(dir.join("asks")), 0o700);
        assert_eq!(mode(dir.join("asks/0a1b2c3d.json")), 0o600);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn huge_wait_does_not_overflow() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut ask = sample_ask("0a1b2c3d", 1);
        ask.status = AskStatus::Answered;
        state.register_ask(ask);
        assert!(state
            .wait_settled("0a1b2c3d", Duration::from_secs(u64::MAX))
            .is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn delivered_wake_cannot_be_reclaimed_from_stale_snapshot() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut ask = sample_ask("0a1b2c3d", 1);
        ask.wake_bot = Some("Pax".into());
        state.register_ask(ask);
        state.complete_ask("0a1b2c3d", Ok("yes".into()));
        let stale = state.unwoken_asks();
        assert_eq!(stale.len(), 1);
        assert!(state.claim_wake("0a1b2c3d"));
        state.clear_wake("0a1b2c3d");
        // The sweeper acts on its pre-delivery snapshot: must not send a second handoff.
        assert!(!state.claim_wake(&stale[0].id));
        assert!(state.unwoken_asks().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn concurrent_claim_and_clear_do_not_deadlock() {
        let dir = temp_dir();
        let state = Arc::new(Shared::load(&dir).unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        for t in 0..4 {
            let state = Arc::clone(&state);
            let tx = tx.clone();
            thread::spawn(move || {
                for i in 0..300 {
                    let id = format!("{:08x}", i % 5);
                    if t % 2 == 0 {
                        state.claim_wake(&id);
                    } else {
                        state.clear_wake(&id);
                    }
                }
                tx.send(()).unwrap();
            });
        }
        for _ in 0..4 {
            rx.recv_timeout(Duration::from_secs(20))
                .expect("claim_wake/clear_wake deadlocked");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wake_claim_blocks_duplicates_and_backs_off() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(state.claim_wake("0a1b2c3d"));
        assert!(!state.claim_wake("0a1b2c3d"), "in flight");
        state.wake_failed("0a1b2c3d");
        assert!(!state.claim_wake("0a1b2c3d"), "backing off");
        state.clear_wake("0a1b2c3d");
        assert!(state.claim_wake("0a1b2c3d"));
        let _ = fs::remove_dir_all(&dir);
    }
}
