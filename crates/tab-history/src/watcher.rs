use std::collections::HashSet;
use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::mpsc;

use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use tab_core::Config;

use crate::scorer::HistoryIndex;
use crate::source::{configured_sources, load_all, ShellKind};

/// Watches every configured history file and rebuilds the index on changes.
pub struct HistoryWatcher {
    watcher: RecommendedWatcher,
    rx: mpsc::Receiver<()>,
    watched_paths: Vec<PathBuf>,
    configured: Vec<(ShellKind, PathBuf)>,
    pending_parents: Vec<PathBuf>,
}

impl HistoryWatcher {
    pub fn new(config: &Config) -> anyhow::Result<(Self, HistoryIndex)> {
        let entries = load_all(config);
        let index = HistoryIndex::from_entries(&entries);
        tracing::info!("indexed {} history entries", index.entry_count());

        let (tx, rx) = mpsc::channel();

        // Watching parent directories (below) means events arrive for every
        // file in them — $HOME is one of those directories, so unfiltered
        // events would reparse all history files whenever any dotfile
        // changes. Match by file name: symlinked prefixes (macOS /var vs
        // /private/var) make full-path comparison unreliable.
        let sources = configured_sources(config);
        let watched_names: HashSet<OsString> = sources
            .iter()
            .filter_map(|(_, p)| p.file_name().map(|n| n.to_os_string()))
            .collect();

        let mut watcher = notify::recommended_watcher(move |res: Result<Event, _>| {
            if let Ok(event) = res {
                // A rescan flag means the backend dropped events; reload
                // unconditionally rather than staying stale.
                let relevant = event.need_rescan()
                    || (matches!(
                        event.kind,
                        EventKind::Modify(_) | EventKind::Create(_) | EventKind::Remove(_)
                    ) && event
                        .paths
                        .iter()
                        .any(|p| p.file_name().is_some_and(|n| watched_names.contains(n))));
                if relevant {
                    let _ = tx.send(());
                }
            }
        })?;

        // Watch the *parent* directory of every configured history path —
        // including those that don't yet exist — so later creation triggers
        // a reload without daemon restart.
        let mut watched: Vec<PathBuf> = Vec::new();
        let mut pending_parents: Vec<PathBuf> = Vec::new();
        for (_, path) in &sources {
            if let Some(parent) = path.parent() {
                if watched.iter().any(|p| p == parent)
                    || pending_parents.iter().any(|p| p == parent)
                {
                    continue;
                }
                match watcher.watch(parent, RecursiveMode::NonRecursive) {
                    Ok(()) => watched.push(parent.to_path_buf()),
                    Err(e) => {
                        // Usually the parent doesn't exist yet; retried on
                        // every check_reload so a later `mkdir` still gets
                        // its history file watched without a restart.
                        tracing::debug!("watch {parent:?} deferred: {e}");
                        pending_parents.push(parent.to_path_buf());
                    }
                }
            }
        }

        let watched_paths: Vec<PathBuf> = sources.iter().map(|(_, p)| p.clone()).collect();

        Ok((
            HistoryWatcher {
                watcher,
                rx,
                watched_paths,
                configured: sources,
                pending_parents,
            },
            index,
        ))
    }

    /// True when the configured source set differs from the one this watcher
    /// was built for; the caller should rebuild the watcher.
    pub fn sources_changed(&self, config: &Config) -> bool {
        configured_sources(config) != self.configured
    }

    /// Drain pending events and rebuild if any file we care about changed.
    pub fn check_reload(&mut self, config: &Config) -> Option<HistoryIndex> {
        let watcher = &mut self.watcher;
        self.pending_parents
            .retain(|parent| watcher.watch(parent, RecursiveMode::NonRecursive).is_err());

        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        if !changed {
            return None;
        }
        let entries = load_all(config);
        tracing::info!("reloaded history, {} entries", entries.len());
        Some(HistoryIndex::from_entries(&entries))
    }

    pub fn watched(&self) -> &[PathBuf] {
        &self.watched_paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tab_core::config::{CompletionConfig, HistoryConfig, LogConfig};

    fn empty_config() -> Config {
        Config {
            completion: CompletionConfig::default(),
            log: LogConfig::default(),
            history: HistoryConfig {
                sources: vec![], // no sources → no files watched
                ..HistoryConfig::default()
            },
        }
    }

    #[test]
    fn new_with_no_sources_builds_empty_index() {
        let (watcher, index) = HistoryWatcher::new(&empty_config()).expect("watcher");
        assert_eq!(index.entry_count(), 0);
        assert!(watcher.watched().is_empty());
    }

    #[test]
    fn new_with_tempfile_source_builds_non_empty_index() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        let mut f = std::fs::File::create(&hist).unwrap();
        writeln!(f, ": 1700000000:0;ls -la").unwrap();
        writeln!(f, ": 1700000100:0;cd /tmp").unwrap();
        drop(f);

        let config = Config {
            completion: CompletionConfig::default(),
            log: LogConfig::default(),
            history: HistoryConfig {
                sources: vec!["zsh".into()],
                zsh_path: Some(hist),
                ..HistoryConfig::default()
            },
        };

        let (_watcher, index) = HistoryWatcher::new(&config).expect("watcher");
        assert_eq!(index.entry_count(), 2);
    }

    #[test]
    fn check_reload_returns_none_without_changes() {
        let (mut watcher, _index) = HistoryWatcher::new(&empty_config()).unwrap();
        let reloaded = watcher.check_reload(&empty_config());
        assert!(reloaded.is_none());
    }

    #[test]
    fn sources_changed_detects_config_edits() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;a\n").unwrap();
        let config = zsh_config(hist);
        let (watcher, _) = HistoryWatcher::new(&config).unwrap();

        assert!(!watcher.sources_changed(&config));
        let other = zsh_config(dir.path().join("elsewhere"));
        assert!(watcher.sources_changed(&other));
    }

    fn zsh_config(path: PathBuf) -> Config {
        Config {
            completion: CompletionConfig::default(),
            log: LogConfig::default(),
            history: HistoryConfig {
                sources: vec!["zsh".into()],
                zsh_path: Some(path),
                ..HistoryConfig::default()
            },
        }
    }

    // poll up to ~3s to absorb fsevents/inotify latency.
    fn wait_for_reload(watcher: &mut HistoryWatcher, config: &Config) -> Option<HistoryIndex> {
        for _ in 0..30 {
            if let Some(idx) = watcher.check_reload(config) {
                return Some(idx);
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        None
    }

    #[test]
    fn reload_on_append() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        let mut f = std::fs::File::create(&hist).unwrap();
        writeln!(f, ": 1700000000:0;ls").unwrap();
        drop(f);

        let config = zsh_config(hist.clone());
        let (mut watcher, index) = HistoryWatcher::new(&config).unwrap();
        assert_eq!(index.entry_count(), 1);

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&hist)
            .unwrap();
        writeln!(f, ": 1700000100:0;pwd").unwrap();
        drop(f);

        let idx = wait_for_reload(&mut watcher, &config).expect("append should trigger reload");
        assert_eq!(idx.entry_count(), 2);
    }

    #[test]
    fn reload_on_atomic_replace() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;old\n").unwrap();

        let config = zsh_config(hist.clone());
        let (mut watcher, index) = HistoryWatcher::new(&config).unwrap();
        assert_eq!(index.entry_count(), 1);

        let tmp = dir.path().join("hist.tmp");
        std::fs::write(&tmp, ": 1:0;old\n: 2:0;fresh\n: 3:0;more\n").unwrap();
        std::fs::rename(&tmp, &hist).unwrap();

        let idx = wait_for_reload(&mut watcher, &config).expect("rename should trigger reload");
        assert_eq!(idx.entry_count(), 3);
    }

    #[test]
    fn reload_on_truncate() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;a\n: 2:0;b\n: 3:0;c\n").unwrap();

        let config = zsh_config(hist.clone());
        let (mut watcher, index) = HistoryWatcher::new(&config).unwrap();
        assert_eq!(index.entry_count(), 3);

        // open w/ truncate (equivalent to `echo > hist`)
        std::fs::File::create(&hist).unwrap();

        let idx = wait_for_reload(&mut watcher, &config).expect("truncate should trigger reload");
        assert_eq!(idx.entry_count(), 0);
    }

    #[test]
    fn reload_on_delete_then_recreate() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;a\n").unwrap();

        let config = zsh_config(hist.clone());
        let (mut watcher, index) = HistoryWatcher::new(&config).unwrap();
        assert_eq!(index.entry_count(), 1);

        std::fs::remove_file(&hist).unwrap();
        let removed = wait_for_reload(&mut watcher, &config);
        assert!(removed.is_some(), "rm should trigger reload");
        assert_eq!(removed.unwrap().entry_count(), 0);

        std::fs::write(&hist, ": 1:0;a\n: 2:0;b\n").unwrap();
        let recreated = wait_for_reload(&mut watcher, &config)
            .expect("recreate under same parent dir should still fire");
        assert_eq!(recreated.entry_count(), 2);
    }

    #[test]
    fn rapid_writes_coalesce_into_single_reload() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, "").unwrap();

        let config = zsh_config(hist.clone());
        let (mut watcher, _) = HistoryWatcher::new(&config).unwrap();

        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&hist)
            .unwrap();
        for i in 0..20 {
            writeln!(f, ": {}:0;cmd{}", 1_700_000_000 + i, i).unwrap();
        }
        drop(f);

        let idx = wait_for_reload(&mut watcher, &config).expect("reload");
        assert_eq!(idx.entry_count(), 20);
        // drain-all pattern: no extra reload queued after first check returned Some.
        assert!(watcher.check_reload(&config).is_none());
    }
}
