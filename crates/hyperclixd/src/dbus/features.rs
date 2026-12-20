//! D-Bus clipboard, MiShare transfer, relay, app, screen, and camera handlers.

use crate::{
    account::dbus_err,
    clipboard_bridge::now_epoch_ms,
    state::{HyperClixDaemon, transfer_event_to_dto},
};
use hyperclix_core::{
    desktop::AppOptions,
    mishare::{MiShare, TransferEvent},
    relay::RelayOpened,
};
use hyperclix_ipc::{
    ClipboardContentDto, ClipboardHistoryEntry, RelayOpenResult, RelayStateDto, ScreenInputDto,
};
use std::{path::PathBuf, time::Duration};
use zbus::{fdo, zvariant::OwnedFd};

impl HyperClixDaemon {
    pub(super) async fn handle_send_clipboard_text(&self, text: &str) -> fdo::Result<()> {
        let clip = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.clipboard.clone())
            .ok_or_else(|| fdo::Error::Failed("clipboard sync is not enabled".into()))?;
        clip.send_text(text).await.map_err(dbus_err)?;
        self.record_clipboard_entry(ClipboardHistoryEntry {
            direction: "outgoing".into(),
            timestamp_ms: now_epoch_ms(),
            content: ClipboardContentDto {
                text: Some(text.to_owned()),
                ..Default::default()
            },
        })
        .await;
        Ok(())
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

    pub(super) async fn handle_list_apps(&self) -> fdo::Result<String> {
        let session = self.require_session().await?;
        let apps = session.recent_apps().await.map_err(dbus_err)?;
        serde_json::to_string(&apps).map_err(dbus_err)
    }

    pub(super) async fn handle_send_files(&self, paths: Vec<String>) -> fdo::Result<String> {
        let (session, name, expected_session_id) = {
            let st = self.state.lock().await;
            let active = st
                .active
                .as_ref()
                .ok_or_else(|| fdo::Error::Failed("not connected to phone".into()))?;
            let session = active
                .session
                .clone()
                .ok_or_else(|| fdo::Error::Failed("not connected to phone".into()))?;
            (session, active.device_name.clone(), st.session_id)
        };
        let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        let share = MiShare::new(session, name);
        let task = share.send_files(path_bufs);
        let transfer_id = uuid::Uuid::new_v4().simple().to_string();
        let mut rx = task.subscribe();
        let task_for_state = task.clone();
        {
            let mut st = self.state.lock().await;
            let session_id = st.session_id;
            match st.active.as_mut() {
                Some(active) if session_id == expected_session_id => {
                    active.transfers.insert(transfer_id.clone(), task);
                }
                _ => {
                    task.cancel();
                    return Err(fdo::Error::Failed("not connected to phone".into()));
                }
            }
        }
        let daemon = self.clone();
        let tid = transfer_id.clone();
        tokio::spawn(async move {
            let mut wait_done = Box::pin(async move {
                let _ = task_for_state.wait().await;
                task_for_state.state()
            });
            loop {
                tokio::select! {
                    biased;
                    ev = rx.recv() => match ev {
                        Ok(ev) => {
                            let done = matches!(
                                ev,
                                TransferEvent::Complete(_)
                                    | TransferEvent::Cancelled
                                    | TransferEvent::Failed(_)
                            );
                            if let Ok(json) = serde_json::to_string(&transfer_event_to_dto(&ev))
                                && let Some(em) = daemon.emitter()
                            {
                                let _ = HyperClixDaemon::transfer_event(&em, &json).await;
                            }
                            if done {
                                break;
                            }
                        }
                        Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                        Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                    },
                    final_ev = &mut wait_done => {
                        let mut emitted_terminal = false;
                        let deadline = tokio::time::Instant::now() + Duration::from_millis(200);
                        loop {
                            match tokio::time::timeout_at(deadline, rx.recv()).await {
                                Ok(Ok(ev)) => {
                                    let done = matches!(
                                        ev,
                                        TransferEvent::Complete(_)
                                            | TransferEvent::Cancelled
                                            | TransferEvent::Failed(_)
                                    );
                                    if let Ok(json) =
                                        serde_json::to_string(&transfer_event_to_dto(&ev))
                                        && let Some(em) = daemon.emitter()
                                    {
                                        let _ = HyperClixDaemon::transfer_event(&em, &json).await;
                                    }
                                    if done {
                                        emitted_terminal = true;
                                        break;
                                    }
                                }
                                Ok(Err(tokio::sync::broadcast::error::RecvError::Lagged(_))) => {
                                    continue;
                                }
                                Ok(Err(tokio::sync::broadcast::error::RecvError::Closed))
                                | Err(_) => break,
                            }
                        }
                        if !emitted_terminal
                            && let Ok(json) =
                                serde_json::to_string(&transfer_event_to_dto(&final_ev))
                            && let Some(em) = daemon.emitter()
                        {
                            let _ = HyperClixDaemon::transfer_event(&em, &json).await;
                        }
                        break;
                    }
                }
            }
            if let Some(active) = daemon.state.lock().await.active.as_mut() {
                active.transfers.remove(&tid);
            }
        });
        Ok(transfer_id)
    }

    pub(super) async fn handle_cancel_transfer(&self, transfer_id: &str) -> fdo::Result<()> {
        if let Some(task) = self
            .state
            .lock()
            .await
            .active
            .as_mut()
            .and_then(|a| a.transfers.remove(transfer_id))
        {
            task.cancel();
        }
        Ok(())
    }

    pub(super) async fn handle_get_relay_state(&self) -> fdo::Result<String> {
        let monitor = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.relay.clone());
        let dto = match monitor {
            Some(monitor) => {
                let state = monitor.state();
                RelayStateDto {
                    enabled: true,
                    app: state.app,
                    content: state.content,
                    channel_id: state.channel_id,
                    link_kind: state.link_kind.map(|k| format!("{k:?}")),
                }
            }
            None => RelayStateDto::default(),
        };
        serde_json::to_string(&dto).map_err(dbus_err)
    }

    pub(super) async fn handle_open_relay(&self) -> fdo::Result<String> {
        let monitor = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.relay.clone())
            .ok_or_else(|| fdo::Error::Failed("app relay is not enabled".into()))?;
        let result = match monitor.open_external_content().await.map_err(dbus_err)? {
            Some(RelayOpened::External(target)) => RelayOpenResult::External { target },
            Some(RelayOpened::File(path)) => RelayOpenResult::File {
                path: path.display().to_string(),
            },
            Some(RelayOpened::App(_)) | None => {
                let app = monitor.state().app.ok_or_else(|| {
                    fdo::Error::Failed("no active app or content to relay from phone".into())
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

    pub(super) async fn handle_open_desktop(&self) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_session_id) = self.require_session_with_id().await?;
        let screen = session.open_desktop().await.map_err(dbus_err)?;
        self.open_screen_stream(screen, None, expected_session_id)
            .await
            .map_err(dbus_err)
    }

    pub(super) async fn handle_attach_screen(&self) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_session_id) = self.require_session_with_id().await?;
        let screen = session.attach_screen().await.map_err(dbus_err)?;
        self.open_screen_stream(screen, None, expected_session_id)
            .await
            .map_err(dbus_err)
    }

    pub(super) async fn handle_open_app(
        &self,
        package: &str,
        width: u32,
        height: u32,
        density: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        let (session, expected_session_id) = self.require_session_with_id().await?;
        let opts = AppOptions {
            width: (width != 0).then_some(width),
            height: (height != 0).then_some(height),
            density: (density != 0).then_some(density),
            prefer_phone_ime: false,
        };
        let screen = session.open_app(package, opts).await.map_err(dbus_err)?;
        self.open_screen_stream(screen, Some(package), expected_session_id)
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
        let screen = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.screens.get(stream_id))
            .map(|a| a.screen.clone())
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen stream".into()))?;
        screen.resize_app(width, height).await.map_err(dbus_err)
    }

    pub(super) async fn handle_drop_files_to_screen(
        &self,
        stream_id: &str,
        paths: Vec<String>,
        x: i32,
        y: i32,
    ) -> fdo::Result<()> {
        let screen = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.screens.get(stream_id))
            .map(|a| a.screen.clone())
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen stream".into()))?;
        let path_bufs: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        screen.drop_files(path_bufs, x, y).await.map_err(dbus_err)?;
        Ok(())
    }

    pub(super) async fn handle_request_screen_keyframe(&self, stream_id: &str) -> fdo::Result<()> {
        let st = self.state.lock().await;
        let active = st
            .active
            .as_ref()
            .and_then(|a| a.screens.get(stream_id))
            .ok_or_else(|| fdo::Error::InvalidArgs("unknown screen stream".into()))?;
        if let Some(bridge) = &active.bridge {
            bridge.request_keyframe();
        }
        Ok(())
    }

    pub(super) async fn handle_open_camera(
        &self,
        camera_id: u32,
        width: u32,
        height: u32,
    ) -> fdo::Result<(String, OwnedFd)> {
        self.open_camera_stream(camera_id, width, height).await
    }

    pub(super) async fn require_calling(&self) -> fdo::Result<hyperclix_core::calling::CallController> {
        self.state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.calling.clone())
            .ok_or_else(|| fdo::Error::Failed("cross-device calling is not enabled".into()))
    }

    pub(super) async fn handle_get_active_call(&self) -> fdo::Result<String> {
        let dto = self
            .state
            .lock()
            .await
            .active
            .as_ref()
            .and_then(|a| a.calling.as_ref())
            .and_then(|c| c.current())
            .map(|snap| crate::state::call_snapshot_to_dto(&snap));
        serde_json::to_string(&dto).map_err(dbus_err)
    }
}
