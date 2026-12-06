use crate::input;
use crate::notices::Notice;
use crate::settings;
use crate::settings::{OverlayPosition, OverlayStyle};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tauri::{AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize};

#[cfg(not(target_os = "macos"))]
use log::debug;

#[cfg(not(target_os = "macos"))]
use tauri::WebviewWindowBuilder;

#[cfg(target_os = "macos")]
use tauri::WebviewUrl;

#[cfg(target_os = "macos")]
use tauri_nspanel::{tauri_panel, CollectionBehavior, PanelBuilder, PanelLevel, StyleMask};

#[cfg(target_os = "linux")]
use crate::utils;

#[cfg(target_os = "linux")]
use gtk_layer_shell::{Edge, KeyboardMode, Layer, LayerShell};

#[cfg(target_os = "macos")]
tauri_panel! {
    panel!(RecordingOverlayPanel {
        config: {
            can_become_key_window: false,
            is_floating_panel: true
        }
    })
}

// Native overlay window sizes (logical points). One window is reused for every
// state and resized in `show_overlay_state`; each size need only be at least as
// large as the card it hosts (the `--ov-*` vars in RecordingOverlay.css). The
// card is CSS-anchored flush to the screen edge, so window height doesn't move
// where the card sits — only OVERLAY_TOP_OFFSET / OVERLAY_BOTTOM_OFFSET do. Keep
// these in sync with the CSS card geometry.
//
// On Windows these sizes are additionally multiplied by the accessibility text
// scale (see windows_text_scale_factor), which WebView2 applies as a zoom.
//
// Compact overlay (Minimal / transcribing / processing): the 40h pill animates
// width from 172 (--ov-rest-w) to 216 (--ov-work-w) and expands from center, so
// the window must fit the widest state plus a little slack. The longest notice
// titles need nearly all of it.
const OVERLAY_WIDTH: f64 = 266.0;
const OVERLAY_HEIGHT: f64 = 50.0;

// Actual is 394x118, just a little extra
const OVERLAY_STREAM_WIDTH: f64 = 400.0;
const OVERLAY_STREAM_HEIGHT: f64 = 120.0;

const NOTICE_STATE: &str = "notice";
const LIVE_NOTICE_STATE: &str = "live_notice";

/// How long a notice holds before the overlay fades it.
const NOTICE_HOLD: Duration = Duration::from_secs(4);

/// How long the frontend's fade-out runs before the window is unmapped.
const HIDE_FADE: Duration = Duration::from_millis(300);

fn is_live_state(state: &str) -> bool {
    state == "streaming" || state == LIVE_NOTICE_STATE
}

/// The notice form that matches the session it replaces, so the window never
/// changes size for one. A notice with no session gets the compact form.
fn notice_state(session_is_live: bool) -> &'static str {
    if session_is_live {
        LIVE_NOTICE_STATE
    } else {
        NOTICE_STATE
    }
}

/// Overlay window size (logical) for a given UI state.
fn overlay_dimensions(state: &str) -> (f64, f64) {
    if is_live_state(state) {
        (OVERLAY_STREAM_WIDTH, OVERLAY_STREAM_HEIGHT)
    } else {
        (OVERLAY_WIDTH, OVERLAY_HEIGHT)
    }
}

/// What the overlay was last asked to show.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OverlayContent {
    Hidden,
    /// A recording or transcribing session; `live` when it uses the Live window.
    Session {
        live: bool,
    },
    /// A notice, sized like the session it replaced.
    Notice {
        live: bool,
    },
}

/// The overlay's one lifecycle.
///
/// Every request (show, notice, hide) takes the next generation synchronously
/// in its caller, under this lock, so requests are ordered by call order and
/// `content` is always the latest request. The window work then runs on the
/// main thread, and every deferred step (show, fade, unmap, notice hold) first
/// checks that its generation is still the latest. Main-thread closures run in
/// FIFO order and each request queues its own step after the one it supersedes,
/// so a stale step is skipped and the window ends in the newest request's state.
struct OverlayState {
    generation: u64,
    content: OverlayContent,
    /// Whether the window is currently sized for the Live layout. Set on the
    /// main thread when a show is applied; read there when repositioning.
    #[cfg(target_os = "windows")]
    window_live: bool,
}

impl OverlayState {
    const fn new() -> Self {
        Self {
            generation: 0,
            content: OverlayContent::Hidden,
            #[cfg(target_os = "windows")]
            window_live: false,
        }
    }

    /// Makes `content` the latest request and returns its generation.
    fn request(&mut self, content: OverlayContent) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.content = content;
        self.generation
    }

    fn is_current(&self, generation: u64) -> bool {
        self.generation == generation
    }

    /// Requests a notice in the layout of whatever it replaces, so the window
    /// never changes size for one. Returns its generation and layout.
    fn request_notice(&mut self) -> (u64, bool) {
        let live = match self.content {
            OverlayContent::Session { live } | OverlayContent::Notice { live } => live,
            OverlayContent::Hidden => false,
        };
        (self.request(OverlayContent::Notice { live }), live)
    }

    /// Requests a hide only if `generation` is still the latest request.
    fn request_hide_if_current(&mut self, generation: u64) -> Option<u64> {
        self.is_current(generation)
            .then(|| self.request(OverlayContent::Hidden))
    }

    /// Requests a hide only if the latest request is a notice.
    fn request_hide_if_notice(&mut self) -> Option<u64> {
        matches!(self.content, OverlayContent::Notice { .. })
            .then(|| self.request(OverlayContent::Hidden))
    }
}

static OVERLAY_STATE: Mutex<OverlayState> = Mutex::new(OverlayState::new());

/// Never hold the guard across `run_on_main_thread`: it runs the closure
/// inline on the main thread, and the closure locks again.
fn overlay_state() -> MutexGuard<'static, OverlayState> {
    OVERLAY_STATE.lock().unwrap_or_else(PoisonError::into_inner)
}

fn is_current(generation: u64) -> bool {
    overlay_state().is_current(generation)
}

static LAST_MIC_LEVEL_EMIT: AtomicU64 = AtomicU64::new(0);
const EMIT_THROTTLE_MS: u64 = 33; // ~30 FPS

#[cfg(target_os = "macos")]
const OVERLAY_TOP_OFFSET: f64 = 46.0;
#[cfg(any(target_os = "windows", target_os = "linux"))]
const OVERLAY_TOP_OFFSET: f64 = 4.0;

#[cfg(target_os = "macos")]
const OVERLAY_BOTTOM_OFFSET: f64 = 15.0;

#[cfg(target_os = "linux")]
const OVERLAY_BOTTOM_OFFSET: f64 = 40.0;

/// Windows measures it from the work area's bottom, which is the top of a
/// bottom taskbar: the gap Windows leaves above its own flyouts.
#[cfg(target_os = "windows")]
const OVERLAY_BOTTOM_OFFSET: f64 = 12.0;

/// Configures the edge and offset of a GTK layer surface. gtk-layer-shell
/// commits anchor and margin changes itself, including while the surface is
/// mapped, so changing position does not require a manual hide/show cycle.
#[cfg(target_os = "linux")]
fn configure_layer_shell_position(gtk_window: &gtk::ApplicationWindow, position: OverlayPosition) {
    let (edge, opposite_edge, margin) = match position {
        OverlayPosition::Top => (Edge::Top, Edge::Bottom, OVERLAY_TOP_OFFSET),
        OverlayPosition::Bottom => (Edge::Bottom, Edge::Top, OVERLAY_BOTTOM_OFFSET),
    };

    gtk_window.set_anchor(edge, true);
    gtk_window.set_anchor(opposite_edge, false);
    gtk_window.set_layer_shell_margin(edge, margin.round() as i32);
    gtk_window.set_layer_shell_margin(opposite_edge, 0);
}

/// Configures a GTK layer surface before it is shown.
///
/// Tauri's normal `set_size` path calls `gtk_window_resize`, but layer surfaces
/// derive their dimensions from GTK's size request. gtk-layer-shell documents
/// the `set_size_request` + `resize(1, 1)` sequence for forcing a new size.
#[cfg(target_os = "linux")]
fn configure_layer_shell_surface(
    gtk_window: &gtk::ApplicationWindow,
    position: OverlayPosition,
    width: f64,
    height: f64,
) {
    use gtk::prelude::{GtkWindowExt, WidgetExt};

    configure_layer_shell_position(gtk_window, position);

    gtk_window.set_size_request(
        width.round().max(1.0) as i32,
        height.round().max(1.0) as i32,
    );
    gtk_window.resize(1, 1);
}

/// Initializes GTK layer shell for Linux overlay window
/// Returns true if layer shell was successfully initialized, false otherwise
#[cfg(target_os = "linux")]
fn init_gtk_layer_shell(overlay_window: &tauri::webview::WebviewWindow) -> bool {
    if utils::env_flag_enabled("HANDY_NO_GTK_LAYER_SHELL") {
        debug!("Skipping GTK layer shell init (HANDY_NO_GTK_LAYER_SHELL is enabled)");
        return false;
    }

    if !gtk_layer_shell::is_supported() {
        return false;
    }

    // Try to get the GTK window from the Tauri webview
    if let Ok(gtk_window) = overlay_window.gtk_window() {
        gtk_window.init_layer_shell();
        gtk_window.set_layer(Layer::Overlay);
        gtk_window.set_keyboard_mode(KeyboardMode::None);
        gtk_window.set_exclusive_zone(0);

        let overlay_position = settings::get_settings(overlay_window.app_handle()).overlay_position;
        configure_layer_shell_surface(&gtk_window, overlay_position, OVERLAY_WIDTH, OVERLAY_HEIGHT);

        let initialized = gtk_window.is_layer_window();
        LAYER_SHELL_ACTIVE.store(initialized, Ordering::SeqCst);
        return initialized;
    }
    false
}

/// Forces a window to be topmost using Win32 API (Windows only)
/// This is more reliable than Tauri's set_always_on_top which can be overridden
#[cfg(target_os = "windows")]
fn force_overlay_topmost(overlay_window: &tauri::webview::WebviewWindow) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPos, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
    };

    // Clone because run_on_main_thread takes 'static
    let overlay_clone = overlay_window.clone();

    // Make sure the Win32 call happens on the UI thread
    let _ = overlay_clone.clone().run_on_main_thread(move || {
        if let Ok(hwnd) = overlay_clone.hwnd() {
            unsafe {
                // Force Z-order: make this window topmost without changing size/pos or stealing focus
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
                );
            }
        }
    });
}

fn get_monitor_with_cursor(app_handle: &AppHandle) -> Option<tauri::Monitor> {
    if let Some(mouse_location) = input::get_cursor_position(app_handle) {
        if let Ok(monitors) = app_handle.available_monitors() {
            for monitor in monitors {
                // On Windows both the cursor (enigo -> GetCursorPos) and the
                // monitor bounds are physical pixels, so compare them directly.
                #[cfg(target_os = "windows")]
                if is_mouse_within_monitor(mouse_location, monitor.position(), monitor.size()) {
                    return Some(monitor);
                }

                // macOS/Linux: enigo returns logical coords, so scale the bounds down.
                #[cfg(not(target_os = "windows"))]
                {
                    let scale = monitor.scale_factor();
                    let pos = PhysicalPosition::new(
                        (monitor.position().x as f64 / scale) as i32,
                        (monitor.position().y as f64 / scale) as i32,
                    );
                    let size = PhysicalSize::new(
                        (monitor.size().width as f64 / scale) as u32,
                        (monitor.size().height as f64 / scale) as u32,
                    );
                    if is_mouse_within_monitor(mouse_location, &pos, &size) {
                        return Some(monitor);
                    }
                }
            }
        }
    }

    app_handle.primary_monitor().ok().flatten()
}

fn is_mouse_within_monitor(
    mouse_pos: (i32, i32),
    monitor_pos: &PhysicalPosition<i32>,
    monitor_size: &PhysicalSize<u32>,
) -> bool {
    let (mouse_x, mouse_y) = mouse_pos;
    let PhysicalPosition {
        x: monitor_x,
        y: monitor_y,
    } = *monitor_pos;
    let PhysicalSize {
        width: monitor_width,
        height: monitor_height,
    } = *monitor_size;

    mouse_x >= monitor_x
        && mouse_x < (monitor_x + monitor_width as i32)
        && mouse_y >= monitor_y
        && mouse_y < (monitor_y + monitor_height as i32)
}

/// Returns overlay position in logical coordinates (points on macOS).
///
/// The Bottom anchor uses the work area, so the overlay sits above the macOS
/// Dock (visibleFrame) and the Windows taskbar, or at the screen edge when
/// they hide. On macOS this relies on tauri 2.11's work_area.position.y fix
/// (#14655), the same bug that led PR #969 to abandon work_area for full
/// monitor bounds. Top, and Linux, keep full monitor bounds plus the fixed
/// offsets (work_area is unreliable on Wayland).
///
/// We must use LogicalPosition (not PhysicalPosition) because Tauri/tao
/// converts PhysicalPosition using the scale factor of the monitor the window
/// is *currently* on, which is wrong when moving cross-monitor. Windows uses
/// `place_windows_overlay` instead (no single logical space across mixed DPI).
fn calculate_overlay_position(
    app_handle: &AppHandle,
    width: f64,
    height: f64,
) -> Option<(f64, f64)> {
    let edge = settings::get_settings(app_handle).overlay_position;
    calculate_edge_position(app_handle, width, height, edge)
}

/// [`calculate_overlay_position`] for a window on `edge` of the screen.
fn calculate_edge_position(
    app_handle: &AppHandle,
    width: f64,
    height: f64,
    edge: OverlayPosition,
) -> Option<(f64, f64)> {
    let monitor = get_monitor_with_cursor(app_handle)?;
    let scale = monitor.scale_factor();
    let monitor_x = monitor.position().x as f64 / scale;
    let monitor_y = monitor.position().y as f64 / scale;
    let monitor_width = monitor.size().width as f64 / scale;

    let x = monitor_x + (monitor_width - width) / 2.0;
    let y = match edge {
        OverlayPosition::Top => monitor_y + OVERLAY_TOP_OFFSET,
        OverlayPosition::Bottom => {
            // work_area.position shares monitor.position's global coordinate
            // space, so no monitor offset is added.
            #[cfg(any(target_os = "macos", target_os = "windows"))]
            let bottom = {
                let wa = monitor.work_area();
                (wa.position.y as f64 + wa.size.height as f64) / scale
            };
            #[cfg(target_os = "linux")]
            let bottom = monitor_y + monitor.size().height as f64 / scale;

            bottom - height - OVERLAY_BOTTOM_OFFSET
        }
    };

    Some((x, y))
}

/// Current overlay window size in logical units (points), for repositioning
/// without assuming a fixed size (compact vs. streaming).
#[cfg(not(target_os = "windows"))]
fn current_overlay_logical_size(window: &tauri::webview::WebviewWindow) -> Option<(f64, f64)> {
    let size = window.inner_size().ok()?;
    let scale = window.scale_factor().ok()?;
    Some((size.width as f64 / scale, size.height as f64 / scale))
}

/// Windows accessibility text size (Settings > Accessibility > Text size), a
/// separate axis from display scaling that WebView2 applies as a document zoom.
#[cfg(target_os = "windows")]
fn windows_text_scale_factor() -> f64 {
    // Absent until the user moves the slider off 100%; stored as a percentage.
    winreg::RegKey::predef(winreg::enums::HKEY_CURRENT_USER)
        .open_subkey(r"Software\Microsoft\Accessibility")
        .and_then(|key| key.get_value::<u32, _>("TextScaleFactor"))
        .map(|percent| (percent as f64 / 100.0).clamp(1.0, 2.25))
        .unwrap_or(1.0)
}

/// Overlay rectangle in the destination monitor's physical pixels, so nothing
/// is converted through the window's previous-monitor DPI. `area` is that
/// monitor's work area: the screen minus the taskbar, on whichever edge and
/// however tall it is (all of the screen when it auto-hides).
#[cfg(target_os = "windows")]
fn windows_overlay_bounds(
    area_position: PhysicalPosition<i32>,
    area_size: PhysicalSize<u32>,
    scale: f64,
    text_scale: f64,
    logical_width: f64,
    logical_height: f64,
    overlay_position: OverlayPosition,
) -> (i32, i32, i32, i32) {
    // Grow the window with the text scale; offsets stay DPI-only since the
    // card sits flush against the window's screen-edge side.
    let content_scale = scale * text_scale;
    let width = (logical_width * content_scale).round().max(1.0) as i32;
    let height = (logical_height * content_scale).round().max(1.0) as i32;
    let x = (area_position.x as f64 + (area_size.width as f64 - width as f64) / 2.0).round() as i32;
    let y = match overlay_position {
        OverlayPosition::Top => {
            (area_position.y as f64 + OVERLAY_TOP_OFFSET * scale).round() as i32
        }
        OverlayPosition::Bottom => (area_position.y as f64 + area_size.height as f64
            - height as f64
            - OVERLAY_BOTTOM_OFFSET * scale)
            .round() as i32,
    };

    (x, y, width, height)
}

/// [`windows_overlay_bounds`] for a bar the user dragged to `spot`: its
/// anchored edge on `spot.y` and centred on `spot.x`, kept inside `area` (the
/// work area of the monitor `spot` is on), so it's never dropped over the
/// taskbar or half off the screen.
#[cfg(target_os = "windows")]
#[allow(clippy::too_many_arguments)]
fn windows_spot_bounds(
    spot: settings::OverlaySpot,
    area_position: PhysicalPosition<i32>,
    area_size: PhysicalSize<u32>,
    scale: f64,
    text_scale: f64,
    logical_width: f64,
    logical_height: f64,
    edge: OverlayPosition,
) -> (i32, i32, i32, i32) {
    let content_scale = scale * text_scale;
    let width = (logical_width * content_scale).round().max(1.0) as i32;
    let height = (logical_height * content_scale).round().max(1.0) as i32;
    let x = spot.x - width / 2;
    let y = match edge {
        OverlayPosition::Top => spot.y,
        OverlayPosition::Bottom => spot.y - height,
    };
    let right = area_position.x + area_size.width as i32 - width;
    let bottom = area_position.y + area_size.height as i32 - height;
    let x = x.clamp(area_position.x, right.max(area_position.x));
    let y = y.clamp(area_position.y, bottom.max(area_position.y));
    (x, y, width, height)
}

/// The spot a bar whose window is at `(x, y, width, height)` sits on: the
/// inverse of [`windows_spot_bounds`].
#[cfg(target_os = "windows")]
fn windows_spot_of(
    (x, y, width, height): (i32, i32, i32, i32),
    edge: OverlayPosition,
) -> settings::OverlaySpot {
    settings::OverlaySpot {
        x: x + width / 2,
        y: match edge {
            OverlayPosition::Top => y,
            OverlayPosition::Bottom => y + height,
        },
    }
}

/// The monitor `spot` is on, if it's still connected.
#[cfg(target_os = "windows")]
fn monitor_at_spot(
    app_handle: &AppHandle,
    spot: settings::OverlaySpot,
    edge: OverlayPosition,
) -> Option<tauri::Monitor> {
    // A bottom spot is the bar's bottom edge, one pixel below the bar itself.
    let probe = match edge {
        OverlayPosition::Top => (spot.x, spot.y),
        OverlayPosition::Bottom => (spot.x, spot.y - 1),
    };
    app_handle
        .available_monitors()
        .ok()?
        .into_iter()
        .find(|monitor| is_mouse_within_monitor(probe, monitor.position(), monitor.size()))
}

/// Moves and sizes the overlay in one native SetWindowPos, bypassing tao's
/// current-DPI logical conversion that mislands cross-monitor moves.
#[cfg(target_os = "windows")]
fn place_windows_overlay(
    app_handle: &AppHandle,
    overlay_window: &tauri::webview::WebviewWindow,
    logical_width: f64,
    logical_height: f64,
) -> Result<(), String> {
    let edge = settings::get_settings(app_handle).overlay_position;
    place_windows_edge_window(
        app_handle,
        overlay_window,
        logical_width,
        logical_height,
        edge,
    )
}

/// [`place_windows_overlay`] for a window on `edge` of the screen.
#[cfg(target_os = "windows")]
fn place_windows_edge_window(
    app_handle: &AppHandle,
    overlay_window: &tauri::webview::WebviewWindow,
    logical_width: f64,
    logical_height: f64,
    edge: OverlayPosition,
) -> Result<(), String> {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowPos, SWP_NOACTIVATE, SWP_NOZORDER};

    let text_scale = windows_text_scale_factor();
    // Where the user dragged the bars, while that monitor is connected;
    // otherwise centred on the edge of the screen the cursor is on.
    let dragged = settings::get_settings(app_handle)
        .overlay_spot
        .and_then(|spot| Some((spot, monitor_at_spot(app_handle, spot, edge)?)));
    let monitor = match &dragged {
        Some((_, monitor)) => monitor.clone(),
        None => get_monitor_with_cursor(app_handle)
            .ok_or_else(|| "failed to determine the monitor containing the cursor".to_string())?,
    };
    // Inside the work area, never over the taskbar. Both are always on top and
    // the one raised last wins, so a click on the taskbar would cover the part
    // of a window that overlaps it, such as the bottom of the meeting bar.
    let area = monitor.work_area();
    let (x, y, width, height) = match dragged {
        Some((spot, _)) => windows_spot_bounds(
            spot,
            area.position,
            area.size,
            monitor.scale_factor(),
            text_scale,
            logical_width,
            logical_height,
            edge,
        ),
        None => windows_overlay_bounds(
            area.position,
            area.size,
            monitor.scale_factor(),
            text_scale,
            logical_width,
            logical_height,
            edge,
        ),
    };
    let hwnd = overlay_window
        .hwnd()
        .map_err(|error| format!("failed to get overlay window handle: {error}"))?;

    unsafe {
        SetWindowPos(
            hwnd,
            None,
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_NOZORDER,
        )
        .map_err(|error| format!("failed to set overlay bounds: {error}"))?;
    }

    log::debug!(
        "windows overlay bounds: x={} y={} width={} height={} scale={} text_scale={}",
        x,
        y,
        width,
        height,
        monitor.scale_factor(),
        text_scale
    );
    Ok(())
}

/// Creates the recording overlay window and keeps it hidden by default
#[cfg(not(target_os = "macos"))]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    // On Linux (Wayland), monitor detection often fails, but we don't need exact coordinates
    // for Layer Shell as we use anchors. On other platforms, we require a monitor.
    #[cfg(not(target_os = "linux"))]
    {
        let position = calculate_overlay_position(app_handle, OVERLAY_WIDTH, OVERLAY_HEIGHT);
        if position.is_none() {
            debug!("Failed to determine overlay position, not creating overlay window");
            return;
        }
    }

    // On X11 the overlay must stay resizable. tao turns resizing off on the
    // first map, and GTK then sizes a non-resizable window to its content's
    // natural size, which WebKitWebView reports as 200px tall. The window
    // grew past the 50px its position was computed for, and the card, anchored
    // to the window's bottom edge, was drawn below the screen (#1950). The
    // window has no decorations, so this offers the user nothing new.
    #[cfg(target_os = "linux")]
    let resizable = !utils::is_wayland();
    #[cfg(not(target_os = "linux"))]
    let resizable = false;

    // Position starts unset — update_overlay_position() sets the correct
    // LogicalPosition before the overlay is shown.
    let mut builder = WebviewWindowBuilder::new(
        app_handle,
        "recording_overlay",
        tauri::WebviewUrl::App("src/overlay/index.html".into()),
    )
    .title("Recording")
    .resizable(resizable)
    .inner_size(OVERLAY_WIDTH, OVERLAY_HEIGHT)
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    .focusable(false)
    .focused(false)
    .visible(false);

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    #[allow(unused_variables)]
    match builder.build() {
        Ok(window) => {
            #[cfg(target_os = "linux")]
            {
                // Try to initialize GTK layer shell, ignore errors if compositor doesn't support it
                if init_gtk_layer_shell(&window) {
                    debug!("GTK layer shell initialized for overlay window");
                } else {
                    debug!("GTK layer shell not available, falling back to regular window");
                    // X11 fallback: otherwise the WM activates the overlay on map and steals focus (#2316)
                    if let Ok(gtk_window) = window.gtk_window() {
                        use gtk::prelude::GtkWindowExt;
                        gtk_window.set_focus_on_map(false);
                    }
                }
            }

            debug!("Recording overlay window created successfully (hidden)");
        }
        Err(e) => {
            debug!("Failed to create recording overlay window: {}", e);
        }
    }
}

/// Creates the recording overlay panel and keeps it hidden by default (macOS)
#[cfg(target_os = "macos")]
pub fn create_recording_overlay(app_handle: &AppHandle) {
    if let Some((x, y)) = calculate_overlay_position(app_handle, OVERLAY_WIDTH, OVERLAY_HEIGHT) {
        // PanelBuilder creates a Tauri window then converts it to NSPanel.
        // The window remains registered, so get_webview_window() still works.
        match PanelBuilder::<_, RecordingOverlayPanel>::new(app_handle, "recording_overlay")
            .url(WebviewUrl::App("src/overlay/index.html".into()))
            .title("Recording")
            .position(tauri::Position::Logical(tauri::LogicalPosition { x, y }))
            .level(PanelLevel::Status)
            .size(tauri::Size::Logical(tauri::LogicalSize {
                width: OVERLAY_WIDTH,
                height: OVERLAY_HEIGHT,
            }))
            .has_shadow(false)
            .transparent(true)
            .no_activate(true)
            .corner_radius(0.0)
            .style_mask(StyleMask::empty().borderless().nonactivating_panel())
            .with_window(|w| w.decorations(false).transparent(true).focusable(false))
            .collection_behavior(
                CollectionBehavior::new()
                    .can_join_all_spaces()
                    .full_screen_auxiliary(),
            )
            .build()
        {
            Ok(panel) => {
                panel.hide();
            }
            Err(e) => {
                log::error!("Failed to create recording overlay panel: {}", e);
            }
        }
    }
}

fn show_overlay_state(app_handle: &AppHandle, state: &str) {
    // Whether the overlay shows at all is governed by overlay_style; position
    // only chooses Top vs Bottom placement. Checked here (off the main thread)
    // so the common overlay-disabled case never pays for a main-thread hop.
    let settings = settings::get_settings(app_handle);
    if settings.overlay_style == OverlayStyle::None {
        return;
    }
    let generation = overlay_state().request(OverlayContent::Session {
        live: is_live_state(state),
    });

    // The rest queries monitors and the cursor and mutates window geometry. On
    // Linux the monitor/cursor lookups hit GDK/Xlib on the process's shared X11
    // connection, which is only safe from the GTK main thread — running them on
    // a background thread corrupts the connection and hard-crashes the app
    // (issue #227). Hop to the main thread on every platform to keep the
    // geometry path uniform (a no-op cost on Windows, and it also keeps macOS's
    // NSScreen access main-thread-correct). run_on_main_thread runs the closure
    // inline when already on the main thread, so this never deadlocks.
    let handle = app_handle.clone();
    let state = state.to_string();
    let _ = app_handle
        .run_on_main_thread(move || show_overlay_state_on_main(&handle, &state, generation));
}

/// Applies the show requested as `generation`, unless a newer request has
/// superseded it. Main thread only.
fn show_overlay_state_on_main(app_handle: &AppHandle, state: &str, generation: u64) {
    if !is_current(generation) {
        log::debug!("Skipping stale overlay show '{state}': a newer request superseded it");
        return;
    }
    // The meeting bar shares the overlay's spot; the overlay has it for now.
    if let Some(bar) = app_handle.get_webview_window(MEETING_INDICATOR_LABEL) {
        let _ = bar.hide();
    }
    // Size the overlay for this state (compact vs. streaming), then position it.
    let (width, height) = overlay_dimensions(state);
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        #[cfg(target_os = "linux")]
        let shown_with_layer_shell = if LAYER_SHELL_ACTIVE.load(Ordering::SeqCst) {
            let position = settings::get_settings(app_handle).overlay_position;
            match overlay_window.gtk_window() {
                Ok(gtk_window) => {
                    configure_layer_shell_surface(&gtk_window, position, width, height)
                }
                Err(error) => log::error!("Failed to access GTK overlay window: {error}"),
            }
            let _ = overlay_window.show();
            true
        } else {
            false
        };
        #[cfg(not(target_os = "linux"))]
        let shown_with_layer_shell = false;

        if !shown_with_layer_shell {
            let size_started = std::time::Instant::now();
            #[cfg(not(target_os = "windows"))]
            let _ =
                overlay_window.set_size(tauri::Size::Logical(tauri::LogicalSize { width, height }));
            #[cfg(target_os = "windows")]
            {
                overlay_state().window_live = is_live_state(state);
            }
            let size_elapsed = size_started.elapsed();

            let pos_started = std::time::Instant::now();
            #[cfg(not(target_os = "windows"))]
            let set_pos_elapsed =
                if let Some((x, y)) = calculate_overlay_position(app_handle, width, height) {
                    let set_pos_started = std::time::Instant::now();
                    let _ = overlay_window
                        .set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
                    set_pos_started.elapsed()
                } else {
                    std::time::Duration::ZERO
                };
            #[cfg(target_os = "windows")]
            let set_pos_elapsed = {
                let set_pos_started = std::time::Instant::now();
                if let Err(error) =
                    place_windows_overlay(app_handle, &overlay_window, width, height)
                {
                    log::error!("Failed to place recording overlay: {error}");
                }
                set_pos_started.elapsed()
            };
            let pos_calc_elapsed = pos_started.elapsed() - set_pos_elapsed;

            let show_started = std::time::Instant::now();
            let _ = overlay_window.show();
            let show_elapsed = show_started.elapsed();

            // On Windows, aggressively re-assert "topmost" in the native Z-order after showing
            #[cfg(target_os = "windows")]
            force_overlay_topmost(&overlay_window);

            // Re-assert bounds after show(): the pre-show move crosses the DPI
            // boundary, and tao's WM_DPICHANGED reflow clobbers the first placement.
            #[cfg(target_os = "windows")]
            if let Err(error) = place_windows_overlay(app_handle, &overlay_window, width, height) {
                log::error!("Failed to re-assert recording overlay position: {error}");
            }

            log::debug!(
                "overlay '{}': set_size={:?} pos_calc={:?} set_pos={:?} show={:?}",
                state,
                size_elapsed,
                pos_calc_elapsed,
                set_pos_elapsed,
                show_elapsed
            );
        }

        let _ = overlay_window.emit("show-overlay", state);
    }
}

/// Notify the visible recording overlay that the input stream has delivered its
/// first sample chunk. Audio feedback uses the same backend readiness signal,
/// but this targeted event is skipped when overlays are disabled.
pub fn emit_recording_ready(app_handle: &AppHandle) {
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    // Showing the overlay is also queued onto the main thread. Queue readiness
    // there as well so a very fast always-on stream cannot overtake show-overlay
    // and then get reset back to the arming state by the frontend.
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        let _ = handle.emit_to("recording_overlay", "recording-ready", ());
    });
}

/// Shows the recording overlay window with fade-in animation
pub fn show_recording_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "recording");
}

/// Shows the larger streaming overlay that displays live transcription text
pub fn show_streaming_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "streaming");
}

/// Shows the transcribing overlay window
pub fn show_transcribing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "transcribing");
}

/// Shows the processing overlay window
pub fn show_processing_overlay(app_handle: &AppHandle) {
    show_overlay_state(app_handle, "processing");
}

/// Shows `notice` in place of the session's overlay and fades it after
/// [`NOTICE_HOLD`] unless something newer has shown. With the overlay off, it
/// still hides the session's overlay in case the setting changed mid-session.
pub fn show_overlay_notice(app_handle: &AppHandle, notice: &Notice) {
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        hide_recording_overlay(app_handle);
        return;
    }
    let (generation, live) = overlay_state().request_notice();
    let state = notice_state(live);
    let handle = app_handle.clone();
    let notice = notice.clone();
    // On the main thread for the same reason as show_overlay_state.
    let _ = app_handle.run_on_main_thread(move || {
        if !is_current(generation) {
            log::debug!("Skipping stale overlay notice: a newer request superseded it");
            return;
        }
        let _ = handle.emit_to("recording_overlay", "overlay-notice", notice);
        show_overlay_state_on_main(&handle, state, generation);

        std::thread::spawn(move || {
            std::thread::sleep(NOTICE_HOLD);
            let hide = overlay_state().request_hide_if_current(generation);
            if let Some(hide) = hide {
                hide_overlay_window(&handle, hide);
            }
        });
    });
}

/// Hides the notice early, unless something newer has replaced it.
pub fn dismiss_overlay_notice(app_handle: &AppHandle) {
    let hide = overlay_state().request_hide_if_notice();
    if let Some(generation) = hide {
        hide_overlay_window(app_handle, generation);
    }
}

/// Whether the latest overlay request is a recording or transcribing session.
/// Reflects the request as soon as it is made, before the main thread applies
/// it to the window.
pub fn is_session_showing() -> bool {
    matches!(overlay_state().content, OverlayContent::Session { .. })
}

/// Updates the overlay window position based on current settings
pub fn update_overlay_position(app_handle: &AppHandle) {
    // Positioning queries monitors/cursor (GDK/Xlib on Linux) and moves the
    // window, so it must run on the main thread — see show_overlay_state.
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        update_overlay_position_on_main(&handle);
        // The meeting bar sits where the overlay does.
        if MEETING_INDICATOR_WANTED.load(Ordering::SeqCst) {
            place_meeting_indicator_on_main(&handle);
        }
    });
}

fn update_overlay_position_on_main(app_handle: &AppHandle) {
    if let Some(overlay_window) = app_handle.get_webview_window("recording_overlay") {
        #[cfg(target_os = "linux")]
        if LAYER_SHELL_ACTIVE.load(Ordering::SeqCst) {
            let position = settings::get_settings(app_handle).overlay_position;
            match overlay_window.gtk_window() {
                Ok(gtk_window) => configure_layer_shell_position(&gtk_window, position),
                Err(error) => log::error!("Failed to access GTK overlay window: {error}"),
            }
            return;
        }

        #[cfg(target_os = "windows")]
        {
            let window_live = overlay_state().window_live;
            let state = if window_live {
                "streaming"
            } else {
                "recording"
            };
            let (width, height) = overlay_dimensions(state);
            if let Err(error) = place_windows_overlay(app_handle, &overlay_window, width, height) {
                log::error!("Failed to update recording overlay position: {error}");
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            // Use the window's current size so centering stays correct whether the
            // overlay is in compact or streaming layout.
            let (width, height) = current_overlay_logical_size(&overlay_window)
                .unwrap_or((OVERLAY_WIDTH, OVERLAY_HEIGHT));
            if let Some((x, y)) = calculate_overlay_position(app_handle, width, height) {
                let _ = overlay_window
                    .set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
            }
        }
    }
}

/// Hides the recording overlay window with fade-out animation
pub fn hide_recording_overlay(app_handle: &AppHandle) {
    // Always hide the overlay regardless of settings - if setting was changed while recording,
    // we still want to hide it properly
    let generation = overlay_state().request(OverlayContent::Hidden);
    hide_overlay_window(app_handle, generation);
}

/// Fades and then unmaps the window for the hide requested as `generation`.
/// Both steps run on the main thread and each is skipped once a newer request
/// exists, so a hide left over from a finished transcription can never take
/// down the overlay of a session that started in the meantime — e.g. a press
/// the coordinator remembered while the pipeline was busy and started the
/// instant it drained, well inside the fade.
fn hide_overlay_window(app_handle: &AppHandle, generation: u64) {
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        if !is_current(generation) {
            log::debug!("Skipping stale overlay hide: a newer request superseded it");
            return;
        }
        let Some(overlay_window) = handle.get_webview_window("recording_overlay") else {
            return;
        };
        // Emit event to trigger fade-out animation
        let _ = overlay_window.emit("hide-overlay", ());
        std::thread::spawn(move || {
            std::thread::sleep(HIDE_FADE);
            let window = overlay_window.clone();
            let _ = overlay_window.run_on_main_thread(move || {
                if !is_current(generation) {
                    log::debug!("Skipping stale overlay unmap: a newer request superseded it");
                    return;
                }
                let _ = window.hide();
                // Its spot is free again for a meeting that is still recording.
                if MEETING_INDICATOR_WANTED.load(Ordering::SeqCst) {
                    show_meeting_indicator_on_main(window.app_handle());
                }
            });
        });
    });
}

// Cached "overlay is enabled" flag, kept in sync with overlay_style. Avoids
// reading the Tauri store on every audio callback (~24 Hz during recording).
// Defaults to false so the audio path doesn't emit until lib.rs::setup
// populates the cache from initial settings.
static OVERLAY_ENABLED: AtomicBool = AtomicBool::new(false);

/// Tracks whether gtk-layer-shell was successfully initialized (Linux only).
/// Used to skip layer-shell calls when the window is a regular fallback.
#[cfg(target_os = "linux")]
static LAYER_SHELL_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Update the cached overlay-enabled flag. Called from `lib.rs` at
/// startup after settings load, and from `change_overlay_style_setting`
/// whenever the user changes whether the overlay is shown.
pub fn update_overlay_enabled_cache(enabled: bool) {
    OVERLAY_ENABLED.store(enabled, Ordering::Relaxed);
}

pub fn emit_levels(app_handle: &AppHandle, levels: &[f32]) {
    // Skip emission when the overlay is disabled. The recording_overlay
    // window is created at boot regardless of overlay_style, so without this
    // guard a hidden overlay's WebKit subprocess still
    // processes every event. Each event drives some kind of WebKit
    // C++ allocation that accumulates without bound (mechanism not
    // directly characterized; see issue #1279 for the investigation).
    // For users with `overlay_style: none` (the Linux default) this skip
    // eliminates the upstream driver of that accumulation.
    if !OVERLAY_ENABLED.load(Ordering::Relaxed) {
        return;
    }

    // Throttle to ~30 FPS. Even with the overlay enabled, the raw audio
    // callback fires far faster than the UI needs; capping emission rate
    // cuts the per-frame `eval_script`/IPC volume that drives the wry
    // memory growth in issue #1279 (upstream tauri-apps/wry#1489).
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let last = LAST_MIC_LEVEL_EMIT.load(Ordering::Relaxed);
    if now.saturating_sub(last) < EMIT_THROTTLE_MS {
        return;
    }
    LAST_MIC_LEVEL_EMIT.store(now, Ordering::Relaxed);

    // Target only the overlay window. In Tauri 2 both `AppHandle::emit`
    // and `WebviewWindow::emit` broadcast to all webviews; Tauri's
    // listener filter then skips webviews with no registered listener
    // for the event, so the settings webview never received `mic-level`.
    // But the previous dual-call pattern still produced two `eval_script`
    // calls to the overlay per audio callback (one from each .emit()).
    // `emit_to` with the overlay's window label produces a single
    // eval_script call per callback, cutting the per-callback WebKit
    // dispatch work in half.
    let _ = app_handle.emit_to("recording_overlay", "mic-level", levels);
}

/* ─────────────────────────── meeting indicator ─────────────────────────── */

/// The bar that shows while a meeting records (src/meeting-indicator), so
/// it's never recorded unnoticed: a red dot, the time, both sides' levels,
/// and Stop. It sits where the dictation overlay does, styled like it, and
/// steps aside while that overlay shows.
const MEETING_INDICATOR_LABEL: &str = "meeting_indicator";
/// Its window in logical points: as tall as the card in MeetingIndicator.css
/// (the dictation pill's height), so the card sits where that pill does.
const MEETING_INDICATOR_WIDTH: f64 = 340.0;
const MEETING_INDICATOR_HEIGHT: f64 = 42.0;

/// Whether a meeting wants the bar shown. The main-thread show checks it, so
/// a stop that lands while the window is still being made wins.
static MEETING_INDICATOR_WANTED: AtomicBool = AtomicBool::new(false);
/// Held while the bar's window is being made, so two quick starts make one.
static MEETING_INDICATOR_CREATING: Mutex<()> = Mutex::new(());

/// Makes the bar's window, hidden, on first use: the first meeting pays for
/// the webview, not every launch. Never on the main thread, which building a
/// webview waits on.
fn create_meeting_indicator(app_handle: &AppHandle) -> Option<tauri::webview::WebviewWindow> {
    let mut builder = tauri::WebviewWindowBuilder::new(
        app_handle,
        MEETING_INDICATOR_LABEL,
        tauri::WebviewUrl::App("src/meeting-indicator/index.html".into()),
    )
    .title("Recording meeting")
    .resizable(false)
    .inner_size(MEETING_INDICATOR_WIDTH, MEETING_INDICATOR_HEIGHT)
    .shadow(false)
    .maximizable(false)
    .minimizable(false)
    .closable(false)
    .accept_first_mouse(true)
    .decorations(false)
    .always_on_top(true)
    .skip_taskbar(true)
    .transparent(true)
    .focusable(false)
    .focused(false)
    .visible(false);

    if let Some(data_dir) = crate::portable::data_dir() {
        builder = builder.data_directory(data_dir.join("webview"));
    }

    match builder.build() {
        Ok(window) => Some(window),
        Err(error) => {
            log::error!("Failed to create the meeting indicator: {error}");
            None
        }
    }
}

/// Shows the meeting bar, making its window on first use.
pub fn show_meeting_indicator(app_handle: &AppHandle) {
    MEETING_INDICATOR_WANTED.store(true, Ordering::SeqCst);
    let handle = app_handle.clone();
    // Its own thread: making the webview waits on the main thread, and the
    // caller (starting a meeting) holds locks the main thread can take.
    let spawned = std::thread::Builder::new()
        .name("meeting-indicator".into())
        .spawn(move || {
            {
                let _creating = MEETING_INDICATOR_CREATING
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                if handle.get_webview_window(MEETING_INDICATOR_LABEL).is_none()
                    && create_meeting_indicator(&handle).is_none()
                {
                    return;
                }
            }
            let main = handle.clone();
            let _ = handle.run_on_main_thread(move || show_meeting_indicator_on_main(&main));
        });
    if let Err(error) = spawned {
        log::error!("Failed to show the meeting indicator: {error}");
    }
}

/// Shows the bar, if a meeting still wants it and the dictation overlay
/// isn't using the spot (the overlay's hide brings it back). Main thread only.
fn show_meeting_indicator_on_main(app_handle: &AppHandle) {
    if !MEETING_INDICATOR_WANTED.load(Ordering::SeqCst)
        || !matches!(overlay_state().content, OverlayContent::Hidden)
    {
        return;
    }
    let Some(window) = app_handle.get_webview_window(MEETING_INDICATOR_LABEL) else {
        return;
    };
    place_meeting_indicator_on_main(app_handle);
    let _ = window.show();
    #[cfg(target_os = "windows")]
    {
        force_overlay_topmost(&window);
        // As for the overlay: showing can cross a DPI boundary, and the
        // reflow that follows clobbers the first placement.
        place_meeting_indicator_on_main(app_handle);
    }
}

/// Hides the meeting bar.
pub fn hide_meeting_indicator(app_handle: &AppHandle) {
    MEETING_INDICATOR_WANTED.store(false, Ordering::SeqCst);
    let handle = app_handle.clone();
    let _ = app_handle.run_on_main_thread(move || {
        if MEETING_INDICATOR_WANTED.load(Ordering::SeqCst) {
            return;
        }
        if let Some(window) = handle.get_webview_window(MEETING_INDICATOR_LABEL) {
            let _ = window.hide();
        }
    });
}

/// Centers the bar on the overlay's edge of the screen the cursor is on.
/// Main thread only, like the overlay's placement.
fn place_meeting_indicator_on_main(app_handle: &AppHandle) {
    let Some(window) = app_handle.get_webview_window(MEETING_INDICATOR_LABEL) else {
        return;
    };
    let edge = settings::get_settings(app_handle).overlay_position;
    #[cfg(target_os = "windows")]
    if let Err(error) = place_windows_edge_window(
        app_handle,
        &window,
        MEETING_INDICATOR_WIDTH,
        MEETING_INDICATOR_HEIGHT,
        edge,
    ) {
        log::error!("Failed to place the meeting indicator: {error}");
    }
    #[cfg(not(target_os = "windows"))]
    if let Some((x, y)) = calculate_edge_position(
        app_handle,
        MEETING_INDICATOR_WIDTH,
        MEETING_INDICATOR_HEIGHT,
        edge,
    ) {
        let _ = window.set_position(tauri::Position::Logical(tauri::LogicalPosition { x, y }));
    }
}

/* ──────────────────────────────── dragging ──────────────────────────────── */

// The bars move with the mouse: the bar's webview reports a press that moved
// (start), each move after it, and the release (end). The window follows the
// cursor, read here in physical pixels so a drag across monitors with
// different scaling stays under it. It never takes focus, so the app being
// dictated into keeps it. On release the spot is saved, and both bars, which
// share one spot, show there from then on. Windows only: elsewhere the bars
// stay where `overlay_position` puts them.

/// A drag in progress: which bar, and where the cursor and window started.
#[cfg(target_os = "windows")]
struct OverlayDrag {
    label: String,
    cursor: (i32, i32),
    window: (i32, i32),
}

#[cfg(target_os = "windows")]
static OVERLAY_DRAG: Mutex<Option<OverlayDrag>> = Mutex::new(None);

#[cfg(target_os = "windows")]
fn draggable_window(app_handle: &AppHandle, label: &str) -> Option<tauri::webview::WebviewWindow> {
    if label != "recording_overlay" && label != MEETING_INDICATOR_LABEL {
        return None;
    }
    app_handle.get_webview_window(label)
}

#[cfg(target_os = "windows")]
fn cursor_position() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x, point.y))
}

/// The window's bounds in physical screen pixels, as SetWindowPos takes them.
#[cfg(target_os = "windows")]
fn window_bounds(window: &tauri::webview::WebviewWindow) -> Option<(i32, i32, i32, i32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let hwnd = window.hwnd().ok()?;
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.ok()?;
    Some((
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    ))
}

/// Starts dragging the bar in window `label` (its webview saw a press move).
#[tauri::command]
#[specta::specta]
pub fn start_overlay_drag(app: AppHandle, label: String) {
    #[cfg(target_os = "windows")]
    {
        let Some(window) = draggable_window(&app, &label) else {
            return;
        };
        let (Some(cursor), Some((x, y, _, _))) = (cursor_position(), window_bounds(&window)) else {
            return;
        };
        *OVERLAY_DRAG.lock().unwrap_or_else(PoisonError::into_inner) = Some(OverlayDrag {
            label,
            cursor,
            window: (x, y),
        });
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (app, label);
}

/// Moves the dragged bar to follow the cursor.
#[tauri::command]
#[specta::specta]
pub fn move_overlay_drag(app: AppHandle) {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER,
        };
        let (label, x, y) = {
            let drag = OVERLAY_DRAG.lock().unwrap_or_else(PoisonError::into_inner);
            let (Some(drag), Some(cursor)) = (drag.as_ref(), cursor_position()) else {
                return;
            };
            (
                drag.label.clone(),
                drag.window.0 + cursor.0 - drag.cursor.0,
                drag.window.1 + cursor.1 - drag.cursor.1,
            )
        };
        let Some(hwnd) = draggable_window(&app, &label).and_then(|window| window.hwnd().ok())
        else {
            return;
        };
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                None,
                x,
                y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    let _ = app;
}

/// Ends the drag: saves where the bar was dropped, kept inside the screen
/// it's on and off the taskbar, and settles it there.
#[tauri::command]
#[specta::specta]
pub fn end_overlay_drag(app: AppHandle) {
    #[cfg(target_os = "windows")]
    {
        let Some(drag) = OVERLAY_DRAG
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        else {
            return;
        };
        let Some(window) = draggable_window(&app, &drag.label) else {
            return;
        };
        let Some(bounds) = window_bounds(&window) else {
            return;
        };
        let mut settings = settings::get_settings(&app);
        let edge = settings.overlay_position;
        let dropped = windows_spot_of(bounds, edge);
        // Snap the spot to where the bar can actually sit, so what's saved is
        // where it shows.
        let spot = match monitor_at_spot(&app, dropped, edge) {
            Some(monitor) => {
                let area = monitor.work_area();
                let (logical_width, logical_height) = if drag.label == MEETING_INDICATOR_LABEL {
                    (MEETING_INDICATOR_WIDTH, MEETING_INDICATOR_HEIGHT)
                } else if overlay_state().window_live {
                    (OVERLAY_STREAM_WIDTH, OVERLAY_STREAM_HEIGHT)
                } else {
                    (OVERLAY_WIDTH, OVERLAY_HEIGHT)
                };
                windows_spot_of(
                    windows_spot_bounds(
                        dropped,
                        area.position,
                        area.size,
                        monitor.scale_factor(),
                        windows_text_scale_factor(),
                        logical_width,
                        logical_height,
                        edge,
                    ),
                    edge,
                )
            }
            // Dropped off every screen: put it back where it was.
            None => {
                let (x, y) = drag.window;
                windows_spot_of((x, y, bounds.2, bounds.3), edge)
            }
        };
        settings.overlay_spot = Some(spot);
        settings::write_settings(&app, settings);
        log::debug!("bars dragged to {spot:?}");

        // Settle the dragged bar with its proper size for the screen it's on.
        if drag.label == MEETING_INDICATOR_LABEL {
            place_meeting_indicator_on_main(&app);
        } else {
            update_overlay_position_on_main(&app);
        }
        let _ = app.emit(
            "settings-changed",
            serde_json::json!({ "setting": "overlay_spot" }),
        );
    }
    #[cfg(not(target_os = "windows"))]
    let _ = app;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_show_queued_before_a_hide_goes_stale() {
        let mut state = OverlayState::new();
        let show = state.request(OverlayContent::Session { live: false });
        let hide = state.request(OverlayContent::Hidden);

        assert!(!state.is_current(show));
        assert!(state.is_current(hide));
        assert_eq!(state.content, OverlayContent::Hidden);
    }

    #[test]
    fn a_show_after_a_hide_cancels_the_delayed_unmap() {
        let mut state = OverlayState::new();
        let hide = state.request(OverlayContent::Hidden);
        let show = state.request(OverlayContent::Session { live: true });

        assert!(!state.is_current(hide));
        assert!(state.is_current(show));
        assert_eq!(state.content, OverlayContent::Session { live: true });
    }

    #[test]
    fn a_notice_takes_the_layout_it_replaces() {
        let mut state = OverlayState::new();
        assert!(!state.request_notice().1);

        state.request(OverlayContent::Session { live: true });
        let (_, live) = state.request_notice();
        assert!(live);
        let (_, live) = state.request_notice();
        assert!(live);
    }

    #[test]
    fn a_notice_hold_spares_a_newer_session() {
        let mut state = OverlayState::new();
        let (notice, _) = state.request_notice();
        let session = state.request(OverlayContent::Session { live: false });

        assert_eq!(state.request_hide_if_current(notice), None);
        assert_eq!(state.request_hide_if_notice(), None);
        assert!(state.is_current(session));
    }

    #[test]
    fn a_current_notice_hides() {
        let mut state = OverlayState::new();
        let (notice, _) = state.request_notice();
        let hide = state.request_hide_if_current(notice);

        assert!(hide.is_some_and(|hide| state.is_current(hide)));
        assert_eq!(state.content, OverlayContent::Hidden);
        assert_eq!(state.request_hide_if_notice(), None);
    }

    #[test]
    fn a_notice_keeps_the_size_of_its_session() {
        for (session, live) in [("streaming", true), ("recording", false)] {
            assert_eq!(
                overlay_dimensions(notice_state(is_live_state(session))),
                overlay_dimensions(session)
            );
            assert_eq!(is_live_state(session), live);
        }
    }

    #[test]
    fn monitor_hit_test_uses_half_open_physical_bounds() {
        let position = PhysicalPosition::new(-2560, -200);
        let size = PhysicalSize::new(2560, 1440);

        assert!(is_mouse_within_monitor((-2560, -200), &position, &size));
        assert!(is_mouse_within_monitor((-1, 1239), &position, &size));
        assert!(!is_mouse_within_monitor((0, 0), &position, &size));
        assert!(!is_mouse_within_monitor((-1, 1240), &position, &size));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_cursor_hit_test_does_not_scale_physical_monitor_bounds() {
        let position = PhysicalPosition::new(1920, 0);
        let size = PhysicalSize::new(3840, 2160);
        let cursor = (5000, 1000);

        assert!(is_mouse_within_monitor(cursor, &position, &size));

        // This is the old mixed-coordinate comparison. It excludes a cursor
        // that is visibly inside a secondary display running at 150%.
        let scale = 1.5;
        let logical_position = PhysicalPosition::new(
            (position.x as f64 / scale) as i32,
            (position.y as f64 / scale) as i32,
        );
        let logical_size = PhysicalSize::new(
            (size.width as f64 / scale) as u32,
            (size.height as f64 / scale) as u32,
        );
        assert!(!is_mouse_within_monitor(
            cursor,
            &logical_position,
            &logical_size
        ));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_overlay_bounds_use_destination_monitor_scale() {
        let area_position = PhysicalPosition::new(1920, 0);
        let area_size = PhysicalSize::new(3840, 2160);

        assert_eq!(
            windows_overlay_bounds(
                area_position,
                area_size,
                1.5,
                1.0,
                OVERLAY_WIDTH,
                OVERLAY_HEIGHT,
                OverlayPosition::Bottom,
            ),
            (3641, 2067, 399, 75)
        );
        assert_eq!(
            windows_overlay_bounds(
                area_position,
                area_size,
                1.5,
                1.0,
                OVERLAY_WIDTH,
                OVERLAY_HEIGHT,
                OverlayPosition::Top,
            ),
            (3641, 6, 399, 75)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_overlay_bounds_support_negative_monitor_origins() {
        assert_eq!(
            windows_overlay_bounds(
                PhysicalPosition::new(-2560, -200),
                PhysicalSize::new(2560, 1440),
                1.25,
                1.0,
                OVERLAY_STREAM_WIDTH,
                OVERLAY_STREAM_HEIGHT,
                OverlayPosition::Bottom,
            ),
            (-1530, 1075, 500, 150)
        );
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn windows_overlay_bounds_grow_with_text_scale_without_moving_the_anchored_edge() {
        let area_position = PhysicalPosition::new(-2560, -200);
        let area_size = PhysicalSize::new(2560, 1440);

        let (x, y, width, height) = windows_overlay_bounds(
            area_position,
            area_size,
            1.25,
            1.1,
            OVERLAY_STREAM_WIDTH,
            OVERLAY_STREAM_HEIGHT,
            OverlayPosition::Bottom,
        );
        // 400x120 logical at 1.25 DPI x 1.1 text, still centered horizontally.
        assert_eq!((x, y, width, height), (-1555, 1060, 550, 165));
        // Bottom edge unchanged from the 1.0 case above (1075 + 150).
        assert_eq!(y + height, 1225);

        let (_, top_y, _, _) = windows_overlay_bounds(
            area_position,
            area_size,
            1.25,
            1.1,
            OVERLAY_STREAM_WIDTH,
            OVERLAY_STREAM_HEIGHT,
            OverlayPosition::Top,
        );
        // Top offset rides the DPI scale alone, so the top edge doesn't move.
        assert_eq!(top_y, -195);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_dragged_spot_keeps_the_anchored_edge_as_the_bar_grows() {
        use settings::OverlaySpot;
        // 1920x1080 at 100% with a 48px bottom taskbar.
        let area_position = PhysicalPosition::new(0, 0);
        let area_size = PhysicalSize::new(1920, 1032);
        let spot = OverlaySpot { x: 500, y: 700 };

        let compact = windows_spot_bounds(
            spot,
            area_position,
            area_size,
            1.0,
            1.0,
            OVERLAY_WIDTH,
            OVERLAY_HEIGHT,
            OverlayPosition::Bottom,
        );
        let live = windows_spot_bounds(
            spot,
            area_position,
            area_size,
            1.0,
            1.0,
            OVERLAY_STREAM_WIDTH,
            OVERLAY_STREAM_HEIGHT,
            OverlayPosition::Bottom,
        );
        assert_eq!(compact, (367, 650, 266, 50));
        assert_eq!(live, (300, 580, 400, 120));
        assert_eq!(windows_spot_of(compact, OverlayPosition::Bottom), spot);
        assert_eq!(windows_spot_of(live, OverlayPosition::Bottom), spot);

        let top = windows_spot_bounds(
            spot,
            area_position,
            area_size,
            1.0,
            1.0,
            OVERLAY_STREAM_WIDTH,
            OVERLAY_STREAM_HEIGHT,
            OverlayPosition::Top,
        );
        assert_eq!(top, (300, 700, 400, 120));
        assert_eq!(windows_spot_of(top, OverlayPosition::Top), spot);
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn a_dragged_spot_stays_off_the_taskbar_and_on_screen() {
        use settings::OverlaySpot;
        let area_position = PhysicalPosition::new(-2560, -200);
        let area_size = PhysicalSize::new(2560, 1392);
        let bounds = |spot| {
            windows_spot_bounds(
                spot,
                area_position,
                area_size,
                1.25,
                1.0,
                MEETING_INDICATOR_WIDTH,
                MEETING_INDICATOR_HEIGHT,
                OverlayPosition::Bottom,
            )
        };

        // Dropped over the taskbar and past the left edge.
        let (x, y, width, height) = bounds(OverlaySpot { x: -2600, y: 1300 });
        assert_eq!((width, height), (425, 53));
        assert_eq!(x, -2560);
        assert_eq!(y + height, 1192);

        // Dropped past the top-right corner.
        let (x, y, width, _) = bounds(OverlaySpot { x: 50, y: -400 });
        assert_eq!(x + width, 0);
        assert_eq!(y, -200);
    }
}
