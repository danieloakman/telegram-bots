use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::ipc::AskChoice;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PendingAsk {
    pub id: String,
    pub role: String,
    pub chat_id: i64,
    /// Chat message id when sent via sendMessage; absent for guest/inline asks.
    pub message_id: Option<i32>,
    /// Inline message id when sent via answerGuestQuery.
    pub inline_message_id: Option<String>,
    /// Non-empty ⇒ only callback choices complete this ask.
    pub choice_ids: Vec<String>,
    /// Labels parallel to `choice_ids` (for settle text).
    #[serde(default)]
    pub choice_labels: Vec<String>,
    pub created: String,
}

impl PendingAsk {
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

pub struct AskWaiter {
    answer: Mutex<Option<Result<String, String>>>,
    cv: Condvar,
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
    /// message_id → ask id
    by_message: Mutex<HashMap<i32, String>>,
    /// inline_message_id → ask id
    by_inline: Mutex<HashMap<String, String>>,
    pending: Mutex<HashMap<String, PendingAsk>>,
    waiters: Mutex<HashMap<String, Arc<AskWaiter>>>,
    /// Guest query ids already answered (answerGuestQuery is one-shot); oldest first, persisted.
    consumed_guest_queries: Mutex<Vec<String>>,
    /// Chat ids seen as guest chats (bot not a member); cleared by a normal message there.
    guest_chats: Mutex<HashSet<i64>>,
}

/// Write via a temp file in the same dir, fsync, then rename, so readers never see a torn file.
const MAX_PRESSED: usize = 1000;
const MAX_GUEST_QUERIES: usize = 1000;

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
            by_message: Mutex::new(HashMap::new()),
            by_inline: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            waiters: Mutex::new(HashMap::new()),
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

    pub fn register_ask(&self, ask: PendingAsk) -> Arc<AskWaiter> {
        let waiter = Arc::new(AskWaiter {
            answer: Mutex::new(None),
            cv: Condvar::new(),
        });
        if let Some(message_id) = ask.message_id {
            self.by_message
                .lock()
                .expect("by_message lock")
                .insert(message_id, ask.id.clone());
        }
        if let Some(inline_id) = &ask.inline_message_id {
            self.by_inline
                .lock()
                .expect("by_inline lock")
                .insert(inline_id.clone(), ask.id.clone());
        }
        self.waiters
            .lock()
            .expect("waiters lock")
            .insert(ask.id.clone(), Arc::clone(&waiter));
        self.pending
            .lock()
            .expect("pending lock")
            .insert(ask.id.clone(), ask);
        waiter
    }

    pub fn complete_ask(&self, ask_id: &str, result: Result<String, String>) -> bool {
        let Some(waiter) = self.waiters.lock().expect("waiters lock").remove(ask_id) else {
            return false;
        };
        if let Some(ask) = self.pending.lock().expect("pending lock").remove(ask_id) {
            if let Some(message_id) = ask.message_id {
                self.by_message
                    .lock()
                    .expect("by_message lock")
                    .remove(&message_id);
            }
            if let Some(inline_id) = &ask.inline_message_id {
                self.by_inline
                    .lock()
                    .expect("by_inline lock")
                    .remove(inline_id);
            }
        }
        *waiter.answer.lock().expect("answer lock") = Some(result);
        waiter.cv.notify_all();
        true
    }

    pub fn pending_ask(&self, ask_id: &str) -> Option<PendingAsk> {
        self.pending
            .lock()
            .expect("pending lock")
            .get(ask_id)
            .cloned()
    }

    pub fn ask_id_for_message(&self, message_id: i32) -> Option<String> {
        self.by_message
            .lock()
            .expect("by_message lock")
            .get(&message_id)
            .cloned()
    }

    pub fn latest_ask_id(&self) -> Option<String> {
        self.pending
            .lock()
            .expect("pending lock")
            .values()
            .filter(|ask| ask.choice_ids.is_empty())
            .max_by_key(|ask| ask.message_id.unwrap_or(0))
            .map(|ask| ask.id.clone())
    }

    pub fn wait_for_answer(waiter: &AskWaiter, timeout: Duration) -> Result<String, String> {
        let deadline = Instant::now() + timeout;
        let mut guard = waiter.answer.lock().expect("answer lock");
        loop {
            if let Some(result) = guard.take() {
                return result;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err("ask timed out".into());
            }
            let (next, wait_result) = waiter.cv.wait_timeout(guard, deadline - now).expect("wait");
            guard = next;
            if wait_result.timed_out() {
                if let Some(result) = guard.take() {
                    return result;
                }
                return Err("ask timed out".into());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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

    fn sample_ask(id: &str, message_id: i32) -> PendingAsk {
        PendingAsk {
            id: id.into(),
            role: "agent".into(),
            chat_id: 1,
            message_id: Some(message_id),
            inline_message_id: None,
            choice_ids: vec![],
            choice_labels: vec![],
            created: "0".into(),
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
        let waiter = state.register_ask(sample_ask("abc", 10));
        assert_eq!(state.ask_id_for_message(10).as_deref(), Some("abc"));
        assert_eq!(state.latest_ask_id().as_deref(), Some("abc"));

        assert!(state.complete_ask("abc", Ok("yes".into())));
        let answer = Shared::wait_for_answer(&waiter, Duration::from_secs(1)).unwrap();
        assert_eq!(answer, "yes");
        assert!(state.ask_id_for_message(10).is_none());
        assert!(state.latest_ask_id().is_none());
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
        let waiter = state.register_ask(sample_ask("slow", 11));
        let err = Shared::wait_for_answer(&waiter, Duration::from_millis(20)).unwrap_err();
        assert!(err.contains("timed out"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_ask_prefers_highest_message_id() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let _ = state.register_ask(sample_ask("old", 1));
        let _ = state.register_ask(sample_ask("new", 99));
        assert_eq!(state.latest_ask_id().as_deref(), Some("new"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_ask_skips_choice_asks() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        let mut choice = sample_ask("choice", 50);
        choice.choice_ids = vec!["confirm".into()];
        let _ = state.register_ask(choice);
        let _ = state.register_ask(sample_ask("text", 10));
        assert_eq!(state.latest_ask_id().as_deref(), Some("text"));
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
        let ask = PendingAsk {
            id: "inl".into(),
            role: "agent".into(),
            chat_id: 1,
            message_id: None,
            inline_message_id: Some("inline-1".into()),
            choice_ids: vec!["confirm".into()],
            choice_labels: vec!["Confirm".into()],
            created: "0".into(),
        };
        let _ = state.register_ask(ask);
        assert!(state.pending_ask("inl").is_some());
        assert!(state.complete_ask("inl", Ok("confirm".into())));
        assert!(state.pending_ask("inl").is_none());
        let _ = fs::remove_dir_all(&dir);
    }
}
