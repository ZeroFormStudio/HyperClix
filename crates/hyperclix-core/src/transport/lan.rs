//! LAN (and Wi-Fi Direct) KCP link.
use super::link::{BoxFuture, Link, LinkId, LinkKind, MEDIUM_LAN};
use crate::Result;
use crate::transport::kcp::Kcp;
use std::{
    collections::VecDeque,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::net::UdpSocket;

/// Socket handles for one UDP/KCP peer.
pub struct PhysicalIo {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
}

struct KcpState {
    kcp: Kcp,
    started: Instant,
}

pub struct LanLink {
    id: LinkId,
    kind: LinkKind,
    medium: u64,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    recv_buf: Vec<u8>,
    closed: AtomicBool,
    last_received: Mutex<Instant>,
    pending: Mutex<VecDeque<Vec<u8>>>,
    state: tokio::sync::Mutex<KcpState>,
}

impl LanLink {
    pub fn new(io: PhysicalIo) -> Result<Self> {
        Self::with_medium(io, LinkKind::Lan, MEDIUM_LAN)
    }

    /// Explicit medium tag for upgraded links (e.g. LAN 0x80/0x100, P2P 0x20).
    pub fn with_medium(io: PhysicalIo, kind: LinkKind, medium: u64) -> Result<Self> {
        Ok(Self {
            id: LinkId::new(kind, io.peer.to_string()),
            kind,
            medium,
            socket: io.socket,
            peer: io.peer,
            recv_buf: vec![0; 65535],
            closed: AtomicBool::new(false),
            last_received: Mutex::new(Instant::now()),
            pending: Mutex::new(VecDeque::new()),
            state: tokio::sync::Mutex::new(KcpState {
                kcp: Kcp::new()?,
                started: Instant::now(),
            }),
        })
    }
}

impl Link for LanLink {
    fn id(&self) -> LinkId {
        self.id.clone()
    }
    fn kind(&self) -> LinkKind {
        self.kind
    }
    fn medium(&self) -> u64 {
        self.medium
    }
    fn is_active(&self) -> bool {
        !self.closed.load(Ordering::Acquire)
    }
    fn last_received(&self) -> Option<Instant> {
        Some(*self.last_received.lock().unwrap())
    }
    fn queue(&self, message: &[u8]) -> Result<()> {
        anyhow::ensure!(
            !self.closed.load(Ordering::Acquire),
            "physical link has been retired"
        );
        self.pending.lock().unwrap().push_back(message.to_vec());
        Ok(())
    }
    fn flush(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if self.closed.load(Ordering::Acquire) {
                return Ok(());
            }
            let output = {
                let mut state = self.state.lock().await;
                for message in self.pending.lock().unwrap().drain(..) {
                    state.kcp.send(&message)?;
                }
                let elapsed = state.started.elapsed().as_millis() as u32;
                state.kcp.update(elapsed);
                state.kcp.output()
            };
            for packet in output {
                self.socket.send_to(&packet, self.peer).await?;
            }
            Ok(())
        })
    }
    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move {
            loop {
                if let Some(message) = self.state.lock().await.kcp.receive()? {
                    *self.last_received.lock().unwrap() = Instant::now();
                    return Ok(message);
                }
                let count = self.socket.recv(&mut self.recv_buf).await?;
                self.state.lock().await.kcp.input(&self.recv_buf[..count])?;
            }
        })
    }
    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Release);
            Ok(())
        })
    }
}

impl Drop for LanLink {
    fn drop(&mut self) {
        self.closed.store(true, Ordering::Release);
    }
}
