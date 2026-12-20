//! MediaPlayer lifecycle and live playback controls over a daemon-supplied stream fd.
use super::{Control, MediaPlayer, MediaStats, PlaybackOptions, VideoFrame, decode::decode};
use crate::Result;
use anyhow::Context;
use ffmpeg_next as av;
use std::{
    io::{self, Read},
    os::unix::net::UnixStream as StdUnixStream,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

impl MediaPlayer {
    /// Play a raw MPEG-TS or H.264/HEVC elementary stream received over a Unix
    /// `socketpair` `OwnedFd` handed out by `hyperclixd`.
    pub fn play_fd(stream: StdUnixStream, hint: &'static str, options: PlaybackOptions) -> Self {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_millis(250)));
        let control = Control::new();
        let c = control.clone();
        let decoder = tokio::task::spawn_blocking(move || {
            let reader = FdReader {
                stream,
                control: c.clone(),
            };
            let result = (|| {
                av::init()?;
                let io = av::format::context::StreamIo::from_read(reader)?;
                let mut dict = av::Dictionary::new();
                let (probesize, analyzeduration) = probe_options(hint, options.audio);
                dict.set("probesize", probesize);
                dict.set("analyzeduration", analyzeduration);
                dict.set("fflags", "+discardcorrupt");
                let cancel = c.clone();
                let input = av::format::input_from_stream_with_interrupt(
                    io,
                    Some(hint),
                    Some(dict),
                    move || cancel.stopped.load(Ordering::Acquire),
                )
                .context("open/probe daemon media fd")?;
                decode(input, &options, &c)
            })();
            if let Err(e) = result
                && !c.stopped.load(Ordering::Acquire)
            {
                c.fail(format!("libav: {e:#}"));
            }
            c.shared.lock().unwrap().stats.finished = true;
        });
        Self {
            control,
            decoder: std::sync::Mutex::new(Some(decoder)),
        }
    }

    /// Takes the newest decoded video frame immediately, discarding any older queued frames.
    pub fn take_frame(&self) -> Option<VideoFrame> {
        let mut shared = self.control.shared.lock().unwrap();
        let mut frame = None;
        while let Some(next) = shared.frames.pop_front() {
            if frame.replace(next).is_some() {
                shared.stats.dropped_video_frames += 1;
            }
        }
        if frame.is_some() {
            shared.stats.shown_frames += 1;
        }
        frame
    }

    pub fn stats(&self) -> MediaStats {
        let shared = self.control.shared.lock().unwrap();
        let mut stats = shared.stats.clone();
        stats.gain_basis_points = self.control.gain_basis_points.load(Ordering::Acquire);
        stats.focus_muted = self.control.focus_muted.load(Ordering::Acquire);
        stats.queued_video_frames = shared.frames.len();
        stats
    }

    /// Reflect phone CAST AudioFocus mute state (pushed by `hyperclixd`).
    pub fn set_focus_muted(&self, muted: bool) {
        self.control.focus_muted.store(muted, Ordering::Release);
    }

    /// Adjust local playback gain (`0..=10000`, `0` = muted).
    pub fn set_gain_basis_points(&self, gain: u32) {
        self.control
            .gain_basis_points
            .store(gain.min(10000), Ordering::Release);
    }

    /// Signal the playback pipeline to stop immediately even when shared via `Arc<MediaPlayer>`.
    pub fn stop(&self) {
        self.control.stopped.store(true, Ordering::Release);
        self.control.wake.notify_waiters();
    }

    pub async fn close(&self) -> Result<()> {
        self.stop();
        let task = self.decoder.lock().unwrap().take();
        if let Some(task) = task {
            task.await?;
        }
        Ok(())
    }
}

impl Drop for MediaPlayer {
    fn drop(&mut self) {
        self.stop();
    }
}

fn probe_options(hint: &str, desktop_audio: bool) -> (&'static str, &'static str) {
    if hint.starts_with("camera.") {
        // Camera ES is already SPS/PPS-primed by the WFD receiver and carries no container PTS;
        // a small probe window lets libav open on the first IDR frame instead of buffering megabytes.
        ("65536", "200000")
    } else if desktop_audio {
        ("1048576", "500000")
    } else {
        ("524288", "500000")
    }
}

struct FdReader {
    stream: StdUnixStream,
    control: Arc<Control>,
}

impl Read for FdReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.control.stopped.load(Ordering::Acquire) {
                return Ok(0);
            }
            match self.stream.read(out) {
                Ok(n) => {
                    if n > 0 {
                        self.control.shared.lock().unwrap().stats.received_bytes += n as u64;
                    }
                    return Ok(n);
                }
                Err(err)
                    if matches!(
                        err.kind(),
                        io::ErrorKind::WouldBlock
                            | io::ErrorKind::TimedOut
                            | io::ErrorKind::Interrupted
                    ) =>
                {
                    continue;
                }
                Err(err) => return Err(err),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::VideoPixelFormat;
    use std::time::Instant;

    fn dummy_frame(pts_seconds: f64) -> VideoFrame {
        VideoFrame {
            width: 16,
            height: 16,
            format: VideoPixelFormat::Nv12,
            full_range: false,
            packet: vec![0; crate::VIDEO_PACKET_HEADER_LEN + 16 * 16 + 16 * 8],
            pts_seconds,
            decoded_at: Instant::now(),
        }
    }

    #[test]
    fn live_take_frame_returns_newest_and_drops_stale() {
        let control = Control::new();
        {
            let mut shared = control.shared.lock().unwrap();
            shared.frames.push_back(dummy_frame(10.0));
            shared.frames.push_back(dummy_frame(10.016));
        }
        let player = MediaPlayer {
            control,
            decoder: std::sync::Mutex::new(None),
        };
        let frame = player
            .take_frame()
            .expect("live stream must immediately return newest decoded frame");
        assert!((frame.pts_seconds - 10.016).abs() < 1e-6);
        assert_eq!(player.stats().dropped_video_frames, 1);
        assert_eq!(player.stats().shown_frames, 1);
    }
}
