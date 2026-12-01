use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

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
    /// Highest update_id already handed to the Orca route (persisted).
    orca_last_update: Mutex<Option<i64>>,
    /// message_id → ask id
    by_message: Mutex<HashMap<i32, String>>,
    /// inline_message_id → ask id
    by_inline: Mutex<HashMap<String, String>>,
    pending: Mutex<HashMap<String, PendingAsk>>,
    waiters: Mutex<HashMap<String, Arc<AskWaiter>>>,
    /// Guest query ids already answered (answerGuestQuery is one-shot).
    consumed_guest_queries: Mutex<HashSet<String>>,
}

/// Write via a temp file in the same dir, fsync, then rename, so readers never see a torn file.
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

/// Load the Telegram→Orca chat map. A corrupt file is moved aside and the map starts empty.
fn load_orca_chats(dir: &Path) -> HashMap<i64, String> {
    let path = dir.join("orca-chats.json");
    let Ok(text) = fs::read_to_string(&path) else {
        return HashMap::new();
    };
    match serde_json::from_str(&text) {
        Ok(map) => map,
        Err(err) => {
            log::warn!("orca-chats.json is corrupt ({err}); moving it to orca-chats.json.corrupt");
            if let Err(err) = fs::rename(&path, dir.join("orca-chats.json.corrupt")) {
                log::warn!("could not move corrupt orca-chats.json: {err}");
            }
            HashMap::new()
        }
    }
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
        let orca_chats = load_orca_chats(dir);
        let orca_last_update = fs::read_to_string(dir.join("orca-last-update"))
            .ok()
            .and_then(|text| text.trim().parse::<i64>().ok());
        Ok(Arc::new(Self {
            dir: dir.to_path_buf(),
            offset: Mutex::new(offset),
            orca_chats: Mutex::new(orca_chats),
            orca_last_update: Mutex::new(orca_last_update),
            by_message: Mutex::new(HashMap::new()),
            by_inline: Mutex::new(HashMap::new()),
            pending: Mutex::new(HashMap::new()),
            waiters: Mutex::new(HashMap::new()),
            consumed_guest_queries: Mutex::new(HashSet::new()),
        }))
    }

    pub fn offset(&self) -> Option<i64> {
        *self.offset.lock().expect("offset lock")
    }

    pub fn set_offset(&self, offset: i64) -> Result<(), String> {
        *self.offset.lock().expect("offset lock") = Some(offset);
        fs::write(self.dir.join("offset"), offset.to_string())
            .map_err(|err| format!("writing offset: {err}"))
    }

    pub fn orca_chat(&self, telegram_chat: i64) -> Option<String> {
        self.orca_chats
            .lock()
            .expect("orca_chats lock")
            .get(&telegram_chat)
            .cloned()
    }

    pub fn set_orca_chat(&self, telegram_chat: i64, orca_chat: &str) -> Result<(), String> {
        let mut chats = self.orca_chats.lock().expect("orca_chats lock");
        chats.insert(telegram_chat, orca_chat.to_string());
        let json = serde_json::to_string(&*chats).map_err(|err| err.to_string())?;
        write_atomic(&self.dir.join("orca-chats.json"), json.as_bytes())
            .map_err(|err| format!("writing orca-chats.json: {err}"))
    }

    /// Orca chats linked to Telegram chats other than `telegram_chat`.
    pub fn orca_chats_except(&self, telegram_chat: i64) -> Vec<String> {
        self.orca_chats
            .lock()
            .expect("orca_chats lock")
            .iter()
            .filter(|(chat, _)| **chat != telegram_chat)
            .map(|(_, orca)| orca.clone())
            .collect()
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

    /// Returns true the first time `guest_query_id` is seen (caller should answerGuestQuery).
    pub fn consume_guest_query(&self, guest_query_id: &str) -> bool {
        self.consumed_guest_queries
            .lock()
            .expect("consumed_guest_queries lock")
            .insert(guest_query_id.to_string())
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
        state.set_orca_chat(5, "chat-a").unwrap();
        assert!(state.claim_orca_update(10).unwrap());
        assert!(!state.claim_orca_update(10).unwrap());
        assert!(!state.claim_orca_update(9).unwrap());
        let reloaded = Shared::load(&dir).unwrap();
        assert_eq!(reloaded.orca_chat(5).as_deref(), Some("chat-a"));
        assert!(!reloaded.claim_orca_update(10).unwrap());
        assert!(reloaded.claim_orca_update(11).unwrap());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn corrupt_orca_chats_is_moved_aside() {
        let dir = temp_dir();
        fs::write(dir.join("orca-chats.json"), "{\"5\": \"chat-a\"").unwrap();
        let state = Shared::load(&dir).unwrap();
        assert!(state.orca_chat(5).is_none());
        assert!(dir.join("orca-chats.json.corrupt").exists());
        assert!(!dir.join("orca-chats.json").exists());
        state.set_orca_chat(5, "chat-b").unwrap();
        assert_eq!(
            Shared::load(&dir).unwrap().orca_chat(5).as_deref(),
            Some("chat-b")
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn orca_writes_leave_no_temp_files() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        state.set_orca_chat(1, "a").unwrap();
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
        assert!(state.set_orca_chat(1, "a").is_err());
        assert_eq!(state.orca_chat(1).as_deref(), Some("a"));
        assert_eq!(state.orca_chats_except(2), vec!["a".to_string()]);
        assert!(state.orca_chats_except(1).is_empty());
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
    fn consume_guest_query_once() {
        let dir = temp_dir();
        let state = Shared::load(&dir).unwrap();
        assert!(state.consume_guest_query("gq1"));
        assert!(!state.consume_guest_query("gq1"));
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
