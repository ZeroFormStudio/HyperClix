//! Typed Tauri 2 commands bridging the React frontend to `hyperclixd` and `VideoServer`.

mod config;
mod connection;
mod features;
mod viewer;

pub(crate) use config::*;
pub(crate) use connection::*;
pub(crate) use features::*;
pub(crate) use viewer::*;

use crate::{
    config::{self as app_config, AppConfig},
    daemon, events,
    video_server::VideoServer,
};
use hyperclix_ipc::{DaemonClient, EnvCheckDto};
use serde::Serialize;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use tauri::{AppHandle, Emitter};
use tokio::sync::Mutex;

pub(crate) struct UiState {
    pub app: AppHandle,
    pub daemon: Arc<Mutex<Option<DaemonClient>>>,
    pub daemon_init: Mutex<()>,
    pub forwarder_started: AtomicBool,
    pub video: Arc<VideoServer>,
    pub config: Mutex<AppConfig>,
}

impl UiState {
    /// Fast-path cached D-Bus client (zero round-trip on hot input paths); serializes initial
    /// daemon startup and guarantees the D-Bus signal forwarder is spawned once.
    pub(crate) async fn require_daemon(&self) -> Result<DaemonClient, String> {
        if let Some(client) = self.daemon.lock().await.clone() {
            return Ok(client);
        }
        let _init = self.daemon_init.lock().await;
        if let Some(client) = self.daemon.lock().await.clone() {
            return Ok(client);
        }
        let client = daemon::ensure_daemon().await.map_err(err_str)?;
        *self.daemon.lock().await = Some(client.clone());
        if !self.forwarder_started.swap(true, Ordering::AcqRel) {
            daemon::spawn_signal_forwarder(
                self.app.clone(),
                client.clone(),
                self.daemon.clone(),
                self.video.clone(),
            );
        }
        Ok(client)
    }

    /// Mutate `AppConfig` under lock; if `mutate` returns `true`, persist to disk and emit `CONFIG_UPDATED`.
    pub(crate) async fn update_config<F>(
        &self,
        app: &AppHandle,
        mutate: F,
    ) -> Result<Option<AppConfig>, String>
    where
        F: FnOnce(&mut AppConfig) -> bool,
    {
        let updated = {
            let mut cfg = self.config.lock().await;
            if !mutate(&mut cfg) {
                return Ok(None);
            }
            app_config::save_config(&cfg).map_err(err_str)?;
            cfg.clone()
        };
        let _ = app.emit(events::CONFIG_UPDATED, &updated);
        Ok(Some(updated))
    }
}

fn err_str(err: impl std::fmt::Display) -> String {
    format!("{err:#}")
}

macro_rules! daemon_cmd {
    (
        $($fn_name:ident ( $($arg:ident : $ty:ty),* $(,)? ) -> $ret:ty => $method:ident ( $($call_arg:expr),* $(,)? ) ;)*
    ) => {
        $(
            #[tauri::command]
            pub(crate) async fn $fn_name(
                state: tauri::State<'_, super::UiState>,
                $($arg: $ty),*
            ) -> Result<$ret, String> {
                state
                    .require_daemon()
                    .await?
                    .$method($($call_arg),*)
                    .await
                    .map_err(super::err_str)
            }
        )*
    };
}
use daemon_cmd;

const MIN_APP_SIDE: u32 = 320;
const MAX_APP_SIDE: u32 = 4096;

fn normalize_app_size(width: u32, height: u32) -> (u32, u32) {
    let w = (width.clamp(MIN_APP_SIDE, MAX_APP_SIDE) / 2) * 2;
    let h = (height.clamp(MIN_APP_SIDE, MAX_APP_SIDE) / 2) * 2;
    (w, h)
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct FullEnvCheck {
    pub daemon: EnvCheckDto,
    pub vaapi_ok: bool,
    pub vaapi_detail: String,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct QrLoginUiInfo {
    pub image_data_url: String,
    #[cfg_attr(feature = "ts-export", ts(type = "number"))]
    pub expires_in_secs: u64,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct PhoneAppUiDto {
    pub package: String,
    pub name: String,
    pub icon_data_url: Option<String>,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct AppVersionInfo {
    pub ui_version: String,
    pub daemon_version: Option<String>,
    pub version_mismatch: bool,
}

#[derive(Serialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
pub(crate) struct UpdateCheckResult {
    pub current_version: String,
    pub latest_version: Option<String>,
    pub has_update: bool,
    pub release_url: String,
    pub notes: String,
}

#[cfg(all(test, feature = "ts-export"))]
mod ts_export_tests {
    use super::*;
    use crate::{
        config::AppConfig,
        daemon::{LoginFinishedPayload, ScreenConfigEventPayload},
        systemd::AutostartStatus,
        video_server::ViewerBootstrap,
    };
    use hyperclix_ipc::{
        AccountSummary, ActiveCallDto, BleDeviceDto, CallStateSignalDto, ClipboardContentDto,
        ClipboardHistoryEntry, ConnectDeviceRequest, DaemonErrorDto, DeviceEndpointDto,
        InterfaceDto, LogEntryDto, RelayEventDto, RelayOpenResult, RelaySignalDto, RelayStateDto,
        SavedDeviceConfig, SessionSummary, TransferEventDto, TransferSignalDto,
    };
    use std::{collections::BTreeSet, path::Path};
    use ts_rs::TS;

    #[test]
    fn export_ts_bindings() {
        let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../ui/src/lib/generated");
        std::fs::create_dir_all(&out_dir).unwrap();
        for entry in std::fs::read_dir(&out_dir).unwrap().flatten() {
            if entry.path().extension().and_then(|e| e.to_str()) == Some("ts") {
                let _ = std::fs::remove_file(entry.path());
            }
        }

        let cfg = ts_rs::Config::new().with_out_dir(&out_dir);
        AppConfig::export_all(&cfg).unwrap();
        AutostartStatus::export_all(&cfg).unwrap();
        FullEnvCheck::export_all(&cfg).unwrap();
        QrLoginUiInfo::export_all(&cfg).unwrap();
        PhoneAppUiDto::export_all(&cfg).unwrap();
        AppVersionInfo::export_all(&cfg).unwrap();
        UpdateCheckResult::export_all(&cfg).unwrap();
        ViewerBootstrap::export_all(&cfg).unwrap();
        LoginFinishedPayload::export_all(&cfg).unwrap();
        ScreenConfigEventPayload::export_all(&cfg).unwrap();
        AccountSummary::export_all(&cfg).unwrap();
        ConnectDeviceRequest::export_all(&cfg).unwrap();
        ActiveCallDto::export_all(&cfg).unwrap();
        CallStateSignalDto::export_all(&cfg).unwrap();
        DaemonErrorDto::export_all(&cfg).unwrap();
        SavedDeviceConfig::export_all(&cfg).unwrap();
        SessionSummary::export_all(&cfg).unwrap();
        InterfaceDto::export_all(&cfg).unwrap();
        DeviceEndpointDto::export_all(&cfg).unwrap();
        BleDeviceDto::export_all(&cfg).unwrap();
        ClipboardContentDto::export_all(&cfg).unwrap();
        ClipboardHistoryEntry::export_all(&cfg).unwrap();
        RelayStateDto::export_all(&cfg).unwrap();
        RelayEventDto::export_all(&cfg).unwrap();
        RelaySignalDto::export_all(&cfg).unwrap();
        RelayOpenResult::export_all(&cfg).unwrap();
        TransferEventDto::export_all(&cfg).unwrap();
        TransferSignalDto::export_all(&cfg).unwrap();
        LogEntryDto::export_all(&cfg).unwrap();

        let mut stems = BTreeSet::new();
        for entry in std::fs::read_dir(&out_dir).unwrap().flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("ts")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
                && stem != "index"
            {
                stems.insert(stem.to_owned());
            }
        }

        let mut index = String::from(
            "// Auto-generated by `cargo test -p hyperclix-ui --features ts-export export_ts_bindings`.\n// Do not edit manually.\n\n",
        );
        for stem in stems {
            index.push_str(&format!("export type {{ {stem} }} from './{stem}';\n"));
        }
        std::fs::write(out_dir.join("index.ts"), index).unwrap();
    }
}
