use anyhow::Result;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{RwLock, Semaphore};

use interprocess::local_socket::tokio::prelude::*;
use tab_core::{ipc, Config, QueryRequest};
use tab_history::HistoryWatcher;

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

pub struct DaemonState {
    pub history: Arc<tab_history::HistoryIndex>,
    pub config: Arc<Config>,
}

pub async fn run() -> Result<()> {
    let config = Config::load();
    let (watcher, history) = HistoryWatcher::new(&config)?;

    let state = Arc::new(RwLock::new(DaemonState {
        history: Arc::new(history),
        config: Arc::new(config),
    }));

    // Reload loop: refresh config + index on disk changes, rebuilding the
    // watcher when the configured source set itself changes.
    let reload_state = Arc::clone(&state);
    tokio::spawn(async move {
        let mut watcher = watcher;
        let mut interval = tokio::time::interval(Duration::from_secs(2));
        loop {
            interval.tick().await;

            let new_config = Config::load();
            let new_index = if watcher.sources_changed(&new_config) {
                match HistoryWatcher::new(&new_config) {
                    Ok((w, idx)) => {
                        tracing::info!("history sources changed; watcher rebuilt");
                        watcher = w;
                        Some(idx)
                    }
                    Err(e) => {
                        tracing::warn!("watcher rebuild failed: {e}");
                        watcher.check_reload(&new_config)
                    }
                }
            } else {
                watcher.check_reload(&new_config)
            };
            let mut guard = reload_state.write().await;
            if let Some(idx) = new_index {
                guard.history = Arc::new(idx);
            }
            guard.config = Arc::new(new_config);
        }
    });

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

                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    let _permit = permit;
                    if let Err(e) = handle_connection(stream, state).await {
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

async fn handle_connection<S>(stream: S, state: Arc<RwLock<DaemonState>>) -> Result<()>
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

        // Snapshot under read lock, release before CPU-heavy query so
        // concurrent clients aren't serialised.
        let (history, config) = {
            let guard = state.read().await;
            (Arc::clone(&guard.history), Arc::clone(&guard.config))
        };

        let resp = crate::query::handle(req, &history, &config);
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
