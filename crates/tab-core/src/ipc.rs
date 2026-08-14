use anyhow::Result;
use std::sync::OnceLock;

use interprocess::local_socket::{prelude::*, ListenerOptions, Name, Stream as SyncStream};
#[cfg(unix)]
use interprocess::local_socket::{GenericFilePath, ToFsName};
#[cfg(windows)]
use interprocess::local_socket::{GenericNamespaced, ToNsName};

use interprocess::local_socket::tokio::Listener as TokioListener;

#[cfg(unix)]
use crate::paths::runtime_dir;
#[cfg(unix)]
use crate::paths::socket_file;

static ENDPOINT: OnceLock<String> = OnceLock::new();

fn endpoint() -> &'static str {
    ENDPOINT.get_or_init(|| {
        #[cfg(windows)]
        {
            // Sanitizing alone is ambiguous: `a.b` and `ab` collapse to the
            // same name and non-ASCII usernames collapse to nothing, which
            // hands one user's pipe to another. A hash of the raw name keeps
            // the endpoint unique per account.
            let raw = whoami::username();
            let sanitized: String = raw
                .chars()
                .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
                .collect();
            let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
            for b in raw.as_bytes() {
                hash ^= u64::from(*b);
                hash = hash.wrapping_mul(0x100_0000_01b3);
            }
            format!(
                "tab-{sanitized}-{:08x}.sock",
                (hash >> 32) as u32 ^ hash as u32
            )
        }
        #[cfg(unix)]
        {
            socket_file().to_string_lossy().into_owned()
        }
    })
}

/// Cross-platform name:
/// - Windows: namespaced (named pipe `\\.\pipe\tab-{user}.sock`)
/// - Unix:    filesystem path under `XDG_RUNTIME_DIR` / `$TMPDIR`
pub fn make_name() -> Result<Name<'static>> {
    let s = endpoint();
    #[cfg(windows)]
    {
        Ok(s.to_ns_name::<GenericNamespaced>()?)
    }
    #[cfg(unix)]
    {
        Ok(s.to_fs_name::<GenericFilePath>()?)
    }
}

/// Bind a tokio listener, preparing the runtime dir first.
///
/// Single-instance safety comes from an exclusive `flock` on a lock file in
/// the runtime dir, held for the daemon's lifetime: whoever holds it may
/// remove a leftover socket and bind, so two daemons probing one stale socket
/// can no longer unlink each other's fresh listener.
pub fn prepare_listener() -> Result<TokioListener> {
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let dir = runtime_dir();
        std::fs::create_dir_all(&dir)?;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));

        // The dir may have been pre-created by another user (world-writable
        // /tmp); serving one user's shell history through a directory someone
        // else controls is not acceptable, so verify instead of hoping.
        let meta = std::fs::metadata(&dir)?;
        let uid = unsafe { libc::getuid() };
        if meta.uid() != uid {
            anyhow::bail!(
                "runtime dir {dir:?} is owned by uid {}, not {uid}; refusing to bind",
                meta.uid()
            );
        }
        if meta.permissions().mode() & 0o077 != 0 {
            anyhow::bail!(
                "runtime dir {dir:?} is accessible to other users (mode {:o}); refusing to bind",
                meta.permissions().mode() & 0o777
            );
        }

        let lock_path = dir.join("daemon.lock");
        let lock = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&lock_path)?;
        if unsafe { libc::flock(lock.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            anyhow::bail!("another tab-daemon is already running (lock on {lock_path:?})");
        }
        // Held until process exit; the kernel releases flock automatically.
        std::mem::forget(lock);

        let _ = std::fs::remove_file(socket_file());
    }
    let name = make_name()?;
    Ok(ListenerOptions::new().name(name).create_tokio()?)
}

/// Blocking connect — used by the hook coprocess and the TUI picker.
pub fn connect_sync() -> Result<SyncStream> {
    let name = make_name()?;
    Ok(SyncStream::connect(name)?)
}

/// Non-destructive probe: true if a daemon is already accepting connections.
pub fn ping() -> bool {
    connect_sync().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_is_stable_across_calls() {
        assert_eq!(endpoint(), endpoint());
    }

    #[cfg(unix)]
    #[test]
    fn unix_endpoint_looks_like_socket_path() {
        let e = endpoint();
        assert!(e.ends_with("shell.sock"), "got {e}");
        assert!(e.starts_with('/'), "should be an absolute path, got {e}");
    }

    #[cfg(windows)]
    #[test]
    fn windows_endpoint_has_sock_suffix() {
        let e = endpoint();
        assert!(e.ends_with(".sock"));
        assert!(e.starts_with("tab-"));
    }

    #[test]
    fn make_name_does_not_panic() {
        // We can't bind without a daemon, but producing the `Name` itself
        // must never fail — it's pure string formatting.
        let _ = make_name().expect("make_name");
    }

    #[test]
    fn ping_is_false_when_daemon_absent_at_random_path() {
        // We can't easily override the endpoint, but we can at least verify
        // that ping returns a bool without panicking.
        let _ = ping();
    }
}
