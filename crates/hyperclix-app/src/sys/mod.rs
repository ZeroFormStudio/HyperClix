//! Compile-time OS desktop and media dispatch (`sys/*/{linux,windows}.rs`).
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
#[path = "hwaccel/linux.rs"]
pub mod hwaccel;
#[cfg(target_os = "windows")]
#[path = "hwaccel/windows.rs"]
pub mod hwaccel;

#[cfg(target_os = "linux")]
#[path = "instance/linux.rs"]
pub mod instance;
#[cfg(target_os = "windows")]
#[path = "instance/windows.rs"]
pub mod instance;

#[cfg(target_os = "linux")]
#[path = "tray/linux.rs"]
pub mod tray;
#[cfg(target_os = "windows")]
#[path = "tray/windows.rs"]
pub mod tray;

#[cfg(target_os = "linux")]
#[path = "window/linux.rs"]
pub mod window;
#[cfg(target_os = "windows")]
#[path = "window/windows.rs"]
pub mod window;

pub(crate) mod audio;
pub mod context_menu;
pub(crate) mod media_controls;

#[cfg(target_os = "linux")]
#[path = "clipboard/linux.rs"]
pub(crate) mod clipboard;
#[cfg(target_os = "windows")]
#[path = "clipboard/windows.rs"]
pub(crate) mod clipboard;

#[cfg(target_os = "linux")]
#[path = "notify/linux.rs"]
pub(crate) mod notify;
#[cfg(target_os = "windows")]
#[path = "notify/windows.rs"]
pub(crate) mod notify;

#[cfg(target_os = "linux")]
#[path = "vcam/linux.rs"]
pub(crate) mod vcam;
#[cfg(target_os = "windows")]
#[path = "vcam/windows.rs"]
pub(crate) mod vcam;

/// PipeWire exposes virtual sources directly. Windows needs a registered media source.
pub(crate) fn virtual_camera_notice() -> Option<&'static str> {
    #[cfg(target_os = "windows")]
    if let Some(reason) = vcam::unavailable_reason() {
        return Some(reason);
    }
    None
}

/// Synchronize connected-device targets and labels for OS shell context-menu integration.
pub(crate) async fn sync_context_menu(
    snapshot: &crate::TraySnapshot,
    language: crate::i18n::Language,
) {
    #[cfg(target_os = "windows")]
    context_menu::sync_state(snapshot, language).await;
    #[cfg(not(target_os = "windows"))]
    let _ = (snapshot, language);
}

/// Clear active shell context-menu targets on shutdown.
pub(crate) async fn clear_context_menu(language: crate::i18n::Language) {
    #[cfg(target_os = "windows")]
    context_menu::clear_targets(language).await;
    #[cfg(not(target_os = "windows"))]
    let _ = language;
}

/// Query OS shell context-menu registration status (Windows only).
pub(crate) async fn context_menu_status() -> Option<context_menu::ContextMenuStatus> {
    #[cfg(target_os = "windows")]
    {
        Some(context_menu::status().await)
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Enable or disable OS shell context-menu integration (Windows only).
pub(crate) async fn set_context_menu_enabled(
    enabled: bool,
) -> anyhow::Result<context_menu::ToggleOutcome> {
    #[cfg(target_os = "windows")]
    {
        context_menu::set_enabled(enabled).await
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = enabled;
        anyhow::bail!("shell context menu integration is not supported on this OS")
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn init_pipewire() {
    static INIT: std::sync::Once = std::sync::Once::new();
    INIT.call_once(pipewire::init);
}

fn env_locale() -> String {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(|name| std::env::var(name).ok())
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// Return the OS UI locale tag (for example `zh-CN`, `en-US`, or `zh_CN.UTF-8`).
pub(crate) fn system_locale() -> String {
    #[cfg(target_os = "windows")]
    {
        // `LOCALE_NAME_MAX_LENGTH` is 85 UTF-16 code units including the trailing NUL.
        let mut buf = [0u16; 85];
        let len = unsafe { ::windows::Win32::Globalization::GetUserDefaultLocaleName(&mut buf) };
        if len > 1 {
            let tag = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
            if !tag.trim().is_empty() {
                return tag;
            }
        }
    }
    env_locale()
}

#[cfg(all(test, target_os = "windows"))]
#[tokio::test]
#[ignore = "requires an interactive Windows desktop session"]
async fn windows_desktop_probe() -> anyhow::Result<()> {
    use crate::{Lifecycle, TraySession, TraySnapshot, i18n::Language};
    use hyperclix_core::LinkKind;
    use tokio::time::{Duration, timeout};

    let locale = system_locale();
    let hw = tokio::task::spawn_blocking(hwaccel::probe).await?;
    let autostart = crate::config::autostart(None).await?;
    let clip_avail = clipboard::available().await;
    println!(
        "=== locale={locale:?} hw_decode={hw:?} autostart={autostart} clip_avail={clip_avail} ==="
    );

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Lifecycle>();
    let tray = tray::TrayHandle::start(tx.clone(), Language::English).await?;
    tray.set_snapshot(TraySnapshot {
        sessions: vec![TraySession {
            session_id: "probe-1".into(),
            device_name: "Probe Phone".into(),
            link_kind: LinkKind::Lan,
            clipboard_enabled: true,
            relay_enabled: true,
            calling_enabled: false,
        }],
    })
    .await;
    tray.set_language(Language::Chinese).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tray.shutdown().await;
    println!("=== Win32 Shell_NotifyIconW tray lifecycle: OK ===");

    let instance = instance::Instance::acquire(tx)
        .await?
        .expect("probe assumes HyperClix is not already running");
    let _notify = notify::Backend::new(&instance).await?;
    println!("=== WinRT ToastNotifier + AUMID registration: OK ===");

    let mut monitor = clipboard::Monitor::start().await?;
    // Initial start must not emit existing clipboard contents.
    assert!(
        timeout(Duration::from_millis(200), monitor.rx.recv())
            .await
            .is_err(),
        "clipboard monitor must not emit pre-existing selection on startup"
    );
    drop(monitor);
    println!("=== Win32 AddClipboardFormatListener monitor lifecycle: OK ===");

    let env = crate::state::probe_environment(None, None, true, true).await?;
    println!(
        "=== probe_environment: adapters={} bluetooth={} clipboard={} hw={:?} ===",
        env.adapters.len(),
        env.bluetooth,
        env.system_clipboard,
        env.hw_decode
    );
    Ok(())
}
