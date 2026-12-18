//! Wayland `ext-background-effect-v1` blur for the main window.
//!
//! Asks the Wayland compositor to blur behind the translucent shell region of
//! the main window's `wl_surface`, and tears down protocol objects before GTK
//! unrealizes or destroys the surface.
use gtk::gdk::prelude::DisplayExtManual;
use gtk::glib::{SignalHandlerId, translate::ToGlibPtr};
use gtk::prelude::*;
use std::cell::RefCell;
use tauri::{AppHandle, Manager};
use wayland_client::{
    Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum,
    backend::{Backend, ObjectId},
    globals::{GlobalListContents, registry_queue_init},
    protocol::{
        wl_compositor::WlCompositor, wl_region::WlRegion, wl_registry::WlRegistry,
        wl_surface::WlSurface,
    },
};
use wayland_protocols::ext::background_effect::v1::client::{
    ext_background_effect_manager_v1::{self, Capability, ExtBackgroundEffectManagerV1},
    ext_background_effect_surface_v1::ExtBackgroundEffectSurfaceV1,
};
use wayland_sys::client::{wl_display, wl_proxy};

unsafe extern "C" {
    fn gdk_wayland_window_get_wl_surface(window: *mut gtk::gdk::ffi::GdkWindow) -> *mut wl_proxy;
    fn gdk_wayland_display_get_wl_display(
        display: *mut gtk::gdk::ffi::GdkDisplay,
    ) -> *mut wl_display;
}

struct WaylandWindowHandles {
    gtk_window: gtk::ApplicationWindow,
    display_ptr: *mut wl_display,
    surface_ptr: *mut wl_proxy,
}

fn main_wayland_handles(app: &AppHandle) -> Result<WaylandWindowHandles, String> {
    let window = app
        .get_webview_window("main")
        .ok_or_else(|| "main window is not available".to_string())?;
    let gtk_window = window
        .gtk_window()
        .map_err(|err| format!("GTK window unavailable: {err:#}"))?;
    if !gtk_window.is_realized() {
        gtk_window.realize();
    }
    let gdk_window = gtk_window
        .window()
        .ok_or_else(|| "main window has no GDK surface".to_string())?;
    let display = gdk_window.display();
    if !display.backend().is_wayland() {
        return Err("background blur requires a Wayland session".into());
    }
    let surface_ptr = unsafe { gdk_wayland_window_get_wl_surface(gdk_window.to_glib_none().0) };
    let display_ptr = unsafe { gdk_wayland_display_get_wl_display(display.to_glib_none().0) };
    if surface_ptr.is_null() || display_ptr.is_null() {
        return Err("could not access the Wayland surface".into());
    }
    Ok(WaylandWindowHandles {
        gtk_window,
        display_ptr,
        surface_ptr,
    })
}

struct BlurState {
    blur_capable: bool,
}

impl Dispatch<WlRegistry, GlobalListContents> for BlurState {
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

impl Dispatch<WlCompositor, ()> for BlurState {
    fn event(
        _: &mut Self,
        _: &WlCompositor,
        _: <WlCompositor as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<WlRegion, ()> for BlurState {
    fn event(
        _: &mut Self,
        _: &WlRegion,
        _: <WlRegion as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtBackgroundEffectManagerV1, ()> for BlurState {
    fn event(
        state: &mut Self,
        _: &ExtBackgroundEffectManagerV1,
        event: <ExtBackgroundEffectManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let ext_background_effect_manager_v1::Event::Capabilities {
            flags: WEnum::Value(flags),
        } = event
        {
            state.blur_capable = flags.contains(Capability::Blur);
        }
    }
}

impl Dispatch<ExtBackgroundEffectSurfaceV1, ()> for BlurState {
    fn event(
        _: &mut Self,
        _: &ExtBackgroundEffectSurfaceV1,
        _: <ExtBackgroundEffectSurfaceV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

/// Bind `ext-background-effect-v1` on a temporary Wayland guest connection and
/// wait for the compositor's `capabilities` event to verify `Capability::Blur`.
fn probe_blur_capability(display_ptr: *mut wl_display) -> Result<(), String> {
    let backend = unsafe { Backend::from_foreign_display(display_ptr) };
    let connection = Connection::from_backend(backend);
    let (globals, mut queue) = registry_queue_init::<BlurState>(&connection)
        .map_err(|err| format!("Wayland registry init failed: {err}"))?;
    let queue_handle = queue.handle();

    let manager: ExtBackgroundEffectManagerV1 = globals
        .bind(&queue_handle, 1..=1, ())
        .map_err(|err| format!("ext-background-effect-v1 unavailable: {err}"))?;
    let mut state = BlurState {
        blur_capable: false,
    };
    queue
        .roundtrip(&mut state)
        .map_err(|err| format!("Wayland capabilities roundtrip failed: {err}"))?;

    manager.destroy();
    let _ = connection.flush();

    if !state.blur_capable {
        return Err(
            "compositor does not advertise ext-background-effect-v1 blur capability".into(),
        );
    }
    Ok(())
}

struct BlurContext {
    surface_ptr: usize,
    connection: Connection,
    _queue: EventQueue<BlurState>,
    effect: ExtBackgroundEffectSurfaceV1,
    unrealize_handler: Option<(gtk::ApplicationWindow, SignalHandlerId)>,
}

impl BlurContext {
    fn new(handles: &WaylandWindowHandles) -> Result<Self, String> {
        let backend = unsafe { Backend::from_foreign_display(handles.display_ptr) };
        let connection = Connection::from_backend(backend);
        let (globals, mut queue) = registry_queue_init::<BlurState>(&connection)
            .map_err(|err| format!("Wayland registry init failed: {err}"))?;
        let queue_handle = queue.handle();

        let manager: ExtBackgroundEffectManagerV1 = globals
            .bind(&queue_handle, 1..=1, ())
            .map_err(|err| format!("ext-background-effect-v1 unavailable: {err}"))?;
        let compositor: WlCompositor = globals
            .bind(&queue_handle, 1..=1, ())
            .map_err(|err| format!("wl_compositor unavailable: {err}"))?;

        let mut state = BlurState {
            blur_capable: false,
        };
        queue
            .roundtrip(&mut state)
            .map_err(|err| format!("Wayland capabilities roundtrip failed: {err}"))?;
        if !state.blur_capable {
            manager.destroy();
            let _ = connection.flush();
            return Err(
                "compositor does not advertise ext-background-effect-v1 blur capability".into(),
            );
        }

        let surface_id =
            unsafe { ObjectId::from_ptr(<WlSurface as Proxy>::interface(), handles.surface_ptr) }
                .map_err(|err| format!("invalid Wayland surface: {err}"))?;
        let surface = WlSurface::from_id(&connection, surface_id)
            .map_err(|err| format!("invalid Wayland surface proxy: {err}"))?;

        let effect = manager.get_background_effect(&surface, &queue_handle, ());
        let region = compositor.create_region(&queue_handle, ());
        region.add(0, 0, i32::MAX / 2, i32::MAX / 2);
        effect.set_blur_region(Some(&region));

        // Per ext-background-effect-v1: `set_blur_region` has copy semantics so `wl_region`
        // can be destroyed immediately, and destroying the manager leaves `effect` active.
        region.destroy();
        manager.destroy();
        connection
            .flush()
            .map_err(|err| format!("Wayland flush failed: {err}"))?;

        let surface_ptr = handles.surface_ptr as usize;
        let handler_id = handles.gtk_window.connect_unrealize(move |_| {
            clear_surface(surface_ptr);
        });

        Ok(Self {
            surface_ptr,
            connection,
            _queue: queue,
            effect,
            unrealize_handler: Some((handles.gtk_window.clone(), handler_id)),
        })
    }

    /// Tear down Wayland protocol objects while GTK's `GdkDisplay` is still alive.
    /// Intentionally not done in `Drop` because main-thread `thread_local!` drops
    /// may execute after GTK has already disconnected `wl_display`.
    fn teardown(mut self) {
        if let Some((window, handler_id)) = self.unrealize_handler.take() {
            window.disconnect(handler_id);
        }
        self.effect.destroy();
        let _ = self.connection.flush();
    }
}

thread_local! {
    static BLUR: RefCell<Option<BlurContext>> = const { RefCell::new(None) };
}

fn clear_surface(surface_ptr: usize) {
    let existing = BLUR.with(|slot| {
        let mut slot = slot.borrow_mut();
        if slot
            .as_ref()
            .is_some_and(|ctx| ctx.surface_ptr == surface_ptr)
        {
            slot.take()
        } else {
            None
        }
    });
    if let Some(ctx) = existing {
        ctx.teardown();
    }
}

/// Probe Wayland `ext-background-effect-v1` blur capability without eagerly
/// attaching an effect object to the main window. Must run on the GTK main thread.
pub(crate) fn supported(app: &AppHandle) -> bool {
    let handles = match main_wayland_handles(app) {
        Ok(handles) => handles,
        Err(err) => {
            tracing::info!("[ui] background blur unavailable: {err}");
            return false;
        }
    };
    let current_surface = handles.surface_ptr as usize;
    let already_active = BLUR.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.surface_ptr == current_surface)
    });
    if already_active {
        return true;
    }
    match probe_blur_capability(handles.display_ptr) {
        Ok(()) => true,
        Err(err) => {
            tracing::info!("[ui] background blur unavailable: {err}");
            false
        }
    }
}

/// Apply or clear the background blur. Must run on the GTK main thread.
pub(crate) fn apply(app: &AppHandle, enabled: bool) -> Result<(), String> {
    if !enabled {
        let existing = BLUR.with(|slot| slot.borrow_mut().take());
        if let Some(ctx) = existing {
            ctx.teardown();
            queue_draw(app);
        }
        return Ok(());
    }

    let handles = main_wayland_handles(app)?;
    let current_surface = handles.surface_ptr as usize;

    let stale = BLUR.with(|slot| {
        let mut slot = slot.borrow_mut();
        match slot.as_ref() {
            Some(ctx) if ctx.surface_ptr == current_surface => None,
            Some(_) => slot.take(),
            None => None,
        }
    });
    if let Some(ctx) = stale {
        ctx.teardown();
    }

    let already_active = BLUR.with(|slot| {
        slot.borrow()
            .as_ref()
            .is_some_and(|ctx| ctx.surface_ptr == current_surface)
    });
    if !already_active {
        let ctx = BlurContext::new(&handles)?;
        let replaced = BLUR.with(|slot| slot.borrow_mut().replace(ctx));
        if let Some(old) = replaced {
            old.teardown();
        }
    }

    handles.gtk_window.queue_draw();
    Ok(())
}

fn queue_draw(app: &AppHandle) {
    if let Some(window) = app.get_webview_window("main")
        && let Ok(gtk_window) = window.gtk_window()
    {
        gtk_window.queue_draw();
    }
}
