//! Shared structured tracing logger (file + console + live sink + runtime level reload).
use crate::LogEntryDto;
use anyhow::{Context, Result, bail};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    fs::{self, File, OpenOptions},
    future::Future,
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tracing::{
    Event, Subscriber,
    field::{Field, Visit},
};
use tracing_subscriber::{
    EnvFilter, Layer, Registry, fmt,
    layer::{Context as LayerContext, SubscriberExt},
    reload,
    util::SubscriberInitExt,
};

#[derive(Clone, Debug)]
pub struct LogRecord {
    pub ts_ms: u64,
    pub level: String,
    pub target: String,
    pub message: String,
}

pub type LogSink = Arc<dyn Fn(LogRecord) + Send + Sync>;

type ReloadHandle = reload::Handle<EnvFilter, Registry>;

static PATH: OnceLock<PathBuf> = OnceLock::new();
static RELOAD: OnceLock<ReloadHandle> = OnceLock::new();
static LEVEL: OnceLock<Mutex<String>> = OnceLock::new();
static EXTRA_SILENCE: OnceLock<&'static str> = OnceLock::new();

pub struct LogInitOptions {
    pub directory: PathBuf,
    pub file_prefix: &'static str,
    pub keep_files: usize,
    pub extra_silence: &'static str,
    pub sink: Option<LogSink>,
}

fn normalize_level(raw: &str) -> Result<&'static str> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "error" => Ok("error"),
        "warn" | "warning" => Ok("warn"),
        "info" => Ok("info"),
        "debug" => Ok("debug"),
        "trace" => Ok("trace"),
        other => bail!("unsupported log level: {other}"),
    }
}

fn build_filter(level: &str, extra_silence: &str) -> EnvFilter {
    let spec = if extra_silence.is_empty() {
        format!("{level},zbus=warn,h2=warn,hyper_util=warn")
    } else {
        format!("{level},zbus=warn,h2=warn,hyper_util=warn,{extra_silence}")
    };
    EnvFilter::try_new(&spec).unwrap_or_else(|_| EnvFilter::new(level))
}

fn initial_filter_from_env(extra_silence: &str) -> (EnvFilter, String) {
    if let Ok(raw) = std::env::var("HYPERCLIX_LOG").or_else(|_| std::env::var("RUST_LOG"))
        && let Ok(filter) = EnvFilter::try_new(&raw)
    {
        let lower = raw.to_ascii_lowercase();
        let label = if lower.contains("trace") {
            "trace"
        } else if lower.contains("debug") {
            "debug"
        } else if lower.contains("warn") {
            "warn"
        } else if lower.contains("error") {
            "error"
        } else {
            "info"
        };
        return (filter, label.to_owned());
    }
    (build_filter("info", extra_silence), "info".to_owned())
}

#[derive(Default)]
struct MessageVisitor {
    message: String,
    fields: String,
}

impl Visit for MessageVisitor {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(&mut self.message, "{value:?}");
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(&mut self.fields, "{}={value:?}", field.name());
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            if !self.fields.is_empty() {
                self.fields.push(' ');
            }
            let _ = write!(&mut self.fields, "{}={value}", field.name());
        }
    }
}

struct LiveLogLayer {
    sink: LogSink,
}

impl<S: Subscriber> Layer<S> for LiveLogLayer {
    fn on_event(&self, event: &Event<'_>, _ctx: LayerContext<'_, S>) {
        let mut visitor = MessageVisitor::default();
        event.record(&mut visitor);
        let message = match (visitor.message.is_empty(), visitor.fields.is_empty()) {
            (false, true) => visitor.message,
            (true, false) => visitor.fields,
            (false, false) => format!("{} ({})", visitor.message, visitor.fields),
            (true, true) => String::new(),
        };
        let ts_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        let meta = event.metadata();
        (self.sink)(LogRecord {
            ts_ms,
            level: meta.level().as_str().to_owned(),
            target: meta.target().to_owned(),
            message,
        });
    }
}

/// Initialize structured tracing (rotating log file + warn console + optional live sink).
pub fn init(opts: LogInitOptions) -> Result<PathBuf> {
    if let Some(path) = PATH.get() {
        return Ok(path.clone());
    }
    fs::create_dir_all(&opts.directory)
        .with_context(|| format!("create log directory {}", opts.directory.display()))?;
    prune(&opts.directory, opts.file_prefix, opts.keep_files);

    let pid = std::process::id();
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|t| t.as_secs())
        .unwrap_or(0);
    let log_path = opts
        .directory
        .join(format!("{}{stamp}-{pid}.log", opts.file_prefix));
    let file: File = OpenOptions::new()
        .create_new(true)
        .append(true)
        .mode(0o600)
        .open(&log_path)
        .with_context(|| format!("create log file {}", log_path.display()))?;

    let (filter, level_label) = initial_filter_from_env(opts.extra_silence);
    let (filter_layer, reload_handle) = reload::Layer::new(filter);
    let file_layer = fmt::layer()
        .with_writer(Mutex::new(file))
        .with_ansi(false)
        .with_target(true)
        .with_level(true)
        .with_thread_ids(false)
        .with_thread_names(false);
    let console_layer = fmt::layer()
        .with_writer(std::io::stdout)
        .with_ansi(true)
        .with_target(false)
        .with_filter(EnvFilter::new("warn"));
    let live_layer = opts.sink.map(|sink| LiveLogLayer { sink });

    tracing_subscriber::registry()
        .with(filter_layer)
        .with(file_layer)
        .with(console_layer)
        .with(live_layer)
        .try_init()
        .context("initialize tracing logger")?;

    let _ = EXTRA_SILENCE.set(opts.extra_silence);
    let _ = RELOAD.set(reload_handle);
    let _ = LEVEL.set(Mutex::new(level_label));
    let _ = PATH.set(log_path.clone());
    Ok(log_path)
}

pub fn current_level() -> String {
    LEVEL
        .get()
        .and_then(|m| m.lock().ok().map(|g| g.clone()))
        .unwrap_or_else(|| "info".to_owned())
}

pub fn set_level(level: &str) -> Result<String> {
    let normalized = normalize_level(level)?;
    let handle = RELOAD.get().context("logging system is not initialized")?;
    let extra = EXTRA_SILENCE.get().copied().unwrap_or_default();
    handle
        .reload(build_filter(normalized, extra))
        .context("failed to switch log level")?;
    if let Some(slot) = LEVEL.get()
        && let Ok(mut guard) = slot.lock()
    {
        *guard = normalized.to_owned();
    }
    tracing::info!(target: "app", level = normalized, "Log level updated");
    Ok(normalized.to_owned())
}

/// Bounded in-memory log ring paired with a batched live forwarding channel.
#[derive(Clone)]
pub struct LiveLogRelay {
    ring: Arc<Mutex<VecDeque<LogEntryDto>>>,
    rx: Arc<Mutex<Option<tokio::sync::mpsc::Receiver<LogEntryDto>>>>,
}

impl LiveLogRelay {
    /// Creates a bounded ring buffer and live `LogSink` tagged with `source` (e.g. `"daemon"`, `"ui"`).
    pub fn new(source: &'static str, ring_cap: usize, channel_cap: usize) -> (Self, LogSink) {
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(ring_cap)));
        let (tx, rx) = tokio::sync::mpsc::channel(channel_cap);
        let ring_sink = ring.clone();
        let sink: LogSink = Arc::new(move |rec: LogRecord| {
            let entry = LogEntryDto {
                ts_ms: rec.ts_ms,
                level: rec.level,
                source: source.to_owned(),
                target: rec.target,
                message: rec.message,
            };
            if let Ok(mut buf) = ring_sink.lock() {
                if buf.len() >= ring_cap {
                    buf.pop_front();
                }
                buf.push_back(entry.clone());
            }
            let _ = tx.try_send(entry);
        });
        (
            Self {
                ring,
                rx: Arc::new(Mutex::new(Some(rx))),
            },
            sink,
        )
    }

    /// Returns up to `limit` newest buffered log entries (`0` defaults to `500`, capped at `2000`).
    pub fn recent(&self, limit: usize) -> Vec<LogEntryDto> {
        let limit = if limit == 0 { 500 } else { limit.min(2000) };
        let Ok(buf) = self.ring.lock() else {
            return Vec::new();
        };
        let skip = buf.len().saturating_sub(limit);
        buf.iter().skip(skip).cloned().collect()
    }

    /// Runs the batching loop flushing up to 64 entries (or after 100ms quiet) per batch.
    ///
    /// Returns a `Future` so callers can spawn it onto their own runtime (e.g. `tokio::spawn`
    /// in daemons or `tauri::async_runtime::spawn` from Tauri's synchronous main thread).
    pub async fn run_batcher<F, Fut>(self, mut flush: F)
    where
        F: FnMut(Vec<LogEntryDto>) -> Fut,
        Fut: Future<Output = ()>,
    {
        let Some(mut rx) = self.rx.lock().ok().and_then(|mut slot| slot.take()) else {
            return;
        };
        drop(self);
        let mut batch = Vec::with_capacity(64);
        while let Some(first) = rx.recv().await {
            batch.push(first);
            let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            while batch.len() < 64 {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Some(item)) => batch.push(item),
                    Ok(None) => {
                        flush(std::mem::take(&mut batch)).await;
                        return;
                    }
                    Err(_) => break,
                }
            }
            flush(std::mem::take(&mut batch)).await;
        }
    }
}

fn prune(directory: &Path, prefix: &str, keep: usize) {
    let Ok(entries) = fs::read_dir(directory) else {
        return;
    };
    let mut logs: Vec<_> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name();
            let s = name.to_string_lossy();
            if !s.starts_with(prefix) || !s.ends_with(".log") {
                return None;
            }
            Some((entry.metadata().ok()?.modified().ok()?, entry.path()))
        })
        .collect();
    logs.sort_by_key(|(modified, _)| *modified);
    for (_, path) in logs.into_iter().rev().skip(keep) {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batcher_future_constructs_outside_tokio_and_flushes_on_runtime() {
        // Must not panic when called on a non-Tokio thread (e.g. Tauri's GUI main thread).
        let (relay, sink) = LiveLogRelay::new("ui", 16, 16);
        sink(LogRecord {
            ts_ms: 1,
            level: "INFO".into(),
            target: "test".into(),
            message: "hello".into(),
        });
        drop(sink);

        let flushed = Arc::new(Mutex::new(Vec::<Vec<LogEntryDto>>::new()));
        let out = flushed.clone();
        let fut = relay.clone().run_batcher(move |batch| {
            let out = out.clone();
            async move {
                out.lock().unwrap().push(batch);
            }
        });

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let handle = tokio::spawn(fut);
            handle.await.unwrap();
            // A second invocation sees the receiver already taken and returns immediately.
            relay.run_batcher(|_| async {}).await;
        });

        let batches = flushed.lock().unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].len(), 1);
        assert_eq!(batches[0][0].source, "ui");
        assert_eq!(batches[0][0].message, "hello");
    }
}
