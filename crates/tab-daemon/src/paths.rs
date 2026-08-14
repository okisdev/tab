use std::path::Path;
use tab_core::{Candidate, CandidateSource};

const DIR_COMMANDS: &[&str] = &["cd", "pushd", "z"];

const FILE_COMMANDS: &[&str] = &[
    "ls", "cat", "less", "head", "tail", "vim", "nvim", "nano", "code", "open", "rm", "cp", "mv",
    "chmod", "source", ".", "bat", "python", "python3", "node", "ruby", "perl", "bash", "sh",
    "zsh", "deno", "bun", "tsx", "ts-node", "touch", "mkdir", "stat", "file", "wc", "grep", "rg",
    "diff",
];

/// Cap on directory entries considered per query; a keystroke inside a
/// directory with hundreds of thousands of entries must not stall the daemon.
const MAX_SCANNED: usize = 4096;

pub fn query_paths(buffer: &str, cwd: &str, max_results: usize) -> Vec<Candidate> {
    let (cmd, partial) = match split_command(buffer) {
        Some(v) => v,
        None => return vec![],
    };

    let dirs_only = DIR_COMMANDS.contains(&cmd);
    let files_too = FILE_COMMANDS.contains(&cmd);
    if !dirs_only && !files_too {
        return vec![];
    }

    let base_path = Path::new(cwd);

    // Only treat `\` as a path separator on Windows; elsewhere it's the
    // escape character.
    #[cfg(windows)]
    const SEPARATORS: &[char] = &['/', '\\'];
    #[cfg(not(windows))]
    const SEPARATORS: &[char] = &['/'];

    let (dir_part, escaped_prefix) = if let Some(pos) = partial.rfind(SEPARATORS) {
        (&partial[..=pos], &partial[pos + 1..])
    } else {
        ("", partial)
    };
    let prefix = unescape_component(escaped_prefix);
    let dir_part_fs = unescape_component(dir_part);

    // The completed text keeps whatever the user typed (`~/...` included);
    // only the directory actually scanned gets the tilde expanded.
    let scan_dir = if let Some(rest) = tilde_rest(&dir_part_fs) {
        match dirs::home_dir() {
            Some(home) => home.join(rest),
            None => return vec![],
        }
    } else if dir_part_fs.is_empty() {
        base_path.to_path_buf()
    } else {
        base_path.join(&dir_part_fs)
    };

    let entries = match std::fs::read_dir(&scan_dir) {
        Ok(e) => e,
        Err(_) => return vec![],
    };

    let prefix_lower = prefix.to_ascii_lowercase();
    let mut candidates = Vec::new();

    for entry in entries.flatten().take(MAX_SCANNED) {
        let name = entry.file_name();
        // A name that isn't valid UTF-8 can't round-trip through the text
        // protocol; completing it would produce a path that doesn't exist.
        let Some(name_str) = name.to_str() else {
            continue;
        };

        if name_str.starts_with('.') && !prefix.starts_with('.') {
            continue;
        }

        let is_dir = match entry.file_type() {
            Ok(t) if t.is_dir() => true,
            Ok(t) if t.is_symlink() => std::fs::metadata(entry.path())
                .map(|m| m.is_dir())
                .unwrap_or(false),
            _ => false,
        };
        if dirs_only && !is_dir {
            continue;
        }

        // Case-insensitive sits below the typical history composite_score
        // (~0.3-0.5) so a recently-used history entry wins the slot.
        let score = if prefix.is_empty() || name_str.starts_with(&prefix) {
            0.9
        } else if name_str.to_ascii_lowercase().starts_with(&prefix_lower) {
            0.2
        } else {
            continue;
        };

        let suffix = if is_dir { "/" } else { "" };
        let full_text = format!("{cmd} {dir_part}{}{suffix}", escape_component(name_str));

        candidates.push(Candidate {
            text: full_text,
            score,
            match_positions: vec![],
            source: CandidateSource::Path,
        });
    }

    let exact_suffix = if escaped_prefix.is_empty() {
        None
    } else {
        Some(format!("{cmd} {dir_part}{escaped_prefix}"))
    };
    candidates.sort_by(|a, b| {
        if let Some(ref ex) = exact_suffix {
            let a_exact = a.text.starts_with(ex.as_str()) && a.text[ex.len()..].starts_with('/');
            let b_exact = b.text.starts_with(ex.as_str()) && b.text[ex.len()..].starts_with('/');
            if a_exact != b_exact {
                return if a_exact {
                    std::cmp::Ordering::Less
                } else {
                    std::cmp::Ordering::Greater
                };
            }
        }
        a.text.cmp(&b.text)
    });
    candidates.truncate(max_results);
    candidates
}

pub fn is_path_command(buffer: &str) -> bool {
    if let Some((cmd, _)) = split_command(buffer) {
        DIR_COMMANDS.contains(&cmd) || FILE_COMMANDS.contains(&cmd)
    } else {
        false
    }
}

/// `~/foo/` → `foo/`, `~/` → ``. `None` when `dir_part` is not tilde-prefixed
/// (including `~user/`, which is left to the shell).
fn tilde_rest(dir_part: &str) -> Option<&str> {
    let rest = dir_part.strip_prefix('~')?;
    if rest.is_empty() || rest.starts_with('/') || (cfg!(windows) && rest.starts_with('\\')) {
        Some(rest.trim_start_matches(['/', '\\']))
    } else {
        None
    }
}

fn split_command(buffer: &str) -> Option<(&str, &str)> {
    let first_space = buffer.find(' ')?;
    let cmd = &buffer[..first_space];
    let rest = buffer[first_space + 1..].trim_start();
    if contains_unescaped_space(rest) {
        return None;
    }
    Some((cmd, rest))
}

/// Characters that would split or reinterpret the completed word in a shell.
/// Not used on Windows, where `\` is the path separator.
#[cfg(not(windows))]
const SHELL_SPECIALS: &str = " \t'\"`$&|;()<>*?[]{}#\\!";

#[cfg(not(windows))]
fn escape_component(name: &str) -> String {
    if name.chars().all(|c| !SHELL_SPECIALS.contains(c)) {
        return name.to_string();
    }
    let mut out = String::with_capacity(name.len() + 4);
    for c in name.chars() {
        if SHELL_SPECIALS.contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(windows)]
fn escape_component(name: &str) -> String {
    name.to_string()
}

#[cfg(not(windows))]
fn unescape_component(s: &str) -> String {
    if !s.contains('\\') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some(n) => out.push(n),
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(windows)]
fn unescape_component(s: &str) -> String {
    s.to_string()
}

#[cfg(not(windows))]
fn contains_unescaped_space(s: &str) -> bool {
    let mut escaped = false;
    for c in s.chars() {
        match c {
            '\\' if !escaped => escaped = true,
            ' ' if !escaped => return true,
            _ => escaped = false,
        }
    }
    false
}

#[cfg(windows)]
fn contains_unescaped_space(s: &str) -> bool {
    s.contains(' ')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn split_works() {
        assert_eq!(split_command("cd foo"), Some(("cd", "foo")));
        assert_eq!(split_command("cd "), Some(("cd", "")));
        assert_eq!(split_command("git"), None);
        assert_eq!(split_command("cd a b"), None);
    }

    #[cfg(not(windows))]
    #[test]
    fn split_allows_escaped_spaces() {
        assert_eq!(
            split_command("cd My\\ Documents/pro"),
            Some(("cd", "My\\ Documents/pro"))
        );
    }

    #[test]
    fn recognizes_path_commands() {
        assert!(is_path_command("cd src/"));
        assert!(is_path_command("vim foo"));
        assert!(!is_path_command("git status"));
        assert!(!is_path_command(""));
        assert!(!is_path_command("docker ps"));
        // Subcommand-taking tools must not get file completion (`go m` would
        // otherwise complete to `go main.go`, an invalid subcommand).
        assert!(!is_path_command("go m"));
        assert!(!is_path_command("cargo b"));
    }

    fn make_dir_with(entries: &[(&str, bool)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, is_dir) in entries {
            let p = dir.path().join(name);
            if *is_dir {
                std::fs::create_dir(&p).unwrap();
            } else {
                let mut f = std::fs::File::create(&p).unwrap();
                f.write_all(b"x").unwrap();
            }
        }
        dir
    }

    #[test]
    fn query_paths_cd_returns_only_dirs() {
        let dir = make_dir_with(&[("src", true), ("README.md", false), ("docs", true)]);
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd ", cwd, 10);
        let texts: Vec<&str> = cands.iter().map(|c| c.text.as_str()).collect();
        assert!(texts.contains(&"cd src/"));
        assert!(texts.contains(&"cd docs/"));
        assert!(!texts.iter().any(|t| t.contains("README.md")));
    }

    #[test]
    fn query_paths_ls_sees_files_too() {
        let dir = make_dir_with(&[("src", true), ("README.md", false)]);
        let cwd = dir.path().to_str().unwrap();
        let texts: Vec<String> = query_paths("ls ", cwd, 10)
            .into_iter()
            .map(|c| c.text)
            .collect();
        assert!(texts.contains(&"ls README.md".to_string()));
        assert!(texts.contains(&"ls src/".to_string()));
    }

    #[test]
    fn query_paths_prefix_filters() {
        let dir = make_dir_with(&[("start", true), ("stop", true), ("zebra", true)]);
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd st", cwd, 10);
        let texts: Vec<&str> = cands.iter().map(|c| c.text.as_str()).collect();
        assert!(texts
            .iter()
            .all(|t| t.contains("/st") || t.ends_with("start/") || t.ends_with("stop/")));
        assert!(!texts.iter().any(|t| t.contains("zebra")));
    }

    #[test]
    fn query_paths_hidden_only_when_prefix_dot() {
        let dir = make_dir_with(&[(".git", true), ("src", true)]);
        let cwd = dir.path().to_str().unwrap();
        assert!(query_paths("cd ", cwd, 10)
            .iter()
            .all(|c| !c.text.contains(".git")));
        let dotted = query_paths("cd .", cwd, 10);
        assert!(dotted.iter().any(|c| c.text.contains(".git")));
    }

    #[test]
    fn query_paths_file_commands_see_files() {
        let dir = make_dir_with(&[("README.md", false), ("src", true)]);
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("vim ", cwd, 10);
        let texts: Vec<&str> = cands.iter().map(|c| c.text.as_str()).collect();
        assert!(texts.iter().any(|t| t.contains("README.md")));
    }

    #[test]
    fn query_paths_nested_dir() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("scripts")).unwrap();
        std::fs::create_dir(dir.path().join("scripts").join("start-app")).unwrap();
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd scripts/st", cwd, 10);
        assert!(cands.iter().any(|c| c.text == "cd scripts/start-app/"));
    }

    #[test]
    fn query_paths_unknown_command_returns_empty() {
        let dir = tempfile::tempdir().unwrap();
        assert!(query_paths("docker foo", dir.path().to_str().unwrap(), 10).is_empty());
    }

    #[test]
    fn query_paths_no_space_yet() {
        // `cd` with no space — still typing command, no completion
        let dir = tempfile::tempdir().unwrap();
        assert!(query_paths("cd", dir.path().to_str().unwrap(), 10).is_empty());
    }

    #[cfg(not(windows))]
    #[test]
    fn query_paths_escapes_spaces_in_names() {
        let dir = make_dir_with(&[("My Documents", true)]);
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd My", cwd, 10);
        assert!(
            cands.iter().any(|c| c.text == "cd My\\ Documents/"),
            "got {:?}",
            cands.iter().map(|c| &c.text).collect::<Vec<_>>()
        );

        // Continuing to complete inside the escaped directory still works.
        std::fs::create_dir(dir.path().join("My Documents/projects")).unwrap();
        let nested = query_paths("cd My\\ Documents/pro", cwd, 10);
        assert!(nested
            .iter()
            .any(|c| c.text == "cd My\\ Documents/projects/"));
    }

    #[cfg(unix)]
    #[test]
    fn query_paths_follows_dir_symlinks() {
        let dir = make_dir_with(&[("real", true)]);
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("current")).unwrap();
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd cur", cwd, 10);
        assert!(cands.iter().any(|c| c.text == "cd current/"));
    }

    #[test]
    fn tilde_rest_strips_home_prefix() {
        assert_eq!(tilde_rest("~/"), Some(""));
        assert_eq!(tilde_rest("~/dev/"), Some("dev/"));
        assert_eq!(tilde_rest(""), None);
        assert_eq!(tilde_rest("src/"), None);
        assert_eq!(tilde_rest("~user/"), None);
    }

    #[test]
    fn query_paths_tilde_scans_home() {
        // `cd ~/` must complete against $HOME while keeping the typed `~/`
        // form in the candidate text.
        if dirs::home_dir().is_none() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let cands = query_paths("cd ~/", dir.path().to_str().unwrap(), 5);
        assert!(cands.iter().all(|c| c.text.starts_with("cd ~/")));
    }

    #[cfg(not(windows))]
    #[test]
    fn escape_roundtrip() {
        for name in ["plain", "with space", "quo'te", "a$(b)", "back\\slash"] {
            assert_eq!(unescape_component(&escape_component(name)), name);
        }
    }

    #[test]
    fn query_paths_case_sensitive_outranks_insensitive() {
        let dir = make_dir_with(&[("Apps", true), ("apple", true)]);
        let cwd = dir.path().to_str().unwrap();
        let cands = query_paths("cd ap", cwd, 10);
        let apple = cands.iter().find(|c| c.text == "cd apple/").unwrap();
        let apps = cands.iter().find(|c| c.text == "cd Apps/").unwrap();
        assert!(apple.score > apps.score);
    }
}
