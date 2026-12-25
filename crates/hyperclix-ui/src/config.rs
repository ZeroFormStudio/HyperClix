//! Persistent user configuration stored at `~/.config/hyperclix/config.json`.
use anyhow::{Context, Result};
use hyperclix_ipc::{DaemonSettings, paths};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    os::unix::fs::OpenOptionsExt,
    path::Path,
};

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(default)]
pub(crate) struct AppConfig {
    pub eula_accepted: bool,
    pub onboarding_completed: bool,
    /// `"system"` | `"dark"` | `"light"`
    #[cfg_attr(feature = "ts-export", ts(type = "'system' | 'dark' | 'light'"))]
    pub theme: String,
    /// Use pure black surfaces in dark mode (AMOLED-friendly).
    pub amoled_dark: bool,
    /// Blur the translucent shell behind the sidebar and window chrome (Wayland).
    pub background_blur: bool,
    #[serde(flatten)]
    pub daemon: DaemonSettings,
    pub auto_open_phone_mirror: bool,
    pub audio_enabled: bool,
    pub audio_device: String,
    pub hw_decode_enabled: bool,
    pub virtual_camera_enabled: bool,
    pub virtual_camera_name: String,
    /// When `false` (default), right-click sends native mouse right button.
    /// When `true`, right-click sends Android Back navigation.
    pub viewer_right_click_back: bool,
    /// Automatically remember and restore viewer window screen positions (X11 / XWayland).
    pub remember_viewer_position: bool,
    /// Declare viewer windows as floating via Wayland `transient_for` by default.
    pub floating_viewer_window: bool,
    /// Preferred non-zero viewer playback gain (`1000..=10000`) restored on unmute (new windows always start muted at 0).
    pub viewer_volume_bp: u32,
    /// Last user-resized canvas dimensions keyed by `"<device_id>:<package>"` (with legacy `"<package>"` fallback).
    #[cfg_attr(feature = "ts-export", ts(type = "Record<string, [number, number]>"))]
    pub app_window_sizes: BTreeMap<String, (u32, u32)>,
    /// Last viewer window logical positions keyed by `"<device_id>:desktop"`, `"<device_id>:camera"`, or `"<device_id>:app:<pkg>"`.
    #[cfg_attr(feature = "ts-export", ts(type = "Record<string, [number, number]>"))]
    pub viewer_window_positions: BTreeMap<String, (i32, i32)>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            eula_accepted: false,
            onboarding_completed: false,
            theme: "system".into(),
            amoled_dark: false,
            background_blur: false,
            daemon: DaemonSettings::default(),
            auto_open_phone_mirror: true,
            audio_enabled: true,
            audio_device: "auto".into(),
            hw_decode_enabled: true,
            virtual_camera_enabled: false,
            virtual_camera_name: hyperclix_media::DEFAULT_VIRTUAL_CAMERA_NAME.into(),
            viewer_right_click_back: false,
            remember_viewer_position: true,
            floating_viewer_window: true,
            viewer_volume_bp: 5000,
            app_window_sizes: BTreeMap::new(),
            viewer_window_positions: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub(crate) fn daemon_settings(&self) -> DaemonSettings {
        self.daemon.normalized()
    }
}

pub(crate) fn load_config() -> AppConfig {
    load_config_from(&paths::config_path())
}

pub(crate) fn save_config(cfg: &AppConfig) -> Result<()> {
    save_config_to(&paths::config_path(), cfg)
}

fn load_config_from(path: &Path) -> AppConfig {
    let raw = match fs::read_to_string(path) {
        Ok(raw) => raw,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return AppConfig::default(),
        Err(err) => {
            tracing::warn!(
                "[ui] failed to read config {}: {err}; using defaults",
                path.display()
            );
            return AppConfig::default();
        }
    };
    match serde_json::from_str::<AppConfig>(&raw) {
        Ok(mut cfg) => {
            let mut migrated = migrate_preferred_lan_iface(&mut cfg);
            if cfg.daemon.legacy_last_device.is_some() {
                cfg.daemon = cfg.daemon.normalized();
                migrated = true;
            }
            if migrated && let Err(err) = save_config_to(path, &cfg) {
                tracing::debug!("[ui] silent config migration save skipped: {err:#}");
            }
            cfg
        }
        Err(err) => {
            tracing::warn!(
                "[ui] failed to parse config {}: {err}; using defaults",
                path.display()
            );
            AppConfig::default()
        }
    }
}

fn save_config_to(path: &Path, cfg: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(cfg)?;
    let write_res: Result<()> = (|| {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .with_context(|| format!("failed to write temporary config file {}", tmp.display()))?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        fs::rename(&tmp, path)
            .with_context(|| format!("failed to save config file {}", path.display()))?;
        Ok(())
    })();
    if write_res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_res
}

/// Silently upgrade legacy IP-only `preferred_lan_ip` configs to persist the interface name.
fn migrate_preferred_lan_iface(cfg: &mut AppConfig) -> bool {
    if !cfg.daemon.preferred_lan_iface.trim().is_empty() {
        return false;
    }
    let Ok(ip) = cfg
        .daemon
        .preferred_lan_ip
        .trim()
        .parse::<std::net::Ipv4Addr>()
    else {
        return false;
    };
    let Some(iface) = hyperclix_media::net::iface_for_ip(ip) else {
        return false;
    };
    cfg.daemon.preferred_lan_iface = iface;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use hyperclix_ipc::SavedDeviceConfig;

    #[test]
    fn config_round_trip_persists_fields() {
        let dir = std::env::temp_dir().join(format!("hyperclix-cfg-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        let mut cfg = AppConfig {
            eula_accepted: true,
            onboarding_completed: true,
            theme: "dark".into(),
            amoled_dark: true,
            daemon: DaemonSettings {
                device_name: "Linux Workstation".into(),
                auto_connect_on_startup: true,
                known_devices: vec![SavedDeviceConfig {
                    device_id: "dev12345".into(),
                    name: "Xiaomi 14".into(),
                    device_type: 1,
                    ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
                    lan_ip: Some("192.168.1.20".into()),
                    lan_port: Some(34886),
                    account_id: "pc-123".into(),
                    auto_connect: true,
                    last_connected_ms: 1_700_000_000_000,
                }],
                ..Default::default()
            },
            hw_decode_enabled: false,
            viewer_right_click_back: true,
            remember_viewer_position: false,
            floating_viewer_window: false,
            viewer_volume_bp: 7000,
            ..Default::default()
        };
        cfg.app_window_sizes
            .insert("dev12345:com.tencent.mm".into(), (540, 960));
        cfg.viewer_window_positions
            .insert("dev12345:desktop".into(), (180, 120));
        save_config_to(&path, &cfg).unwrap();
        let loaded = load_config_from(&path);
        assert_eq!(loaded, cfg);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn flattened_daemon_settings_stays_compatible_with_legacy_flat_json() {
        let legacy = r#"{
            "theme": "dark",
            "language": "  zh-CN  ",
            "received_dir": "  ~/Downloads/Phone  ",
            "received_flat": false,
            "notify_on_receive": false,
            "device_name": "  My Desktop  ",
            "auto_enable_clipboard": false,
            "auto_enable_relay": true,
            "auto_connect_on_boot": true
        }"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.theme, "dark");
        assert_eq!(cfg.daemon.language, "  zh-CN  ");
        assert_eq!(cfg.daemon.received_dir, "  ~/Downloads/Phone  ");
        assert!(!cfg.daemon.received_flat);
        assert!(!cfg.daemon.notify_on_receive);
        assert!(!cfg.daemon.auto_enable_clipboard);
        assert!(cfg.daemon.auto_enable_relay);
        assert!(cfg.daemon.auto_connect_on_startup);
        assert_eq!(
            cfg.daemon_settings(),
            DaemonSettings {
                received_dir: "~/Downloads/Phone".into(),
                received_flat: false,
                notify_on_receive: false,
                language: "zh-CN".into(),
                device_name: "My Desktop".into(),
                preferred_wifi_iface: String::new(),
                preferred_lan_iface: String::new(),
                preferred_lan_ip: String::new(),
                auto_enable_clipboard: false,
                auto_enable_relay: true,
                auto_enable_calling: true,
                auto_connect_on_startup: true,
                known_devices: Vec::new(),
                legacy_last_device: None,
            }
        );

        let partial: AppConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(partial.daemon, DaemonSettings::default());

        let serialized: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert!(serialized.get("daemon").is_none());
        assert_eq!(serialized["language"], "  zh-CN  ");
        assert_eq!(serialized["received_flat"], false);
        assert_eq!(serialized["notify_on_receive"], false);
        assert_eq!(serialized["auto_connect_on_startup"], true);
    }

    #[test]
    fn legacy_preferred_lan_ip_silently_migrates_to_iface_name() {
        let dir = std::env::temp_dir().join(format!("hyperclix-mig-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"preferred_lan_ip":"127.0.0.1"}"#).unwrap();

        let loaded = load_config_from(&path);
        assert!(!loaded.daemon.preferred_lan_iface.is_empty());
        assert_eq!(loaded.daemon.preferred_lan_ip, "127.0.0.1");

        let persisted: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            persisted["preferred_lan_iface"].as_str(),
            Some(loaded.daemon.preferred_lan_iface.as_str())
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
