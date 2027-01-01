//! System media controls follow the active handoff, independently of the GPUI window.
#[cfg(target_os = "linux")]
#[path = "linux.rs"]
mod platform;
#[cfg(target_os = "windows")]
#[path = "windows.rs"]
mod platform;

use crate::actor::UiCommand;
use anyhow::Result;
use hyperclix_core::AudioHandoffSnapshot;
use hyperclix_proto::messages::audio_control::PlaybackAction;
use tokio::sync::mpsc::UnboundedSender;

struct Target {
    session_id: String,
    commands: UnboundedSender<UiCommand>,
}

impl Target {
    fn control(&self, action: PlaybackAction) {
        let _ = self.commands.send(UiCommand::ControlAudioHandoff {
            session_id: self.session_id.clone(),
            action,
        });
    }

    fn stop(&self) {
        let _ = self.commands.send(UiCommand::StopAudioHandoffPlayback {
            session_id: self.session_id.clone(),
        });
    }
}

pub(crate) struct MediaControls {
    commands: UnboundedSender<UiCommand>,
    active: Option<(String, platform::Player)>,
}

impl MediaControls {
    pub fn new(commands: UnboundedSender<UiCommand>) -> Self {
        Self {
            commands,
            active: None,
        }
    }

    pub async fn sync(&mut self, current: Option<(&str, &AudioHandoffSnapshot)>) -> Result<()> {
        if let Some((id, player)) = &mut self.active
            && let Some((session_id, state)) = current
            && id == session_id
        {
            return player.update(state).await;
        }
        if let Some((_, player)) = self.active.take() {
            player.close().await?;
        }
        if let Some((session_id, state)) = current {
            let target = Target {
                session_id: session_id.to_owned(),
                commands: self.commands.clone(),
            };
            self.active = Some((
                session_id.to_owned(),
                platform::Player::start(target, state).await?,
            ));
        }
        Ok(())
    }
}
