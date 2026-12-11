//! Configuration, autostart, environment check, update check, and logging commands.

use super::{
    AppVersionInfo, FullEnvCheck, UiState, UpdateCheckResult, err_str, normalize_app_size,
};
use crate::{
    config::{self, AppConfig},
    logging,
    systemd::{self, AutostartStatus},
};
use hyperclix_ipc::{LogEntryDto, events};
use tauri::{AppHandle, Emitter, State};

const RELEASES_API_URL: &str = "https://api.github.com/repos/ZeroFormStudio/HyperClix/releases/latest";
const RELEASES_PAGE_URL: &str = "https://github.com/ZeroFormStudio/HyperClix/releases";

fn parse_semver(version: &str) -> Option<(u64, u64, u64)> {
    let clean = version.trim().trim_start_matches(['v', 'V']);
    let core = clean.split(['-', '+']).next()?;
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next().unwrap_or("0").parse().ok()?;
    let patch = parts.next().unwrap_or("0").parse().ok()?;
    Some((major, minor, patch))
}

fn is_newer_version(current: &str, latest: &str) -> bool {
    match (parse_semver(current), parse_semver(latest)) {
        (Some(cur), Some(lat)) => lat > cur,
        _ => false,
    }
}

#[tauri::command]
pub(crate) fn is_debug_mode() -> bool {
    std::env::var("HYPERCLIX_LOG").ok().is_some_and(|v| {
        let lower = v.to_ascii_lowercase();
        lower.contains("debug") || lower.contains("trace")
    })
}

#[tauri::command]
pub(crate) async fn take_pending_ui_action(    state: State<'_, UiState>,
) -> Result<Option<String>, String> {
    Ok(state.pending_ui_action.lock().await.take())
}

/// Trim a remembered address, treating blank strings as "unknown".
fn clean_address(value: Option<String>) -> Option<String> {
    value
        .map(|raw| raw.trim().to_owned())
        .filter(|raw| !raw.is_empty())
}

/// Remember a phone for one-click / startup reconnect (deduplicated in Rust so
/// the on-disk list cannot grow duplicates).
#[tauri::command]
pub(crate) async fn remember_device(
    app: AppHandle,
    state: State<'_, UiState>,
    name: String,
    ble_address: Option<String>,
    lan_ip: Option<String>,
    lan_port: Option<u16>,
    account_id: String,
) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.remember_device(config::LastDeviceConfig {
        name: name.trim().to_owned(),
        ble_address: clean_address(ble_address),
        lan_ip: clean_address(lan_ip),
        lan_port,
        account_id,
    });
    config::save_config(&cfg).map_err(err_str)?;
    let updated = cfg.clone();
    drop(cfg);
    let _ = app.emit(events::CONFIG_UPDATED, &updated);
    Ok(updated)
}

/// Drop one remembered phone.
#[tauri::command]
pub(crate) async fn forget_device(
    app: AppHandle,
    state: State<'_, UiState>,
    ble_address: Option<String>,
    lan_ip: Option<String>,
) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.forget_device(&config::LastDeviceConfig {
        name: String::new(),
        ble_address: clean_address(ble_address),
        lan_ip: clean_address(lan_ip),
        lan_port: None,
        account_id: String::new(),
    });
    config::save_config(&cfg).map_err(err_str)?;
    let updated = cfg.clone();
    drop(cfg);
    let _ = app.emit(events::CONFIG_UPDATED, &updated);
    Ok(updated)
}

/// Drop every remembered phone.
#[tauri::command]
pub(crate) async fn forget_devices(
    app: AppHandle,
    state: State<'_, UiState>,
) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.forget_all_devices();
    config::save_config(&cfg).map_err(err_str)?;
    let updated = cfg.clone();
    drop(cfg);
    let _ = app.emit(events::CONFIG_UPDATED, &updated);
    Ok(updated)
}

#[tauri::command]
pub(crate) async fn reset_app_window_sizes(
    app: AppHandle,
    state: State<'_, UiState>,
) -> Result<AppConfig, String> {
    let mut cfg = state.config.lock().await;
    cfg.app_window_sizes.clear();
    config::save_config(&cfg).map_err(err_str)?;
    let updated = cfg.clone();
    drop(cfg);
    let _ = app.emit(events::CONFIG_UPDATED, &updated);
    Ok(updated)
}

#[tauri::command]
pub(crate) async fn set_app_window_size(
    app: AppHandle,
    state: State<'_, UiState>,
    package: String,
    width: Option<u32>,
    height: Option<u32>,
) -> Result<AppConfig, String> {
    let pkg = package.trim().to_owned();
    if pkg.is_empty() {
        return Err("package name is empty".into());
    }
    let mut cfg = state.config.lock().await;
    match (width, height) {
        (Some(w), Some(h)) => {
            cfg.app_window_sizes.insert(pkg, normalize_app_size(w, h));
        }
        _ => {
            cfg.app_window_sizes.remove(&pkg);
        }
    }
    config::save_config(&cfg).map_err(err_str)?;
    let updated = cfg.clone();
    drop(cfg);
    let _ = app.emit(events::CONFIG_UPDATED, &updated);
    Ok(updated)
}

#[tauri::command]
pub(crate) async fn get_autostart_status() -> AutostartStatus {
    systemd::get_autostart_status().await
}

#[tauri::command]
pub(crate) async fn set_autostart_enabled(enabled: bool) -> Result<AutostartStatus, String> {
    systemd::set_autostart_enabled(enabled).await
}

#[tauri::command]
pub(crate) async fn app_version_info(state: State<'_, UiState>) -> Result<AppVersionInfo, String> {
    let ui_version = env!("CARGO_PKG_VERSION").to_owned();
    let daemon_version = match state.require_daemon().await {
        Ok(client) => client.daemon_version().await.ok(),
        Err(_) => None,
    };
    let version_mismatch = daemon_version.as_deref() != Some(ui_version.as_str());
    Ok(AppVersionInfo {
        ui_version,
        daemon_version,
        version_mismatch,
    })
}

#[tauri::command]
pub(crate) async fn restart_user_daemon(
    state: State<'_, UiState>,
) -> Result<AppVersionInfo, String> {
    if systemd::get_autostart_status().await.installed {
        systemd::restart_user_daemon().await?;
    } else if let Some(client) = state.daemon.lock().await.clone() {
        let _ = client.shutdown().await;
    }
    *state.daemon.lock().await = None;
    tokio::time::sleep(std::time::Duration::from_millis(600)).await;
    app_version_info(state).await
}

#[tauri::command]
pub(crate) async fn check_app_update() -> Result<UpdateCheckResult, String> {
    let current_version = env!("CARGO_PKG_VERSION").to_owned();
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(format!("HyperClix/{current_version}"))
        .build()
        .map_err(err_str)?;
    let resp = client
        .get(RELEASES_API_URL)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .map_err(err_str)?;
    if resp.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(UpdateCheckResult {
            current_version,
            latest_version: None,
            has_update: false,
            release_url: RELEASES_PAGE_URL.to_owned(),
            notes: String::new(),
        });
    }
    if !resp.status().is_success() {
        return Err(format!("HTTP {}", resp.status().as_u16()));
    }
    let body: serde_json::Value = resp.json().await.map_err(err_str)?;
    let tag = body["tag_name"].as_str().unwrap_or_default().trim();
    let latest_version = (!tag.is_empty()).then(|| tag.trim_start_matches(['v', 'V']).to_owned());
    let has_update = latest_version
        .as_deref()
        .is_some_and(|latest| is_newer_version(&current_version, latest));
    let release_url = body["html_url"]
        .as_str()
        .filter(|u| u.starts_with("https://"))
        .unwrap_or(RELEASES_PAGE_URL)
        .to_owned();
    let notes = body["body"]
        .as_str()
        .unwrap_or_default()
        .chars()
        .take(600)
        .collect();
    Ok(UpdateCheckResult {
        current_version,
        latest_version,
        has_update,
        release_url,
        notes,
    })
}

#[tauri::command]
pub(crate) async fn get_config(state: State<'_, UiState>) -> Result<AppConfig, String> {
    Ok(state.config.lock().await.clone())
}

#[tauri::command]
pub(crate) async fn save_config(
    app: AppHandle,
    state: State<'_, UiState>,
    mut cfg: AppConfig,
) -> Result<AppConfig, String> {
    cfg.daemon.received_dir = cfg.daemon.received_dir.trim().to_owned();
    cfg.daemon.language = cfg.daemon.language.trim().to_owned();
    let prev_settings = state.config.lock().await.daemon_settings();
    let next_settings = cfg.daemon_settings();

    if next_settings != prev_settings {
        if let Ok(client) = state.require_daemon().await {
            // Apply on the live daemon BEFORE persisting to disk so daemon-side env expansion
            // errors never leave dirty values in config.json or in-memory UiState.
            client
                .apply_settings(&next_settings)
                .await
                .map_err(err_str)?;
        } else if !cfg.daemon.received_dir.is_empty() {
            // Daemon offline fallback: validate the configured directory locally before saving.
            let dir = hyperclix_ipc::paths::expand_user_path(&cfg.daemon.received_dir)
                .map_err(err_str)?;
            tokio::fs::create_dir_all(&dir).await.map_err(err_str)?;
            if !tokio::fs::metadata(&dir).await.map_err(err_str)?.is_dir() {
                return Err("specified path is not a directory".into());
            }
        }
    }

    {
        let mut guard = state.config.lock().await;
        // Preserve app window dimensions recorded by viewer windows unless reset explicitly.
        if cfg.app_window_sizes.is_empty() && !guard.app_window_sizes.is_empty() {
            cfg.app_window_sizes = guard.app_window_sizes.clone();
        } else {
            for (k, v) in &guard.app_window_sizes {
                cfg.app_window_sizes.entry(k.clone()).or_insert(*v);
            }
        }
        cfg.eula_accepted = cfg.eula_accepted || guard.eula_accepted;
        cfg.viewer_volume_bp = if cfg.viewer_volume_bp == 0 {
            guard.viewer_volume_bp
        } else {
            cfg.viewer_volume_bp.clamp(1000, 10000)
        };
        config::save_config(&cfg).map_err(err_str)?;
        *guard = cfg.clone();
    }

    let _ = app.emit(events::CONFIG_UPDATED, &cfg);
    Ok(cfg)
}

#[tauri::command]
pub(crate) async fn check_environment(state: State<'_, UiState>) -> Result<FullEnvCheck, String> {
    let client = state.require_daemon().await?;
    let daemon = client.check_environment().await.map_err(err_str)?;
    let vaapi = tokio::task::spawn_blocking(hyperclix_media::probe_vaapi)
        .await
        .ok()
        .flatten();
    Ok(FullEnvCheck {
        daemon,
        vaapi_ok: vaapi.is_some(),
        vaapi_detail: vaapi.unwrap_or_default(),
    })
}

#[tauri::command]
pub(crate) async fn get_logs_dir() -> String {
    hyperclix_ipc::paths::logs_dir().display().to_string()
}

#[tauri::command]
pub(crate) async fn get_recent_logs(state: State<'_, UiState>) -> Result<Vec<LogEntryDto>, String> {
    let mut entries = logging::recent_entries();
    if let Ok(client) = state.require_daemon().await
        && let Ok(daemon_logs) = client.get_recent_logs().await
    {
        entries.extend(daemon_logs);
    }
    entries.sort_by_key(|e| e.ts_ms);
    Ok(entries)
}

#[tauri::command]
pub(crate) async fn get_log_level(state: State<'_, UiState>) -> Result<String, String> {
    if let Ok(client) = state.require_daemon().await
        && let Ok(level) = client.get_log_level().await
    {
        return Ok(level);
    }
    Ok(logging::current_level())
}

#[tauri::command]
pub(crate) async fn set_log_level(
    state: State<'_, UiState>,
    level: String,
) -> Result<String, String> {
    let applied = logging::set_level(&level)?;
    if let Ok(client) = state.require_daemon().await {
        client.set_log_level(&applied).await.map_err(err_str)?;
    }
    Ok(applied)
}

#[tauri::command]
pub(crate) async fn open_dir(path: String) -> Result<(), String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return Err("directory path is empty".into());
    }
    let _ = tokio::fs::create_dir_all(trimmed).await;
    tauri_plugin_opener::open_path(trimmed, None::<&str>).map_err(err_str)
}

#[tauri::command]
pub(crate) async fn set_background_blur(app: AppHandle, enabled: bool) -> Result<(), String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let app_handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(crate::blur::apply(&app_handle, enabled));
    })
    .map_err(err_str)?;
    let result = rx
        .await
        .map_err(|_| "background blur main-thread task was dropped".to_string())?;
    if let Err(err) = &result {
        tracing::warn!("[ui] background blur failed: {err}");
    }
    result
}

#[tauri::command]
pub(crate) async fn background_blur_supported(app: AppHandle) -> Result<bool, String> {
    let (tx, rx) = tokio::sync::oneshot::channel();
    let app_handle = app.clone();
    app.run_on_main_thread(move || {
        let _ = tx.send(crate::blur::supported(&app_handle));
    })
    .map_err(err_str)?;
    rx.await
        .map_err(|_| "background blur support task was dropped".to_string())
}

#[cfg(test)]
mod tests {
    use super::is_newer_version;

    #[test]
    fn compares_semver_versions_accurately() {
        assert!(is_newer_version("0.1.0", "0.2.0"));
        assert!(is_newer_version("0.1.0", "v0.1.1"));
        assert!(is_newer_version("0.9.9", "1.0.0"));
        assert!(!is_newer_version("0.2.0", "0.2.0"));
        assert!(!is_newer_version("0.2.0", "0.1.9"));
        assert!(!is_newer_version("0.1.0", "invalid"));
    }
}
