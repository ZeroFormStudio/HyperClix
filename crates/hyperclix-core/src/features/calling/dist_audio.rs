//! `com.miui.audiomonitor:DistAudioService` JSON-RPC 2.0 server backed by `hyperclix-media::call_audio`.
use crate::{
    Result,
    protocol::{
        messages::calling::{DistAudioObject, DistAudioParams, parse_dist_audio_param},
        service::DIST_AUDIO,
    },
    session::{Channel, ChannelEvent, Session},
};
use anyhow::{Context, ensure};
use base64::{Engine, engine::general_purpose::STANDARD};
use hyperclix_media::call_audio::{
    CallAudioSink, CallAudioSource,
    codec::{CALL_BITS_PER_SAMPLE, CALL_CHANNELS, CALL_SAMPLE_RATE},
};
use serde_json::{Value as Json, json};
use std::{
    net::Ipv4Addr,
    sync::{Arc, atomic::AtomicBool},
};
use tokio::sync::Mutex;

#[derive(Default)]
pub(super) struct AudioEndpoints {
    sink: Option<CallAudioSink>,
    source: Option<CallAudioSource>,
}

impl AudioEndpoints {
    pub(super) fn stop_all(&mut self) {
        if let Some(mut sink) = self.sink.take() {
            sink.stop();
        }
        if let Some(mut source) = self.source.take() {
            source.stop();
        }
    }
}

pub(super) async fn run_dist_audio_server(
    session: Session,
    audio: Arc<Mutex<AudioEndpoints>>,
    mic_muted: Arc<AtomicBool>,
) {
    loop {
        let channel = match session.accept_channel(DIST_AUDIO).await {
            Ok(ch) => ch,
            Err(err) => {
                tracing::debug!("[calling] DistAudioService accept loop ended: {err:#}");
                break;
            }
        };
        tracing::info!(
            "[calling] DistAudioService channel connected id={}",
            channel.id()
        );
        serve_channel(&session, channel, &audio, &mic_muted).await;
        tracing::info!("[calling] DistAudioService channel closed; stopping call audio");
        audio.lock().await.stop_all();
    }
}

async fn serve_channel(
    session: &Session,
    channel: Channel,
    audio: &Arc<Mutex<AudioEndpoints>>,
    mic_muted: &Arc<AtomicBool>,
) {
    let mut rx = channel.subscribe();
    loop {
        let data = match rx.recv().await {
            Ok(ChannelEvent::Data(data)) => data,
            Ok(ChannelEvent::Closed(_)) | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                break;
            }
            Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
        };
        let req: Json = match serde_json::from_slice(&data) {
            Ok(v) => v,
            Err(err) => {
                tracing::warn!("[calling] invalid DistAudio JSON-RPC payload: {err}");
                continue;
            }
        };
        let id = req.get("id").cloned();
        let method = req.get("method").and_then(Json::as_str).unwrap_or("");
        let params = req.get("params").unwrap_or(&Json::Null);
        let reply = dispatch_rpc(session, &channel, method, params, audio, mic_muted).await;
        if let Some(id) = id {
            let envelope = match reply {
                Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
                Err(err) => {
                    tracing::warn!("[calling] DistAudio RPC {method} failed: {err:#}");
                    json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32000, "message": format!("{err:#}") }
                    })
                }
            };
            if let Ok(bytes) = serde_json::to_vec(&envelope)
                && let Err(err) = channel.send(&bytes).await
            {
                tracing::warn!("[calling] failed to send DistAudio RPC reply: {err:#}");
                break;
            }
        }
    }
}

async fn dispatch_rpc(
    session: &Session,
    channel: &Channel,
    method: &str,
    raw_params: &Json,
    audio: &Arc<Mutex<AudioEndpoints>>,
    mic_muted: &Arc<AtomicBool>,
) -> Result<Json> {
    let short_name = method.rsplit('.').next().unwrap_or(method);
    tracing::info!("[calling] DistAudio RPC <- {method}");
    match short_name {
        "openSpeaker" => {
            let obj = parse_dist_audio_param(raw_params)?;
            open_speaker(session, channel, obj, audio).await?;
            Ok(Json::Bool(true))
        }
        "startSpeakerStream" => Ok(Json::Bool(true)),
        "stopSpeakerStream" | "closeSpeaker" => {
            if let Some(mut sink) = audio.lock().await.sink.take() {
                sink.stop();
            }
            Ok(Json::Bool(true))
        }
        "openMicrophone" => {
            let params = open_microphone(session, channel, audio, mic_muted).await?;
            Ok(serde_json::to_value(params)?)
        }
        "startMicrophoneStream" => Ok(Json::Bool(true)),
        "stopMicrophoneStream" | "closeMicrophone" => {
            if let Some(mut source) = audio.lock().await.source.take() {
                source.stop();
            }
            Ok(Json::Bool(true))
        }
        other => {
            tracing::warn!("[calling] unknown DistAudio RPC method: {other}");
            Ok(Json::Bool(false))
        }
    }
}

async fn open_speaker(
    session: &Session,
    channel: &Channel,
    obj: DistAudioObject,
    audio: &Arc<Mutex<AudioEndpoints>>,
) -> Result<()> {
    let params = obj.params.context("openSpeaker missing params")?;
    let peer_ip: Ipv4Addr = params
        .ip
        .as_deref()
        .context("openSpeaker missing phone IP")?
        .parse()
        .context("invalid openSpeaker IPv4 address")?;
    ensure!(params.port != 0, "openSpeaker port is zero");
    let key_b64 = params
        .encrypt_key
        .as_deref()
        .context("openSpeaker missing encryptKey")?;
    let key_vec = STANDARD
        .decode(key_b64)
        .context("invalid Base64 encryptKey")?;
    let key: [u8; 16] = key_vec
        .try_into()
        .map_err(|_| anyhow::anyhow!("openSpeaker encryptKey is not 16 bytes"))?;
    let (local_ip, bind_iface) = resolve_route(session, channel, peer_ip);
    tracing::info!(
        "[calling] starting speaker sink {local_ip} -> {peer_ip}:{} (rate={} ch={})",
        params.port,
        params.sample_rate,
        params.channels
    );
    let sink =
        CallAudioSink::start(local_ip, bind_iface.as_deref(), peer_ip, params.port, key).await?;
    let mut guard = audio.lock().await;
    if let Some(mut old) = guard.sink.replace(sink) {
        old.stop();
    }
    Ok(())
}

async fn open_microphone(
    session: &Session,
    channel: &Channel,
    audio: &Arc<Mutex<AudioEndpoints>>,
    mic_muted: &Arc<AtomicBool>,
) -> Result<DistAudioParams> {
    let (local_ip, bind_iface) = resolve_route(session, channel, channel.peer_ip());
    let source =
        CallAudioSource::start(local_ip, bind_iface.as_deref(), Arc::clone(mic_muted)).await?;
    let port = source.local_port;
    let encrypt_key = STANDARD.encode(source.key);
    tracing::info!("[calling] started mic source on {local_ip}:{port}");
    {
        let mut guard = audio.lock().await;
        if let Some(mut old) = guard.source.replace(source) {
            old.stop();
        }
    }
    Ok(DistAudioParams {
        bit_depth: CALL_BITS_PER_SAMPLE,
        channels: CALL_CHANNELS,
        dynamic_change: false,
        encrypt_key: Some(encrypt_key),
        ip: Some(local_ip.to_string()),
        port,
        sample_rate: CALL_SAMPLE_RATE,
    })
}

fn resolve_route(
    session: &Session,
    channel: &Channel,
    peer_ip: Ipv4Addr,
) -> (Ipv4Addr, Option<String>) {
    if !channel.local_ip().is_unspecified() {
        (
            channel.local_ip(),
            channel
                .bind_iface()
                .map(str::to_owned)
                .or_else(|| session.bind_iface_for_link(channel.link_kind())),
        )
    } else {
        (session.local_ip_for_peer(peer_ip), session.bind_iface())
    }
}
