//! Screen & camera WFD `OwnedFd` stream lifecycle and input dispatch across sessions.
use crate::{
    dbus::dbus_err,
    state::{ActiveCamera, ActiveScreen, HyperClixDaemon},
};
use anyhow::{Context, Result};
use hyperclix_core::{
    camera::CameraOptions,
    desktop::{MouseAction, Screen, ScreenEvent},
};
use hyperclix_ipc::{
    CameraStreamMeta, ScreenConfigDto, ScreenInputDto, ScreenStreamMeta, stream_hints,
};
use hyperclix_media::{CameraCodec, WfdBridge};
use std::{os::unix::net::UnixStream as StdUnixStream, sync::Arc};
use tokio::task::AbortHandle;
use zbus::{fdo, zvariant::OwnedFd};

fn to_dbus_fd(reader: StdUnixStream) -> OwnedFd {
    let owned: std::os::fd::OwnedFd = reader.into();
    OwnedFd::from(owned)
}

impl HyperClixDaemon {
    fn spawn_screen_event_task(
        &self,
        device_id: String,
        screen: Screen,
        stream_id: String,
    ) -> AbortHandle {
        let mut screen_events = screen.subscribe();
        let daemon = self.clone();
        tokio::spawn(async move {
            loop {
                match screen_events.recv().await {
                    Ok(ScreenEvent::ConfigurationChanged(cfg)) => {
                        if cfg.configuration == 1
                            && let Some(active) = daemon
                                .state
                                .lock()
                                .await
                                .sessions
                                .get(&device_id)
                                .and_then(|s| s.screens.get(&stream_id))
                            && let Some(bridge) = &active.bridge
                        {
                            bridge.request_keyframe();
                        }
                        if let Some(em) = daemon.emitter() {
                            let dto = ScreenConfigDto {
                                session_id: cfg.session_id,
                                screen_id: cfg.screen_id,
                                width: cfg.width,
                                height: cfg.height,
                                real_width: cfg.real_width,
                                real_height: cfg.real_height,
                                landscape: cfg.landscape,
                                app_name: cfg.app_name,
                                configuration: cfg.configuration,
                            };
                            if let Ok(json) = serde_json::to_string(&dto) {
                                let _ =
                                    HyperClixDaemon::screen_config_changed(&em, &stream_id, &json)
                                        .await;
                            }
                            let _ = HyperClixDaemon::screen_audio_changed(
                                &em,
                                &stream_id,
                                screen.focus_muted(),
                            )
                            .await;
                        }
                    }
                    Ok(ScreenEvent::AudioFocusChanged(_)) => {
                        if let Some(em) = daemon.emitter() {
                            let _ = HyperClixDaemon::screen_audio_changed(
                                &em,
                                &stream_id,
                                screen.focus_muted(),
                            )
                            .await;
                        }
                    }
                    Ok(ScreenEvent::Closed(_))
                    | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let d = daemon.clone();
                        let id = stream_id.clone();
                        tokio::spawn(async move {
                            d.release_screen(&id, false).await;
                        });
                        break;
                    }
                    _ => {}
                }
            }
        })
        .abort_handle()
    }

    fn spawn_bridge_watcher(
        &self,
        mut closed_rx: tokio::sync::watch::Receiver<bool>,
        stream_id: String,
        is_screen: bool,
    ) -> AbortHandle {
        let daemon = self.clone();
        tokio::spawn(async move {
            let _ = closed_rx.wait_for(|closed| *closed).await;
            if is_screen {
                daemon.release_screen(&stream_id, true).await;
            } else {
                daemon.release_camera(&stream_id, true).await;
            }
        })
        .abort_handle()
    }

    pub(crate) async fn open_screen_stream(
        &self,
        device_id: &str,
        device_name: &str,
        screen: Screen,
        package: Option<&str>,
        expected_gen: u64,
    ) -> Result<(String, OwnedFd)> {
        let cfg = screen.configuration();
        let bind_iface = screen.bind_iface();
        let setup: Result<(StdUnixStream, WfdBridge, String, String)> = async {
            let (reader, writer) =
                StdUnixStream::pair().context("failed to create screen socketpair")?;
            let bridge = WfdBridge::start_screen(
                screen.local_ip(),
                bind_iface.as_deref(),
                cfg.phone_ip,
                cfg.port,
                writer,
            )
            .await?;
            let stream_id = uuid::Uuid::new_v4().simple().to_string();
            let meta = ScreenStreamMeta {
                stream_id: stream_id.clone(),
                device_id: device_id.to_owned(),
                device_name: device_name.to_owned(),
                session_id: cfg.session_id,
                screen_id: cfg.screen_id,
                width: cfg.width,
                height: cfg.height,
                real_width: cfg.real_width,
                real_height: cfg.real_height,
                landscape: cfg.landscape,
                package: package.unwrap_or_default().to_owned(),
                app_name: cfg.app_name,
                hint: stream_hints::DESKTOP_TS.into(),
                focus_muted: screen.focus_muted(),
                link_kind: screen.link_kind().map(|k| format!("{k:?}")),
            };
            let meta_json = match serde_json::to_string(&meta) {
                Ok(json) => json,
                Err(err) => {
                    let _ = bridge.close().await;
                    return Err(err.into());
                }
            };
            Ok((reader, bridge, stream_id, meta_json))
        }
        .await;
        let (reader, bridge, stream_id, meta_json) = match setup {
            Ok(parts) => parts,
            Err(err) => {
                let _ = screen.close().await;
                return Err(err);
            }
        };

        let closed_rx = bridge.closed_watcher();
        let audio_task =
            self.spawn_screen_event_task(device_id.to_owned(), screen.clone(), stream_id.clone());
        let watcher_task = self.spawn_bridge_watcher(closed_rx, stream_id.clone(), true);
        let stale = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active_session) if active_session.generation == expected_gen => {
                    active_session.screens.insert(
                        stream_id,
                        ActiveScreen {
                            screen,
                            bridge: Some(bridge),
                            audio_task,
                            watcher_task,
                        },
                    );
                    None
                }
                _ => Some((bridge, screen, audio_task, watcher_task)),
            }
        };
        if let Some((bridge, screen, audio_task, watcher_task)) = stale {
            audio_task.abort();
            watcher_task.abort();
            let _ = bridge.close().await;
            let _ = screen.close().await;
            anyhow::bail!("session disconnected or replaced; screen stream cancelled");
        }
        Ok((meta_json, to_dbus_fd(reader)))
    }

    pub(crate) async fn open_camera_stream(
        &self,
        device_id: &str,
        camera_id: u32,
        width: u32,
        height: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_gen, device_name) = self.require_session_ctx(device_id).await?;
        let opts = CameraOptions {
            camera_id,
            width: if width == 0 { 1280 } else { width },
            height: if height == 0 { 720 } else { height },
            ..Default::default()
        };
        let preview = Arc::new(session.open_camera(opts.clone()).await.map_err(dbus_err)?);
        let feed = preview.feed();
        let hint = match feed.codec {
            CameraCodec::H264 => stream_hints::CAMERA_H264,
            CameraCodec::H265 => stream_hints::CAMERA_HEVC,
        };
        let setup: Result<(StdUnixStream, WfdBridge, String, String)> = async {
            let (reader, writer) =
                StdUnixStream::pair().context("failed to create camera socketpair")?;
            let bridge =
                WfdBridge::start_camera(preview.local_ip(), preview.bind_iface(), feed, writer)
                    .await?;
            let stream_id = uuid::Uuid::new_v4().simple().to_string();
            let meta = CameraStreamMeta {
                stream_id: stream_id.clone(),
                device_id: device_id.to_owned(),
                device_name: device_name.clone(),
                camera_id: camera_id.to_string(),
                width: opts.width,
                height: opts.height,
                fps: 30,
                hint: hint.into(),
                link_kind: session.link_kind().map(|k| format!("{k:?}")),
            };
            let meta_json = match serde_json::to_string(&meta) {
                Ok(json) => json,
                Err(err) => {
                    let _ = bridge.close().await;
                    return Err(err.into());
                }
            };
            Ok((reader, bridge, stream_id, meta_json))
        }
        .await;
        let (reader, bridge, stream_id, meta_json) = match setup {
            Ok(parts) => parts,
            Err(err) => {
                let _ = preview.close().await;
                return Err(dbus_err(err));
            }
        };

        let watcher_task =
            self.spawn_bridge_watcher(bridge.closed_watcher(), stream_id.clone(), false);
        let stale = {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active_session) if active_session.generation == expected_gen => {
                    active_session.cameras.insert(
                        stream_id,
                        ActiveCamera {
                            preview,
                            bridge: Some(bridge),
                            watcher_task,
                        },
                    );
                    None
                }
                _ => Some((bridge, preview, watcher_task)),
            }
        };
        if let Some((bridge, preview, watcher_task)) = stale {
            watcher_task.abort();
            let _ = bridge.close().await;
            let _ = preview.close().await;
            return Err(fdo::Error::Failed(
                "session disconnected or replaced; camera stream cancelled".into(),
            ));
        }
        Ok((meta_json, to_dbus_fd(reader)))
    }

    pub(crate) async fn find_screen(&self, stream_id: &str) -> fdo::Result<Screen> {
        self.state
            .lock()
            .await
            .sessions
            .values()
            .find_map(|s| s.screens.get(stream_id).map(|a| a.screen.clone()))
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen stream".into()))
    }

    pub(crate) async fn dispatch_screen_input(
        &self,
        stream_id: &str,
        input: ScreenInputDto,
    ) -> fdo::Result<()> {
        let screen = self.find_screen(stream_id).await?;
        match input {
            ScreenInputDto::Mouse {
                action,
                state,
                x,
                y,
                scroll,
            } => {
                let mouse_action = match action {
                    0 => MouseAction::LeftDown,
                    1 => MouseAction::LeftUp,
                    2 => MouseAction::RightDown,
                    3 => MouseAction::RightUp,
                    4 => MouseAction::LeftDoubleClick,
                    5 => MouseAction::Move,
                    6 => MouseAction::WheelForward,
                    7 => MouseAction::WheelBackward,
                    8 => MouseAction::WheelLeft,
                    9 => MouseAction::WheelRight,
                    _ => return Err(fdo::Error::InvalidArgs("invalid mouse action".into())),
                };
                screen
                    .mouse(mouse_action, x, y, state, scroll)
                    .await
                    .map_err(dbus_err)?;
            }
            ScreenInputDto::Key { code, meta, down } => {
                screen.key(code, down, meta).await.map_err(dbus_err)?;
            }
            ScreenInputDto::Text { text } => {
                screen.commit_text(&text).await.map_err(dbus_err)?;
            }
            ScreenInputDto::Back => {
                screen.key(4, true, 0).await.map_err(dbus_err)?;
                screen.key(4, false, 0).await.map_err(dbus_err)?;
            }
            ScreenInputDto::Home => {
                screen.key(3, true, 0).await.map_err(dbus_err)?;
                screen.key(3, false, 0).await.map_err(dbus_err)?;
            }
            ScreenInputDto::Recents => {
                screen.key(187, true, 0).await.map_err(dbus_err)?;
                screen.key(187, false, 0).await.map_err(dbus_err)?;
            }
            ScreenInputDto::AudioActive { active } => {
                screen.set_audio_active(active).await.map_err(dbus_err)?;
            }
        }
        Ok(())
    }

    pub(crate) async fn release_screen(&self, stream_id: &str, from_watcher: bool) {
        let (done_tx, done_rx) = tokio::sync::watch::channel(false);
        let found = {
            let mut st = self.state.lock().await;
            let mut active_found = None;
            let mut pending_found = None;
            for (dev_id, active_session) in &mut st.sessions {
                if let Some(active) = active_session.screens.remove(stream_id) {
                    active_session
                        .closing_screens
                        .insert(stream_id.to_owned(), done_rx.clone());
                    active_found = Some((dev_id.clone(), active));
                    break;
                }
                if let Some(pending) = active_session.closing_screens.get(stream_id).cloned() {
                    pending_found = Some(pending);
                    break;
                }
            }
            (active_found, pending_found)
        };
        let Some((dev_id, mut active)) = found.0 else {
            if let Some(mut pending) = found.1 {
                let _ = pending.wait_for(|done| *done).await;
            }
            return;
        };
        active.audio_task.abort();
        if !from_watcher {
            active.watcher_task.abort();
        }
        let bridge = active.bridge.take();
        let screen = active.screen;
        let (_, _) = tokio::join!(
            async {
                if let Some(bridge) = bridge {
                    let _ = bridge.close().await;
                }
            },
            async {
                let _ = screen.close().await;
            }
        );
        if let Some(active_session) = self.state.lock().await.sessions.get_mut(&dev_id) {
            active_session.closing_screens.remove(stream_id);
        }
        done_tx.send_replace(true);
    }

    pub(crate) async fn release_camera(&self, stream_id: &str, from_watcher: bool) {
        let active = self
            .state
            .lock()
            .await
            .sessions
            .values_mut()
            .find_map(|a| a.cameras.remove(stream_id));
        if let Some(mut active) = active {
            if !from_watcher {
                active.watcher_task.abort();
            }
            if let Some(bridge) = active.bridge.take() {
                let _ = bridge.close().await;
            }
            let _ = active.preview.close().await;
        }
    }
}
