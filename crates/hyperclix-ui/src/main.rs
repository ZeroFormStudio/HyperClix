//! HyperClix Tauri 2 thin-client desktop application.
//!
//! Communicates exclusively with `hyperclixd` over Session D-Bus (`hyperclix-ipc`)
//! and plays live video/audio streams from `OwnedFd` via `hyperclix-media` + WebGL2.
mod activation;
mod blur;
mod commands;
mod config;
mod daemon;
mod events;
mod keymap;
mod logging;
mod systemd;
mod video_server;
mod viewer;

use commands::UiState;
use hyperclix_ipc::{DaemonClient, actions, process};
use std::sync::{Arc, atomic::AtomicBool};
use tauri::{Emitter, Manager};
use tokio::sync::Mutex;

fn parse_action_arg() -> Option<String> {
    std::env::args()
        .skip(1)
        .find_map(|arg| arg.strip_prefix("--action=").map(str::to_owned))
}

fn main() {
    let requested_action = parse_action_arg();
    let startup_token = activation::take_env_activation_token();
    let Some(_instance_lock) = process::try_acquire_ui_lock() else {
        // Another HyperClix UI window is already open: signal it via hyperclixd and exit fast.
        let action = requested_action.unwrap_or_else(|| actions::SHOW.into());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build();
        if let Ok(rt) = rt {
            rt.block_on(async {
                if let Ok(client) = DaemonClient::connect().await {
                    let _ = client
                        .trigger_ui_action(&action, startup_token.as_deref().unwrap_or(""))
                        .await;
                }
            });
        }
        return;
    };

    logging::init();
    let initial_config = config::load_config();
    let daemon_slot: Arc<Mutex<Option<DaemonClient>>> = Arc::new(Mutex::new(None));

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .setup(move |app| {
            let handle = app.handle().clone();
            logging::attach_app(handle.clone());
            let daemon_cell = daemon_slot.clone();
            let startup_cfg = initial_config.clone();
            let startup_action = requested_action.filter(|a| a != actions::SHOW);

            let video = tauri::async_runtime::block_on(video_server::VideoServer::start(
                daemon_cell.clone(),
            ))?;

            app.manage(UiState {
                app: handle.clone(),
                daemon: daemon_cell,
                daemon_init: Mutex::new(()),
                forwarder_started: AtomicBool::new(false),
                video,
                config: Mutex::new(initial_config),
            });

            // Only open the main window on normal launch or explicit `show` action;
            // tray shortcuts like `open_desktop` open their target window directly.
            if startup_action.is_none() {
                daemon::show_main_window(&handle, startup_token.as_deref());
            }

            // Connect/spawn hyperclixd once via UiState (serialized with frontend commands).
            tauri::async_runtime::spawn(async move {
                let state = handle.state::<UiState>();
                match state.require_daemon().await {
                    Ok(client) => {
                        let _ = client.apply_settings(&startup_cfg.daemon_settings()).await;
                        if let Some(action) = startup_action {
                            daemon::dispatch_ui_action(&handle, &action, startup_token.as_deref())
                                .await;
                            if handle.webview_windows().is_empty() {
                                handle.exit(0);
                            }
                        }
                    }
                    Err(err) => {
                        tracing::error!("[ui] failed to connect hyperclixd: {err}");
                        let _ = handle.emit(
                            events::ERROR,
                            hyperclix_ipc::DaemonErrorDto {
                                device_id: None,
                                message: err,
                            },
                        );
                        if handle.webview_windows().is_empty() {
                            handle.exit(1);
                        }
                    }
                }
            });

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::is_debug_mode,
            commands::viewer_position_supported,
            commands::get_config,
            commands::save_config,
            commands::reset_app_window_sizes,
            commands::reset_viewer_positions,
            commands::set_app_window_size,
            commands::get_autostart_status,
            commands::set_autostart_enabled,
            commands::app_version_info,
            commands::restart_user_daemon,
            commands::check_app_update,
            commands::check_environment,
            commands::get_logs_dir,
            commands::get_recent_logs,
            commands::get_log_level,
            commands::set_log_level,
            commands::open_dir,
            commands::set_background_blur,
            commands::background_blur_supported,
            commands::list_accounts,
            commands::account_info,
            commands::load_account,
            commands::register_account,
            commands::remove_account,
            commands::begin_qr_login,
            commands::cancel_qr_login,
            commands::list_interfaces,
            commands::list_wifi_interfaces,
            commands::scan_ble,
            commands::discover_lan,
            commands::list_sessions,
            commands::connect_device,
            commands::connect_lan,
            commands::connect_ble_to_lan,
            commands::connect_ble_to_p2p,
            commands::cancel_connect,
            commands::upgrade_to_p2p,
            commands::disconnect,
            commands::disconnect_all,
            commands::set_clipboard_enabled,
            commands::send_clipboard_text,
            commands::get_clipboard_history,
            commands::get_received_dir,
            commands::list_apps,
            commands::send_files,
            commands::cancel_transfer,
            commands::set_relay_enabled,
            commands::get_relay_state,
            commands::open_relay,
            commands::set_calling_enabled,
            commands::get_active_calls,
            commands::answer_call,
            commands::reject_call,
            commands::hangup_call,
            commands::hold_call,
            commands::silence_call,
            commands::set_call_mic_muted,
            commands::transfer_call_to_phone,
            commands::dial_number,
            commands::open_desktop_viewer,
            commands::attach_screen_viewer,
            commands::open_app_viewer,
            commands::open_camera_viewer,
            commands::get_viewer_bootstrap,
            commands::send_screen_mouse,
            commands::send_screen_key,
            commands::send_screen_text,
            commands::send_screen_nav,
            commands::set_screen_audio_active,
            commands::set_viewer_volume,
            commands::resize_app_screen,
            commands::fit_viewer_aspect,
            commands::drop_files_to_screen,
            commands::close_viewer,
        ])
        .run(tauri::generate_context!())
        .expect("failed to run HyperClix Tauri window");
}
