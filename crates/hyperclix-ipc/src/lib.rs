//! Frozen `xyz.zeroform.HyperClix` D-Bus / App ID identifiers, IPC DTOs and Session D-Bus client.
use serde::{Deserialize, Serialize};
use std::net::Ipv4Addr;

mod client;
#[cfg(feature = "flatpak")]
pub mod flatpak;
pub mod logging;
pub mod mac;
pub mod paths;
pub mod process;
pub use client::{DAEMON_RPC_CONTRACT, DaemonClient};

/// UI activation actions sent between tray / secondary UI instances / daemon.
pub mod actions {
    pub const SHOW: &str = "show";
    pub const OPEN_DESKTOP_PREFIX: &str = "open_desktop:";

    pub fn open_desktop(device_id: &str) -> String {
        format!("{OPEN_DESKTOP_PREFIX}{device_id}")
    }

    pub fn parse_open_desktop(action: &str) -> Option<&str> {
        action
            .strip_prefix(OPEN_DESKTOP_PREFIX)
            .map(str::trim)
            .filter(|id| !id.is_empty())
    }
}

/// Media stream format hints passed from `hyperclixd` to `hyperclix-ui` / `hyperclix-media`.
pub mod stream_hints {
    pub const DESKTOP_TS: &str = "desktop.ts";
    pub const CAMERA_H264: &str = "camera.h264";
    pub const CAMERA_HEVC: &str = "camera.hevc";
}

/// Session D-Bus signal names emitted by `hyperclixd` on `DAEMON_INTERFACE`.
pub mod signals {
    pub const SESSIONS_CHANGED: &str = "SessionsChanged";
    pub const LOGS_EMITTED: &str = "LogsEmitted";
    pub const LOGIN_FINISHED: &str = "LoginFinished";
    pub const CLIPBOARD_HISTORY_UPDATED: &str = "ClipboardHistoryUpdated";
    pub const UI_ACTION_REQUESTED: &str = "UiActionRequested";
    pub const TRANSFER_EVENT: &str = "TransferEvent";
    pub const RELAY_EVENT: &str = "RelayEvent";
    pub const SCREEN_AUDIO_CHANGED: &str = "ScreenAudioChanged";
    pub const SCREEN_CONFIG_CHANGED: &str = "ScreenConfigChanged";
    pub const CALL_STATE_CHANGED: &str = "CallStateChanged";
    pub const ERROR_OCCURRED: &str = "ErrorOccurred";

    pub const ALL: &[&str] = &[
        SESSIONS_CHANGED,
        LOGS_EMITTED,
        LOGIN_FINISHED,
        CLIPBOARD_HISTORY_UPDATED,
        UI_ACTION_REQUESTED,
        TRANSFER_EVENT,
        RELAY_EVENT,
        SCREEN_AUDIO_CHANGED,
        SCREEN_CONFIG_CHANGED,
        CALL_STATE_CHANGED,
        ERROR_OCCURRED,
    ];
}

/// Tauri frontend event channel names emitted by `hyperclix-ui`.
pub mod events {
    pub const SESSIONS: &str = "daemon://sessions";
    pub const DAEMON_RECONNECTED: &str = "daemon://reconnected";
    pub const CLIPBOARD_HISTORY: &str = "daemon://clipboard-history";
    pub const TRANSFER: &str = "daemon://transfer";
    pub const RELAY: &str = "daemon://relay";
    pub const ERROR: &str = "daemon://error";
    pub const LOGIN_FINISHED: &str = "daemon://login-finished";
    pub const SCREEN_CONFIG: &str = "daemon://screen-config";
    pub const CALL_STATE: &str = "daemon://call-state";
    pub const CONFIG_UPDATED: &str = "config://updated";
    pub const LOG_ENTRIES: &str = "log://entries";
}

/// Freedesktop / GTK4 Application ID.
pub const APP_ID: &str = "xyz.zeroform.HyperClix";

/// Unprivileged `systemd --user` daemon (`hyperclixd`) Session D-Bus name.
pub const DAEMON_BUS_NAME: &str = "xyz.zeroform.HyperClix.Daemon";
/// Session D-Bus object path for `hyperclixd`.
pub const DAEMON_OBJECT_PATH: &str = "/xyz/zeroform/HyperClix/Daemon";
/// Session D-Bus interface name for `hyperclixd`.
pub const DAEMON_INTERFACE: &str = "xyz.zeroform.HyperClix.Daemon";

/// Sandboxed non-root P2P daemon (`hyperclix-p2pd`) System D-Bus name.
pub const P2P_BUS_NAME: &str = "xyz.zeroform.HyperClix.P2P";
/// System D-Bus object path for `hyperclix-p2pd`.
pub const P2P_OBJECT_PATH: &str = "/xyz/zeroform/HyperClix/P2P";
/// System D-Bus interface name for `hyperclix-p2pd`.
pub const P2P_INTERFACE: &str = "xyz.zeroform.HyperClix.P2P";
/// Polkit action checked by `hyperclix-p2pd` before creating an isolated `hcp2pN` interface.
pub const P2P_POLKIT_ACTION: &str = "xyz.zeroform.hyperclix.p2p.join";

fn default_true() -> bool {
    true
}

/// Legacy single-device config accepted on read for one-time migration into `known_devices`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct LegacyLastDeviceConfig {
    pub name: String,
    pub ble_address: Option<String>,
    pub lan_ip: Option<String>,
    pub lan_port: Option<u16>,
    pub account_id: String,
}

/// Persisted peer device entry in `~/.config/hyperclix/config.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SavedDeviceConfig {
    pub device_id: String,
    pub name: String,
    #[serde(default)]
    pub device_type: u32,
    pub ble_address: Option<String>,
    pub lan_ip: Option<String>,
    pub lan_port: Option<u16>,
    pub account_id: String,
    #[serde(default = "default_true")]
    pub auto_connect: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub last_connected_ms: u64,
}

impl SavedDeviceConfig {
    pub fn normalized(&self) -> Self {
        Self {
            device_id: self.device_id.trim().to_owned(),
            name: self.name.trim().to_owned(),
            device_type: self.device_type,
            ble_address: self
                .ble_address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            lan_ip: self
                .lan_ip
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            lan_port: self.lan_port.filter(|&p| p != 0),
            account_id: self.account_id.trim().to_owned(),
            auto_connect: self.auto_connect,
            last_connected_ms: self.last_connected_ms,
        }
    }
}

pub fn default_hostname() -> String {
    for path in ["/etc/hostname", "/proc/sys/kernel/hostname"] {
        if let Ok(name) = std::fs::read_to_string(path) {
            let trimmed = name.trim();
            if !trimmed.is_empty() {
                return trimmed.to_owned();
            }
        }
    }
    "Linux PC".into()
}

/// Daemon-facing settings shared between `hyperclix-ui` and `hyperclixd`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(default)]
pub struct DaemonSettings {
    pub received_dir: String,
    pub received_flat: bool,
    pub notify_on_receive: bool,
    pub language: String,
    pub device_name: String,
    pub preferred_wifi_iface: String,
    pub preferred_lan_iface: String,
    pub preferred_lan_ip: String,
    pub auto_enable_clipboard: bool,
    pub auto_enable_relay: bool,
    pub auto_enable_calling: bool,
    /// Automatically reconnect to saved devices with `auto_connect` when `hyperclixd` starts.
    #[serde(alias = "auto_connect_on_boot")]
    pub auto_connect_on_startup: bool,
    /// Saved peer devices for quick reconnect and startup auto-connect.
    pub known_devices: Vec<SavedDeviceConfig>,
    /// Legacy single-device config read only for automatic migration into `known_devices`.
    #[serde(default, rename = "last_device", skip_serializing)]
    #[cfg_attr(feature = "ts-export", ts(skip))]
    pub legacy_last_device: Option<LegacyLastDeviceConfig>,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            received_dir: String::new(),
            received_flat: true,
            notify_on_receive: true,
            language: "auto".into(),
            device_name: default_hostname(),
            preferred_wifi_iface: String::new(),
            preferred_lan_iface: String::new(),
            preferred_lan_ip: String::new(),
            auto_enable_clipboard: true,
            auto_enable_relay: true,
            auto_enable_calling: true,
            auto_connect_on_startup: false,
            known_devices: Vec::new(),
            legacy_last_device: None,
        }
    }
}

impl DaemonSettings {
    pub fn normalized(&self) -> Self {
        let mut known: Vec<SavedDeviceConfig> = Vec::with_capacity(self.known_devices.len() + 1);
        for dev in &self.known_devices {
            let norm = dev.normalized();
            if norm.device_id.is_empty() && norm.name.is_empty() && norm.ble_address.is_none() {
                continue;
            }
            if let Some(existing) = known.iter_mut().find(|d| {
                !norm.device_id.is_empty() && d.device_id.eq_ignore_ascii_case(&norm.device_id)
            }) {
                *existing = norm;
            } else {
                known.push(norm);
            }
        }
        if let Some(legacy) = &self.legacy_last_device {
            let device_id = legacy
                .ble_address
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    let n = legacy.name.trim();
                    (!n.is_empty()).then_some(n)
                })
                .or_else(|| {
                    legacy
                        .lan_ip
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default()
                .to_owned();
            if !device_id.is_empty() {
                let migrated = SavedDeviceConfig {
                    device_id,
                    name: legacy.name.clone(),
                    device_type: 0,
                    ble_address: legacy.ble_address.clone(),
                    lan_ip: legacy.lan_ip.clone(),
                    lan_port: legacy.lan_port,
                    account_id: legacy.account_id.clone(),
                    auto_connect: true,
                    last_connected_ms: 0,
                }
                .normalized();
                let duplicate = known.iter().any(|d| {
                    d.device_id.eq_ignore_ascii_case(&migrated.device_id)
                        || (migrated.ble_address.is_some()
                            && d.ble_address
                                .as_deref()
                                .zip(migrated.ble_address.as_deref())
                                .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b)))
                });
                if !duplicate {
                    known.push(migrated);
                }
            }
        }
        Self {
            received_dir: self.received_dir.trim().to_owned(),
            language: self.language.trim().to_owned(),
            device_name: self.device_name.trim().to_owned(),
            preferred_wifi_iface: self.preferred_wifi_iface.trim().to_owned(),
            preferred_lan_iface: self.preferred_lan_iface.trim().to_owned(),
            preferred_lan_ip: self.preferred_lan_ip.trim().to_owned(),
            known_devices: known,
            legacy_last_device: None,
            ..self.clone()
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct AccountSummary {
    pub id: String,
    pub user_id: String,
    pub device_type: u32,
    pub profile: String,
    #[serde(default)]
    pub region: String,
    #[serde(default)]
    pub label: String,
    #[serde(default)]
    pub active: bool,
    pub directory: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SessionSummary {
    pub device_id: String,
    pub display_name: String,
    pub device_type: u32,
    pub account_id: String,
    pub ble_address: Option<String>,
    pub state: String,
    #[cfg_attr(feature = "ts-export", ts(type = "'Direct' | 'Lan' | 'Ble' | null"))]
    pub link_kind: Option<String>,
    #[cfg_attr(feature = "ts-export", ts(type = "string | null"))]
    pub local_ip: Option<Ipv4Addr>,
    #[cfg_attr(feature = "ts-export", ts(type = "string | null"))]
    pub peer_ip: Option<Ipv4Addr>,
    #[serde(default)]
    pub peer_port: Option<u16>,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    pub calling_enabled: bool,
    pub supports_calling: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ConnectDeviceRequest {
    pub target_key: String,
    #[serde(default)]
    pub local_ip: String,
    #[serde(default)]
    pub lan_ip: Option<String>,
    #[serde(default)]
    pub lan_port: Option<u16>,
    #[serde(default)]
    pub ble_address: Option<String>,
    #[serde(default)]
    pub device_name: String,
    #[serde(default)]
    pub wifi_iface: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct InterfaceDto {
    pub name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub address: Ipv4Addr,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct DeviceEndpointDto {
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub local_ip: Ipv4Addr,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub ip: Ipv4Addr,
    pub port: u16,
    pub name: String,
    pub device_type: Option<u32>,
    #[serde(default)]
    pub instance: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PhoneAppDto {
    pub package: String,
    pub name: String,
    pub icon: Vec<u8>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct BleDeviceDto {
    pub address: String,
    pub address_type: String,
    pub name: String,
    pub rssi: Option<i16>,
    pub paired: bool,
    pub same_account: Option<bool>,
    pub device_type: u8,
    #[serde(default)]
    pub advertising_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ScreenStreamMeta {
    pub stream_id: String,
    pub device_id: String,
    pub device_name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub session_id: u64,
    pub screen_id: u32,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub landscape: bool,
    pub package: String,
    pub app_name: String,
    pub hint: String,
    pub focus_muted: bool,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(type = "'Direct' | 'Lan' | 'Ble' | null"))]
    pub link_kind: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ScreenConfigDto {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub session_id: u64,
    pub screen_id: u32,
    pub width: u32,
    pub height: u32,
    pub real_width: u32,
    pub real_height: u32,
    pub landscape: bool,
    pub app_name: String,
    pub configuration: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct CameraStreamMeta {
    pub stream_id: String,
    pub device_id: String,
    pub device_name: String,
    pub camera_id: String,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub hint: String,
    #[serde(default)]
    #[cfg_attr(feature = "ts-export", ts(type = "'Direct' | 'Lan' | 'Ble' | null"))]
    pub link_kind: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ScreenInputDto {
    Mouse {
        action: u32,
        state: u32,
        x: i32,
        y: i32,
        scroll: i32,
    },
    Key {
        code: u32,
        meta: u32,
        down: bool,
    },
    Text {
        text: String,
    },
    Back,
    Home,
    Recents,
    AudioActive {
        active: bool,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct QrLoginInfo {
    pub image_path: String,
    pub expires_in_secs: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ClipboardFileDto {
    pub path: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ClipboardContentDto {
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub html: Option<String>,
    #[serde(default)]
    pub files: Vec<ClipboardFileDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ClipboardHistoryEntry {
    pub direction: String,
    pub device_id: Option<String>,
    pub device_name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub timestamp_ms: u64,
    pub content: ClipboardContentDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct EnvCheckDto {
    pub daemon_ok: bool,
    pub bluetooth_ok: bool,
    pub bluetooth_detail: String,
    pub wifi_interfaces: Vec<String>,
    pub max_managed_concurrent: u32,
    pub wifi_concurrent_p2p_ok: bool,
    pub wifi_concurrency_detail: String,
    pub p2p_available: bool,
    pub wayland_clipboard_ok: bool,
    pub wayland_clipboard_detail: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub enum RelayKind {
    /// A normal Android application that can be opened as a Mirror app screen.
    Mirror,
    Browser,
    Office,
    Intent,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct RelayApp {
    pub package: String,
    pub name: String,
    pub description: String,
    pub icon: Vec<u8>,
    pub kind: RelayKind,
    pub is_relay: bool,
    pub hide_icon: bool,
    pub support_sub_screen: bool,
    pub support_handoff: bool,
    pub support_pin: bool,
    pub unregister: bool,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub start_time: i64,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub send_time: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub enum RelayContent {
    Browser {
        url: String,
        url_type: u32,
        cookie_len: usize,
        targets: Vec<String>,
        package: String,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        session_id: u64,
    },
    Office {
        office_type: u32,
        url: String,
        path: String,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        size: u64,
        progress_page: u32,
        progress_range: u32,
        progress_string: String,
        package: String,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        session_id: u64,
    },
    Intent {
        uri: String,
        signature_len: usize,
        targets: Vec<String>,
        package: String,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        session_id: u64,
    },
}

impl RelayContent {
    pub fn package(&self) -> &str {
        match self {
            Self::Browser { package, .. }
            | Self::Office { package, .. }
            | Self::Intent { package, .. } => package,
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct RelayStateDto {
    pub device_id: String,
    pub enabled: bool,
    pub app: Option<RelayApp>,
    pub content: Option<RelayContent>,
    pub channel_id: Option<u32>,
    #[cfg_attr(feature = "ts-export", ts(type = "'Direct' | 'Lan' | 'Ble' | null"))]
    pub link_kind: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayEventDto {
    AppChanged {
        app: Option<RelayApp>,
    },
    Content {
        content: RelayContent,
    },
    MirrorRequested {
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        session_id: u64,
    },
    AttachRequested {
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        session_id: u64,
    },
    Closed {
        reason: String,
    },
    Error {
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct RelaySignalDto {
    pub device_id: String,
    pub event: RelayEventDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RelayOpenResult {
    External { target: String },
    File { path: String },
    App { package: String, name: String },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TransferFileInfoDto {
    pub name: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub size: u64,
    pub id: String,
    pub hash: String,
    pub mime_type: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TransferredFileDto {
    pub info: TransferFileInfoDto,
    pub path: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TransferSummaryDto {
    pub files: Vec<TransferredFileDto>,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub bytes: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TransferEventDto {
    Preparing,
    WaitingForIncoming,
    WaitingForPhone,
    Offer {
        files: Vec<TransferFileInfoDto>,
    },
    Progress {
        filename: String,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        transferred: u64,
        #[cfg_attr(feature = "ts-export", ts(type = "number"))]
        total: u64,
        file_index: usize,
        file_count: usize,
    },
    FileComplete {
        file: TransferredFileDto,
    },
    Complete {
        summary: TransferSummaryDto,
    },
    Cancelled,
    Failed {
        error: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct TransferSignalDto {
    pub device_id: String,
    pub device_name: String,
    pub transfer_id: String,
    #[cfg_attr(feature = "ts-export", ts(type = "'incoming' | 'outgoing'"))]
    pub direction: String,
    pub event: TransferEventDto,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct ActiveCallDto {
    pub device_id: String,
    pub number: String,
    pub contact_name: Option<String>,
    pub host_device_name: String,
    #[cfg_attr(
        feature = "ts-export",
        ts(type = "'ringing' | 'dialing' | 'active' | 'holding'")
    )]
    pub phase: String,
    #[cfg_attr(
        feature = "ts-export",
        ts(type = "'incoming' | 'outgoing' | 'transferred'")
    )]
    pub direction: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number | null"))]
    pub connected_at_ms: Option<u64>,
    pub mic_muted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct CallStateSignalDto {
    pub device_id: String,
    pub call: Option<ActiveCallDto>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct DaemonErrorDto {
    pub device_id: Option<String>,
    pub message: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct LogEntryDto {
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub ts_ms: u64,
    pub level: String,
    pub source: String,
    pub target: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ipc_dtos_round_trip_json() {
        let clip = ClipboardContentDto {
            text: Some("hello".into()),
            html: Some("<b>hello</b>".into()),
            files: vec![ClipboardFileDto {
                path: "/tmp/a.png".into(),
                mime_type: "image/png".into(),
            }],
        };
        let encoded = serde_json::to_string(&clip).unwrap();
        assert_eq!(
            serde_json::from_str::<ClipboardContentDto>(&encoded).unwrap(),
            clip
        );

        let relay_open = RelayOpenResult::App {
            package: "com.example.app".into(),
            name: "Example".into(),
        };
        let encoded = serde_json::to_string(&relay_open).unwrap();
        assert_eq!(
            serde_json::from_str::<RelayOpenResult>(&encoded).unwrap(),
            relay_open
        );

        let relay_signal = RelaySignalDto {
            device_id: "dev12345".into(),
            event: RelayEventDto::AttachRequested { session_id: 42 },
        };
        let encoded = serde_json::to_string(&relay_signal).unwrap();
        assert_eq!(
            serde_json::from_str::<RelaySignalDto>(&encoded).unwrap(),
            relay_signal
        );

        let transfer_signal = TransferSignalDto {
            device_id: "dev12345".into(),
            device_name: "Xiaomi 15".into(),
            transfer_id: "tx-1".into(),
            direction: "outgoing".into(),
            event: TransferEventDto::Progress {
                filename: "photo.jpg".into(),
                transferred: 1024,
                total: 4096,
                file_index: 1,
                file_count: 3,
            },
        };
        let encoded = serde_json::to_string(&transfer_signal).unwrap();
        assert!(encoded.contains(r#""kind":"progress""#));
        assert_eq!(
            serde_json::from_str::<TransferSignalDto>(&encoded).unwrap(),
            transfer_signal
        );
    }

    #[test]
    fn daemon_settings_migrates_legacy_last_device_and_boot_alias() {
        let raw = r#"{
            "auto_connect_on_boot": true,
            "last_device": {
                "name": "Xiaomi 15",
                "ble_address": "AA:BB:CC:DD:EE:FF",
                "lan_ip": "192.168.1.50",
                "lan_port": 9001,
                "account_id": "acc-1"
            }
        }"#;
        let parsed: DaemonSettings = serde_json::from_str(raw).unwrap();
        let norm = parsed.normalized();
        assert!(norm.auto_connect_on_startup);
        assert!(norm.legacy_last_device.is_none());
        assert_eq!(norm.known_devices.len(), 1);
        assert_eq!(norm.known_devices[0].name, "Xiaomi 15");
        assert!(norm.known_devices[0].auto_connect);
        let reserialized = serde_json::to_string(&norm).unwrap();
        assert!(!reserialized.contains("last_device"));
        assert!(reserialized.contains("known_devices"));
    }

    #[test]
    fn open_desktop_action_round_trip() {
        let act = actions::open_desktop("dev12345");
        assert_eq!(actions::parse_open_desktop(&act), Some("dev12345"));
        assert_eq!(actions::parse_open_desktop("open_desktop:"), None);
        assert_eq!(actions::parse_open_desktop(actions::SHOW), None);
    }
}
