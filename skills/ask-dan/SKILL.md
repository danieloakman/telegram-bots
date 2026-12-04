---
name: ask-dan
description: Ask Daniel a question or hand him a task over Telegram DM and block until he answers. Use when you need Daniel to decide, approve, or do something only a human can (captcha, 2FA, login, choosing between options) and no Telegram chat is open for this request.
---

# Ask Dan

DM Daniel and wait for a button press:

```sh
telegram-bots --instance agent ask --choice yes=Approve --choice no=Reject --timeout 1800 "<text>"
```

- Goes to `chatIds[0]` of the `agent` instance, unless `--chat-id` or `TELEGRAM_BOTS_CHAT_ID` is set. Leave both unset.
- Blocks until he presses a button or `--timeout` (seconds, default 600) passes, then prints the pressed choice id (`yes`/`no`) on stdout. On timeout it exits non-zero with `ask timed out`.
- Always pass `--choice` (repeatable, `id=Label`). Use `ask --choice` rather than `post --button`: on an instance without `orca` set, `post --button` presses are dropped (no `callbackCommand`).
- Only use an instance WITHOUT `orca` (the `agent` instance). On an `orca` instance `ask --choice` does not block: it posts and prints a bare message id, and the press arrives later as a message.
- Check the output: it must be one of the ids from your own `--choice` list. A bare number (message id), empty output or a non-zero exit is NO answer.
- Not for replying to a `[telegram ...]` message; use the `telegram-msg` skill for that.

## Text

- Say which bot, site and step you are on, and what you need.
- Put any URL as plain text.
- Ask the exact question; make choices answer it.
- No secrets (passwords, tokens, codes) in the message.

## Blocking

The ask blocks your turn. Run it in the foreground, or in the background with output redirected to a file and poll that file:

```sh
telegram-bots --instance agent ask ... "<text>" > /tmp/ask-dan.out 2>&1 &
```

Timeout, a non-zero exit or output that is not one of your choice ids means no answer. Do not proceed and do not assume a default. Report to your owner (coordinator or user) that Daniel did not answer.

## Browser hand-off

When a login, captcha or 2FA step in the shared headed browser needs a human:

```sh
telegram-bots --instance agent ask --choice done=Solved --choice cancel=Skip --timeout 1800 "<site>: <step> needs you. Open https://browser.dinosaur-crocodile.ts.net/vnc.html?autoconnect=true&resize=scale then press Solved."
```

- `done`: re-snapshot the page and continue.
- `cancel` or timeout: stop that step and report.

## Limits

A reply does not wake an idle session yet (not built). Keep the ask blocking until answered.
