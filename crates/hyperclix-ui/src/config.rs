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
pub(crate) struct LastDeviceConfig {
    pub name: String,
    pub ble_address: Option<String>,
    pub lan_ip: Option<String>,
    pub lan_port: Option<u16>,
    pub account_id: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(default)]
pub(crate) struct AppConfig {
    pub eula_accepted: bool,
    pub onboarding_completed: bool,
    /// `"system"` | `"dark"` | `"light"`
    #[cfg_attr(feature = "ts-export", ts(type = "'system' | 'dark' | 'light'"))]
    pub theme: String,
    /// Blur the translucent shell behind the sidebar and window chrome (Wayland).
    pub background_blur: bool,
    #[serde(flatten)]
    pub daemon: DaemonSettings,
    pub device_name: String,
    pub preferred_wifi_iface: String,
    pub preferred_lan_ip: String,
    pub auto_enable_clipboard: bool,
    pub auto_enable_relay: bool,
    pub auto_open_phone_mirror: bool,
    pub audio_enabled: bool,
    pub audio_device: String,
    pub hw_decode_enabled: bool,
    pub virtual_camera_enabled: bool,
    pub virtual_camera_name: String,
    /// When `false` (default), right-click sends native mouse right button.
    /// When `true`, right-click sends Android Back navigation.
    pub viewer_right_click_back: bool,
    /// Preferred non-zero viewer playback gain (`1000..=10000`) restored on unmute (new windows always start muted at 0).
    pub viewer_volume_bp: u32,
    /// Last successfully connected phone for one-click reconnect (cleared automatically if reconnect fails).
    pub last_device: Option<LastDeviceConfig>,
    /// Last user-resized canvas dimensions per Android package (`package -> (width, height)`).
    #[cfg_attr(feature = "ts-export", ts(type = "Record<string, [number, number]>"))]
    pub app_window_sizes: BTreeMap<String, (u32, u32)>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            eula_accepted: false,
            onboarding_completed: false,
            theme: "system".into(),
            background_blur: false,
            daemon: DaemonSettings::default(),
            device_name: default_hostname(),
            preferred_wifi_iface: String::new(),
            preferred_lan_ip: String::new(),
            auto_enable_clipboard: true,
            auto_enable_relay: true,
            auto_open_phone_mirror: true,
            audio_enabled: true,
            audio_device: "auto".into(),
            hw_decode_enabled: true,
            virtual_camera_enabled: false,
            virtual_camera_name: hyperclix_media::DEFAULT_VIRTUAL_CAMERA_NAME.into(),
            viewer_right_click_back: false,
            viewer_volume_bp: 5000,
            last_device: None,
            app_window_sizes: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub(crate) fn daemon_settings(&self) -> DaemonSettings {
        DaemonSettings {
            received_dir: self.daemon.received_dir.trim().to_owned(),
            language: self.daemon.language.trim().to_owned(),
            ..self.daemon
        }
    }
}

fn default_hostname() -> String {
    if let Ok(name) = fs::read_to_string("/etc/hostname") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    "Linux PC".into()
}

pub(crate) fn load_config() -> AppConfig {
    load_config_from(&paths::config_path())
}

pub(crate) fn save_config(cfg: &AppConfig) -> Result<()> {
    save_config_to(&paths::config_path(), cfg)
}

fn load_config_from(path: &Path) -> AppConfig {
    let Ok(raw) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn save_config_to(path: &Path, cfg: &AppConfig) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", uuid::Uuid::new_v4()));
    let json = serde_json::to_string_pretty(cfg)?;
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .with_context(|| format!("failed to write temporary config file {}", tmp.display()))?;
    file.write_all(json.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path)
        .with_context(|| format!("failed to save config file {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_round_trip_persists_fields() {
        let dir = std::env::temp_dir().join(format!("hyperclix-cfg-{}", uuid::Uuid::new_v4()));
        let path = dir.join("config.json");
        let mut cfg = AppConfig {
            eula_accepted: true,
            onboarding_completed: true,
            theme: "dark".into(),
            device_name: "Linux Workstation".into(),
            hw_decode_enabled: false,
            viewer_right_click_back: true,
            viewer_volume_bp: 7000,
            last_device: Some(LastDeviceConfig {
                name: "Xiaomi 14".into(),
                ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
                lan_ip: Some("192.168.1.20".into()),
                lan_port: Some(34886),
                account_id: "pc-123".into(),
            }),
            ..Default::default()
        };
        cfg.app_window_sizes
            .insert("com.tencent.mm".into(), (540, 960));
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
            "notify_on_receive": false
        }"#;
        let cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.theme, "dark");
        assert_eq!(cfg.daemon.language, "  zh-CN  ");
        assert_eq!(cfg.daemon.received_dir, "  ~/Downloads/Phone  ");
        assert!(!cfg.daemon.received_flat);
        assert!(!cfg.daemon.notify_on_receive);
        assert_eq!(
            cfg.daemon_settings(),
            DaemonSettings {
                received_dir: "~/Downloads/Phone".into(),
                received_flat: false,
                notify_on_receive: false,
                language: "zh-CN".into(),
            }
        );

        let partial: AppConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(partial.daemon, DaemonSettings::default());

        let serialized: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert!(serialized.get("daemon").is_none());
        assert_eq!(serialized["language"], "  zh-CN  ");
        assert_eq!(serialized["received_flat"], false);
        assert_eq!(serialized["notify_on_receive"], false);
    }
}
