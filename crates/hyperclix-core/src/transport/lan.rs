//! LAN (and Wi-Fi Direct) KCP link.
use super::link::{BoxFuture, Link, LinkCapabilities, LinkId, LinkKind, MEDIUM_LAN};
use crate::Result;
use crate::transport::kcp::Kcp;
use std::{
    collections::VecDeque,
    io,
    net::SocketAddr,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};
use tokio::{net::UdpSocket, sync::mpsc};

/// Socket handles for one UDP/KCP peer. `incoming` is set on the listen side,
/// where a shared listener socket already owns the receive path.
pub struct PhysicalIo {
    pub socket: Arc<UdpSocket>,
    pub peer: SocketAddr,
    pub incoming: Option<mpsc::Receiver<Vec<u8>>>,
}

struct State {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    incoming: Option<mpsc::Receiver<Vec<u8>>>,
    kcp: Kcp,
    buffer: Vec<u8>,
    started: Instant,
}

pub struct LanLink {
    id: LinkId,
    kind: LinkKind,
    medium: u64,
    closed: AtomicBool,
    last_received: Mutex<Instant>,
    pending: Mutex<VecDeque<Vec<u8>>>,
    state: tokio::sync::Mutex<State>,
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
            closed: AtomicBool::new(false),
            last_received: Mutex::new(Instant::now()),
            pending: Mutex::new(VecDeque::new()),
            state: tokio::sync::Mutex::new(State {
                socket: io.socket,
                peer: io.peer,
                incoming: io.incoming,
                kcp: Kcp::new()?,
                buffer: vec![0; 65535],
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
    fn capabilities(&self) -> LinkCapabilities {
        LinkCapabilities {
            mediums: self.medium,
            max_payload: 65535,
            rtt: None,
        }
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
            let mut state = self.state.lock().await;
            for message in self.pending.lock().unwrap().drain(..) {
                state.kcp.send(&message)?;
            }
            let elapsed = state.started.elapsed().as_millis() as u32;
            state.kcp.update(elapsed);
            let output = state.kcp.output();
            for packet in output {
                state.socket.send_to(&packet, state.peer).await?;
            }
            Ok(())
        })
    }
    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move {
            let mut state = self.state.lock().await;
            loop {
                if let Some(message) = state.kcp.receive()? {
                    *self.last_received.lock().unwrap() = Instant::now();
                    return Ok(message);
                }
                let count = match &mut state.incoming {
                    Some(incoming) => {
                        let packet = incoming.recv().await.ok_or_else(|| {
                            io::Error::new(io::ErrorKind::UnexpectedEof, "listener stopped")
                        })?;
                        anyhow::ensure!(
                            packet.len() <= state.buffer.len(),
                            "UDP datagram exceeds link buffer"
                        );
                        state.buffer[..packet.len()].copy_from_slice(&packet);
                        packet.len()
                    }
                    None => {
                        let State { socket, buffer, .. } = &mut *state;
                        socket.recv(buffer).await?
                    }
                };
                let State { kcp, buffer, .. } = &mut *state;
                kcp.input(&buffer[..count])?;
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
