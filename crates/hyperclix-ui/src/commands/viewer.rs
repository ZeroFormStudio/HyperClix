//! Screen and camera viewer lifecycle, input forwarding, audio, and window sizing commands.

use super::{UiState, err_str, normalize_app_size};
use crate::{config, keymap, video_server::ViewerBootstrap, viewer};
use hyperclix_ipc::{ScreenInputDto, ScreenStreamMeta, events, stream_hints};
use hyperclix_media::{MediaPlayer, PlaybackOptions};
use tauri::{AppHandle, Emitter, Manager, State};

async fn launch_screen_viewer(
    app: &AppHandle,
    state: &UiState,
    meta: ScreenStreamMeta,
    stream: std::os::unix::net::UnixStream,
    window_key: &str,
    fallback_title: &str,
) -> Result<ViewerBootstrap, String> {
    let cfg = state.config.lock().await.clone();
    let player = MediaPlayer::play_fd(
        stream,
        stream_hints::DESKTOP_TS,
        PlaybackOptions {
            audio: cfg.audio_enabled,
            audio_device: cfg.audio_device,
            virtual_camera: None,
            hw_decode: cfg.hw_decode_enabled,
        },
    );
    let title = if meta.app_name.is_empty() {
        fallback_title.to_owned()
    } else {
        meta.app_name.clone()
    };
    let (w, h) =
        viewer::preferred_screen_dims(meta.width, meta.height, meta.real_width, meta.real_height);
    let bootstrap = state.video.register_screen(meta, player).await;
    viewer::launch_viewer_window(
        app,
        state.video.clone(),
        bootstrap,
        window_key,
        &title,
        w,
        h,
    )
    .await
}

pub(crate) async fn open_desktop_for_app(app: &AppHandle) -> Result<ViewerBootstrap, String> {
    let state = app.state::<UiState>();
    let (meta, stream) = state
        .require_daemon()
        .await?
        .open_desktop()
        .await
        .map_err(err_str)?;
    launch_screen_viewer(app, &state, meta, stream, "desktop", "Phone Desktop").await
}

#[tauri::command]
pub(crate) async fn open_desktop_viewer(app: AppHandle) -> Result<ViewerBootstrap, String> {
    open_desktop_for_app(&app).await
}

#[tauri::command]
pub(crate) async fn attach_screen_viewer(
    app: AppHandle,
    state: State<'_, UiState>,
) -> Result<ViewerBootstrap, String> {
    let (meta, stream) = state
        .require_daemon()
        .await?
        .attach_screen()
        .await
        .map_err(err_str)?;
    launch_screen_viewer(&app, &state, meta, stream, "desktop", "Phone App").await
}

#[tauri::command]
pub(crate) async fn open_app_viewer(
    app: AppHandle,
    state: State<'_, UiState>,
    package: String,
) -> Result<ViewerBootstrap, String> {
    let saved_size = state
        .config
        .lock()
        .await
        .app_window_sizes
        .get(&package)
        .copied();
    let (w, h) = saved_size.map_or((None, None), |(w, h)| (Some(w), Some(h)));
    let (meta, stream) = state
        .require_daemon()
        .await?
        .open_app(&package, w, h, None)
        .await
        .map_err(err_str)?;
    let window_key = format!("app:{package}");
    launch_screen_viewer(&app, &state, meta, stream, &window_key, &package).await
}

#[tauri::command]
pub(crate) async fn open_camera_viewer(
    app: AppHandle,
    state: State<'_, UiState>,
    camera_id: u32,
    width: u32,
    height: u32,
    virtual_camera: bool,
    virtual_camera_name: String,
) -> Result<ViewerBootstrap, String> {
    let client = state.require_daemon().await?;
    let (meta, stream) = client
        .open_camera(camera_id, width, height)
        .await
        .map_err(err_str)?;
    let hint: &'static str = if meta.hint == stream_hints::CAMERA_HEVC {
        stream_hints::CAMERA_HEVC
    } else {
        stream_hints::CAMERA_H264
    };
    let virtual_camera = virtual_camera.then_some(virtual_camera_name);
    let hw_decode = state.config.lock().await.hw_decode_enabled;
    let player = MediaPlayer::play_fd(
        stream,
        hint,
        PlaybackOptions {
            audio: false,
            audio_device: "auto".into(),
            virtual_camera,
            hw_decode,
        },
    );
    let (w, h) = (meta.width, meta.height);
    let bootstrap = state.video.register_camera(meta, player).await;
    viewer::launch_viewer_window(
        &app,
        state.video.clone(),
        bootstrap,
        "camera",
        "Phone Camera",
        w,
        h,
    )
    .await
}

#[tauri::command]
pub(crate) async fn get_viewer_bootstrap(
    state: State<'_, UiState>,
    stream_id: String,
) -> Result<ViewerBootstrap, String> {
    state
        .video
        .get_bootstrap(&stream_id)
        .await
        .ok_or_else(|| "screen stream closed".into())
}

#[tauri::command]
pub(crate) async fn send_screen_mouse(
    state: State<'_, UiState>,
    stream_id: String,
    action: u32,
    button_state: u32,
    x: i32,
    y: i32,
    scroll: i32,
) -> Result<(), String> {
    let client = state.require_daemon().await?;
    client
        .send_screen_input(
            &stream_id,
            &ScreenInputDto::Mouse {
                action,
                state: button_state,
                x,
                y,
                scroll,
            },
        )
        .await
        .map_err(err_str)
}

#[derive(serde::Deserialize)]
pub(crate) struct ScreenKeyInput {
    pub stream_id: String,
    pub code: String,
    pub down: bool,
    pub shift: bool,
    pub ctrl: bool,
    pub alt: bool,
    pub meta: bool,
}

#[tauri::command]
pub(crate) async fn send_screen_key(
    state: State<'_, UiState>,
    input: ScreenKeyInput,
) -> Result<(), String> {
    let Some(android_code) = keymap::dom_code_to_android_key(&input.code) else {
        return Ok(());
    };
    let meta_flags = keymap::android_meta(input.shift, input.ctrl, input.alt, input.meta);
    let client = state.require_daemon().await?;
    client
        .send_screen_input(
            &input.stream_id,
            &ScreenInputDto::Key {
                code: android_code,
                meta: meta_flags,
                down: input.down,
            },
        )
        .await
        .map_err(err_str)
}

#[tauri::command]
pub(crate) async fn send_screen_text(
    state: State<'_, UiState>,
    stream_id: String,
    text: String,
) -> Result<(), String> {
    if text.is_empty() {
        return Ok(());
    }
    let client = state.require_daemon().await?;
    client
        .send_screen_input(&stream_id, &ScreenInputDto::Text { text })
        .await
        .map_err(err_str)
}

#[tauri::command]
pub(crate) async fn send_screen_nav(
    state: State<'_, UiState>,
    stream_id: String,
    action: String,
) -> Result<(), String> {
    let dto = match action.as_str() {
        "back" => ScreenInputDto::Back,
        "home" => ScreenInputDto::Home,
        "recents" => ScreenInputDto::Recents,
        _ => return Err("unknown navigation action".into()),
    };
    state
        .require_daemon()
        .await?
        .send_screen_input(&stream_id, &dto)
        .await
        .map_err(err_str)
}

#[tauri::command]
pub(crate) async fn set_screen_audio_active(
    state: State<'_, UiState>,
    stream_id: String,
    active: bool,
) -> Result<(), String> {
    state
        .require_daemon()
        .await?
        .send_screen_input(&stream_id, &ScreenInputDto::AudioActive { active })
        .await
        .map_err(err_str)
}

/// Adjust software playback gain locally (`0..=10000`, `0` = muted); never syncs to phone.
#[tauri::command]
pub(crate) async fn set_viewer_volume(
    state: State<'_, UiState>,
    stream_id: String,
    basis_points: u32,
) -> Result<u32, String> {
    let clamped = state.video.set_volume(&stream_id, basis_points).await;
    if clamped > 0 {
        let mut cfg = state.config.lock().await;
        if cfg.viewer_volume_bp != clamped {
            cfg.viewer_volume_bp = clamped;
            let _ = config::save_config(&cfg);
        }
    }
    Ok(clamped)
}

/// Resize a standalone app virtual display without changing phone-native DPI.
#[tauri::command]
pub(crate) async fn resize_app_screen(
    app: AppHandle,
    state: State<'_, UiState>,
    stream_id: String,
    package: String,
    width: u32,
    height: u32,
) -> Result<(), String> {
    let (w, h) = normalize_app_size(width, height);
    state
        .require_daemon()
        .await?
        .resize_app_screen(&stream_id, w, h)
        .await
        .map_err(err_str)?;
    if !package.is_empty() {
        let updated = {
            let mut cfg = state.config.lock().await;
            if cfg.app_window_sizes.get(&package) != Some(&(w, h)) {
                cfg.app_window_sizes.insert(package, (w, h));
                let _ = config::save_config(&cfg);
                Some(cfg.clone())
            } else {
                None
            }
        };
        if let Some(cfg) = updated {
            let _ = app.emit(events::CONFIG_UPDATED, &cfg);
        }
    }
    Ok(())
}

/// Adjust viewer window logical size smoothly to match actual video aspect ratio.
#[tauri::command]
pub(crate) async fn fit_viewer_aspect(
    app: AppHandle,
    stream_id: String,
    width: u32,
    height: u32,
    anchor: Option<String>,
) -> Result<(), String> {
    viewer::fit_window_aspect(&app, &stream_id, width, height, anchor.as_deref());
    Ok(())
}

#[tauri::command]
pub(crate) async fn drop_files_to_screen(
    state: State<'_, UiState>,
    stream_id: String,
    paths: Vec<String>,
    x: i32,
    y: i32,
) -> Result<(), String> {
    state
        .require_daemon()
        .await?
        .drop_files_to_screen(&stream_id, paths, x, y)
        .await
        .map_err(err_str)
}

#[tauri::command]
pub(crate) async fn close_viewer(
    state: State<'_, UiState>,
    stream_id: String,
) -> Result<(), String> {
    state.video.close_stream(&stream_id).await;
    Ok(())
}
