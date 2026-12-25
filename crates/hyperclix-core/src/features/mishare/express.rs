//! MiExpress sender (LAN and Wi-Fi Direct) and SDK control messages.

use std::{net::Ipv4Addr, path::PathBuf, time::Duration};

use anyhow::{Context, bail, ensure};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::broadcast,
    time::Instant,
};

use super::{
    MiShare, Outgoing, TRANSFER_SERVICE, TaskContext, TransferEvent, TransferSummary,
    TransferredFile, prepare_outgoing,
};
use crate::{
    Result,
    protocol::messages::{
        express,
        mishare::{
            self, FileSendEnvelope, FileSendRequestResponseBody, TAG_CANCEL, TAG_CANCEL_RESPONSE,
            TAG_COMPLETE_RESPONSE, TAG_REQUEST_RESPONSE,
        },
    },
    session::{Channel, ChannelEvent},
};
use prost::Message as _;

pub(super) const SETUP_TIMEOUT: Duration = Duration::from_secs(15);
pub(super) const REPLY_TIMEOUT: Duration = Duration::from_secs(60);
const CHUNK_SIZE: usize = 64 * 1024;
const MAX_CONTROL_SIZE: usize = 16 * 1024 * 1024;

impl MiShare {
    pub(super) async fn send_express(
        &self,
        paths: Vec<PathBuf>,
        context: &TaskContext,
    ) -> Result<TransferSummary> {
        let outgoing = prepare_outgoing(paths, &self.device_name, context).await?;
        context.emit(TransferEvent::WaitingForPhone);
        let initial_link = express::initial_link();
        let channel = tokio::select! {
            biased;
            _ = context.cancelled() => bail!("file transfer task cancelled"),
            result = self.session.open_channel_with_data(
                TRANSFER_SERVICE,
                crate::session::TRUST_MISHARE,
                self.session.sdk_platform(),
                &initial_link,
            ) => result?,
        };
        if let Err(error) = context.check_cancel() {
            let _ = channel.close().await;
            return Err(error);
        }
        tracing::info!(
            "[mishare send] session={} MiExpress control channel ready link={} channel={}",
            self.session.log_id(),
            channel.link_kind(),
            channel.id()
        );
        let mut control = Control::new(channel.clone());
        let bind_iface = channel
            .bind_iface()
            .map(str::to_owned)
            .or_else(|| self.session.bind_iface_for_link(channel.link_kind()));
        let result = async {
            let mut data = control
                .connect_data(
                    channel.local_ip(),
                    channel.peer_ip(),
                    bind_iface.as_deref(),
                    context,
                )
                .await?;
            send_files(&mut control, &mut data, outgoing, context).await
        }
        .await;
        if let Err(error) = channel.close().await {
            tracing::debug!("[mishare send] close MiExpress channel: {error:#}");
        }
        result
    }
}

async fn send_files(
    control: &mut Control,
    data: &mut DataSockets,
    outgoing: Outgoing,
    context: &TaskContext,
) -> Result<TransferSummary> {
    let result = async {
        context.emit(TransferEvent::Offer(
            outgoing
                .files
                .iter()
                .map(|(info, _)| info.clone())
                .collect(),
        ));
        control.send_bytes(&outgoing.offer_bytes).await?;
        let reply = control.wait_message(TAG_REQUEST_RESPONSE, context).await?;
        let response = FileSendRequestResponseBody::decode(reply.body())?;
        ensure!(
            response.request_id() == 0 || response.request_id() == outgoing.request_id,
            "phone acknowledged a different transfer request"
        );
        ensure!(
            response.reject_reason() == 0,
            "phone rejected file transfer ({})",
            response.reject_reason()
        );
        tracing::info!(
            "[mishare send] MiExpress offer accepted: files={}",
            outgoing.files.len()
        );

        let total = outgoing.files.iter().map(|(info, _)| info.size).sum();
        let count = outgoing.files.len();
        let mut files = Vec::with_capacity(count);
        let mut buffer = vec![0; CHUNK_SIZE];
        let mut transferred = 0;
        for (index, (info, path)) in outgoing.files.into_iter().enumerate() {
            context.check_cancel()?;
            let id = i32::try_from(index + 1)?;
            let length = i64::try_from(info.size).context("file size exceeds MiExpress limit")?;
            let mut source = tokio::fs::File::open(&path)
                .await
                .with_context(|| format!("failed to open file {}", path.display()))?;
            control
                .send_stream(id, length, &info.name, &info.id)
                .await?;
            let mode = control.wait_stream_begin(id, context).await?;
            let mut offset = 0;
            let mut last_progress = Instant::now();
            while offset < length {
                context.check_cancel()?;
                let limit = (length - offset).min(buffer.len() as i64) as usize;
                let read = source.read(&mut buffer[..limit]).await?;
                ensure!(
                    read != 0,
                    "file size changed during transfer: {}",
                    info.name
                );
                data.send(mode, id, offset, &buffer[..read], context)
                    .await?;
                offset += read as i64;
                transferred += read as u64;
                if last_progress.elapsed() >= Duration::from_millis(80) || offset == length {
                    context.emit(TransferEvent::Progress {
                        filename: info.name.clone(),
                        transferred,
                        total,
                        file_index: index + 1,
                        file_count: count,
                    });
                    last_progress = Instant::now();
                }
            }
            data.send(mode, id, offset, &[], context).await?;
            control.wait_stream_end(id, context).await?;
            let file = TransferredFile { info, path };
            context.emit(TransferEvent::FileComplete(file.clone()));
            files.push(file);
        }

        control
            .send_bytes(&mishare::complete_request(outgoing.request_id, None))
            .await?;
        control.wait_message(TAG_COMPLETE_RESPONSE, context).await?;
        Ok(TransferSummary {
            files,
            bytes: transferred,
        })
    }
    .await;
    if result.is_err() {
        let cancel = mishare::cancel_request(outgoing.request_id);
        let _ = tokio::time::timeout(Duration::from_secs(1), control.send_bytes(&cancel)).await;
    }
    result
}

pub(super) struct Control {
    channel: Channel,
    incoming: broadcast::Receiver<ChannelEvent>,
    serial: i32,
    fragments: Option<(i32, Vec<u8>)>,
}

pub(super) enum Reply {
    Handshake { port: u16, lanes: u8, key: [u8; 16] },
    Message(FileSendEnvelope),
    StreamSend { id: i32, length: i64, tag: String },
    StreamBegin { id: i32, mode: i32 },
    StreamEnd { id: i32, result: i32 },
}

#[derive(Clone, Copy)]
enum StreamMode {
    Ordered,
    Parallel,
}

impl Control {
    pub(super) fn new(channel: Channel) -> Self {
        Self {
            incoming: channel.subscribe(),
            channel,
            serial: 0,
            fragments: None,
        }
    }

    fn next_serial(&mut self) -> i32 {
        let serial = self.serial;
        self.serial = self.serial.wrapping_add(1);
        serial
    }

    pub(super) async fn send_bytes(&mut self, payload: &[u8]) -> Result<()> {
        let serial = self.next_serial();
        self.channel.send(&express::bytes(serial, payload)).await
    }

    async fn send_stream(&mut self, id: i32, length: i64, name: &str, tag: &str) -> Result<()> {
        let serial = self.next_serial();
        self.channel
            .send(&express::stream_send(serial, id, length, name, tag))
            .await
    }

    pub(super) async fn begin_receive(&mut self, id: i32) -> Result<()> {
        let serial = self.next_serial();
        self.channel
            .send(&express::stream_begin(serial, id, 2))
            .await
    }

    pub(super) async fn end_receive(&mut self, id: i32) -> Result<()> {
        let serial = self.next_serial();
        self.channel.send(&express::stream_end(serial, id)).await
    }

    pub(super) async fn wait_peer_close(&mut self, wait: Duration) {
        let _ = tokio::time::timeout(wait, async {
            loop {
                match self.incoming.recv().await {
                    Ok(ChannelEvent::Closed(_)) | Err(broadcast::error::RecvError::Closed) => break,
                    Ok(ChannelEvent::Data(_)) | Err(broadcast::error::RecvError::Lagged(_)) => {}
                }
            }
        })
        .await;
    }

    async fn connect_data(
        &mut self,
        local: Ipv4Addr,
        peer: Ipv4Addr,
        iface: Option<&str>,
        context: &TaskContext,
    ) -> Result<DataSockets> {
        let Reply::Handshake { port, lanes, key } =
            self.next(context, Instant::now() + SETUP_TIMEOUT).await?
        else {
            bail!("first MiExpress message from phone was not a TCP handshake");
        };
        tracing::info!(
            "[mishare send] MiExpress TCP handshake received: local={local} peer={peer}:{port} lanes={lanes}"
        );
        let sockets = tokio::select! {
            _ = context.cancelled() => bail!("file transfer task cancelled"),
            result = tokio::time::timeout(SETUP_TIMEOUT, async {
                let mut sockets = Vec::with_capacity(lanes.into());
                for _ in 0..lanes {
                    let stream =
                        hyperclix_media::net::connect_tcp(local, peer, port, iface).await?;
                    stream.set_nodelay(true)?;
                    sockets.push(stream);
                }
                Ok::<_, std::io::Error>(sockets)
            }) => result.context("timed out connecting MiExpress TCP channel")?.context("failed to connect MiExpress TCP channel")?,
        };
        tracing::info!("[mishare send] MiExpress TCP connected: lanes={lanes}");
        Ok(DataSockets {
            key,
            sockets,
            next: 0,
        })
    }

    pub(super) async fn wait_message(
        &mut self,
        tag: u64,
        context: &TaskContext,
    ) -> Result<FileSendEnvelope> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            if let Reply::Message(message) = self.next(context, deadline).await? {
                ensure!(
                    message.tag() as u64 == tag,
                    "unexpected transfer message {} from phone, expected {tag}",
                    message.tag()
                );
                return Ok(message);
            }
        }
    }

    async fn wait_stream_begin(
        &mut self,
        stream: i32,
        context: &TaskContext,
    ) -> Result<StreamMode> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            match self.next(context, deadline).await? {
                Reply::StreamBegin { id, mode } if id == stream => {
                    tracing::info!("[mishare send] MiExpress stream accepted: id={id} mode={mode}");
                    return match mode {
                        1 => Ok(StreamMode::Ordered),
                        2 => Ok(StreamMode::Parallel),
                        _ => bail!("phone selected unsupported MiExpress stream mode {mode}"),
                    };
                }
                Reply::StreamEnd { id, result } if id == stream => {
                    bail!("phone ended file stream {id} early ({result})");
                }
                _ => {}
            }
        }
    }

    async fn wait_stream_end(&mut self, stream: i32, context: &TaskContext) -> Result<()> {
        let deadline = Instant::now() + REPLY_TIMEOUT;
        loop {
            if let Reply::StreamEnd { id, result } = self.next(context, deadline).await?
                && id == stream
            {
                ensure!(
                    result == 1,
                    "phone reported file stream {id} failure ({result})"
                );
                return Ok(());
            }
        }
    }

    pub(super) async fn next(&mut self, context: &TaskContext, deadline: Instant) -> Result<Reply> {
        loop {
            let bytes = tokio::select! {
                event = self.incoming.recv() => match event? {
                    ChannelEvent::Data(bytes) => bytes,
                    ChannelEvent::Closed(reason) => bail!("MiExpress control channel closed: {reason}"),
                },
                _ = context.cancelled() => bail!("file transfer task cancelled"),
                _ = tokio::time::sleep_until(deadline) => bail!("timed out waiting for phone MiExpress message"),
            };
            match express::Event::decode(&bytes)? {
                express::Event::Handshake { port, lanes, key } => {
                    return Ok(Reply::Handshake { port, lanes, key });
                }
                express::Event::StreamBegin { id, mode } => {
                    return Ok(Reply::StreamBegin { id, mode });
                }
                express::Event::StreamSend { id, length, tag } => {
                    return Ok(Reply::StreamSend {
                        id,
                        length,
                        tag: tag.to_owned(),
                    });
                }
                express::Event::Streamlet { .. } => {
                    bail!("unexpected MiExpress file chunk received on SDK control channel");
                }
                express::Event::StreamEnd { id, result } => {
                    return Ok(Reply::StreamEnd { id, result });
                }
                express::Event::Other(kind) => {
                    tracing::debug!("[mishare] MiExpress event {kind}")
                }
                express::Event::Bytes {
                    serial,
                    data,
                    finished,
                } => {
                    let mut packet = match self.fragments.take() {
                        Some((previous, buffer)) if previous == serial => buffer,
                        _ => Vec::new(),
                    };
                    ensure!(
                        packet.len() + data.len() <= MAX_CONTROL_SIZE,
                        "MiExpress control message too large"
                    );
                    packet.extend_from_slice(data);
                    if finished {
                        let message = FileSendEnvelope::decode(packet.as_slice())?;
                        ensure!(
                            !matches!(message.tag() as u64, TAG_CANCEL | TAG_CANCEL_RESPONSE),
                            "phone cancelled transfer"
                        );
                        return Ok(Reply::Message(message));
                    }
                    self.fragments = Some((serial, packet));
                }
            }
        }
    }
}

struct DataSockets {
    key: [u8; 16],
    sockets: Vec<TcpStream>,
    next: usize,
}

impl DataSockets {
    async fn send(
        &mut self,
        mode: StreamMode,
        id: i32,
        offset: i64,
        bytes: &[u8],
        context: &TaskContext,
    ) -> Result<()> {
        let packet = express::tcp_packet(&self.key, id, offset, bytes)?;
        let index = match mode {
            StreamMode::Ordered => 0,
            StreamMode::Parallel => {
                let index = self.next;
                self.next = (index + 1) % self.sockets.len();
                index
            }
        };
        let socket = &mut self.sockets[index];
        tokio::select! {
            _ = context.cancelled() => bail!("file transfer task cancelled"),
            result = tokio::time::timeout(SETUP_TIMEOUT, socket.write_all(&packet)) =>
                result.context("MiExpress TCP write timed out")?.context("MiExpress TCP write failed"),
        }
    }
}
