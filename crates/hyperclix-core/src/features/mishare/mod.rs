//! MiShare file transfer over LAN and Wi-Fi Direct.

mod express;
mod receive;

use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, bail, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::{
    io::AsyncReadExt,
    sync::{broadcast, watch},
};
use uuid::Uuid;

use crate::{
    Result,
    protocol::messages::mishare::{WireFileInfo, request_envelope},
    session::Session,
};

const TRANSFER_SERVICE: &str = crate::protocol::service::MISHARE_TRANSFER;
const PC_TRANSFER_SERVICE: &str = crate::protocol::service::PC_MISHARE_TRANSFER;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FileInfo {
    pub name: String,
    pub size: u64,
    pub id: String,
    pub hash: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransferredFile {
    pub info: FileInfo,
    pub path: PathBuf,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TransferSummary {
    pub files: Vec<TransferredFile>,
    pub bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum TransferEvent {
    Preparing,
    /// The receiver is online and waiting for a phone to send a file task.
    WaitingForIncoming,
    /// An outgoing offer has been sent and the phone must accept it.
    WaitingForPhone,
    Offer(Vec<FileInfo>),
    Progress {
        filename: String,
        transferred: u64,
        total: u64,
        file_index: usize,
        file_count: usize,
    },
    FileComplete(TransferredFile),
    Complete(TransferSummary),
    Cancelled,
    Failed(String),
}

#[derive(Clone)]
pub struct TransferTask {
    events: broadcast::Sender<TransferEvent>,
    state: watch::Receiver<TransferEvent>,
    cancel: watch::Sender<bool>,
}

impl TransferTask {
    pub fn subscribe(&self) -> broadcast::Receiver<TransferEvent> {
        self.events.subscribe()
    }
    pub fn state(&self) -> TransferEvent {
        self.state.borrow().clone()
    }
    pub fn cancel(&self) {
        self.cancel.send_replace(true);
    }
    pub async fn wait(&self) -> Result<TransferSummary> {
        let mut state = self.state.clone();
        loop {
            match state.borrow().clone() {
                TransferEvent::Complete(summary) => return Ok(summary),
                TransferEvent::Cancelled => bail!("file transfer cancelled"),
                TransferEvent::Failed(error) => bail!("{error}"),
                _ => {}
            }
            state.changed().await.context("file transfer task exited")?;
        }
    }
}

#[derive(Clone)]
pub struct MiShare {
    session: Session,
    device_name: String,
}

impl MiShare {
    pub fn new(session: Session, device_name: impl Into<String>) -> Self {
        Self {
            session,
            device_name: device_name.into(),
        }
    }

    pub fn send_files(&self, paths: Vec<PathBuf>) -> TransferTask {
        let this = self.clone();
        Self::spawn(move |context| async move {
            ensure!(
                matches!(
                    this.session.link_kind(),
                    Some(crate::LinkKind::Lan | crate::LinkKind::Direct)
                ),
                "MiShare requires a LAN or Wi-Fi Direct link"
            );
            this.send_express(paths, &context).await
        })
    }

    /// Listen for and accept one file task from the connected phone.
    ///
    /// When `flat` is `true`, files are saved directly inside `destination`
    /// without overwriting existing files (e.g. `photo (1).jpg`). When `flat`
    /// is `false`, each transfer is placed in its own timestamped subdirectory.
    pub fn receive_files_with_mode(&self, destination: PathBuf, flat: bool) -> TransferTask {
        let this = self.clone();
        Self::spawn(move |context| async move { this.receive(destination, flat, &context).await })
    }

    fn spawn<F, Fut>(operation: F) -> TransferTask
    where
        F: FnOnce(TaskContext) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<TransferSummary>> + Send + 'static,
    {
        let (events, _) = broadcast::channel(128);
        let (state_tx, state) = watch::channel(TransferEvent::Preparing);
        let (cancel, cancel_rx) = watch::channel(false);
        let context = TaskContext {
            events: events.clone(),
            state: state_tx,
            cancel: cancel_rx,
        };
        tokio::spawn(async move {
            let result = operation(context.clone()).await;
            let event = match result {
                Ok(summary) => TransferEvent::Complete(summary),
                Err(_) if *context.cancel.borrow() => TransferEvent::Cancelled,
                Err(error) => TransferEvent::Failed(format!("{error:#}")),
            };
            context.emit(event);
        });
        TransferTask {
            events,
            state,
            cancel,
        }
    }
}

#[derive(Clone)]
struct TaskContext {
    events: broadcast::Sender<TransferEvent>,
    state: watch::Sender<TransferEvent>,
    cancel: watch::Receiver<bool>,
}

impl TaskContext {
    fn emit(&self, event: TransferEvent) {
        match &event {
            TransferEvent::WaitingForIncoming => {
                tracing::info!("[mishare receive] receiver online; waiting for incoming file task");
            }
            TransferEvent::Offer(files) => {
                tracing::info!(
                    "[mishare] file offer: files={} bytes={}",
                    files.len(),
                    files.iter().map(|file| file.size).sum::<u64>()
                );
            }
            TransferEvent::FileComplete(file) => {
                tracing::info!("[mishare] file complete: bytes={}", file.info.size);
            }
            TransferEvent::Complete(summary) => {
                tracing::info!(
                    "[mishare] task completed: files={} bytes={}",
                    summary.files.len(),
                    summary.bytes
                );
            }
            TransferEvent::Cancelled => tracing::info!("[mishare] task cancelled"),
            TransferEvent::Failed(error) => tracing::info!("[mishare] task failed: {error}"),
            _ => {}
        }
        self.state.send_replace(event.clone());
        let _ = self.events.send(event);
    }
    fn check_cancel(&self) -> Result<()> {
        ensure!(!*self.cancel.borrow(), "file transfer task cancelled");
        Ok(())
    }
    async fn cancelled(&self) {
        let mut cancel = self.cancel.clone();
        if *cancel.borrow() {
            return;
        }
        let _ = cancel.changed().await;
    }
}

async fn file_info(path: &Path, context: &TaskContext) -> Result<FileInfo> {
    let metadata = tokio::fs::metadata(path)
        .await
        .with_context(|| format!("failed to stat file {}", path.display()))?;
    ensure!(
        metadata.is_file(),
        "expected a regular file: {}",
        path.display()
    );
    let mut source = tokio::fs::File::open(path).await?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 1024 * 1024];
    loop {
        context.check_cancel()?;
        let count = source.read(&mut buffer).await?;
        if count == 0 {
            break;
        }
        hash.update(&buffer[..count]);
    }
    let name = path
        .file_name()
        .context("filename is empty")?
        .to_string_lossy()
        .into_owned();
    let mime_type = mime_guess::from_path(path)
        .first_or_octet_stream()
        .essence_str()
        .to_owned();
    Ok(FileInfo {
        name,
        size: metadata.len(),
        id: Uuid::new_v4().to_string(),
        hash: hex::encode(hash.finalize()),
        mime_type,
    })
}

impl From<WireFileInfo> for FileInfo {
    fn from(wire: WireFileInfo) -> Self {
        Self {
            size: wire.size(),
            name: wire.name.unwrap_or_default(),
            id: wire.id.unwrap_or_default(),
            hash: wire.hash.unwrap_or_default(),
            mime_type: wire.mime_type.unwrap_or_default(),
        }
    }
}

impl From<&FileInfo> for WireFileInfo {
    fn from(info: &FileInfo) -> Self {
        Self {
            name: Some(info.name.clone()),
            size: Some(info.size),
            id: Some(info.id.clone()),
            hash: Some(info.hash.clone()),
            mime_type: Some(info.mime_type.clone()),
        }
    }
}

fn task_directory(destination: &Path) -> Result<PathBuf> {
    Ok(destination.join(format!(
        "HyperClix-{}-{}",
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_millis(),
        &Uuid::new_v4().to_string()[..8]
    )))
}

fn safe_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or("");
    let cleaned: String = base.chars().filter(|c| !c.is_control()).collect();
    let trimmed = cleaned
        .trim_start_matches(|c: char| c.is_whitespace() || c == '.')
        .trim_end();
    if trimmed.is_empty() {
        "file".into()
    } else {
        trimmed.to_owned()
    }
}

struct Outgoing {
    request_id: i32,
    files: Vec<(FileInfo, PathBuf)>,
    offer_bytes: Vec<u8>,
}

async fn prepare_outgoing(
    files: Vec<PathBuf>,
    device_name: &str,
    context: &TaskContext,
) -> Result<Outgoing> {
    ensure!(!files.is_empty(), "no files selected to send");
    let request_id = (rand::random::<u32>() & 0x7fff_ffff).max(1) as i32;
    let job_id = Uuid::new_v4().to_string();
    let mut infos = Vec::with_capacity(files.len());
    let mut wire_files = Vec::with_capacity(files.len());
    for path in files {
        context.check_cancel()?;
        let info = file_info(&path, context).await?;
        wire_files.push(WireFileInfo::from(&info));
        infos.push((info, path));
    }
    let offer_bytes = request_envelope(request_id, device_name.to_owned(), job_id, wire_files);
    Ok(Outgoing {
        request_id,
        files: infos,
        offer_bytes,
    })
}

#[cfg(test)]
mod tests {
    use super::safe_name;

    #[test]
    fn sanitizes_traversal_dotfiles_and_control_characters() {
        assert_eq!(safe_name("../../.bashrc"), "bashrc");
        assert_eq!(safe_name(r"..\..\.profile"), "profile");
        assert_eq!(safe_name(r"C:\Users\alice\dir\report.pdf"), "report.pdf");
        assert_eq!(safe_name("/etc/passwd"), "passwd");
        assert_eq!(safe_name(".ssh"), "ssh");
        assert_eq!(safe_name("...hidden.txt"), "hidden.txt");
        assert_eq!(safe_name(". .bashrc"), "bashrc");
        assert_eq!(safe_name("."), "file");
        assert_eq!(safe_name(".."), "file");
        assert_eq!(safe_name("   ...   "), "file");
        assert_eq!(safe_name(""), "file");
        assert_eq!(safe_name("dir/"), "file");
        assert_eq!(safe_name(r"dir\"), "file");
        assert_eq!(safe_name("a\0b\nc\r\td.txt"), "abcd.txt");
        assert_eq!(safe_name("photo 01.png"), "photo 01.png");
        assert_eq!(safe_name("  photo 01.png  "), "photo 01.png");
    }
}
