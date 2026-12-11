//! Pure-Rust D-Bus `StatusNotifierItem` system tray hosted inside `hyperclixd`.
//! Keeps quick status & controls available even when `hyperclix-ui` is closed.
use crate::{i18n, state::HyperClixDaemon};
use futures_util::StreamExt;
use hyperclix_ipc::{SessionSummary, actions, process};
use ksni::{
    Category, Icon, MenuItem, Status, ToolTip, Tray, TrayMethods,
    menu::{CheckmarkItem, StandardItem},
};
use std::sync::OnceLock;
use zbus::{Connection, Proxy, zvariant::OwnedValue};

pub(crate) struct HyperClixTray {
    daemon: HyperClixDaemon,
    summary: SessionSummary,
    locale: String,
    theme: String,
    system_dark: bool,
    auto_connect_last: bool,
    runtime: tokio::runtime::Handle,
}

impl HyperClixTray {
    pub(crate) async fn spawn(
        daemon: HyperClixDaemon,
        bus: &Connection,
    ) -> Option<ksni::Handle<Self>> {
        let summary = daemon.build_session_summary().await;
        let (locale, theme, auto_connect_last) = {
            let st = daemon.state.lock().await;
            (st.language.clone(), st.theme.clone(), st.auto_connect_last)
        };
        let tray = Self {
            daemon,
            summary,
            locale,
            theme,
            system_dark: true,
            auto_connect_last,
            runtime: tokio::runtime::Handle::current(),
        };
        match tray.assume_sni_available(true).spawn().await {
            Ok(handle) => {
                spawn_color_scheme_watcher(bus.clone(), handle.clone());
                tracing::info!("[hyperclixd] StatusNotifierItem tray online");
                Some(handle)
            }
            Err(err) => {
                tracing::info!("[hyperclixd] system tray skipped: {err}");
                None
            }
        }
    }

    pub(crate) fn update_summary(&mut self, summary: SessionSummary) {
        self.summary = summary;
    }

    pub(crate) fn set_language(&mut self, pref: &str) {
        self.locale = i18n::resolve_locale(pref);
    }

    pub(crate) fn set_theme(&mut self, pref: &str) {
        self.theme = match pref {
            "dark" | "light" => pref.to_owned(),
            _ => "system".into(),
        };
    }

    pub(crate) fn set_system_dark(&mut self, dark: bool) {
        self.system_dark = dark;
    }

    pub(crate) fn set_auto_connect_last(&mut self, enabled: bool) {
        self.auto_connect_last = enabled;
    }

    fn resolved_dark(&self) -> bool {
        match self.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => self.system_dark,
        }
    }

    fn t<'a>(&self, key: &'a str) -> &'a str {
        i18n::translate(&self.locale, key)
    }

    fn spawn_ui(&self, action: &'static str) {
        let daemon = self.daemon.clone();
        self.runtime.spawn(async move {
            launch_or_activate_ui(&daemon, action).await;
        });
    }
}

impl Tray for HyperClixTray {
    fn id(&self) -> String {
        hyperclix_ipc::APP_ID.into()
    }

    fn category(&self) -> Category {
        Category::Hardware
    }

    fn title(&self) -> String {
        "HyperClix".into()
    }

    fn status(&self) -> Status {
        Status::Active
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        tray_icons(self.resolved_dark(), self.summary.connected).to_vec()
    }

    fn tool_tip(&self) -> ToolTip {
        let description = if self.summary.connected {
            let link = match self.summary.link_kind.as_deref() {
                Some("Direct") => "Wi-Fi Direct",
                Some("Lan") => self.t("tray.lan"),
                Some("Ble") => self.t("tray.bluetooth"),
                _ => self.t("tray.connected"),
            };
            let peer = if self.summary.peer_name.is_empty() {
                self.t("tray.phone")
            } else {
                &self.summary.peer_name
            };
            format!("{} · {peer} ({link})", self.t("tray.connected"))
        } else {
            self.t("tray.notConnected").into()
        };
        ToolTip {
            title: "HyperClix".into(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.spawn_ui(actions::SHOW);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let connected = self.summary.connected;
        let status_label = if connected {
            let link = match self.summary.link_kind.as_deref() {
                Some("Direct") => "Wi-Fi Direct",
                Some("Lan") => self.t("tray.lan"),
                Some("Ble") => self.t("tray.bluetooth"),
                _ => self.t("tray.connected"),
            };
            let peer = if self.summary.peer_name.is_empty() {
                self.t("tray.phone")
            } else {
                &self.summary.peer_name
            };
            format!("● {peer} · {link}")
        } else {
            format!("○ {}", self.t("tray.notConnected"))
        };

        let clip_checked = self.summary.clipboard_enabled;
        let relay_checked = self.summary.relay_enabled;

        vec![
            MenuItem::Standard(StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: self.t("tray.openApp").into(),
                activate: Box::new(|this: &mut Self| this.spawn_ui(actions::SHOW)),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: self.t("tray.autoConnectLast").into(),
                checked: self.auto_connect_last,
                activate: Box::new(|this: &mut Self| {
                    let target = !this.auto_connect_last;
                    this.auto_connect_last = target;
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        daemon.set_auto_connect_last_pref(target).await;
                        if target {
                            daemon.auto_connect_last().await;
                        }
                    });
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: self.t("tray.mirrorScreen").into(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| this.spawn_ui(actions::OPEN_DESKTOP)),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: self.t("tray.clipboardSync").into(),
                enabled: connected,
                checked: clip_checked,
                activate: Box::new(|this: &mut Self| {
                    let target = !this.summary.clipboard_enabled;
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        if let Err(err) = daemon.apply_clipboard_enabled(target).await {
                            daemon
                                .emit_error(&format!("failed to toggle clipboard: {err:#}"))
                                .await;
                        }
                    });
                }),
                ..Default::default()
            }),
            MenuItem::Checkmark(CheckmarkItem {
                label: self.t("tray.appRelay").into(),
                enabled: connected,
                checked: relay_checked,
                activate: Box::new(|this: &mut Self| {
                    let target = !this.summary.relay_enabled;
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        if let Err(err) = daemon.apply_relay_enabled(target).await {
                            daemon
                                .emit_error(&format!("failed to toggle app relay: {err:#}"))
                                .await;
                        }
                    });
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: self.t("tray.openReceived").into(),
                activate: Box::new(|this: &mut Self| {
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        let dir = daemon.state.lock().await.receive.borrow().dir.clone();
                        let _ = tokio::fs::create_dir_all(&dir).await;
                        if let Err(err) = open::that_detached(&dir) {
                            tracing::warn!(
                                "[hyperclixd] failed to open directory {}: {err}",
                                dir.display()
                            );
                        }
                    });
                }),
                ..Default::default()
            }),
            MenuItem::Separator,
            MenuItem::Standard(StandardItem {
                label: self.t("tray.disconnect").into(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| {
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        daemon.cancel_connect_attempt().await;
                        daemon.teardown_session_if(None).await;
                    });
                }),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: self.t("tray.quitDaemon").into(),
                activate: Box::new(|this: &mut Self| {
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        daemon.request_shutdown().await;
                    });
                }),
                ..Default::default()
            }),
        ]
    }
}

async fn launch_or_activate_ui(daemon: &HyperClixDaemon, action: &str) {
    if process::is_ui_running() {
        daemon.emit_ui_action(action).await;
        return;
    }
    let arg = format!("--action={action}");
    if let Err(err) = process::spawn_sibling("hyperclix-ui", &[&arg]) {
        tracing::warn!(
            "[hyperclixd] failed to launch hyperclix-ui: {err:#}; falling back to D-Bus signal"
        );
        daemon.emit_ui_action(action).await;
    }
}

/// Miuix `PhoneBackupRestore` symbol (Apache-2.0), rasterized at each exact
/// tray size because StatusNotifierItem only carries ARGB32 pixmaps. Four
/// variants cover light/dark panels and connected/disconnected status dots.
const TRAY_SIZES: [i32; 6] = [22, 24, 32, 48, 64, 128];
/// [light-disconnected, light-connected, dark-disconnected, dark-connected]
const TRAY_PNGS: [[&[u8]; 6]; 4] = [
    [
        include_bytes!("../assets/tray-light-disconnected-22.png"),
        include_bytes!("../assets/tray-light-disconnected-24.png"),
        include_bytes!("../assets/tray-light-disconnected-32.png"),
        include_bytes!("../assets/tray-light-disconnected-48.png"),
        include_bytes!("../assets/tray-light-disconnected-64.png"),
        include_bytes!("../assets/tray-light-disconnected-128.png"),
    ],
    [
        include_bytes!("../assets/tray-light-connected-22.png"),
        include_bytes!("../assets/tray-light-connected-24.png"),
        include_bytes!("../assets/tray-light-connected-32.png"),
        include_bytes!("../assets/tray-light-connected-48.png"),
        include_bytes!("../assets/tray-light-connected-64.png"),
        include_bytes!("../assets/tray-light-connected-128.png"),
    ],
    [
        include_bytes!("../assets/tray-dark-disconnected-22.png"),
        include_bytes!("../assets/tray-dark-disconnected-24.png"),
        include_bytes!("../assets/tray-dark-disconnected-32.png"),
        include_bytes!("../assets/tray-dark-disconnected-48.png"),
        include_bytes!("../assets/tray-dark-disconnected-64.png"),
        include_bytes!("../assets/tray-dark-disconnected-128.png"),
    ],
    [
        include_bytes!("../assets/tray-dark-connected-22.png"),
        include_bytes!("../assets/tray-dark-connected-24.png"),
        include_bytes!("../assets/tray-dark-connected-32.png"),
        include_bytes!("../assets/tray-dark-connected-48.png"),
        include_bytes!("../assets/tray-dark-connected-64.png"),
        include_bytes!("../assets/tray-dark-connected-128.png"),
    ],
];

static TRAY_ICONS: OnceLock<[Vec<Icon>; 4]> = OnceLock::new();

fn icon_index(dark: bool, connected: bool) -> usize {
    usize::from(dark) * 2 + usize::from(connected)
}

fn tray_icons(dark: bool, connected: bool) -> &'static [Icon] {
    let icons = TRAY_ICONS.get_or_init(|| TRAY_PNGS.map(|pngs| decode_icons(&pngs)));
    &icons[icon_index(dark, connected)]
}

fn decode_icons(pngs: &[&[u8]; 6]) -> Vec<Icon> {
    TRAY_SIZES
        .iter()
        .zip(*pngs)
        .map(|(&size, png)| {
            let image = image::load_from_memory_with_format(png, image::ImageFormat::Png)
                .expect("embedded tray icon must be a valid PNG")
                .to_rgba8();
            assert_eq!(
                image.dimensions(),
                (size as u32, size as u32),
                "embedded tray icon must be {size}x{size}"
            );
            let mut data = Vec::with_capacity((size * size * 4) as usize);
            for pixel in image.pixels() {
                let [r, g, b, a] = pixel.0;
                data.extend_from_slice(&[a, r, g, b]);
            }
            Icon {
                width: size,
                height: size,
                data,
            }
        })
        .collect()
}

const PORTAL_BUS: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_INTERFACE: &str = "org.freedesktop.portal.Settings";
const APPEARANCE_NAMESPACE: &str = "org.freedesktop.appearance";
const COLOR_SCHEME_KEY: &str = "color-scheme";

/// portal values: 0 = no preference, 1 = dark, 2 = light. Match the UI's
/// `prefers-color-scheme: light` fallback: dark unless explicitly light.
fn color_scheme_dark(value: &OwnedValue) -> Option<bool> {
    Some(value.downcast_ref::<u32>().ok()? != 2)
}

/// Keep the tray glyph in sync with the desktop's light/dark appearance while
/// the user's theme preference is `"system"`.
fn spawn_color_scheme_watcher(bus: Connection, tray: ksni::Handle<HyperClixTray>) {
    tokio::spawn(async move {
        let Ok(proxy) = Proxy::new(&bus, PORTAL_BUS, PORTAL_PATH, PORTAL_INTERFACE).await else {
            tracing::info!("[hyperclixd] color-scheme portal unavailable; tray uses dark fallback");
            return;
        };
        if let Ok(value) = proxy
            .call::<_, _, OwnedValue>("ReadOne", &(APPEARANCE_NAMESPACE, COLOR_SCHEME_KEY))
            .await
            && let Some(dark) = color_scheme_dark(&value)
        {
            tray.update(move |t| t.set_system_dark(dark)).await;
        }
        let Ok(mut stream) = proxy.receive_signal("SettingChanged").await else {
            tracing::info!("[hyperclixd] color-scheme signal subscription failed");
            return;
        };
        while let Some(signal) = stream.next().await {
            let Ok((namespace, key, value)) =
                signal.body().deserialize::<(String, String, OwnedValue)>()
            else {
                continue;
            };
            if namespace != APPEARANCE_NAMESPACE || key != COLOR_SCHEME_KEY {
                continue;
            }
            if let Some(dark) = color_scheme_dark(&value) {
                tray.update(move |t| t.set_system_dark(dark)).await;
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pixel(icon: &Icon, x: i32, y: i32) -> [u8; 4] {
        let index = ((y * icon.width + x) * 4) as usize;
        [
            icon.data[index],
            icon.data[index + 1],
            icon.data[index + 2],
            icon.data[index + 3],
        ]
    }

    #[test]
    fn tray_icons_cover_panel_sizes_as_argb() {
        for &pngs in &TRAY_PNGS {
            for (icon, &size) in decode_icons(&pngs).iter().zip(&TRAY_SIZES) {
                assert_eq!((icon.width, icon.height), (size, size));
                assert_eq!(icon.data.len(), (size * size * 4) as usize);
                assert_eq!(pixel(icon, 0, 0)[0], 0, "canvas corner must stay transparent");
            }
        }
    }

    #[test]
    fn theme_and_connection_select_distinct_icons() {
        let light_off = tray_icons(false, false);
        let light_on = tray_icons(false, true);
        let dark_on = tray_icons(true, true);
        let index = TRAY_SIZES.iter().position(|&size| size == 32).unwrap();
        assert_ne!(light_off[index].data, light_on[index].data);
        assert_ne!(light_on[index].data, dark_on[index].data);

        // Status dot centre in the 32px icon (SVG coordinates 1010,1075).
        let dot = pixel(&light_on[index], 24, 25);
        assert_eq!(dot, [255, 0x2E, 0xCC, 0x71], "connected dot must be emerald");
        let dot = pixel(&light_off[index], 24, 25);
        assert_eq!(dot, [255, 0x9C, 0xA3, 0xAF], "disconnected dot must be slate");
    }
}
