//! KCP SDK media channels and CAST readiness reporting.
use super::super::{Channel, ChannelEvent, ChannelInner, MediaCommand, MediaEvent};
use super::{LogicalConnection, PhysicalActor, UpgradeState};
use crate::{
    Result,
    common::aes_decrypt,
    protocol::messages::media::{self, MAGIC, MediaPacket},
    transport::kcp::Kcp,
};
use anyhow::{Context, ensure};
use std::{
    collections::BTreeMap,
    net::{Ipv4Addr, SocketAddr},
    sync::{Arc, Mutex, atomic::AtomicBool},
    time::{Duration, Instant},
};
use tokio::{
    net::UdpSocket,
    sync::{broadcast, mpsc},
};

impl PhysicalActor {
    pub(super) fn media_event(&mut self, event: MediaEvent) {
        match event {
            MediaEvent::Ready { full, channel } => {
                if self
                    .upgrade
                    .as_ref()
                    .is_some_and(|upgrade| upgrade.full == full)
                {
                    let upgrade = self.upgrade.take().unwrap();
                    if let Some(c) = self.connections.get_mut(&full) {
                        c.upgrade = UpgradeState::None;
                    }
                    self.phase(&format!("P2P CAST SDK ready full={full}"));
                    let _ = upgrade.reply.send(Ok(()));
                }
                if channel.service() == crate::protocol::service::CLIPBOARD_LOCAL
                    && !self.clipboard_active
                {
                    tokio::spawn(async move {
                        let _ = channel.close().await;
                    });
                    return;
                }
                if let Some(c) = self.connections.get_mut(&full) {
                    if c.closing || channel.is_closed() {
                        return;
                    }
                    c.channel = Some(channel.clone());
                    if let Some(reply) = c.reply.take() {
                        if let Err(Ok(channel)) = reply.send(Ok(channel)) {
                            // The caller timed out or cancelled while the SDK
                            // was opening. Release its late result normally.
                            tokio::spawn(async move {
                                let _ = channel.close().await;
                            });
                        }
                    } else {
                        let service = c.service.clone();
                        let mut unclaimed = Some(channel);
                        if let Some(waiters) = self.waiters.get_mut(&service) {
                            while let Some(waiter) = waiters.pop_front() {
                                let channel = unclaimed.take().unwrap();
                                match waiter.send(Ok(channel)) {
                                    Ok(()) => break,
                                    Err(Ok(channel)) => unclaimed = Some(channel),
                                    Err(Err(_)) => unreachable!(),
                                }
                            }
                        }
                        if let Some(channel) = unclaimed {
                            self.accepted.entry(service).or_default().push_back(channel);
                        }
                    }
                }
            }
            MediaEvent::Failed { full, reason } => {
                if self
                    .connections
                    .get(&full)
                    .is_some_and(|c| c.upgrade.is_client())
                {
                    self.fail_upgrade(full, reason.clone());
                }
                if let Some(c) = self.connections.get_mut(&full) {
                    if let Some(reply) = c.reply.take() {
                        let _ = reply.send(Err(anyhow::anyhow!(reason.clone())));
                    }
                    if let Some(channel) = &c.channel {
                        channel.notify_closed(reason.clone());
                    }
                }
                self.phase(&format!("SDK channel ended: {reason}"));
            }
        }
    }
    pub(super) fn spawn_media(
        &self,
        c: &LogicalConnection,
        socket: UdpSocket,
        peer: Option<SocketAddr>,
        sdk_id: u32,
        server: bool,
    ) -> Result<Channel> {
        let (local_ip, peer_ip) = self.route_for(c.physical);
        let link_kind = self.link_kind_for(c.physical);
        let bind_iface = self.bind_iface_for(c.physical);
        let (commands, receiver) = mpsc::channel(64);
        let (events, initial) = broadcast::channel(256);
        let channel = Channel {
            inner: Arc::new(ChannelInner {
                id: c.sdk_id,
                service: c.service.clone(),
                link_kind,
                local_ip,
                peer_ip,
                bind_iface,
                commands,
                control: self.session.inner.commands.clone(),
                events,
                initial: Mutex::new(Some(initial)),
                closed: AtomicBool::new(false),
            }),
            lease: None,
        };
        let actor = MediaActor {
            socket,
            kcp: Kcp::new()?,
            key: c.trans_key.clone(),
            peer,
            peer_ip,
            sdk_id,
            server,
            channel: channel.clone(),
            commands: receiver,
            report: self.media_sender.clone(),
            full: c.full,
            associated: false,
            pending_ready: None,
            fragments: BTreeMap::new(),
            started: Instant::now(),
        };
        tokio::spawn(async move {
            let full = actor.full;
            let report = actor.report.clone();
            let channel = actor.channel.clone();
            if let Err(error) = actor.run().await {
                let reason = error.to_string();
                channel.notify_closed(reason.clone());
                let _ = report.send(MediaEvent::Failed { full, reason }).await;
            }
        });
        Ok(channel)
    }
}

/// Wait for the phone to ACK `server_info` (sn=0) plus a short settle window
/// before sending encrypted sn=1, avoiding a startup race that can drop the
/// first application handshake frame.
struct ServerReadyGate {
    ack_deadline: Instant,
    settle_until: Option<Instant>,
}

struct MediaActor {
    socket: UdpSocket,
    kcp: Kcp,
    key: Vec<u8>,
    peer: Option<SocketAddr>,
    peer_ip: Ipv4Addr,
    sdk_id: u32,
    server: bool,
    channel: Channel,
    commands: mpsc::Receiver<MediaCommand>,
    report: mpsc::Sender<MediaEvent>,
    full: u32,
    associated: bool,
    pending_ready: Option<ServerReadyGate>,
    fragments: BTreeMap<u16, Vec<u8>>,
    started: Instant,
}
impl MediaActor {
    fn encrypt(&self, plain: &[u8]) -> Result<Vec<u8>> {
        media::encrypt(&self.key, plain)
    }
    async fn flush(&mut self) -> Result<()> {
        self.kcp.update(self.started.elapsed().as_millis() as u32);
        for packet in self.kcp.output() {
            if let Some(peer) = self.peer {
                self.socket.send_to(&packet, peer).await?;
            }
        }
        Ok(())
    }
    async fn flush_now(&mut self) -> Result<()> {
        self.kcp.update(self.started.elapsed().as_millis() as u32);
        self.kcp.flush();
        for packet in self.kcp.output() {
            if let Some(peer) = self.peer {
                self.socket.send_to(&packet, peer).await?;
            }
        }
        Ok(())
    }
    async fn mark_ready(&mut self) -> Result<()> {
        self.pending_ready = None;
        if !self.associated {
            self.associated = true;
            self.report
                .send(MediaEvent::Ready {
                    full: self.full,
                    channel: self.channel.clone(),
                })
                .await?;
        }
        Ok(())
    }
    async fn run(mut self) -> Result<()> {
        if !self.server {
            self.kcp.send(&media::association(self.sdk_id)?)?;
        }
        let mut tick = tokio::time::interval(Duration::from_millis(10));
        let mut heartbeat = tokio::time::interval(Duration::from_secs(3));
        heartbeat.tick().await;
        let mut buffer = vec![0; 65535];
        loop {
            tokio::select! {
                _=tick.tick()=>{},
                _=heartbeat.tick()=>{if self.associated&&self.channel.service()=="com.xiaomi.mirror:cast"{self.kcp.send(&self.encrypt(&media::application_data(&[0,0,0,0,0]))?)?;}},
                packet=self.socket.recv_from(&mut buffer)=>{let(n,source)=packet?;if source.ip()!=std::net::IpAddr::V4(self.peer_ip)||self.peer.is_some_and(|p|p!=source){continue;}self.peer=Some(source);self.kcp.input(&buffer[..n])?;},
                command=self.commands.recv()=>{match command{
                    Some(MediaCommand::Send(data,reply))=>{let result=self.encrypt(&data).and_then(|packet|self.kcp.send(&packet));let _=reply.send(result);},
                    Some(MediaCommand::Stop)|None=>{self.flush_now().await?;self.channel.notify_closed("service closed".into());return Ok(());}
                }}
            }
            while let Some(packet) = self.kcp.receive()? {
                let clear = if packet.starts_with(&MAGIC) {
                    packet
                } else {
                    let fragment = media::fragment(&packet)?.context("invalid SDK fragment")?;
                    let piece = aes_decrypt(&self.key, fragment.ciphertext)?;
                    if fragment.index == 0 {
                        self.fragments.clear();
                    }
                    self.fragments.insert(fragment.index, piece);
                    if self.fragments.len() != fragment.count as usize {
                        continue;
                    }
                    let mut out = Vec::new();
                    for index in 0..fragment.count {
                        out.extend(
                            self.fragments
                                .remove(&index)
                                .context("missing SDK fragment sequence")?,
                        );
                    }
                    out
                };
                let packet = MediaPacket::decode(&clear)?;
                if packet.kind == 0 || packet.kind == 4 {
                    ensure!(
                        packet.id() == self.sdk_id,
                        "SDK associated channel ID mismatch"
                    );
                    if self.server {
                        self.kcp.send(&media::server_info(self.sdk_id))?;
                        self.flush_now().await?;
                        if !self.associated && self.pending_ready.is_none() {
                            self.pending_ready = Some(ServerReadyGate {
                                ack_deadline: Instant::now() + Duration::from_millis(300),
                                settle_until: None,
                            });
                        }
                    } else {
                        self.mark_ready().await?;
                    }
                } else if packet.kind == 1 {
                    if self.pending_ready.is_some() {
                        self.mark_ready().await?;
                    }
                    if let Some(data) = packet.value(0) {
                        let _ = self
                            .channel
                            .inner
                            .events
                            .send(ChannelEvent::Data(data.to_vec()));
                    }
                } else if packet.kind == 2 || packet.kind == 3 {
                    if self.pending_ready.is_some() {
                        self.mark_ready().await?;
                    }
                    let _ = self.channel.inner.events.send(ChannelEvent::Data(clear));
                }
            }
            self.flush().await?;
            if let Some(gate) = &mut self.pending_ready {
                let now = Instant::now();
                if gate.settle_until.is_none()
                    && (self.kcp.wait_snd() == 0 || now >= gate.ack_deadline)
                {
                    gate.settle_until = Some(now + Duration::from_millis(100));
                }
                if gate.settle_until.is_some_and(|until| now >= until) {
                    self.mark_ready().await?;
                }
            }
        }
    }
}
