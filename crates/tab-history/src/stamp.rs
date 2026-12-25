use std::path::{Path, PathBuf};
use std::time::SystemTime;

use tab_core::config::config_path;
use tab_core::Config;

use crate::source::configured_sources;

/// Size and modification time of the config file and of every configured
/// history file, including the ones that don't exist yet. Two stamps differ
/// once any of those files was written, replaced, created or removed.
#[derive(Debug, PartialEq, Eq)]
pub struct Stamp(Vec<(PathBuf, Option<(SystemTime, u64)>)>);

impl Stamp {
    pub fn read(config: &Config) -> Self {
        let sources = configured_sources(config).into_iter().map(|(_, path)| path);
        Self(
            std::iter::once(config_path())
                .chain(sources)
                .map(|path| {
                    let state = file_state(&path);
                    (path, state)
                })
                .collect(),
        )
    }
}

fn file_state(path: &Path) -> Option<(SystemTime, u64)> {
    let meta = std::fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tab_core::config::HistoryConfig;

    fn zsh_config(path: &Path) -> Config {
        Config {
            history: HistoryConfig {
                sources: vec!["zsh".into()],
                zsh_path: Some(path.to_path_buf()),
                ..HistoryConfig::default()
            },
            ..Config::default()
        }
    }

    #[test]
    fn unchanged_files_keep_their_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;a\n").unwrap();
        let config = zsh_config(&hist);

        assert_eq!(Stamp::read(&config), Stamp::read(&config));
    }

    #[test]
    fn every_kind_of_change_moves_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("missing/hist");
        let config = zsh_config(&hist);
        let mut last = Stamp::read(&config);
        let mut moved = |what: &str| {
            let now = Stamp::read(&config);
            assert_ne!(now, last, "{what}");
            last = now;
        };

        std::fs::create_dir(hist.parent().unwrap()).unwrap();
        std::fs::write(&hist, ": 1:0;a\n").unwrap();
        moved("created with its folder");

        let mut file = std::fs::OpenOptions::new()
            .append(true)
            .open(&hist)
            .unwrap();
        writeln!(file, ": 2:0;b").unwrap();
        moved("appended");

        let tmp = hist.with_extension("tmp");
        std::fs::write(&tmp, ": 1:0;a\n: 2:0;b\n: 3:0;c\n").unwrap();
        std::fs::rename(&tmp, &hist).unwrap();
        moved("replaced");

        std::fs::File::create(&hist).unwrap();
        moved("truncated");

        std::fs::remove_file(&hist).unwrap();
        moved("removed");
    }

    #[test]
    fn another_source_moves_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        assert_ne!(
            Stamp::read(&zsh_config(&dir.path().join("a"))),
            Stamp::read(&zsh_config(&dir.path().join("b")))
        );
    }
}
