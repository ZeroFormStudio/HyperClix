//! Cross-device calling controller (call relay signaling and distributed audio transport).
mod dist_audio;

use crate::{
    LinkKind, Result,
    common::epoch_ms,
    protocol::{
        messages::calling::{
            CallOperate, RelayCallInfoRequest, RelayCallStateIdleRequest, RelayCallStateRequest,
            RelayDialRequest, RelayFrame, RelayOperateRequest, RelayReleaseRequest, RelayResponse,
            RelayRingRequest, RelayTransferRequest, release_reason, telecom_state,
        },
        service::{CALL_RELAY_PC, CALL_RELAY_PHONE, TRUST_PAIR},
    },
    session::{Channel, ChannelEvent, Session},
};
use anyhow::{Context, ensure};
use dist_audio::{AudioEndpoints, run_dist_audio_server};
use std::{
    collections::HashMap,
    sync::{
        Arc, Weak,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Mutex, oneshot, watch},
    task::JoinHandle,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallPhase {
    Ringing,
    Dialing,
    Active,
    Holding,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CallDirection {
    Incoming,
    Outgoing,
    Transferred,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallSnapshot {
    pub number: String,
    pub contact_name: Option<String>,
    pub host_device_name: String,
    pub phase: CallPhase,
    pub direction: CallDirection,
    pub connected_at_ms: Option<u64>,
    pub mic_muted: bool,
}

/// Owns the Lyra `relayCall` signaling loop and `DistAudioService` voice audio pipeline
/// for a single connected phone session.
#[derive(Clone)]
pub struct CallController {
    inner: Arc<Inner>,
}

struct Inner {
    session: Session,
    state_tx: watch::Sender<Option<CallSnapshot>>,
    relay_channel: Mutex<Option<Channel>>,
    pending: Mutex<HashMap<u32, oneshot::Sender<RelayResponse>>>,
    audio: Arc<Mutex<AudioEndpoints>>,
    mic_muted: Arc<AtomicBool>,
    next_method_id: AtomicU32,
    tasks: std::sync::Mutex<Vec<JoinHandle<()>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Ok(mut tasks) = self.tasks.lock() {
            for handle in tasks.drain(..) {
                handle.abort();
            }
        }
    }
}

impl CallController {
    /// Publish calling services on `session` and begin accepting phone relay & audio channels.
    pub async fn start(session: &Session) -> Result<Self> {
        session.set_calling_services(true).await?;
        let (state_tx, _) = watch::channel(None);
        let audio = Arc::new(Mutex::new(AudioEndpoints::default()));
        let mic_muted = Arc::new(AtomicBool::new(false));
        let inner = Arc::new(Inner {
            session: session.clone(),
            state_tx,
            relay_channel: Mutex::new(None),
            pending: Mutex::new(HashMap::new()),
            audio: Arc::clone(&audio),
            mic_muted: Arc::clone(&mic_muted),
            next_method_id: AtomicU32::new(10_000),
            tasks: std::sync::Mutex::new(Vec::new()),
        });
        let relay_inner = Arc::downgrade(&inner);
        let relay_task = tokio::spawn(async move { run_relay_server(relay_inner).await });
        let audio_session = session.clone();
        let audio_task = tokio::spawn(async move {
            run_dist_audio_server(audio_session, audio, mic_muted).await;
        });
        inner.tasks.lock().unwrap().extend([relay_task, audio_task]);
        spawn_call_state_idle_cleanup(Arc::downgrade(&inner), "startup");
        tracing::info!("[calling] cross-device calling controller started");
        Ok(Self { inner })
    }

    pub fn subscribe(&self) -> watch::Receiver<Option<CallSnapshot>> {
        self.inner.state_tx.subscribe()
    }

    pub fn current(&self) -> Option<CallSnapshot> {
        self.inner.state_tx.borrow().clone()
    }

    pub async fn answer(&self) -> Result<()> {
        self.send_operate(CallOperate::Answer).await
    }

    pub async fn reject(&self) -> Result<()> {
        let res = self.send_operate(CallOperate::Reject).await;
        self.clear_call().await;
        res
    }

    pub async fn hangup(&self) -> Result<()> {
        let res = self.send_operate(CallOperate::Disconnect).await;
        self.clear_call().await;
        res
    }

    pub async fn hold(&self) -> Result<()> {
        self.send_operate(CallOperate::Hold).await
    }

    pub async fn unhold(&self) -> Result<()> {
        self.send_operate(CallOperate::Unhold).await
    }

    pub async fn silence(&self) -> Result<()> {
        self.send_operate(CallOperate::Silence).await
    }

    /// Hand the active call back to the phone (`releaseType = 7`).
    pub async fn transfer_to_phone(&self) -> Result<()> {
        let number = self
            .current()
            .map(|c| c.number)
            .context("no active call to transfer back to phone")?;
        let req = RelayReleaseRequest {
            address: number,
            request_device_id: self.inner.local_device_id(),
            release_type: release_reason::RELAY_END,
        };
        let method_id = self.inner.next_id();
        let frame = RelayFrame::request("release", method_id, &req)?;
        tracing::info!("[calling] relayCall -> release (transfer_to_phone)");
        let res = self
            .send_on_relay(method_id, &frame.encode())
            .await
            .map(|_| ());
        self.clear_call().await;
        res
    }

    /// Place an outgoing call from the PC through the connected phone's cellular network.
    pub async fn dial(&self, raw_number: &str) -> Result<()> {
        let number: String = raw_number
            .chars()
            .filter(|c| c.is_ascii_digit() || matches!(c, '+' | '*' | '#'))
            .collect();
        ensure!(!number.is_empty(), "phone number is empty");
        ensure!(
            self.current().is_none(),
            "a cross-device call is already active"
        );

        let req = RelayDialRequest {
            address: number.clone(),
            request_device_id: self.inner.local_device_id(),
            video_state: 0,
        };
        let method_id = self.inner.next_id();
        let encoded = RelayFrame::request("dial", method_id, &req)?.encode();
        tracing::info!("[calling] relayPhoneCall -> dial");

        // Send `dial` on `relayPhoneCall`: the peer acknowledges it directly on that channel
        // and does not return a `dial` response frame over an already-open `relayCall` channel.
        let resp = self.inner.send_via_phone_channel(&encoded).await?;
        if let Some(r) = resp.as_ref() {
            ensure!(r.code == 200, "phone rejected relay request: {}", r.msg);
        }
        let host_device_name = resp
            .and_then(|r| r.host_device_name)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.inner.session.peer_display_name());

        self.inner.mic_muted.store(false, Ordering::Release);
        self.inner.state_tx.send_modify(|slot| {
            if let Some(call) = slot.as_mut() {
                call.direction = CallDirection::Outgoing;
                if call.host_device_name.is_empty() {
                    call.host_device_name = host_device_name;
                }
            } else {
                *slot = Some(CallSnapshot {
                    number,
                    contact_name: None,
                    host_device_name,
                    phase: CallPhase::Dialing,
                    direction: CallDirection::Outgoing,
                    connected_at_ms: None,
                    mic_muted: false,
                });
            }
        });
        Ok(())
    }

    pub fn set_mic_muted(&self, muted: bool) {
        tracing::info!("[calling] mic_muted={muted}");
        self.inner.mic_muted.store(muted, Ordering::Release);
        self.inner.state_tx.send_modify(|slot| {
            if let Some(call) = slot.as_mut() {
                call.mic_muted = muted;
            }
        });
    }

    /// Stop background loops, release audio streams, and withdraw Lyra calling services.
    pub async fn stop(&self) {
        let tasks: Vec<_> = self.inner.tasks.lock().unwrap().drain(..).collect();
        for handle in tasks {
            handle.abort();
        }
        self.inner.pending.lock().await.clear();
        self.clear_call().await;
        if let Some(ch) = self.inner.relay_channel.lock().await.take() {
            let _ = ch.close().await;
        }
        let _ = self.inner.session.set_calling_services(false).await;
        tracing::info!("[calling] cross-device calling controller stopped");
    }

    async fn send_operate(&self, op: CallOperate) -> Result<()> {
        let number = self
            .current()
            .map(|c| c.number)
            .context("no active call to operate on")?;
        let req = RelayOperateRequest {
            address: number,
            request_device_id: self.inner.local_device_id(),
            operate_type: op as i32,
        };
        let method_id = self.inner.next_id();
        let frame = RelayFrame::request("operate", method_id, &req)?;
        tracing::info!("[calling] relayCall -> operate({op:?})");
        self.send_on_relay(method_id, &frame.encode())
            .await
            .map(|_| ())
    }

    async fn send_on_relay(&self, method_id: u32, text: &str) -> Result<Option<RelayResponse>> {
        let existing = self.inner.relay_channel.lock().await.clone();
        if let Some(channel) = existing
            && !channel.is_closed()
        {
            let (tx, rx) = oneshot::channel();
            self.inner.pending.lock().await.insert(method_id, tx);
            if let Err(err) = channel.send(text.as_bytes()).await {
                self.inner.pending.lock().await.remove(&method_id);
                return Err(err);
            }
            let resp = match tokio::time::timeout(Duration::from_secs(10), rx).await {
                Ok(Ok(resp)) => resp,
                Ok(Err(_)) => anyhow::bail!("relayCall channel closed before phone replied"),
                Err(_) => {
                    self.inner.pending.lock().await.remove(&method_id);
                    anyhow::bail!("timed out waiting for phone relay response");
                }
            };
            ensure!(
                resp.code == 200,
                "phone rejected relay request: {}",
                resp.msg
            );
            return Ok(Some(resp));
        }
        tracing::info!("[calling] relayCall not open; falling back to relayPhoneCall");
        let resp = self.inner.send_via_phone_channel(text).await?;
        if let Some(r) = resp.as_ref() {
            ensure!(r.code == 200, "phone rejected relay request: {}", r.msg);
        }
        Ok(resp)
    }

    async fn clear_call(&self) {
        clear_call_inner(&self.inner).await;
    }
}

impl Inner {
    async fn send_via_phone_channel(&self, encoded: &str) -> Result<Option<RelayResponse>> {
        let ch = self
            .session
            .open_channel(CALL_RELAY_PHONE, TRUST_PAIR, self.session.sdk_platform())
            .await
            .context("open phone relayPhoneCall channel")?;
        let mut rx = ch.subscribe();
        ch.send(encoded.as_bytes()).await?;
        let reply = tokio::time::timeout(Duration::from_secs(10), async {
            match rx.recv().await? {
                ChannelEvent::Data(data) => Ok::<Vec<u8>, anyhow::Error>(data),
                ChannelEvent::Closed(reason) => {
                    anyhow::bail!("relayPhoneCall closed before reply: {reason}");
                }
            }
        })
        .await
        .context("timed out waiting for phone relay response")??;
        let _ = ch.close().await;
        tracing::debug!("[calling] relayPhoneCall reply ({} B)", reply.len());
        Ok(std::str::from_utf8(&reply)
            .ok()
            .and_then(|text| RelayFrame::decode(text).ok())
            .and_then(|frame| serde_json::from_str::<RelayResponse>(&frame.payload_json).ok()))
    }

    fn local_device_id(&self) -> String {
        self.session.account().short_id()
    }

    fn next_id(&self) -> u32 {
        let n = self.next_method_id.fetch_add(1, Ordering::Relaxed);
        10_000 + (n % 45_000)
    }
}

/// Send `relay://call_state_idle` over `relayPhoneCall` to release any residual peer-side
/// receive-role audio service binding left behind after an outgoing `dial` or prior session.
fn spawn_call_state_idle_cleanup(weak: Weak<Inner>, reason: &'static str) {
    tokio::spawn(async move {
        let Some(inner) = weak.upgrade() else {
            return;
        };
        if !matches!(
            inner.session.link_kind(),
            Some(LinkKind::Lan | LinkKind::Direct)
        ) {
            return;
        }
        if inner.state_tx.borrow().is_some() {
            return;
        }
        let req = RelayCallStateIdleRequest {
            address: "tel".to_owned(),
            request_device_id: inner.local_device_id(),
            call_state: "IDLE".to_owned(),
        };
        let encoded = match RelayFrame::request("call_state_idle", inner.next_id(), &req) {
            Ok(frame) => frame.encode(),
            Err(err) => {
                tracing::debug!("[calling] failed to encode call_state_idle ({reason}): {err:#}");
                return;
            }
        };
        tracing::info!("[calling] relayPhoneCall -> call_state_idle ({reason})");
        if let Err(err) = inner.send_via_phone_channel(&encoded).await {
            tracing::debug!("[calling] call_state_idle ({reason}) skipped/failed: {err:#}");
        }
    });
}

async fn run_relay_server(weak: Weak<Inner>) {
    let mut active: Option<(Channel, tokio::sync::broadcast::Receiver<ChannelEvent>)> = None;
    loop {
        let Some(inner) = weak.upgrade() else {
            break;
        };
        let session = inner.session.clone();
        if let Some((channel, rx)) = active.as_mut() {
            let next_channel = tokio::select! {
                accepted = session.accept_channel(CALL_RELAY_PC) => match accepted {
                    Ok(ch) => Some(ch),
                    Err(err) => {
                        tracing::debug!("[calling] relayCall accept loop ended: {err:#}");
                        break;
                    }
                },
                event = rx.recv() => match event {
                    Ok(ChannelEvent::Data(data)) => {
                        if !handle_relay_data(&inner, channel, &data).await {
                            let closed_id = channel.id();
                            active = None;
                            on_relay_channel_closed(&inner, closed_id).await;
                        }
                        continue;
                    }
                    Ok(ChannelEvent::Closed(_))
                    | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let closed_id = channel.id();
                        active = None;
                        on_relay_channel_closed(&inner, closed_id).await;
                        continue;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                },
            };
            if let Some(new_ch) = next_channel {
                tracing::info!("[calling] relayCall channel superseded id={}", new_ch.id());
                inner.pending.lock().await.clear();
                if let Some(old) = inner.relay_channel.lock().await.replace(new_ch.clone())
                    && old.id() != new_ch.id()
                {
                    let _ = old.close().await;
                }
                let new_rx = new_ch.subscribe();
                active = Some((new_ch, new_rx));
            }
        } else {
            let channel = match session.accept_channel(CALL_RELAY_PC).await {
                Ok(ch) => ch,
                Err(err) => {
                    tracing::debug!("[calling] relayCall accept loop ended: {err:#}");
                    break;
                }
            };
            tracing::info!("[calling] relayCall channel connected id={}", channel.id());
            if let Some(old) = inner.relay_channel.lock().await.replace(channel.clone())
                && old.id() != channel.id()
            {
                let _ = old.close().await;
            }
            let rx = channel.subscribe();
            active = Some((channel, rx));
        }
    }
}

async fn on_relay_channel_closed(inner: &Arc<Inner>, closed_id: u32) {
    let mut slot = inner.relay_channel.lock().await;
    if slot.as_ref().is_some_and(|c| c.id() == closed_id) {
        *slot = None;
        drop(slot);
        inner.pending.lock().await.clear();
        clear_call_inner(inner).await;
    }
}

async fn clear_call_inner(inner: &Arc<Inner>) {
    inner.audio.lock().await.stop_all();
    inner.mic_muted.store(false, Ordering::Release);
    let prev = inner.state_tx.send_replace(None);
    if prev.is_some_and(|call| call.direction == CallDirection::Outgoing) {
        spawn_call_state_idle_cleanup(Arc::downgrade(inner), "outgoing call ended");
    }
}

async fn handle_relay_data(inner: &Arc<Inner>, channel: &Channel, data: &[u8]) -> bool {
    let Ok(text) = std::str::from_utf8(data) else {
        tracing::warn!(
            "[calling] ignoring non-UTF-8 relayCall frame ({} B) head={}",
            data.len(),
            hex::encode(&data[..data.len().min(32)])
        );
        return true;
    };
    let frame = match RelayFrame::decode(text) {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!("[calling] ignoring malformed relay message: {err:#}");
            return true;
        }
    };
    if frame.is_response {
        tracing::debug!(
            "[calling] relayCall response method={} id={}",
            frame.method,
            frame.method_id
        );
        if let Some(tx) = inner.pending.lock().await.remove(&frame.method_id)
            && let Ok(resp) = serde_json::from_str::<RelayResponse>(&frame.payload_json)
        {
            let _ = tx.send(resp);
        }
        return true;
    }
    let own_id = inner.session.account().short_id();
    let reply_addr = dispatch_request(inner, &frame).await;
    let resp = RelayResponse::ok(reply_addr, own_id);
    if let Ok(reply) = RelayFrame::response(&frame.method, frame.method_id, &resp)
        && let Err(err) = channel.send(reply.encode().as_bytes()).await
    {
        tracing::warn!("[calling] failed to send relay response: {err:#}");
        return false;
    }
    true
}

async fn dispatch_request(inner: &Arc<Inner>, frame: &RelayFrame) -> String {
    tracing::info!(
        "[calling] relayCall <- method={} id={}",
        frame.method,
        frame.method_id
    );
    match frame.method.as_str() {
        "ring" => match serde_json::from_str::<RelayRingRequest>(&frame.payload_json) {
            Ok(req) => {
                let addr = req.address.clone();
                inner.mic_muted.store(false, Ordering::Release);
                let _ = inner.state_tx.send(Some(CallSnapshot {
                    number: req.address,
                    contact_name: None,
                    host_device_name: req.host_device_name,
                    phase: CallPhase::Ringing,
                    direction: CallDirection::Incoming,
                    connected_at_ms: None,
                    mic_muted: false,
                }));
                return addr;
            }
            Err(err) => tracing::warn!("[calling] failed to decode relay ring payload: {err}"),
        },
        "transfer" => match serde_json::from_str::<RelayTransferRequest>(&frame.payload_json) {
            Ok(req) => {
                let addr = req.address.clone();
                let connected_at_ms = epoch_ms().saturating_sub(req.connect_duration.max(0) as u64);
                inner.mic_muted.store(false, Ordering::Release);
                let _ = inner.state_tx.send(Some(CallSnapshot {
                    number: req.address,
                    contact_name: None,
                    host_device_name: req.host_device_name,
                    phase: CallPhase::Active,
                    direction: CallDirection::Transferred,
                    connected_at_ms: Some(connected_at_ms),
                    mic_muted: false,
                }));
                return addr;
            }
            Err(err) => tracing::warn!("[calling] failed to decode relay transfer payload: {err}"),
        },
        "update_call_info" => {
            match serde_json::from_str::<RelayCallInfoRequest>(&frame.payload_json) {
                Ok(req) => {
                    let addr = req.address.clone();
                    let name = (!req.contact_name.is_empty()).then_some(req.contact_name);
                    inner.state_tx.send_modify(|slot| {
                        if let Some(call) = slot.as_mut()
                            && (call.number == req.address || call.number.is_empty())
                        {
                            call.contact_name = name;
                        }
                    });
                    return addr;
                }
                Err(err) => {
                    tracing::warn!(
                        "[calling] failed to decode relay update_call_info payload: {err}"
                    );
                }
            }
        }
        "update_call_state" => {
            match serde_json::from_str::<RelayCallStateRequest>(&frame.payload_json) {
                Ok(req) => {
                    let addr = req.address.clone();
                    tracing::info!(
                        "[calling] relayCall <- update_call_state state={} disconnect={}",
                        req.call_state,
                        req.disconnect_code
                    );
                    apply_call_state(inner, req).await;
                    return addr;
                }
                Err(err) => {
                    tracing::warn!(
                        "[calling] failed to decode relay update_call_state payload: {err}"
                    );
                }
            }
        }
        "release" => match serde_json::from_str::<RelayReleaseRequest>(&frame.payload_json) {
            Ok(req) => {
                tracing::info!("[calling] relayCall <- release type={}", req.release_type);
                clear_call_inner(inner).await;
                return req.address;
            }
            Err(err) => tracing::warn!("[calling] failed to decode relay release payload: {err}"),
        },
        "call_state_idle" => {
            match serde_json::from_str::<RelayCallStateIdleRequest>(&frame.payload_json) {
                Ok(req) => {
                    clear_call_inner(inner).await;
                    return req.address;
                }
                Err(err) => {
                    tracing::warn!(
                        "[calling] failed to decode relay call_state_idle payload: {err}"
                    );
                }
            }
        }
        other => {
            tracing::debug!("[calling] ignoring unhandled relay method: {other}");
        }
    }
    String::new()
}

fn next_call_phase(current: Option<CallPhase>, call_state: i32) -> Option<CallPhase> {
    match call_state {
        telecom_state::INITIALIZING | telecom_state::NEW => {
            Some(current.unwrap_or(CallPhase::Dialing))
        }
        telecom_state::RINGING => Some(CallPhase::Ringing),
        telecom_state::DIALING => Some(CallPhase::Dialing),
        telecom_state::ACTIVE => Some(CallPhase::Active),
        telecom_state::HOLDING => Some(CallPhase::Holding),
        _ => None,
    }
}

async fn apply_call_state(inner: &Arc<Inner>, req: RelayCallStateRequest) {
    if req.call_state == telecom_state::DISCONNECTED {
        clear_call_inner(inner).await;
        return;
    }
    let current = inner.state_tx.borrow().as_ref().map(|c| c.phase);
    let Some(next_phase) = next_call_phase(current, req.call_state) else {
        tracing::debug!(
            "[calling] ignoring unknown telecom call_state={}",
            req.call_state
        );
        return;
    };
    inner.state_tx.send_modify(|slot| {
        if let Some(call) = slot.as_mut() {
            call.phase = next_phase;
            if next_phase == CallPhase::Active && call.connected_at_ms.is_none() {
                call.connected_at_ms = Some(epoch_ms());
            }
        } else {
            let direction = if next_phase == CallPhase::Dialing {
                CallDirection::Outgoing
            } else {
                CallDirection::Incoming
            };
            *slot = Some(CallSnapshot {
                number: req.address,
                contact_name: None,
                host_device_name: inner.session.peer_display_name(),
                phase: next_phase,
                direction,
                connected_at_ms: (next_phase == CallPhase::Active).then(epoch_ms),
                mic_muted: inner.mic_muted.load(Ordering::Acquire),
            });
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn next_call_phase_maps_telecom_states_without_premature_active() {
        assert_eq!(
            next_call_phase(None, telecom_state::INITIALIZING),
            Some(CallPhase::Dialing)
        );
        assert_eq!(
            next_call_phase(None, telecom_state::NEW),
            Some(CallPhase::Dialing)
        );
        assert_eq!(
            next_call_phase(Some(CallPhase::Ringing), telecom_state::NEW),
            Some(CallPhase::Ringing)
        );
        assert_eq!(
            next_call_phase(None, telecom_state::RINGING),
            Some(CallPhase::Ringing)
        );
        assert_eq!(
            next_call_phase(None, telecom_state::DIALING),
            Some(CallPhase::Dialing)
        );
        assert_eq!(
            next_call_phase(Some(CallPhase::Dialing), telecom_state::ACTIVE),
            Some(CallPhase::Active)
        );
        assert_eq!(
            next_call_phase(Some(CallPhase::Active), telecom_state::HOLDING),
            Some(CallPhase::Holding)
        );
        assert_eq!(next_call_phase(Some(CallPhase::Dialing), 99), None);
    }
}
