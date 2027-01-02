//! Native GPUI application bootstrap, asset source, and multi-window lifecycle controller.
mod call;
mod canvas;
mod onboarding;
mod settings;
mod shell;
mod store;
mod system;
mod transfers;
pub(crate) mod util;
mod viewer;
mod workspace;

use self::{
    call::CallWindow,
    shell::{MainShell, apply_theme},
    store::{AppSignal, AppStore, UiCommand},
    viewer::ViewerWindow,
};
use crate::{
    actor::{build_snapshot, run_actor},
    media::MediaSession,
    state::AppState,
    sys::window as sys_window,
};
use anyhow::{Context as _, Result};
use futures_util::{StreamExt as _, stream};
use gpui::{
    AnyWindowHandle, App, AppContext as _, AssetSource, Bounds, Entity, QuitMode, SharedString,
    WindowBounds, px, size,
};
use gpui_component::Root;
use gpui_kit_assets::AllAssets;
use std::{
    borrow::Cow,
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};
use tokio::sync::mpsc;

const APP_ICON_PATH: &str = "app/icon.svg";
const APP_ICON_SVG: &[u8] = include_bytes!("../../assets/icons/icon.svg");

/// Composite asset source combining embedded HyperClix icons with all Lucide UI icons.
struct AppAssets;

impl AssetSource for AppAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        if path == APP_ICON_PATH {
            return Ok(Some(Cow::Borrowed(APP_ICON_SVG)));
        }
        AllAssets.load(path)
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let mut items = AllAssets.list(path)?;
        if APP_ICON_PATH.starts_with(path) {
            items.push(APP_ICON_PATH.into());
        }
        Ok(items)
    }
}

#[derive(Default)]
struct WindowRegistry {
    main: Option<AnyWindowHandle>,
    opening_main: bool,
    call: HashMap<String, AnyWindowHandle>,
    viewers: HashMap<String, AnyWindowHandle>,
    opening_viewers: HashSet<String>,
}

/// Wait on the Windows main thread while the actor and native tray run independently.
/// Keep only the latest value of each replaceable signal, in last-arrival order.
/// Everything else, including new signal types, goes through the normal UI loop.
fn wait_for_ui(signals: impl IntoIterator<Item = AppSignal>) -> Option<Vec<AppSignal>> {
    let mut pending = Vec::new();
    for signal in signals {
        match signal {
            AppSignal::Quit => return None,
            // There cannot be a call window to close before GPUI starts.
            AppSignal::CallUpdated { call: None, .. } => continue,
            AppSignal::Snapshot(_)
            | AppSignal::Environment(_)
            | AppSignal::Connecting(_)
            | AppSignal::AccountAvatar { .. } => {
                let kind = std::mem::discriminant(&signal);
                pending.retain(|old| std::mem::discriminant(old) != kind);
                pending.push(signal);
            }
            _ => {
                pending.push(signal);
                return Some(pending);
            }
        }
    }
    None
}

/// Start the Tokio runtime, acquire the single-instance lock, and run the GPUI event loop.
pub fn run(start_in_background: bool) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("build Tokio runtime")?;

    let Some(app_state) = runtime.block_on(AppState::start())? else {
        // Another instance is already running and has been activated.
        return Ok(());
    };

    let defer_ui = cfg!(target_os = "windows") && start_in_background && app_state.tray_available();
    let initial_snapshot = build_snapshot(&app_state);
    let initial_theme = initial_snapshot.config.theme;
    let log_reader = app_state.log_reader();
    let tokio_handle = runtime.handle().clone();

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel::<UiCommand>();
    let (sig_tx, sig_rx) = async_channel::unbounded::<AppSignal>();
    let actor_join = runtime.spawn(run_actor(app_state, cmd_rx, cmd_tx.clone(), sig_tx));

    let pending = if defer_ui {
        let signals = std::iter::from_fn(|| sig_rx.recv_blocking().ok());
        let Some(pending) = wait_for_ui(signals) else {
            let _ = cmd_tx.send(UiCommand::Shutdown);
            let _ = runtime.block_on(actor_join);
            return Ok(());
        };
        pending
    } else {
        Vec::new()
    };

    let cmd_tx_quit = cmd_tx.clone();
    gpui_platform::application()
        .with_quit_mode(QuitMode::Explicit)
        .with_assets(AppAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            apply_theme(initial_theme, None, cx);

            let store = cx.new(|_| {
                AppStore::new(
                    initial_snapshot,
                    log_reader,
                    tokio_handle.clone(),
                    cmd_tx.clone(),
                )
            });
            let registry = Rc::new(RefCell::new(WindowRegistry::default()));

            if !start_in_background {
                open_or_focus_main(&store, &registry, cx);
            }

            let store_loop = store.clone();
            let reg_loop = registry.clone();
            cx.spawn(async move |cx| {
                let signals = stream::iter(pending).chain(sig_rx);
                let mut signals = std::pin::pin!(signals);
                while let Some(signal) = signals.next().await {
                    match signal {
                        AppSignal::OpenMainWindow => {
                            cx.update(|cx| open_or_focus_main(&store_loop, &reg_loop, cx));
                        }
                        AppSignal::OpenViewer {
                            session_id,
                            title,
                            package,
                            media,
                        } => {
                            cx.update(|cx| {
                                open_viewer(
                                    &store_loop,
                                    &reg_loop,
                                    session_id,
                                    title,
                                    package,
                                    media,
                                    cx,
                                );
                            });
                        }
                        AppSignal::CallUpdated {
                            session_id,
                            device_name,
                            call,
                        } => {
                            cx.update(|cx| {
                                sync_call_window(
                                    &store_loop,
                                    &reg_loop,
                                    session_id,
                                    device_name,
                                    call.is_some(),
                                    cx,
                                );
                            });
                        }
                        AppSignal::Quit => {
                            cx.update(|cx| cx.quit());
                            break;
                        }
                        other => {
                            store_loop.update(cx, |s, cx| s.apply_signal(other, cx));
                        }
                    }
                }
            })
            .detach();
        });

    let _ = cmd_tx_quit.send(UiCommand::Shutdown);
    let _ = runtime.block_on(actor_join);
    Ok(())
}

fn open_or_focus_main(
    store: &Entity<AppStore>,
    registry: &Rc<RefCell<WindowRegistry>>,
    cx: &mut App,
) {
    if let Some(handle) = registry.borrow().main
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }
    if registry.borrow().opening_main {
        return;
    }
    registry.borrow_mut().opening_main = true;

    let bounds = Bounds::centered(None, size(px(1100.), px(740.)), cx);
    let options = sys_window::main_window_options(Some(WindowBounds::Windowed(bounds)));
    let store_ref = store.clone();
    let reg_close = registry.clone();
    let reg_done = registry.clone();
    let task = cx.open_window(options, move |window, cx| {
        if let Some(gpu) = window.gpu_specs() {
            tracing::info!(
                gpu = ?gpu.device_name,
                driver = ?gpu.driver_name,
                driver_info = ?gpu.driver_info,
                software_rendering = gpu.is_software_emulated,
                "main window renderer"
            );
        }
        let reg_on_close = reg_close.clone();
        window.on_window_should_close(cx, move |_, _| {
            reg_on_close.borrow_mut().main = None;
            true
        });
        let view = cx.new(|cx| MainShell::new(store_ref, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |_| {
        let res = task.await;
        let mut reg = reg_done.borrow_mut();
        reg.opening_main = false;
        if let Ok(handle) = res {
            reg.main = Some(handle.into());
        }
    })
    .detach();
}

fn initial_viewer_window_size(media: &MediaSession) -> gpui::Size<gpui::Pixels> {
    if media.camera().is_some() {
        return size(px(960.), px(576.));
    }
    let Some(screen) = media.screen() else {
        return size(px(460.), px(880.));
    };
    let Some((w, h)) = viewer::effective_screen_dims(&screen.config()) else {
        return size(px(460.), px(880.));
    };
    let scale = (960.0 / w as f32).min(820.0 / h as f32).min(1.0);
    let vw = (w as f32 * scale).round().max(viewer::MIN_WINDOW_SIDE_PX);
    let vh = (h as f32 * scale).round().max(viewer::MIN_WINDOW_SIDE_PX);
    size(px(vw), px(vh + viewer::TITLEBAR_HEIGHT_PX))
}

fn open_viewer(
    store: &Entity<AppStore>,
    registry: &Rc<RefCell<WindowRegistry>>,
    session_id: String,
    title: String,
    package: Option<String>,
    media: MediaSession,
    cx: &mut App,
) {
    let media_id = media.id().to_owned();
    if let Some(handle) = registry.borrow().viewers.get(&media_id).copied() {
        if handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
        {
            return;
        }
        registry.borrow_mut().viewers.remove(&media_id);
    }
    if !registry
        .borrow_mut()
        .opening_viewers
        .insert(media_id.clone())
    {
        return;
    }

    let floating = store.read(cx).config.floating_viewer_window;
    let initial_size = initial_viewer_window_size(&media);

    let bounds = Bounds::centered(None, initial_size, cx);
    let options =
        sys_window::viewer_window_options(Some(WindowBounds::Windowed(bounds)), floating, &title);
    let store_ref = store.clone();
    let reg_release = registry.clone();
    let reg_done = registry.clone();
    let mid_release = media_id.clone();
    let mid_done = media_id;
    let media_done = media.clone();
    let task = cx.open_window(options, move |window, cx| {
        let view = cx
            .new(|cx| ViewerWindow::new(store_ref, session_id, title, package, media, window, cx));
        cx.observe_release(&view, move |_, _| {
            let mut reg = reg_release.borrow_mut();
            reg.viewers.remove(&mid_release);
            reg.opening_viewers.remove(&mid_release);
        })
        .detach();
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |_| {
        let res = task.await;
        let mut reg = reg_done.borrow_mut();
        reg.opening_viewers.remove(&mid_done);
        if let Ok(handle) = res
            && !media_done.is_closed()
        {
            reg.viewers.insert(mid_done, handle.into());
        }
    })
    .detach();
}

fn sync_call_window(
    store: &Entity<AppStore>,
    registry: &Rc<RefCell<WindowRegistry>>,
    session_id: String,
    device_name: String,
    active: bool,
    cx: &mut App,
) {
    if !active {
        if let Some(handle) = registry.borrow_mut().call.remove(&session_id) {
            let _ = handle.update(cx, |_, window, _| window.remove_window());
        }
        return;
    }

    if let Some(handle) = registry.borrow().call.get(&session_id).copied()
        && handle
            .update(cx, |_, window, _| window.activate_window())
            .is_ok()
    {
        return;
    }

    let title = store.read(cx).lang().text("calling.title").to_owned();
    let bounds = Bounds::centered(None, size(px(360.), px(210.)), cx);
    let options = sys_window::call_window_options(Some(WindowBounds::Windowed(bounds)), &title);
    let store_ref = store.clone();
    let reg_close = registry.clone();
    let reg_done = registry.clone();
    let sid_key = session_id.clone();
    let sid_close = session_id.clone();
    let task = cx.open_window(options, move |window, cx| {
        window.on_window_should_close(cx, move |_, _| {
            reg_close.borrow_mut().call.remove(&sid_close);
            true
        });
        let view = cx.new(|cx| CallWindow::new(store_ref, session_id, device_name, window, cx));
        cx.new(|cx| Root::new(view, window, cx))
    });
    cx.spawn(async move |_| {
        if let Ok(handle) = task.await {
            reg_done.borrow_mut().call.insert(sid_key, handle.into());
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{AppSignal, wait_for_ui};
    use crate::actor::ToastKind;

    #[test]
    fn tray_start_replays_latest_state_and_stops_at_first_wakeup() {
        let mut signals = [
            AppSignal::Connecting(Some("old".into())),
            AppSignal::AccountAvatar {
                user_id: "user".into(),
                bytes: vec![1],
            },
            AppSignal::Connecting(None),
            AppSignal::OpenMainWindow,
            AppSignal::Quit,
        ]
        .into_iter();

        let pending = wait_for_ui(&mut signals).unwrap();
        assert!(matches!(
            pending.as_slice(),
            [
                AppSignal::AccountAvatar { .. },
                AppSignal::Connecting(None),
                AppSignal::OpenMainWindow
            ]
        ));
        assert!(matches!(signals.next(), Some(AppSignal::Quit)));
    }

    #[test]
    fn tray_start_preserves_a_notification_before_the_first_window() {
        let pending = wait_for_ui([AppSignal::Toast(ToastKind::Error, "error".into())]).unwrap();
        assert!(matches!(
            pending.as_slice(),
            [AppSignal::Toast(ToastKind::Error, message)] if message == "error"
        ));
    }

    #[test]
    fn tray_start_skips_ui_on_quit_or_channel_close() {
        let ended_call = AppSignal::CallUpdated {
            session_id: String::new(),
            device_name: String::new(),
            call: None,
        };
        assert!(wait_for_ui([ended_call, AppSignal::Quit]).is_none());
        assert!(wait_for_ui([AppSignal::Connecting(None)]).is_none());
    }
}
