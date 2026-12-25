use std::sync::Mutex;

use prost::Message as _;
use serde::{Deserialize, Serialize};

use super::{
    ScreenEvent,
    screen::{Screen, ScreenKey, ScreenRegistry},
};
use crate::{
    Result,
    protocol::messages::mirror::{AudioFocusMsg, TYPE_AUDIO_FOCUS, audio_focus_sync},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AudioFocus {
    pub screen_id: u32,
    pub muted: bool,
    pub channel_type: u32,
    pub focus_gain: u32,
    pub usage: u32,
    pub package_name: String,
    pub client_id: String,
}

pub(super) fn receive(
    message_type: u8,
    payload: &[u8],
    screen_id: Option<u32>,
    package: Option<&str>,
    registry: &ScreenRegistry,
    focus_state: &Mutex<Option<AudioFocus>>,
) -> Result<Option<ScreenEvent>> {
    if message_type != TYPE_AUDIO_FOCUS {
        return Ok(None);
    }
    let message = AudioFocusMsg::decode(payload)?;
    if message.update_flag() != 0 {
        return Ok(None);
    }
    let Some(screen_id) = screen_id else {
        return Ok(None);
    };
    let muted = message.muted();
    let channel_type = message.channel_type();
    let focus_gain = message.focus_gain();
    let usage = message.usage();
    let msg_screen_id = message.screen_id;
    let package_name = message.package_name.unwrap_or_default();
    let client_id = message.client_id.unwrap_or_default();
    let matches = if let Some(id) = msg_screen_id {
        id == screen_id
    } else {
        match package {
            Some(name) => name == package_name,
            None => !registry
                .active
                .lock()
                .unwrap()
                .contains(&ScreenKey::App(package_name.clone())),
        }
    };
    if !matches {
        return Ok(None);
    }
    let focus = AudioFocus {
        screen_id,
        muted,
        channel_type,
        focus_gain,
        usage,
        package_name,
        client_id,
    };
    tracing::info!(
        "[screen={screen_id}] phone audio focus: channel={} muted={} gain={}",
        focus.channel_type,
        focus.muted,
        focus.focus_gain
    );
    if focus.channel_type == 0 {
        *focus_state.lock().unwrap() = Some(focus.clone());
    }
    Ok(Some(ScreenEvent::AudioFocusChanged(focus)))
}

impl Screen {
    pub fn focus_muted(&self) -> bool {
        self.inner
            .audio_focus
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|f| f.muted)
    }

    /// Ask the phone to resend its current media focus for this screen.
    pub async fn sync_audio_focus(&self) -> Result<()> {
        let configuration = self.configuration();
        tracing::info!(
            "[screen={}] resync phone audio focus",
            configuration.screen_id
        );
        self.inner
            .channel
            .send(&audio_focus_sync(
                configuration.session_id,
                configuration.screen_id,
            ))
            .await
    }

    /// Active desktop window selects key routing; Android owns audio focus.
    pub async fn set_audio_active(&self, active: bool) -> Result<()> {
        let id = self.configuration().screen_id;
        tracing::info!("[screen={id}] audio window active={active}");
        if active {
            self.sync_audio_focus().await?;
        }
        Ok(())
    }
}
