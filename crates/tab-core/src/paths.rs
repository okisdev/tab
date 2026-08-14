use std::path::PathBuf;

pub fn log_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| dirs::home_dir().unwrap_or_default().join(".local/share"))
        .join("tab/logs")
}

pub fn log_file(component: &str) -> PathBuf {
    log_dir().join(format!("{component}.log"))
}

#[cfg(unix)]
pub fn runtime_dir() -> PathBuf {
    let uid = unsafe { libc::getuid() };
    if let Some(dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir).join(format!("tab-{uid}"));
        }
    }
    let tmpdir = std::env::var_os("TMPDIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| PathBuf::from("/tmp"));
    tmpdir.join(format!("tab-{uid}"))
}

#[cfg(windows)]
pub fn runtime_dir() -> PathBuf {
    dirs::cache_dir()
        .unwrap_or_else(|| dirs::data_local_dir().unwrap_or_default())
        .join("tab")
}

pub fn socket_file() -> PathBuf {
    runtime_dir().join("shell.sock")
}

/// XDG data home. Fish and pwsh follow the XDG spec on every unix including
/// macOS, so `dirs::data_dir()` (`~/Library/Application Support` there) would
/// point at files those shells never write.
#[cfg(not(windows))]
fn xdg_data_home(home: &std::path::Path) -> PathBuf {
    std::env::var_os("XDG_DATA_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
}

pub fn default_history_path(shell: &str) -> Option<PathBuf> {
    let home = dirs::home_dir()?;
    match shell {
        "zsh" => Some(home.join(".zsh_history")),
        "bash" => Some(home.join(".bash_history")),
        "fish" => {
            #[cfg(windows)]
            {
                dirs::data_dir().map(|d| d.join("fish/fish_history"))
            }
            #[cfg(not(windows))]
            {
                Some(xdg_data_home(&home).join("fish/fish_history"))
            }
        }
        "pwsh" => {
            #[cfg(windows)]
            {
                // pwsh 7 writes under Microsoft/PowerShell; only Windows
                // PowerShell 5.1 uses the Microsoft/Windows/PowerShell tree.
                let base = dirs::data_dir()?;
                let modern = base.join("Microsoft/PowerShell/PSReadLine/ConsoleHost_history.txt");
                let legacy =
                    base.join("Microsoft/Windows/PowerShell/PSReadLine/ConsoleHost_history.txt");
                Some(if !modern.exists() && legacy.exists() {
                    legacy
                } else {
                    modern
                })
            }
            #[cfg(not(windows))]
            {
                Some(xdg_data_home(&home).join("powershell/PSReadLine/ConsoleHost_history.txt"))
            }
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_file_lands_under_log_dir() {
        let p = log_file("daemon");
        assert!(p.starts_with(log_dir()));
        assert!(p.to_string_lossy().ends_with("daemon.log"));
    }

    #[test]
    fn socket_file_under_runtime_dir() {
        let p = socket_file();
        assert!(p.starts_with(runtime_dir()));
        assert!(p.to_string_lossy().ends_with("shell.sock"));
    }

    #[test]
    fn default_history_paths_known_shells() {
        for shell in &["zsh", "bash", "fish", "pwsh"] {
            let p = default_history_path(shell);
            assert!(p.is_some(), "{shell} should have a default path");
        }
    }

    #[test]
    fn default_history_unknown_shell() {
        assert!(default_history_path("tcsh").is_none());
        assert!(default_history_path("").is_none());
    }

    #[cfg(not(windows))]
    #[test]
    fn fish_and_pwsh_follow_xdg_not_platform_data_dir() {
        // Fish and pwsh write under XDG data home on every unix, macOS
        // included; `~/Library/Application Support` would never be read.
        for shell in ["fish", "pwsh"] {
            let p = default_history_path(shell).unwrap();
            let s = p.to_string_lossy().into_owned();
            assert!(!s.contains("Library/Application Support"), "{shell}: {s}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn runtime_dir_uses_tmpdir_when_no_xdg() {
        // Can't mutate process env safely in tests, but we can at least verify
        // the current-process runtime_dir is absolute (not relative like
        // "tab-501" from the earlier empty-XDG bug).
        let d = runtime_dir();
        assert!(d.is_absolute(), "runtime_dir must be absolute: {d:?}");
    }

    #[test]
    fn log_dir_is_absolute() {
        assert!(log_dir().is_absolute());
    }
}
