//! Viewer window sizing, Wayland floating-parent integration, and aspect-ratio fitting.
use crate::video_server::{VideoServer, ViewerBootstrap};
use std::{path::PathBuf, sync::Arc};
use tauri::{
    AppHandle, LogicalSize, Manager, Size, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

pub(crate) const VIEWER_MIN_SIDE: f64 = 140.0;
pub(crate) const VIEWER_TOOLBAR_HEIGHT: f64 = 34.0;
const INITIAL_MAX_WIDTH_RATIO: f64 = 0.72;
const INITIAL_MAX_HEIGHT_RATIO: f64 = 0.78;
const RESIZE_MAX_WIDTH_RATIO: f64 = 0.90;
const RESIZE_MAX_HEIGHT_RATIO: f64 = 0.88;

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct MonitorMetrics {
    pub logical_width: f64,
    pub logical_height: f64,
    pub scale_factor: f64,
}

impl Default for MonitorMetrics {
    fn default() -> Self {
        Self {
            logical_width: 1440.0,
            logical_height: 900.0,
            scale_factor: 1.0,
        }
    }
}

/// Resolve the active display's logical dimensions and HiDPI scale factor.
///
/// Wayland compositors do not report a concept of a "primary monitor" (`primary_monitor()`
/// returns `None`), so we query the target viewer window first, then the `main` window,
/// then `primary_monitor()`, and finally the first entry of `available_monitors()`.
pub(crate) fn active_monitor_metrics(
    app: &AppHandle,
    win: Option<&WebviewWindow>,
) -> MonitorMetrics {
    let monitor = win
        .and_then(|w| w.current_monitor().ok().flatten())
        .or_else(|| {
            app.get_webview_window("main")
                .and_then(|w| w.current_monitor().ok().flatten())
        })
        .or_else(|| app.primary_monitor().ok().flatten())
        .or_else(|| {
            app.available_monitors()
                .ok()
                .and_then(|mut list| (!list.is_empty()).then(|| list.remove(0)))
        });

    let Some(m) = monitor else {
        return MonitorMetrics::default();
    };
    let scale_factor = m.scale_factor().max(0.5);
    let phys = m.size();
    let logical_width = (f64::from(phys.width) / scale_factor).max(VIEWER_MIN_SIDE * 2.0);
    let logical_height = (f64::from(phys.height) / scale_factor).max(VIEWER_MIN_SIDE * 2.0);
    MonitorMetrics {
        logical_width,
        logical_height,
        scale_factor,
    }
}

/// Pick the active stream dimensions, falling back to physical phone dimensions when zero.
pub(crate) fn preferred_screen_dims(
    width: u32,
    height: u32,
    real_width: u32,
    real_height: u32,
) -> (u32, u32) {
    let w = if width > 0 { width } else { real_width };
    let h = if height > 0 { height } else { real_height };
    (w, h)
}

/// Compute initial logical window dimensions directly from the video resolution and the
/// active display's logical size + HiDPI scale factor — preserving the exact video aspect
/// ratio with zero hardcoded orientation boxes.
pub(crate) fn compute_initial_window_size(
    video_w: u32,
    video_h: u32,
    monitor: MonitorMetrics,
) -> (f64, f64) {
    let max_w = (monitor.logical_width * INITIAL_MAX_WIDTH_RATIO).max(VIEWER_MIN_SIDE);
    let max_canvas_h = ((monitor.logical_height * INITIAL_MAX_HEIGHT_RATIO)
        - VIEWER_TOOLBAR_HEIGHT)
        .max(VIEWER_MIN_SIDE);
    if video_w == 0 || video_h == 0 {
        let h = max_canvas_h.min(720.0);
        let w = (h * 9.0 / 20.0).clamp(VIEWER_MIN_SIDE, max_w);
        return (w.round(), (h + VIEWER_TOOLBAR_HEIGHT).round());
    }

    let sf = monitor.scale_factor.max(0.5);
    let native_w = f64::from(video_w) / sf;
    let native_h = f64::from(video_h) / sf;
    let max_scale = (max_w / native_w).min(max_canvas_h / native_h);
    let min_scale = (VIEWER_MIN_SIDE / native_w).max(VIEWER_MIN_SIDE / native_h);
    let scale = max_scale.min(1.0).max(min_scale.min(max_scale));
    (
        (native_w * scale).round(),
        (native_h * scale).round() + VIEWER_TOOLBAR_HEIGHT,
    )
}

/// Fit an existing viewer window snugly to the actual video aspect ratio while
/// reserving fixed logical height for the non-overlapping top toolbar.
pub(crate) fn compute_aspect_fitted_size(
    cur_w: f64,
    cur_h: f64,
    video_w: u32,
    video_h: u32,
    anchor: &str,
    monitor: MonitorMetrics,
) -> Option<(f64, f64)> {
    if video_w == 0 || video_h == 0 || cur_w <= 0.0 || cur_h <= VIEWER_TOOLBAR_HEIGHT {
        return None;
    }
    let aspect = f64::from(video_w) / f64::from(video_h);
    let cur_canvas_h = (cur_h - VIEWER_TOOLBAR_HEIGHT).max(VIEWER_MIN_SIDE);
    let max_w = (monitor.logical_width * RESIZE_MAX_WIDTH_RATIO).max(VIEWER_MIN_SIDE);
    let max_canvas_h = ((monitor.logical_height * RESIZE_MAX_HEIGHT_RATIO) - VIEWER_TOOLBAR_HEIGHT)
        .max(VIEWER_MIN_SIDE);
    let min_w = VIEWER_MIN_SIDE.max(VIEWER_MIN_SIDE * aspect);
    let min_canvas_h = VIEWER_MIN_SIDE.max(VIEWER_MIN_SIDE / aspect);
    let max_fit_w = max_w.min(max_canvas_h * aspect).max(min_w);
    let max_fit_h = (max_fit_w / aspect).max(min_canvas_h);

    let (target_w, target_canvas_h) = match anchor {
        "width" => {
            let w = cur_w.clamp(min_w, max_fit_w);
            (w, w / aspect)
        }
        "height" => {
            let h = cur_canvas_h.clamp(min_canvas_h, max_fit_h);
            (h * aspect, h)
        }
        "orientation" => {
            let area = (cur_w * cur_canvas_h).max(min_w * min_canvas_h);
            let w = (area * aspect).sqrt().clamp(min_w, max_fit_w);
            (w, w / aspect)
        }
        _ => {
            let w = cur_w.min(cur_canvas_h * aspect).clamp(min_w, max_fit_w);
            (w, w / aspect)
        }
    };

    let rw = target_w.round();
    let rh = (target_canvas_h + VIEWER_TOOLBAR_HEIGHT).round();
    if (rw - cur_w).abs() <= 2.0 && (rh - cur_h).abs() <= 2.0 {
        return None;
    }
    Some((rw, rh))
}

pub(crate) async fn launch_viewer_window(
    app: &AppHandle,
    video: Arc<VideoServer>,
    bootstrap: ViewerBootstrap,
    title: &str,
    video_w: u32,
    video_h: u32,
) -> Result<ViewerBootstrap, String> {
    let monitor = active_monitor_metrics(app, None);
    let (width, height) = compute_initial_window_size(video_w, video_h, monitor);
    if let Err(err) = spawn_viewer_window(
        app,
        video.clone(),
        &bootstrap.stream_id,
        title,
        width,
        height,
    ) {
        video.close_stream(&bootstrap.stream_id).await;
        return Err(err);
    }
    Ok(bootstrap)
}

fn spawn_viewer_window(
    app: &AppHandle,
    video: Arc<VideoServer>,
    stream_id: &str,
    title: &str,
    width: f64,
    height: f64,
) -> Result<(), String> {
    let label = format!("viewer-{stream_id}");
    if let Some(existing) = app.get_webview_window(&label) {
        let _ = existing.show();
        let _ = existing.set_focus();
        return Ok(());
    }
    let url = WebviewUrl::App(PathBuf::from(format!(
        "index.html?view=viewer&streamId={stream_id}"
    )));
    let mut builder = WebviewWindowBuilder::new(app, &label, url)
        .title(title)
        .inner_size(width, height)
        .min_inner_size(VIEWER_MIN_SIDE, VIEWER_MIN_SIDE + VIEWER_TOOLBAR_HEIGHT)
        .decorations(false)
        .resizable(true)
        .center();

    // On Wayland tiling compositors (Sway, Hyprland, Niri, River), `xdg_toplevel.set_parent`
    // via `transient_for` keeps viewer windows floating at their exact video aspect ratio.
    // On X11, skip `WM_TRANSIENT_FOR` so viewer windows stay independent (not forced always-on-top
    // over `main` and not hidden when `main` minimizes to tray).
    #[cfg(target_os = "linux")]
    if is_wayland_session()
        && let Some(main_win) = app.get_webview_window("main")
    {
        builder = builder
            .transient_for(&main_win)
            .map_err(|e| format!("{e:#}"))?;
    }

    let win = builder.build().map_err(|e| format!("{e:#}"))?;
    let cleanup_id = stream_id.to_owned();
    win.on_window_event(move |event| {
        if matches!(event, tauri::WindowEvent::Destroyed) {
            let v = video.clone();
            let id = cleanup_id.clone();
            tauri::async_runtime::spawn(async move {
                v.close_stream(&id).await;
            });
        }
    });
    Ok(())
}

#[cfg(target_os = "linux")]
fn is_wayland_session() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var("GDK_BACKEND").ok().as_deref() != Some("x11")
}

pub(crate) fn fit_window_aspect(
    app: &AppHandle,
    stream_id: &str,
    video_w: u32,
    video_h: u32,
    anchor: Option<&str>,
) {
    let label = format!("viewer-{stream_id}");
    let Some(win) = app.get_webview_window(&label) else {
        return;
    };
    if win.is_fullscreen().unwrap_or(false) || win.is_maximized().unwrap_or(false) {
        return;
    }
    let scale = win.scale_factor().unwrap_or(1.0).max(0.5);
    let Ok(phys) = win.inner_size() else {
        return;
    };
    let cur_w = f64::from(phys.width) / scale;
    let cur_h = f64::from(phys.height) / scale;
    let monitor = active_monitor_metrics(app, Some(&win));
    if let Some((tw, th)) = compute_aspect_fitted_size(
        cur_w,
        cur_h,
        video_w,
        video_h,
        anchor.unwrap_or("contain"),
        monitor,
    ) {
        let _ = win.set_size(Size::Logical(LogicalSize::new(tw, th)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_size_matches_exact_portrait_ratio_on_hidpi_laptop() {
        // 2880x1800 @ 2.0x => 1440x900 logical
        let monitor = MonitorMetrics {
            logical_width: 1440.0,
            logical_height: 900.0,
            scale_factor: 2.0,
        };
        let (w, h) = compute_initial_window_size(1200, 2668, monitor);
        assert_eq!((w, h), (300.0, 668.0 + VIEWER_TOOLBAR_HEIGHT));
        assert!(((w / (h - VIEWER_TOOLBAR_HEIGHT)) - (1200.0 / 2668.0)).abs() < 0.005);
    }

    #[test]
    fn initial_size_fits_fractional_scaled_1080p_laptop() {
        // 1920x1080 @ 1.5x => 1280x720 logical
        let monitor = MonitorMetrics {
            logical_width: 1280.0,
            logical_height: 720.0,
            scale_factor: 1.5,
        };
        let (w, h) = compute_initial_window_size(1200, 2668, monitor);
        assert!(h <= 720.0 * INITIAL_MAX_HEIGHT_RATIO + 1.0);
        assert!(w >= VIEWER_MIN_SIDE);
        assert!(((w / (h - VIEWER_TOOLBAR_HEIGHT)) - (1200.0 / 2668.0)).abs() < 0.005);
    }

    #[test]
    fn initial_size_uses_native_1to1_pixels_for_camera_streams_when_fitting() {
        let hidpi = MonitorMetrics {
            logical_width: 1440.0,
            logical_height: 900.0,
            scale_factor: 2.0,
        };
        // 1280x720 at 2x scale is 640x360 logical canvas + dedicated top bar
        assert_eq!(
            compute_initial_window_size(1280, 720, hidpi),
            (640.0, 360.0 + VIEWER_TOOLBAR_HEIGHT)
        );

        let standard = MonitorMetrics {
            logical_width: 1920.0,
            logical_height: 1080.0,
            scale_factor: 1.0,
        };
        assert_eq!(
            compute_initial_window_size(1280, 720, standard),
            (1280.0, 720.0 + VIEWER_TOOLBAR_HEIGHT)
        );
    }

    #[test]
    fn aspect_fit_allows_shrinking_both_horizontal_and_vertical_edges() {
        let monitor = MonitorMetrics::default();
        let by_w = compute_aspect_fitted_size(
            200.0,
            760.0 + VIEWER_TOOLBAR_HEIGHT,
            1200,
            2668,
            "width",
            monitor,
        )
        .expect("narrowing width must shrink height");
        assert_eq!(by_w.0, 200.0);
        assert!(((by_w.1 - VIEWER_TOOLBAR_HEIGHT) - 445.0).abs() <= 1.0);

        let by_h = compute_aspect_fitted_size(
            387.0,
            500.0 + VIEWER_TOOLBAR_HEIGHT,
            1200,
            2668,
            "height",
            monitor,
        )
        .expect("shortening height must narrow width");
        assert_eq!(by_h.1, 500.0 + VIEWER_TOOLBAR_HEIGHT);
        assert!((by_h.0 - 225.0).abs() <= 1.0);
    }

    #[test]
    fn aspect_fit_skips_noop_and_handles_orientation_flip() {
        let monitor = MonitorMetrics::default();
        assert!(
            compute_aspect_fitted_size(
                300.0,
                668.0 + VIEWER_TOOLBAR_HEIGHT,
                1200,
                2668,
                "contain",
                monitor,
            )
            .is_none()
        );

        let rotated = compute_aspect_fitted_size(
            300.0,
            668.0 + VIEWER_TOOLBAR_HEIGHT,
            2668,
            1200,
            "orientation",
            monitor,
        )
        .expect("rotation to landscape should resize");
        let rotated_canvas_h = rotated.1 - VIEWER_TOOLBAR_HEIGHT;
        assert!(rotated.0 > rotated_canvas_h);
        assert!(((rotated.0 / rotated_canvas_h) - (2668.0 / 1200.0)).abs() < 0.02);
    }
}
