//! Account management, device discovery, and session connection commands.

use super::{QrLoginUiInfo, UiState, daemon_cmd, err_str};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hyperclix_ipc::{
    AccountSummary, BleDeviceDto, DaemonClient, DeviceEndpointDto, DeviceSession, InterfaceDto,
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
    session_info() -> SessionSummary => session_info();
    sessions_list() -> Vec<DeviceSession> => sessions_list();
    select_session(session_id: u64) -> SessionSummary => select_session(session_id);
    cancel_connect() -> () => cancel_connect();
    upgrade_to_p2p(wifi_iface: String) -> SessionSummary => upgrade_to_p2p(&wifi_iface);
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

async fn apply_post_connect_defaults(state: &UiState, client: &DaemonClient) {
    let cfg = state.config.lock().await.clone();
    if cfg.auto_enable_relay {
        let _ = client.set_relay_enabled(true).await;
    }
    if cfg.auto_enable_clipboard {
        let _ = client.set_clipboard_enabled(true).await;
    }
}

async fn finish_connect<F, Fut>(state: &UiState, connect: F) -> Result<SessionSummary, String>
where
    F: FnOnce(DaemonClient) -> Fut,
    Fut: std::future::Future<Output = anyhow::Result<SessionSummary>>,
{
    let client = state.require_daemon().await?;
    let summary = connect(client.clone()).await.map_err(err_str)?;
    apply_post_connect_defaults(state, &client).await;
    client.session_info().await.map_err(err_str).or(Ok(summary))
}

#[tauri::command]
pub(crate) async fn connect_lan(
    state: State<'_, UiState>,
    local_ip: String,
    peer_ip: String,
    port: u16,
    device_name: String,
    wifi_iface: String,
) -> Result<SessionSummary, String> {
    finish_connect(&state, |client| async move {
        client
            .connect_lan(&local_ip, &peer_ip, port, &device_name, &wifi_iface)
            .await
    })
    .await
}

#[tauri::command]
pub(crate) async fn connect_ble_to_lan(
    state: State<'_, UiState>,
    ble_address: String,
    local_ip: String,
    device_name: String,
    wifi_iface: String,
) -> Result<SessionSummary, String> {
    finish_connect(&state, |client| async move {
        client
            .connect_ble_to_lan(&ble_address, &local_ip, &device_name, &wifi_iface)
            .await
    })
    .await
}

#[tauri::command]
pub(crate) async fn connect_ble_to_p2p(
    state: State<'_, UiState>,
    ble_address: String,
    device_name: String,
    wifi_iface: String,
) -> Result<SessionSummary, String> {
    finish_connect(&state, |client| async move {
        client
            .connect_ble_to_p2p(&ble_address, &device_name, &wifi_iface)
            .await
    })
    .await
}

#[tauri::command]
pub(crate) async fn connect_ble_smart(
    state: State<'_, UiState>,
    ble_address: String,
    local_ip: String,
    device_name: String,
    wifi_iface: String,
) -> Result<SessionSummary, String> {
    finish_connect(&state, |client| async move {
        client
            .connect_ble_smart(&ble_address, &local_ip, &device_name, &wifi_iface)
            .await
    })
    .await
}

#[tauri::command]
pub(crate) async fn disconnect(state: State<'_, UiState>) -> Result<(), String> {
    state.video.close_all().await;
    state
        .require_daemon()
        .await?
        .disconnect()
        .await
        .map_err(err_str)
}
