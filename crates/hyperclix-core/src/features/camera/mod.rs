//! Distributed camera control and the negotiated AES-CBC preview format.
//!
//! `CameraPreview::open` reuses the session-scoped hardware association, opens
//! the command channel and runs the camera RPC sequence. `close` ends only the
//! preview; the association stays until the device session ends.
mod association;
mod rpc;
mod types;

use crate::{
    Result,
    session::{Channel, ChannelEvent, Session},
};
use association::{CameraRuntime, reassociate};
use rpc::{
    cleanup_timeout, is_retryable, metadata_exchange, reassociate_timeout, rpc_exchange,
    select_hardware, version_timeout,
};
use serde_json::json;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tokio::sync::{Mutex, broadcast};

pub use types::{CameraMediaConfig, CameraOptions, CameraStream};

const SERVICE: &str = crate::protocol::service::CAMERA_COMMAND;
const METADATA_SERVICE: &str = crate::protocol::service::CAMERA_METADATA;
const P2P_SERVICE: &str = crate::protocol::service::CAMERA_P2P;
pub struct CameraPreview {
    command: Channel,
    local_ip: std::net::Ipv4Addr,
    bind_iface: Option<String>,
    runtime: Arc<CameraRuntime>,
    incoming: Mutex<Option<tokio::task::JoinHandle<Result<Channel>>>>,
    command_rx: Mutex<broadcast::Receiver<ChannelEvent>>,
    options: CameraOptions,
    config: CameraMediaConfig,
    closed: AtomicBool,
}
struct ActiveCamera(Arc<CameraRuntime>);
impl Drop for ActiveCamera {
    fn drop(&mut self) {
        self.0.association.release();
    }
}

impl Session {
    pub async fn open_camera(&self, options: CameraOptions) -> Result<CameraPreview> {
        CameraPreview::open(self, options).await
    }
}
impl CameraPreview {
    pub async fn open(session: &Session, options: CameraOptions) -> Result<Self> {
        let runtime = session.extension::<CameraRuntime>();
        let hardware = runtime.association.acquire(session, &options).await?;
        let claim = ActiveCamera(runtime.clone());
        let mut command = runtime.ensure_command(session, &options).await?;
        let mut command_rx = command.subscribe();
        let mut incoming = if let Some(channel) = runtime.retained_p2p().await {
            tracing::info!("[camera] reusing cameraP2P channel id={}", channel.id());
            None
        } else {
            let accept_session = session.clone();
            let accept_runtime = runtime.clone();
            Some(tokio::spawn(async move {
                let channel = accept_session.accept_channel(P2P_SERVICE).await?;
                accept_runtime.store_p2p(channel.clone()).await;
                Ok(channel)
            }))
        };
        let streams = vec![CameraStream::preview(options.width, options.height)];
        let (mut opened, mut result) = camera_open_sequence(
            &runtime,
            &command,
            &mut command_rx,
            &options,
            hardware.info.id(),
            &streams,
        )
        .await;
        if result.is_err() && command.is_closed() {
            tracing::info!("[camera] command channel closed; rebuilding and retrying once");
            let was_opened = opened;
            runtime.invalidate_command().await;
            match runtime.ensure_command(session, &options).await {
                Ok(channel) => {
                    command = channel;
                    command_rx = command.subscribe();
                }
                Err(error) => {
                    if let Some(task) = incoming.take() {
                        task.abort();
                    }
                    return Err(error.context("failed to rebuild phone camera command channel"));
                }
            }
            if was_opened {
                let id = runtime.next_id();
                let _ = rpc_exchange(
                    &command,
                    &mut command_rx,
                    "close",
                    Some(json!([1, options.camera_id, {"isComposing":false}])),
                    id,
                    cleanup_timeout(&options),
                )
                .await;
            }
            let (retried_open, retried) = camera_open_sequence(
                &runtime,
                &command,
                &mut command_rx,
                &options,
                hardware.info.id(),
                &streams,
            )
            .await;
            opened = retried_open;
            result = retried;
        }
        if result.as_ref().is_err_and(is_retryable) {
            tracing::info!("[camera] phone rejected open; reassociating and retrying once");
            if opened {
                let id = runtime.next_id();
                let _ = rpc_exchange(
                    &command,
                    &mut command_rx,
                    "close",
                    Some(json!([1, options.camera_id, {"isComposing":false}])),
                    id,
                    cleanup_timeout(&options),
                )
                .await;
                opened = false;
            }
            result = match reassociate(&hardware, reassociate_timeout(&options)).await {
                Ok(()) => {
                    let (retried_open, retried) = camera_open_sequence(
                        &runtime,
                        &command,
                        &mut command_rx,
                        &options,
                        hardware.info.id(),
                        &streams,
                    )
                    .await;
                    opened = retried_open;
                    retried
                }
                Err(error) => Err(error.context("failed to reassociate phone camera")),
            };
        }
        match result {
            Ok(config) => {
                let p2p_channel = runtime.retained_p2p().await;
                let local_ip = if let Some(p2p) = p2p_channel
                    && p2p.peer_ip() == config.ip
                    && !p2p.local_ip().is_unspecified()
                {
                    p2p.local_ip()
                } else if command.peer_ip() == config.ip && !command.local_ip().is_unspecified() {
                    command.local_ip()
                } else {
                    session.local_ip_for_peer(config.ip)
                };
                tracing::info!(
                    "[camera] feed={}:{} local_ip={} camera_id={} requested={}x{} output_streams={:?} video_format={}",
                    config.ip,
                    config.port,
                    local_ip,
                    options.camera_id,
                    options.width,
                    options.height,
                    config.output_streams,
                    config.video_format,
                );
                let bind_iface = session.bind_iface();
                std::mem::forget(claim);
                Ok(Self {
                    command,
                    local_ip,
                    bind_iface,
                    runtime,
                    incoming: Mutex::new(incoming),
                    command_rx: Mutex::new(command_rx),
                    options,
                    config,
                    closed: AtomicBool::new(false),
                })
            }
            Err(error) => {
                if let Some(task) = incoming.take() {
                    task.abort();
                }
                if opened {
                    let id = runtime.next_id();
                    let _ = rpc_exchange(
                        &command,
                        &mut command_rx,
                        "close",
                        Some(json!([1, options.camera_id, {"isComposing":false}])),
                        id,
                        cleanup_timeout(&options),
                    )
                    .await;
                }
                if command.is_closed() {
                    runtime.invalidate_command().await;
                }
                Err(error)
            }
        }
    }
    pub fn config(&self) -> &CameraMediaConfig {
        &self.config
    }

    pub fn local_ip(&self) -> std::net::Ipv4Addr {
        self.local_ip
    }

    pub fn bind_iface(&self) -> Option<&str> {
        self.bind_iface.as_deref()
    }

    /// Media-layer playback configuration for this preview.
    pub fn feed(&self) -> crate::media::CameraFeed {
        let fmt = self
            .config
            .video_format
            .as_str()
            .unwrap_or("video/avc")
            .to_ascii_lowercase();
        let codec = if fmt.contains("hevc") || fmt.contains("h265") {
            crate::media::CameraCodec::H265
        } else {
            crate::media::CameraCodec::H264
        };
        let (width, height) = self
            .config
            .output_streams
            .first()
            .map(|s| (s.width, s.height))
            .unwrap_or((self.options.width, self.options.height));
        crate::media::CameraFeed {
            ip: self.config.ip,
            port: self.config.port,
            key: self.config.key,
            codec,
            width,
            height,
        }
    }
    pub async fn close(&self) -> Result<()> {
        if self.closed.swap(true, Ordering::SeqCst) {
            return Ok(());
        }
        let timeout = cleanup_timeout(&self.options);
        let mut rx = self.command_rx.lock().await;
        let id = self.runtime.next_id();
        let closed = rpc_exchange(
            &self.command,
            &mut rx,
            "close",
            Some(json!([1, self.options.camera_id, {"isComposing":false}])),
            id,
            timeout,
        )
        .await;
        if self.command.is_closed() {
            self.runtime.invalidate_command().await;
        }
        if let Some(task) = self.incoming.lock().await.take() {
            if task.is_finished() {
                let _ = task.await;
            } else {
                task.abort();
            }
        }
        self.runtime.association.release();
        closed.map(|_| ())
    }
}
impl Drop for CameraPreview {
    fn drop(&mut self) {
        if !self.closed.load(Ordering::Acquire) {
            self.closed.store(true, Ordering::Release);
            if let Ok(mut slot) = self.incoming.try_lock()
                && let Some(task) = slot.take()
            {
                task.abort();
            }
            self.runtime.association.release();
        }
    }
}

async fn camera_open_sequence(
    runtime: &CameraRuntime,
    command: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    options: &CameraOptions,
    hardware_id: &str,
    streams: &[CameraStream],
) -> (bool, Result<CameraMediaConfig>) {
    let mut opened = false;
    let result = async {
        let id = runtime.next_id();
        rpc_exchange(
            command,
            rx,
            "querySupportedVersions",
            None,
            id,
            version_timeout(options),
        )
        .await?;
        let id = runtime.next_id();
        let opened_result = rpc_exchange(
            command,
            rx,
            "open",
            Some(json!([1, options.camera_id, hardware_id, 1, null, {"isComposing":false,"isSwitchingCamera":false}])),
            id,
            options.timeout,
        )
        .await?;
        if let Some(reason) = opened_result["mOpenFailReason"].as_i64()
            && reason != 0
        {
            tracing::info!("[camera] phone reported open fail reason={reason}");
        }
        opened = true;
        let id = runtime.next_id();
        let configured = rpc_exchange(
            command,
            rx,
            "configure",
            Some(json!([1, options.camera_id, 0, 0, streams, {"rotation":0,"mirrorMode":0,"disableCropRotateScale":false}])),
            id,
            options.timeout,
        )
        .await?;
        let config = CameraMediaConfig::from_result(&configured)?;
        let id = runtime.next_id();
        rpc_exchange(
            command,
            rx,
            "startPreview",
            Some(json!([1, options.camera_id, streams])),
            id,
            options.timeout,
        )
        .await?;
        Ok(config)
    }
    .await;
    (opened, result)
}
