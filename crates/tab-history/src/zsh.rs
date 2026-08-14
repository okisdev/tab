use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::source::HistorySource;
use crate::HistoryEntry;

pub struct Zsh;

impl HistorySource for Zsh {
    fn parse(path: &Path) -> Result<Vec<HistoryEntry>> {
        let bytes = fs::read(path)?;
        let bytes = unmetafy(bytes);
        let content = String::from_utf8_lossy(&bytes);
        Ok(parse_str(&content))
    }
}

/// Zsh "metafies" history files: every byte in its special set (which covers
/// all of 0x80..=0xA2, so every byte of multibyte UTF-8) is written as 0x83
/// followed by the byte XOR 0x20. Without decoding, any non-ASCII command
/// comes out garbled.
fn unmetafy(bytes: Vec<u8>) -> Vec<u8> {
    if !bytes.contains(&0x83) {
        return bytes;
    }
    let mut out = Vec::with_capacity(bytes.len());
    let mut iter = bytes.into_iter();
    while let Some(b) = iter.next() {
        if b == 0x83 {
            match iter.next() {
                Some(next) => out.push(next ^ 0x20),
                None => break,
            }
        } else {
            out.push(b);
        }
    }
    out
}

fn parse_str(content: &str) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let mut current_command: Option<String> = None;
    let mut current_ts: i64 = 0;
    let mut current_dur: u32 = 0;

    for line in content.lines() {
        // While a backslash continuation is open, every line belongs to it —
        // including one that happens to start with ": ", which would
        // otherwise be mistaken for the next entry's header.
        if let Some(ref mut cmd) = current_command {
            if let Some(stripped) = line.strip_suffix('\\') {
                cmd.push_str(stripped);
                cmd.push('\n');
            } else {
                cmd.push_str(line);
                let taken = current_command.take().unwrap();
                push(&mut entries, taken, current_ts, current_dur);
            }
            continue;
        }

        if let Some(rest) = line.strip_prefix(": ") {
            if let Some((meta, cmd)) = rest.split_once(';') {
                let parts: Vec<&str> = meta.splitn(2, ':').collect();
                current_ts = parts[0].parse().unwrap_or(0);
                current_dur = parts.get(1).and_then(|d| d.parse().ok()).unwrap_or(0);

                if let Some(stripped) = cmd.strip_suffix('\\') {
                    let mut s = String::with_capacity(stripped.len() + 1);
                    s.push_str(stripped);
                    s.push('\n');
                    current_command = Some(s);
                } else {
                    push(&mut entries, cmd.to_string(), current_ts, current_dur);
                }
            }
        } else if !line.trim().is_empty() {
            // Plain-text history (zsh without EXTENDED_HISTORY). Multiline
            // commands use the same backslash continuation as the extended
            // format.
            current_ts = 0;
            current_dur = 0;
            if let Some(stripped) = line.strip_suffix('\\') {
                let mut s = String::with_capacity(stripped.len() + 1);
                s.push_str(stripped);
                s.push('\n');
                current_command = Some(s);
            } else {
                push(&mut entries, line.to_string(), 0, 0);
            }
        }
    }

    if let Some(cmd) = current_command {
        push(&mut entries, cmd, current_ts, current_dur);
    }
    entries
}

fn push(entries: &mut Vec<HistoryEntry>, cmd: String, ts: i64, dur: u32) {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return;
    }
    entries.push(HistoryEntry {
        command: trimmed.to_string(),
        timestamp: ts,
        duration: dur,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_extended() {
        let input = "\
: 1735960183:0;git status
: 1735960200:1;cargo build
: 1735960220:0;ls -la
";
        let entries = parse_str(input);
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].command, "git status");
        assert_eq!(entries[0].timestamp, 1735960183);
    }

    #[test]
    fn parse_multiline() {
        let input = "\
: 1735960183:0;echo hello && \\
echo world
: 1735960200:0;ls
";
        let entries = parse_str(input);
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "echo hello && \necho world");
        assert_eq!(entries[1].command, "ls");
    }

    #[test]
    fn parse_plain() {
        let entries = parse_str("ls -la\ncd /tmp\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "ls -la");
    }

    #[test]
    fn parse_plain_multiline_continuation() {
        let entries = parse_str("echo one && \\\necho two\nls\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "echo one && \necho two");
        assert_eq!(entries[1].command, "ls");
    }

    #[test]
    fn continuation_line_starting_with_colon_stays_in_command() {
        let input = "\
: 100:0;for x in a b; do \\
: something; done
: 200:0;ls
";
        let entries = parse_str(input);
        assert_eq!(entries.len(), 2);
        assert!(entries[0].command.contains(": something; done"));
        assert_eq!(entries[1].command, "ls");
    }

    #[test]
    fn parse_empty() {
        assert!(parse_str("").is_empty());
    }

    #[test]
    fn parse_malformed_header_skips_cleanly() {
        // `:` without `;` is malformed; parser should drop the header but
        // continue with the next valid one.
        let input = "\
: broken_no_semicolon
: 1700000100:0;good
";
        let entries = parse_str(input);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "good");
    }

    #[test]
    fn parse_from_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zsh_hist");
        std::fs::write(&path, ": 1700000000:0;ls\n").unwrap();
        let entries = Zsh::parse(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "ls");
    }

    fn metafy(s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for b in s.bytes() {
            if b >= 0x80 {
                out.push(0x83);
                out.push(b ^ 0x20);
            } else {
                out.push(b);
            }
        }
        out
    }

    #[test]
    fn unmetafy_round_trips_multibyte() {
        let original = "echo 中文テスト";
        assert_eq!(unmetafy(metafy(original)), original.as_bytes());
    }

    #[test]
    fn unmetafy_leaves_plain_ascii_untouched() {
        let plain = b": 1:0;ls -la\n".to_vec();
        assert_eq!(unmetafy(plain.clone()), plain);
    }

    #[test]
    fn parse_metafied_cjk_command() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("zsh_hist");
        let mut bytes = b": 1700000000:0;".to_vec();
        bytes.extend(metafy("ls 文档"));
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();

        let entries = Zsh::parse(&path).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].command, "ls 文档");
    }

    #[test]
    fn unmetafy_trailing_marker_is_dropped() {
        assert_eq!(unmetafy(vec![b'a', 0x83]), vec![b'a']);
    }
}
