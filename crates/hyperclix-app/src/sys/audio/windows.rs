//! Shared-mode WASAPI. Each endpoint and its COM interfaces stay on one MTA thread.
use super::{MicFrames, SharedRing};
use crate::sys::windows::{ComGuard, OwnedHandle};
use anyhow::{Context, Result, bail};
use std::{sync::Arc, thread};
use tokio::sync::oneshot;
use windows::{
    Win32::{
        Foundation::WAIT_OBJECT_0,
        Media::Audio::{
            AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioCaptureClient, IAudioClient,
            IAudioRenderClient, IMMDeviceEnumerator, MMDeviceEnumerator, WAVE_FORMAT_PCM,
            WAVEFORMATEX, eCapture, eCommunications, eMultimedia, eRender,
        },
        Media::Multimedia::WAVE_FORMAT_IEEE_FLOAT,
        System::{
            Com::{CLSCTX_ALL, CoCreateInstance},
            Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects},
        },
    },
    core::PCWSTR,
};

enum Endpoint {
    Mirror(SharedRing),
    Speaker(SharedRing),
    Microphone(MicFrames),
}

pub(super) struct DeviceStream(Arc<OwnedHandle>);

impl Drop for DeviceStream {
    fn drop(&mut self) {
        // The worker holds the other reference until the audio client is released.
        unsafe {
            let _ = SetEvent(self.0.raw());
        }
    }
}

impl DeviceStream {
    pub(super) fn media(rate: u32, ring: SharedRing) -> Result<Self> {
        // Called only by the dedicated FFmpeg decoder thread.
        Self::spawn(rate, Endpoint::Mirror(ring))?.blocking_recv()?
    }

    pub(super) async fn speaker(rate: u32, _frame_bytes: usize, ring: SharedRing) -> Result<Self> {
        Self::spawn(rate, Endpoint::Speaker(ring))?.await?
    }

    pub(super) async fn microphone(rate: u32, frames: MicFrames) -> Result<Self> {
        Self::spawn(rate, Endpoint::Microphone(frames))?.await?
    }

    fn spawn(rate: u32, endpoint: Endpoint) -> Result<oneshot::Receiver<Result<Self>>> {
        let (tx, rx) = oneshot::channel();
        let name = match endpoint {
            Endpoint::Mirror(_) => "hyperclix-media-out",
            Endpoint::Speaker(_) => "hyperclix-call-out",
            Endpoint::Microphone(_) => "hyperclix-call-in",
        };
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                let mut ready = Some(tx);
                if let Err(err) = run(rate, endpoint, &mut ready) {
                    if let Some(tx) = ready {
                        let _ = tx.send(Err(err));
                    } else {
                        tracing::error!(stream = name, "WASAPI stream stopped: {err:#}");
                    }
                }
            })
            .context("spawn WASAPI worker")?;
        Ok(rx)
    }
}

fn run(
    rate: u32,
    endpoint: Endpoint,
    ready: &mut Option<oneshot::Sender<Result<DeviceStream>>>,
) -> Result<()> {
    let _com = ComGuard::enter_mta()?;
    let (flow, role, channels, tag, bits) = match endpoint {
        Endpoint::Mirror(_) => (eRender, eMultimedia, 2, WAVE_FORMAT_IEEE_FLOAT, 32),
        Endpoint::Speaker(_) => (eRender, eCommunications, 1, WAVE_FORMAT_PCM, 16),
        Endpoint::Microphone(_) => (eCapture, eCommunications, 1, WAVE_FORMAT_PCM, 16),
    };
    let frame_bytes = channels * (bits / 8);
    let format = WAVEFORMATEX {
        wFormatTag: tag as u16,
        nChannels: channels,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * u32::from(frame_bytes),
        nBlockAlign: frame_bytes,
        wBitsPerSample: bits,
        cbSize: 0,
    };
    let stop = Arc::new(OwnedHandle::new(unsafe {
        CreateEventW(None, true, false, PCWSTR::null())?
    }));
    let event = OwnedHandle::new(unsafe { CreateEventW(None, false, false, PCWSTR::null())? });
    let devices: IMMDeviceEnumerator =
        unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)? };
    let device = unsafe { devices.GetDefaultAudioEndpoint(flow, role) }
        .context("get default WASAPI endpoint")?;
    let client: IAudioClient = unsafe { device.Activate(CLSCTX_ALL, None)? };
    unsafe {
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                0,
                0,
                &format,
                None,
            )
            .context("initialize shared WASAPI PCM stream")?;
        client.SetEventHandle(event.raw())?;
    }
    let capacity = unsafe { client.GetBufferSize()? };
    match endpoint {
        Endpoint::Mirror(ring) | Endpoint::Speaker(ring) => {
            let render: IAudioRenderClient = unsafe { client.GetService()? };
            process(&client, &stop, &event, ready, || {
                let free = capacity.saturating_sub(unsafe { client.GetCurrentPadding()? });
                if free > 0 {
                    let bytes = free as usize * usize::from(frame_bytes);
                    let buf = unsafe { render.GetBuffer(free)? };
                    // GetBuffer grants exclusive write access to exactly 'free' interleaved frames.
                    let dst = unsafe { std::slice::from_raw_parts_mut(buf, bytes) };
                    ring.lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .drain_into_bytes(dst, free as usize);
                    unsafe { render.ReleaseBuffer(free, 0)? };
                }
                Ok(())
            })
        }
        Endpoint::Microphone(mut frames) => {
            let capture: IAudioCaptureClient = unsafe { client.GetService()? };
            let silence = vec![0u8; capacity as usize * 2];
            process(&client, &stop, &event, ready, || {
                while unsafe { capture.GetNextPacketSize()? } != 0 {
                    let (mut buf, mut count, mut flags) = (std::ptr::null_mut(), 0, 0);
                    unsafe { capture.GetBuffer(&mut buf, &mut count, &mut flags, None, None)? };
                    if count == 0 {
                        break;
                    }
                    let len = count as usize * 2;
                    if flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || buf.is_null() {
                        frames.push(&silence[..len]);
                    } else {
                        // The packet is valid only until ReleaseBuffer on this thread.
                        frames.push(unsafe { std::slice::from_raw_parts(buf, len) });
                    }
                    unsafe { capture.ReleaseBuffer(count)? };
                }
                Ok(())
            })
        }
    }
}

fn process(
    client: &IAudioClient,
    stop: &Arc<OwnedHandle>,
    event: &OwnedHandle,
    ready: &mut Option<oneshot::Sender<Result<DeviceStream>>>,
    mut pump: impl FnMut() -> Result<()>,
) -> Result<()> {
    let handles = [stop.raw(), event.raw()];
    unsafe { client.Start() }.context("start WASAPI stream")?;
    let _ = ready.take().unwrap().send(Ok(DeviceStream(stop.clone())));
    loop {
        let result = unsafe { WaitForMultipleObjects(&handles, false, INFINITE) };
        if result == WAIT_OBJECT_0 {
            break;
        }
        if result.0 != WAIT_OBJECT_0.0 + 1 {
            bail!(
                "WASAPI event wait failed: {}",
                windows::core::Error::from_thread()
            );
        }
        pump()?;
    }
    unsafe { client.Stop()? };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::super::{CallAudioIn, CallAudioOut, MediaAudioOut};
    use crate::media::{CALL_AUDIO_FRAME_BYTES, CALL_AUDIO_RATE, MEDIA_AUDIO_RATE};
    use std::sync::{Arc, atomic::AtomicBool};
    use tokio::time::{Duration, timeout};

    #[tokio::test]
    #[ignore = "requires Windows audio devices and microphone access"]
    async fn wasapi_playback_and_muted_duplex() -> anyhow::Result<()> {
        let media =
            tokio::task::spawn_blocking(|| MediaAudioOut::start(MEDIA_AUDIO_RATE)).await??;
        media.push_pcm(&[0.0; 4800]);
        let speaker = CallAudioOut::start(CALL_AUDIO_RATE, CALL_AUDIO_FRAME_BYTES).await?;
        let (_mic, mut rx) = CallAudioIn::start(
            CALL_AUDIO_RATE,
            CALL_AUDIO_FRAME_BYTES,
            Arc::new(AtomicBool::new(true)),
        )
        .await?;
        for _ in 0..5 {
            let frame = timeout(Duration::from_secs(2), rx.recv()).await?.unwrap();
            assert_eq!(frame, [0; CALL_AUDIO_FRAME_BYTES]);
            speaker.push_pcm(&frame);
        }
        assert_eq!(media.delay_ms(), 0.0);
        Ok(())
    }
}
