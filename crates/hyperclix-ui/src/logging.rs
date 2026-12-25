//! UI tracing logger delegating core setup, bounded ring buffering, and batched forwarding
//! to `hyperclix_ipc::logging::LiveLogRelay`.
use crate::events;
use hyperclix_ipc::{
    LogEntryDto,
    logging::{self as ipc_logging, LiveLogRelay, LogInitOptions},
    paths,
};
use std::sync::OnceLock;
use tauri::{AppHandle, Emitter};

const UI_LOG_KEEP: usize = 10;
const MAX_UI_BUFFER: usize = 500;
const UI_LOG_CHANNEL_CAP: usize = 512;

static RELAY: OnceLock<LiveLogRelay> = OnceLock::new();

pub(crate) fn init() {
    let (relay, sink) = LiveLogRelay::new("ui", MAX_UI_BUFFER, UI_LOG_CHANNEL_CAP);
    let _ = RELAY.set(relay);
    let _ = ipc_logging::init(LogInitOptions {
        directory: paths::logs_dir(),
        file_prefix: "ui-",
        keep_files: UI_LOG_KEEP,
        extra_silence: "tao=warn,wry=warn",
        sink: Some(sink),
    });
}

pub(crate) fn attach_app(app: AppHandle) {
    let Some(relay) = RELAY.get().cloned() else {
        return;
    };
    tauri::async_runtime::spawn(relay.run_batcher(move |batch| {
        let app = app.clone();
        async move {
            let _ = app.emit(events::LOG_ENTRIES, &batch);
        }
    }));
}

pub(crate) fn recent_entries() -> Vec<LogEntryDto> {
    RELAY
        .get()
        .map(|relay| relay.recent(MAX_UI_BUFFER))
        .unwrap_or_default()
}
