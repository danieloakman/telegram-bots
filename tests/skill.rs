use std::process::Command;

#[test]
fn skill_command_prints_the_skill_file() {
    let out = Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
        .arg("skill")
        .env_remove("TELEGRAM_BOTS_INSTANCE")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    let file = include_str!("../skills/telegram-msg/SKILL.md");
    assert_eq!(stdout, file);

    let rest = stdout.strip_prefix("---\n").expect("frontmatter start");
    let (front, body) = rest.split_once("\n---\n").expect("frontmatter end");
    assert!(front.lines().any(|l| l == "name: telegram-msg"));
    assert!(front.lines().any(|l| l.starts_with("description: ")));
    assert!(body.contains("notify --chat-id"));
    assert!(body.contains("## Confirm with buttons"));
    assert!(body.contains("--choice yes=Confirm --choice no=Cancel"));
    assert!(body.contains("## Status messages"));
    assert!(body.contains("--edit-message-id"));
    assert!(body.contains("--choice undo=Undo --choice ok=Keep"));
    assert!(body.contains("action=button-pressed"));
    assert!(body.contains("guest guest_query_id=<id>"));
    assert!(body.contains("notify --guest-query-id <id>"));
    assert!(body.contains("## Send a file"));
    assert!(body.contains("send-file --chat-id <chat_id>"));
}

#[test]
fn skill_command_prints_ask_dan() {
    let out = Command::new(env!("CARGO_BIN_EXE_telegram-bots"))
        .args(["skill", "ask-dan"])
        .env_remove("TELEGRAM_BOTS_INSTANCE")
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert_eq!(stdout, include_str!("../skills/ask-dan/SKILL.md"));
    assert!(stdout.contains("name: ask-dan\n"));
    assert!(stdout.contains("--instance agent ask"));
}
