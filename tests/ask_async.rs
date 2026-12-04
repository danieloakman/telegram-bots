//! Async asks on a plain (non-Orca) instance: ask --async, answer, free-text replies,
//! persistence across restart, expiry, and wake-bot handoffs. Real daemon, fake Telegram API.
mod common;

use common::*;
use std::thread;
use std::time::Duration;

fn text_of(b: &Bridge, mid: i64) -> String {
    b.tg.bot_message(DM_CHAT, mid)["text"]
        .as_str()
        .unwrap_or("")
        .to_string()
}

fn has_buttons(b: &Bridge, mid: i64) -> bool {
    let markup = &b.tg.bot_message(DM_CHAT, mid)["reply_markup"];
    markup["inline_keyboard"]
        .as_array()
        .is_some_and(|rows| rows.iter().any(|r| !r.as_array().unwrap().is_empty()))
}

/// Ask with yes/cancel buttons; returns (ask id, message id).
fn ask_choices(b: &Bridge, extra: &[&str]) -> (String, i64) {
    let mut args = vec![
        "ask",
        "--async",
        "--choice",
        "yes=Yes",
        "--choice",
        "cancel=Cancel",
    ];
    args.extend_from_slice(extra);
    args.push("Ship it?");
    let id = b.cli(&args).trim().to_string();
    assert_eq!(id.len(), 8, "ask id on stdout: {id:?}");
    let n = b.tg.calls("sendMessage").len();
    b.tg.wait_calls("sendMessage", n.max(1));
    (id, b.tg.last_message_id())
}

fn press(b: &Bridge, mid: i64, from: i64, id: &str, key: &str) {
    b.tg.press(DM_CHAT, mid, from, &format!("a:{id}:{key}"));
}

fn wait_status(b: &Bridge, id: &str, want: &str) -> (i32, String) {
    let (code, out, _) = b.cli_code(&["answer", id, "--wait", "10"]);
    assert_eq!(
        out.lines().next().unwrap_or("").split(' ').next(),
        Some(want),
        "{out}"
    );
    (code, out.trim_end().to_string())
}

#[test]
fn async_choice_pending_then_answered() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    assert!(has_buttons(&b, mid));
    assert_eq!(
        b.cli_code(&["answer", &id]),
        (2, "pending\n".into(), String::new())
    );
    press(&b, mid, ALLOWED, &id, "yes");
    let (code, out) = wait_status(&b, &id, "answered");
    assert_eq!((code, out.as_str()), (0, "answered yes"));
    assert!(poll(|| (!has_buttons(&b, mid)).then_some(())).is_some());
    assert_eq!(text_of(&b, mid), "Chose: Yes");
    // Idempotent.
    assert_eq!(b.cli_code(&["answer", &id]).1, "answered yes\n");
}

#[test]
fn double_press_first_answer_wins() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    press(&b, mid, ALLOWED, &id, "yes");
    wait_status(&b, &id, "answered");
    press(&b, mid, ALLOWED, &id, "cancel");
    b.tg.wait_calls("answerCallbackQuery", 2);
    assert_eq!(b.cli_code(&["answer", &id]).1, "answered yes\n");
}

#[test]
fn cancel_key_is_cancelled_with_exit_3() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    press(&b, mid, ALLOWED, &id, "cancel");
    let (code, out) = wait_status(&b, &id, "cancelled");
    assert_eq!((code, out.as_str()), (3, "cancelled"));
}

#[test]
fn stranger_cannot_answer() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    press(&b, mid, STRANGER, &id, "yes");
    b.tg.wait_calls("answerCallbackQuery", 1);
    assert_eq!(b.cli_code(&["answer", &id]).0, 2);
    assert!(has_buttons(&b, mid));
}

#[test]
fn free_text_needs_explicit_reply() {
    let b = Bridge::start_agent();
    let id = b.cli(&["ask", "--async", "Which port?"]).trim().to_string();
    b.tg.wait_calls("sendMessage", 1);
    let mid = b.tg.last_message_id();
    assert_eq!(
        text_of(&b, mid),
        "Which port?\n\nReply to this message to answer."
    );
    // Bare messages do not answer an async ask.
    b.tg.dm(ALLOWED, "8080");
    b.tg.dm(ALLOWED, "sentinel");
    thread::sleep(Duration::from_millis(600));
    assert_eq!(b.cli_code(&["answer", &id]).0, 2);
    // A reply from a stranger does not either.
    b.tg.reply_to_bot(DM_CHAT, STRANGER, "nope", mid);
    thread::sleep(Duration::from_millis(400));
    assert_eq!(b.cli_code(&["answer", &id]).0, 2);
    b.tg.reply_to_bot(DM_CHAT, ALLOWED, "port 9090", mid);
    let (code, out) = wait_status(&b, &id, "answered");
    assert_eq!((code, out.as_str()), (0, "answered port 9090"));
    assert!(text_of(&b, mid).contains(&id));
}

#[test]
fn asks_survive_daemon_restart() {
    let mut b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    let (id2, mid2) = ask_choices(&b, &[]);
    press(&b, mid2, ALLOWED, &id2, "yes");
    wait_status(&b, &id2, "answered");
    b.restart();
    assert_eq!(b.cli_code(&["answer", &id]).0, 2);
    assert_eq!(b.cli_code(&["answer", &id2]).1, "answered yes\n");
    press(&b, mid, ALLOWED, &id, "yes");
    wait_status(&b, &id, "answered");
    b.restart();
    assert_eq!(b.cli_code(&["answer", &id]).1, "answered yes\n");
}

#[test]
fn expiry_marks_expired_and_removes_buttons() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &["--timeout", "1"]);
    let (code, out) = wait_status(&b, &id, "expired");
    assert_eq!((code, out.as_str()), (3, "expired"));
    assert!(poll(|| (!has_buttons(&b, mid)).then_some(())).is_some());
    assert!(text_of(&b, mid).contains("Expired"));
    // Late press changes nothing.
    press(&b, mid, ALLOWED, &id, "yes");
    b.tg.wait_calls("answerCallbackQuery", 1);
    assert_eq!(b.cli_code(&["answer", &id]).1, "expired\n");
}

#[test]
fn expiry_while_daemon_was_down() {
    let mut b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &["--timeout", "1"]);
    b.restart();
    thread::sleep(Duration::from_millis(1200));
    assert_eq!(b.cli_code(&["answer", &id]).1, "expired\n");
    assert!(poll(|| (!has_buttons(&b, mid)).then_some(())).is_some());
}

#[test]
fn answer_wait_times_out_pending_and_unknown_id_errors() {
    let b = Bridge::start_agent();
    let (id, _) = ask_choices(&b, &[]);
    let started = std::time::Instant::now();
    assert_eq!(b.cli_code(&["answer", &id, "--wait", "1"]).0, 2);
    assert!(started.elapsed() >= Duration::from_millis(900));
    let (code, _, err) = b.cli_code(&["answer", "deadbeef"]);
    assert_eq!(code, 1);
    assert!(err.contains("unknown ask"), "{err}");
}

#[test]
fn wake_bot_gets_plain_handoff_on_answer() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &["--wake-bot", "Pax"]);
    assert!(b.handoffs().is_empty());
    press(&b, mid, ALLOWED, &id, "yes");
    let h = b.wait_handoffs(1);
    assert_eq!(
        h[0],
        format!("[telegram agent ask={id} status=answered]\nyes\n")
    );
    let args = b.orca_args();
    assert_eq!(args.len(), 1);
    assert!(args[0].contains("--to bot:Pax"), "{args:?}");
    assert!(
        !args[0].contains("--chat"),
        "plain message, not pinned: {args:?}"
    );
}

#[test]
fn wake_chat_pins_handoff_to_chat() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &["--wake-bot", "Pax", "--wake-chat", "chat-1234"]);
    press(&b, mid, ALLOWED, &id, "yes");
    b.wait_handoffs(1);
    let args = b.orca_args();
    assert_eq!(args.len(), 1, "exactly one send: {args:?}");
    assert!(
        args[0].contains("--to bot:Pax --chat chat-1234"),
        "{args:?}"
    );
}

#[test]
fn wake_chat_validation() {
    let b = Bridge::start_agent();
    let (code, _, _) = b.cli_code(&["ask", "--async", "--wake-chat", "c1", "hi"]);
    assert_ne!(code, 0, "--wake-chat requires --wake-bot");
    let (code, _, err) = b.cli_code(&[
        "ask",
        "--async",
        "--wake-bot",
        "Pax",
        "--wake-chat",
        "a b",
        "hi",
    ]);
    assert_eq!(code, 1);
    assert!(err.contains("invalid --wake-chat"), "{err}");
}

#[test]
fn wake_bot_on_expiry_and_free_text() {
    let b = Bridge::start_agent();
    let (id, _) = ask_choices(&b, &["--wake-bot", "Pax", "--timeout", "1"]);
    let h = b.wait_handoffs(1);
    assert_eq!(h[0], format!("[telegram agent ask={id} status=expired]\n"));
    b.cli(&["ask", "--async", "--wake-bot", "Pax", "Name?"]);
    b.tg.wait_calls("sendMessage", 2);
    let mid = b.tg.last_message_id();
    b.tg.reply_to_bot(DM_CHAT, ALLOWED, "Bob", mid);
    let h = b.wait_handoffs(2);
    assert!(h[1].contains("status=answered]\nBob\n"), "{h:?}");
}

#[test]
fn no_wake_without_flag_and_bad_bot_name_rejected() {
    let b = Bridge::start_agent();
    let (id, mid) = ask_choices(&b, &[]);
    press(&b, mid, ALLOWED, &id, "yes");
    wait_status(&b, &id, "answered");
    assert!(b.handoffs().is_empty());
    let (code, _, err) = b.cli_code(&["ask", "--async", "--wake-bot", "a b", "hi"]);
    assert_eq!(code, 1);
    assert!(err.contains("invalid --wake-bot"), "{err}");
    let (code, _, _) = b.cli_code(&["ask", "--wake-bot", "Pax", "hi"]);
    assert_ne!(code, 0, "--wake-bot requires --async");
}

#[test]
fn blocking_ask_still_blocks_and_returns_key() {
    let b = Bridge::start_agent();
    thread::scope(|s| {
        let h = s.spawn(|| b.cli(&["ask", "--timeout", "30", "--choice", "yes=Yes", "Go?"]));
        b.tg.wait_calls("sendMessage", 1);
        let mid = b.tg.last_message_id();
        let data = b.tg.bot_message(DM_CHAT, mid)["reply_markup"]["inline_keyboard"][0][0]
            ["callback_data"]
            .as_str()
            .unwrap()
            .to_string();
        b.tg.press(DM_CHAT, mid, ALLOWED, &data);
        assert_eq!(h.join().unwrap(), "yes\n");
    });
}

#[test]
fn blocking_ask_timeout_fails_and_removes_buttons() {
    let b = Bridge::start_agent();
    let (code, _, err) = b.cli_code(&["ask", "--timeout", "1", "--choice", "yes=Yes", "Go?"]);
    assert_eq!(code, 1);
    assert!(err.contains("timed out"), "{err}");
    let mid = b.tg.last_message_id();
    assert!(poll(|| (!has_buttons(&b, mid)).then_some(())).is_some());
}

#[test]
fn async_rejected_on_orca_instance() {
    let b = Bridge::start();
    let err = b.cli_fail(&["ask", "--async", "--choice", "yes=Yes", "Go?"]);
    assert!(err.contains("not supported"), "{err}");
    assert!(b.tg.calls("sendMessage").is_empty());
}

#[test]
fn blocking_free_text_ask_answered_only_by_reply() {
    let b = Bridge::start_agent();
    thread::scope(|s| {
        let h = s.spawn(|| b.cli(&["ask", "--timeout", "30", "Which port?"]));
        b.tg.wait_calls("sendMessage", 1);
        let mid = b.tg.last_message_id();
        assert_eq!(
            text_of(&b, mid),
            "Which port?\n\nReply to this message to answer."
        );
        // Bare `/a x` is an ordinary unrelated message now.
        b.tg.dm(ALLOWED, "/a nope");
        b.tg.dm(ALLOWED, "/answer nope");
        thread::sleep(Duration::from_millis(600));
        assert!(!h.is_finished());
        b.tg.reply_to_bot(DM_CHAT, ALLOWED, "port 9090", mid);
        assert_eq!(h.join().unwrap().trim(), "port 9090");
    });
}
