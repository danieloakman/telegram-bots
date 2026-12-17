//! Outbound files: `send-file` uploads photos/documents through the fake Bot API.
mod common;

use common::*;
use std::fs;
use std::path::Path;

/// Put a file where the daemon may send from (its attachments dir).
fn put(b: &Bridge, name: &str, bytes: &[u8]) -> String {
    let dir = b.state_dir().join("attachments").join("42").join("x");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, bytes).unwrap();
    path.to_str().unwrap().to_string()
}

#[test]
fn png_goes_as_photo_with_caption() {
    let b = Bridge::start();
    let path = put(&b, "chart.png", b"PNGDATA");
    let id = b.cli(&["send-file", "--chat-id", "42", "--caption", "look", &path]);
    assert!(id.trim().parse::<i64>().is_ok(), "{id}");
    let calls = b.tg.wait_calls("sendPhoto", 1);
    assert_eq!(calls[0]["chat_id"], 42);
    assert_eq!(calls[0]["caption"], "look");
    assert_eq!(calls[0]["photo"]["filename"], "chart.png");
    assert_eq!(calls[0]["photo"]["content"], "PNGDATA");
    assert!(b.tg.calls("sendDocument").is_empty());
}

#[test]
fn pdf_and_forced_document_go_as_documents() {
    // A group is a send-file target once it is linked in orca-chats.json.
    // Seeding that file is the same state a handoff would persist.
    let b = Bridge::start_seeded(true, |state| {
        fs::write(
            state.join("orca-chats.json"),
            format!(r#"{{"{GROUP_CHAT}":"c-group"}}"#),
        )
        .unwrap();
    });
    let pdf = put(&b, "r.pdf", b"%PDF");
    let png = put(&b, "p.png", b"PNG");
    b.cli(&["send-file", "--chat-id", "-100", &pdf]);
    b.cli(&["send-file", "--chat-id", "42", "--document", &png]);
    let calls = b.tg.wait_calls("sendDocument", 2);
    assert_eq!(calls[0]["chat_id"], -100);
    assert_eq!(calls[0]["document"]["content"], "%PDF");
    assert_eq!(calls[1]["document"]["filename"], "p.png");
    assert!(b.tg.calls("sendPhoto").is_empty());
}

#[test]
fn files_outside_allowed_dirs_are_refused() {
    let b = Bridge::start();
    let outside = std::env::temp_dir().join(format!("tb-outside-{}", std::process::id()));
    fs::write(&outside, b"secret").unwrap();
    let err = b.cli_fail(&["send-file", "--chat-id", "42", outside.to_str().unwrap()]);
    assert!(err.contains("outside"), "{err}");

    // `..` and symlink escapes resolve to the real path before the check.
    let inner = put(&b, "a.txt", b"x");
    let dir = Path::new(&inner).parent().unwrap();
    let dotdot = format!("{}/../../../../{}", dir.display(), outside.display());
    assert!(b.cli_fail(&["send-file", &dotdot]).contains("outside"));
    std::os::unix::fs::symlink(&outside, dir.join("link.txt")).unwrap();
    let link = dir.join("link.txt");
    assert!(b
        .cli_fail(&["send-file", link.to_str().unwrap()])
        .contains("outside"));
    assert!(b.tg.calls("sendDocument").is_empty());
    let _ = fs::remove_file(outside);
}

#[test]
fn relative_missing_and_empty_paths_error() {
    let b = Bridge::start();
    assert!(b.cli_fail(&["send-file", "a.txt"]).contains("absolute"));
    let missing = b.state_dir().join("attachments").join("nope.txt");
    assert!(b
        .cli_fail(&["send-file", missing.to_str().unwrap()])
        .contains("cannot read"));
    let empty = put(&b, "e.txt", b"");
    assert!(b.cli_fail(&["send-file", &empty]).contains("empty"));
}

#[test]
fn oversized_file_gets_a_clear_error() {
    let b = Bridge::start();
    let path = put(&b, "big.bin", b"");
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(50_000_001).unwrap();
    let err = b.cli_fail(&["send-file", "--chat-id", "42", &path]);
    assert!(err.contains("upload limit"), "{err}");
    assert!(b.tg.calls("sendDocument").is_empty());
}

#[test]
fn send_dirs_extend_the_allowed_roots() {
    let extra = std::env::temp_dir().join(format!("tb-senddir-{}", std::process::id()));
    fs::create_dir_all(&extra).unwrap();
    fs::write(extra.join("out.txt"), b"hello").unwrap();
    let b = Bridge::start_full(true, &[extra.as_path()], |_| {});
    b.cli(&[
        "send-file",
        "--chat-id",
        "42",
        extra.join("out.txt").to_str().unwrap(),
    ]);
    let calls = b.tg.wait_calls("sendDocument", 1);
    assert_eq!(calls[0]["document"]["content"], "hello");
    let _ = fs::remove_dir_all(extra);
}

#[test]
fn guest_chats_are_rejected() {
    let b = Bridge::start();
    // Guest-chat membership is in-memory only (a normal message clears it; nothing
    // is written to the state dir), so a real guest update is what marks the chat.
    b.tg.guest(555, ALLOWED, &format!("@{BOT_USERNAME} hi"), "q1");
    b.wait_handoffs(1);
    let path = put(&b, "a.pdf", b"x");
    let err = b.cli_fail(&["send-file", "--chat-id", "555", &path]);
    assert!(err.contains("guest"), "{err}");
}

#[test]
fn unknown_chats_are_refused() {
    let b = Bridge::start();
    let path = put(&b, "a.pdf", b"x");
    let err = b.cli_fail(&["send-file", "--chat-id", "999", &path]);
    assert!(err.contains("not a configured or known chat"), "{err}");
    let err = b.cli_fail(&["send-file", "--chat-id", "-100", &path]);
    assert!(err.contains("not a configured or known chat"), "{err}");
    assert!(b.tg.calls("sendDocument").is_empty());
}

#[test]
fn photo_over_10mb_is_sent_as_document() {
    let b = Bridge::start();
    let path = put(&b, "big.png", b"");
    let f = fs::OpenOptions::new().write(true).open(&path).unwrap();
    f.set_len(10_000_001).unwrap();
    b.cli(&["send-file", "--chat-id", "42", &path]);
    b.tg.wait_calls("sendDocument", 1);
    assert!(b.tg.calls("sendPhoto").is_empty());
}
