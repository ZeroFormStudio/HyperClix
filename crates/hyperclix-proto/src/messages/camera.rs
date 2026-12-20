//! Camera hardware metadata envelopes backed by `features.proto`.
use crate::Result;
use crate::epoch_ms;
pub use crate::wire::features::{CameraBody, CameraEnvelope, HardwareInfo};
use anyhow::Context;
use prost::Message as _;

pub const METADATA_CATEGORY: &str = "CATEG:com.xiaomi.dist.hardware.service:hardware_service:cmd";

pub fn metadata_request(own_id: &str, device_type: u64) -> Vec<u8> {
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: Some(1),
        packet_type: Some(1),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(3),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

pub fn hardware_message(
    own_id: &str,
    hardware: &HardwareInfo,
    device_type: u64,
    action: u64,
) -> Vec<u8> {
    // SET_DEFAULT/RESET_DEFAULT are one-way MESSAGE packets (packet_type = 0).
    let mut normalized = hardware.clone();
    normalized.kind.get_or_insert(0);
    normalized.device_type.get_or_insert(0);
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: None,
        packet_type: Some(0),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            sub_action: (action == 5).then_some(1),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: Some(1),
            hardware: vec![normalized],
            status: None,
        }),
    }
    .encode_to_vec()
}

/// Hardware metadata response carrying local distributed hardware descriptors.
pub fn metadata_response_with_hardware(
    own_id: &str,
    seq_id: u64,
    device_type: u64,
    action: u64,
    status: u64,
    hardware: Vec<HardwareInfo>,
) -> Vec<u8> {
    let count = (!hardware.is_empty()).then_some(hardware.len() as u64);
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: (seq_id != 0).then_some(seq_id),
        packet_type: Some(2),
        response_code: Some(1),
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: count,
            status: (status != 0).then_some(status),
            hardware,
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

/// One-way message (`packet_type = 0`) acknowledging hardware association actions (6, 8, 12).
pub fn hardware_association_reply(
    own_id: &str,
    device_type: u64,
    action: u64,
    hardware: Vec<HardwareInfo>,
    status: u64,
) -> Vec<u8> {
    CameraEnvelope {
        version: Some(1),
        own_id: Some(own_id.to_owned()),
        timestamp: Some(epoch_ms()),
        category: Some(METADATA_CATEGORY.to_owned()),
        seq_id: None,
        packet_type: Some(0),
        response_code: None,
        body: Some(CameraBody {
            code: Some(3000011),
            action: Some(action),
            device_type: Some(device_type),
            service_name: Some("HardwareService".to_owned()),
            flag: Some(hardware.len() as u64),
            hardware,
            status: Some(status),
            ..Default::default()
        }),
    }
    .encode_to_vec()
}

/// Local virtual microphone (type 3) and speaker (type 4) descriptors for distributed audio.
pub fn dist_audio_hardware(
    own_id: &str,
    device_name: &str,
    device_type: u64,
) -> Vec<HardwareInfo> {
    const OWNER: &str = "com.xiaomi.distaudio";
    const SPEAKER_ATTR: &str =
        r#"{"version":1,"defaults":{"params":[{"channels":1,"bitDepth":16,"sampleRate":16000}]}}"#;
    const MIC_ATTR: &str =
        r#"{"version":1,"defaults":{"params":[{"channels":1,"bitDepth":16,"sampleRate":16000},{"channels":2,"bitDepth":16,"sampleRate":8000}]}}"#;
    vec![
        HardwareInfo {
            id: Some(format!("{own_id}_speaker")),
            owner: Some(OWNER.to_owned()),
            kind: Some(4),
            property: Some(String::new()),
            attributes: Some(SPEAKER_ATTR.to_owned()),
            device_id: Some(own_id.to_owned()),
            device_name: Some(device_name.to_owned()),
            device_type: Some(device_type),
        },
        HardwareInfo {
            id: Some(format!("{own_id}_mic")),
            owner: Some(OWNER.to_owned()),
            kind: Some(3),
            property: Some(String::new()),
            attributes: Some(MIC_ATTR.to_owned()),
            device_id: Some(own_id.to_owned()),
            device_name: Some(device_name.to_owned()),
            device_type: Some(device_type),
        },
    ]
}

pub fn hardware_from_envelope(env: &CameraEnvelope, index: usize) -> Result<HardwareInfo> {
    let body = env.body.as_ref().context("Camera envelope missing body")?;
    let mut hardware = body
        .hardware
        .get(index)
        .cloned()
        .context("Phone did not expose the selected camera hardware")?;
    if hardware.device_id().is_empty() && !env.own_id().is_empty() {
        hardware.device_id = env.own_id.clone();
    }
    if hardware.device_type() == 0 && body.device_type() != 0 {
        hardware.device_type = body.device_type;
    }
    Ok(hardware)
}
