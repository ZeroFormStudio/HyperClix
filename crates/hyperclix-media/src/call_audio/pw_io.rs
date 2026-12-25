//! PipeWire full-duplex 16 kHz / 16-bit mono PCM I/O for cross-device voice calls.
use super::codec::{CALL_CHANNELS, CALL_FRAME_BYTES, CALL_SAMPLE_RATE};
use crate::Result;
use anyhow::{Context, anyhow};
use pipewire as pw;
use pw::{
    properties::properties,
    spa::{
        param::{
            ParamType,
            audio::{AudioFormat, AudioInfoRaw},
        },
        pod::{Pod, serialize::PodSerializer},
        utils::Direction,
    },
    stream::{StreamFlags, StreamRc},
};
use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{
        Arc, Mutex, Once,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    thread::{self, JoinHandle},
};
use tokio::sync::{mpsc, oneshot};

static PW_AUDIO_INIT: Once = Once::new();
static PW_NODE_SEQ: AtomicU64 = AtomicU64::new(1);
const MAX_PLAYBACK_BUFFER_BYTES: usize = CALL_FRAME_BYTES * 8; // ~160 ms ceiling

enum LoopCmd {
    Quit,
}

struct PwStreamHandle {
    quit_tx: pw::channel::Sender<LoopCmd>,
    thread: Option<JoinHandle<()>>,
}

impl PwStreamHandle {
    async fn spawn<F>(
        thread_name: &str,
        stream_name: &'static str,
        node_name: &'static str,
        category: &'static str,
        direction: Direction,
        mut on_process: F,
    ) -> Result<Self>
    where
        F: FnMut(&pw::stream::Stream) + Send + 'static,
    {
        PW_AUDIO_INIT.call_once(pw::init);
        let (quit_tx, quit_rx) = pw::channel::channel::<LoopCmd>();
        let (ready_tx, ready_rx) = oneshot::channel::<Result<()>>();
        let seq = PW_NODE_SEQ.fetch_add(1, Ordering::Relaxed);
        let unique_node_name = format!("{node_name}-{seq}");
        let thread = thread::Builder::new()
            .name(thread_name.into())
            .spawn(move || {
                let mut ready_tx = Some(ready_tx);
                if let Err(err) = run_pw_stream(
                    stream_name,
                    &unique_node_name,
                    category,
                    direction,
                    quit_rx,
                    &mut ready_tx,
                    move |stream| on_process(stream),
                ) && let Some(tx) = ready_tx.take()
                {
                    let _ = tx.send(Err(err));
                }
            })
            .with_context(|| format!("spawn PipeWire thread {thread_name}"))?;
        match ready_rx.await {
            Ok(Ok(())) => Ok(Self {
                quit_tx,
                thread: Some(thread),
            }),
            Ok(Err(err)) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(err)
            }
            Err(_) => {
                let _ = tokio::task::spawn_blocking(move || {
                    let _ = thread.join();
                })
                .await;
                Err(anyhow!("PipeWire thread {thread_name} exited unexpectedly"))
            }
        }
    }
}

impl Drop for PwStreamHandle {
    fn drop(&mut self) {
        let _ = self.quit_tx.send(LoopCmd::Quit);
        if let Some(handle) = self.thread.take() {
            if let Ok(rt) = tokio::runtime::Handle::try_current() {
                rt.spawn_blocking(move || {
                    let _ = handle.join();
                });
            } else {
                let _ = handle.join();
            }
        }
    }
}

/// PipeWire voice call playback stream (`media.role=Communication`, S16LE 16 kHz mono).
pub struct CallAudioOutput {
    ring: Arc<Mutex<VecDeque<u8>>>,
    _handle: PwStreamHandle,
}

impl CallAudioOutput {
    pub async fn start() -> Result<Self> {
        let ring = Arc::new(Mutex::new(VecDeque::with_capacity(
            MAX_PLAYBACK_BUFFER_BYTES,
        )));
        let ring_cb = Arc::clone(&ring);
        let handle = PwStreamHandle::spawn(
            "hyperclix-call-out",
            "HyperClix Call Speaker",
            "hyperclix-call-playback",
            "Playback",
            Direction::Output,
            move |stream| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let written = if let Some(dst) = data.data() {
                    let target = CALL_FRAME_BYTES.min(dst.len()) & !1;
                    let mut q = ring_cb.lock().unwrap();
                    let avail = q.len().min(target) & !1;
                    for byte in &mut dst[..avail] {
                        *byte = q.pop_front().unwrap_or(0);
                    }
                    dst[avail..target].fill(0);
                    target
                } else {
                    0
                };
                let chunk = data.chunk_mut();
                *chunk.offset_mut() = 0;
                *chunk.stride_mut() = 2;
                *chunk.size_mut() = written as u32;
            },
        )
        .await?;
        Ok(Self {
            ring,
            _handle: handle,
        })
    }

    pub fn push_pcm(&self, pcm: &[u8]) {
        let mut q = self.ring.lock().unwrap();
        if q.len() + pcm.len() > MAX_PLAYBACK_BUFFER_BYTES {
            let overflow = (q.len() + pcm.len() - MAX_PLAYBACK_BUFFER_BYTES) & !1;
            let drop_bytes = overflow.min(q.len());
            q.drain(..drop_bytes);
        }
        q.extend(pcm);
    }
}

/// PipeWire voice call microphone capture stream emitting fixed 640-byte (20 ms) S16LE frames.
pub struct CallAudioInput {
    _handle: PwStreamHandle,
}

impl CallAudioInput {
    pub async fn start(muted: Arc<AtomicBool>) -> Result<(Self, mpsc::Receiver<Vec<u8>>)> {
        let (frame_tx, frame_rx) = mpsc::channel::<Vec<u8>>(32);
        let mut accum: Vec<u8> = Vec::with_capacity(CALL_FRAME_BYTES * 2);
        let handle = PwStreamHandle::spawn(
            "hyperclix-call-in",
            "HyperClix Call Microphone",
            "hyperclix-call-capture",
            "Capture",
            Direction::Input,
            move |stream| {
                let Some(mut buffer) = stream.dequeue_buffer() else {
                    return;
                };
                let Some(data) = buffer.datas_mut().first_mut() else {
                    return;
                };
                let chunk_off = data.chunk().offset() as usize;
                let chunk_size = data.chunk().size() as usize;
                if let Some(src) = data.data() {
                    let end = (chunk_off + chunk_size).min(src.len());
                    if end > chunk_off {
                        accum.extend_from_slice(&src[chunk_off..end]);
                    }
                }
                while accum.len() >= CALL_FRAME_BYTES {
                    let mut frame: Vec<u8> = accum.drain(..CALL_FRAME_BYTES).collect();
                    if muted.load(Ordering::Acquire) {
                        frame.fill(0);
                    }
                    let _ = frame_tx.try_send(frame);
                }
            },
        )
        .await?;
        Ok((Self { _handle: handle }, frame_rx))
    }
}

fn build_pcm_format_pod() -> Result<Vec<u8>> {
    let mut info = AudioInfoRaw::new();
    info.set_format(AudioFormat::S16LE);
    info.set_rate(CALL_SAMPLE_RATE);
    info.set_channels(CALL_CHANNELS);
    let obj = pw::spa::pod::Object {
        type_: pw::spa::utils::SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: info.into(),
    };
    let mut bytes = Vec::new();
    PodSerializer::serialize(Cursor::new(&mut bytes), &pw::spa::pod::Value::Object(obj))
        .map_err(|err| anyhow!("serialize PipeWire audio format pod: {err:?}"))?;
    Ok(bytes)
}

fn run_pw_stream<F>(
    stream_name: &str,
    node_name: &str,
    category: &str,
    direction: Direction,
    quit_rx: pw::channel::Receiver<LoopCmd>,
    ready_tx: &mut Option<oneshot::Sender<Result<()>>>,
    mut on_process: F,
) -> Result<()>
where
    F: FnMut(&pw::stream::Stream) + 'static,
{
    let mainloop = pw::main_loop::MainLoopRc::new(None).context("create PipeWire mainloop")?;
    let context =
        pw::context::ContextRc::new(&mainloop, None).context("create PipeWire context")?;
    let core = context.connect_rc(None).context("connect to PipeWire")?;
    let props = properties! {
        *pw::keys::MEDIA_TYPE => "Audio",
        *pw::keys::MEDIA_CATEGORY => category,
        *pw::keys::MEDIA_ROLE => "Communication",
        *pw::keys::NODE_NAME => node_name,
        *pw::keys::NODE_LATENCY => "320/16000",
    };
    let stream = StreamRc::new(core, stream_name, props)
        .with_context(|| format!("create PipeWire stream {stream_name}"))?;
    let _listener = stream
        .add_local_listener::<()>()
        .process(move |stream, _| on_process(stream))
        .register()
        .context("register PipeWire stream listener")?;
    let pod_bytes = build_pcm_format_pod()?;
    let pod = Pod::from_bytes(&pod_bytes).context("invalid PipeWire audio pod")?;
    stream
        .connect(
            direction,
            None,
            StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::RT_PROCESS,
            &mut [pod],
        )
        .with_context(|| format!("connect PipeWire stream {stream_name}"))?;
    let ml = mainloop.clone();
    let _attached = quit_rx.attach(mainloop.loop_(), move |LoopCmd::Quit| {
        let _ = stream.disconnect();
        ml.quit();
    });
    if let Some(tx) = ready_tx.take() {
        let _ = tx.send(Ok(()));
    }
    mainloop.run();
    Ok(())
}
