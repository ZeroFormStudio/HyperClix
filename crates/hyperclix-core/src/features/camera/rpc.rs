//! Camera JSON-RPC and hardware-service framing helpers.
use crate::{
    Result,
    protocol::messages::camera::{
        CameraEnvelope, HardwareInfo, METADATA_CATEGORY, hardware_from_envelope,
    },
    session::{Channel, ChannelEvent},
};
use anyhow::{Context, bail};
use prost::Message as _;
use serde_json::{Value as Json, json};
use std::time::Duration;
use tokio::sync::broadcast;

pub(super) const ERROR_NO_CAMERA: i64 = -20001;
pub(super) const ERROR_CONFIGURE_FAIL: i64 = -20002;

async fn raw_receive(rx: &mut broadcast::Receiver<ChannelEvent>) -> Result<Vec<u8>> {
    match rx.recv().await? {
        ChannelEvent::Data(data) => Ok(data),
        ChannelEvent::Closed(reason) => bail!("Camera channel closed: {reason}"),
    }
}

pub(super) async fn metadata_exchange(
    channel: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    packet: &[u8],
    action: u64,
    timeout: Duration,
) -> Result<Vec<u8>> {
    channel.send(packet).await?;
    // The phone may open the camera SDK channel before hardware enumeration
    // finishes; a metadata query sent immediately after PeerPortResponse can
    // be dropped, so retry until the phone answers.
    let resend_period = if action == 4 {
        Duration::from_millis(1500)
    } else {
        timeout + Duration::from_secs(3600)
    };
    let mut resend =
        tokio::time::interval_at(tokio::time::Instant::now() + resend_period, resend_period);
    tokio::time::timeout(timeout, async {
        loop {
            let data = tokio::select! {
                _ = resend.tick() => {
                    tracing::info!("[camera] resend hardware query action={action}");
                    channel.send(packet).await?;
                    continue;
                }
                data = raw_receive(rx) => data?,
            };
            let response = CameraEnvelope::decode(data.as_slice())?;
            if response.category() != METADATA_CATEGORY {
                continue;
            }
            let body = response.body.as_ref();
            let resp_action = body.map_or(0, |b| b.action());
            let resp_status = body.map_or(0, |b| b.status());
            if resp_action == action {
                if action == 4 {
                    anyhow::ensure!(
                        response.response_code() == 1,
                        "Camera hardware query rejected: {}",
                        response.response_code()
                    );
                } else {
                    let accepted = match action {
                        6 => matches!(resp_status, 4 | 5),
                        8 => matches!(resp_status, 4 | 6),
                        _ => resp_status == 4,
                    };
                    anyhow::ensure!(
                        accepted,
                        "Camera hardware action {action} rejected: {resp_status}",
                    );
                }
                return Ok(data);
            }
        }
    })
    .await
    .with_context(|| format!("Camera hardware action {action} timed out"))?
}

pub(super) fn select_hardware(data: &[u8], index: usize) -> Result<HardwareInfo> {
    let response = CameraEnvelope::decode(data)?;
    let list = response
        .body
        .as_ref()
        .map(|b| b.hardware.as_slice())
        .unwrap_or(&[]);
    for (position, hardware) in list.iter().enumerate() {
        tracing::info!(
            "[camera] exposed hardware[{position}]: id={:?} owner={:?} kind={} type={} device_id={:?} property={:?} attributes={:?}",
            hardware.id(),
            hardware.owner(),
            hardware.kind(),
            hardware.device_type(),
            hardware.device_id(),
            truncate(hardware.property()),
            truncate(hardware.attributes())
        );
    }
    tracing::info!(
        "[camera] selecting hardware index={index} of {} exposed",
        list.len()
    );
    hardware_from_envelope(&response, index)
}

fn truncate(value: &str) -> &str {
    const LIMIT: usize = 160;
    if value.len() <= LIMIT {
        return value;
    }
    &value[..value.floor_char_boundary(LIMIT)]
}

pub(super) fn cleanup_timeout(options: &super::CameraOptions) -> Duration {
    options.timeout.min(Duration::from_secs(5))
}

pub(super) fn reassociate_timeout(options: &super::CameraOptions) -> Duration {
    options.timeout.min(Duration::from_secs(10))
}

pub(super) fn version_timeout(options: &super::CameraOptions) -> Duration {
    options.timeout.min(Duration::from_secs(5))
}

pub(super) fn is_retryable(error: &anyhow::Error) -> bool {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<RpcRejection>())
        .is_some_and(|rejection| matches!(rejection.code, ERROR_NO_CAMERA | ERROR_CONFIGURE_FAIL))
}

pub(super) async fn rpc_exchange(
    channel: &Channel,
    rx: &mut broadcast::Receiver<ChannelEvent>,
    method: &str,
    params: Option<Json>,
    id: u64,
    duration: Duration,
) -> Result<Json> {
    let mut request = json!({"jsonrpc":"2.0", "id":id, "method":format!("rpcCamera.{method}")});
    if let Some(params) = params {
        request["params"] = params;
    }
    channel.send(&serde_json::to_vec(&request)?).await?;
    tokio::time::timeout(duration, async {
        loop {
            let data = raw_receive(rx).await?;
            let reply: Json = serde_json::from_slice(&data)?;
            if reply["id"].as_u64() != Some(id) {
                continue;
            }
            return rpc_result(method, &reply);
        }
    })
    .await
    .with_context(|| format!("Camera {method} timed out"))?
}

#[derive(Debug)]
struct RpcRejection {
    method: String,
    code: i64,
    message: String,
}
impl std::fmt::Display for RpcRejection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Camera {} rejected: code {} ({})",
            self.method, self.code, self.message
        )
    }
}
impl std::error::Error for RpcRejection {}

pub(super) fn rpc_result(method: &str, reply: &Json) -> Result<Json> {
    let cleanup = method == "close";
    if let Some(error) = reply.get("error") {
        let code = error["code"].as_i64().unwrap_or(0);
        let message = error["message"].as_str().unwrap_or_default();
        tracing::info!("[camera] {method} JSON-RPC error code={code} message={message}");
        if cleanup && code == ERROR_NO_CAMERA {
            tracing::info!("[camera] {method} returned -20001 (device already closed)");
            return Ok(Json::Null);
        }
        return Err(RpcRejection {
            method: method.into(),
            code,
            message: message.into(),
        }
        .into());
    }
    let result = reply.get("result").context("Camera RPC has no result")?;
    let code = result["code"].as_i64().unwrap_or(0);
    // ERROR_NO_CAMERA: the phone may already have closed the camera before our
    // cleanup RPC arrives; accept that as already closed during cleanup.
    if code != 0 && !(cleanup && code == ERROR_NO_CAMERA) {
        return Err(RpcRejection {
            method: method.into(),
            code,
            message: result["message"].as_str().unwrap_or_default().into(),
        }
        .into());
    }
    Ok(result.clone())
}
