//! Per-device session lifecycle, MiShare receive loop, and resource teardown.

use super::{ActiveSession, ActiveSessionInit, DaemonState, HyperClixDaemon, ReceiveSettings};
use hyperclix_core::{
    Session, SessionEvent,
    mishare::{FileInfo, MiShare, TransferEvent, TransferTask, TransferredFile},
};
use hyperclix_ipc::{
    SessionSummary, TransferEventDto, TransferFileInfoDto, TransferSummaryDto, TransferredFileDto,
};
use std::time::Duration;
use tokio::{
    sync::{Mutex, watch},
    task::AbortHandle,
};

struct ReceiveTarget<'a> {
    session: &'a Session,
    device_id: &'a str,
    device_name: &'a str,
    local_device_name: &'a str,
}

impl HyperClixDaemon {
    pub(crate) async fn attach_session(
        &self,
        session: Session,
        local_device_name: String,
        ble_address: Option<String>,
        cancelled: Option<&watch::Receiver<bool>>,
        target_key: Option<&str>,
        connect_seq: Option<u64>,
    ) -> anyhow::Result<SessionSummary> {
        let device_id = session.peer_device_id();
        let (prev_session, hub) = {
            let mut st = self.state.lock().await;
            if is_connect_cancelled(cancelled, target_key, connect_seq, &st) {
                drop(st);
                let _ = session.close().await;
                return Err(anyhow::anyhow!("connection cancelled"));
            }
            // Deduplicate: replace only an existing session for the same physical device_id.
            let prev = st.take_session_if(&device_id, None);
            (prev, st.clipboard_hub.clone())
        };
        if let Some(prev) = prev_session {
            prev.close(hub.as_ref()).await;
        }

        let rejected = {
            let mut st = self.state.lock().await;
            if is_connect_cancelled(cancelled, target_key, connect_seq, &st) {
                Some(session)
            } else {
                let generation = st.alloc_generation();
                let watcher = self.spawn_session_watcher(&session, device_id.clone(), generation);
                let (recv_stop, recv_stopped) = watch::channel(false);
                let display_name = session.peer_display_name();
                self.spawn_mishare_receiver(
                    session.clone(),
                    device_id.clone(),
                    display_name,
                    local_device_name.clone(),
                    st.receive.subscribe(),
                    recv_stopped,
                );
                if let Some(ref new_ble) = ble_address {
                    let account_id = session.account().account_key();
                    for saved in &mut st.settings.known_devices {
                        if saved.account_id == account_id
                            && saved.device_id.eq_ignore_ascii_case(&device_id)
                            && saved.ble_address.as_deref() != Some(new_ble.as_str())
                        {
                            saved.ble_address = Some(new_ble.clone());
                        }
                    }
                }
                st.sessions.insert(
                    device_id.clone(),
                    ActiveSession::new(ActiveSessionInit {
                        device_id: device_id.clone(),
                        generation,
                        session,
                        local_device_name,
                        ble_address,
                        receiver_stop: recv_stop,
                        session_watcher: watcher,
                    }),
                );
                None
            }
        };
        if let Some(session) = rejected {
            let _ = session.close().await;
            return Err(anyhow::anyhow!("connection cancelled"));
        }
        self.emit_sessions_state().await;
        self.state
            .lock()
            .await
            .sessions
            .get(&device_id)
            .and_then(ActiveSession::summary)
            .ok_or_else(|| anyhow::anyhow!("session detached immediately after attach"))
    }

    fn spawn_session_watcher(
        &self,
        session: &Session,
        device_id: String,
        my_generation: u64,
    ) -> AbortHandle {
        let daemon = self.clone();
        let mut events = session.events();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::State(_)) => daemon.emit_sessions_state().await,
                    Ok(SessionEvent::Phase(phase)) => daemon.emit_phase(&phase),
                    Ok(SessionEvent::Disconnected(reason)) => {
                        let still_current = daemon
                            .state
                            .lock()
                            .await
                            .sessions
                            .get(&device_id)
                            .is_some_and(|a| a.generation == my_generation);
                        if still_current {
                            daemon
                                .emit_error(
                                    Some(&device_id),
                                    &format!("session disconnected: {reason}"),
                                )
                                .await;
                            let d = daemon.clone();
                            let dev = device_id.clone();
                            tokio::spawn(async move {
                                d.teardown_session_if(&dev, Some(my_generation)).await;
                            });
                        }
                        break;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        let d = daemon.clone();
                        let dev = device_id.clone();
                        tokio::spawn(async move {
                            d.teardown_session_if(&dev, Some(my_generation)).await;
                        });
                        break;
                    }
                }
            }
        })
        .abort_handle()
    }

    fn spawn_mishare_receiver(
        &self,
        session: Session,
        device_id: String,
        device_name: String,
        local_device_name: String,
        mut receive_rx: watch::Receiver<ReceiveSettings>,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let daemon = self.clone();
        tokio::spawn(async move {
            let mut events = session.events();
            let target = ReceiveTarget {
                session: &session,
                device_id: &device_id,
                device_name: &device_name,
                local_device_name: &local_device_name,
            };
            while !*stop_rx.borrow()
                && daemon
                    .run_one_receive(&target, &mut receive_rx, &mut stop_rx, &mut events)
                    .await
            {}
        });
    }

    async fn run_one_receive(
        &self,
        target: &ReceiveTarget<'_>,
        receive_rx: &mut watch::Receiver<ReceiveSettings>,
        stop_rx: &mut watch::Receiver<bool>,
        events: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
    ) -> bool {
        let session = target.session;
        let device_id = target.device_id;
        let device_name = target.device_name;
        let local_device_name = target.local_device_name;
        let settings = receive_rx.borrow_and_update().clone();
        let received_base_dir = settings.dir.clone();
        let _ = tokio::fs::create_dir_all(&settings.dir).await;
        let transfer_id = uuid::Uuid::new_v4().simple().to_string();
        let transfer = MiShare::new(session.clone(), local_device_name.to_owned())
            .receive_files(settings.dir, settings.flat);
        let live_name = {
            let n = session.peer_display_name();
            if n.is_empty() {
                device_name.to_owned()
            } else {
                n
            }
        };
        let mut fwd = self.spawn_transfer_forwarder(
            &transfer,
            device_id.to_owned(),
            live_name.clone(),
            transfer_id.clone(),
            "incoming",
        );

        let final_state = loop {
            tokio::select! {
                _ = stop_rx.changed() => {
                    cancel_transfer_and_abort(&transfer, &fwd).await;
                    return false;
                }
                Ok(()) = receive_rx.changed() => {
                    if matches!(
                        transfer.state(),
                        TransferEvent::WaitingForIncoming | TransferEvent::Preparing
                    ) {
                        cancel_transfer_and_abort(&transfer, &fwd).await;
                        return true;
                    }
                }
                ev = events.recv() => match ev {
                    Ok(SessionEvent::Disconnected(_))
                    | Err(tokio::sync::broadcast::error::RecvError::Closed) => {
                        cancel_transfer_and_abort(&transfer, &fwd).await;
                        return false;
                    }
                    _ => {}
                },
                _ = transfer.wait() => break transfer.state(),
            }
        };
        drop(transfer);

        let emitted_terminal =
            match tokio::time::timeout(Duration::from_millis(500), &mut fwd).await {
                Ok(Ok(emitted)) => emitted,
                Ok(Err(_)) => false,
                Err(_) => {
                    fwd.abort();
                    false
                }
            };
        if !emitted_terminal && is_terminal_transfer(&final_state) {
            self.emit_transfer_signal(
                device_id,
                &live_name,
                &transfer_id,
                "incoming",
                &final_state,
            )
            .await;
        }
        if let TransferEvent::Complete(summary) = final_state {
            let (enabled, locale) = {
                let st = self.state.lock().await;
                (st.settings.notify_on_receive, st.language.clone())
            };
            if enabled {
                crate::notify::spawn_files_received(
                    self.bus.clone(),
                    locale,
                    live_name,
                    summary,
                    received_base_dir,
                );
            }
        } else if matches!(final_state, TransferEvent::Failed(_)) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        true
    }

    pub(crate) fn spawn_transfer_forwarder(
        &self,
        transfer: &TransferTask,
        device_id: String,
        device_name: String,
        transfer_id: String,
        direction: &'static str,
    ) -> tokio::task::JoinHandle<bool> {
        let mut t_events = transfer.subscribe();
        let daemon = self.clone();
        tokio::spawn(async move {
            loop {
                match t_events.recv().await {
                    Ok(ev) => {
                        let terminal = is_terminal_transfer(&ev);
                        daemon
                            .emit_transfer_signal(
                                &device_id,
                                &device_name,
                                &transfer_id,
                                direction,
                                &ev,
                            )
                            .await;
                        if terminal {
                            return true;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return false,
                }
            }
        })
    }

    pub(crate) async fn teardown_state_if(
        state: &Mutex<DaemonState>,
        device_id: &str,
        expected_gen: Option<u64>,
    ) -> bool {
        let (active, hub) = {
            let mut st = state.lock().await;
            let Some(active) = st.take_session_if(device_id, expected_gen) else {
                return false;
            };
            (active, st.clipboard_hub.clone())
        };
        active.close(hub.as_ref()).await;
        true
    }

    pub(crate) async fn teardown_session_if(&self, device_id: &str, expected_gen: Option<u64>) {
        if Self::teardown_state_if(&self.state, device_id, expected_gen).await {
            self.emit_call_state(device_id, None).await;
            self.emit_sessions_state().await;
        }
    }

    pub(crate) async fn teardown_all_sessions(&self) {
        let (sessions, hub) = {
            let mut st = self.state.lock().await;
            (st.take_all_sessions(), st.clipboard_hub.clone())
        };
        if sessions.is_empty() {
            return;
        }
        let device_ids: Vec<String> = sessions.iter().map(|s| s.device_id.clone()).collect();
        for active in sessions {
            active.close(hub.as_ref()).await;
        }
        for device_id in device_ids {
            self.emit_call_state(&device_id, None).await;
        }
        self.emit_sessions_state().await;
    }
}

fn is_connect_cancelled(
    cancelled: Option<&watch::Receiver<bool>>,
    target_key: Option<&str>,
    connect_seq: Option<u64>,
    state: &DaemonState,
) -> bool {
    if cancelled.is_some_and(|c| *c.borrow()) {
        return true;
    }
    if let (Some(key), Some(seq)) = (target_key, connect_seq) {
        return !state
            .pending_connects
            .get(key)
            .is_some_and(|pending| pending.seq == seq);
    }
    false
}

pub(crate) fn transfer_event_to_dto(ev: &TransferEvent) -> TransferEventDto {
    let map_info = |info: &FileInfo| TransferFileInfoDto {
        name: info.name.clone(),
        size: info.size,
        id: info.id.clone(),
        hash: info.hash.clone(),
        mime_type: info.mime_type.clone(),
    };
    let map_file = |file: &TransferredFile| TransferredFileDto {
        info: map_info(&file.info),
        path: file.path.display().to_string(),
    };
    match ev {
        TransferEvent::Preparing => TransferEventDto::Preparing,
        TransferEvent::WaitingForIncoming => TransferEventDto::WaitingForIncoming,
        TransferEvent::WaitingForPhone => TransferEventDto::WaitingForPhone,
        TransferEvent::Offer(files) => TransferEventDto::Offer {
            files: files.iter().map(map_info).collect(),
        },
        TransferEvent::Progress {
            filename,
            transferred,
            total,
            file_index,
            file_count,
        } => TransferEventDto::Progress {
            filename: filename.clone(),
            transferred: *transferred,
            total: *total,
            file_index: *file_index,
            file_count: *file_count,
        },
        TransferEvent::FileComplete(file) => TransferEventDto::FileComplete {
            file: map_file(file),
        },
        TransferEvent::Complete(summary) => TransferEventDto::Complete {
            summary: TransferSummaryDto {
                files: summary.files.iter().map(map_file).collect(),
                bytes: summary.bytes,
            },
        },
        TransferEvent::Cancelled => TransferEventDto::Cancelled,
        TransferEvent::Failed(error) => TransferEventDto::Failed {
            error: error.clone(),
        },
    }
}

fn is_terminal_transfer(ev: &TransferEvent) -> bool {
    matches!(
        ev,
        TransferEvent::Complete(_) | TransferEvent::Cancelled | TransferEvent::Failed(_)
    )
}

async fn cancel_transfer_and_abort(transfer: &TransferTask, fwd: &tokio::task::JoinHandle<bool>) {
    transfer.cancel();
    let _ = transfer.wait().await;
    fwd.abort();
}
