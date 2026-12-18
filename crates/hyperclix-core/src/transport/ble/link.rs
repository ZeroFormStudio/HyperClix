//! BLE GATT byte link.
use super::BleChannel;
use crate::Result;
use crate::transport::link::{BoxFuture, Link, LinkCapabilities, LinkId, LinkKind, MEDIUM_BLE};
use std::{
    collections::VecDeque,
    sync::{
        Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Instant,
};

pub struct BleLink {
    id: LinkId,
    channel: BleChannel,
    pending: Mutex<VecDeque<Vec<u8>>>,
    last_received: Mutex<Instant>,
    closed: AtomicBool,
}

impl BleLink {
    pub fn new(channel: BleChannel) -> Self {
        Self {
            id: LinkId::new(LinkKind::Ble, "connected"),
            channel,
            pending: Mutex::new(VecDeque::new()),
            last_received: Mutex::new(Instant::now()),
            closed: AtomicBool::new(false),
        }
    }
}

impl Link for BleLink {
    fn id(&self) -> LinkId {
        self.id.clone()
    }
    fn kind(&self) -> LinkKind {
        LinkKind::Ble
    }
    fn capabilities(&self) -> LinkCapabilities {
        LinkCapabilities {
            mediums: MEDIUM_BLE,
            max_payload: 512,
            rtt: None,
        }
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
            let sender = self.channel.sender();
            loop {
                let message = {
                    let pending = self.pending.lock().unwrap();
                    match pending.front() {
                        Some(message) => message.clone(),
                        None => break,
                    }
                };
                sender.send(&message).await?;
                self.pending.lock().unwrap().pop_front();
            }
            Ok(())
        })
    }
    fn recv(&mut self) -> BoxFuture<'_, Result<Vec<u8>>> {
        Box::pin(async move {
            let message = self.channel.recv().await?;
            *self.last_received.lock().unwrap() = Instant::now();
            Ok(message)
        })
    }
    fn close(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.closed.store(true, Ordering::Release);
            self.channel.close_shared().await
        })
    }
}
