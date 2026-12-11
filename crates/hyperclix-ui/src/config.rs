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

impl LastDeviceConfig {
    /// True when both records describe the same phone: a shared Bluetooth
    /// address or a shared LAN address is enough.
    fn same_phone(&self, other: &Self) -> bool {
        let shared = |a: &Option<String>, b: &Option<String>| {
            matches!((a.as_deref(), b.as_deref()), (Some(x), Some(y)) if !x.is_empty() && x == y)
        };
        shared(&self.ble_address, &other.ble_address) || shared(&self.lan_ip, &other.lan_ip)
    }
}

/// Upper bound on remembered phones so the reconnect list (and the config file)
/// cannot grow without limit.
const MAX_REMEMBERED_DEVICES: usize = 8;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(default)]
pub(crate) struct AppConfig {
    pub eula_accepted: bool,
    pub onboarding_completed: bool,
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
    pub v4l2_enabled: bool,
    pub v4l2_device: String,
    /// When `false` (default), right-click sends native mouse right button.
    /// When `true`, right-click sends Android Back navigation.
    pub viewer_right_click_back: bool,
    /// Preferred non-zero viewer playback gain (`1000..=10000`) restored on unmute (new windows always start muted at 0).
    pub viewer_volume_bp: u32,
    /// Phones remembered for one-click / startup reconnect, most recent first.
    /// Legacy configs stored a single `last_device` object; both shapes are read.
    #[serde(default, alias = "last_device", deserialize_with = "deserialize_last_devices")]
    pub last_devices: Vec<LastDeviceConfig>,
    /// Last user-resized canvas dimensions per Android package (`package -> (width, height)`).
    #[cfg_attr(feature = "ts-export", ts(type = "Record<string, [number, number]>"))]
    pub app_window_sizes: BTreeMap<String, (u32, u32)>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            eula_accepted: false,
            onboarding_completed: false,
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
            v4l2_enabled: false,
            v4l2_device: "/dev/video10".into(),
            viewer_right_click_back: false,
            viewer_volume_bp: 5000,
            last_devices: Vec::new(),
            app_window_sizes: BTreeMap::new(),
        }
    }
}

impl AppConfig {
    pub(crate) fn daemon_settings(&self) -> DaemonSettings {
        DaemonSettings {
            received_dir: self.daemon.received_dir.trim().to_owned(),
            language: self.daemon.language.trim().to_owned(),
            theme: self.daemon.theme.clone(),
            ..self.daemon
        }
    }

    /// Record a successful connection, moving an already-known phone to the
    /// front instead of appending a duplicate.
    pub(crate) fn remember_device(&mut self, device: LastDeviceConfig) {
        self.last_devices.retain(|known| !known.same_phone(&device));
        self.last_devices.insert(0, device);
        self.last_devices.truncate(MAX_REMEMBERED_DEVICES);
    }

    /// Drop one remembered phone (matched by LAN or Bluetooth address).
    pub(crate) fn forget_device(&mut self, device: &LastDeviceConfig) {
        self.last_devices.retain(|known| !known.same_phone(device));
    }

    pub(crate) fn forget_all_devices(&mut self) {
        self.last_devices.clear();
    }
}

/// Accept either the legacy single-object `last_device` or the newer
/// `last_devices` array so existing configs keep working.
fn deserialize_last_devices<'de, D>(deserializer: D) -> Result<Vec<LastDeviceConfig>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(Box<LastDeviceConfig>),
        Many(Vec<LastDeviceConfig>),
    }

    Ok(match Option::<OneOrMany>::deserialize(deserializer)? {
        None => Vec::new(),
        Some(OneOrMany::One(one)) => vec![*one],
        Some(OneOrMany::Many(many)) => many,
    })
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
            device_name: "Linux Workstation".into(),
            hw_decode_enabled: false,
            viewer_right_click_back: true,
            viewer_volume_bp: 7000,
            last_devices: vec![LastDeviceConfig {
                name: "Xiaomi 14".into(),
                ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
                lan_ip: Some("192.168.1.20".into()),
                lan_port: Some(34886),
                account_id: "pc-123".into(),
            }],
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
    fn legacy_single_last_device_is_read_and_remembering_dedupes() {
        let legacy = r#"{
            "last_device": {
                "name": "Xiaomi 14",
                "ble_address": "AA:BB:CC:DD:EE:FF",
                "lan_ip": "192.168.1.20",
                "lan_port": 34886,
                "account_id": "pc-123"
            }
        }"#;
        let mut cfg: AppConfig = serde_json::from_str(legacy).unwrap();
        assert_eq!(cfg.last_devices.len(), 1);
        assert_eq!(cfg.last_devices[0].name, "Xiaomi 14");

        // Reconnecting the same phone updates it in place instead of adding a row.
        cfg.remember_device(LastDeviceConfig {
            name: "Xiaomi 14 Pro".into(),
            ble_address: Some("AA:BB:CC:DD:EE:FF".into()),
            lan_ip: Some("192.168.1.21".into()),
            lan_port: Some(40000),
            account_id: "pc-123".into(),
        });
        assert_eq!(cfg.last_devices.len(), 1);
        assert_eq!(cfg.last_devices[0].name, "Xiaomi 14 Pro");
        assert_eq!(cfg.last_devices[0].lan_ip.as_deref(), Some("192.168.1.21"));

        // A different phone becomes the newest entry.
        cfg.remember_device(LastDeviceConfig {
            name: "Pixel 9".into(),
            ble_address: Some("11:22:33:44:55:66".into()),
            lan_ip: None,
            lan_port: None,
            account_id: "pc-123".into(),
        });
        assert_eq!(cfg.last_devices.len(), 2);
        assert_eq!(cfg.last_devices[0].name, "Pixel 9");

        let serialized: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert_eq!(serialized["last_devices"].as_array().map(Vec::len), Some(2));
        assert!(serialized.get("last_device").is_none());

        let pixel = cfg.last_devices[0].clone();
        cfg.forget_device(&pixel);
        assert_eq!(cfg.last_devices.len(), 1);
        cfg.forget_all_devices();
        assert!(cfg.last_devices.is_empty());

        // An explicit null legacy value means "nothing remembered".
        let cleared: AppConfig = serde_json::from_str(r#"{"last_device": null}"#).unwrap();
        assert!(cleared.last_devices.is_empty());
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
        assert_eq!(cfg.daemon.theme, "dark");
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
                theme: "dark".into(),
                auto_connect_last: false,
            }
        );

        let partial: AppConfig = serde_json::from_str(r#"{"theme":"light"}"#).unwrap();
        assert_eq!(partial.daemon.theme, "light");
        assert_eq!(partial.daemon.language, "auto");

        let serialized: serde_json::Value = serde_json::to_value(&cfg).unwrap();
        assert!(serialized.get("daemon").is_none());
        assert_eq!(serialized["language"], "  zh-CN  ");
        assert_eq!(serialized["received_flat"], false);
        assert_eq!(serialized["notify_on_receive"], false);
    }
}
