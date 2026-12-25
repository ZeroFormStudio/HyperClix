//! Daemon-wide singleton bridge between Wayland/X11 system clipboard and all
//! clipboard-enabled peer sessions.
//!
//! Model:
//! - Linux local clipboard copy -> broadcast to all attached peer sessions.
//! - Any peer session copy -> write to Linux local clipboard (fingerprint-suppressed
//!   against echo; never re-relayed back to other peers by Linux).
pub(crate) mod native;
mod x11;

use crate::state::HyperClixDaemon;
use anyhow::{Context, Result, bail};
use hyperclix_core::{
    clipboard::{Clipboard, ClipboardContent, ClipboardFile, ClipboardState},
    paths,
};
use hyperclix_ipc::{ClipboardContentDto, ClipboardFileDto, ClipboardHistoryEntry};
use native::{NativeMonitor, SelectionData};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, VecDeque},
    io::Cursor,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::{
    sync::{mpsc, oneshot},
    task::{AbortHandle, JoinHandle},
};

const PENDING_ECHO_TTL: Duration = Duration::from_secs(2);
const MAX_PENDING_ECHOES: usize = 16;

struct PendingRemoteWrite {
    primary: Vec<u8>,
    echo_fps: Vec<Vec<u8>>,
    recorded_at: Instant,
    observed: bool,
}

#[derive(Default)]
struct EchoTracker {
    current_primary: Option<Vec<u8>>,
    current_echo_fps: Vec<Vec<u8>>,
    pending_remote: VecDeque<PendingRemoteWrite>,
}

impl EchoTracker {
    fn prune_expired(&mut self, now: Instant) {
        while self
            .pending_remote
            .front()
            .is_some_and(|e| now.saturating_duration_since(e.recorded_at) > PENDING_ECHO_TTL)
        {
            self.pending_remote.pop_front();
        }
    }

    fn should_write_remote(&self, primary: &[u8]) -> bool {
        self.current_primary.as_deref() != Some(primary)
    }

    fn record_remote_write(&mut self, primary: Vec<u8>, echo_fps: Vec<Vec<u8>>, now: Instant) {
        self.prune_expired(now);
        self.current_primary = Some(primary.clone());
        self.current_echo_fps = echo_fps.clone();
        if self.pending_remote.len() >= MAX_PENDING_ECHOES {
            self.pending_remote.pop_front();
        }
        self.pending_remote.push_back(PendingRemoteWrite {
            primary,
            echo_fps,
            recorded_at: now,
            observed: false,
        });
    }

    fn should_suppress_local(&mut self, fp: &[u8], now: Instant) -> bool {
        self.prune_expired(now);
        if let Some(idx) = self.pending_remote.iter().rposition(|e| {
            e.echo_fps
                .iter()
                .any(|candidate| candidate.as_slice() == fp)
        }) {
            let is_latest = idx + 1 == self.pending_remote.len();
            if let Some(entry) = self.pending_remote.get_mut(idx) {
                entry.observed = true;
                if is_latest {
                    self.current_primary = Some(entry.primary.clone());
                    self.current_echo_fps = entry.echo_fps.clone();
                }
            }
            self.pending_remote.drain(..idx);
            return true;
        }
        self.current_primary.as_deref() == Some(fp)
            || self
                .current_echo_fps
                .iter()
                .any(|candidate| candidate.as_slice() == fp)
    }

    fn record_local_publish(&mut self, fp: Vec<u8>) {
        self.current_primary = Some(fp);
        self.current_echo_fps.clear();
        self.pending_remote.retain(|e| !e.observed);
    }

    fn reset(&mut self) {
        self.current_primary = None;
        self.current_echo_fps.clear();
        self.pending_remote.clear();
    }
}

struct PeerEntry {
    device_name: String,
    generation: u64,
    clipboard: Clipboard,
    task: AbortHandle,
}

enum HubCommand {
    Attach {
        device_id: String,
        device_name: String,
        generation: u64,
        clipboard: Clipboard,
    },
    Detach {
        device_id: String,
        reply: oneshot::Sender<()>,
    },
    SendText {
        device_id: String,
        text: String,
        reply: oneshot::Sender<Result<()>>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

enum PeerMessage {
    Content {
        device_id: String,
        generation: u64,
        content: ClipboardContent,
    },
    Ended {
        device_id: String,
        generation: u64,
        error: Option<String>,
    },
}

#[derive(Clone)]
pub(crate) struct ClipboardHub {
    tx: mpsc::Sender<HubCommand>,
}

impl ClipboardHub {
    pub(crate) fn spawn(daemon: HyperClixDaemon) -> Self {
        let (tx, rx) = mpsc::channel(64);
        tokio::spawn(run_hub(rx, daemon, paths::clipboard_cache_dir()));
        Self { tx }
    }

    pub(crate) async fn attach(
        &self,
        device_id: String,
        device_name: String,
        generation: u64,
        clipboard: Clipboard,
    ) {
        let _ = self
            .tx
            .send(HubCommand::Attach {
                device_id,
                device_name,
                generation,
                clipboard,
            })
            .await;
    }

    pub(crate) async fn detach(&self, device_id: &str) {
        let (reply, wait) = oneshot::channel();
        if self
            .tx
            .send(HubCommand::Detach {
                device_id: device_id.to_owned(),
                reply,
            })
            .await
            .is_ok()
        {
            let _ = wait.await;
        }
    }

    /// Send text to a specific `device_id`, or to all attached peers when `device_id` is empty.
    pub(crate) async fn send_text(&self, device_id: &str, text: &str) -> Result<()> {
        let (reply, wait) = oneshot::channel();
        self.tx
            .send(HubCommand::SendText {
                device_id: device_id.trim().to_owned(),
                text: text.to_owned(),
                reply,
            })
            .await
            .map_err(|_| anyhow::anyhow!("clipboard hub is not running"))?;
        wait.await
            .map_err(|_| anyhow::anyhow!("clipboard hub exited unexpectedly"))?
    }

    pub(crate) async fn shutdown(&self) {
        let (reply, wait) = oneshot::channel();
        if self.tx.send(HubCommand::Shutdown { reply }).await.is_ok() {
            let _ = wait.await;
        }
    }
}

async fn start_native(daemon: &HyperClixDaemon) -> Option<NativeMonitor> {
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
                "[hyperclixd] system clipboard watcher unavailable ({err:#}); falling back to remote/manual sync only"
            );
            daemon.emit_phase(&format!(
                "clipboard: system clipboard monitor unavailable ({err:#}); manual/remote sync only"
            ));
            None
        }
    }
}

fn spawn_peer_reader(
    device_id: String,
    generation: u64,
    clipboard: Clipboard,
    peer_tx: mpsc::Sender<PeerMessage>,
) -> AbortHandle {
    let task: JoinHandle<()> = tokio::spawn(async move {
        let mut remote = clipboard.subscribe();
        let mut channel_state = clipboard.closed();
        let initial_err = ensure_running(&channel_state.borrow()).err();
        if let Some(err) = initial_err {
            let _ = peer_tx
                .send(PeerMessage::Ended {
                    device_id,
                    generation,
                    error: Some(format!("{err:#}")),
                })
                .await;
            return;
        }
        let error = loop {
            tokio::select! {
                changed = channel_state.changed() => {
                    let state_err = ensure_running(&channel_state.borrow()).err();
                    if let Some(err) = state_err {
                        break Some(format!("{err:#}"));
                    }
                    if let Err(err) = changed {
                        break Some(format!("clipboard state watcher exited: {err}"));
                    }
                }
                content = remote.recv() => match content {
                    Ok(content) => {
                        if peer_tx.send(PeerMessage::Content {
                            device_id: device_id.clone(),
                            generation,
                            content,
                        }).await.is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break None,
                }
            }
        };
        let _ = peer_tx
            .send(PeerMessage::Ended {
                device_id,
                generation,
                error,
            })
            .await;
    });
    task.abort_handle()
}

async fn run_hub(mut rx: mpsc::Receiver<HubCommand>, daemon: HyperClixDaemon, cache: PathBuf) {
    let (peer_tx, mut peer_rx) = mpsc::channel::<PeerMessage>(64);
    let mut peers: BTreeMap<String, PeerEntry> = BTreeMap::new();
    let mut native: Option<NativeMonitor> = None;
    let mut echo_tracker = EchoTracker::default();

    loop {
        tokio::select! {
            cmd = rx.recv() => match cmd {
                Some(HubCommand::Attach { device_id, device_name, generation, clipboard }) => {
                    if let Some(prev) = peers.remove(&device_id) {
                        prev.task.abort();
                    }
                    let task = spawn_peer_reader(
                        device_id.clone(),
                        generation,
                        clipboard.clone(),
                        peer_tx.clone(),
                    );
                    peers.insert(
                        device_id,
                        PeerEntry {
                            device_name,
                            generation,
                            clipboard,
                            task,
                        },
                    );
                    if native.is_none() {
                        native = start_native(&daemon).await;
                    }
                }
                Some(HubCommand::Detach { device_id, reply }) => {
                    if let Some(prev) = peers.remove(&device_id) {
                        prev.task.abort();
                    }
                    stop_native_if_idle(&peers, &mut native, &mut echo_tracker).await;
                    let _ = reply.send(());
                }
                Some(HubCommand::SendText { device_id, text, reply }) => {
                    let res = handle_send_text(&peers, &device_id, &text, &daemon).await;
                    let _ = reply.send(res);
                }
                Some(HubCommand::Shutdown { reply }) => {
                    shutdown_hub(&mut peers, &mut native).await;
                    let _ = reply.send(());
                    break;
                }
                None => {
                    shutdown_hub(&mut peers, &mut native).await;
                    break;
                }
            },
            data = async {
                match native.as_mut() {
                    Some(mon) => mon.next().await,
                    None => std::future::pending().await,
                }
            } => {
                match data {
                    Ok(Some(data)) => {
                        let fp = fingerprint(&data);
                        if peers.is_empty()
                            || echo_tracker.should_suppress_local(&fp, Instant::now())
                        {
                            continue;
                        }
                        match local_content(&data, &cache).await {
                            Ok(content) => {
                                let mut delivered_ids = Vec::new();
                                let mut delivered_names = Vec::new();
                                for (dev_id, entry) in &peers {
                                    match entry.clipboard.publish(&content).await {
                                        Ok(()) => {
                                            delivered_ids.push(dev_id.clone());
                                            delivered_names.push(entry.device_name.clone());
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                "[hyperclixd] publish local clipboard to {dev_id} failed: {err:#}"
                                            );
                                        }
                                    }
                                }
                                if !delivered_names.is_empty() {
                                    echo_tracker.record_local_publish(fp);
                                    let target_label = record_outgoing(
                                        &daemon,
                                        delivered_ids,
                                        delivered_names,
                                        content_to_dto(&content),
                                    )
                                    .await;
                                    daemon.emit_phase(&format!(
                                        "clipboard: synced local -> {target_label} ({})",
                                        summary(&content)
                                    ));
                                }
                            }
                            Err(err) => {
                                tracing::warn!("[hyperclixd] convert local clipboard failed: {err:#}");
                            }
                        }
                    }
                    Ok(None) => {
                        tracing::warn!("[hyperclixd] system clipboard watcher stream ended");
                        native = None;
                    }
                    Err(err) => {
                        tracing::warn!("[hyperclixd] system clipboard watcher error: {err:#}");
                        native = None;
                    }
                }
            }
            msg = peer_rx.recv() => match msg {
                Some(PeerMessage::Content { device_id, generation, content }) => {
                    let Some(entry) = peers.get(&device_id).filter(|e| e.generation == generation) else {
                        continue;
                    };
                    let device_name = entry.device_name.clone();
                    if let Some(mon) = native.as_ref() {
                        match remote_selection(&content).await {
                            Ok(data) => {
                                let primary = fingerprint(&data);
                                if echo_tracker.should_write_remote(&primary) {
                                    let echo_fps = echo_fingerprints(&data);
                                    match mon.write(data).await {
                                        Ok(()) => {
                                            echo_tracker.record_remote_write(
                                                primary,
                                                echo_fps,
                                                Instant::now(),
                                            );
                                        }
                                        Err(err) => {
                                            tracing::warn!(
                                                "[hyperclixd] write system clipboard from {device_id} failed: {err:#}"
                                            );
                                        }
                                    }
                                }
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "[hyperclixd] build remote clipboard selection from {device_id} failed: {err:#}"
                                );
                            }
                        }
                    }
                    let dto = content_to_dto(&content);
                    daemon
                        .record_clipboard_entry(ClipboardHistoryEntry {
                            direction: "incoming".into(),
                            device_id: Some(device_id.clone()),
                            device_name: device_name.clone(),
                            timestamp_ms: now_epoch_ms(),
                            content: dto,
                        })
                        .await;
                    daemon.emit_phase(&format!(
                        "clipboard: synced {device_name} -> local ({})",
                        summary(&content)
                    ));
                }
                Some(PeerMessage::Ended { device_id, generation, error }) => {
                    let matches = peers
                        .get(&device_id)
                        .is_some_and(|e| e.generation == generation);
                    if !matches {
                        continue;
                    }
                    peers.remove(&device_id);
                    stop_native_if_idle(&peers, &mut native, &mut echo_tracker).await;
                    if let Some(err) = error {
                        tracing::warn!(
                            "[hyperclixd] clipboard sync ended for {device_id}: {err}"
                        );
                        daemon
                            .emit_error(Some(&device_id), &format!("clipboard sync: {err}"))
                            .await;
                    }
                    daemon
                        .clear_stale_clipboard(&device_id, generation)
                        .await;
                }
                None => break,
            }
        }
    }
}

async fn stop_native_if_idle(
    peers: &BTreeMap<String, PeerEntry>,
    native: &mut Option<NativeMonitor>,
    echo_tracker: &mut EchoTracker,
) {
    if peers.is_empty()
        && let Some(mon) = native.take()
    {
        let _ = mon.stop().await;
        echo_tracker.reset();
    }
}

async fn shutdown_hub(peers: &mut BTreeMap<String, PeerEntry>, native: &mut Option<NativeMonitor>) {
    for (_, entry) in std::mem::take(peers) {
        entry.task.abort();
    }
    if let Some(mon) = native.take() {
        let _ = mon.stop().await;
    }
}

async fn record_outgoing(
    daemon: &HyperClixDaemon,
    mut delivered_ids: Vec<String>,
    delivered_names: Vec<String>,
    content: ClipboardContentDto,
) -> String {
    let single_id = (delivered_ids.len() == 1).then(|| delivered_ids.remove(0));
    let target_label = delivered_names.join(", ");
    daemon
        .record_clipboard_entry(ClipboardHistoryEntry {
            direction: "outgoing".into(),
            device_id: single_id,
            device_name: target_label.clone(),
            timestamp_ms: now_epoch_ms(),
            content,
        })
        .await;
    target_label
}

async fn handle_send_text(
    peers: &BTreeMap<String, PeerEntry>,
    device_id: &str,
    text: &str,
    daemon: &HyperClixDaemon,
) -> Result<()> {
    let targets: Vec<(&String, &PeerEntry)> = if device_id.is_empty() {
        peers.iter().collect()
    } else {
        match peers.get_key_value(device_id) {
            Some(pair) => vec![pair],
            None => bail!("clipboard sync is not enabled for device `{device_id}`"),
        }
    };
    if targets.is_empty() {
        bail!("clipboard sync is not enabled on any connected device");
    }
    let mut delivered_ids = Vec::new();
    let mut delivered_names = Vec::new();
    let mut last_err = None;
    for (dev_id, entry) in targets {
        match entry.clipboard.send_text(text).await {
            Ok(()) => {
                delivered_ids.push(dev_id.clone());
                delivered_names.push(entry.device_name.clone());
            }
            Err(err) => {
                tracing::warn!("[hyperclixd] send clipboard text to {dev_id} failed: {err:#}");
                last_err = Some(err);
            }
        }
    }
    if delivered_names.is_empty() {
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("failed to send clipboard text")));
    }
    record_outgoing(
        daemon,
        delivered_ids,
        delivered_names,
        ClipboardContentDto {
            text: Some(text.to_owned()),
            ..Default::default()
        },
    )
    .await;
    Ok(())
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

fn ensure_running(state: &ClipboardState) -> Result<()> {
    match state {
        ClipboardState::Running => Ok(()),
        ClipboardState::Closed(reason) => bail!("clipboard sync closed: {reason}"),
    }
}

fn update_tagged_slice(hash: &mut Sha256, tag: &[u8], bytes: &[u8]) {
    hash.update((tag.len() as u64).to_be_bytes());
    hash.update(tag);
    hash.update((bytes.len() as u64).to_be_bytes());
    hash.update(bytes);
}

fn canonical_uri_lines(uri_bytes: &[u8]) -> Option<Vec<&str>> {
    let uris = std::str::from_utf8(uri_bytes).ok()?;
    let lines: Vec<&str> = uris
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect();
    (!lines.is_empty()).then_some(lines)
}

fn fingerprint_parts(
    text: Option<&[u8]>,
    html: Option<&[u8]>,
    uri_list: Option<&[u8]>,
    image: Option<(&str, &[u8])>,
) -> Vec<u8> {
    let mut hash = Sha256::new();
    if let Some(bytes) = text {
        update_tagged_slice(&mut hash, b"text", bytes);
    }
    if let Some(bytes) = html {
        update_tagged_slice(&mut hash, b"html", bytes);
    }
    if let Some(bytes) = uri_list {
        if let Some(lines) = canonical_uri_lines(bytes) {
            hash.update((lines.len() as u64).to_be_bytes());
            for line in lines {
                update_tagged_slice(&mut hash, b"uri", line.as_bytes());
            }
        } else if std::str::from_utf8(bytes).is_err() {
            update_tagged_slice(&mut hash, b"uri-raw", bytes);
        }
    }
    if let Some((mime, bytes)) = image {
        update_tagged_slice(&mut hash, b"image-mime", mime.as_bytes());
        update_tagged_slice(&mut hash, b"image", bytes);
    }
    hash.finalize().to_vec()
}

pub(crate) fn fingerprint(data: &SelectionData) -> Vec<u8> {
    let text = data.text_bytes();
    let html = data.0.get("text/html").map(Vec::as_slice);
    let uri_list = data.0.get("text/uri-list").map(Vec::as_slice);
    let image = native::select_image_mime(data.0.keys())
        .and_then(|mime| data.0.get(mime).map(|bytes| (mime, bytes.as_slice())));
    if text.is_some() || html.is_some() || uri_list.is_some() || image.is_some() {
        return fingerprint_parts(text, html, uri_list, image);
    }
    let mut hash = Sha256::new();
    for (mime, bytes) in &data.0 {
        update_tagged_slice(&mut hash, mime.as_bytes(), bytes);
    }
    hash.finalize().to_vec()
}

fn echo_fingerprints(data: &SelectionData) -> Vec<Vec<u8>> {
    let mut out = vec![fingerprint(data)];
    let mut push_unique = |fp: Vec<u8>| {
        if !out.iter().any(|existing| existing == &fp) {
            out.push(fp);
        }
    };
    let text = data.text_bytes();
    let html = data.0.get("text/html").map(Vec::as_slice);
    let uri_list = data.0.get("text/uri-list").map(Vec::as_slice);

    if text.is_some() && html.is_some() {
        push_unique(fingerprint_parts(text, None, uri_list, None));
    }

    let images: Vec<(&str, &[u8])> = data
        .0
        .iter()
        .filter(|(mime, _)| mime.starts_with("image/"))
        .map(|(mime, bytes)| (mime.as_str(), bytes.as_slice()))
        .collect();
    if !images.is_empty() {
        if uri_list.is_some() {
            push_unique(fingerprint_parts(text, html, uri_list, None));
        }
        for &(mime, bytes) in &images {
            push_unique(fingerprint_parts(text, html, None, Some((mime, bytes))));
            if uri_list.is_some() {
                push_unique(fingerprint_parts(text, html, uri_list, Some((mime, bytes))));
            }
        }
    }
    out
}

async fn local_content(data: &SelectionData, cache: &Path) -> Result<ClipboardContent> {
    let mut content = ClipboardContent {
        text: data.text().map(str::to_owned),
        html: data
            .0
            .get("text/html")
            .and_then(|b| std::str::from_utf8(b).ok())
            .map(str::to_owned),
        files: Vec::new(),
    };
    if let Some(uri_bytes) = data.0.get("text/uri-list")
        && let Some(lines) = canonical_uri_lines(uri_bytes)
    {
        for trimmed in lines {
            if let Some(path) = file_uri_to_path(trimmed)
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
    if content.files.is_empty() {
        for (mime, ext) in [
            ("image/png", "png"),
            ("image/jpeg", "jpg"),
            ("image/webp", "webp"),
            ("image/bmp", "bmp"),
            ("image/gif", "gif"),
        ] {
            if let Some(bytes) = data.0.get(mime)
                && !bytes.is_empty()
            {
                tokio::fs::create_dir_all(cache).await?;
                let file_path = cache.join(format!("clip-{}.{ext}", uuid::Uuid::new_v4().simple()));
                tokio::fs::write(&file_path, bytes)
                    .await
                    .context("write local clipboard image cache")?;
                prune_clip_cache(cache, 16).await;
                content.files.push(ClipboardFile {
                    path: file_path,
                    mime_type: mime.to_owned(),
                });
                break;
            }
        }
    }
    if content.text.is_none() && content.html.is_none() && content.files.is_empty() {
        bail!("unsupported local clipboard selection");
    }
    Ok(content)
}

async fn remote_selection(content: &ClipboardContent) -> Result<SelectionData> {
    let mut map = BTreeMap::new();
    if let Some(text) = &content.text {
        map.insert("text/plain;charset=utf-8".into(), text.as_bytes().to_vec());
    }
    if let Some(html) = &content.html {
        map.insert("text/html".into(), html.as_bytes().to_vec());
    }
    if !content.files.is_empty() {
        let mut uris = Vec::new();
        for file in &content.files {
            if let Some(uri) = path_to_file_uri(&file.path) {
                uris.push(uri);
            }
        }
        if !uris.is_empty() {
            let joined = format!("{}\r\n", uris.join("\r\n"));
            map.insert("text/uri-list".into(), joined.into_bytes());
        }
        if content.files.len() == 1 && content.files[0].mime_type.starts_with("image/") {
            let file = &content.files[0];
            if let Ok(bytes) = tokio::fs::read(&file.path).await {
                if file.mime_type == "image/png" {
                    map.insert("image/png".into(), bytes);
                } else {
                    map.insert(file.mime_type.clone(), bytes.clone());
                    let png_bytes = tokio::task::spawn_blocking(move || {
                        let img = image::load_from_memory(&bytes).ok()?;
                        let mut out = Vec::new();
                        img.write_to(&mut Cursor::new(&mut out), image::ImageFormat::Png)
                            .ok()?;
                        Some(out)
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(png_bytes) = png_bytes {
                        map.insert("image/png".into(), png_bytes);
                    }
                }
            }
        }
    }
    if map.is_empty() {
        bail!("empty remote clipboard content");
    }
    Ok(SelectionData(map))
}

async fn prune_clip_cache(cache: &Path, keep: usize) {
    let Ok(mut rd) = tokio::fs::read_dir(cache).await else {
        return;
    };
    let mut entries = Vec::new();
    while let Ok(Some(entry)) = rd.next_entry().await {
        let name = entry.file_name();
        if !name.to_string_lossy().starts_with("clip-") {
            continue;
        }
        if let Ok(meta) = entry.metadata().await
            && let Ok(modified) = meta.modified()
        {
            entries.push((modified, entry.path()));
        }
    }
    if entries.len() <= keep {
        return;
    }
    entries.sort_by_key(|(modified, _)| *modified);
    for (_, path) in entries.into_iter().rev().skip(keep) {
        let _ = tokio::fs::remove_file(path).await;
    }
}

fn summary(content: &ClipboardContent) -> String {
    let mut parts = Vec::new();
    if let Some(text) = &content.text {
        parts.push(format!("text={}B", text.len()));
    }
    if let Some(html) = &content.html {
        parts.push(format!("html={}B", html.len()));
    }
    if !content.files.is_empty() {
        parts.push(format!("files={}", content.files.len()));
    }
    parts.join(", ")
}

fn file_uri_to_path(uri: &str) -> Option<PathBuf> {
    url::Url::parse(uri)
        .ok()
        .filter(|u| u.scheme() == "file")
        .and_then(|u| u.to_file_path().ok())
}

fn path_to_file_uri(path: &Path) -> Option<String> {
    url::Url::from_file_path(path).ok().map(String::from)
}

fn guess_mime_from_path(path: &Path) -> String {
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
        let original = PathBuf::from("/tmp/hyperclix test/中文 文件 (1).png");
        let uri = path_to_file_uri(&original).expect("absolute path should encode as file URI");
        assert!(uri.starts_with("file:///tmp/hyperclix%20test/"));
        let decoded = file_uri_to_path(&uri).expect("file URI should decode back to path");
        assert_eq!(decoded, original);
        assert!(file_uri_to_path("https://example.com/a.png").is_none());
    }

    #[test]
    fn mime_guessing_maps_common_types() {
        assert_eq!(guess_mime_from_path(Path::new("photo.png")), "image/png");
        assert_eq!(guess_mime_from_path(Path::new("photo.JPEG")), "image/jpeg");
        assert_eq!(
            guess_mime_from_path(Path::new("doc.pdf")),
            "application/pdf"
        );
        assert_eq!(
            guess_mime_from_path(Path::new("unknown.hyperclixbin")),
            "application/octet-stream"
        );
    }

    #[test]
    fn fingerprint_distinguishes_different_clipboard_payloads() {
        let mut a = BTreeMap::new();
        a.insert("text/plain".into(), b"hello".to_vec());
        let mut b = BTreeMap::new();
        b.insert("text/plain".into(), b"world".to_vec());
        assert_eq!(
            fingerprint(&SelectionData(a.clone())),
            fingerprint(&SelectionData(a))
        );
        assert_ne!(
            fingerprint(&SelectionData(BTreeMap::from([(
                "text/plain".into(),
                b"hello".to_vec()
            )]))),
            fingerprint(&SelectionData(b))
        );
    }

    #[test]
    fn fingerprint_normalizes_text_aliases_uri_line_endings_and_images() {
        let utf8_only = SelectionData(BTreeMap::from([(
            "text/plain;charset=utf-8".into(),
            b"hello".to_vec(),
        )]));
        let plain_only = SelectionData(BTreeMap::from([("text/plain".into(), b"hello".to_vec())]));
        let both_text = SelectionData(BTreeMap::from([
            ("text/plain;charset=utf-8".into(), b"hello".to_vec()),
            ("text/plain".into(), b"hello".to_vec()),
        ]));
        assert_eq!(fingerprint(&utf8_only), fingerprint(&plain_only));
        assert_eq!(fingerprint(&utf8_only), fingerprint(&both_text));

        let uri_crlf = SelectionData(BTreeMap::from([(
            "text/uri-list".into(),
            b"file:///tmp/a.png\r\n".to_vec(),
        )]));
        let uri_lf = SelectionData(BTreeMap::from([(
            "text/uri-list".into(),
            b"# comment\nfile:///tmp/a.png\n".to_vec(),
        )]));
        assert_eq!(fingerprint(&uri_crlf), fingerprint(&uri_lf));

        let multi_image = SelectionData(BTreeMap::from([
            ("text/uri-list".into(), b"file:///tmp/a.jpg\r\n".to_vec()),
            ("image/jpeg".into(), b"jpg-bytes".to_vec()),
            ("image/png".into(), b"png-bytes".to_vec()),
        ]));
        let read_back_image = SelectionData(BTreeMap::from([
            ("text/uri-list".into(), b"file:///tmp/a.jpg\r\n".to_vec()),
            ("image/png".into(), b"png-bytes".to_vec()),
        ]));
        assert_eq!(fingerprint(&multi_image), fingerprint(&read_back_image));
    }

    #[tokio::test]
    async fn remote_selection_round_trip_suppresses_direct_and_manager_echoes() {
        let now = Instant::now();
        let mut tracker = EchoTracker::default();

        // Plain text: remote_selection emits canonical UTF-8 MIME only and matches watcher read-back.
        let text_sel = remote_selection(&ClipboardContent {
            text: Some("hello from phone".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(!text_sel.0.contains_key("text/plain"));
        let text_primary = fingerprint(&text_sel);
        tracker.record_remote_write(text_primary, echo_fingerprints(&text_sel), now);
        let watched_text = SelectionData(BTreeMap::from([(
            "text/plain;charset=utf-8".into(),
            b"hello from phone".to_vec(),
        )]));
        assert!(tracker.should_suppress_local(&fingerprint(&watched_text), now));

        // Rich text: plain-text-only clipboard manager takeover is also suppressed.
        let rich_sel = remote_selection(&ClipboardContent {
            text: Some("styled".into()),
            html: Some("<b>styled</b>".into()),
            ..Default::default()
        })
        .await
        .unwrap();
        tracker.record_remote_write(fingerprint(&rich_sel), echo_fingerprints(&rich_sel), now);
        let stripped_text = SelectionData(BTreeMap::from([(
            "text/plain;charset=utf-8".into(),
            b"styled".to_vec(),
        )]));
        assert!(tracker.should_suppress_local(&fingerprint(&stripped_text), now));

        // Non-PNG image: direct watcher (PNG + URI) and manager takeovers (PNG-only, URI LF, JPEG-only)
        // must all be suppressed.
        let tmp_path =
            std::env::temp_dir().join(format!("hyperclix-clip-test-{}.jpg", uuid::Uuid::new_v4()));
        let img = image::RgbImage::from_pixel(2, 2, image::Rgb([10, 20, 30]));
        img.save(&tmp_path).unwrap();
        let img_sel = remote_selection(&ClipboardContent {
            files: vec![ClipboardFile {
                path: tmp_path.clone(),
                mime_type: "image/jpeg".into(),
            }],
            ..Default::default()
        })
        .await
        .unwrap();
        let _ = std::fs::remove_file(&tmp_path);

        let png_bytes = img_sel.0.get("image/png").unwrap().clone();
        let jpg_bytes = img_sel.0.get("image/jpeg").unwrap().clone();
        let uri_crlf = img_sel.0.get("text/uri-list").unwrap().clone();
        let uri_lf = String::from_utf8(uri_crlf.clone())
            .unwrap()
            .replace("\r\n", "\n")
            .into_bytes();

        tracker.record_remote_write(fingerprint(&img_sel), echo_fingerprints(&img_sel), now);
        for variant in [
            SelectionData(BTreeMap::from([
                ("text/uri-list".into(), uri_crlf),
                ("image/png".into(), png_bytes.clone()),
            ])),
            SelectionData(BTreeMap::from([("image/png".into(), png_bytes)])),
            SelectionData(BTreeMap::from([("image/jpeg".into(), jpg_bytes)])),
            SelectionData(BTreeMap::from([("text/uri-list".into(), uri_lf)])),
        ] {
            assert!(tracker.should_suppress_local(&fingerprint(&variant), now));
        }
    }

    #[test]
    fn echo_tracker_handles_races_and_allows_normal_bidirectional_sync() {
        let sel = |text: &str| {
            SelectionData(BTreeMap::from([(
                "text/plain;charset=utf-8".into(),
                text.as_bytes().to_vec(),
            )]))
        };
        let t0 = Instant::now();
        let mut tracker = EchoTracker::default();

        // Race A: rapid consecutive remote writes B1 and B2 before monitor drains.
        let b1 = sel("B1");
        let b2 = sel("B2");
        tracker.record_remote_write(fingerprint(&b1), echo_fingerprints(&b1), t0);
        tracker.record_remote_write(fingerprint(&b2), echo_fingerprints(&b2), t0);
        assert!(tracker.should_suppress_local(&fingerprint(&b1), t0));
        assert!(tracker.should_suppress_local(&fingerprint(&b2), t0));

        // New genuine local copy C is allowed.
        let c = sel("C");
        assert!(!tracker.should_suppress_local(&fingerprint(&c), t0));
        tracker.record_local_publish(fingerprint(&c));

        // Re-copying B2 after C was published (and B2 was already observed) is allowed immediately.
        assert!(!tracker.should_suppress_local(&fingerprint(&b2), t0));

        // Race B: local copy A arrives from monitor AFTER remote write D was issued.
        let a = sel("A");
        let d = sel("D");
        tracker.record_remote_write(fingerprint(&d), echo_fingerprints(&d), t0);
        assert!(!tracker.should_suppress_local(&fingerprint(&a), t0));
        tracker.record_local_publish(fingerprint(&a));
        // Pending unobserved remote write D is still suppressed when drained next,
        // and restores current clipboard to D.
        assert!(tracker.should_suppress_local(&fingerprint(&d), t0));
        assert!(!tracker.should_write_remote(&fingerprint(&d)));

        // Unobserved remote write E (e.g., dropped at Wayland/X11 source) expires after TTL
        // so user can later re-copy E after copying F.
        let e = sel("E");
        let f = sel("F");
        tracker.record_remote_write(fingerprint(&e), echo_fingerprints(&e), t0);
        assert!(!tracker.should_suppress_local(&fingerprint(&f), t0));
        tracker.record_local_publish(fingerprint(&f));
        let after_ttl = t0 + PENDING_ECHO_TTL + Duration::from_millis(1);
        assert!(!tracker.should_suppress_local(&fingerprint(&e), after_ttl));
    }
}
