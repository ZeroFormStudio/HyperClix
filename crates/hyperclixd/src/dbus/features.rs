//! D-Bus clipboard, MiShare transfer, relay, app, screen, camera, and calling handlers.

use super::dbus_err;
use crate::state::{HyperClixDaemon, call_snapshot_to_dto};
use hyperclix_core::{desktop::AppOptions, mishare::MiShare, relay::RelayOpened};
use hyperclix_ipc::{
    ActiveCallDto, ClipboardHistoryEntry, RelayOpenResult, RelayStateDto, ScreenInputDto,
};
use std::{path::PathBuf, time::Duration};
use zbus::{fdo, zvariant::OwnedFd};

impl HyperClixDaemon {
    pub(super) async fn handle_send_clipboard_text(
        &self,
        device_id: &str,
        text: &str,
    ) -> fdo::Result<()> {
        let hub = self
            .state
            .lock()
            .await
            .clipboard_hub
            .clone()
            .ok_or_else(|| fdo::Error::Failed("clipboard sync is not enabled".into()))?;
        hub.send_text(device_id, text).await.map_err(dbus_err)
    }

    pub(super) async fn handle_get_clipboard_history(&self) -> fdo::Result<String> {
        let entries: Vec<ClipboardHistoryEntry> = self
            .state
            .lock()
            .await
            .clipboard_history
            .iter()
            .cloned()
            .collect();
        serde_json::to_string(&entries).map_err(dbus_err)
    }

    pub(super) async fn handle_list_apps(&self, device_id: &str) -> fdo::Result<String> {
        let session = self.require_session(device_id).await?;
        let apps = session.recent_apps().await.map_err(dbus_err)?;
        serde_json::to_string(&apps).map_err(dbus_err)
    }

    pub(super) async fn handle_send_files(
        &self,
        device_id: &str,
        paths: Vec<String>,
    ) -> fdo::Result<String> {
        let (session, local_name, display_name, expected_gen) = {
            let st = self.state.lock().await;
            let active = st.sessions.get(device_id).ok_or_else(|| {
                fdo::Error::Failed(format!("device `{device_id}` is not connected"))
            })?;
            let session = active.session.clone().ok_or_else(|| {
                fdo::Error::Failed(format!("device `{device_id}` is not connected"))
            })?;
            (
                session,
                active.local_device_name.clone(),
                active.live_display_name(),
                active.generation,
            )
        };
        let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        let task = MiShare::new(session, local_name).send_files(path_bufs);
        let transfer_id = uuid::Uuid::new_v4().simple().to_string();
        let mut fwd = self.spawn_transfer_forwarder(
            &task,
            device_id.to_owned(),
            display_name.clone(),
            transfer_id.clone(),
            "outgoing",
        );
        let task_for_wait = task.clone();
        {
            let mut st = self.state.lock().await;
            match st.sessions.get_mut(device_id) {
                Some(active) if active.generation == expected_gen => {
                    active.transfers.insert(transfer_id.clone(), task);
                }
                _ => {
                    task.cancel();
                    fwd.abort();
                    return Err(fdo::Error::Failed(format!(
                        "device `{device_id}` is not connected"
                    )));
                }
            }
        }
        let daemon = self.clone();
        let tid = transfer_id.clone();
        let dev_id = device_id.to_owned();
        tokio::spawn(async move {
            let _ = task_for_wait.wait().await;
            let final_ev = task_for_wait.state();
            drop(task_for_wait);
            let emitted_terminal =
                match tokio::time::timeout(Duration::from_millis(200), &mut fwd).await {
                    Ok(Ok(emitted)) => emitted,
                    Ok(Err(_)) => false,
                    Err(_) => {
                        fwd.abort();
                        false
                    }
                };
            if !emitted_terminal {
                daemon
                    .emit_transfer_signal(&dev_id, &display_name, &tid, "outgoing", &final_ev)
                    .await;
            }
            if let Some(active) = daemon.state.lock().await.sessions.get_mut(&dev_id) {
                active.transfers.remove(&tid);
            }
        });
        Ok(transfer_id)
    }

    pub(super) async fn handle_cancel_transfer(&self, transfer_id: &str) -> fdo::Result<()> {
        let task = self
            .state
            .lock()
            .await
            .sessions
            .values_mut()
            .find_map(|a| a.transfers.remove(transfer_id));
        if let Some(task) = task {
            task.cancel();
        }
        Ok(())
    }

    pub(super) async fn handle_get_relay_state(&self, device_id: &str) -> fdo::Result<String> {
        let monitor = self
            .state
            .lock()
            .await
            .sessions
            .get(device_id)
            .and_then(|a| a.relay.clone());
        let dto = match monitor {
            Some(monitor) => {
                let state = monitor.state();
                RelayStateDto {
                    device_id: device_id.to_owned(),
                    enabled: true,
                    app: state.app,
                    content: state.content,
                    channel_id: state.channel_id,
                    link_kind: state.link_kind.map(|k| format!("{k:?}")),
                }
            }
            None => RelayStateDto {
                device_id: device_id.to_owned(),
                ..Default::default()
            },
        };
        serde_json::to_string(&dto).map_err(dbus_err)
    }

    pub(super) async fn handle_open_relay(&self, device_id: &str) -> fdo::Result<String> {
        let monitor = self
            .state
            .lock()
            .await
            .sessions
            .get(device_id)
            .and_then(|a| a.relay.clone())
            .ok_or_else(|| {
                fdo::Error::Failed(format!("app relay is not enabled for `{device_id}`"))
            })?;
        let result = match monitor.open_external_content().await.map_err(dbus_err)? {
            Some(RelayOpened::External(target)) => RelayOpenResult::External { target },
            Some(RelayOpened::File(path)) => RelayOpenResult::File {
                path: path.display().to_string(),
            },
            Some(RelayOpened::App(_)) | None => {
                let app = monitor.state().app.ok_or_else(|| {
                    fdo::Error::Failed("no active app or content to relay from device".into())
                })?;
                if app.package.is_empty() {
                    return Err(fdo::Error::Failed(
                        "relay app package name is empty; cannot open app".into(),
                    ));
                }
                RelayOpenResult::App {
                    package: app.package,
                    name: app.name,
                }
            }
        };
        serde_json::to_string(&result).map_err(dbus_err)
    }

    pub(super) async fn handle_open_desktop(
        &self,
        device_id: &str,
    ) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_gen, device_name) = self.require_session_ctx(device_id).await?;
        let screen = session.open_desktop().await.map_err(dbus_err)?;
        self.open_screen_stream(device_id, &device_name, screen, None, expected_gen)
            .await
            .map_err(dbus_err)
    }

    pub(super) async fn handle_attach_screen(
        &self,
        device_id: &str,
    ) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_gen, device_name) = self.require_session_ctx(device_id).await?;
        let screen = session.attach_screen().await.map_err(dbus_err)?;
        self.open_screen_stream(device_id, &device_name, screen, None, expected_gen)
            .await
            .map_err(dbus_err)
    }

    pub(super) async fn handle_open_app(
        &self,
        device_id: &str,
        package: &str,
        width: u32,
        height: u32,
        density: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_gen, device_name) = self.require_session_ctx(device_id).await?;
        let opts = AppOptions {
            width: (width != 0).then_some(width),
            height: (height != 0).then_some(height),
            density: (density != 0).then_some(density),
            prefer_phone_ime: false,
        };
        let screen = session.open_app(package, opts).await.map_err(dbus_err)?;
        self.open_screen_stream(device_id, &device_name, screen, Some(package), expected_gen)
            .await
            .map_err(dbus_err)
    }

    pub(super) async fn handle_send_screen_input(
        &self,
        stream_id: &str,
        input_json: &str,
    ) -> fdo::Result<()> {
        let input: ScreenInputDto = serde_json::from_str(input_json)
            .map_err(|e| fdo::Error::InvalidArgs(format!("invalid input_json: {e}")))?;
        self.dispatch_screen_input(stream_id, input).await
    }

    pub(super) async fn handle_resize_app_screen(
        &self,
        stream_id: &str,
        width: u32,
        height: u32,
    ) -> fdo::Result<()> {
        let screen = self.find_screen(stream_id).await?;
        screen.resize_app(width, height).await.map_err(dbus_err)
    }

    pub(super) async fn handle_drop_files_to_screen(
        &self,
        stream_id: &str,
        paths: Vec<String>,
        x: i32,
        y: i32,
    ) -> fdo::Result<()> {
        let screen = self.find_screen(stream_id).await?;
        let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        screen.drop_files(path_bufs, x, y).await.map_err(dbus_err)?;
        Ok(())
    }

    pub(super) async fn handle_request_screen_keyframe(&self, stream_id: &str) -> fdo::Result<()> {
        let st = self.state.lock().await;
        let active = st
            .sessions
            .values()
            .find_map(|a| a.screens.get(stream_id))
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen stream".into()))?;
        if let Some(bridge) = &active.bridge {
            bridge.request_keyframe();
        }
        Ok(())
    }

    pub(super) async fn handle_open_camera(
        &self,
        device_id: &str,
        camera_id: u32,
        width: u32,
        height: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        self.open_camera_stream(device_id, camera_id, width, height)
            .await
    }

    pub(super) async fn require_calling(
        &self,
        device_id: &str,
    ) -> fdo::Result<hyperclix_core::calling::CallController> {
        self.state
            .lock()
            .await
            .sessions
            .get(device_id)
            .and_then(|a| a.calling.clone())
            .ok_or_else(|| {
                fdo::Error::Failed(format!(
                    "cross-device calling is not enabled for `{device_id}`"
                ))
            })
    }

    pub(super) async fn handle_get_active_calls(&self) -> fdo::Result<String> {
        let calls: Vec<ActiveCallDto> = self
            .state
            .lock()
            .await
            .sessions
            .iter()
            .filter_map(|(dev_id, active)| {
                active
                    .calling
                    .as_ref()
                    .and_then(|c| c.current())
                    .map(|snap| call_snapshot_to_dto(dev_id, &snap))
            })
            .collect();
        serde_json::to_string(&calls).map_err(dbus_err)
    }
}
