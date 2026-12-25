//! Async BLE GATT byte channel (`BleChannel` / `BleSender`) and ATT I/O pump.

use super::{
    att::{
        ATT_ERROR_RSP, ATT_HANDLE_VALUE_IND, ATT_HANDLE_VALUE_NTF, ATT_WRITE_CMD, ATT_WRITE_REQ,
        ATT_WRITE_RSP, GattUuid, LyraHandles,
    },
    l2cap::{AttSocket, BleUnreachableError},
};
use crate::{
    Result,
    transport::ble::{BleDevice, frame as ble_frame},
};
use anyhow::{Context, bail, ensure};
use std::{
    collections::VecDeque,
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot, watch};

struct WriteJob {
    packets: Vec<Vec<u8>>,
    reply: oneshot::Sender<Result<()>>,
}

struct Lease {
    stop: watch::Sender<bool>,
    closed: AtomicBool,
}

impl Lease {
    fn close(&self) {
        if !self.closed.swap(true, Ordering::AcqRel) {
            self.stop.send_replace(true);
            tracing::info!("[nearby] BLE L2CAP ATT transport closed");
        }
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.close();
    }
}

/// Byte transport only. Physical/Logical account authentication belongs above
/// this layer, just as it does above UDP/KCP.
pub struct BleChannel {
    sender: BleSender,
    incoming: mpsc::UnboundedReceiver<Result<Vec<u8>>>,
}

#[derive(Clone)]
pub struct BleSender {
    lease: Arc<Lease>,
    writes: mpsc::Sender<WriteJob>,
    packet_size: usize,
    index: Arc<AsyncMutex<u16>>,
}

impl BleChannel {
    pub async fn open(device: &BleDevice, timeout: Duration) -> Result<Self> {
        let deadline = tokio::time::Instant::now() + timeout;
        let att_connected = AtomicBool::new(false);
        let setup = async {
            let att = AttSocket::connect(device, deadline).await?;
            att_connected.store(true, Ordering::Release);
            // Exchange MTU *before* subscribing to CCCD; the GATT server requires
            // MTU negotiation to complete before accepting CCCD writes.
            let mtu = att.exchange_mtu().await?;
            let services = att.discover_primary_services().await?;
            tracing::debug!(
                "[nearby] discovered {} primary GATT services on {}",
                services.len(),
                device.address
            );

            let mut handles = None;
            // First inspect known Lyra service UUIDs (0xFCC0 / 0000fcc0-36a2-...),
            // then fall back to remaining 128-bit services without touching values.
            for svc in services.iter().filter(|s| s.uuid.is_lyra_service()) {
                if let Some(found) = att.discover_lyra_in_service(svc).await? {
                    handles = Some(found);
                    break;
                }
            }
            if handles.is_none() {
                for svc in services
                    .iter()
                    .filter(|s| !s.uuid.is_lyra_service() && matches!(s.uuid, GattUuid::Uuid128(_)))
                {
                    if let Some(found) = att.discover_lyra_in_service(svc).await? {
                        handles = Some(found);
                        break;
                    }
                }
            }
            let handles =
                handles.context("phone did not expose Lyra BLE write/notify characteristics")?;
            let use_write_request = if handles.write_props & 0x08 != 0 {
                true
            } else if handles.write_props & 0x04 != 0 {
                false
            } else {
                bail!(
                    "Lyra BLE write characteristic does not support write (props=0x{:02x})",
                    handles.write_props
                );
            };

            // Subscribe notifications via CCCD (0x01 0x00) without encryption.
            att.write_request_sync(handles.cccd_handle, &[0x01, 0x00])
                .await
                .context("failed to subscribe to phone Lyra BLE notify characteristic")?;

            let packet_size = usize::from(mtu.min(483)).saturating_sub(3);
            ensure!(packet_size > 8, "negotiated ATT MTU ({mtu}) is too small");
            tracing::info!(
                "[nearby] Lyra BLE L2CAP ATT ready (no pairing): mtu={mtu} write=0x{:04x} notify=0x{:04x} cccd=0x{:04x} mode={}",
                handles.write_handle,
                handles.notify_handle,
                handles.cccd_handle,
                if use_write_request {
                    "request"
                } else {
                    "command"
                },
            );

            let (stop, stop_rx) = watch::channel(false);
            let (write_tx, write_rx) = mpsc::channel::<WriteJob>(32);
            let (incoming_tx, incoming_rx) = mpsc::unbounded_channel();
            tokio::spawn(run_att_pump(
                att,
                handles,
                use_write_request,
                write_rx,
                incoming_tx,
                stop_rx,
            ));

            let lease = Arc::new(Lease {
                stop,
                closed: AtomicBool::new(false),
            });
            Ok::<_, anyhow::Error>(Self {
                sender: BleSender {
                    lease,
                    writes: write_tx,
                    packet_size,
                    index: Arc::new(AsyncMutex::new(u16::MAX)),
                },
                incoming: incoming_rx,
            })
        };

        match tokio::time::timeout(timeout, setup).await {
            Ok(result) => result,
            Err(_) if !att_connected.load(Ordering::Acquire) => Err(BleUnreachableError::timeout(
                &device.address,
                &device.address_type,
                "unpaired BLE GATT setup timed out",
            )
            .into()),
            Err(elapsed) => {
                Err(anyhow::Error::new(elapsed).context("unpaired BLE GATT setup timed out"))
            }
        }
    }

    pub fn sender(&self) -> BleSender {
        self.sender.clone()
    }

    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        match self.incoming.recv().await {
            Some(result) => result,
            None => Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "BLE L2CAP ATT stream closed",
            )
            .into()),
        }
    }

    pub async fn close(&self) -> Result<()> {
        self.sender.lease.close();
        Ok(())
    }
}

impl BleSender {
    pub async fn send(&self, payload: &[u8]) -> Result<()> {
        ensure!(
            !self.lease.closed.load(Ordering::Acquire),
            "BLE transport is closed"
        );
        let mut index = self.index.lock().await;
        *index = index.wrapping_add(1);
        let packets = ble_frame::pack(payload, *index, self.packet_size)?;
        tracing::info!(
            "[nearby] BLE message send: bytes={} index={} fragments={}",
            payload.len(),
            *index,
            packets.len()
        );
        let (reply_tx, reply_rx) = oneshot::channel();
        self.writes
            .send(WriteJob {
                packets,
                reply: reply_tx,
            })
            .await
            .map_err(|_| anyhow::anyhow!("BLE transport is closed"))?;
        reply_rx
            .await
            .map_err(|_| anyhow::anyhow!("BLE transport closed during write"))?
    }
}

async fn run_att_pump(
    att: AttSocket,
    handles: LyraHandles,
    use_write_request: bool,
    mut write_rx: mpsc::Receiver<WriteJob>,
    incoming_tx: mpsc::UnboundedSender<Result<Vec<u8>>>,
    mut stop_rx: watch::Receiver<bool>,
) {
    let mut assembler = ble_frame::Assembler::default();
    let mut buf = [0u8; 1024];
    struct InFlightWrite {
        queue: VecDeque<Vec<u8>>,
        reply: oneshot::Sender<Result<()>>,
        deadline: tokio::time::Instant,
    }
    let mut in_flight: Option<InFlightWrite> = None;
    let [w_lo, w_hi] = handles.write_handle.to_le_bytes();

    let send_fragment = |opcode: u8, fragment: &[u8]| -> Vec<u8> {
        let mut pdu = Vec::with_capacity(3 + fragment.len());
        pdu.extend_from_slice(&[opcode, w_lo, w_hi]);
        pdu.extend_from_slice(fragment);
        pdu
    };

    loop {
        if *stop_rx.borrow() {
            break;
        }
        let write_timeout = async {
            match &in_flight {
                Some(pending) => tokio::time::sleep_until(pending.deadline).await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::select! {
            _ = stop_rx.changed() => {
                break;
            }
            _ = write_timeout => {
                if let Some(pending) = in_flight.take() {
                    let _ = pending.reply.send(Err(anyhow::anyhow!("timed out waiting for phone BLE ATT write confirmation")));
                }
                let _ = incoming_tx.send(Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "BLE ATT write response timed out",
                ).into()));
                break;
            }
            job = write_rx.recv(), if in_flight.is_none() => {
                let Some(job) = job else {
                    break;
                };
                if !use_write_request {
                    let mut result = Ok(());
                    for fragment in &job.packets {
                        let pdu = send_fragment(ATT_WRITE_CMD, fragment);
                        if let Err(error) = att.send_pdu(&pdu).await {
                            result = Err(error);
                            break;
                        }
                    }
                    let failed = result.is_err();
                    let _ = job.reply.send(result);
                    if failed {
                        let _ = incoming_tx.send(Err(io::Error::new(
                            io::ErrorKind::BrokenPipe,
                            "BLE ATT write command failed",
                        ).into()));
                        break;
                    }
                } else {
                    let mut queue = VecDeque::from(job.packets);
                    match queue.pop_front() {
                        Some(first) => {
                            let pdu = send_fragment(ATT_WRITE_REQ, &first);
                            if let Err(error) = att.send_pdu(&pdu).await {
                                let _ = job.reply.send(Err(error));
                                let _ = incoming_tx.send(Err(io::Error::new(
                                    io::ErrorKind::BrokenPipe,
                                    "BLE ATT write request failed",
                                ).into()));
                                break;
                            }
                            in_flight = Some(InFlightWrite {
                                queue,
                                reply: job.reply,
                                deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                            });
                        }
                        None => {
                            let _ = job.reply.send(Ok(()));
                        }
                    }
                }
            }
            received = att.recv_pdu(&mut buf) => {
                let n = match received {
                    Ok(n) => n,
                    Err(error) => {
                        if let Some(pending) = in_flight.take() {
                            let _ = pending.reply.send(Err(anyhow::anyhow!("BLE connection lost during write: {error:#}")));
                        }
                        let _ = incoming_tx.send(Err(error));
                        break;
                    }
                };
                let pdu = &buf[..n];
                match att.handle_peer_request(pdu).await {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(error) => {
                        if let Some(pending) = in_flight.take() {
                            let _ = pending.reply.send(Err(anyhow::anyhow!("failed to reply to phone ATT request: {error:#}")));
                        }
                        let _ = incoming_tx.send(Err(error));
                        break;
                    }
                }
                match pdu[0] {
                    ATT_HANDLE_VALUE_NTF | ATT_HANDLE_VALUE_IND => {
                        if pdu.len() >= 3
                            && u16::from_le_bytes([pdu[1], pdu[2]]) == handles.notify_handle
                        {
                            match assembler.feed(&pdu[3..]) {
                                Ok(Some(payload)) => {
                                    tracing::info!(
                                        "[nearby] BLE message received: bytes={}",
                                        payload.len()
                                    );
                                    if incoming_tx.send(Ok(payload)).is_err() {
                                        break;
                                    }
                                }
                                Ok(None) => {}
                                Err(error) => {
                                    let _ = incoming_tx.send(Err(error));
                                    break;
                                }
                            }
                        }
                    }
                    ATT_WRITE_RSP => {
                        if let Some(mut pending) = in_flight.take() {
                            if let Some(next) = pending.queue.pop_front() {
                                let pdu = send_fragment(ATT_WRITE_REQ, &next);
                                if let Err(error) = att.send_pdu(&pdu).await {
                                    let _ = pending.reply.send(Err(error));
                                    let _ = incoming_tx.send(Err(io::Error::new(
                                        io::ErrorKind::BrokenPipe,
                                        "BLE ATT write fragment failed",
                                    ).into()));
                                    break;
                                }
                                in_flight = Some(InFlightWrite {
                                    queue: pending.queue,
                                    reply: pending.reply,
                                    deadline: tokio::time::Instant::now() + Duration::from_secs(10),
                                });
                            } else {
                                let _ = pending.reply.send(Ok(()));
                            }
                        }
                    }
                    ATT_ERROR_RSP if pdu.len() >= 5 && pdu[1] == ATT_WRITE_REQ => {
                        let err_handle = u16::from_le_bytes([pdu[2], pdu[3]]);
                        let code = pdu[4];
                        if let Some(pending) = in_flight.take() {
                            let _ = pending.reply.send(Err(anyhow::anyhow!(
                                "write to Lyra BLE characteristic rejected: handle=0x{err_handle:04x} att_err=0x{code:02x}"
                            )));
                        }
                    }
                    other => {
                        tracing::debug!("[nearby] ignoring ATT PDU opcode=0x{other:02x} len={n}");
                    }
                }
            }
        }
    }

    if let Some(pending) = in_flight.take() {
        let _ = pending
            .reply
            .send(Err(anyhow::anyhow!("BLE transport closed")));
    }
    // Best-effort CCCD unsubscribe before dropping the L2CAP fd.
    let [c_lo, c_hi] = handles.cccd_handle.to_le_bytes();
    let _ = tokio::time::timeout(
        Duration::from_millis(150),
        att.send_pdu(&[ATT_WRITE_REQ, c_lo, c_hi, 0x00, 0x00]),
    )
    .await;
}
