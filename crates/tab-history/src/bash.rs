use anyhow::Result;
use std::fs;
use std::path::Path;

use crate::source::HistorySource;
use crate::HistoryEntry;

pub struct Bash;

impl HistorySource for Bash {
    fn parse(path: &Path) -> Result<Vec<HistoryEntry>> {
        let bytes = fs::read(path)?;
        let content = String::from_utf8_lossy(&bytes);
        Ok(parse_str(&content))
    }
}

/// `#<epoch>` separator lines delimit entries when HISTTIMEFORMAT is in use;
/// everything between two of them is one logical command (bash's `lithist`
/// writes multiline bodies that way and reads them back joined). Lines seen
/// before any timestamp fall back to one command per line.
fn parse_str(content: &str) -> Vec<HistoryEntry> {
    let mut entries = Vec::new();
    let mut pending: Option<(i64, String)> = None;

    let flush = |entries: &mut Vec<HistoryEntry>, pending: &mut Option<(i64, String)>| {
        if let Some((ts, cmd)) = pending.take() {
            if !cmd.trim().is_empty() {
                entries.push(HistoryEntry {
                    command: cmd,
                    timestamp: ts,
                    duration: 0,
                });
            }
        }
    };

    for line in content.lines() {
        if let Some(ts) = timestamp_of(line) {
            flush(&mut entries, &mut pending);
            pending = Some((ts, String::new()));
            continue;
        }
        if line.trim().is_empty() {
            continue;
        }
        match pending {
            Some((_, ref mut cmd)) => {
                if !cmd.is_empty() {
                    cmd.push('\n');
                }
                cmd.push_str(line);
            }
            None => entries.push(HistoryEntry {
                command: line.to_string(),
                timestamp: 0,
                duration: 0,
            }),
        }
    }
    flush(&mut entries, &mut pending);

    entries
}

fn timestamp_of(line: &str) -> Option<i64> {
    line.strip_prefix('#')?
        .trim()
        .parse::<i64>()
        .ok()
        .filter(|t| *t > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_plain() {
        let entries = parse_str("ls\ncd /tmp\ngit status\n");
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].command, "ls");
        assert_eq!(entries[2].command, "git status");
    }

    #[test]
    fn parse_with_timestamps() {
        let entries = parse_str("#1735960183\nls\n#1735960200\ncd /tmp\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].timestamp, 1735960183);
        assert_eq!(entries[1].timestamp, 1735960200);
    }

    #[test]
    fn ignore_non_numeric_hash_lines() {
        let entries = parse_str("# my comment\nls\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "# my comment");
    }

    #[test]
    fn blank_lines_are_dropped() {
        let entries = parse_str("\nls\n\n\ncd\n");
        assert_eq!(entries.len(), 2);
    }

    #[test]
    fn lines_between_timestamps_form_one_entry() {
        // lithist: a multiline body between two timestamp markers is a single
        // logical command, exactly as bash reads it back.
        let entries = parse_str("#1700000000\nif true; then\necho hi\nfi\n#1700000100\nls\n");
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].command, "if true; then\necho hi\nfi");
        assert_eq!(entries[0].timestamp, 1700000000);
        assert_eq!(entries[1].command, "ls");
        assert_eq!(entries[1].timestamp, 1700000100);
    }

    #[test]
    fn parse_from_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bash_hist");
        std::fs::write(&path, "ls\ncd\n").unwrap();
        let entries = Bash::parse(&path).unwrap();
        assert_eq!(entries.len(), 2);
    }
}
