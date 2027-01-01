//! Non-blocking daily files and a bounded in-memory view of the same tracing events.
use crate::actor::ToastKind;
use anyhow::Result;
use hyperclix_core::paths;
use std::{
    collections::VecDeque,
    io::Write,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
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

    #[test]
    fn notifications_enter_recent_logs_once_at_their_severity() {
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
        tracing::subscriber::with_default(subscriber, || {
            for kind in [
                ToastKind::Info,
                ToastKind::Success,
                ToastKind::Warning,
                ToastKind::Error,
            ] {
                log_toast(kind, "test notification");
            }
        });
        let lines = lines.lock().unwrap();
        assert_eq!(lines.len(), 4);
        for (line, level) in lines.iter().zip(["INFO", "INFO", "WARN", "ERROR"]) {
            assert!(
                line.contains(level) && line.contains("test notification"),
                "{line}"
            );
        }
    }
}
