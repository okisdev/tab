use anyhow::Result;
use std::sync::{Arc, PoisonError, RwLock};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

use interprocess::local_socket::tokio::prelude::*;
use tab_core::{ipc, Config, QueryRequest};
use tab_history::{load_all, HistoryIndex, Stamp};

/// Maximum bytes read from a single client request line. Above this we drop
/// the connection — either a runaway client or an attacker.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// Soft cap on the user's `buffer` query string. Anything longer is truncated
/// to protect the scorer from O(N*M) blowup.
const MAX_BUFFER_CHARS: usize = 2048;

/// Max concurrent client connections. A misbehaving shell can't block everyone.
const MAX_CONCURRENT_CONNECTIONS: usize = 64;

/// Deadline for writing a response. A client that stops reading must not pin
/// its connection permit forever. Reads have no idle deadline: hook
/// coprocesses hold one connection for the whole shell session and are idle
/// whenever the user isn't typing.
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);

/// One reading of the config and every history file it names.
struct Loaded {
    stamp: Stamp,
    config: Config,
    history: HistoryIndex,
}

impl Loaded {
    fn read(config: Config) -> Self {
        // Stamped before parsing, so a write in between reads as a change.
        let stamp = Stamp::read(&config);
        let entries = load_all(&config);
        tracing::debug!("indexed {} history entries", entries.len());
        Self {
            stamp,
            history: HistoryIndex::from_entries(&entries),
            config,
        }
    }
}

struct Daemon {
    loaded: RwLock<Arc<Loaded>>,
    reloading: Arc<Semaphore>,
}

impl Daemon {
    fn new(config: Config) -> Arc<Self> {
        Arc::new(Self {
            loaded: RwLock::new(Arc::new(Loaded::read(config))),
            reloading: Arc::new(Semaphore::new(1)),
        })
    }

    fn loaded(&self) -> Arc<Loaded> {
        Arc::clone(&self.loaded.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Starts a reload when a file changed since `loaded` was read. Checking
    /// on each query lets an idle daemon sleep, and the query that notices a
    /// change is answered from the old index instead of waiting for the parse.
    fn refresh(
        self: &Arc<Self>,
        loaded: &Loaded,
        load: impl FnOnce() -> Config + Send + 'static,
    ) -> Option<JoinHandle<()>> {
        if Stamp::read(&loaded.config) == loaded.stamp {
            return None;
        }
        let permit = Arc::clone(&self.reloading).try_acquire_owned().ok()?;
        let daemon = Arc::clone(self);
        Some(tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let next = Arc::new(Loaded::read(load()));
            *daemon
                .loaded
                .write()
                .unwrap_or_else(PoisonError::into_inner) = next;
        }))
    }
}

pub async fn run() -> Result<()> {
    let daemon = Daemon::new(Config::load());

    let listener = ipc::prepare_listener()?;
    tracing::info!("listening on local socket");

    let sem = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    let shutdown = shutdown_signal();
    tokio::pin!(shutdown);

    let mut accept_fail_streak = 0u32;
    let mut accept_backoff = Duration::from_millis(50);

    loop {
        tokio::select! {
            _ = &mut shutdown => {
                tracing::info!("shutdown signal received; exiting");
                return Ok(());
            }
            result = listener.accept() => {
                let stream = match result {
                    Ok(s) => {
                        accept_fail_streak = 0;
                        accept_backoff = Duration::from_millis(50);
                        s
                    }
                    Err(e) => {
                        accept_fail_streak += 1;
                        tracing::error!("accept error #{accept_fail_streak}: {e}");
                        if accept_fail_streak > 50 {
                            anyhow::bail!("too many accept errors, exiting");
                        }
                        #[expect(
                            clippy::disallowed_methods,
                            reason = "backs off a failing accept, which has no event to wait for"
                        )]
                        tokio::time::sleep(accept_backoff).await;
                        accept_backoff = (accept_backoff * 2).min(Duration::from_secs(5));
                        continue;
                    }
                };

                let permit = match sem.clone().try_acquire_owned() {
                    Ok(p) => p,
                    Err(_) => {
                        tracing::warn!("connection cap {MAX_CONCURRENT_CONNECTIONS} hit; dropping new client");
                        drop(stream);
                        continue;
                    }
                };

                let daemon = Arc::clone(&daemon);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_connection(stream, daemon).await {
                        tracing::debug!("connection ended: {e}");
                    }
                });
            }
        }
    }
}

/// Await Ctrl-C on any platform + SIGTERM on Unix.
#[cfg(unix)]
async fn shutdown_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(_) => {
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(not(unix))]
async fn shutdown_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

async fn handle_connection<S>(stream: S, daemon: Arc<Daemon>) -> Result<()>
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (reader, mut writer) = tokio::io::split(stream);
    let mut reader = BufReader::new(reader);
    let mut line = Vec::<u8>::new();

    tracing::debug!("new connection");

    loop {
        line.clear();
        // `take` caps how much a single line can pull into memory; a plain
        // `read_until` would buffer an endless newline-free stream in full
        // before the length check ever ran.
        let mut limited = reader.take((MAX_REQUEST_BYTES + 1) as u64);
        let n = match limited.read_until(b'\n', &mut line).await {
            Ok(n) => n,
            Err(e) => return Err(e.into()),
        };
        reader = limited.into_inner();

        if n == 0 {
            break;
        }
        if line.len() > MAX_REQUEST_BYTES {
            tracing::warn!("request exceeded {MAX_REQUEST_BYTES} bytes, dropping connection");
            return Ok(());
        }

        let text = match std::str::from_utf8(&line) {
            Ok(s) => s.trim(),
            Err(_) => {
                tracing::warn!("non-UTF8 request, dropping line");
                continue;
            }
        };

        let mut req: QueryRequest = match serde_json::from_str(text) {
            Ok(r) => r,
            Err(e) => {
                tracing::warn!("invalid request: {e}");
                continue;
            }
        };

        // Clamp buffer length: nothing the scorer can meaningfully use is
        // longer than a few hundred chars, and a huge buffer is a blowup vector.
        if req.buffer.chars().count() > MAX_BUFFER_CHARS {
            let truncated: String = req.buffer.chars().take(MAX_BUFFER_CHARS).collect();
            req.buffer = truncated;
        }

        let loaded = daemon.loaded();
        daemon.refresh(&loaded, Config::load);

        let resp = crate::query::handle(req, &loaded.history, &loaded.config);
        let mut json = serde_json::to_string(&resp)?;
        json.push('\n');
        let write = async {
            writer.write_all(json.as_bytes()).await?;
            writer.flush().await
        };
        match tokio::time::timeout(WRITE_TIMEOUT, write).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => {
                tracing::debug!("write timeout, dropping connection");
                return Ok(());
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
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

    #[tokio::test]
    async fn a_query_reloads_only_what_changed() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        std::fs::write(&hist, ": 1:0;a\n").unwrap();
        let config = zsh_config(&hist);
        let daemon = Daemon::new(config.clone());

        let loaded = daemon.loaded();
        assert_eq!(loaded.history.entry_count(), 1);
        assert!(daemon.refresh(&loaded, Config::default).is_none());

        std::fs::write(&hist, ": 1:0;a\n: 2:0;b\n").unwrap();
        let again = config.clone();
        let reload = daemon.refresh(&loaded, move || again);
        reload.expect("the file changed").await.unwrap();

        let loaded = daemon.loaded();
        assert_eq!(loaded.history.entry_count(), 2);
        assert!(daemon.refresh(&loaded, Config::default).is_none());
    }

    #[tokio::test]
    async fn one_reload_runs_at_a_time() {
        let dir = tempfile::tempdir().unwrap();
        let hist = dir.path().join("hist");
        let daemon = Daemon::new(zsh_config(&hist));
        let loaded = daemon.loaded();
        std::fs::write(&hist, ": 1:0;a\n").unwrap();

        let running = Arc::clone(&daemon.reloading).try_acquire_owned().unwrap();
        assert!(daemon.refresh(&loaded, Config::default).is_none());
        drop(running);
        assert!(daemon.refresh(&loaded, Config::default).is_some());
    }
}
