//! Desktop notification actions and live transfer progress updates.
use crate::{
    i18n::Language,
    sys::{instance::Instance, notify::Backend},
    ui::util::format_bytes,
};
use anyhow::{Context, Result, ensure};
use hyperclix_core::{
    CallController, CallPhase, CallSnapshot, TransferDirection, TransferEvent, TransferSummary,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    time::{Duration, Instant},
};
use url::Url;

const PROGRESS_UPDATE_INTERVAL: Duration = Duration::from_millis(400);
const SPEED_SAMPLE_MIN_SECS: f64 = 0.05;
const SPEED_EWMA_ALPHA: f64 = 0.35;

pub(crate) struct ProgressNotice<'a> {
    pub title: &'a str,
    pub subtitle: &'a str,
    pub status: &'a str,
    pub value_label: &'a str,
    pub progress: Option<f32>,
}

enum Target {
    File(PathBuf),
    Transfer { session_id: String, task_id: String },
    Call(String),
}

struct TransferTracker {
    session_id: String,
    notify_id: Option<u32>,
    dismissed: bool,
    last_notify_at: Option<Instant>,
    last_file_index: usize,
    last_sample_at: Instant,
    last_sample_bytes: u64,
    speed_bps: f64,
}

impl TransferTracker {
    fn new(session_id: String, now: Instant) -> Self {
        Self {
            session_id,
            notify_id: None,
            dismissed: false,
            last_notify_at: None,
            last_file_index: 0,
            last_sample_at: now,
            last_sample_bytes: 0,
            speed_bps: 0.0,
        }
    }

    fn record_sample(&mut self, now: Instant, bytes: u64) {
        let dt = now.duration_since(self.last_sample_at).as_secs_f64();
        if dt < SPEED_SAMPLE_MIN_SECS {
            return;
        }
        let delta = bytes.saturating_sub(self.last_sample_bytes) as f64;
        let inst_bps = delta / dt;
        self.speed_bps = if self.speed_bps <= 0.0 {
            inst_bps
        } else {
            SPEED_EWMA_ALPHA * inst_bps + (1.0 - SPEED_EWMA_ALPHA) * self.speed_bps
        };
        self.last_sample_at = now;
        self.last_sample_bytes = bytes;
    }

    fn should_emit(&self, now: Instant, file_index: usize, transferred: u64, total: u64) -> bool {
        if self.dismissed {
            return false;
        }
        let Some(last) = self.last_notify_at else {
            return true;
        };
        file_index != self.last_file_index
            || (total > 0 && transferred >= total)
            || now.duration_since(last) >= PROGRESS_UPDATE_INTERVAL
    }
}

pub struct Notifications {
    backend: Backend,
    targets: HashMap<u32, Target>,
    transfers: HashMap<String, TransferTracker>,
}

impl Notifications {
    pub async fn new(instance: &Instance) -> Result<Self> {
        Ok(Self {
            backend: Backend::new(instance).await?,
            targets: HashMap::new(),
            transfers: HashMap::new(),
        })
    }

    pub async fn transfer(
        &mut self,
        lang: Language,
        session_id: &str,
        task_id: &str,
        direction: TransferDirection,
        event: &TransferEvent,
    ) -> Result<()> {
        match event {
            TransferEvent::Offer { files } => {
                let now = Instant::now();
                let entry = self
                    .transfers
                    .entry(task_id.to_owned())
                    .or_insert_with(|| TransferTracker::new(session_id.to_owned(), now));
                if entry.dismissed {
                    return Ok(());
                }
                let total: u64 = files.iter().map(|f| f.size).fold(0u64, u64::saturating_add);
                let first = files.first().map(|f| f.name.as_str()).unwrap_or("");
                let subtitle = format_file_subtitle(first, 1, files.len());
                let status = format_transfer_status(0, total, 0.0);
                let value_label = if total > 0 { "0%" } else { "" };
                let notice = ProgressNotice {
                    title: progress_title(lang, direction),
                    subtitle: &subtitle,
                    status: &status,
                    value_label,
                    progress: (total > 0).then_some(0.0),
                };
                let actions = ["cancel", lang.text("notify.cancelTransfer")];
                let prev_id = entry.notify_id;
                let id = self
                    .backend
                    .show_progress(prev_id, &notice, &actions)
                    .await?;
                if let Some(old) = prev_id
                    && old != id
                {
                    self.targets.remove(&old);
                }
                entry.notify_id = Some(id);
                entry.last_notify_at = Some(now);
                entry.last_file_index = 1;
                self.targets.insert(
                    id,
                    Target::Transfer {
                        session_id: session_id.to_owned(),
                        task_id: task_id.to_owned(),
                    },
                );
            }
            TransferEvent::Progress {
                filename,
                transferred,
                total,
                file_index,
                file_count,
            } => {
                let now = Instant::now();
                let entry = self
                    .transfers
                    .entry(task_id.to_owned())
                    .or_insert_with(|| TransferTracker::new(session_id.to_owned(), now));
                entry.record_sample(now, *transferred);
                if !entry.should_emit(now, *file_index, *transferred, *total) {
                    return Ok(());
                }
                let ratio =
                    (*total > 0).then(|| (*transferred as f32 / *total as f32).clamp(0.0, 1.0));
                let value_label = ratio
                    .map(|r| format!("{}%", (r * 100.0).round() as u32))
                    .unwrap_or_default();
                let subtitle = format_file_subtitle(filename, *file_index, *file_count);
                let status = format_transfer_status(*transferred, *total, entry.speed_bps);
                let notice = ProgressNotice {
                    title: progress_title(lang, direction),
                    subtitle: &subtitle,
                    status: &status,
                    value_label: &value_label,
                    progress: ratio,
                };
                let actions = ["cancel", lang.text("notify.cancelTransfer")];
                let prev_id = entry.notify_id;
                let id = self
                    .backend
                    .show_progress(prev_id, &notice, &actions)
                    .await?;
                if let Some(old) = prev_id
                    && old != id
                {
                    self.targets.remove(&old);
                }
                entry.notify_id = Some(id);
                entry.last_notify_at = Some(now);
                entry.last_file_index = *file_index;
                self.targets.insert(
                    id,
                    Target::Transfer {
                        session_id: session_id.to_owned(),
                        task_id: task_id.to_owned(),
                    },
                );
            }
            TransferEvent::Complete(summary) => {
                let replace_id = self.take_transfer_notify_id(task_id);
                self.completed(lang, direction, summary, replace_id).await?;
            }
            TransferEvent::Failed { message } => {
                let replace_id = self.take_transfer_notify_id(task_id);
                let _ = self
                    .backend
                    .show(
                        replace_id,
                        lang.text("notify.transferFailedTitle"),
                        message,
                        &[],
                        -1,
                    )
                    .await?;
            }
            TransferEvent::Cancelled => {
                if let Some(id) = self.take_transfer_notify_id(task_id) {
                    self.backend.close(id).await?;
                }
            }
            TransferEvent::Preparing
            | TransferEvent::WaitingForIncoming
            | TransferEvent::WaitingForPhone
            | TransferEvent::FileComplete(_) => {}
        }
        Ok(())
    }

    pub async fn clear_session_transfers(&mut self, session_id: &str) -> Result<()> {
        let task_ids: Vec<String> = self
            .transfers
            .iter()
            .filter(|(_, t)| t.session_id == session_id)
            .map(|(k, _)| k.clone())
            .collect();
        for task_id in task_ids {
            if let Some(id) = self.take_transfer_notify_id(&task_id) {
                let _ = self.backend.close(id).await;
            }
        }
        Ok(())
    }

    pub async fn clear_all_transfers(&mut self) -> Result<()> {
        let task_ids: Vec<String> = self.transfers.keys().cloned().collect();
        for task_id in task_ids {
            if let Some(id) = self.take_transfer_notify_id(&task_id) {
                let _ = self.backend.close(id).await;
            }
        }
        Ok(())
    }

    fn take_transfer_notify_id(&mut self, task_id: &str) -> Option<u32> {
        let entry = self.transfers.remove(task_id)?;
        let id = entry.notify_id?;
        self.targets.remove(&id);
        (!entry.dismissed).then_some(id)
    }

    async fn completed(
        &mut self,
        lang: Language,
        direction: TransferDirection,
        summary: &TransferSummary,
        replace_id: Option<u32>,
    ) -> Result<()> {
        let first = summary
            .files
            .first()
            .context("transfer summary has no files")?;
        let count = summary.files.len().to_string();
        let size = format_bytes(summary.bytes);
        let params = [
            ("count", count.as_str()),
            ("name", &first.info.name),
            ("size", &size),
        ];
        let (title, body) = match (direction, summary.files.len() == 1) {
            (TransferDirection::Receive, true) => {
                ("notify.fileReceivedTitle", "notify.fileReceivedSingle")
            }
            (TransferDirection::Receive, false) => {
                ("notify.filesReceivedTitle", "notify.filesReceivedMulti")
            }
            (TransferDirection::Send, true) => ("notify.fileSentTitle", "notify.fileSentSingle"),
            (TransferDirection::Send, false) => ("notify.filesSentTitle", "notify.filesSentMulti"),
        };
        let mut actions = Vec::new();
        if direction == TransferDirection::Receive {
            actions.extend(["reveal", lang.text("notify.openDir")]);
            if summary.files.len() == 1 {
                actions.extend(["open", lang.text("notify.openFile")]);
            }
        }
        let id = self
            .backend
            .show(
                replace_id,
                &lang.format(title, &params),
                &lang.format(body, &params),
                &actions,
                -1,
            )
            .await?;
        if direction == TransferDirection::Receive {
            self.targets.insert(id, Target::File(first.path.clone()));
        }
        Ok(())
    }

    pub async fn call(
        &mut self,
        lang: Language,
        session_id: &str,
        call: Option<&CallSnapshot>,
    ) -> Result<()> {
        let current = self
            .targets
            .iter()
            .find_map(|(id, t)| matches!(t, Target::Call(s) if s == session_id).then_some(*id));
        let incoming = call.filter(|c| c.phase == CallPhase::Ringing);
        if let Some(id) = current {
            if incoming.is_none() {
                self.targets.remove(&id);
                self.backend.close(id).await?;
            }
        } else if let Some(c) = incoming {
            let caller = c
                .contact_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&c.number);
            let body = lang.format(
                "notify.incomingCallBody",
                &[("caller", caller), ("device", &c.host_device_name)],
            );
            let actions = [
                "answer",
                lang.text("notify.answerCall"),
                "reject",
                lang.text("notify.rejectCall"),
            ];
            let id = self
                .backend
                .show(
                    None,
                    lang.text("notify.incomingCallTitle"),
                    &body,
                    &actions,
                    0,
                )
                .await?;
            self.targets
                .insert(id, Target::Call(session_id.to_string()));
        }
        Ok(())
    }

    pub(crate) async fn next(&mut self) -> Result<(u32, Option<String>)> {
        self.backend.next().await
    }

    /// Handle a notification action or dismissal. Returns `Some((session_id, task_id))`
    /// when the user clicked the cancel button on an in-progress transfer notification.
    pub(crate) async fn handle(
        &mut self,
        id: u32,
        action: Option<String>,
        controller: impl FnOnce(&str) -> Option<CallController>,
    ) -> Result<Option<(String, String)>> {
        let Some(target) = self.targets.remove(&id) else {
            return Ok(None);
        };
        match (target, action.as_deref()) {
            (Target::File(path), Some("open")) => open_path(path).await?,
            (Target::File(path), Some("reveal" | "default")) => {
                let uri = Url::from_file_path(&path)
                    .map_err(|_| anyhow::anyhow!("invalid received file path"))?;
                self.backend.reveal(&uri).await?;
            }
            (
                Target::Transfer {
                    session_id,
                    task_id,
                },
                Some("cancel"),
            ) => {
                if let Some(entry) = self.transfers.get_mut(&task_id) {
                    entry.dismissed = true;
                    entry.notify_id = None;
                }
                return Ok(Some((session_id, task_id)));
            }
            (Target::Transfer { task_id, .. }, None) => {
                if let Some(entry) = self.transfers.get_mut(&task_id) {
                    entry.dismissed = true;
                    entry.notify_id = None;
                }
            }
            (
                Target::Transfer {
                    session_id,
                    task_id,
                },
                Some(_),
            ) => {
                // Re-register target if user clicked the toast body while still transferring.
                if self
                    .transfers
                    .get(&task_id)
                    .is_some_and(|e| e.notify_id == Some(id))
                {
                    self.targets.insert(
                        id,
                        Target::Transfer {
                            session_id,
                            task_id,
                        },
                    );
                }
            }
            (Target::Call(session), Some(key @ ("answer" | "reject"))) => {
                let ctrl = controller(&session).context("calling stopped")?;
                ensure!(
                    ctrl.current()
                        .is_some_and(|c| c.phase == CallPhase::Ringing),
                    "call no longer ringing"
                );
                if key == "answer" {
                    ctrl.answer().await?;
                } else {
                    ctrl.reject().await?;
                }
            }
            _ => (),
        }
        Ok(None)
    }
}

fn progress_title(lang: Language, direction: TransferDirection) -> &'static str {
    lang.text(match direction {
        TransferDirection::Receive => "notify.receivingTitle",
        TransferDirection::Send => "notify.sendingTitle",
    })
}

fn format_file_subtitle(filename: &str, file_index: usize, file_count: usize) -> String {
    if file_count > 1 {
        format!("{filename} ({file_index}/{file_count})")
    } else {
        filename.to_owned()
    }
}

fn format_transfer_status(transferred: u64, total: u64, speed_bps: f64) -> String {
    let bytes = if total > 0 {
        format!("{} / {}", format_bytes(transferred), format_bytes(total))
    } else {
        format_bytes(transferred)
    };
    if speed_bps >= 1.0 {
        format!("{}/s · {bytes}", format_bytes(speed_bps.round() as u64))
    } else {
        bytes
    }
}

pub async fn open_path(path: PathBuf) -> Result<()> {
    ensure!(path.is_absolute(), "expected an absolute path");
    tokio::task::spawn_blocking(move || open::that_detached(path)).await??;
    Ok(())
}

pub async fn open_url(value: &str) -> Result<()> {
    let url = Url::parse(value)?;
    ensure!(
        matches!(url.scheme(), "https" | "http"),
        "unsupported relay URL scheme"
    );
    tokio::task::spawn_blocking(move || open::that_detached(url.as_str())).await??;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speed_ewma_and_throttle_format_progress_cleanly() {
        let start = Instant::now();
        let mut tracker = TransferTracker::new("s1".into(), start);
        assert!(tracker.should_emit(start, 1, 0, 10_000));
        tracker.last_notify_at = Some(start);
        tracker.last_file_index = 1;

        let t1 = start + Duration::from_millis(200);
        tracker.record_sample(t1, 2 * 1024 * 1024);
        assert!((tracker.speed_bps - (10.0 * 1024.0 * 1024.0)).abs() < 1024.0);
        assert!(!tracker.should_emit(t1, 1, 2 * 1024 * 1024, 10 * 1024 * 1024));
        assert!(tracker.should_emit(t1, 2, 2 * 1024 * 1024, 10 * 1024 * 1024));

        let t2 = start + Duration::from_millis(500);
        assert!(tracker.should_emit(t2, 1, 2 * 1024 * 1024, 10 * 1024 * 1024));

        assert_eq!(format_file_subtitle("clip.mp4", 1, 1), "clip.mp4");
        assert_eq!(format_file_subtitle("clip.mp4", 2, 5), "clip.mp4 (2/5)");
        assert_eq!(
            format_transfer_status(5 * 1024 * 1024, 10 * 1024 * 1024, 2.0 * 1024.0 * 1024.0),
            "2.0 MB/s · 5.0 MB / 10.0 MB"
        );
        assert_eq!(format_transfer_status(0, 1024, 0.0), "0 B / 1.0 KB");
    }
}
