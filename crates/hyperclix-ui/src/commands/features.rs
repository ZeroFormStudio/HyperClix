//! Clipboard, file transfer, phone apps, and app relay commands.

use super::{PhoneAppUiDto, UiState, daemon_cmd, err_str};
use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use hyperclix_ipc::{ActiveCallDto, ClipboardHistoryEntry, RelayOpenResult, RelayStateDto};
use tauri::State;

daemon_cmd! {
    set_clipboard_enabled(device_id: String, enabled: bool) -> () => set_clipboard_enabled(&device_id, enabled);
    send_clipboard_text(device_id: String, text: String) -> () => send_clipboard_text(&device_id, &text);
    get_clipboard_history() -> Vec<ClipboardHistoryEntry> => clipboard_history();
    get_received_dir() -> String => get_received_dir();
    send_files(device_id: String, paths: Vec<String>) -> String => send_files(&device_id, paths);
    cancel_transfer(transfer_id: String) -> () => cancel_transfer(&transfer_id);
    set_relay_enabled(device_id: String, enabled: bool) -> () => set_relay_enabled(&device_id, enabled);
    get_relay_state(device_id: String) -> RelayStateDto => get_relay_state(&device_id);
    open_relay(device_id: String) -> RelayOpenResult => open_relay(&device_id);
    set_calling_enabled(device_id: String, enabled: bool) -> () => set_calling_enabled(&device_id, enabled);
    get_active_calls() -> Vec<ActiveCallDto> => get_active_calls();
    answer_call(device_id: String) -> () => answer_call(&device_id);
    reject_call(device_id: String) -> () => reject_call(&device_id);
    hangup_call(device_id: String) -> () => hangup_call(&device_id);
    hold_call(device_id: String, hold: bool) -> () => hold_call(&device_id, hold);
    silence_call(device_id: String) -> () => silence_call(&device_id);
    set_call_mic_muted(device_id: String, muted: bool) -> () => set_call_mic_muted(&device_id, muted);
    transfer_call_to_phone(device_id: String) -> () => transfer_call_to_phone(&device_id);
    dial_number(device_id: String, number: String) -> () => dial_number(&device_id, &number);
}

#[tauri::command]
pub(crate) async fn list_apps(
    state: State<'_, UiState>,
    device_id: String,
) -> Result<Vec<PhoneAppUiDto>, String> {
    let apps = state
        .require_daemon()
        .await?
        .list_apps(&device_id)
        .await
        .map_err(err_str)?;
    Ok(apps
        .into_iter()
        .map(|a| PhoneAppUiDto {
            package: a.package,
            name: a.name,
            icon_data_url: (!a.icon.is_empty())
                .then(|| format!("data:image/png;base64,{}", BASE64.encode(a.icon))),
        })
        .collect())
}
