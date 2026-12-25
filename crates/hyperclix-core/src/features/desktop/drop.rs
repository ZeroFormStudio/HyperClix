//! File drops into an existing phone screen, including the file resource server.

use std::{collections::VecDeque, path::PathBuf, time::Duration};

use anyhow::{Context, bail, ensure};
use prost::Message as _;
use tokio::sync::broadcast;

use super::{Screen, resource::ResourceServer};
use crate::{
    Result,
    protocol::messages::mirror::{
        DragMsg, FrameDecoder, ScreenUpdate, TYPE_DRAG, TYPE_SCREEN, frame_msg,
    },
    session::{Channel, ChannelEvent},
};

const START: u64 = 0;
const ENTER: u64 = 1;
const MOVE: u64 = 3;
const DROP: u64 = 4;
const CANCEL: u64 = 5;
const FINISH: u64 = 6;
const ACCEPTABLE: u64 = 8;
const CLEAN: u64 = 9;

const DROP_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Clone, Debug)]
pub struct DropReceipt {
    pub files: usize,
    /// Actual response bytes, including any repeated reads by the target App.
    pub bytes_sent: u64,
}

impl Screen {
    /// Drops files at phone-canvas coordinates. Completes after the phone releases
    /// the drag's file permissions, rather than merely acknowledging DROP.
    pub async fn drop_files(&self, paths: Vec<PathBuf>, x: i32, y: i32) -> Result<DropReceipt> {
        ensure!(!paths.is_empty(), "no files selected to drop");
        let config = self.configuration();
        ensure!(
            config.port != 0 && config.configuration != 3,
            "target screen session has ended"
        );
        let session = self.session();
        let channel = session.open_cast().await?;
        let server = ResourceServer::start(session, &channel, config.screen_id, paths).await?;
        let clip_data = server.clip_data();
        let mut replies = DragReplies {
            incoming: channel.subscribe(),
            decoder: FrameDecoder::default(),
            pending: VecDeque::new(),
            session_id: rand::random::<u64>(),
            screen_id: config.screen_id,
        };
        let guard = DropGuard {
            channel,
            server: Some(server),
            session_id: replies.session_id,
            screen_id: config.screen_id,
            armed: true,
            runtime: tokio::runtime::Handle::current(),
        };
        let result = tokio::time::timeout(DROP_TIMEOUT, async {
            tracing::info!("[app-drop screen={}] drag starting", config.screen_id);
            guard.send(START, x, y, Some(&clip_data)).await?;
            guard.send(ENTER, x, y, Some(&clip_data)).await?;
            guard.send(MOVE, x, y, None).await?;
            tokio::time::timeout(Duration::from_secs(5), async {
                loop {
                    let reply = replies.next().await?;
                    match reply.action {
                        ACCEPTABLE if reply.acceptable => return Ok::<_, anyhow::Error>(()),
                        CANCEL | CLEAN => bail!("phone cancelled file drop"),
                        _ => {}
                    }
                }
            }).await.context("target app did not accept file drop")??;
            tracing::info!("[app-drop screen={}] target accepted drag; sending DROP", config.screen_id);
            guard.send(DROP, x, y, Some(&clip_data)).await?;
            let mut finished = false;
            loop {
                match replies.next().await?.action {
                    CANCEL => bail!("target app cancelled file drop"),
                    FINISH => {
                        finished = true;
                        tracing::info!("[app-drop screen={}] phone reported FINISH; waiting for resource permission release", config.screen_id);
                    }
                    CLEAN => {
                        ensure!(finished, "phone released drop resources without confirming completion");
                        tracing::info!("[app-drop screen={}] phone released resource permissions: CLEAN", config.screen_id);
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }).await.context("timed out waiting for app file drop to complete").and_then(|result| result);
        guard.finish(result).await
    }
}

struct DragReply {
    action: u64,
    acceptable: bool,
}

struct DragReplies {
    incoming: broadcast::Receiver<ChannelEvent>,
    decoder: FrameDecoder,
    pending: VecDeque<DragReply>,
    session_id: u64,
    screen_id: u32,
}

impl DragReplies {
    async fn next(&mut self) -> Result<DragReply> {
        loop {
            if let Some(reply) = self.pending.pop_front() {
                return Ok(reply);
            }
            let bytes = match self.incoming.recv().await {
                Ok(ChannelEvent::Data(bytes)) => bytes,
                Ok(ChannelEvent::Closed(reason)) => bail!("drag-and-drop channel closed: {reason}"),
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        "[app-drop screen={}] CAST channel lagged by {skipped} events; continuing",
                        self.screen_id
                    );
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => {
                    bail!("failed waiting for phone drag-and-drop event: channel closed");
                }
            };
            for frame in self.decoder.feed(&bytes)? {
                if frame.message_type == TYPE_SCREEN {
                    let config = ScreenUpdate::decode(frame.payload.as_slice())?;
                    if config.screen_id() == self.screen_id && config.configuration() == 3 {
                        bail!("phone closed the target screen");
                    }
                }
                if frame.message_type != TYPE_DRAG {
                    continue;
                }
                let reply = DragMsg::decode(frame.payload.as_slice())?;
                // FINISH/CLEAN may omit screen_id; the drag session identifies them.
                if reply.session_id() != self.session_id {
                    continue;
                }
                let action = reply.action();
                self.pending.push_back(DragReply {
                    action,
                    acceptable: action == ACCEPTABLE,
                });
            }
        }
    }
}

struct DropGuard {
    channel: Channel,
    server: Option<ResourceServer>,
    session_id: u64,
    screen_id: u32,
    armed: bool,
    runtime: tokio::runtime::Handle,
}

impl DropGuard {
    async fn send(&self, action: u64, x: i32, y: i32, data: Option<&[u8]>) -> Result<()> {
        self.channel
            .send(&frame_msg(
                TYPE_DRAG,
                &DragMsg {
                    session_id: Some(self.session_id),
                    screen_id: Some(self.screen_id),
                    action: Some(action),
                    x: Some(x),
                    y: Some(y),
                    data: data.map(Vec::from),
                },
            ))
            .await
    }

    async fn finish(mut self, result: Result<()>) -> Result<DropReceipt> {
        if result.is_err() {
            tracing::info!(
                "[app-drop screen={}] cancelling drag and resources",
                self.screen_id
            );
            let _ = self.send(CANCEL, 0, 0, None).await;
            let _ = self.send(CLEAN, 0, 0, None).await;
        }
        let resources = self.server.take().unwrap().close().await;
        let closed = self.channel.close().await;
        self.armed = false;
        result?;
        let (files, completed, bytes_sent) = resources?;
        closed?;
        ensure!(
            completed == files,
            "phone ended drop after reading only {completed}/{files} files"
        );
        tracing::info!(
            "[app-drop screen={}] completed: files={files} bytes={bytes_sent}",
            self.screen_id
        );
        Ok(DropReceipt { files, bytes_sent })
    }
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        if self.armed {
            let channel = self.channel.clone();
            let session_id = self.session_id;
            let screen_id = self.screen_id;
            self.runtime.spawn(async move {
                let cancel = DragMsg {
                    session_id: Some(session_id),
                    screen_id: Some(screen_id),
                    action: Some(CANCEL),
                    x: Some(0),
                    y: Some(0),
                    data: None,
                };
                let _ = channel.send(&frame_msg(TYPE_DRAG, &cancel)).await;
                let clean = DragMsg {
                    action: Some(CLEAN),
                    ..cancel
                };
                let _ = channel.send(&frame_msg(TYPE_DRAG, &clean)).await;
                let _ = channel.close().await;
            });
        }
    }
}
