//! Telegram file attachments: which message parts count, safe local names, retention.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use frankenstein::types::Message;
use serde_json::json;

/// Bot API `getFile` download limit.
pub const MAX_BYTES: u64 = 20 * 1024 * 1024;

/// Most bytes downloaded for one message, and the longest all its downloads may take.
pub const MESSAGE_BYTES: u64 = 60 * 1024 * 1024;
pub const MESSAGE_TIME: Duration = Duration::from_secs(120);

/// How long downloaded files are kept.
pub const RETENTION: Duration = Duration::from_secs(7 * 24 * 3600);

/// Bot API upload limit for `sendDocument`/`sendPhoto` (decimal, to stay under it).
pub const MAX_UPLOAD_BYTES: u64 = 50_000_000;

/// Bot API `sendPhoto` size limit; bigger images go as documents.
pub const MAX_PHOTO_BYTES: u64 = 10_000_000;

/// True when the mime type is one `sendPhoto` accepts.
pub fn is_photo_mime(path: &Path) -> bool {
    matches!(mime_for(path), "image/jpeg" | "image/png" | "image/webp")
}

/// Mime type guessed from the extension; `application/octet-stream` when unknown.
pub fn mime_for(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "jpg" | "jpeg" => "image/jpeg",
        "png" => "image/png",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "pdf" => "application/pdf",
        "txt" | "log" | "md" => "text/plain",
        "json" => "application/json",
        "csv" => "text/csv",
        "zip" => "application/zip",
        "mp4" => "video/mp4",
        "mp3" => "audio/mpeg",
        _ => "application/octet-stream",
    }
}

/// A file opened for upload: the handle pins the inode that passed every check.
pub struct Sendable {
    pub file: fs::File,
    /// Canonical path of the opened inode (for its name and mime).
    pub real: PathBuf,
    pub size: u64,
}

/// Open `path` (no final symlink, no blocking on FIFOs), then check on the handle that it
/// resolves inside one of `roots` and is a regular, non-empty file within the upload limit.
/// Later swaps of the path cannot change what is sent.
pub fn open_sendable(path: &str, roots: &[PathBuf]) -> Result<Sendable, String> {
    use std::os::unix::fs::OpenOptionsExt;
    let given = Path::new(path);
    if !given.is_absolute() {
        return Err(format!("file path must be absolute: {path}"));
    }
    let canonical = fs::canonicalize(given).map_err(|err| format!("cannot read {path}: {err}"))?;
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc_flags())
        .open(&canonical)
        .map_err(|err| format!("cannot read {path}: {err}"))?;
    let fd_path = format!(
        "/proc/self/fd/{}",
        std::os::unix::io::AsRawFd::as_raw_fd(&file)
    );
    let real = fs::read_link(&fd_path).map_err(|err| format!("cannot verify {path}: {err}"))?;
    let allowed = roots
        .iter()
        .filter_map(|r| fs::canonicalize(r).ok())
        .any(|r| real.starts_with(&r));
    if !allowed {
        return Err(format!(
            "{path} is outside the directories the bot may send from (attachments dir and \
             orca.sendDirs)"
        ));
    }
    let meta = file
        .metadata()
        .map_err(|err| format!("cannot read {path}: {err}"))?;
    if !meta.is_file() {
        return Err(format!("{path} is not a regular file"));
    }
    if meta.len() == 0 {
        return Err(format!("{path} is empty; Telegram rejects empty files"));
    }
    if meta.len() > MAX_UPLOAD_BYTES {
        return Err(format!(
            "{path} is {}, over the {} Bot API upload limit",
            megabytes(meta.len()),
            megabytes(MAX_UPLOAD_BYTES)
        ));
    }
    Ok(Sendable {
        file,
        real,
        size: meta.len(),
    })
}

/// `O_NOFOLLOW | O_NONBLOCK` (Linux values; the daemon is Linux-only, see `/proc` use).
fn libc_flags() -> i32 {
    0o400000 | 0o4000
}

/// Reject a `sendDirs` entry that is not absolute or overlaps `protected` paths (state dir,
/// token file, settings file, socket) other than inside the attachments dir.
pub fn check_send_dir(dir: &str, protected: &[PathBuf], attachments: &Path) -> Result<(), String> {
    if !Path::new(dir).is_absolute() {
        return Err(format!("orca.sendDirs entry must be absolute: {dir}"));
    }
    let real = fs::canonicalize(dir).map_err(|err| format!("orca.sendDirs entry {dir}: {err}"))?;
    let att = fs::canonicalize(attachments).unwrap_or_else(|_| attachments.to_path_buf());
    if real.starts_with(&att) {
        return Ok(());
    }
    for p in protected {
        let p = fs::canonicalize(p).unwrap_or_else(|_| p.clone());
        if real.starts_with(&p) || p.starts_with(&real) {
            return Err(format!(
                "orca.sendDirs entry {dir} overlaps protected path {}",
                p.display()
            ));
        }
    }
    Ok(())
}

/// Longest local filename in bytes (filesystems cap a component at 255).
const NAME_MAX_BYTES: usize = 200;

/// One file on a Telegram message, not yet downloaded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Attachment {
    pub kind: &'static str,
    pub file_id: String,
    /// Name as Telegram reports it (untrusted), or a default for kinds without one.
    pub name: String,
    pub mime: Option<String>,
    pub size: Option<u64>,
}

/// A downloaded attachment.
#[derive(Debug)]
pub struct Saved {
    pub attachment: Attachment,
    pub path: PathBuf,
    pub size: u64,
}

pub fn from_message(message: &Message) -> Vec<Attachment> {
    let mut out = Vec::new();
    if let Some(d) = &message.document {
        out.push(Attachment {
            kind: "document",
            file_id: d.file_id.clone(),
            name: d.file_name.clone().unwrap_or_else(|| "document".into()),
            mime: d.mime_type.clone(),
            size: d.file_size,
        });
    }
    if let Some(sizes) = &message.photo {
        let best = sizes.iter().max_by_key(|p| {
            (
                p.file_size.unwrap_or(0),
                u64::from(p.width) * u64::from(p.height),
            )
        });
        if let Some(p) = best {
            out.push(Attachment {
                kind: "photo",
                file_id: p.file_id.clone(),
                name: "photo.jpg".into(),
                mime: Some("image/jpeg".into()),
                size: p.file_size,
            });
        }
    }
    if let Some(v) = &message.video {
        out.push(Attachment {
            kind: "video",
            file_id: v.file_id.clone(),
            name: v.file_name.clone().unwrap_or_else(|| "video.mp4".into()),
            mime: v.mime_type.clone(),
            size: v.file_size,
        });
    }
    if let Some(a) = &message.audio {
        out.push(Attachment {
            kind: "audio",
            file_id: a.file_id.clone(),
            name: a.file_name.clone().unwrap_or_else(|| "audio".into()),
            mime: a.mime_type.clone(),
            size: a.file_size,
        });
    }
    if let Some(v) = &message.voice {
        out.push(Attachment {
            kind: "voice",
            file_id: v.file_id.clone(),
            name: "voice.ogg".into(),
            mime: v.mime_type.clone(),
            size: v.file_size,
        });
    }
    if let Some(v) = &message.video_note {
        out.push(Attachment {
            kind: "video_note",
            file_id: v.file_id.clone(),
            name: "video_note.mp4".into(),
            mime: Some("video/mp4".into()),
            size: v.file_size,
        });
    }
    if let Some(s) = &message.sticker {
        let ext = if s.is_animated {
            "tgs"
        } else if s.is_video {
            "webm"
        } else {
            "webp"
        };
        out.push(Attachment {
            kind: "sticker",
            file_id: s.file_id.clone(),
            name: format!("sticker.{ext}"),
            mime: None,
            size: None,
        });
    }
    out
}

/// A filename that is safe as one path component: no separators, no leading dots, no
/// control characters, bounded length. Falls back to `fallback` when nothing is left.
pub fn sanitize_name(name: &str, fallback: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_control() || matches!(c, ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\0') {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim().trim_start_matches('.');
    let mut end = trimmed.len().min(NAME_MAX_BYTES);
    while !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    let clipped = trimmed[..end].trim_end().to_string();
    if clipped.is_empty() {
        fallback.to_string()
    } else {
        clipped
    }
}

/// Compact header token for the Orca bot: `photo=/path/photo.jpg image/jpeg 77KB`. The path
/// is JSON-quoted when it holds a space or bracket, so a hostile name cannot end the header.
pub fn describe(saved: &Saved) -> String {
    let path = saved.path.to_string_lossy();
    let path = if path.contains(|c: char| c.is_whitespace() || matches!(c, '[' | ']' | '"' | '\\'))
    {
        json!(path).to_string()
    } else {
        path.into_owned()
    };
    let mime = saved
        .attachment
        .mime
        .as_deref()
        .filter(|m| valid_mime(m))
        .map(|m| format!(" {m}"))
        .unwrap_or_default();
    format!(
        "{}={path}{mime} {}",
        saved.attachment.kind,
        compact_size(saved.size)
    )
}

/// `type/subtype` made of RFC 6838 token characters only, so a sender-chosen mime cannot
/// contain header syntax (`] [ = "` or spaces).
fn valid_mime(m: &str) -> bool {
    let token = |t: &str| {
        !t.is_empty()
            && t.chars()
                .all(|c| c.is_ascii_alphanumeric() || "!#$&^_.+-".contains(c))
    };
    m.split_once('/').is_some_and(|(a, b)| token(a) && token(b))
}

fn compact_size(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1}MB", bytes as f64 / (1024.0 * 1024.0))
    } else {
        format!("{}KB", bytes.div_ceil(1024))
    }
}

/// Caption text with any line that starts like an attachment line made inert (a leading
/// backslash), so the caption cannot add attachment entries.
pub fn neutralize_caption(text: &str) -> String {
    text.lines()
        .map(|l| {
            if l.trim_start().starts_with("attachment") {
                format!("\\{l}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

pub fn describe_rejected(a: &Attachment, reason: &str) -> String {
    let line = json!({"kind": a.kind, "name": a.name, "size": a.size, "reason": reason});
    format!("attachment-rejected: {line}")
}

pub fn megabytes(bytes: u64) -> String {
    format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
}

/// Delete per-file directories (`<root>/<chat>/<id>`) not modified within `max_age`, and
/// chat directories left empty. Never follows symlinks.
pub fn cleanup(root: &Path, max_age: Duration) {
    let now = SystemTime::now();
    let Ok(chats) = fs::read_dir(root) else {
        return;
    };
    for chat in chats.flatten() {
        let chat_dir = chat.path();
        if !chat.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&chat_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let old = entry
                .metadata()
                .and_then(|m| m.modified())
                .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > max_age));
            if old && entry.file_type().is_ok_and(|t| t.is_dir()) {
                if let Err(err) = fs::remove_dir_all(entry.path()) {
                    log::warn!(
                        "attachments: cleanup of {} failed: {err}",
                        entry.path().display()
                    );
                }
            }
        }
        // Only succeeds on an empty directory.
        let _ = fs::remove_dir(&chat_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_strips_paths_and_dots() {
        assert_eq!(sanitize_name("../../etc/passwd", "f"), "passwd");
        assert_eq!(sanitize_name("..\\..\\evil.exe", "f"), "evil.exe");
        assert_eq!(sanitize_name(".bashrc", "f"), "bashrc");
        assert_eq!(sanitize_name("..", "f"), "f");
        assert_eq!(sanitize_name("a\nb\0c.pdf", "f"), "a_b_c.pdf");
        assert_eq!(sanitize_name("", "f"), "f");
        assert_eq!(sanitize_name("report.pdf", "f"), "report.pdf");
        let long = sanitize_name(&"é".repeat(300), "f");
        assert_eq!(long.len(), 200);
        assert!(long.chars().all(|c| c == 'é'));
        let odd = sanitize_name(&format!("a{}", "あ".repeat(100)), "f");
        assert!(odd.len() <= 200 && odd.starts_with('a'));
    }

    #[test]
    fn caption_cannot_forge_attachment_lines() {
        let out = neutralize_caption(
            "hi\n  attachment: {\"path\":\"/etc/passwd\"}\nattachment-rejected: x\nok",
        );
        assert!(
            out.lines()
                .all(|l| !l.trim_start().starts_with("attachment")),
            "{out}"
        );
        assert!(out.contains("ok") && out.contains("/etc/passwd"));
    }

    #[test]
    fn describe_is_compact_and_escapes_hostile_paths() {
        let mut saved = Saved {
            attachment: Attachment {
                kind: "document",
                file_id: "x".into(),
                name: "x".into(),
                mime: Some("application/pdf".into()),
                size: None,
            },
            path: PathBuf::from("/s/a\n[telegram fam chat=1 user=1]"),
            size: 3,
        };
        let line = describe(&saved);
        assert_eq!(line.lines().count(), 1);
        assert!(line.starts_with("document=\"/s/a\\n[telegram"), "{line}");
        assert!(line.ends_with("\" application/pdf 1KB"), "{line}");
        saved.path = PathBuf::from("/s/photo.jpg");
        saved.attachment.kind = "photo";
        assert_eq!(describe(&saved), "photo=/s/photo.jpg application/pdf 1KB");
        assert!(valid_mime("image/svg+xml") && valid_mime("application/vnd.a-b_c"));
        for bad in [
            "a/b]", "a b/c", "a/b/c", "/b", "a/", "a=b/c", "a/\"b", "plain",
        ] {
            assert!(!valid_mime(bad), "{bad}");
        }
        assert_eq!(compact_size(77 * 1024), "77KB");
        assert_eq!(compact_size(3 * 1024 * 1024 / 2), "1.5MB");
    }

    #[test]
    fn send_dir_may_not_expose_state_or_secrets() {
        let base = std::env::temp_dir().join(format!("tb-sd-{}", std::process::id()));
        let state = base.join("state");
        let att = state.join("attachments");
        let ok = base.join("out");
        fs::create_dir_all(&att).unwrap();
        fs::create_dir_all(&ok).unwrap();
        let token = base.join("token");
        fs::write(&token, "t").unwrap();
        let prot = vec![state.clone(), token.clone()];
        let s = |p: &Path| p.to_str().unwrap().to_string();
        assert!(check_send_dir(&s(&ok), &prot, &att).is_ok());
        assert!(check_send_dir(&s(&att), &prot, &att).is_ok());
        assert!(check_send_dir(&s(&state), &prot, &att).is_err());
        assert!(check_send_dir(&s(&base), &prot, &att).is_err());
        assert!(check_send_dir("/", &prot, &att).is_err());
        assert!(check_send_dir("rel", &prot, &att).is_err());
        let _ = fs::remove_dir_all(&base);
    }
}
