//! Manual SMTC integration. WASAPI remains the only audio renderer.
use super::{PlaybackAction, Target};
use crate::sys::windows::ComGuard;
use anyhow::{Context, Result};
use hyperclix_core::{AudioHandoffPhase, AudioHandoffSnapshot};
use tokio::sync::oneshot;
use windows::{
    Foundation::{TimeSpan, TypedEventHandler, Uri},
    Media::{
        MediaPlaybackStatus, MediaPlaybackType, Playback::MediaPlayer,
        SystemMediaTransportControls, SystemMediaTransportControlsButton as Button,
        SystemMediaTransportControlsButtonPressedEventArgs as ButtonArgs,
        SystemMediaTransportControlsTimelineProperties as Timeline,
    },
    Storage::Streams::{DataWriter, InMemoryRandomAccessStream, RandomAccessStreamReference},
    core::HSTRING,
};

pub(super) struct Player {
    updates: async_channel::Sender<AudioHandoffSnapshot>,
    closed: oneshot::Receiver<()>,
}

impl Player {
    pub(super) async fn start(target: Target, state: &AudioHandoffSnapshot) -> Result<Self> {
        // The shell only needs the latest snapshot, even during rapid volume changes.
        let (updates, rx) = async_channel::bounded(1);
        let (ready_tx, ready) = oneshot::channel();
        let (closed_tx, closed) = oneshot::channel();
        let mut current = state.clone();
        std::thread::Builder::new()
            .name("hyperclix-smtc".into())
            .spawn(move || {
                let session = match Session::new(target, &current) {
                    Ok(session) => session,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                let _ = ready_tx.send(Ok(()));
                while let Ok(state) = rx.recv_blocking() {
                    if let Err(err) = session.update(&state, Some(&current)) {
                        tracing::warn!("SMTC update failed: {err:#}");
                    }
                    current = state;
                }
                drop(session);
                let _ = closed_tx.send(());
            })?;
        ready.await.context("start SMTC thread")??;
        Ok(Self { updates, closed })
    }

    pub(super) async fn update(&mut self, state: &AudioHandoffSnapshot) -> Result<()> {
        self.updates
            .force_send(state.clone())
            .context("update SMTC")?;
        Ok(())
    }

    pub(super) async fn close(self) -> Result<()> {
        drop(self.updates);
        self.closed.await.context("close SMTC")
    }
}

struct Session {
    owner: MediaPlayer,
    controls: SystemMediaTransportControls,
    button_token: i64,
    _apartment: ComGuard,
}

impl Session {
    fn new(target: Target, state: &AudioHandoffSnapshot) -> Result<Self> {
        let apartment = ComGuard::enter_mta()?;
        // Use a window-independent owner so the session survives closing the GPUI window.
        let owner = MediaPlayer::new()?;
        owner.CommandManager()?.SetIsEnabled(false)?;
        let controls = owner.SystemMediaTransportControls()?;
        controls.SetIsPlayEnabled(true)?;
        controls.SetIsPauseEnabled(true)?;
        controls.SetIsPreviousEnabled(true)?;
        controls.SetIsNextEnabled(true)?;
        controls.SetIsStopEnabled(true)?;
        let handler =
            TypedEventHandler::<SystemMediaTransportControls, ButtonArgs>::new(move |_, args| {
                if let Some(args) = args.as_ref() {
                    match args.Button()? {
                        Button::Play => target.control(PlaybackAction::Resume),
                        Button::Pause => target.control(PlaybackAction::Pause),
                        Button::Next => target.control(PlaybackAction::Next),
                        Button::Previous => target.control(PlaybackAction::Previous),
                        Button::Stop => target.stop(),
                        _ => {}
                    }
                }
                Ok(())
            });
        let button_token = controls.ButtonPressed(&handler)?;
        let session = Self {
            owner,
            controls,
            button_token,
            _apartment: apartment,
        };
        session.controls.SetIsEnabled(true)?;
        session.update(state, None)?;
        Ok(session)
    }

    fn update(
        &self,
        state: &AudioHandoffSnapshot,
        old: Option<&AudioHandoffSnapshot>,
    ) -> Result<()> {
        if old.is_none_or(|s| s.phase != state.phase) {
            self.controls.SetPlaybackStatus(match state.phase {
                AudioHandoffPhase::Buffering => MediaPlaybackStatus::Changing,
                AudioHandoffPhase::Playing => MediaPlaybackStatus::Playing,
                AudioHandoffPhase::Paused => MediaPlaybackStatus::Paused,
                _ => MediaPlaybackStatus::Closed,
            })?;
        }
        let meta = &state.metadata;
        if old.is_none_or(|s| s.metadata != *meta) {
            let display = self.controls.DisplayUpdater()?;
            display.SetType(MediaPlaybackType::Music)?;
            let music = display.MusicProperties()?;
            music.SetTitle(&HSTRING::from(meta.title.as_str()))?;
            music.SetArtist(&HSTRING::from(meta.artist.as_str()))?;
            music.SetAlbumTitle(&HSTRING::from(meta.album.as_str()))?;
            if old.is_none_or(|s| {
                s.metadata.cover_art != meta.cover_art || s.metadata.cover_url != meta.cover_url
            }) {
                let thumb = build_thumbnail(meta.cover_art.as_deref(), meta.cover_url.as_deref());
                display.SetThumbnail(thumb.as_ref())?;
            }
            display.Update()?;
        }
        let previous_duration = old.map_or(0, |s| s.metadata.duration_ms);
        if previous_duration != meta.duration_ms
            || (meta.duration_ms > 0 && old.is_some_and(|s| s.position_ms != state.position_ms))
        {
            let timeline = Timeline::new()?;
            timeline.SetStartTime(TimeSpan::default())?;
            timeline.SetEndTime(timespan(meta.duration_ms))?;
            timeline.SetPosition(timespan(state.position_ms.min(meta.duration_ms)))?;
            self.controls.UpdateTimelineProperties(&timeline)?;
        }
        Ok(())
    }
}

fn build_thumbnail(
    cover_art: Option<&[u8]>,
    cover_url: Option<&str>,
) -> Option<RandomAccessStreamReference> {
    if let Some(bytes) = cover_art {
        let stream = InMemoryRandomAccessStream::new().ok()?;
        let out = stream.GetOutputStreamAt(0).ok()?;
        let writer = DataWriter::CreateDataWriter(&out).ok()?;
        writer.WriteBytes(bytes).ok()?;
        let _ = writer.StoreAsync().ok()?.join().ok()?;
        let _ = writer.FlushAsync().ok()?.join().ok()?;
        let _ = writer.DetachStream().ok()?;
        stream.Seek(0).ok()?;
        return RandomAccessStreamReference::CreateFromStream(&stream).ok();
    }
    let url = cover_url?;
    let uri = Uri::CreateUri(&HSTRING::from(url)).ok()?;
    RandomAccessStreamReference::CreateFromUri(&uri).ok()
}

fn timespan(ms: u64) -> TimeSpan {
    // WinRT measures media time in 100 ns ticks.
    TimeSpan {
        Duration: ms.saturating_mul(10_000).min(i64::MAX as u64) as i64,
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.controls.RemoveButtonPressed(self.button_token);
        let _ = self.controls.SetPlaybackStatus(MediaPlaybackStatus::Closed);
        let _ = self.controls.SetIsEnabled(false);
        if let Ok(display) = self.controls.DisplayUpdater() {
            let _ = display.ClearAll();
        }
        let _ = self.owner.Close();
    }
}

#[cfg(test)]
#[test]
#[ignore = "requires an interactive Windows desktop session"]
fn smtc_windows_desktop_probe() -> Result<()> {
    let (commands, _rx) = tokio::sync::mpsc::unbounded_channel();
    let target = Target {
        session_id: "probe".into(),
        commands,
    };
    let mut state = AudioHandoffSnapshot {
        phase: AudioHandoffPhase::Playing,
        ..Default::default()
    };
    state.metadata.title = "Test track".into();
    state.metadata.duration_ms = 120_000;
    let session = Session::new(target, &state)?;
    assert!(session.controls.IsEnabled()?);
    assert!(session.controls.IsNextEnabled()?);
    assert!(session.controls.IsPreviousEnabled()?);
    let music = session.controls.DisplayUpdater()?.MusicProperties()?;
    assert_eq!(music.Title()?.to_string_lossy(), state.metadata.title);
    let paused = AudioHandoffSnapshot {
        phase: AudioHandoffPhase::Paused,
        ..state.clone()
    };
    session.update(&paused, Some(&state))?;
    assert_eq!(
        session.controls.PlaybackStatus()?,
        MediaPlaybackStatus::Paused
    );
    Ok(())
}
