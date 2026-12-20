//! Unprivileged `systemd --user` HyperClix daemon (`hyperclixd`, D1 architecture).
//!
//! Owns account identity, active Lyra session & link upgrades, clipboard sync,
//! MiShare send/receive, relay monitor, apps list, and screen/camera protocol
//! handles. Streams raw MPEG-TS / H.264 / HEVC video to frontends over Unix
//! `socketpair` `OwnedFd` passed via Session D-Bus (`xyz.zeroform.HyperClix.Daemon`).

mod clipboard;
mod dbus;
mod i18n;
mod media;
mod notify;
mod state;
mod tray;

use anyhow::{Context, Result, ensure};
use clap::Parser;
use hyperclix_core::AccountStore;
use hyperclix_ipc::{
    DAEMON_BUS_NAME, DAEMON_OBJECT_PATH, LogEntryDto,
    logging::{self, LogInitOptions},
    paths,
};
use state::{DaemonState, HyperClixDaemon};
use std::{
    collections::VecDeque,
    path::PathBuf,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};
use tokio::sync::{Mutex, mpsc};
use zbus::Connection;

const MAX_LOG_BUFFER: usize = 1000;
const LOG_CHANNEL_CAPACITY: usize = 1024;
const LOG_BATCH_LIMIT: usize = 64;

#[derive(Debug, Parser)]
#[command(
    name = "hyperclixd",
    version,
    about = "HyperClix unprivileged user session daemon (xyz.zeroform.HyperClix.Daemon)"
)]
struct Cli {
    /// Override log directory (defaults to XDG state dir `logs/`).
    #[arg(long)]
    log_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    ensure!(
        unsafe { libc::geteuid() } != 0,
        "hyperclixd must not run as root; run as a regular user or systemd --user service"
    );

    let log_dir = cli.log_dir.unwrap_or_else(paths::logs_dir);
    let log_buffer = Arc::new(StdMutex::new(VecDeque::<LogEntryDto>::with_capacity(
        MAX_LOG_BUFFER,
    )));
    let (log_tx, mut log_rx) = mpsc::channel::<LogEntryDto>(LOG_CHANNEL_CAPACITY);
    let sink_buf = log_buffer.clone();
    let _log_path = logging::init(LogInitOptions {
        directory: log_dir,
        file_prefix: "app-",
        keep_files: 10,
        extra_silence: "",
        sink: Some(Arc::new(move |record| {
            let entry = LogEntryDto {
                ts_ms: record.ts_ms,
                level: record.level,
                source: "daemon".into(),
                target: record.target,
                message: record.message,
            };
            if let Ok(mut buf) = sink_buf.lock() {
                if buf.len() >= MAX_LOG_BUFFER {
                    buf.pop_front();
                }
                buf.push_back(entry.clone());
            }
            let _ = log_tx.try_send(entry);
        })),
    })?;
    tracing::info!(
        target: "app",
        application = "hyperclixd",
        version = env!("CARGO_PKG_VERSION"),
        pid = std::process::id(),
        "HyperClix started"
    );

    let bus = Connection::session()
        .await
        .context("failed to connect to Session D-Bus")?;
    let initial_account = match AccountStore::default_store().load_active().await {
        Ok(Some((record, account))) => {
            tracing::info!(
                "[hyperclixd] auto-loaded active account {} (short_id={})",
                record.id,
                account.short_id()
            );
            Some(account)
        }
        Ok(None) => None,
        Err(err) => {
            tracing::warn!("[hyperclixd] active account auto-load skipped: {err:#}");
            None
        }
    };
    let (mut daemon_state, mut shutdown_rx) = DaemonState::new(initial_account);
    daemon_state.log_buffer = log_buffer;
    let daemon = HyperClixDaemon {
        state: Arc::new(Mutex::new(daemon_state)),
        bus: bus.clone(),
    };
    bus.object_server()
        .at(DAEMON_OBJECT_PATH, daemon.clone())
        .await
        .context("failed to register hyperclixd D-Bus object")?;
    bus.request_name(DAEMON_BUS_NAME)
        .await
        .with_context(|| format!("failed to acquire Session D-Bus name {DAEMON_BUS_NAME}"))?;

    let log_daemon = daemon.clone();
    tokio::spawn(async move {
        let mut batch = Vec::with_capacity(LOG_BATCH_LIMIT);
        while let Some(first) = log_rx.recv().await {
            batch.push(first);
            while batch.len() < LOG_BATCH_LIMIT
                && let Ok(more) = log_rx.try_recv()
            {
                batch.push(more);
            }
            let saturated = if batch.len() < LOG_BATCH_LIMIT {
                tokio::time::sleep(Duration::from_millis(100)).await;
                while batch.len() < LOG_BATCH_LIMIT
                    && let Ok(more) = log_rx.try_recv()
                {
                    batch.push(more);
                }
                false
            } else {
                true
            };
            if let Some(em) = log_daemon.emitter()
                && let Ok(json) = serde_json::to_string(&batch)
            {
                let _ = HyperClixDaemon::logs_emitted(&em, &json).await;
            }
            batch.clear();
            if saturated {
                tokio::task::yield_now().await;
            }
        }
    });

    if let Some(handle) = tray::HyperClixTray::spawn(daemon.clone()).await {
        daemon.state.lock().await.tray = Some(handle);
    }

    tracing::info!(
        "[hyperclixd] online on Session D-Bus name={DAEMON_BUS_NAME} path={DAEMON_OBJECT_PATH}"
    );
    daemon.spawn_startup_reconnect();

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = async {
            match &mut sigterm {
                Some(sig) => { sig.recv().await; }
                None => std::future::pending::<()>().await,
            }
        } => {}
        _ = shutdown_rx.wait_for(|stop| *stop) => {}
    }

    tracing::info!("[hyperclixd] shutting down gracefully");
    let tray = daemon.state.lock().await.tray.take();
    if let Some(tray) = tray {
        tray.shutdown().await;
    }
    daemon.cleanup_login().await;
    daemon.teardown_all_sessions().await;
    let hub = daemon.state.lock().await.clipboard_hub.take();
    if let Some(hub) = hub {
        hub.shutdown().await;
    }
    Ok(())
}
