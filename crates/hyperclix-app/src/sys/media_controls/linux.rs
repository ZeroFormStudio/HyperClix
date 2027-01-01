//! Publish a single MPRIS player for the lifetime of a phone stream.
use super::{PlaybackAction, Target};
use anyhow::Result;
use hyperclix_core::{AudioHandoffPhase, AudioHandoffSnapshot, paths};
use hyperclix_proto::messages::audio_handoff::{AudioMediaMetadata, cover_image_extension};
use std::{collections::HashMap, path::PathBuf};
use url::Url;
use zbus::{
    Connection, fdo,
    zvariant::{ObjectPath, Value},
};

const NAME: &str = "org.mpris.MediaPlayer2.HyperClix";
const PATH: &str = "/org/mpris/MediaPlayer2";

pub(super) struct Player {
    bus: Connection,
}

impl Player {
    pub(super) async fn start(target: Target, state: &AudioHandoffSnapshot) -> Result<Self> {
        let mut art_file = None;
        let art_url = sync_art_url(&state.metadata, &mut art_file);
        let transport = Transport {
            target,
            state: state.clone(),
            track: 1,
            art_url,
            art_file,
        };
        let bus = zbus::connection::Builder::session()?
            .serve_at(PATH, Root)?
            .serve_at(PATH, transport)?
            .name(NAME)?
            .build()
            .await?;
        Ok(Self { bus })
    }

    pub(super) async fn update(&mut self, state: &AudioHandoffSnapshot) -> Result<()> {
        let iface = self
            .bus
            .object_server()
            .interface::<_, Transport>(PATH)
            .await?;
        let mut player = iface.get_mut().await;
        if player.state == *state {
            return Ok(());
        }
        let old = std::mem::replace(&mut player.state, state.clone());
        let emitter = iface.signal_emitter();
        if old.phase != state.phase {
            player.playback_status_changed(emitter).await?;
        }
        if old.volume != state.volume {
            player.volume_changed(emitter).await?;
        }
        if old.metadata != state.metadata {
            if old.metadata.title != state.metadata.title
                || old.metadata.artist != state.metadata.artist
            {
                player.track += 1;
            }
            if old.metadata.cover_art != state.metadata.cover_art
                || old.metadata.cover_url != state.metadata.cover_url
            {
                player.art_url = sync_art_url(&state.metadata, &mut player.art_file);
            }
            player.metadata_changed(emitter).await?;
        }
        Ok(())
    }

    pub(super) async fn close(self) -> Result<()> {
        self.bus.release_name(NAME).await?;
        self.bus.close().await?;
        Ok(())
    }
}

struct Root;

#[zbus::interface(name = "org.mpris.MediaPlayer2")]
impl Root {
    fn raise(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Cannot raise the window".into()))
    }

    fn quit(&self) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Cannot quit from MPRIS".into()))
    }

    #[zbus(property)]
    fn identity(&self) -> &str {
        "HyperClix"
    }

    #[zbus(property)]
    fn desktop_entry(&self) -> &str {
        crate::sys::window::MAIN_APP_ID
    }

    #[zbus(property)]
    fn can_quit(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_raise(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn has_track_list(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn supported_uri_schemes(&self) -> Vec<String> {
        Vec::new()
    }

    #[zbus(property)]
    fn supported_mime_types(&self) -> Vec<String> {
        Vec::new()
    }
}

struct Transport {
    target: Target,
    state: AudioHandoffSnapshot,
    track: u64,
    art_url: Option<String>,
    art_file: Option<PathBuf>,
}

impl Drop for Transport {
    fn drop(&mut self) {
        if let Some(path) = self.art_file.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn sync_art_url(meta: &AudioMediaMetadata, art_file: &mut Option<PathBuf>) -> Option<String> {
    if let Some(bytes) = meta.cover_art.as_deref()
        && let Some(ext) = cover_image_extension(bytes)
    {
        let dir = paths::cache_dir();
        let path = dir.join(format!("audio-handoff-cover.{ext}"));
        if std::fs::create_dir_all(&dir).is_ok() && std::fs::write(&path, bytes).is_ok() {
            if let Some(prev) = art_file.replace(path.clone())
                && prev != path
            {
                let _ = std::fs::remove_file(prev);
            }
            if let Ok(url) = Url::from_file_path(&path) {
                return Some(url.into());
            }
        }
    }
    if let Some(prev) = art_file.take() {
        let _ = std::fs::remove_file(prev);
    }
    meta.cover_url.clone()
}

fn micros(ms: u64) -> i64 {
    ms.saturating_mul(1000).min(i64::MAX as u64) as i64
}

#[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
impl Transport {
    fn play(&self) {
        self.target.control(PlaybackAction::Resume);
    }

    fn pause(&self) {
        self.target.control(PlaybackAction::Pause);
    }

    fn play_pause(&self) {
        if self.state.phase == AudioHandoffPhase::Paused {
            self.play();
        } else {
            self.pause();
        }
    }

    fn previous(&self) {
        self.target.control(PlaybackAction::Previous);
    }

    fn next(&self) {
        self.target.control(PlaybackAction::Next);
    }

    fn stop(&self) {
        self.target.stop();
    }

    fn seek(&self, _offset: i64) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Seeking is unavailable".into()))
    }

    fn set_position(&self, _track_id: ObjectPath<'_>, _position: i64) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Seeking is unavailable".into()))
    }

    fn open_uri(&self, _uri: &str) -> fdo::Result<()> {
        Err(fdo::Error::NotSupported("Cannot open URIs".into()))
    }

    #[zbus(property)]
    fn playback_status(&self) -> &str {
        if self.state.phase == AudioHandoffPhase::Paused {
            "Paused"
        } else {
            "Playing"
        }
    }

    #[zbus(property)]
    fn metadata(&self) -> HashMap<&'static str, Value<'_>> {
        let meta = &self.state.metadata;
        let id = ObjectPath::try_from(format!("{PATH}/track/{}", self.track))
            .expect("numeric track path");
        let mut fields = HashMap::from([("mpris:trackid", Value::from(id))]);
        if !meta.title.is_empty() {
            fields.insert("xesam:title", Value::from(meta.title.as_str()));
        }
        if !meta.artist.is_empty() {
            fields.insert("xesam:artist", Value::from(vec![meta.artist.as_str()]));
        }
        if !meta.album.is_empty() {
            fields.insert("xesam:album", Value::from(meta.album.as_str()));
        }
        if meta.duration_ms > 0 {
            fields.insert("mpris:length", Value::from(micros(meta.duration_ms)));
        }
        if let Some(url) = self.art_url.as_deref() {
            fields.insert("mpris:artUrl", Value::from(url));
        }
        fields
    }

    #[zbus(property(emits_changed_signal = "false"))]
    fn position(&self) -> i64 {
        micros(self.state.position_ms)
    }

    #[zbus(property)]
    fn volume(&self) -> f64 {
        f64::from(self.state.volume) / 100.0
    }

    #[zbus(property)]
    fn set_volume(&mut self, volume: f64) -> fdo::Result<()> {
        if !volume.is_finite() {
            return Err(fdo::Error::InvalidArgs("Invalid volume".into()));
        }
        self.state.volume = (volume.clamp(0.0, 1.0) * 100.0).round() as u32;
        self.target
            .control(PlaybackAction::Volume(self.state.volume));
        Ok(())
    }

    #[zbus(property)]
    fn rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn set_rate(&mut self, rate: f64) -> fdo::Result<()> {
        if rate == 0.0 {
            self.pause();
        } else if rate != 1.0 {
            return Err(fdo::Error::NotSupported("Playback rate is fixed".into()));
        }
        Ok(())
    }

    #[zbus(property)]
    fn minimum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn maximum_rate(&self) -> f64 {
        1.0
    }

    #[zbus(property)]
    fn can_go_next(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_go_previous(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_play(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_pause(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn can_seek(&self) -> bool {
        false
    }

    #[zbus(property)]
    fn can_control(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{actor::UiCommand, sys::media_controls::MediaControls};
    use futures_util::StreamExt;
    use tokio::{
        sync::mpsc,
        time::{Duration, timeout},
    };
    use zbus::{Proxy, zvariant::OwnedValue};

    #[tokio::test]
    #[ignore = "requires a private session bus via dbus-run-session"]
    async fn mpris_desktop_bus_round_trip() -> Result<()> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let mut controls = MediaControls::new(tx);
        let mut state = AudioHandoffSnapshot {
            phase: AudioHandoffPhase::Playing,
            position_ms: 1234,
            ..Default::default()
        };
        state.metadata.title = "Song".into();
        state.metadata.artist = "Artist".into();
        state.metadata.duration_ms = 90_000;
        controls.sync(Some(("phone", &state))).await?;

        let bus = Connection::session().await?;
        let proxy = Proxy::new(&bus, NAME, PATH, "org.mpris.MediaPlayer2.Player").await?;
        let mut tracks = proxy
            .receive_property_changed::<HashMap<String, OwnedValue>>("Metadata")
            .await;
        let initial = timeout(Duration::from_secs(2), tracks.next())
            .await?
            .unwrap();
        let meta = initial.get().await?;
        assert_eq!(<&str>::try_from(&meta["xesam:title"])?, "Song");
        assert_eq!(
            Vec::<String>::try_from(meta["xesam:artist"].clone())?,
            ["Artist"]
        );
        assert_eq!(i64::try_from(&meta["mpris:length"])?, 90_000_000);
        assert_eq!(proxy.get_property::<i64>("Position").await?, 1_234_000);
        let mut status = proxy
            .receive_property_changed::<String>("PlaybackStatus")
            .await;
        let initial = timeout(Duration::from_secs(2), status.next())
            .await?
            .unwrap();
        assert_eq!(initial.get().await?, "Playing");
        let mut volume = proxy.receive_property_changed::<f64>("Volume").await;
        let initial = timeout(Duration::from_secs(2), volume.next())
            .await?
            .unwrap();
        assert_eq!(initial.get().await?, 0.8);

        proxy.call::<_, _, ()>("PlayPause", &()).await?;
        state.phase = AudioHandoffPhase::Paused;
        state.volume = 27;
        controls.sync(Some(("phone", &state))).await?;
        let changed = timeout(Duration::from_secs(2), status.next())
            .await?
            .unwrap();
        assert_eq!(changed.get().await?, "Paused");
        let changed = timeout(Duration::from_secs(2), volume.next())
            .await?
            .unwrap();
        assert_eq!(changed.get().await?, 0.27);
        state.metadata.title = "Another song".into();
        controls.sync(Some(("phone", &state))).await?;
        let changed = timeout(Duration::from_secs(2), tracks.next())
            .await?
            .unwrap();
        let updated = changed.get().await?;
        assert_eq!(<&str>::try_from(&updated["xesam:title"])?, "Another song");
        assert_ne!(meta["mpris:trackid"], updated["mpris:trackid"]);
        proxy.call::<_, _, ()>("PlayPause", &()).await?;
        proxy.call::<_, _, ()>("Previous", &()).await?;
        proxy.call::<_, _, ()>("Next", &()).await?;
        proxy.set_property("Volume", 0.42_f64).await?;
        for expected in [
            PlaybackAction::Pause,
            PlaybackAction::Resume,
            PlaybackAction::Previous,
            PlaybackAction::Next,
            PlaybackAction::Volume(42),
        ] {
            let UiCommand::ControlAudioHandoff { session_id, action } = rx.try_recv()? else {
                panic!("expected a handoff control");
            };
            assert_eq!(session_id, "phone");
            assert_eq!(action, expected);
        }
        controls.sync(Some(("second", &state))).await?;
        let next = Proxy::new(&bus, NAME, PATH, "org.mpris.MediaPlayer2.Player").await?;
        next.call::<_, _, ()>("Stop", &()).await?;
        assert!(
            matches!(rx.try_recv()?, UiCommand::StopAudioHandoffPlayback { session_id } if session_id == "second")
        );
        controls.sync(None).await?;
        let dbus = fdo::DBusProxy::new(&bus).await?;
        assert!(!dbus.name_has_owner(NAME.try_into()?).await?);
        Ok(())
    }
}
