//! Local device identity and published Networking services.
use super::{ConnectOptions, MEDIUM_LAN, MEDIUM_LAN1, MEDIUM_P2P, random_key};
use crate::common::epoch_ms;
use crate::protocol::messages::{
    camera::{
        CameraEnvelope, dist_audio_hardware, hardware_association_reply,
        metadata_response_with_hardware,
    },
    device::{DeviceCredential, NetworkDevice, PhysicalDevice, device_group, device_service},
    lyra::PhysicalFrame,
};
use crate::{Result, identity::Account, proximity::WifiCapabilities};
use openssl::{hash::MessageDigest, sign::Signer};

pub(super) fn physical_device(
    account: &Account,
    name: &str,
    device_type: u32,
    supported_medium: u64,
    wifi: Option<&WifiCapabilities>,
) -> PhysicalDevice {
    let supported_medium = supported_medium | if wifi.is_some() { MEDIUM_P2P } else { 0 };
    PhysicalDevice {
        short_id: Some(account.short_id().into_bytes()),
        version: Some(1),
        account_id: Some(account.account_id().as_bytes()[..4].to_vec()),
        device_type: Some(device_type as u64),
        name: Some(name.into()),
        supported_medium: Some(supported_medium),
        wifi_proto: wifi.copied().map(WifiCapabilities::physical_proto),
    }
}

pub(super) fn physical_sync(
    account: &Account,
    name: &str,
    device_type: u32,
    medium: u64,
    wifi: Option<&WifiCapabilities>,
) -> PhysicalFrame {
    PhysicalFrame::sync_request(
        epoch_ms(),
        physical_device(account, name, device_type, MEDIUM_LAN | medium, wifi),
        medium,
    )
}

pub(super) fn network_device(account: &Account, o: &ConnectOptions) -> Result<NetworkDevice> {
    let nonce = random_key();
    let mut signer = Signer::new(MessageDigest::sha256(), &account.pkey)?;
    signer.update(&nonce)?;
    let group = device_group(DeviceCredential {
        nonce: Some(nonce),
        certificate: Some(account.cert3.to_der()?),
        signature: Some(signer.sign_to_vec()?),
    });
    let mut services = vec![device_service(
        "com.xiaomi.mirror",
        "cast",
        o.capabilities.encode().to_vec(),
    )];
    if o.publish_mishare {
        services.push(device_service(
            "com.miui.mishare.connectivity",
            "miLyraShare",
            Vec::new(),
        ));
        services.push(device_service("pcmanager", "miLyraShare", Vec::new()));
        services.push(device_service(
            "pcmanager",
            "miLyraShareTransfer",
            Vec::new(),
        ));
        services.push(device_service("pcmanager", "miShareBasic", Vec::new()));
    }
    if o.publish_notifications {
        services.push(device_service(
            "com.milink.service",
            "NotificationTrans",
            Vec::new(),
        ));
    }
    // The phone only advertises its `universalClipboard` capability toward
    // peers that declare clipboard support themselves; real PC clients always
    // list this service, so publish it unconditionally instead of gating on
    // the local clipboard toggle.
    services.push(device_service("pcmanager", "universalClipboard", vec![1]));
    services.push(device_service(
        "com.milink.service",
        "publicMetadataVersion",
        vec![0, 0],
    ));
    services.push(device_service(
        "com.milink.service",
        "cameraP2P",
        Vec::new(),
    ));
    services.push(device_service(
        "com.milink.service",
        "miHandoff",
        Vec::new(),
    ));
    Ok(NetworkDevice {
        name: Some(o.device_name.clone()),
        device_type: Some(account.device_type as u64),
        full_id: Some(account.full_id().into_bytes()),
        account_id: Some(account.account_id().into_bytes()),
        service_version: None,
        services,
        group: Some(group),
        region: o.build_region.clone(),
        market_name: Some(
            o.market_name
                .as_deref()
                .unwrap_or(&o.device_name)
                .to_owned(),
        ),
        supported_medium: Some(
            MEDIUM_LAN
                | MEDIUM_LAN1
                | if o.wifi_capabilities.is_some() {
                    MEDIUM_P2P
                } else {
                    0
                },
        ),
        short_id: Some(account.short_id()),
        lan_port: None,
        lan_ip: None,
        wifi_ssid: None,
    })
}

/// Build the reply packet for inbound `com.milink.service:distributedHardware` requests.
pub(super) fn hardware_metadata_reply(
    account: &Account,
    device_name: &str,
    expose_audio: bool,
    request: &CameraEnvelope,
) -> Option<Vec<u8>> {
    let body = request.body.as_ref()?;
    let own_id = account.short_id();
    let device_type = account.device_type as u64;
    match body.action() {
        3 => {
            let hardware = if expose_audio {
                dist_audio_hardware(&own_id, device_name, device_type)
            } else {
                Vec::new()
            };
            Some(metadata_response_with_hardware(
                &own_id,
                request.seq_id(),
                device_type,
                4,
                0,
                hardware,
            ))
        }
        action @ (5 | 7 | 11) => Some(hardware_association_reply(
            &own_id,
            device_type,
            action + 1,
            body.hardware.clone(),
            4,
        )),
        _ => None,
    }
}
