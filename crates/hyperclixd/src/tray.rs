//! Pure-Rust D-Bus `StatusNotifierItem` system tray hosted inside `hyperclixd`.
//! Keeps quick status & controls available even when `hyperclix-ui` is closed.
use crate::{i18n, state::HyperClixDaemon};
use hyperclix_ipc::{SessionSummary, actions, process};
use ksni::{
    Category, Icon, MenuItem, Status, ToolTip, Tray, TrayMethods,
    menu::{CheckmarkItem, StandardItem, SubMenu},
};

pub(crate) struct HyperClixTray {
    daemon: HyperClixDaemon,
    sessions: Vec<SessionSummary>,
    locale: String,
    runtime: tokio::runtime::Handle,
}

impl HyperClixTray {
    pub(crate) async fn spawn(daemon: HyperClixDaemon) -> Option<ksni::Handle<Self>> {
        let sessions = daemon.build_sessions_summary().await;
        let locale = daemon.state.lock().await.language.clone();
        let tray = Self {
            daemon,
            sessions,
            locale,
            runtime: tokio::runtime::Handle::current(),
        };
        #[cfg(feature = "flatpak")]
        let spawn_result = if hyperclix_ipc::flatpak::is_sandboxed() {
            tray.disable_dbus_name(true)
                .assume_sni_available(true)
                .spawn()
                .await
        } else {
            tray.assume_sni_available(true).spawn().await
        };
        #[cfg(not(feature = "flatpak"))]
        let spawn_result = tray.assume_sni_available(true).spawn().await;

        match spawn_result {
            Ok(handle) => {
                tracing::info!("[hyperclixd] StatusNotifierItem tray online");
                Some(handle)
            }
            Err(err) => {
                tracing::info!("[hyperclixd] system tray skipped: {err}");
                None
            }
        }
    }

    pub(crate) fn update_sessions(&mut self, sessions: Vec<SessionSummary>) {
        self.sessions = sessions;
    }

    pub(crate) fn set_language(&mut self, pref: &str) {
        self.locale = i18n::resolve_locale(pref);
    }

    fn t<'a>(&self, key: &'a str) -> &'a str {
        i18n::translate(&self.locale, key)
    }

    fn link_label(&self, link_kind: Option<&str>) -> &str {
        match link_kind {
            Some("Direct") => "Wi-Fi Direct",
            Some("Lan") => self.t("tray.lan"),
            Some("Ble") => self.t("tray.bluetooth"),
            _ => self.t("tray.connected"),
        }
    }

    fn peer_label<'a>(&'a self, session: &'a SessionSummary) -> &'a str {
        if session.display_name.trim().is_empty() {
            self.t("tray.phone")
        } else {
            session.display_name.as_str()
        }
    }

    fn spawn_ui(&self, action: String) {
        let daemon = self.daemon.clone();
        self.runtime.spawn(async move {
            launch_or_activate_ui(&daemon, &action).await;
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
        vec![render_tray_icon(!self.sessions.is_empty())]
    }

    fn tool_tip(&self) -> ToolTip {
        let description = if self.sessions.is_empty() {
            self.t("tray.notConnected").into()
        } else {
            let names: Vec<String> = self
                .sessions
                .iter()
                .map(|s| {
                    format!(
                        "{} ({})",
                        self.peer_label(s),
                        self.link_label(s.link_kind.as_deref())
                    )
                })
                .collect();
            format!("{} · {}", self.t("tray.connected"), names.join(", "))
        };
        ToolTip {
            title: "HyperClix".into(),
            description,
            ..Default::default()
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        self.spawn_ui(actions::SHOW.to_owned());
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let connected = !self.sessions.is_empty();
        let count_str = self.sessions.len().to_string();
        let status_label = if connected {
            format!(
                "● {}",
                i18n::format(
                    &self.locale,
                    "tray.connectedCount",
                    &[("count", &count_str)]
                )
            )
        } else {
            format!("○ {}", self.t("tray.notConnected"))
        };

        let mut items: Vec<MenuItem<Self>> = vec![
            MenuItem::Standard(StandardItem {
                label: status_label,
                enabled: false,
                ..Default::default()
            }),
            MenuItem::Separator,
        ];

        for session in &self.sessions {
            let dev_id = session.device_id.clone();
            let peer = self.peer_label(session);
            let link = self.link_label(session.link_kind.as_deref());
            let clip_checked = session.clipboard_enabled;
            let relay_checked = session.relay_enabled;
            let calling_checked = session.calling_enabled;
            let supports_calling = session.supports_calling;

            let open_id = dev_id.clone();
            let clip_id = dev_id.clone();
            let relay_id = dev_id.clone();
            let call_id = dev_id.clone();
            let disc_id = dev_id;

            items.push(MenuItem::SubMenu(SubMenu {
                label: format!("● {peer} · {link}"),
                submenu: vec![
                    MenuItem::Standard(StandardItem {
                        label: self.t("tray.mirrorScreen").into(),
                        activate: Box::new(move |this: &mut Self| {
                            this.spawn_ui(actions::open_desktop(&open_id));
                        }),
                        ..Default::default()
                    }),
                    MenuItem::Checkmark(CheckmarkItem {
                        label: self.t("tray.clipboardSync").into(),
                        checked: clip_checked,
                        activate: Box::new(move |this: &mut Self| {
                            let target = !clip_checked;
                            let daemon = this.daemon.clone();
                            let id = clip_id.clone();
                            this.runtime.spawn(async move {
                                if let Err(err) = daemon.apply_clipboard_enabled(&id, target).await
                                {
                                    daemon
                                        .emit_error(
                                            Some(&id),
                                            &format!("failed to toggle clipboard: {err:#}"),
                                        )
                                        .await;
                                }
                            });
                        }),
                        ..Default::default()
                    }),
                    MenuItem::Checkmark(CheckmarkItem {
                        label: self.t("tray.appRelay").into(),
                        checked: relay_checked,
                        activate: Box::new(move |this: &mut Self| {
                            let target = !relay_checked;
                            let daemon = this.daemon.clone();
                            let id = relay_id.clone();
                            this.runtime.spawn(async move {
                                if let Err(err) = daemon.apply_relay_enabled(&id, target).await {
                                    daemon
                                        .emit_error(
                                            Some(&id),
                                            &format!("failed to toggle app relay: {err:#}"),
                                        )
                                        .await;
                                }
                            });
                        }),
                        ..Default::default()
                    }),
                    MenuItem::Checkmark(CheckmarkItem {
                        label: self.t("tray.calling").into(),
                        enabled: supports_calling,
                        checked: calling_checked,
                        activate: Box::new(move |this: &mut Self| {
                            let target = !calling_checked;
                            let daemon = this.daemon.clone();
                            let id = call_id.clone();
                            this.runtime.spawn(async move {
                                if let Err(err) = daemon.apply_calling_enabled(&id, target).await {
                                    daemon
                                        .emit_error(
                                            Some(&id),
                                            &format!("failed to toggle calling: {err:#}"),
                                        )
                                        .await;
                                }
                            });
                        }),
                        ..Default::default()
                    }),
                    MenuItem::Separator,
                    MenuItem::Standard(StandardItem {
                        label: self.t("tray.disconnect").into(),
                        activate: Box::new(move |this: &mut Self| {
                            let daemon = this.daemon.clone();
                            let id = disc_id.clone();
                            this.runtime.spawn(async move {
                                daemon.cancel_connect_attempt(&id).await;
                                daemon.teardown_session_if(&id, None).await;
                            });
                        }),
                        ..Default::default()
                    }),
                ],
                ..Default::default()
            }));
        }

        if connected {
            items.push(MenuItem::Separator);
        }

        items.extend([
            MenuItem::Standard(StandardItem {
                label: self.t("tray.openApp").into(),
                activate: Box::new(|this: &mut Self| this.spawn_ui(actions::SHOW.to_owned())),
                ..Default::default()
            }),
            MenuItem::Standard(StandardItem {
                label: self.t("tray.openReceived").into(),
                activate: Box::new(|this: &mut Self| {
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        let dir = daemon.state.lock().await.receive.borrow().dir.clone();
                        let _ = tokio::fs::create_dir_all(&dir).await;
                        #[cfg(feature = "flatpak")]
                        if hyperclix_ipc::flatpak::is_sandboxed() {
                            if let Err(err) =
                                hyperclix_ipc::flatpak::open_uri_fd(&daemon.bus, &dir, false).await
                            {
                                tracing::warn!(
                                    "[hyperclixd] failed to open directory {} via portal: {err:#}",
                                    dir.display()
                                );
                            }
                            return;
                        }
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
                label: self.t("tray.disconnectAll").into(),
                enabled: connected,
                activate: Box::new(|this: &mut Self| {
                    let daemon = this.daemon.clone();
                    this.runtime.spawn(async move {
                        daemon.cancel_connect_attempt("").await;
                        daemon.teardown_all_sessions().await;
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
        ]);

        items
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

/// Render a high-contrast 32x32 ARGB32 smartphone + status dot icon visible on both
/// light (e.g. KDE Breeze Light) and dark panels without external assets.
fn render_tray_icon(connected: bool) -> Icon {
    const SIZE: i32 = 32;
    let mut data = vec![0u8; (SIZE * SIZE * 4) as usize];
    let set_px = |buf: &mut [u8], x: i32, y: i32, a: u8, r: u8, g: u8, b: u8| {
        if (0..SIZE).contains(&x) && (0..SIZE).contains(&y) {
            let idx = ((y * SIZE + x) * 4) as usize;
            buf[idx] = a;
            buf[idx + 1] = r;
            buf[idx + 2] = g;
            buf[idx + 3] = b;
        }
    };

    // Solid dark-slate smartphone chassis (#1E232B) with crisp light rim (#E8EAED)
    // and inner screen (#313A49) so it pops cleanly on both white and black panels.
    for y in 2..=29 {
        for x in 7..=24 {
            let corner = (x == 7 || x == 24) && (y == 2 || y == 29);
            if corner {
                continue;
            }
            let on_rim = x == 7 || x == 24 || y == 2 || y == 29;
            let on_bezel = x == 8 || x == 23 || y == 3 || y == 4 || y == 27 || y == 28;
            if on_rim {
                set_px(&mut data, x, y, 225, 232, 234, 237);
            } else if on_bezel {
                set_px(&mut data, x, y, 255, 30, 35, 43);
            } else {
                set_px(&mut data, x, y, 255, 49, 58, 73);
            }
        }
    }
    // Top speaker notch & bottom home gesture bar
    for x in 13..=18 {
        set_px(&mut data, x, 6, 200, 175, 184, 198);
        set_px(&mut data, x, 24, 245, 240, 242, 245);
    }

    // Status indicator dot in bottom-right corner (center 24, 24, radius 4.5)
    let (dr, dg, db) = if connected {
        (46u8, 204u8, 113u8) // Vivid emerald #2ECC71
    } else {
        (156u8, 163u8, 175u8) // Medium slate #9CA3AF
    };
    for y in 18..=30 {
        for x in 18..=30 {
            let dx = x - 24;
            let dy = y - 24;
            let d2 = dx * dx + dy * dy;
            if d2 <= 16 {
                set_px(&mut data, x, y, 255, dr, dg, db);
            } else if d2 <= 28 {
                set_px(&mut data, x, y, 255, 24, 28, 35);
            }
        }
    }

    Icon {
        width: SIZE,
        height: SIZE,
        data,
    }
}
