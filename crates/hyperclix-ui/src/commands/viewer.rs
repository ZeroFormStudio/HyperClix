//! Screen and camera viewer lifecycle, input forwarding, audio, and window sizing commands.

use super::{UiState, err_str, normalize_app_size};
use crate::{
    keymap,
    video_server::{ViewerBootstrap, ViewerMeta},
    viewer,
};
use hyperclix_ipc::{ScreenInputDto, ScreenStreamMeta, stream_hints};
use hyperclix_media::{MediaPlayer, PlaybackOptions};
use tauri::{AppHandle, Manager, State};

fn prefer_pulse_audio() -> bool {
    #[cfg(feature = "flatpak")]
    {
        hyperclix_ipc::flatpak::is_sandboxed()
    }
    #[cfg(not(feature = "flatpak"))]
    {
        false
    }
}

fn format_viewer_title(primary: &str, device_name: &str) -> String {
    let dev = device_name.trim();
    if dev.is_empty() || primary.eq_ignore_ascii_case(dev) {
        primary.to_owned()
    } else {
        format!("{primary} · {dev}")
    }
}

fn format_virtual_camera_name(base: &str, device_name: &str) -> String {
    let base = match base.trim() {
        "" => hyperclix_media::DEFAULT_VIRTUAL_CAMERA_NAME,
        other => other,
    };
    let dev = device_name.trim();
    if dev.is_empty() {
        base.to_owned()
    } else {
        format!("{base} ({dev})")
    }
}

async fn launch_screen_viewer(
    app: &AppHandle,
    state: &UiState,
    meta: ScreenStreamMeta,
    stream: std::os::unix::net::UnixStream,
    window_key: &str,
    fallback_title: &str,
    activation_token: Option<&str>,
) -> Result<ViewerBootstrap, String> {
    let cfg = state.config.lock().await.clone();
    let player = MediaPlayer::play_fd(
        stream,
        stream_hints::DESKTOP_TS,
        PlaybackOptions {
            audio: cfg.audio_enabled,
            audio_device: cfg.audio_device,
            prefer_pulse: prefer_pulse_audio(),
            virtual_camera: None,
            hw_decode: cfg.hw_decode_enabled,
        },
    );
    let primary = if meta.app_name.is_empty() {
        fallback_title
    } else {
        meta.app_name.as_str()
    };
    let title = format_viewer_title(primary, &meta.device_name);
    let video_size =
        viewer::preferred_screen_dims(meta.width, meta.height, meta.real_width, meta.real_height);
    let bootstrap = state.video.register(ViewerMeta::Screen(meta), player).await;
    viewer::launch_viewer_window(
        app,
        state.video.clone(),
        bootstrap,
        window_key,
        &title,
        video_size,
        activation_token,
    )
    .await
}

pub(crate) async fn open_desktop(
    app: &AppHandle,
    device_id: &str,
    activation_token: Option<&str>,
) -> Result<ViewerBootstrap, String> {
    let state = app.state::<UiState>();
    let (meta, stream) = state
        .require_daemon()
        .await?
        .open_desktop(device_id)
        .await
        .map_err(err_str)?;
    let window_key = format!("{}:desktop", meta.device_id);
    launch_screen_viewer(
        app,
        &state,
        meta,
        stream,
        &window_key,
        "Screen",
        activation_token,
    )
    .await
}

#[tauri::command]
pub(crate) async fn open_desktop_viewer(
    app: AppHandle,
    device_id: String,
) -> Result<ViewerBootstrap, String> {
    open_desktop(&app, &device_id, None).await
}

#[tauri::command]
pub(crate) async fn attach_screen_viewer(
    app: AppHandle,
    state: State<'_, UiState>,
    device_id: String,
) -> Result<ViewerBootstrap, String> {
    let (meta, stream) = state
        .require_daemon()
        .await?
        .attach_screen(&device_id)
        .await
        .map_err(err_str)?;
    let window_key = format!("{}:desktop", meta.device_id);
    launch_screen_viewer(&app, &state, meta, stream, &window_key, "App", None).await
}

#[tauri::command]
pub(crate) async fn open_app_viewer(
    app: AppHandle,
    state: State<'_, UiState>,
    device_id: String,
    package: String,
) -> Result<ViewerBootstrap, String> {
    let scoped_key = format!("{device_id}:{package}");
    let saved_size = {
        let cfg = state.config.lock().await;
        cfg.app_window_sizes
            .get(&scoped_key)
            .or_else(|| cfg.app_window_sizes.get(&package))
            .copied()
    };
    let (w, h) = saved_size.map_or((None, None), |(w, h)| (Some(w), Some(h)));
    let (meta, stream) = state
        .require_daemon()
        .await?
        .open_app(&device_id, &package, w, h, None)
        .await
        .map_err(err_str)?;
    let window_key = format!("{}:app:{package}", meta.device_id);
    launch_screen_viewer(&app, &state, meta, stream, &window_key, &package, None).await
}

#[tauri::command]
pub(crate) async fn open_camera_viewer(
    app: AppHandle,
    device_id: String,
    camera_id: u32,
    width: u32,
    height: u32,
    virtual_camera: bool,
    virtual_camera_name: String,
) -> Result<ViewerBootstrap, String> {
    let state = app.state::<UiState>();
    let client = state.require_daemon().await?;
    let (meta, stream) = client
        .open_camera(&device_id, camera_id, width, height)
        .await
        .map_err(err_str)?;
    let hint: &'static str = if meta.hint == stream_hints::CAMERA_HEVC {
        stream_hints::CAMERA_HEVC
    } else {
        stream_hints::CAMERA_H264
    };
    let virtual_camera =
        virtual_camera.then(|| format_virtual_camera_name(&virtual_camera_name, &meta.device_name));
    let hw_decode = state.config.lock().await.hw_decode_enabled;
    let player = MediaPlayer::play_fd(
        stream,
        hint,
        PlaybackOptions {
            audio: false,
            audio_device: "auto".into(),
            prefer_pulse: false,
            virtual_camera,
            hw_decode,
        },
    );
    let video_size = (meta.width, meta.height);
    let window_key = format!("{}:camera", meta.device_id);
    let title = format_viewer_title("Camera", &meta.device_name);
    let bootstrap = state.video.register(ViewerMeta::Camera(meta), player).await;
    viewer::launch_viewer_window(
        &app,
        state.video.clone(),
        bootstrap,
        &window_key,
        &title,
        video_size,
        None,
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
    app: AppHandle,
    state: State<'_, UiState>,
    stream_id: String,
    basis_points: u32,
) -> Result<u32, String> {
    let clamped = state.video.set_volume(&stream_id, basis_points).await;
    if clamped > 0 {
        let _ = state
            .update_config(&app, |cfg| {
                if cfg.viewer_volume_bp == clamped {
                    return false;
                }
                cfg.viewer_volume_bp = clamped;
                true
            })
            .await;
    }
    Ok(clamped)
}

/// Resize a standalone app virtual display without changing phone-native DPI.
#[tauri::command]
pub(crate) async fn resize_app_screen(
    app: AppHandle,
    state: State<'_, UiState>,
    stream_id: String,
    device_id: String,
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
        let key = if device_id.trim().is_empty() {
            package
        } else {
            format!("{}:{package}", device_id.trim())
        };
        let _ = state
            .update_config(&app, |cfg| {
                if cfg.app_window_sizes.get(&key) == Some(&(w, h)) {
                    return false;
                }
                cfg.app_window_sizes.insert(key, (w, h));
                true
            })
            .await;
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
