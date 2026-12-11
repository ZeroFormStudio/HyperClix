//! Pure-Rust bidirectional bridge between Wayland/X11 clipboard and UniversalClipboard.
//! Runs inside `hyperclixd` so clipboard sync keeps working even when the UI is closed.
use crate::{
    native_clipboard::{NativeMonitor, SelectionData},
    state::HyperClixDaemon,
};
use anyhow::{Context, Result, bail};
use hyperclix_core::clipboard::{Clipboard, ClipboardContent, ClipboardFile, ClipboardState};
use hyperclix_ipc::{ClipboardContentDto, ClipboardFileDto, ClipboardHistoryEntry};
use sha2::{Digest, Sha256};
use std::{
    io::Cursor,
    path::{Path, PathBuf},
    sync::Arc,
    time::{SystemTime, UNIX_EPOCH},
};
use tokio::{sync::watch, task::JoinHandle};

pub(crate) struct ClipboardBridge {
    tag: Arc<()>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl ClipboardBridge {
    pub(crate) async fn prepare_native(daemon: &HyperClixDaemon) -> Option<NativeMonitor> {
        match NativeMonitor::start().await {
            Ok(monitor) => {
                tracing::info!(
                    "[hyperclixd] system clipboard monitor active via {}",
                    monitor.backend_name()
                );
                Some(monitor)
            }
            Err(err) => {
                tracing::warn!(
                    "[hyperclixd] system clipboard watcher unavailable ({err:#}); falling back to phone->D-Bus relay only"
                );
                daemon
                    .emit_phase(&format!(
                        "clipboard: system clipboard monitor unavailable ({err:#}); manual/remote sync only"
                    ))
                    .await;
                None
            }
        }
    }

    pub(crate) fn spawn(
        clipboard: Clipboard,
        native: Option<NativeMonitor>,
        daemon: HyperClixDaemon,
        cache: PathBuf,
    ) -> Self {
        let (stop, stopped) = watch::channel(false);
        let stopped_check = stopped.clone();
        let tag = Arc::new(());
        let task_tag = tag.clone();
        let task = tokio::spawn(async move {
            if let Err(err) = run_bridge(clipboard, native, stopped, &daemon, &cache).await {
                tracing::warn!("[hyperclixd] clipboard bridge stopped with error: {err:#}");
                daemon.emit_error(&format!("clipboard sync: {err:#}")).await;
            }
            if !*stopped_check.borrow() {
                let cleared = {
                    let mut st = daemon.state.lock().await;
                    st.sessions.values_mut().find_map(|active| {
                        active
                            .clipboard_bridge
                            .as_ref()
                            .is_some_and(|b| Arc::ptr_eq(&b.tag, &task_tag))
                            .then(|| (active.clipboard.take(), active.clipboard_bridge.take()))
                    })
                };
                if let Some((clip, _bridge)) = cleared {
                    if let Some(clip) = clip {
                        let _ = clip.close().await;
                    }
                    daemon.emit_session_state().await;
                }
            }
        });
        Self {
            tag,
            stop,
            task: Some(task),
        }
    }

    pub(crate) async fn stop(mut self) {
        self.stop.send_replace(true);
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for ClipboardBridge {
    fn drop(&mut self) {
        self.stop.send_replace(true);
    }
}

pub(crate) fn content_to_dto(content: &ClipboardContent) -> ClipboardContentDto {
    ClipboardContentDto {
        text: content.text.clone(),
        html: content.html.clone(),
        files: content
            .files
            .iter()
            .map(|f| ClipboardFileDto {
                path: f.path.display().to_string(),
                mime_type: f.mime_type.clone(),
            })
            .collect(),
    }
}

pub(crate) fn now_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

async fn run_bridge(
    clipboard: Clipboard,
    mut native: Option<NativeMonitor>,
    mut stop: watch::Receiver<bool>,
    daemon: &HyperClixDaemon,
    cache: &Path,
) -> Result<()> {
    let mut phone = clipboard.subscribe();
    let mut channel_state = clipboard.closed();
    let mut last_value: Option<Vec<u8>> = None;
    ensure_running(&channel_state.borrow())?;

    let result = loop {
        tokio::select! {
            _ = stop.changed() => break Ok(()),
            changed = channel_state.changed() => {
                if let Err(err) = ensure_running(&channel_state.borrow()) {
                    break Err(err);
                }
                if let Err(err) = changed {
                    break Err(err).context("clipboard state watcher exited");
                }
            }
            data = async {
                match native.as_mut() {
                    Some(mon) => mon.next().await,
                    None => std::future::pending().await,
                }
            } => {
                let Some(data) = data? else {
                    tracing::warn!("[hyperclixd] system clipboard watcher stream ended");
                    native = None;
                    continue;
                };
                let fp = fingerprint(&data);
                if last_value.as_ref() == Some(&fp) {
                    continue;
                }
                match local_content(&data, cache).await {
                    Ok(content) => {
                        if let Err(err) = clipboard.publish(&content).await {
                            tracing::warn!("[hyperclixd] publish local clipboard failed: {err:#}");
                            continue;
                        }
                        last_value = Some(fp);
                        let dto = content_to_dto(&content);
                        daemon.record_clipboard_entry(ClipboardHistoryEntry {
                            direction: "outgoing".into(),
                            timestamp_ms: now_epoch_ms(),
                            content: dto,
                        }).await;
                        daemon
                            .emit_phase(&format!("clipboard: synced local -> phone ({})", summary(&content)))
                            .await;
                    }
                    Err(err) => {
                        tracing::warn!("[hyperclixd] convert local clipboard failed: {err:#}");
                    }
                }
            }
            content = phone.recv() => {
                let content = match content {
                    Ok(c) => c,
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break Ok(()),
                };
                if let Some(mon) = native.as_ref() {
                    match remote_selection(&content).await {
                        Ok(data) => {
                            let fp = fingerprint(&data);
                            if last_value.as_ref() != Some(&fp) {
                                match mon.write(data).await {
                                    Ok(()) => {
                                        last_value = Some(fp);
                                    }
                                    Err(err) => {
                                        tracing::warn!(
                                            "[hyperclixd] write system clipboard failed: {err:#}"
                                        );
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            tracing::warn!("[hyperclixd] build remote clipboard selection failed: {err:#}");
                        }
                    }
                }
                let dto = content_to_dto(&content);
                daemon.record_clipboard_entry(ClipboardHistoryEntry {
                    direction: "incoming".into(),
                    timestamp_ms: now_epoch_ms(),
                    content: dto.clone(),
                }).await;
                if let Some(em) = daemon.emitter()
                    && let Ok(json) = serde_json::to_string(&dto)
                {
                    let _ = HyperClixDaemon::clipboard_content_received(&em, &json).await;
                }
                daemon
                    .emit_phase(&format!("clipboard: synced phone -> local ({})", summary(&content)))
                    .await;
            }
        }
    };

    if let Some(mon) = native {
        let _ = mon.stop().await;
    }
    result
}

fn ensure_running(state: &ClipboardState) -> Result<()> {
    match state {
        ClipboardState::Running => Ok(()),
        ClipboardState::Closed(reason) => bail!("clipboard sync closed: {reason}"),
        ClipboardState::Failed(reason) => bail!("clipboard sync failed: {reason}"),
    }
}

fn fingerprint(data: &SelectionData) -> Vec<u8> {
    let mut hash = Sha256::new();
    for (mime, bytes) in &data.0 {
        hash.update((mime.len() as u64).to_be_bytes());
        hash.update(mime.as_bytes());
        hash.update((bytes.len() as u64).to_be_bytes());
        hash.update(bytes);
    }
    hash.finalize().to_vec()
}

async fn local_content(data: &SelectionData, cache: &Path) -> Result<ClipboardContent> {
    let mut content = ClipboardContent {
        text: data.text().map(str::to_owned),
        html: data
            .0
            .get("text/html")
            .map(|bytes| String::from_utf8(bytes.clone()))
            .transpose()
            .context("local HTML is not valid UTF-8")?,
        files: Vec::new(),
    };
    if let Some(uris) = data
        .0
        .get("text/uri-list")
        .or_else(|| data.0.get("x-special/gnome-copied-files"))
    {
        for uri in std::str::from_utf8(uris)?.lines().map(str::trim) {
            if uri.is_empty() || uri.starts_with('#') || uri == "copy" || uri == "cut" {
                continue;
            }
            if let Some(path) = file_uri_to_path(uri)
                && tokio::fs::metadata(&path)
                    .await
                    .is_ok_and(|meta| meta.is_file())
            {
                let mime = guess_mime_from_path(&path);
                content.files.push(ClipboardFile {
                    path,
                    mime_type: mime,
                });
            }
        }
    }
    if content.files.is_empty()
        && let Some((mime, bytes)) = data.0.iter().find(|(mime, _)| mime.starts_with("image/"))
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::create_dir_all(cache).await?;
        tokio::fs::set_permissions(cache, std::fs::Permissions::from_mode(0o700)).await?;
        let extension = match mime.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            _ => "bmp",
        };
        let path = cache.join(format!("local-{:x}.{extension}", Sha256::digest(bytes)));
        let mut options = tokio::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true).mode(0o600);
        let mut file = options.open(&path).await?;
        use tokio::io::AsyncWriteExt;
        file.write_all(bytes).await?;
        content.files.push(ClipboardFile {
            path,
            mime_type: mime.clone(),
        });
    }
    Ok(content)
}

async fn remote_selection(content: &ClipboardContent) -> Result<SelectionData> {
    let mut data = SelectionData::default();
    if let Some(text) = &content.text {
        data.0
            .insert("text/plain;charset=utf-8".into(), text.as_bytes().to_vec());
    }
    if let Some(html) = &content.html {
        data.0.insert("text/html".into(), html.as_bytes().to_vec());
    }
    if !content.files.is_empty() {
        let uris: Vec<String> = content
            .files
            .iter()
            .map(|file| path_to_file_uri(&file.path))
            .collect();
        data.0.insert(
            "text/uri-list".into(),
            format!("{}\r\n", uris.join("\r\n")).into_bytes(),
        );
        data.0.insert(
            "x-special/gnome-copied-files".into(),
            format!("copy\n{}", uris.join("\n")).into_bytes(),
        );
        if content.files.len() == 1 && content.files[0].mime_type.starts_with("image/") {
            let file = &content.files[0];
            let bytes = tokio::fs::read(&file.path).await?;
            if file.mime_type == "image/universal-bmp" {
                let png = tokio::task::spawn_blocking(move || -> Result<Vec<u8>> {
                    let img = image::load_from_memory_with_format(&bytes, image::ImageFormat::Bmp)
                        .context("failed to decode phone clipboard BMP image")?;
                    let mut out = Cursor::new(Vec::new());
                    img.write_to(&mut out, image::ImageFormat::Png)
                        .context("failed to transcode clipboard BMP to PNG")?;
                    Ok(out.into_inner())
                })
                .await
                .context("BMP transcode task failed")??;
                data.0.insert("image/png".into(), png);
            } else {
                data.0.insert(file.mime_type.clone(), bytes);
            }
        }
    }
    Ok(data)
}

fn summary(content: &ClipboardContent) -> String {
    let mut kinds = Vec::new();
    if content.text.is_some() {
        kinds.push("text".to_owned());
    }
    if content.html.is_some() {
        kinds.push("HTML".to_owned());
    }
    if !content.files.is_empty() {
        kinds.push(format!("{} file(s)", content.files.len()));
    }
    kinds.join(", ")
}

pub(crate) fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    let url = url::Url::parse(uri).ok()?;
    (url.scheme() == "file")
        .then(|| url.to_file_path().ok())
        .flatten()
}

pub(crate) fn path_to_file_uri(path: &Path) -> String {
    url::Url::from_file_path(path)
        .map(String::from)
        .unwrap_or_default()
}

pub(crate) fn guess_mime_from_path(path: &Path) -> String {
    mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_uri_round_trip_handles_spaces_and_unicode() {
        let path = Path::new("/tmp/HyperClix 测试/photo 01.png");
        let uri = path_to_file_uri(path);
        assert!(uri.starts_with("file:///tmp/HyperClix%20"));
        assert_eq!(file_uri_to_path(&uri).as_deref(), Some(path));
        assert_eq!(
            file_uri_to_path("file://localhost/home/user/a%20b.txt").as_deref(),
            Some(Path::new("/home/user/a b.txt"))
        );
    }

    #[test]
    fn mime_guessing_maps_common_types() {
        assert_eq!(guess_mime_from_path(Path::new("a.PNG")), "image/png");
        assert_eq!(
            guess_mime_from_path(Path::new("doc.pdf")),
            "application/pdf"
        );
        assert_eq!(
            guess_mime_from_path(Path::new("clip.mkv")),
            "video/x-matroska"
        );
        assert_eq!(guess_mime_from_path(Path::new("clip.webm")), "video/webm");
        assert_eq!(
            guess_mime_from_path(Path::new("unknown.nonexistent_ext")),
            "application/octet-stream"
        );
    }
}
