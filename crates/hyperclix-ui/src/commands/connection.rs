//! Account management, device discovery, and session connection commands.

use super::{QrLoginUiInfo, UiState, daemon_cmd, err_str};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hyperclix_ipc::{
    AccountSummary, BleDeviceDto, ConnectDeviceRequest, DeviceEndpointDto, InterfaceDto,
    SessionSummary,
};
use tauri::State;

daemon_cmd! {
    list_accounts() -> Vec<AccountSummary> => list_accounts();
    account_info() -> Option<AccountSummary> => account_info();
    load_account(id: String) -> AccountSummary => load_account(&id);
    register_account(id: String) -> AccountSummary => register_account(&id);
    remove_account(id: String) -> () => remove_account(&id);
    cancel_qr_login() -> () => cancel_qr_login();
    list_interfaces() -> Vec<InterfaceDto> => list_interfaces();
    list_wifi_interfaces() -> Vec<String> => list_wifi_interfaces();
    scan_ble(timeout_secs: u64) -> Vec<BleDeviceDto> => scan_ble(timeout_secs);
    discover_lan(local_ip: String, timeout_secs: u64) -> Vec<DeviceEndpointDto> => discover_lan(&local_ip, timeout_secs);
    list_sessions() -> Vec<SessionSummary> => list_sessions();
    connect_device(req: ConnectDeviceRequest) -> SessionSummary => connect_device(&req);
    connect_lan(local_ip: String, peer_ip: String, port: u16, device_name: String, wifi_iface: String) -> SessionSummary => connect_lan(&local_ip, &peer_ip, port, &device_name, &wifi_iface);
    connect_ble_to_lan(ble_address: String, local_ip: String, device_name: String, wifi_iface: String) -> SessionSummary => connect_ble_to_lan(&ble_address, &local_ip, &device_name, &wifi_iface);
    connect_ble_to_p2p(ble_address: String, device_name: String, wifi_iface: String) -> SessionSummary => connect_ble_to_p2p(&ble_address, &device_name, &wifi_iface);
    connect_ble_smart(ble_address: String, local_ip: String, device_name: String, wifi_iface: String) -> SessionSummary => connect_ble_smart(&ble_address, &local_ip, &device_name, &wifi_iface);
    cancel_connect(target: Option<String>) -> () => cancel_connect(target.as_deref().unwrap_or(""));
    upgrade_to_p2p(device_id: String, wifi_iface: String) -> SessionSummary => upgrade_to_p2p(&device_id, &wifi_iface);
    disconnect(device_id: String) -> () => disconnect(&device_id);
    disconnect_all() -> () => disconnect_all();
}

#[tauri::command]
pub(crate) async fn begin_qr_login(
    state: State<'_, UiState>,
    profile: String,
    region: Option<String>,
    locale: Option<String>,
) -> Result<QrLoginUiInfo, String> {
    let region = region.as_deref().unwrap_or("cn");
    let locale = locale.as_deref().unwrap_or("en_US");
    let info = state
        .require_daemon()
        .await?
        .begin_qr_login(&profile, region, locale)
        .await
        .map_err(err_str)?;
    let bytes = tokio::fs::read(&info.image_path)
        .await
        .map_err(|e| format!("failed to read QR image: {e}"))?;
    let image_data_url = format!("data:image/png;base64,{}", BASE64.encode(bytes));
    Ok(QrLoginUiInfo {
        image_data_url,
        expires_in_secs: info.expires_in_secs,
    })
}
