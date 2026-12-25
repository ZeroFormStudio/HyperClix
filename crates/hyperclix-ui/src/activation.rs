//! Cross-process window presentation and Wayland `xdg-activation-v1` focus handoff.
//!
//! Wayland compositors (including scrollable tiling compositors such as Niri) require a
//! valid `xdg-activation-v1` token before moving focus to an existing or newly opened window.
use gtk::prelude::*;
use tauri::{AppHandle, WebviewWindow};
use wayland_client::{
    Connection, Dispatch, Proxy, QueueHandle,
    backend::{Backend, ObjectId},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{wl_registry::WlRegistry, wl_surface::WlSurface},
};
use wayland_protocols::xdg::activation::v1::client::xdg_activation_v1::XdgActivationV1;

struct ActivationState;

impl Dispatch<WlRegistry, GlobalListContents> for ActivationState {
    fn event(
        _: &mut Self,
        _: &WlRegistry,
        _: <WlRegistry as Proxy>::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<XdgActivationV1, ()> for ActivationState {
    fn event(
        _: &mut Self,
        _: &XdgActivationV1,
        _: <XdgActivationV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Read an activation token supplied by a Wayland launcher or X11 startup notification.
pub(crate) fn take_env_activation_token() -> Option<String> {
    ["XDG_ACTIVATION_TOKEN", "DESKTOP_STARTUP_ID"]
        .into_iter()
        .find_map(|key| {
            std::env::var(key)
                .ok()
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        })
}

fn activate_wayland_surface(window: &WebviewWindow, token: &str) -> Result<(), String> {
    let handles = crate::blur::window_wayland_handles(window)?;
    let backend = unsafe { Backend::from_foreign_display(handles.display_ptr) };
    let connection = Connection::from_backend(backend);
    let (globals, queue) = registry_queue_init::<ActivationState>(&connection)
        .map_err(|err| format!("Wayland registry init failed: {err}"))?;
    let queue_handle = queue.handle();
    let activation: XdgActivationV1 = globals
        .bind(&queue_handle, 1..=1, ())
        .map_err(|err| format!("xdg-activation-v1 unavailable: {err}"))?;
    let surface_id =
        unsafe { ObjectId::from_ptr(<WlSurface as Proxy>::interface(), handles.surface_ptr) }
            .map_err(|err| format!("invalid Wayland surface: {err}"))?;
    let surface = WlSurface::from_id(&connection, surface_id)
        .map_err(|err| format!("invalid Wayland surface proxy: {err}"))?;

    activation.activate(token.to_owned(), &surface);
    activation.destroy();
    connection
        .flush()
        .map_err(|err| format!("Wayland flush failed: {err}"))?;
    Ok(())
}

/// Show, unminimize, and focus a window on the GTK main thread, forwarding any
/// `xdg-activation-v1` token so Wayland compositors move focus to the target window.
pub(crate) fn present_window(
    app: &AppHandle,
    window: &WebviewWindow,
    activation_token: Option<&str>,
) {
    let win = window.clone();
    let token = activation_token
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_owned);
    let _ = app.run_on_main_thread(move || {
        #[cfg(target_os = "linux")]
        if let Ok(gtk_win) = win.gtk_window() {
            gtk_win.deiconify();
            if !gtk_win.is_visible() {
                gtk_win.show_all();
            }
            if let Some(tok) = token.as_deref() {
                match activate_wayland_surface(&win, tok) {
                    Ok(()) => {
                        tracing::debug!(
                            "[ui] activated window '{}' via xdg-activation-v1",
                            win.label()
                        );
                        return;
                    }
                    Err(err) => {
                        tracing::debug!(
                            "[ui] xdg-activation-v1 skipped for '{}': {err}",
                            win.label()
                        );
                        gtk_win.set_startup_id(tok);
                    }
                }
            }
            gtk_win.present();
            return;
        }
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    });
}
