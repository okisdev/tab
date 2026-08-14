use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::PathBuf;
use std::sync::Mutex;

use tracing_subscriber::EnvFilter;

use crate::paths::{log_dir, log_file};
use crate::Config;

const MAX_LOG_SIZE: u64 = 5 * 1024 * 1024;

/// Initialize file-based logging for a component.
///
/// Level priority: `TAB_LOG` env var > `[log] level` in config.toml > `default_level`.
pub fn init(component: &str, default_level: &str) {
    let dir = log_dir();
    let _ = fs::create_dir_all(&dir);

    let writer = match RotatingFileWriter::open(log_file(component)) {
        Ok(w) => w,
        Err(_) => return,
    };

    let filter = EnvFilter::try_from_env("TAB_LOG")
        .unwrap_or_else(|_| EnvFilter::new(resolve_level(default_level)));

    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(Mutex::new(writer))
        .with_ansi(false)
        .with_target(true)
        .init();
}

fn resolve_level(default: &str) -> String {
    let config = Config::load();
    if !config.log.level.is_empty() {
        return config.log.level;
    }
    default.to_string()
}

/// Append writer that rotates the file it writes to. Rotation happens inside
/// the writer (rename to `<name>.old`, reopen) so a long-lived process starts
/// a fresh file instead of following the renamed inode forever. Several
/// processes may share one log file; a writer whose fd no longer matches the
/// path (someone else already rotated) reopens instead of rotating again.
struct RotatingFileWriter {
    path: PathBuf,
    file: File,
    written: u64,
}

impl RotatingFileWriter {
    fn open(path: PathBuf) -> io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        let written = file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(Self {
            path,
            file,
            written,
        })
    }

    fn reopen(&mut self) -> io::Result<()> {
        self.file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        self.written = self.file.metadata().map(|m| m.len()).unwrap_or(0);
        Ok(())
    }

    #[cfg(unix)]
    fn fd_still_at_path(&self) -> bool {
        use std::os::unix::fs::MetadataExt;
        match (self.file.metadata(), fs::metadata(&self.path)) {
            (Ok(a), Ok(b)) => a.ino() == b.ino() && a.dev() == b.dev(),
            _ => false,
        }
    }

    #[cfg(not(unix))]
    fn fd_still_at_path(&self) -> bool {
        true
    }

    fn rotate_if_needed(&mut self) {
        if self.written <= MAX_LOG_SIZE {
            return;
        }
        if self.fd_still_at_path() {
            let _ = fs::rename(&self.path, self.path.with_extension("log.old"));
        }
        let _ = self.reopen();
    }
}

impl io::Write for RotatingFileWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.rotate_if_needed();
        let n = self.file.write(buf)?;
        self.written += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn resolve_level_is_never_empty() {
        // Whatever the real config says, callers always get a usable level.
        assert!(!resolve_level("warn").is_empty());
    }

    #[test]
    fn writer_appends_below_threshold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log = tmp.path().join("small.log");
        let mut w = RotatingFileWriter::open(log.clone()).unwrap();
        w.write_all(b"hello\n").unwrap();
        w.flush().unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap(), "hello\n");
        assert!(!log.with_extension("log.old").exists());
    }

    #[test]
    fn writer_rotates_once_over_threshold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log = tmp.path().join("big.log");
        std::fs::write(&log, vec![b'x'; (MAX_LOG_SIZE + 100) as usize]).unwrap();

        let mut w = RotatingFileWriter::open(log.clone()).unwrap();
        w.write_all(b"after rotation\n").unwrap();
        w.flush().unwrap();

        let old = log.with_extension("log.old");
        assert!(old.exists(), "{old:?} should hold the rotated content");
        assert_eq!(
            std::fs::read_to_string(&log).unwrap(),
            "after rotation\n",
            "new file starts fresh"
        );
    }

    #[test]
    fn writer_reopens_when_another_process_rotated() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let log = tmp.path().join("shared.log");
        let mut w = RotatingFileWriter::open(log.clone()).unwrap();
        w.write_all(&vec![b'x'; (MAX_LOG_SIZE + 1) as usize])
            .unwrap();

        // Simulate a sibling process rotating the file away.
        std::fs::rename(&log, log.with_extension("log.old")).unwrap();

        w.write_all(b"fresh\n").unwrap();
        w.flush().unwrap();
        assert!(
            std::fs::read_to_string(&log).unwrap().ends_with("fresh\n"),
            "writer must land on the new file at the path, not the renamed inode"
        );
    }
}
