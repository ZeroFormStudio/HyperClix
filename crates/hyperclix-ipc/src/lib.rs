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
    pub const OPEN_DESKTOP: &str = "open_desktop";
}

/// Media stream format hints passed from `hyperclixd` to `hyperclix-ui` / `hyperclix-media`.
pub mod stream_hints {
    pub const DESKTOP_TS: &str = "desktop.ts";
    pub const CAMERA_H264: &str = "camera.h264";
    pub const CAMERA_HEVC: &str = "camera.hevc";
}

/// Session D-Bus signal names emitted by `hyperclixd` on `DAEMON_INTERFACE`.
pub mod signals {
    pub const SESSION_STATE_CHANGED: &str = "SessionStateChanged";
    pub const LOGS_EMITTED: &str = "LogsEmitted";
    pub const LOGIN_FINISHED: &str = "LoginFinished";
    pub const CLIPBOARD_CONTENT_RECEIVED: &str = "ClipboardContentReceived";
    pub const CLIPBOARD_HISTORY_UPDATED: &str = "ClipboardHistoryUpdated";
    pub const UI_ACTION_REQUESTED: &str = "UiActionRequested";
    pub const TRANSFER_EVENT: &str = "TransferEvent";
    pub const RELAY_EVENT: &str = "RelayEvent";
    pub const SCREEN_AUDIO_CHANGED: &str = "ScreenAudioChanged";
    pub const SCREEN_CONFIG_CHANGED: &str = "ScreenConfigChanged";
    pub const CALL_STATE_CHANGED: &str = "CallStateChanged";
    pub const ERROR_OCCURRED: &str = "ErrorOccurred";

    pub const ALL: &[&str] = &[
        SESSION_STATE_CHANGED,
        LOGS_EMITTED,
        LOGIN_FINISHED,
        CLIPBOARD_CONTENT_RECEIVED,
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
    pub const SESSION_STATE: &str = "daemon://session-state";
    pub const CLIPBOARD_CONTENT: &str = "daemon://clipboard-content";
    pub const CLIPBOARD_HISTORY: &str = "daemon://clipboard-history";
    pub const TRANSFER: &str = "daemon://transfer";
    pub const RELAY: &str = "daemon://relay";
    pub const ERROR: &str = "daemon://error";
    pub const LOGIN_FINISHED: &str = "daemon://login-finished";
    pub const SCREEN_CONFIG: &str = "daemon://screen-config";
    pub const CALL_STATE: &str = "daemon://call-state";
    pub const UI_ACTION: &str = "daemon://ui-action";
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

/// Daemon-relevant subset of `~/.config/hyperclix/config.json`, shared across
/// `hyperclixd` and `hyperclix-ui` as a single source of truth.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct LastDeviceConfig {
    pub name: String,
    pub ble_address: Option<String>,
    pub lan_ip: Option<String>,
    pub lan_port: Option<u16>,
    pub account_id: String,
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
    /// Automatically reconnect to `last_device` when `hyperclixd` starts.
    pub auto_connect_on_boot: bool,
    /// Last successfully connected phone for quick / boot reconnect.
    pub last_device: Option<LastDeviceConfig>,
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
            auto_connect_on_boot: false,
            last_device: None,
        }
    }
}

impl DaemonSettings {
    pub fn normalized(&self) -> Self {
        Self {
            received_dir: self.received_dir.trim().to_owned(),
            language: self.language.trim().to_owned(),
            device_name: self.device_name.trim().to_owned(),
            preferred_wifi_iface: self.preferred_wifi_iface.trim().to_owned(),
            preferred_lan_iface: self.preferred_lan_iface.trim().to_owned(),
            preferred_lan_ip: self.preferred_lan_ip.trim().to_owned(),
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

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub struct SessionSummary {
    pub connected: bool,
    pub state: String,
    #[cfg_attr(feature = "ts-export", ts(type = "'Direct' | 'Lan' | 'Ble' | null"))]
    pub link_kind: Option<String>,
    #[cfg_attr(feature = "ts-export", ts(type = "string | null"))]
    pub local_ip: Option<Ipv4Addr>,
    #[cfg_attr(feature = "ts-export", ts(type = "string | null"))]
    pub peer_ip: Option<Ipv4Addr>,
    #[serde(default)]
    pub peer_port: Option<u16>,
    pub peer_name: String,
    pub clipboard_enabled: bool,
    pub relay_enabled: bool,
    #[serde(default)]
    pub calling_enabled: bool,
}

impl SessionSummary {
    pub fn disconnected() -> Self {
        Self {
            connected: false,
            state: "disconnected".into(),
            link_kind: None,
            local_ip: None,
            peer_ip: None,
            peer_port: None,
            peer_name: String::new(),
            clipboard_enabled: false,
            relay_enabled: false,
            calling_enabled: false,
        }
    }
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
pub struct ActiveCallDto {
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

        let relay_event = RelayEventDto::AttachRequested { session_id: 42 };
        let encoded = serde_json::to_string(&relay_event).unwrap();
        assert_eq!(
            serde_json::from_str::<RelayEventDto>(&encoded).unwrap(),
            relay_event
        );

        let transfer_event = TransferEventDto::Progress {
            filename: "photo.jpg".into(),
            transferred: 1024,
            total: 4096,
            file_index: 1,
            file_count: 3,
        };
        let encoded = serde_json::to_string(&transfer_event).unwrap();
        assert!(encoded.contains(r#""kind":"progress""#));
        assert_eq!(
            serde_json::from_str::<TransferEventDto>(&encoded).unwrap(),
            transfer_event
        );
    }
}
