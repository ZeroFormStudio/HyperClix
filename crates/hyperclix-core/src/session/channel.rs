//! SDK byte channels and the shared CAST lease pool.
use super::{CastLease, CastShared, Channel, ChannelEvent, Command, MediaCommand};
use crate::{Result, protocol::messages::media};
use anyhow::{Context, ensure};
use std::{
    sync::{Arc, atomic::Ordering},
    time::Duration,
};
use tokio::sync::{broadcast, oneshot};

fn release_cast(shared: &Arc<CastShared>) {
    if shared.users.fetch_sub(1, Ordering::AcqRel) == 1 {
        // Keep one CAST channel per device session so subsequent screen opens
        // reuse the active logical channel without losing routed responses.
        tracing::info!(
            "[cast={}] last screen released; retaining CAST for device session",
            shared.channel.id()
        );
    }
}
impl Drop for CastLease {
    fn drop(&mut self) {
        if !self.released.swap(true, Ordering::AcqRel) {
            release_cast(&self.shared);
        }
    }
}

impl Channel {
    pub fn id(&self) -> u32 {
        self.inner.id
    }
    pub(crate) fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::Acquire)
            || self
                .lease
                .as_ref()
                .is_some_and(|lease| lease.released.load(Ordering::Acquire))
    }
    pub fn service(&self) -> &str {
        &self.inner.service
    }
    pub fn link_kind(&self) -> super::LinkKind {
        self.inner.link_kind
    }
    pub fn local_ip(&self) -> std::net::Ipv4Addr {
        self.inner.local_ip
    }
    pub fn peer_ip(&self) -> std::net::Ipv4Addr {
        self.inner.peer_ip
    }
    /// Explicit Linux network interface pinned to this channel's link (e.g. `Some("hcp2p0")` for P2P, `None` for LAN).
    pub fn bind_iface(&self) -> Option<&str> {
        self.inner.bind_iface.as_deref()
    }
    pub fn subscribe(&self) -> broadcast::Receiver<ChannelEvent> {
        if let Some(lease) = &self.lease {
            return lease
                .initial
                .lock()
                .unwrap()
                .take()
                .unwrap_or_else(|| self.inner.events.subscribe());
        }
        self.inner
            .initial
            .lock()
            .unwrap()
            .take()
            .unwrap_or_else(|| self.inner.events.subscribe())
    }
    pub async fn send(&self, data: &[u8]) -> Result<()> {
        self.send_raw(&media::application_data(data)).await
    }
    pub async fn send_raw(&self, data: &[u8]) -> Result<()> {
        ensure!(!self.is_closed(), "SDK channel is closed");
        let (reply, wait) = oneshot::channel();
        self.inner
            .commands
            .send(MediaCommand::Send(data.to_vec(), reply))
            .await
            .context("SDK channel is closed")?;
        wait.await?
    }
    pub async fn close(&self) -> Result<()> {
        if let Some(lease) = &self.lease {
            if !lease.released.swap(true, Ordering::AcqRel) {
                release_cast(&lease.shared);
            }
            return Ok(());
        }
        self.close_transport().await
    }
    pub(super) fn notify_closed(&self, reason: String) {
        self.inner.closed.store(true, Ordering::Release);
        let _ = self.inner.events.send(ChannelEvent::Closed(reason));
    }
    pub(super) async fn close_transport(&self) -> Result<()> {
        self.inner.closed.store(true, Ordering::Release);
        let mut events = self.inner.events.subscribe();
        let (reply, wait) = oneshot::channel();
        if self
            .inner
            .control
            .send(Command::CloseChannel(self.id(), false, reply))
            .await
            .is_err()
        {
            return Ok(());
        }
        wait.await??;
        let closed = tokio::time::timeout(Duration::from_millis(1500), async {
            loop {
                match events.recv().await {
                    Ok(ChannelEvent::Closed(_)) | Err(_) => return true,
                    Ok(_) => {}
                }
            }
        })
        .await
        .unwrap_or(false);
        if !closed {
            let (reply, wait) = oneshot::channel();
            self.inner
                .control
                .send(Command::CloseChannel(self.id(), true, reply))
                .await
                .context("SDK channel is closed")?;
            wait.await??;
        }
        Ok(())
    }
}
