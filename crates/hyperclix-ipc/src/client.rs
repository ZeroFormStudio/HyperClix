//! Typed async Session D-Bus client for `hyperclixd` (`xyz.zeroform.HyperClix.Daemon`).
use crate::{
    AccountSummary, ActiveCallDto, BleDeviceDto, CameraStreamMeta, ClipboardHistoryEntry,
    ConnectDeviceRequest, DAEMON_BUS_NAME, DAEMON_INTERFACE, DAEMON_OBJECT_PATH, DaemonSettings,
    DeviceEndpointDto, EnvCheckDto, InterfaceDto, LogEntryDto, PhoneAppDto, QrLoginInfo,
    RelayOpenResult, RelayStateDto, ScreenInputDto, ScreenStreamMeta, SessionSummary,
};
use anyhow::{Context, Result};
use serde::{Serialize, de::DeserializeOwned};
use std::os::unix::net::UnixStream;
use zbus::{
    Connection, Proxy,
    proxy::{Builder, CacheProperties},
    zvariant::{DynamicDeserialize, DynamicType, OwnedFd},
};

macro_rules! count_args {
    () => { 0usize };
    ($head:ident $(, $tail:ident)*) => { 1usize + count_args!($($tail),*) };
}

macro_rules! daemon_rpc {
    ($($kind:ident $fn_name:ident ( $($arg:ident : $ty:ty),* $(,)? ) -> $ret:ty => $method:literal ;)*) => {
        impl DaemonClient {
            $(daemon_rpc!(@one $kind $fn_name ( $($arg : $ty),* ) -> $ret => $method);)*
        }

        /// Complete `(dbus_method_name, input_arg_count)` contract expected by `DaemonClient`.
        /// Verified against `HyperClixDaemon`'s introspected D-Bus interface in `hyperclixd` tests.
        pub const DAEMON_RPC_CONTRACT: &[(&str, usize)] = &[
            $(($method, count_args!($($arg),*)),)*
            ("ApplySettings", 1),
            ("ConnectDevice", 1),
            ("OpenApp", 5),
            ("SendScreenInput", 2),
        ];
    };
    (@one unit $fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $_ret:ty => $method:literal) => {
        pub async fn $fn_name(&self, $($arg: $ty),*) -> Result<()> {
            self.call_unit($method, &($($arg,)*)).await
        }
    };
    (@one raw $fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty => $method:literal) => {
        pub async fn $fn_name(&self, $($arg: $ty),*) -> Result<$ret> {
            self.call_raw($method, &($($arg,)*)).await
        }
    };
    (@one json $fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty => $method:literal) => {
        pub async fn $fn_name(&self, $($arg: $ty),*) -> Result<$ret> {
            self.call_json($method, &($($arg,)*)).await
        }
    };
    (@one stream $fn_name:ident ( $($arg:ident : $ty:ty),* ) -> $ret:ty => $method:literal) => {
        pub async fn $fn_name(&self, $($arg: $ty),*) -> Result<($ret, UnixStream)> {
            self.call_stream($method, &($($arg,)*)).await
        }
    };
}

/// Client handle connected to the user's `hyperclixd` daemon over Session D-Bus.
/// Caches a single `Proxy<'static>` (with property caching disabled) across calls.
#[derive(Clone)]
pub struct DaemonClient {
    connection: Connection,
    proxy: Proxy<'static>,
}

impl DaemonClient {
    pub async fn connect() -> Result<Self> {
        let connection = Connection::session()
            .await
            .context("failed to connect to Session D-Bus")?;
        let proxy = Builder::new(&connection)
            .destination(DAEMON_BUS_NAME)?
            .path(DAEMON_OBJECT_PATH)?
            .interface(DAEMON_INTERFACE)?
            .cache_properties(CacheProperties::No)
            .build()
            .await
            .context("failed to build hyperclixd D-Bus proxy")?;
        Ok(Self { connection, proxy })
    }

    async fn call_raw<R, B>(&self, method: &str, body: &B) -> Result<R>
    where
        R: for<'d> DynamicDeserialize<'d>,
        B: Serialize + DynamicType,
    {
        Ok(self.proxy.call(method, body).await?)
    }

    async fn call_unit<B: Serialize + DynamicType>(&self, method: &str, body: &B) -> Result<()> {
        let (): () = self.proxy.call(method, body).await?;
        Ok(())
    }

    async fn call_json<T: DeserializeOwned, B: Serialize + DynamicType>(
        &self,
        method: &str,
        body: &B,
    ) -> Result<T> {
        let raw: String = self.proxy.call(method, body).await?;
        Ok(serde_json::from_str(&raw)?)
    }

    async fn call_stream<T: DeserializeOwned, B: Serialize + DynamicType>(
        &self,
        method: &str,
        body: &B,
    ) -> Result<(T, UnixStream)> {
        let (meta_json, fd): (String, OwnedFd) = self.proxy.call(method, body).await?;
        let meta: T = serde_json::from_str(&meta_json)?;
        let stream: UnixStream = std::os::fd::OwnedFd::from(fd).into();
        Ok((meta, stream))
    }

    pub async fn apply_settings(&self, settings: &DaemonSettings) -> Result<()> {
        let json = serde_json::to_string(settings)?;
        self.call_unit("ApplySettings", &(json,)).await
    }

    pub async fn connect_device(&self, req: &ConnectDeviceRequest) -> Result<SessionSummary> {
        let json = serde_json::to_string(req)?;
        self.call_json("ConnectDevice", &(json,)).await
    }

    /// Open an independent app window on `device_id` (`width`/`height`/`density` = `None` uses native).
    pub async fn open_app(
        &self,
        device_id: &str,
        package: &str,
        width: Option<u32>,
        height: Option<u32>,
        density: Option<u32>,
    ) -> Result<(ScreenStreamMeta, UnixStream)> {
        self.call_stream(
            "OpenApp",
            &(
                device_id,
                package,
                width.unwrap_or(0),
                height.unwrap_or(0),
                density.unwrap_or(0),
            ),
        )
        .await
    }

    pub async fn send_screen_input(&self, stream_id: &str, input: &ScreenInputDto) -> Result<()> {
        let json = serde_json::to_string(input)?;
        self.call_unit("SendScreenInput", &(stream_id, json.as_str()))
            .await
    }

    pub fn connection(&self) -> &Connection {
        &self.connection
    }
}

daemon_rpc! {
    raw    daemon_version() -> String => "DaemonVersion";
    unit   shutdown() -> () => "Shutdown";
    json   get_recent_logs() -> Vec<LogEntryDto> => "GetRecentLogs";
    raw    get_log_level() -> String => "GetLogLevel";
    raw    set_log_level(level: &str) -> String => "SetLogLevel";
    json   list_accounts() -> Vec<AccountSummary> => "ListAccounts";
    json   account_info() -> Option<AccountSummary> => "AccountInfo";
    json   load_account(id: &str) -> AccountSummary => "LoadAccount";
    json   register_account(id: &str) -> AccountSummary => "RegisterAccount";
    unit   remove_account(id: &str) -> () => "RemoveAccount";
    json   begin_qr_login(profile: &str, region: &str, locale: &str) -> QrLoginInfo => "BeginQrLogin";
    unit   cancel_qr_login() -> () => "CancelQrLogin";
    json   list_interfaces() -> Vec<InterfaceDto> => "ListInterfaces";
    raw    list_wifi_interfaces() -> Vec<String> => "ListWifiInterfaces";
    json   scan_ble(timeout_secs: u64) -> Vec<BleDeviceDto> => "ScanBle";
    json   discover_lan(local_ip: &str, timeout_secs: u64) -> Vec<DeviceEndpointDto> => "DiscoverLan";
    json   list_sessions() -> Vec<SessionSummary> => "ListSessions";
    json   connect_lan(local_ip: &str, peer_ip: &str, port: u16, device_name: &str, wifi_iface: &str) -> SessionSummary => "ConnectLan";
    json   connect_ble_to_lan(ble_address: &str, local_ip: &str, device_name: &str, wifi_iface: &str) -> SessionSummary => "ConnectBleToLan";
    json   connect_ble_to_p2p(ble_address: &str, device_name: &str, wifi_iface: &str) -> SessionSummary => "ConnectBleToP2p";
    json   connect_ble_smart(ble_address: &str, local_ip: &str, device_name: &str, wifi_iface: &str) -> SessionSummary => "ConnectBleSmart";
    unit   cancel_connect(target: &str) -> () => "CancelConnect";
    json   upgrade_to_p2p(device_id: &str, wifi_iface: &str) -> SessionSummary => "UpgradeToP2p";
    unit   disconnect(device_id: &str) -> () => "Disconnect";
    unit   disconnect_all() -> () => "DisconnectAll";
    unit   set_clipboard_enabled(device_id: &str, enabled: bool) -> () => "SetClipboardEnabled";
    unit   send_clipboard_text(device_id: &str, text: &str) -> () => "SendClipboardText";
    json   clipboard_history() -> Vec<ClipboardHistoryEntry> => "GetClipboardHistory";
    json   check_environment() -> EnvCheckDto => "CheckEnvironment";
    unit   trigger_ui_action(action: &str) -> () => "TriggerUiAction";
    raw    get_received_dir() -> String => "GetReceivedDir";
    json   list_apps(device_id: &str) -> Vec<PhoneAppDto> => "ListApps";
    raw    send_files(device_id: &str, paths: Vec<String>) -> String => "SendFiles";
    unit   cancel_transfer(transfer_id: &str) -> () => "CancelTransfer";
    unit   set_relay_enabled(device_id: &str, enabled: bool) -> () => "SetRelayEnabled";
    json   get_relay_state(device_id: &str) -> RelayStateDto => "GetRelayState";
    json   open_relay(device_id: &str) -> RelayOpenResult => "OpenRelay";
    stream open_desktop(device_id: &str) -> ScreenStreamMeta => "OpenDesktop";
    stream attach_screen(device_id: &str) -> ScreenStreamMeta => "AttachScreen";
    unit   resize_app_screen(stream_id: &str, width: u32, height: u32) -> () => "ResizeAppScreen";
    unit   drop_files_to_screen(stream_id: &str, paths: Vec<String>, x: i32, y: i32) -> () => "DropFilesToScreen";
    unit   request_screen_keyframe(stream_id: &str) -> () => "RequestScreenKeyframe";
    unit   close_screen(stream_id: &str) -> () => "CloseScreen";
    stream open_camera(device_id: &str, camera_id: u32, width: u32, height: u32) -> CameraStreamMeta => "OpenCamera";
    unit   close_camera(stream_id: &str) -> () => "CloseCamera";
    unit   set_calling_enabled(device_id: &str, enabled: bool) -> () => "SetCallingEnabled";
    json   get_active_calls() -> Vec<ActiveCallDto> => "GetActiveCalls";
    unit   answer_call(device_id: &str) -> () => "AnswerCall";
    unit   reject_call(device_id: &str) -> () => "RejectCall";
    unit   hangup_call(device_id: &str) -> () => "HangupCall";
    unit   hold_call(device_id: &str, hold: bool) -> () => "HoldCall";
    unit   silence_call(device_id: &str) -> () => "SilenceCall";
    unit   set_call_mic_muted(device_id: &str, muted: bool) -> () => "SetCallMicMuted";
    unit   transfer_call_to_phone(device_id: &str) -> () => "TransferCallToPhone";
    unit   dial_number(device_id: &str, number: &str) -> () => "DialNumber";
}
