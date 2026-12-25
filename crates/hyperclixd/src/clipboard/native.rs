//! Unified pure-Rust system clipboard backend:
//! 1. Wayland `ext-data-control-v1` / `zwlr-data-control-v1` (KDE, Sway, Hyprland, GNOME 48+)
//! 2. X11 / XWayland `XFixes` fallback (pure X11 desktops & Ubuntu GNOME Wayland via XWayland)
use std::{collections::BTreeMap, io::Read};

use super::x11::{self, X11Handle};
use anyhow::{Context, Result};
use tokio::{
    sync::{mpsc, oneshot},
    task::JoinHandle,
};
use wl_clipboard_rs::{
    copy::{MimeSource, MimeType, Options, Source},
    paste::Seat,
    watch::{CancelHandle, ClipboardEvent, ClipboardType, Watcher},
};

pub(crate) const MAX_CLIPBOARD_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SelectionData(pub BTreeMap<String, Vec<u8>>);

impl SelectionData {
    pub fn text(&self) -> Option<&str> {
        self.0
            .get("text/plain;charset=utf-8")
            .or_else(|| self.0.get("text/plain"))
            .and_then(|bytes| std::str::from_utf8(bytes).ok())
    }
}

enum MonitorBackend {
    Wayland(CancelHandle),
    X11(X11Handle),
}

pub(crate) struct NativeMonitor {
    backend: MonitorBackend,
    backend_name: &'static str,
    events: mpsc::Receiver<SelectionData>,
    task: Option<JoinHandle<Result<()>>>,
}

impl NativeMonitor {
    /// Quick synchronous capability probe for environment self-checks.
    pub fn probe_available() -> Result<String> {
        let wl_err = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match Watcher::new(ClipboardType::Regular, Seat::Unspecified) {
                Ok(watcher) => {
                    watcher.cancel_handle().cancel();
                    return Ok("Wayland (ext-data-control / zwlr-data-control)".into());
                }
                Err(err) => Some(err.to_string()),
            }
        } else {
            None
        };
        match x11::probe_available() {
            Ok(desc) => Ok(desc),
            Err(x11_err) => match wl_err {
                Some(wl) => anyhow::bail!(
                    "Wayland data-control ({wl}) and X11 ({x11_err:#}) are both unavailable"
                ),
                None => Err(x11_err),
            },
        }
    }

    pub async fn start() -> Result<Self> {
        let wl_err = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            match start_wayland().await {
                Ok(mon) => return Ok(mon),
                Err(err) => Some(err),
            }
        } else {
            None
        };
        match x11::start().await {
            Ok((handle, events, task)) => {
                if let Some(err) = wl_err {
                    tracing::info!(
                        "[hyperclixd] Wayland data-control unavailable ({err:#}); using X11/XWayland XFixes clipboard"
                    );
                }
                let backend_name = if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    "XWayland/X11"
                } else {
                    "X11"
                };
                Ok(Self {
                    backend: MonitorBackend::X11(handle),
                    backend_name,
                    events,
                    task: Some(task),
                })
            }
            Err(x11_err) => match wl_err {
                Some(wl) => {
                    anyhow::bail!("Wayland ({wl:#}) and X11 ({x11_err:#}) are both unavailable")
                }
                None => Err(x11_err),
            },
        }
    }

    pub fn backend_name(&self) -> &'static str {
        self.backend_name
    }

    pub async fn next(&mut self) -> Result<Option<SelectionData>> {
        if let Some(data) = self.events.recv().await {
            return Ok(Some(data));
        }
        if let Some(task) = self.task.take() {
            task.await
                .context("system clipboard monitor exited unexpectedly")??;
        }
        Ok(None)
    }

    pub async fn write(&self, data: SelectionData) -> Result<()> {
        match &self.backend {
            MonitorBackend::Wayland(_) => write_wayland(data).await,
            MonitorBackend::X11(handle) => {
                handle.write(data);
                Ok(())
            }
        }
    }

    pub async fn stop(mut self) -> Result<()> {
        match &self.backend {
            MonitorBackend::Wayland(cancel) => cancel.cancel(),
            MonitorBackend::X11(handle) => handle.stop(),
        }
        self.events.close();
        if let Some(task) = self.task.take() {
            task.await
                .context("failed to stop system clipboard monitor")??;
        }
        Ok(())
    }
}

impl Drop for NativeMonitor {
    fn drop(&mut self) {
        match &self.backend {
            MonitorBackend::Wayland(cancel) => cancel.cancel(),
            MonitorBackend::X11(handle) => handle.stop(),
        }
    }
}

async fn start_wayland() -> Result<NativeMonitor> {
    let (events, receive) = mpsc::channel(8);
    let (ready, started) = oneshot::channel();
    let task = tokio::task::spawn_blocking(move || {
        let mut watcher = match Watcher::new(ClipboardType::Regular, Seat::Unspecified) {
            Ok(watcher) => watcher,
            Err(error) => {
                let _ = ready.send(Err(anyhow::anyhow!("Wayland data-control: {error}")));
                return Ok(());
            }
        };
        let cancel = watcher.cancel_handle();
        if ready.send(Ok(cancel)).is_err() {
            return Ok(());
        }
        let mut first = true;
        while let Some(event) = watcher
            .next_event()
            .context("failed to read Wayland clipboard event")?
        {
            // Enabling sync must not publish the selection that predates it.
            if first {
                first = false;
                continue;
            }
            let ClipboardEvent::Changed {
                mime_types,
                mut offer,
                ..
            } = event
            else {
                continue;
            };
            let mut data = SelectionData::default();
            let plain = [
                "text/plain;charset=utf-8",
                "text/plain",
                "UTF8_STRING",
                "TEXT",
            ]
            .into_iter()
            .find(|mime| mime_types.iter().any(|offered| offered == mime));
            let image = select_image_mime(&mime_types);
            for mime in mime_types.iter().filter(|mime| {
                Some(mime.as_str()) == plain
                    || mime.as_str() == "text/html"
                    || mime.as_str() == "text/uri-list"
                    || Some(mime.as_str()) == image
            }) {
                if let Ok(reader) = offer.receive(mime) {
                    match read_bounded(reader, MAX_CLIPBOARD_BYTES) {
                        Ok(bytes) => {
                            let key = if Some(mime.as_str()) == plain {
                                "text/plain;charset=utf-8".to_owned()
                            } else {
                                mime.clone()
                            };
                            data.0.insert(key, bytes);
                        }
                        Err(err) => {
                            tracing::warn!("[hyperclixd] skipping clipboard MIME {mime}: {err:#}");
                        }
                    }
                }
            }
            if !data.0.is_empty() && events.blocking_send(data).is_err() {
                break;
            }
        }
        Ok(())
    });
    let cancel = started
        .await
        .context("Wayland clipboard monitor startup interrupted")??;
    Ok(NativeMonitor {
        backend: MonitorBackend::Wayland(cancel),
        backend_name: "Wayland",
        events: receive,
        task: Some(task),
    })
}

async fn write_wayland(data: SelectionData) -> Result<()> {
    tokio::task::spawn_blocking(move || {
        let mut sources: Vec<_> = data
            .0
            .into_iter()
            .map(|(mime, bytes)| MimeSource {
                source: Source::Bytes(bytes.into_boxed_slice()),
                mime_type: MimeType::Specific(mime),
            })
            .collect();
        let has_plain = sources
            .iter()
            .any(|s| matches!(&s.mime_type, MimeType::Specific(m) if m == "text/plain"));
        if !has_plain
            && let Some(source) = sources.iter().find(|source| {
                matches!(&source.mime_type, MimeType::Specific(mime) if mime == "text/plain;charset=utf-8")
            })
            && let Source::Bytes(bytes) = &source.source
        {
            sources.push(MimeSource {
                source: Source::Bytes(bytes.clone()),
                mime_type: MimeType::Specific("text/plain".into()),
            });
        }
        let mut options = Options::new();
        options.omit_additional_text_mime_types(true);
        options
            .copy_multi(sources)
            .context("failed to write Wayland multi-MIME clipboard")
    })
    .await
    .context("Wayland clipboard write task exited")?
}

fn read_bounded(reader: impl Read, max_bytes: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let limit = (max_bytes as u64).saturating_add(1);
    std::io::Read::take(reader, limit)
        .read_to_end(&mut bytes)
        .context("failed to read Wayland clipboard data")?;
    if bytes.len() > max_bytes {
        anyhow::bail!(
            "clipboard payload exceeds limit (>{} MiB); skipped",
            max_bytes / (1024 * 1024)
        );
    }
    Ok(bytes)
}

pub(crate) fn select_image_mime<'a>(
    mime_types: impl IntoIterator<Item = &'a String> + Copy,
) -> Option<&'a str> {
    ["image/png", "image/jpeg"]
        .into_iter()
        .find(|preferred| mime_types.into_iter().any(|offered| offered == preferred))
        .or_else(|| {
            mime_types
                .into_iter()
                .find(|mime| mime.starts_with("image/"))
                .map(String::as_str)
        })
}

#[cfg(test)]
mod tests {
    use super::{read_bounded, select_image_mime};
    use std::io::Cursor;

    #[test]
    fn select_image_mime_prefers_png_then_jpeg_then_other() {
        let offered = vec![
            "image/bmp".to_owned(),
            "image/jpeg".to_owned(),
            "image/png".to_owned(),
        ];
        assert_eq!(select_image_mime(&offered), Some("image/png"));

        let offered_no_png = vec!["image/bmp".to_owned(), "image/jpeg".to_owned()];
        assert_eq!(select_image_mime(&offered_no_png), Some("image/jpeg"));

        let offered_fallback = vec!["text/plain".to_owned(), "image/webp".to_owned()];
        assert_eq!(select_image_mime(&offered_fallback), Some("image/webp"));

        let offered_none = vec!["text/plain".to_owned()];
        assert_eq!(select_image_mime(&offered_none), None);
    }

    #[test]
    fn read_bounded_caps_oversized_payloads() {
        let ok = read_bounded(Cursor::new(vec![b'a'; 16]), 16).unwrap();
        assert_eq!(ok.len(), 16);

        let err = read_bounded(Cursor::new(vec![b'a'; 17]), 16);
        assert!(err.is_err());

        // Infinite stream must bail cleanly without exhausting memory.
        let infinite_err = read_bounded(std::io::repeat(b'z'), 1024);
        assert!(infinite_err.is_err());
    }
}
