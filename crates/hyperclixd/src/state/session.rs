//! Session lifecycle, MiShare receive loop, and resource teardown.

use super::{ActiveSession, DaemonState, HyperClixDaemon, ReceiveSettings};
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

impl HyperClixDaemon {
    pub(crate) async fn attach_session(
        &self,
        session: Session,
        device_name: String,
        cancelled: Option<&watch::Receiver<bool>>,
        connect_seq: Option<u64>,
    ) -> anyhow::Result<SessionSummary> {
        // A reconnect from the same peer replaces its previous session instead of
        // adding a duplicate row to the device list.
        let peer = session.peer_short_id();
        let duplicate = {
            let st = self.state.lock().await;
            st.sessions
                .iter()
                .find(|(_, active)| {
                    active
                        .session
                        .as_ref()
                        .is_some_and(|s| s.peer_short_id() == peer)
                })
                .map(|(id, _)| *id)
        };
        if let Some(id) = duplicate
            && let Some(prev) = self.state.lock().await.take_session_if(Some(id))
        {
            prev.close().await;
        }

        let rejected = {
            let mut st = self.state.lock().await;
            if is_connect_cancelled(cancelled, connect_seq, st.connect_seq) {
                Some(session)
            } else {
                let id = st.next_session_id();
                let watcher = self.spawn_session_watcher(&session, id);
                let (recv_stop, recv_stopped) = watch::channel(false);
                self.spawn_mishare_receiver(
                    session.clone(),
                    device_name.clone(),
                    st.receive.subscribe(),
                    recv_stopped,
                );
                st.sessions
                    .insert(id, ActiveSession::new(session, device_name, recv_stop, watcher));
                // The device that just connected becomes the one the feature
                // views operate on.
                st.selected = Some(id);
                None
            }
        };
        if let Some(session) = rejected {
            let _ = session.close().await;
            return Err(anyhow::anyhow!("connection cancelled"));
        }
        let summary = self.build_session_summary().await;
        self.emit_session_state().await;
        Ok(summary)
    }

    fn spawn_session_watcher(&self, session: &Session, my_session_id: u64) -> AbortHandle {
        let daemon = self.clone();
        let mut events = session.events();
        tokio::spawn(async move {
            loop {
                match events.recv().await {
                    Ok(SessionEvent::State(_)) => daemon.emit_session_state().await,
                    Ok(SessionEvent::Phase(phase)) => daemon.emit_phase(&phase).await,
                    Ok(SessionEvent::Disconnected(reason)) => {
                        if daemon.state.lock().await.sessions.contains_key(&my_session_id) {
                            daemon
                                .emit_error(&format!("session disconnected: {reason}"))
                                .await;
                            let d = daemon.clone();
                            tokio::spawn(async move {
                                d.teardown_session_if(Some(my_session_id)).await;
                            });
                        }
                        break;
                    }
                    Ok(_) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
        .abort_handle()
    }

    fn spawn_mishare_receiver(
        &self,
        session: Session,
        device_name: String,
        mut receive_rx: watch::Receiver<ReceiveSettings>,
        mut stop_rx: watch::Receiver<bool>,
    ) {
        let daemon = self.clone();
        tokio::spawn(async move {
            let mut events = session.events();
            while !*stop_rx.borrow()
                && daemon
                    .run_one_receive(
                        &session,
                        &device_name,
                        &mut receive_rx,
                        &mut stop_rx,
                        &mut events,
                    )
                    .await
            {}
        });
    }

    async fn run_one_receive(
        &self,
        session: &Session,
        device_name: &str,
        receive_rx: &mut watch::Receiver<ReceiveSettings>,
        stop_rx: &mut watch::Receiver<bool>,
        events: &mut tokio::sync::broadcast::Receiver<SessionEvent>,
    ) -> bool {
        let settings = receive_rx.borrow_and_update().clone();
        let received_base_dir = settings.dir.clone();
        let _ = tokio::fs::create_dir_all(&settings.dir).await;
        let transfer = MiShare::new(session.clone(), device_name.to_owned())
            .receive_files_with_mode(settings.dir, settings.flat);
        let mut fwd = self.spawn_transfer_forwarder(&transfer);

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
        if !emitted_terminal
            && is_terminal_transfer(&final_state)
            && let Ok(json) = serde_json::to_string(&transfer_event_to_dto(&final_state))
            && let Some(em) = self.emitter()
        {
            let _ = HyperClixDaemon::transfer_event(&em, &json).await;
        }
        if let TransferEvent::Complete(summary) = final_state {
            let (enabled, locale) = {
                let st = self.state.lock().await;
                (st.notify_on_receive, st.language.clone())
            };
            if enabled {
                crate::notify::spawn_files_received(
                    self.bus.clone(),
                    locale,
                    summary,
                    received_base_dir,
                );
            }
        } else if matches!(final_state, TransferEvent::Failed(_)) {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        true
    }

    fn spawn_transfer_forwarder(&self, transfer: &TransferTask) -> tokio::task::JoinHandle<bool> {
        let mut t_events = transfer.subscribe();
        let daemon = self.clone();
        tokio::spawn(async move {
            loop {
                match t_events.recv().await {
                    Ok(ev) => {
                        let terminal = is_terminal_transfer(&ev);
                        if let Ok(json) = serde_json::to_string(&transfer_event_to_dto(&ev))
                            && let Some(em) = daemon.emitter()
                        {
                            let _ = HyperClixDaemon::transfer_event(&em, &json).await;
                        }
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
        expected_id: Option<u64>,
    ) -> bool {
        let Some(active) = state.lock().await.take_session_if(expected_id) else {
            return false;
        };
        active.close().await;
        true
    }

    pub(crate) async fn teardown_session_if(&self, expected_id: Option<u64>) {
        if Self::teardown_state_if(&self.state, expected_id).await {
            self.emit_session_state().await;
        }
    }
}

fn is_connect_cancelled(
    cancelled: Option<&watch::Receiver<bool>>,
    connect_seq: Option<u64>,
    current_seq: u64,
) -> bool {
    cancelled.is_some_and(|c| *c.borrow()) || connect_seq.is_some_and(|seq| current_seq != seq)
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

async fn cancel_transfer_and_abort(
    transfer: &TransferTask,
    fwd: &tokio::task::JoinHandle<bool>,
) {
    transfer.cancel();
    let _ = transfer.wait().await;
    fwd.abort();
}
