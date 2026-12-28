//! Session D-Bus connection, auto-launch of `hyperclixd`, and live signal forwarding.
use crate::{events, video_server::VideoServer};
use anyhow::{Context, Result};
use futures_util::StreamExt;
use hyperclix_ipc::{
    CallStateSignalDto, ClipboardHistoryEntry, DAEMON_BUS_NAME, DAEMON_INTERFACE,
    DAEMON_OBJECT_PATH, DaemonClient, DaemonErrorDto, LogEntryDto, RelaySignalDto, ScreenConfigDto,
    SessionSummary, TransferSignalDto, actions, process, signals,
};
use serde::{Serialize, de::DeserializeOwned};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tauri::{AppHandle, Emitter, Manager};
use zbus::Proxy;

#[derive(Clone, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct LoginFinishedPayload {
    pub ok: bool,
    pub message: String,
}

#[derive(Clone, Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct ScreenConfigEventPayload {
    pub stream_id: String,
    pub config: ScreenConfigDto,
}

/// Connect to `hyperclixd`, auto-spawning the user daemon if not yet online.
pub(crate) async fn ensure_daemon() -> Result<DaemonClient> {
    let client = DaemonClient::connect().await?;
    if client.list_sessions().await.is_ok() {
        return Ok(client);
    }

    let bin =
        process::spawn_sibling("hyperclixd", &[], &[]).context("failed to spawn hyperclixd daemon")?;
    tracing::info!("[ui] hyperclixd not online; spawned {}", bin.display());

    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(120)).await;
        if client.list_sessions().await.is_ok() {
            tracing::info!("[ui] hyperclixd is online");
            return Ok(client);
        }
    }
    anyhow::bail!("timed out waiting for hyperclixd to come online; check logs")
}

fn forward_json_signal<T: DeserializeOwned + Serialize + Clone>(
    app: &AppHandle,
    signal: &zbus::Message,
    event: &str,
) {
    if let Ok(json) = signal.body().deserialize::<String>()
        && let Ok(payload) = serde_json::from_str::<T>(&json)
    {
        let _ = app.emit(event, payload);
    }
}

/// Forward every Session D-Bus signal from `hyperclixd` to the Tauri frontend,
/// invalidate cached `DaemonClient` + close streams if `hyperclixd` leaves the bus,
/// and apply real-time screen audio gain/mute updates directly in Rust.
pub(crate) fn spawn_signal_forwarder(
    app: AppHandle,
    client: DaemonClient,
    daemon_slot: Arc<tokio::sync::Mutex<Option<DaemonClient>>>,
    video: Arc<VideoServer>,
) {
    tauri::async_runtime::spawn(async move {
        loop {
            let proxy = match Proxy::new(
                client.connection(),
                DAEMON_BUS_NAME,
                DAEMON_OBJECT_PATH,
                DAEMON_INTERFACE,
            )
            .await
            {
                Ok(p) => p,
                Err(err) => {
                    tracing::warn!("[ui] D-Bus signal proxy error: {err:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };

            let mut stream = match proxy.receive_all_signals().await {
                Ok(s) => s,
                Err(err) => {
                    tracing::warn!("[ui] receive_all_signals failed: {err:#}");
                    tokio::time::sleep(Duration::from_secs(1)).await;
                    continue;
                }
            };
            let mut owner_stream = proxy.receive_owner_changed().await.ok();

            loop {
                tokio::select! {
                    owner = async {
                        match owner_stream.as_mut() {
                            Some(s) => s.next().await,
                            None => std::future::pending().await,
                        }
                    } => match owner {
                        Some(None) => {
                            tracing::warn!("[ui] hyperclixd left Session D-Bus; invalidating cached client");
                            *daemon_slot.lock().await = None;
                            let closed = video.close_all().await;
                            close_viewer_windows(&app, &closed);
                            let _ = app.emit(events::SESSIONS, Vec::<SessionSummary>::new());
                        }
                        Some(Some(_)) => {
                            let _ = app.emit(events::DAEMON_RECONNECTED, ());
                        }
                        None => break,
                    },
                    maybe_signal = stream.next() => {
                        let Some(signal) = maybe_signal else {
                            break;
                        };
                        dispatch_daemon_signal(&app, &video, &signal).await;
                    }
                }
            }
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
    });
}

async fn dispatch_daemon_signal(app: &AppHandle, video: &Arc<VideoServer>, signal: &zbus::Message) {
    let header = signal.header();
    let Some(member) = header.member().map(|m| m.as_str()) else {
        return;
    };
    match member {
        signals::SESSIONS_CHANGED => {
            if let Ok(json) = signal.body().deserialize::<String>()
                && let Ok(sessions) = serde_json::from_str::<Vec<SessionSummary>>(&json)
            {
                let active_ids: HashSet<&str> =
                    sessions.iter().map(|s| s.device_id.as_str()).collect();
                let closed = video.close_inactive_device_streams(&active_ids).await;
                close_viewer_windows(app, &closed);
                let _ = app.emit(events::SESSIONS, sessions);
            }
        }
        signals::CLIPBOARD_HISTORY_UPDATED => {
            forward_json_signal::<ClipboardHistoryEntry>(app, signal, events::CLIPBOARD_HISTORY);
        }
        signals::TRANSFER_EVENT => {
            forward_json_signal::<TransferSignalDto>(app, signal, events::TRANSFER);
        }
        signals::RELAY_EVENT => {
            forward_json_signal::<RelaySignalDto>(app, signal, events::RELAY);
        }
        signals::CALL_STATE_CHANGED => {
            forward_json_signal::<CallStateSignalDto>(app, signal, events::CALL_STATE);
        }
        signals::ERROR_OCCURRED => {
            forward_json_signal::<DaemonErrorDto>(app, signal, events::ERROR);
        }
        signals::LOGS_EMITTED => {
            forward_json_signal::<Vec<LogEntryDto>>(app, signal, events::LOG_ENTRIES);
        }
        signals::LOGIN_FINISHED => {
            if let Ok((ok, message)) = signal.body().deserialize::<(bool, String)>() {
                let _ = app.emit(events::LOGIN_FINISHED, LoginFinishedPayload { ok, message });
            }
        }
        signals::SCREEN_AUDIO_CHANGED => {
            if let Ok((stream_id, focus_muted)) = signal.body().deserialize::<(String, bool)>() {
                video.set_focus_muted(&stream_id, focus_muted).await;
            }
        }
        signals::SCREEN_CONFIG_CHANGED => {
            if let Ok((stream_id, config_json)) = signal.body().deserialize::<(String, String)>()
                && let Ok(config) = serde_json::from_str::<ScreenConfigDto>(&config_json)
            {
                let _ = app.emit(
                    events::SCREEN_CONFIG,
                    ScreenConfigEventPayload { stream_id, config },
                );
            }
        }
        signals::UI_ACTION_REQUESTED => {
            if let Ok((action, token)) = signal.body().deserialize::<(String, String)>() {
                let token = (!token.trim().is_empty()).then_some(token.as_str());
                dispatch_ui_action(app, &action, token).await;
            }
        }
        _ => {}
    }
}

/// Show and focus the main application window, creating it on demand if closed or deferred.
pub(crate) fn show_main_window(app: &AppHandle, activation_token: Option<&str>) -> bool {
    if let Some(main_win) = app.get_webview_window("main") {
        crate::activation::present_window(app, &main_win, activation_token);
        return true;
    }
    let Some(win_cfg) = app.config().app.windows.first() else {
        return false;
    };
    // Window transparency only serves the Wayland translucent shell + `ext-background-effect-v1`
    // blur (`background_blur`). On X11 nothing consumes it, and it trips WebKitGTK GBM buffer
    // allocation failures on NVIDIA proprietary drivers, so build the window opaque there.
    let builder = match tauri::WebviewWindowBuilder::from_config(app, win_cfg) {
        Ok(builder) if crate::viewer::is_wayland_session() && !opaque_window_forced() => builder,
        Ok(builder) => builder.transparent(false),
        Err(err) => {
            tracing::error!("[ui] failed to configure main window: {err:#}");
            return false;
        }
    };
    match builder.build() {
        Ok(win) => {
            crate::activation::present_window(app, &win, activation_token);
            true
        }
        Err(err) => {
            tracing::error!("[ui] failed to build main window: {err:#}");
            false
        }
    }
}

/// `HYPERCLIX_OPAQUE_WINDOW=1` forces an opaque main window even on Wayland, working around
/// WebKitGTK transparent-surface compositing failures (e.g. NVIDIA proprietary driver).
fn opaque_window_forced() -> bool {
    matches!(
        std::env::var("HYPERCLIX_OPAQUE_WINDOW")
            .unwrap_or_default()
            .trim()
            .to_ascii_lowercase()
            .as_str(),
        "1" | "true"
    )
}

pub(crate) fn close_viewer_windows(app: &AppHandle, stream_ids: &[String]) {
    for stream_id in stream_ids {
        let label = format!("viewer-{stream_id}");
        if let Some(win) = app.get_webview_window(&label) {
            let _ = win.close();
        }
    }
}

/// Route a UI action without opening or raising the main window unless explicitly requested.
pub(crate) async fn dispatch_ui_action(
    app: &AppHandle,
    action: &str,
    activation_token: Option<&str>,
) {
    if action == actions::SHOW {
        show_main_window(app, activation_token);
        return;
    }
    if let Some(device_id) = actions::parse_open_desktop(action) {
        if let Err(err) = crate::commands::open_desktop(app, device_id, activation_token).await {
            tracing::warn!("[ui] tray open_desktop({device_id}) failed: {err}");
            let _ = app.emit(
                events::ERROR,
                DaemonErrorDto {
                    device_id: Some(device_id.to_owned()),
                    message: err,
                },
            );
        }
        return;
    }
    tracing::debug!("[ui] ignoring unhandled background UI action: {action}");
}
