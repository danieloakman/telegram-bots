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
    let h = b.settled_handoffs(Via::Dm);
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
    let h = b.settled_handoffs(Via::Group);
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
    let h = b.settled_handoffs(Via::Guest);
    assert_eq!(h.len(), 1, "{h:?}");
    assert!(h[0].starts_with("[telegram fam chat=555 user=42 guest guest_query_id=q1]"));
}

#[test]
fn guest_reply_is_answered_once_and_buttons_rejected() {
    let b = Bridge::start();
    b.cli(&["notify", "--guest-query-id", "q1", "first"]);
    assert_eq!(b.tg.calls("answerGuestQuery").len(), 1);
    let err = b.cli_fail(&["notify", "--guest-query-id", "q1", "second"]);
    assert!(err.contains("already answered"), "{err}");
    let err = b.cli_fail(&[
        "post",
        "--guest-query-id",
        "q2",
        "--button",
        "Undo=u:1",
        "hi",
    ]);
    assert!(err.contains("cannot have buttons"), "{err}");
    let err = b.cli_fail(&[
        "ask",
        "--guest-query-id",
        "q3",
        "--choice",
        "yes=Yes",
        "Ship it?",
    ]);
    assert!(err.contains("cannot have buttons"), "{err}");
    assert_eq!(b.tg.calls("answerGuestQuery").len(), 1);
}

#[test]
fn outgoing_messages_have_no_brownfam_prefix() {
    let b = Bridge::start();
    b.cli(&["notify", "Logged."]);
    b.cli(&["notify", &format!("--chat-id={GROUP_CHAT}"), "Group note."]);
    b.cli(&["ask", "--choice", "yes=Yes", "Ship it?"]);
    b.cli(&[
        "ask",
        &format!("--chat-id={GROUP_CHAT}"),
        "--choice",
        "yes=Yes",
        "Ship it?",
    ]);
    b.cli(&["post", "--button", "Undo=u:1", "Posted."]);
    let sent = b.tg.wait_calls("sendMessage", 5);
    assert_eq!(text(&sent[0]), "Logged.");
    assert_eq!(text(&sent[1]), "Group note.");
    for call in &sent {
        assert!(!text(call).contains("BrownFam"), "{call}");
    }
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
    assert_eq!(b.settled_handoffs(Via::Dm).len(), 1);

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
    assert!(b.settled_handoffs(Via::Dm).is_empty());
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
    let h = b.settled_handoffs(Via::Group);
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

#[test]
fn ask_choice_press_before_expiry_is_handed_off() {
    let b = Bridge::start();
    let out = b.cli(&[
        "ask",
        "--choice",
        "undo=Undo",
        "--timeout",
        "300",
        "Logged.",
    ]);
    let id: i64 = out.trim().parse().expect("message id");
    let msg = b.tg.bot_message(DM_CHAT, id);
    let buttons = msg["reply_markup"]["inline_keyboard"][0]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(buttons.len(), 1, "only Undo: {msg}");
    assert_eq!(buttons[0]["text"], "Undo");
    let data = buttons[0]["callback_data"].as_str().unwrap().to_string();
    assert!(data.starts_with("o:"), "expiry in callback data: {data}");
    b.tg.press(DM_CHAT, id, ALLOWED, &data);
    let h = b.wait_handoffs(1);
    assert!(h[0].contains("action=button-pressed"), "{h:?}");
    assert!(h[0].contains("id=undo label=Undo"), "{h:?}");
    let edits = b.tg.wait_calls("editMessageText", 1);
    assert_eq!(text(&edits[0]), "Chose: Undo");
}

#[test]
fn ask_choice_expires_and_late_press_does_nothing() {
    let b = Bridge::start();
    let out = b.cli(&["ask", "--choice", "undo=Undo", "--timeout", "1", "Logged."]);
    let id: i64 = out.trim().parse().expect("message id");
    let msg = b.tg.bot_message(DM_CHAT, id);
    let data = msg["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    // At expiry the daemon edits the message and removes the keyboard.
    let edits = poll(|| {
        let edits = b.tg.calls("editMessageText");
        edits
            .iter()
            .any(|e| text(e).contains("Expired."))
            .then_some(edits)
    })
    .expect("expired edit");
    assert!(text(edits.last().unwrap()).contains("⌛ Expired."));
    assert_eq!(
        edits.last().unwrap()["reply_markup"]["inline_keyboard"],
        serde_json::json!([])
    );
    let after = b.tg.bot_message(DM_CHAT, id);
    assert!(after["text"].as_str().unwrap().contains("Expired."));
    assert_eq!(
        after["reply_markup"]["inline_keyboard"],
        serde_json::json!([])
    );
    // A stale client still showing the button gets a refusal and no handoff.
    b.tg.press_with(msg, ALLOWED, &data);
    let answers = b.tg.wait_calls("answerCallbackQuery", 1);
    assert!(
        answers[0].get("text").is_none_or(Value::is_null),
        "expired press answered: {answers:?}"
    );
    assert!(
        b.settled_handoffs(Via::Dm).is_empty(),
        "expired press handed off"
    );
}

#[test]
fn ask_choice_expiry_survives_restart() {
    let mut b = Bridge::start();
    let out = b.cli(&["ask", "--choice", "undo=Undo", "--timeout", "1", "Logged."]);
    let id: i64 = out.trim().parse().expect("message id");
    let msg = b.tg.bot_message(DM_CHAT, id);
    let data = msg["reply_markup"]["inline_keyboard"][0][0]["callback_data"]
        .as_str()
        .unwrap()
        .to_string();
    b.restart();
    // The expiry record survived: the restarted daemon still removes the keyboard.
    assert!(poll(|| {
        let after = b.tg.bot_message(DM_CHAT, id);
        (after["text"].as_str().unwrap_or("").contains("Expired.")
            && after["reply_markup"]["inline_keyboard"] == serde_json::json!([]))
        .then_some(())
    })
    .is_some());
    b.tg.press_with(msg, ALLOWED, &data);
    let answers = b.tg.wait_calls("answerCallbackQuery", 1);
    assert!(
        answers[0].get("text").is_none_or(Value::is_null),
        "expired press answered: {answers:?}"
    );
    assert!(
        b.settled_handoffs(Via::Dm).is_empty(),
        "expired press handed off"
    );
}

#[test]
fn stranger_group_button_press_is_refused() {
    let b = Bridge::start();
    let out = b.cli(&[
        "post",
        &format!("--chat-id={GROUP_CHAT}"),
        "--button",
        "Yes=y",
        "Ok?",
    ]);
    let id: i64 = out.trim().parse().unwrap();
    b.tg.press(GROUP_CHAT, id, STRANGER, "y");
    let answers = b.tg.wait_calls("answerCallbackQuery", 1);
    assert_eq!(answers[0]["text"], "Not allowed.");
    assert!(b.settled_handoffs(Via::Group).is_empty());
    assert!(b.tg.calls("editMessageText").is_empty());
}

#[test]
fn stranger_reply_to_bot_in_group_is_ignored() {
    let b = Bridge::start();
    b.cli(&["notify", &format!("--chat-id={GROUP_CHAT}"), "ping"]);
    b.tg.wait_calls("sendMessage", 1);
    let id = b.tg.last_message_id();
    b.tg.reply_to_bot(GROUP_CHAT, STRANGER, "hi bot", id);
    assert!(b.settled_handoffs(Via::Group).is_empty());
}

#[test]
fn typing_is_refreshed_until_the_reply_is_posted() {
    let b = Bridge::start_ack(true, &[], "typing", &[], |_| {});
    b.tg.say(GROUP_CHAT, ALLOWED, &format!("@{BOT_USERNAME} hi"));
    b.wait_handoffs(1);
    let calls = b.tg.wait_calls("sendChatAction", 3);
    assert_eq!(calls[0]["chat_id"], GROUP_CHAT);
    assert_eq!(calls[0]["action"], "typing");

    b.cli(&["post", "--chat-id=-100", "done"]);
    std::thread::sleep(std::time::Duration::from_millis(600));
    let after = b.tg.calls("sendChatAction").len();
    std::thread::sleep(std::time::Duration::from_secs(5));
    assert_eq!(
        b.tg.calls("sendChatAction").len(),
        after,
        "typing kept going after reply"
    );
}

#[test]
fn typing_stops_at_the_cap() {
    let env = [
        ("TELEGRAM_BOTS_TYPING_REFRESH_MS", "100"),
        ("TELEGRAM_BOTS_TYPING_CAP_MS", "700"),
    ];
    let b = Bridge::start_ack(true, &[], "typing", &env, |_| {});
    b.tg.say(DM_CHAT, ALLOWED, "hi");
    b.wait_handoffs(1);
    b.tg.wait_calls("sendChatAction", 3);
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let n = b.tg.calls("sendChatAction").len();
    assert!(n <= 10, "cap not applied: {n}");
    std::thread::sleep(std::time::Duration::from_millis(800));
    assert_eq!(
        b.tg.calls("sendChatAction").len(),
        n,
        "kept going past the cap"
    );
}

#[test]
fn typing_stops_when_a_refresh_fails() {
    let env = [("TELEGRAM_BOTS_TYPING_REFRESH_MS", "100")];
    let b = Bridge::start_ack(true, &[], "typing", &env, |_| {});
    b.tg.fail_chat_actions();
    b.tg.say(DM_CHAT, ALLOWED, "hi");
    b.wait_handoffs(1);
    b.tg.wait_calls("sendChatAction", 1);
    std::thread::sleep(std::time::Duration::from_millis(800));
    assert_eq!(
        b.tg.calls("sendChatAction").len(),
        1,
        "retried after failure"
    );
}
