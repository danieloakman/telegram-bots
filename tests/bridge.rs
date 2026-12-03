//! End-to-end bridge tests: the real daemon against a fake Telegram Bot API.
mod common;

use common::*;
use serde_json::Value;

fn text(call: &Value) -> &str {
    call["text"].as_str().unwrap_or("")
}

/// Post a button message through the control socket; returns its message id.
fn post_button(b: &Bridge, body: &str) -> i64 {
    let out = b.cli(&[
        "post",
        "--chat-id",
        &DM_CHAT.to_string(),
        "--button",
        "Undo=u:abc123",
        body,
    ]);
    out.trim().parse().expect("message id on stdout")
}

#[test]
fn allowed_dm_is_handed_off() {
    let b = Bridge::start();
    b.tg.dm(ALLOWED, "hello");
    let h = b.wait_handoffs(1);
    assert_eq!(h[0], "[telegram fam chat=42 user=42]\nhello\n");
}

#[test]
fn stranger_dm_is_ignored() {
    let b = Bridge::start();
    b.tg.dm(STRANGER, "let me in");
    b.tg.dm(ALLOWED, "real");
    let h = b.settled_handoffs();
    assert_eq!(h.len(), 1);
    assert!(h[0].contains("real"));
    assert!(b.tg.calls("sendMessage").is_empty());
}

#[test]
fn group_needs_mention_or_reply() {
    let b = Bridge::start();
    b.tg.say(GROUP_CHAT, ALLOWED, "just chatting");
    b.tg.say(GROUP_CHAT, STRANGER, "@BrownFamBot hi from a stranger");
    b.tg.say(GROUP_CHAT, ALLOWED, "@BrownFamBot what's up");
    let h = b.settled_handoffs();
    assert_eq!(h.len(), 1, "{h:?}");
    assert!(h[0].starts_with("[telegram fam chat=-100 user=42 group]"));
    assert!(h[0].contains("what's up") && !h[0].contains("@BrownFamBot"));
}

#[test]
fn group_reply_to_bot_is_handed_off() {
    let b = Bridge::start();
    b.cli(&["notify", &format!("--chat-id={GROUP_CHAT}"), "ping"]);
    let sent = b.tg.wait_calls("sendMessage", 1);
    assert_eq!(text(&sent[0]), "ping");
    let id = b.tg.last_message_id();
    b.tg.reply_to_bot(GROUP_CHAT, ALLOWED, "got it", id);
    let h = b.wait_handoffs(1);
    assert!(h[0].contains("group") && h[0].contains("got it"));
}

#[test]
fn guest_query_from_allowed_user_only() {
    let b = Bridge::start();
    b.tg.guest(555, STRANGER, "@BrownFamBot hi", "q-bad");
    b.tg.guest(555, ALLOWED, "@BrownFamBot hi", "q1");
    let h = b.settled_handoffs();
    assert_eq!(h.len(), 1, "{h:?}");
    assert!(h[0].starts_with("[telegram fam chat=555 user=42 guest guest_query_id=q1]"));
}

#[test]
fn guest_reply_is_answered_once_and_buttons_rejected() {
    let b = Bridge::start();
    b.cli(&["notify", "--guest-query-id", "q1", "first"]);
    assert_eq!(b.tg.calls("answerGuestQuery").len(), 1);
    let again = std::process::Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
        .args([
            "--instance",
            "fam",
            "notify",
            "--guest-query-id",
            "q1",
            "second",
        ])
        .env("TELEGRAM_BOTS_SOCKET", b.socket())
        .output()
        .unwrap();
    assert!(!again.status.success());
    assert_eq!(b.tg.calls("answerGuestQuery").len(), 1);
}

#[test]
fn notify_has_no_brownfam_prefix() {
    let b = Bridge::start();
    b.cli(&["notify", "Logged."]);
    let sent = b.tg.wait_calls("sendMessage", 1);
    assert_eq!(text(&sent[0]), "Logged.");
    assert!(!text(&sent[0]).contains("[BrownFam]"));
}

#[test]
fn button_press_settles_message_and_hands_off_once() {
    let b = Bridge::start();
    let id = post_button(&b, "Logged.");
    let msg = b.tg.bot_message(DM_CHAT, id);
    b.tg.press(DM_CHAT, id, ALLOWED, "u:abc123");
    let h = b.wait_handoffs(1);
    assert!(h[0].contains("action=button-pressed"));
    assert!(h[0].contains("id=u:abc123 label=Undo"));

    // Ask text edited and keyboard removed.
    let edits = b.tg.wait_calls("editMessageText", 1);
    assert_eq!(text(&edits[0]), "Chose: Undo");
    assert_eq!(
        edits[0]["reply_markup"]["inline_keyboard"],
        serde_json::json!([])
    );
    let answers = b.tg.wait_calls("answerCallbackQuery", 1);
    assert_eq!(answers[0]["text"], "Chose: Undo");

    // Double press from a client that still shows the keyboard: never reaches the bot.
    b.tg.press_with(msg.clone(), ALLOWED, "u:abc123");
    // Press on the now-settled message (keyboard gone server side).
    b.tg.press(DM_CHAT, id, ALLOWED, "u:abc123");
    assert_eq!(b.settled_handoffs().len(), 1);

    // Late presses get no reply text.
    let answers = b.tg.calls("answerCallbackQuery");
    assert_eq!(answers.len(), 3);
    for late in &answers[1..] {
        assert!(late.get("text").is_none_or(Value::is_null), "{late}");
    }
}

#[test]
fn button_press_by_stranger_is_refused() {
    let b = Bridge::start();
    let id = post_button(&b, "Logged.");
    b.tg.press(DM_CHAT, id, STRANGER, "u:abc123");
    let answers = b.tg.wait_calls("answerCallbackQuery", 1);
    assert_eq!(answers[0]["text"], "Not allowed.");
    assert!(b.settled_handoffs().is_empty());
    assert!(b.tg.calls("editMessageText").is_empty());
}

#[test]
fn group_button_press_is_single_use() {
    let b = Bridge::start();
    let out = b.cli(&[
        "post",
        &format!("--chat-id={GROUP_CHAT}"),
        "--button",
        "Yes=y",
        "Ok?",
    ]);
    let id: i64 = out.trim().parse().unwrap();
    let msg = b.tg.bot_message(GROUP_CHAT, id);
    b.tg.press_with(msg.clone(), ALLOWED, "y");
    b.tg.press_with(msg, ALLOWED, "y");
    let h = b.settled_handoffs();
    assert_eq!(h.len(), 1, "{h:?}");
    assert!(h[0].contains("group") && h[0].contains("action=button-pressed"));
}

#[test]
fn ask_with_choices_does_not_block_on_orca() {
    let b = Bridge::start();
    let out = b.cli(&[
        "ask", "--choice", "yes=Yes", "--choice", "no=No", "Ship it?",
    ]);
    assert!(out.trim().parse::<i64>().is_ok(), "{out}");
    let sent = b.tg.wait_calls("sendMessage", 1);
    assert_eq!(text(&sent[0]), "Ship it?");
    assert!(!sent[0]["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap()
        .is_empty());
}
