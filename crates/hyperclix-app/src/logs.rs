//! Non-blocking daily files and a bounded in-memory view of the same tracing events.
use crate::{actor::ToastKind, state::Environment, sys};
use anyhow::Result;
use hyperclix_core::{WifiCapabilities, paths};
use std::{
    collections::VecDeque,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use sysinfo::{CpuRefreshKind, MemoryRefreshKind, Product, RefreshKind, System};
use tracing::level_filters::LevelFilter;
use tracing_appender::{
    non_blocking::WorkerGuard,
    rolling::{RollingFileAppender, Rotation},
};
use tracing_subscriber::{
    Registry, filter::Targets, fmt::writer::MakeWriterExt, prelude::*, reload,
};

type Lines = Arc<Mutex<VecDeque<String>>>;

#[derive(Clone)]
pub struct LogReader {
    lines: Lines,
    revision: Arc<AtomicU64>,
}

impl LogReader {
    pub fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn recent(&self) -> Vec<String> {
        self.snapshot().1
    }

    /// Keep row identities stable as the live buffer drops its oldest entries.
    pub(crate) fn snapshot(&self) -> (u64, Vec<String>) {
        let lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        let first_id = self.revision() - lines.len() as u64;
        (first_id, lines.iter().cloned().collect())
    }

    pub fn clear(&self) {
        self.lines.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.revision.fetch_add(1, Ordering::Release);
    }
}

pub struct LogHub {
    reader: LogReader,
    filter: reload::Handle<Targets, Registry>,
    _worker: WorkerGuard,
}

fn targets(level: LevelFilter) -> Targets {
    Targets::new().with_target("hyperclix_", level)
}

/// Run on the log installation thread. Only read host metadata, CPU topology and RAM.
fn log_startup(level: LevelFilter) {
    if !tracing::enabled!(tracing::Level::INFO) {
        return;
    }
    let codec = ffmpeg_next::codec::version();
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        revision = option_env!("GITHUB_SHA"),
        debug = cfg!(debug_assertions),
        log_level = %level,
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        libavcodec = format_args!("{}.{}.{}", codec >> 16, codec >> 8 & 255, codec & 255),
        "HyperClix starting"
    );
    tracing::info!(
        os_version = System::long_os_version().as_deref().unwrap_or("unknown"),
        kernel = System::kernel_version().as_deref().unwrap_or("unknown"),
        manufacturer = Product::vendor_name().as_deref().unwrap_or("unknown"),
        model = Product::name().as_deref().unwrap_or("unknown"),
        "host device"
    );
    let refresh = RefreshKind::nothing()
        .with_cpu(CpuRefreshKind::nothing())
        .with_memory(MemoryRefreshKind::nothing().with_ram());
    match System::new_with_specifics(refresh) {
        Ok(host) => tracing::info!(
            cpu = host
                .cpus()
                .first()
                .map_or("unknown", |cpu| cpu.brand().trim()),
            logical_cpus = host.cpus().len(),
            available_parallelism = std::thread::available_parallelism().ok().map(usize::from),
            memory_mib = host.total_memory() / (1024 * 1024),
            "host hardware"
        ),
        Err(err) => tracing::warn!("host hardware probe failed: {err}"),
    }
}

fn adapter_status<T>(probe: &Option<Result<T>>) -> &'static str {
    match probe {
        None => "unselected",
        Some(Ok(_)) => "ok",
        Some(Err(_)) => "failed",
    }
}

/// Reuse the settings probe without logging adapter IDs, addresses or user-defined names.
pub(crate) fn log_environment(env: &Environment, lan_id: Option<&str>) {
    let lan = env.adapters.iter().find(|a| Some(a.id.as_str()) == lan_id);
    let wifi_id = env.wifi_adapter_id.as_deref();
    tracing::info!(
        adapters = env.adapters.len(),
        wireless_adapters = env.adapters.iter().filter(|a| a.wireless).count(),
        lan = adapter_status(&env.lan),
        lan_wireless = lan.map(|a| a.wireless),
        wifi = adapter_status(&env.wifi),
        same_adapter = lan_id.zip(wifi_id).map(|(a, b)| a == b),
        bluetooth = env.bluetooth,
        "network probe"
    );
    if let (Some(id), Some(Err(err))) = (lan_id, &env.lan) {
        tracing::warn!(reason = ?err.to_string().replace(id, "<selected>"), "LAN adapter probe failed");
    }
    if let (Some(id), Some(Err(err))) = (wifi_id, &env.wifi) {
        tracing::warn!(reason = ?err.to_string().replace(id, "<selected>"), "Wi-Fi adapter probe failed");
    }
    if let Some(Ok(wifi)) = &env.wifi {
        tracing::info!(
            wifi_flags = format_args!("0x{:08x}", WifiCapabilities::from_probe(wifi).0),
            max_managed_concurrent = wifi.max_managed_concurrent,
            max_channels = wifi.max_channels,
            supports_concurrent_p2p = wifi.supports_concurrent_p2p,
            five_ghz_no_ir = wifi.five_ghz_no_ir,
            "Wi-Fi Direct concurrency probe"
        );
    }
    tracing::info!(
        hw_decode_backend = sys::hwaccel::BACKEND_NAME,
        hw_decode_available = env.hw_decode.is_some(),
        clipboard_backend = sys::window::CLIPBOARD_BACKEND_NAME,
        clipboard = env.system_clipboard,
        tray = env.tray,
        notifications = env.notifications,
        autostart = env.autostart.as_ref().ok().copied(),
        context_menu = env.context_menu.as_ref().map(|menu| menu.is_enabled()),
        "desktop probe"
    );
}

pub(crate) fn log_toast(kind: ToastKind, text: &str) {
    match kind {
        ToastKind::Info | ToastKind::Success => tracing::info!(?kind, ?text, "In-app notification"),
        ToastKind::Warning => tracing::warn!(?kind, ?text, "In-app notification"),
        ToastKind::Error => tracing::error!(?kind, ?text, "In-app notification"),
    }
}

impl LogHub {
    pub async fn install(level: LevelFilter) -> Result<Self> {
        tokio::task::spawn_blocking(move || {
            std::fs::create_dir_all(paths::logs_dir())?;
            let file = RollingFileAppender::builder()
                .rotation(Rotation::DAILY)
                .filename_prefix("hyperclix")
                .max_log_files(7)
                .build(paths::logs_dir())?;
            let (writer, guard) = tracing_appender::non_blocking(file);
            let lines = Lines::default();
            let revision = Arc::new(AtomicU64::new(0));
            let reader = LogReader {
                lines: lines.clone(),
                revision: revision.clone(),
            };
            let (layer, filter) = reload::Layer::new(targets(level));
            tracing_subscriber::registry()
                .with(layer)
                .with(
                    tracing_subscriber::fmt::layer()
                        .with_ansi(false)
                        .with_writer(writer.and(move || Recent {
                            lines: lines.clone(),
                            revision: revision.clone(),
                        })),
                )
                .try_init()?;
            log_startup(level);
            Ok(Self {
                reader,
                filter,
                _worker: guard,
            })
        })
        .await?
    }

    pub(crate) fn set_level(&self, level: LevelFilter) -> Result<()> {
        Ok(self.filter.reload(targets(level))?)
    }

    pub fn reader(&self) -> LogReader {
        self.reader.clone()
    }

    pub fn recent(&self) -> Vec<String> {
        self.reader.recent()
    }
}

struct Recent {
    lines: Lines,
    revision: Arc<AtomicU64>,
}

impl Write for Recent {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut lines = self.lines.lock().unwrap_or_else(|e| e.into_inner());
        if lines.len() == 500 {
            lines.pop_front();
        }
        lines.push_back(String::from_utf8_lossy(buf).trim_end().to_owned());
        self.revision.fetch_add(1, Ordering::Release);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture_logs(f: impl FnOnce()) -> Vec<String> {
        let lines = Lines::default();
        let capture = lines.clone();
        let subscriber = tracing_subscriber::registry()
            .with(targets(LevelFilter::INFO))
            .with(
                tracing_subscriber::fmt::layer()
                    .with_ansi(false)
                    .with_writer(move || Recent {
                        lines: capture.clone(),
                        revision: Arc::default(),
                    }),
            );
        tracing::subscriber::with_default(subscriber, f);
        lines.lock().unwrap().iter().cloned().collect()
    }

    #[test]
    fn startup_reports_probe_states_without_device_identifiers() {
        let lines = capture_logs(|| {
            log_startup(LevelFilter::INFO);
            let mut env = Environment {
                adapters: vec![],
                lan: None,
                wifi_adapter_id: Some("private-id".into()),
                wifi: Some(Ok(hyperclix_core::WifiConcurrencyInfo {
                    max_managed_concurrent: 1,
                    max_channels: 2,
                    supports_concurrent_p2p: true,
                    five_ghz_no_ir: true,
                    detail: "private-label".into(),
                })),
                bluetooth: true,
                system_clipboard: true,
                hw_decode: None,
                autostart: Ok(false),
                context_menu: None,
                tray: true,
                notifications: false,
            };
            log_environment(&env, None);
            env.wifi = Some(Err(anyhow::anyhow!("private-id unavailable")));
            log_environment(&env, Some("private-id"));
        });
        assert!(lines[0].contains(env!("CARGO_PKG_VERSION")));
        let output = lines.join("\n");
        for field in [
            "os_version=",
            "model=",
            "lan=\"unselected\"",
            "wifi=\"failed\"",
            "wifi_flags=0x",
            "max_managed_concurrent=1",
            "max_channels=2",
            "supports_concurrent_p2p=true",
            "five_ghz_no_ir=true",
            "hw_decode_available=false",
        ] {
            assert!(output.contains(field), "missing {field}");
        }
        assert_eq!(output.matches("max_channels=").count(), 1);
        assert!(!output.contains("private-"));
    }

    #[test]
    fn notifications_enter_recent_logs_once_at_their_severity() {
        let lines = capture_logs(|| {
            for kind in [
                ToastKind::Info,
                ToastKind::Success,
                ToastKind::Warning,
                ToastKind::Error,
            ] {
                log_toast(kind, "test notification");
            }
        });
        assert_eq!(lines.len(), 4);
        for (line, level) in lines.iter().zip(["INFO", "INFO", "WARN", "ERROR"]) {
            assert!(
                line.contains(level) && line.contains("test notification"),
                "{line}"
            );
        }
    }
}
