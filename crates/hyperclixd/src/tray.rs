//! Pure-Rust D-Bus `StatusNotifierItem` system tray hosted inside `hyperclixd`.
//! Keeps quick status & controls available even when `hyperclix-ui` is closed.
use crate::{i18n, notify, state::HyperClixDaemon};
use hyperclix_ipc::{SessionSummary, actions};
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

    pub(crate) fn set_language(&mut self, locale: String) {
        self.locale = locale;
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
        let token = take_activation_token();
        self.runtime.spawn(async move {
            daemon
                .launch_or_activate_ui(&action, token.as_deref())
                .await;
        });
    }

    fn build_session_submenu(&self, session: &SessionSummary) -> MenuItem<Self> {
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

        MenuItem::SubMenu(SubMenu {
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
                            if let Err(err) = daemon.apply_clipboard_enabled(&id, target).await {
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
        })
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
        let connected = !self.sessions.is_empty();
        vec![
            render_tray_icon(32, connected),
            render_tray_icon(64, connected),
        ]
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
            items.push(self.build_session_submenu(session));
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
                    let token = take_activation_token();
                    this.runtime.spawn(async move {
                        let dir = daemon.state.lock().await.receive.borrow().dir.clone();
                        let _ = tokio::fs::create_dir_all(&dir).await;
                        notify::open_path_on_host(&daemon.bus, &dir, false, token.as_deref()).await;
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

/// Capture the `xdg-activation-v1` token supplied by the SNI tray host for the current click.
/// Must be called synchronously inside the `ksni` callback before spawning async tasks.
fn take_activation_token() -> Option<String> {
    let token = ksni::current_xdg_activation_token()
        .or_else(|| {
            std::thread::sleep(std::time::Duration::from_millis(2));
            ksni::current_xdg_activation_token()
        })
        .map(|t| t.trim().to_owned())
        .filter(|t| !t.is_empty());
    tracing::debug!(
        "[tray] xdg activation token {}",
        if token.is_some() {
            "received"
        } else {
            "absent"
        }
    );
    token
}

/// Signed distance from `(px, py)` to a rounded rectangle centered at `(cx, cy)`.
fn sd_rounded_box(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, r: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - r);
    let qy = (py - cy).abs() - (hy - r);
    qx.max(0.0).hypot(qy.max(0.0)) + qx.max(qy).min(0.0) - r
}

/// Render an anti-aliased ARGB32 outline smartphone + status dot icon (matching the UI's
/// Lucide `Smartphone` geometry) visible on both light and dark panels without external assets.
fn render_tray_icon(size: i32, connected: bool) -> Icon {
    const STROKE_W: f32 = 1.85;
    const STROKE_RGB: (f32, f32, f32) = (120.0, 128.0, 140.0); // Neutral slate #78808C
    const DOT_CX: f32 = 18.8;
    const DOT_CY: f32 = 19.2;
    const DOT_R: f32 = 3.0;
    const CUTOUT_R: f32 = DOT_R + 1.15;

    let dot_rgb = if connected {
        (46.0_f32, 204.0_f32, 113.0_f32) // Vivid emerald #2ECC71
    } else {
        (156.0_f32, 163.0_f32, 175.0_f32) // Muted slate #9CA3AF
    };

    let px_unit = 24.0 / size as f32;
    let mut data = vec![0u8; (size * size * 4) as usize];

    for y in 0..size {
        let py = (y as f32 + 0.5) * px_unit;
        for x in 0..size {
            let px = (x as f32 + 0.5) * px_unit;

            // Lucide Smartphone: rect(x=5, y=2, w=14, h=20, rx=2.2) + home dot at (12, 18)
            let d_box = sd_rounded_box(px, py, 12.0, 12.0, 7.0, 10.0, 2.2).abs() - STROKE_W * 0.5;
            let d_home = (px - 12.0).hypot(py - 18.0) - STROKE_W * 0.56;
            let d_phone = d_box.min(d_home);

            let dist_to_dot = (px - DOT_CX).hypot(py - DOT_CY);
            let a_dot = (0.5 - (dist_to_dot - DOT_R) / px_unit).clamp(0.0, 1.0);
            let cut_mask = (0.5 + (dist_to_dot - CUTOUT_R) / px_unit).clamp(0.0, 1.0);
            let a_phone = (0.5 - d_phone / px_unit).clamp(0.0, 1.0) * cut_mask;

            let out_a = a_dot + a_phone * (1.0 - a_dot);
            if out_a <= 0.0 {
                continue;
            }
            let inv_a = 1.0 / out_a;
            let rem = a_phone * (1.0 - a_dot);
            let r = (dot_rgb.0 * a_dot + STROKE_RGB.0 * rem) * inv_a;
            let g = (dot_rgb.1 * a_dot + STROKE_RGB.1 * rem) * inv_a;
            let b = (dot_rgb.2 * a_dot + STROKE_RGB.2 * rem) * inv_a;

            let idx = ((y * size + x) * 4) as usize;
            data[idx] = (out_a * 255.0).round() as u8;
            data[idx + 1] = r.round() as u8;
            data[idx + 2] = g.round() as u8;
            data[idx + 3] = b.round() as u8;
        }
    }

    Icon {
        width: size,
        height: size,
        data,
    }
}
