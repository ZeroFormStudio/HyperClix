//! Dual OS virtual camera host (rear + front) with on-demand phone camera streaming.
use crate::{
    i18n::Language,
    media::{DEFAULT_VIRTUAL_CAMERA_NAME, VirtualCameraTarget},
    sys::vcam::{VcamFormat, VirtualCamera},
};
use anyhow::Result;
use std::sync::{Arc, Mutex};
use tokio::{sync::mpsc, task::JoinHandle};

pub(crate) const REAR_CAMERA_ID: u32 = 0;
pub(crate) const FRONT_CAMERA_ID: u32 = 1;

/// Events delivered from OS virtual camera demand listeners and debounce timers into `AppState`.
#[derive(Debug)]
pub enum VcamEvent {
    Demand {
        session_id: String,
        camera_id: u32,
        active: bool,
    },
    Reconcile {
        session_id: String,
        seq: u64,
    },
    StreamClosed {
        session_id: String,
        media_id: String,
    },
}

/// UI-facing snapshot of a connected device's pre-registered dual virtual cameras.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DualVirtualCameraSnapshot {
    pub rear_name: String,
    pub front_name: String,
    pub width: u32,
    pub height: u32,
    pub rear_in_use: bool,
    pub front_in_use: bool,
    pub active_camera_id: Option<u32>,
}

/// Holds two pre-registered native OS virtual cameras (rear + front) for one connected phone.
pub(crate) struct DualVirtualCamera {
    rear: Arc<Mutex<VirtualCamera>>,
    front: Arc<Mutex<VirtualCamera>>,
    rear_name: String,
    front_name: String,
    width: u32,
    height: u32,
    rear_demanded: bool,
    front_demanded: bool,
    last_demanded: Option<u32>,
    pub(crate) active_camera_id: Option<u32>,
    pub(crate) active_media_id: Option<String>,
    pub(crate) debounce_seq: u64,
    debounce_task: Option<JoinHandle<()>>,
    forwarder: JoinHandle<()>,
}

impl DualVirtualCamera {
    pub(crate) async fn register(
        session_id: String,
        device_name: &str,
        custom_prefix: &str,
        width: u32,
        height: u32,
        lang: Language,
        events: mpsc::UnboundedSender<VcamEvent>,
    ) -> Result<Self> {
        let base = if !custom_prefix.trim().is_empty() {
            custom_prefix.trim().to_owned()
        } else if !device_name.trim().is_empty() {
            format!("HyperClix · {}", device_name.trim())
        } else {
            DEFAULT_VIRTUAL_CAMERA_NAME.to_owned()
        };
        let rear_name = format!("{base} ({})", lang.text("camera.rear"));
        let front_name = format!("{base} ({})", lang.text("camera.front"));
        let (rear_tx, mut rear_rx) = mpsc::unbounded_channel::<bool>();
        let (front_tx, mut front_rx) = mpsc::unbounded_channel::<bool>();

        let rn = rear_name.clone();
        let fn_ = front_name.clone();
        let (rear_cam, front_cam) = tokio::task::spawn_blocking(move || -> Result<_> {
            let rear = VirtualCamera::new_with_demand(
                &VirtualCameraTarget::Native { name: rn },
                width,
                height,
                VcamFormat::Nv12,
                Some(rear_tx),
            )?;
            let front = VirtualCamera::new_with_demand(
                &VirtualCameraTarget::Native { name: fn_ },
                width,
                height,
                VcamFormat::Nv12,
                Some(front_tx),
            )?;
            Ok((rear, front))
        })
        .await??;

        let forwarder = tokio::spawn(async move {
            loop {
                tokio::select! {
                    Some(active) = rear_rx.recv() => {
                        if events.send(VcamEvent::Demand {
                            session_id: session_id.clone(),
                            camera_id: REAR_CAMERA_ID,
                            active,
                        }).is_err() {
                            break;
                        }
                    }
                    Some(active) = front_rx.recv() => {
                        if events.send(VcamEvent::Demand {
                            session_id: session_id.clone(),
                            camera_id: FRONT_CAMERA_ID,
                            active,
                        }).is_err() {
                            break;
                        }
                    }
                    else => break,
                }
            }
        });

        Ok(Self {
            rear: Arc::new(Mutex::new(rear_cam)),
            front: Arc::new(Mutex::new(front_cam)),
            rear_name,
            front_name,
            width,
            height,
            rear_demanded: false,
            front_demanded: false,
            last_demanded: None,
            active_camera_id: None,
            active_media_id: None,
            debounce_seq: 0,
            debounce_task: None,
            forwarder,
        })
    }

    pub(crate) fn width(&self) -> u32 {
        self.width
    }

    pub(crate) fn height(&self) -> u32 {
        self.height
    }

    pub(crate) fn sink(&self, camera_id: u32) -> Arc<Mutex<VirtualCamera>> {
        if camera_id == FRONT_CAMERA_ID {
            Arc::clone(&self.front)
        } else {
            Arc::clone(&self.rear)
        }
    }

    pub(crate) fn clear_sink(&self, camera_id: u32) {
        let sink = self.sink(camera_id);
        sink.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn clear_all(&self) {
        self.rear.lock().unwrap_or_else(|e| e.into_inner()).clear();
        self.front.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }

    pub(crate) fn note_demand(&mut self, camera_id: u32, active: bool) {
        if camera_id == FRONT_CAMERA_ID {
            self.front_demanded = active;
        } else {
            self.rear_demanded = active;
        }
        if active {
            self.last_demanded = Some(camera_id);
        }
    }

    pub(crate) fn desired_camera(&self) -> Option<u32> {
        match (self.rear_demanded, self.front_demanded) {
            (true, true) => self.last_demanded.or(Some(REAR_CAMERA_ID)),
            (true, false) => Some(REAR_CAMERA_ID),
            (false, true) => Some(FRONT_CAMERA_ID),
            (false, false) => None,
        }
    }

    pub(crate) fn schedule_reconcile(
        &mut self,
        session_id: String,
        delay: std::time::Duration,
        events: mpsc::UnboundedSender<VcamEvent>,
    ) {
        if let Some(prev) = self.debounce_task.take() {
            prev.abort();
        }
        self.debounce_seq = self.debounce_seq.wrapping_add(1);
        let seq = self.debounce_seq;
        self.debounce_task = Some(tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let _ = events.send(VcamEvent::Reconcile { session_id, seq });
        }));
    }

    pub(crate) fn cancel_reconcile(&mut self) {
        if let Some(prev) = self.debounce_task.take() {
            prev.abort();
        }
        self.debounce_seq = self.debounce_seq.wrapping_add(1);
    }

    pub(crate) fn snapshot(&self) -> DualVirtualCameraSnapshot {
        DualVirtualCameraSnapshot {
            rear_name: self.rear_name.clone(),
            front_name: self.front_name.clone(),
            width: self.width,
            height: self.height,
            rear_in_use: self.active_camera_id == Some(REAR_CAMERA_ID) || self.rear_demanded,
            front_in_use: self.active_camera_id == Some(FRONT_CAMERA_ID) || self.front_demanded,
            active_camera_id: self.active_camera_id,
        }
    }
}

impl Drop for DualVirtualCamera {
    fn drop(&mut self) {
        if let Some(task) = self.debounce_task.take() {
            task.abort();
        }
        self.forwarder.abort();
    }
}
