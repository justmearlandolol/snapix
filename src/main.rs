//! Snapix — Lightweight Linux screenshot utility inspired by Mysnap.
//!
//! All Rust application logic lives in this single file (`src/main.rs`):
//! - Application startup, single-instance guard, and background-first lifecycle
//! - Native GTK4 main window, preview window, settings window, and area-selection overlay
//! - Frozen-desktop selection overlay (backdrop grab, dimmed surroundings, live dimensions)
//! - Exactly two capture modes: `AreaSelection` and `FullScreen`
//! - Session detection (X11 / Wayland) and honest global shortcut (`Ctrl+S`) status reporting
//! - PNG encoding, atomic file saving with collision suffixing, and `image/png` clipboard copy
//! - Persistent XDG settings and optional user-controlled XDG autostart
//! - On-demand process memory (RSS) reporting from `/proc/self/status`
//! - Compiled-in application icon plus `hicolor` theme integration for the launcher
//! - Unit tests for core logic

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;

use chrono::Local;
use gdk4::glib;
// GTK4's prelude re-exports the gdk/gsk preludes but not glib's, so the glib
// traits used here (`Cast::upcast`, `IsA`) are imported explicitly.
use gdk4::glib::prelude::*;
use gtk4::cairo::{self, Filter, FontSlant, FontWeight, ImageSurface, Matrix, SurfacePattern};
use gtk4::prelude::*;
use gtk4::{
    Align, Application, ApplicationWindow, Box as GtkBox, Button, CheckButton, DrawingArea, Entry,
    EventControllerKey, GestureDrag, HeaderBar, Image, Label, Orientation, Picture, ScrolledWindow,
    Separator, Window,
};
use image::{ColorType, ImageBuffer, ImageEncoder, Rgba};
use serde::{Deserialize, Serialize};
use xcap::Monitor;

// ============================================================================
// Constants
// ============================================================================

const APP_ID: &str = "com.justmearlandolol.snapix";
const APP_NAME: &str = "Snapix";
/// Icon theme name used for title bars, Cinnamon taskbar entries and the launcher.
/// It must match `Icon=` in the installed `.desktop` file and the basename of the
/// installed `hicolor` PNGs, which is why it reuses the application ID.
const APP_ICON_NAME: &str = APP_ID;
/// Icon embedded into the binary so the in-app branding never depends on the
/// current working directory or on files installed next to the executable.
const APP_ICON_PNG: &[u8] =
    include_bytes!("../assets/icons/hicolor/256x256/apps/com.justmearlandolol.snapix.png");
/// Pointer size of the brand icon in the main window.
const BRAND_ICON_PIXEL_SIZE: i32 = 40;
const DEFAULT_FILENAME_TEMPLATE: &str = "Snapix_%Y-%m-%d_%H-%M-%S.png";
const MIN_SELECTION_PX: i32 = 8;
const MAX_CAPTURE_PIXELS: u64 = 100_000_000; // Safety guard against unbounded allocation

/// Opacity of the dim layer painted over the desktop outside the selection.
const SELECTION_DIM_ALPHA: f64 = 0.45;
/// Accent colour of the selection border, in cairo RGB units.
const SELECTION_ACCENT_RGB: (f64, f64, f64) = (1.0, 0.78, 0.16);
/// Selection border width in logical pixels.
const SELECTION_BORDER_WIDTH: f64 = 2.0;
const SELECTION_LABEL_FONT_SIZE: f64 = 13.0;
/// Colour used when no desktop frame could be grabbed (kept dark but honest).
const OVERLAY_FALLBACK_RGB: (f64, f64, f64) = (0.09, 0.10, 0.12);
/// Delay between hiding Snapix's windows and grabbing the desktop, so the window
/// manager has repainted the desktop before the frame is taken.
const OVERLAY_HIDE_SETTLE_MS: u64 = 140;

// ============================================================================
// Core Types
// ============================================================================

/// Exactly two supported capture modes. No third mode may exist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureMode {
    AreaSelection,
    FullScreen,
}

impl CaptureMode {
    fn label(self) -> &'static str {
        match self {
            CaptureMode::AreaSelection => "Area Selection",
            CaptureMode::FullScreen => "Full Screen",
        }
    }
}

/// Active Linux display session type detected from environment variables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionType {
    X11,
    Wayland,
    Unknown,
}

impl SessionType {
    fn detect() -> Self {
        let session = std::env::var("XDG_SESSION_TYPE")
            .unwrap_or_default()
            .to_lowercase();
        match session.as_str() {
            "x11" => SessionType::X11,
            "wayland" => SessionType::Wayland,
            _ => {
                if std::env::var_os("WAYLAND_DISPLAY").is_some() {
                    SessionType::Wayland
                } else if std::env::var_os("DISPLAY").is_some() {
                    SessionType::X11
                } else {
                    SessionType::Unknown
                }
            }
        }
    }

    fn label(self) -> &'static str {
        match self {
            SessionType::X11 => "X11",
            SessionType::Wayland => "Wayland",
            SessionType::Unknown => "Unknown",
        }
    }
}

/// Honest status of the global `Ctrl+S` shortcut registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ShortcutStatus {
    /// System-wide shortcut is actively registered through a desktop/X11 backend.
    GlobalActive { backend: String, detail: String },
    /// Local accelerator is active while a Snapix window is focused.
    WindowFocusedOnly { reason: String },
    /// Registration failed due to a conflict or unsupported environment.
    Unavailable { reason: String },
}

impl ShortcutStatus {
    fn summary(&self) -> String {
        match self {
            ShortcutStatus::GlobalActive { backend, .. } => {
                format!("Ctrl+S — Global active ({backend})")
            }
            ShortcutStatus::WindowFocusedOnly { .. } => {
                "Ctrl+S — Window-focused only (configure Cinnamon shortcut for global)".to_string()
            }
            ShortcutStatus::Unavailable { .. } => "Ctrl+S — Unavailable".to_string(),
        }
    }

    fn detail(&self) -> &str {
        match self {
            ShortcutStatus::GlobalActive { detail, .. } => detail,
            ShortcutStatus::WindowFocusedOnly { reason } => reason,
            ShortcutStatus::Unavailable { reason } => reason,
        }
    }
}

/// Normalized rectangle in logical/display pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SelectionRect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl SelectionRect {
    /// Normalize a drag gesture from any direction (including bottom-right to top-left).
    pub fn from_points(x1: f64, y1: f64, x2: f64, y2: f64) -> Self {
        let min_x = x1.min(x2).floor() as i32;
        let min_y = y1.min(y2).floor() as i32;
        let max_x = x1.max(x2).ceil() as i32;
        let max_y = y1.max(y2).ceil() as i32;
        Self {
            x: min_x,
            y: min_y,
            width: (max_x - min_x).max(0),
            height: (max_y - min_y).max(0),
        }
    }

    /// Validate that the rectangle meets the minimum sensible pixel size.
    pub fn is_valid(&self, min_size: i32) -> bool {
        self.width >= min_size && self.height >= min_size
    }

    /// Exclusive right edge in logical pixels.
    pub fn right(&self) -> i32 {
        self.x + self.width
    }

    /// Exclusive bottom edge in logical pixels.
    pub fn bottom(&self) -> i32 {
        self.y + self.height
    }

    /// Scale the rectangle into frame (physical) pixel space.
    pub fn scaled(&self, scale_x: f64, scale_y: f64) -> Self {
        let x0 = (self.x as f64 * scale_x).round();
        let y0 = (self.y as f64 * scale_y).round();
        let x1 = (self.right() as f64 * scale_x).round();
        let y1 = (self.bottom() as f64 * scale_y).round();
        Self {
            x: x0 as i32,
            y: y0 as i32,
            width: (x1 - x0).max(0.0) as i32,
            height: (y1 - y0).max(0.0) as i32,
        }
    }

    /// Clamp the rectangle into a `width` x `height` frame, keeping it non-negative.
    pub fn clamped_to(&self, width: i32, height: i32) -> Self {
        let x0 = self.x.clamp(0, width.max(0));
        let y0 = self.y.clamp(0, height.max(0));
        let x1 = self.right().clamp(0, width.max(0));
        let y1 = self.bottom().clamp(0, height.max(0));
        Self {
            x: x0,
            y: y0,
            width: (x1 - x0).max(0),
            height: (y1 - y0).max(0),
        }
    }
}

/// Latest captured screenshot owned by Snapix.
/// Only one full-resolution PNG buffer is retained at a time.
#[derive(Debug, Clone)]
pub struct CaptureResult {
    pub png_bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub mode: CaptureMode,
    pub timestamp: chrono::DateTime<Local>,
}

/// Persisted user preferences.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct Settings {
    pub mode: CaptureMode,
    pub save_dir: PathBuf,
    pub filename_template: String,
    pub auto_copy: bool,
    pub autostart: bool,
}

impl Default for Settings {
    fn default() -> Self {
        let pictures = dirs::picture_dir()
            .or_else(|| dirs::home_dir().map(|h| h.join("Pictures")))
            .unwrap_or_else(|| PathBuf::from("."));
        Self {
            mode: CaptureMode::AreaSelection,
            save_dir: pictures.join("Snapix"),
            filename_template: DEFAULT_FILENAME_TEMPLATE.to_string(),
            auto_copy: true,
            autostart: false,
        }
    }
}

/// On-demand process memory snapshot read from `/proc/self/status`.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct PerformanceSnapshot {
    pub rss_kib: u64,
    pub vms_kib: u64,
}

impl PerformanceSnapshot {
    pub fn read_current() -> Self {
        match fs::read_to_string("/proc/self/status") {
            Ok(content) => Self::parse_proc_status(&content),
            Err(_) => Self::default(),
        }
    }

    pub fn parse_proc_status(content: &str) -> Self {
        let mut rss_kib = 0;
        let mut vms_kib = 0;
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                if let Some(val) = rest.split_whitespace().next() {
                    rss_kib = val.parse::<u64>().unwrap_or(0);
                }
            } else if let Some(rest) = line.strip_prefix("VmSize:") {
                if let Some(val) = rest.split_whitespace().next() {
                    vms_kib = val.parse::<u64>().unwrap_or(0);
                }
            }
        }
        Self { rss_kib, vms_kib }
    }

    pub fn rss_mib(&self) -> f64 {
        self.rss_kib as f64 / 1024.0
    }

    pub fn vms_mib(&self) -> f64 {
        self.vms_kib as f64 / 1024.0
    }
}

/// Central mutable state shared on the GTK main thread.
struct AppState {
    settings: Settings,
    last_capture: Option<CaptureResult>,
    session: SessionType,
    shortcut_status: ShortcutStatus,
    status_message: String,
    main_window: Option<ApplicationWindow>,
    preview_window: Option<Window>,
    settings_window: Option<Window>,
    status_label: Option<Label>,
    copy_last_btn: Option<Button>,
    shortcut_label: Option<Label>,
    mode_area_btn: Option<Button>,
    mode_full_btn: Option<Button>,
}

// ============================================================================
// Settings & Autostart Helpers
// ============================================================================

fn settings_path() -> PathBuf {
    dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("snapix")
        .join("settings.json")
}

fn autostart_path() -> PathBuf {
    dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|h| h.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("autostart")
        .join("snapix.desktop")
}

fn load_settings() -> (Settings, Option<String>) {
    let path = settings_path();
    if !path.exists() {
        return (Settings::default(), None);
    }
    match fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<Settings>(&raw) {
            Ok(mut s) => {
                if s.filename_template.trim().is_empty() {
                    s.filename_template = DEFAULT_FILENAME_TEMPLATE.to_string();
                }
                (s, None)
            }
            Err(e) => (
                Settings::default(),
                Some(format!("Corrupt settings reset to defaults: {e}")),
            ),
        },
        Err(e) => (
            Settings::default(),
            Some(format!("Could not read settings: {e}")),
        ),
    }
}

fn save_settings(settings: &Settings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(settings)
        .map_err(|e| format!("Failed to serialize settings: {e}"))?;
    atomic_write(&path, json.as_bytes())
}

fn sync_autostart(enabled: bool) -> Result<(), String> {
    let path = autostart_path();
    if enabled {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("Failed to create autostart directory: {e}"))?;
        }
        let exe = std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "snapix".to_string());
        let entry = format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Name=Snapix\n\
             Comment=Lightweight Linux screenshot utility\n\
             Exec={exe}\n\
             Icon={APP_ICON_NAME}\n\
             Terminal=false\n\
             Categories=Utility;Graphics;\n\
             StartupWMClass={APP_ID}\n\
             X-GNOME-Autostart-enabled=true\n"
        );
        atomic_write(&path, entry.as_bytes())
    } else if path.exists() {
        fs::remove_file(&path).map_err(|e| format!("Failed to remove autostart entry: {e}"))
    } else {
        Ok(())
    }
}

// ============================================================================
// Filename, Atomic Save & PNG Encoding
// ============================================================================

/// Validate a filename template and format it with local time.
/// Always ensures the filename ends with `.png` and contains no path separators.
pub fn format_filename(template: &str, now: &chrono::DateTime<Local>) -> Result<String, String> {
    let trimmed = template.trim();
    if trimmed.is_empty() {
        return Err("Filename template cannot be empty.".to_string());
    }
    if trimmed.contains('/') || trimmed.contains('\\') || trimmed.contains("..") {
        return Err("Filename template must not contain path separators or '..'.".to_string());
    }
    let mut name = now.format(trimmed).to_string();
    if name.trim().is_empty() {
        return Err("Filename template produced an empty name.".to_string());
    }
    if !name.to_lowercase().ends_with(".png") {
        name.push_str(".png");
    }
    Ok(name)
}

/// Resolve a non-colliding file path by appending `_1`, `_2`, ... before `.png`.
pub fn resolve_non_colliding_path(dir: &Path, filename: &str) -> PathBuf {
    let candidate = dir.join(filename);
    if !candidate.exists() {
        return candidate;
    }
    let stem = filename
        .strip_suffix(".png")
        .or_else(|| filename.strip_suffix(".PNG"))
        .unwrap_or(filename);
    let mut counter = 1u32;
    loop {
        let next = dir.join(format!("{stem}_{counter}.png"));
        if !next.exists() {
            return next;
        }
        counter += 1;
    }
}

/// Write bytes atomically by writing to a temporary file in the same directory then renaming.
fn atomic_write(target: &Path, data: &[u8]) -> Result<(), String> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|e| format!("Cannot create directory: {e}"))?;
    let file_name = target
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("snapix.tmp");
    let tmp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));
    {
        let mut file =
            File::create(&tmp_path).map_err(|e| format!("Cannot create temp file: {e}"))?;
        file.write_all(data)
            .map_err(|e| format!("Cannot write data: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("Cannot flush data to disk: {e}"))?;
    }
    if let Err(e) = fs::rename(&tmp_path, target) {
        let _ = fs::remove_file(&tmp_path);
        return Err(format!("Cannot finalize file: {e}"));
    }
    Ok(())
}

/// Encode an RGBA pixel buffer into PNG bytes.
pub fn encode_rgba_to_png(width: u32, height: u32, rgba: &[u8]) -> Result<Vec<u8>, String> {
    let pixels = (width as u64).saturating_mul(height as u64);
    if pixels == 0 {
        return Err("Capture dimensions are zero.".to_string());
    }
    if pixels > MAX_CAPTURE_PIXELS {
        return Err(format!(
            "Capture dimensions ({width}x{height}) exceed safety limit."
        ));
    }
    let expected_len = (pixels as usize).saturating_mul(4);
    if rgba.len() != expected_len {
        return Err(format!(
            "Invalid RGBA buffer size: expected {expected_len}, got {}.",
            rgba.len()
        ));
    }
    let mut out = Vec::new();
    let encoder = image::codecs::png::PngEncoder::new(&mut out);
    encoder
        .write_image(rgba, width, height, ColorType::Rgba8.into())
        .map_err(|e| format!("PNG encoding failed: {e}"))?;
    Ok(out)
}

// ============================================================================
// Screen Capture Backend
// ============================================================================

fn capture_full_screen() -> Result<CaptureResult, String> {
    let monitors = Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or_else(|| "No monitors detected.".to_string())?;

    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = monitor
        .capture_image()
        .map_err(|e| format!("Screen capture failed: {e}"))?;
    let width = img.width();
    let height = img.height();
    let png_bytes = encode_rgba_to_png(width, height, img.as_raw())?;

    Ok(CaptureResult {
        png_bytes,
        width,
        height,
        mode: CaptureMode::FullScreen,
        timestamp: Local::now(),
    })
}

fn capture_region(rect: SelectionRect) -> Result<CaptureResult, String> {
    if !rect.is_valid(MIN_SELECTION_PX) {
        return Err(format!(
            "Selection too small ({}x{}). Drag at least {MIN_SELECTION_PX}x{MIN_SELECTION_PX} px.",
            rect.width, rect.height
        ));
    }
    let monitors = Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    let monitor = monitors
        .iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .or_else(|| monitors.first())
        .ok_or_else(|| "No monitors detected.".to_string())?;

    let img: ImageBuffer<Rgba<u8>, Vec<u8>> = monitor
        .capture_image()
        .map_err(|e| format!("Region capture failed: {e}"))?;

    let img_w = img.width() as i32;
    let img_h = img.height() as i32;
    let x0 = rect.x.clamp(0, img_w);
    let y0 = rect.y.clamp(0, img_h);
    let x1 = (rect.x + rect.width).clamp(0, img_w);
    let y1 = (rect.y + rect.height).clamp(0, img_h);
    let crop_w = (x1 - x0).max(0) as u32;
    let crop_h = (y1 - y0).max(0) as u32;

    if crop_w < MIN_SELECTION_PX as u32 || crop_h < MIN_SELECTION_PX as u32 {
        return Err("Selection is outside the captured display or too small.".to_string());
    }

    let cropped = image::imageops::crop_imm(&img, x0 as u32, y0 as u32, crop_w, crop_h).to_image();
    let png_bytes = encode_rgba_to_png(crop_w, crop_h, cropped.as_raw())?;

    Ok(CaptureResult {
        png_bytes,
        width: crop_w,
        height: crop_h,
        mode: CaptureMode::AreaSelection,
        timestamp: Local::now(),
    })
}

// ============================================================================
// Clipboard Integration (GTK4 image/png)
// ============================================================================

fn copy_png_to_clipboard(widget: &impl IsA<gtk4::Widget>, png_bytes: &[u8]) -> Result<(), String> {
    let display = widget.display();
    let clipboard = display.clipboard();
    let bytes = glib::Bytes::from(png_bytes);
    let provider = gdk4::ContentProvider::for_bytes("image/png", &bytes);
    clipboard
        .set_content(Some(&provider))
        .map_err(|e| format!("Clipboard failed: {e}"))
}

// ============================================================================
// X11 Global Shortcut Backend (Ctrl+S via XGrabKey)
// ============================================================================

/// Modifier mask combinations to grab so Ctrl+S fires regardless of CapsLock/NumLock.
const GRAB_MOD_BASE: u32 = 1 << 2; // ControlMask
const GRAB_MOD_CAPS: u32 = 1 << 1; // LockMask
const GRAB_MOD_NUM: u32 = 1 << 4; // Mod2Mask

fn grab_modifier_variants() -> [u32; 4] {
    [
        GRAB_MOD_BASE,
        GRAB_MOD_BASE | GRAB_MOD_CAPS,
        GRAB_MOD_BASE | GRAB_MOD_NUM,
        GRAB_MOD_BASE | GRAB_MOD_CAPS | GRAB_MOD_NUM,
    ]
}

/// Returns true if CLI arguments contain `--capture`.
fn parse_capture_flag<S: AsRef<std::ffi::OsStr>>(args: &[S]) -> bool {
    args.iter().any(|a| a.as_ref() == "--capture")
}

/// Active global hotkey registration handle. Unregisters and joins the event thread on drop.
struct GlobalHotkeyGuard {
    stop_flag: Arc<AtomicBool>,
    root_window: u64,
    stop_atom: u64,
    thread: Option<thread::JoinHandle<()>>,
}

impl GlobalHotkeyGuard {
    #[cfg(target_os = "linux")]
    fn register_x11_ctrl_s<F>(on_trigger: F) -> Result<Self, String>
    where
        F: Fn() + Send + 'static,
    {
        x11_hotkey::register_ctrl_s(on_trigger)
    }

    #[cfg(not(target_os = "linux"))]
    fn register_x11_ctrl_s<F>(_on_trigger: F) -> Result<Self, String>
    where
        F: Fn() + Send + 'static,
    {
        Err("X11 global shortcuts are only supported on Linux.".to_string())
    }

    fn unregister(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        #[cfg(target_os = "linux")]
        x11_hotkey::send_stop_event(self.root_window, self.stop_atom);
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for GlobalHotkeyGuard {
    fn drop(&mut self) {
        self.unregister();
    }
}

#[cfg(target_os = "linux")]
mod x11_hotkey {
    use std::ffi::{c_char, c_int, c_long, c_uchar, c_uint, c_ulong, CString};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc};
    use std::thread;

    use super::{grab_modifier_variants, GlobalHotkeyGuard};

    const KEY_PRESS: c_int = 2;
    const CLIENT_MESSAGE: c_int = 33;
    const GRAB_MODE_ASYNC: c_int = 1;
    const XK_S: c_ulong = 0x0073;
    const BAD_ACCESS: c_uchar = 10;
    const STRUCTURE_NOTIFY_MASK: c_long = 1 << 17;
    const SUBSTRUCTURE_NOTIFY_MASK: c_long = 1 << 19;

    #[repr(C)]
    struct Display {
        _private: [u8; 0],
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct XKeyEvent {
        type_: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        window: c_ulong,
        root: c_ulong,
        subwindow: c_ulong,
        time: c_ulong,
        x: c_int,
        y: c_int,
        x_root: c_int,
        y_root: c_int,
        state: c_uint,
        keycode: c_uint,
        same_screen: c_int,
    }

    #[repr(C)]
    #[derive(Copy, Clone)]
    struct XClientMessageEvent {
        type_: c_int,
        serial: c_ulong,
        send_event: c_int,
        display: *mut Display,
        window: c_ulong,
        message_type: c_ulong,
        format: c_int,
        data: [c_long; 5],
    }

    #[repr(C)]
    union XEvent {
        type_: c_int,
        xkey: XKeyEvent,
        xclient: XClientMessageEvent,
        pad: [c_long; 24],
    }

    #[repr(C)]
    struct XErrorEvent {
        type_: c_int,
        display: *mut Display,
        resourceid: c_ulong,
        serial: c_ulong,
        error_code: c_uchar,
        request_code: c_uchar,
        minor_code: c_uchar,
    }

    type XErrorHandler = Option<unsafe extern "C" fn(*mut Display, *mut XErrorEvent) -> c_int>;

    #[link(name = "X11")]
    extern "C" {
        fn XOpenDisplay(display_name: *const c_char) -> *mut Display;
        fn XCloseDisplay(display: *mut Display) -> c_int;
        fn XDefaultRootWindow(display: *mut Display) -> c_ulong;
        fn XKeysymToKeycode(display: *mut Display, keysym: c_ulong) -> c_uchar;
        fn XGrabKey(
            display: *mut Display,
            keycode: c_int,
            modifiers: c_uint,
            grab_window: c_ulong,
            owner_events: c_int,
            pointer_mode: c_int,
            keyboard_mode: c_int,
        ) -> c_int;
        fn XUngrabKey(
            display: *mut Display,
            keycode: c_int,
            modifiers: c_uint,
            grab_window: c_ulong,
        ) -> c_int;
        fn XSync(display: *mut Display, discard: c_int) -> c_int;
        fn XFlush(display: *mut Display) -> c_int;
        fn XNextEvent(display: *mut Display, event_return: *mut XEvent) -> c_int;
        fn XInternAtom(
            display: *mut Display,
            atom_name: *const c_char,
            only_if_exists: c_int,
        ) -> c_ulong;
        fn XSendEvent(
            display: *mut Display,
            w: c_ulong,
            propagate: c_int,
            event_mask: c_long,
            event_send: *mut XEvent,
        ) -> c_int;
        fn XSetErrorHandler(handler: XErrorHandler) -> XErrorHandler;
    }

    static GRAB_ERROR_SEEN: AtomicBool = AtomicBool::new(false);

    unsafe extern "C" fn grab_error_handler(
        _display: *mut Display,
        err: *mut XErrorEvent,
    ) -> c_int {
        if !err.is_null() && (*err).error_code == BAD_ACCESS {
            GRAB_ERROR_SEEN.store(true, Ordering::SeqCst);
        }
        0
    }

    pub fn send_stop_event(root_window: u64, stop_atom: u64) {
        if root_window == 0 || stop_atom == 0 {
            return;
        }
        unsafe {
            let dpy = XOpenDisplay(std::ptr::null());
            if dpy.is_null() {
                return;
            }
            let mut ev = XEvent { pad: [0; 24] };
            ev.xclient = XClientMessageEvent {
                type_: CLIENT_MESSAGE,
                serial: 0,
                send_event: 1,
                display: dpy,
                window: root_window as c_ulong,
                message_type: stop_atom as c_ulong,
                format: 32,
                data: [0; 5],
            };
            XSendEvent(
                dpy,
                root_window as c_ulong,
                0,
                STRUCTURE_NOTIFY_MASK | SUBSTRUCTURE_NOTIFY_MASK,
                &mut ev,
            );
            XFlush(dpy);
            XCloseDisplay(dpy);
        }
    }

    pub fn register_ctrl_s<F>(on_trigger: F) -> Result<GlobalHotkeyGuard, String>
    where
        F: Fn() + Send + 'static,
    {
        let (init_tx, init_rx) = mpsc::channel::<Result<(u64, u64), String>>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_cl = Arc::clone(&stop_flag);

        let handle = thread::Builder::new()
            .name("snapix-x11-hotkey".to_string())
            .spawn(move || unsafe {
                let dpy = XOpenDisplay(std::ptr::null());
                if dpy.is_null() {
                    let _ = init_tx.send(Err(
                        "Could not open X11 display for global Ctrl+S shortcut.".to_string(),
                    ));
                    return;
                }

                let root = XDefaultRootWindow(dpy);
                let keycode = XKeysymToKeycode(dpy, XK_S);
                if keycode == 0 {
                    XCloseDisplay(dpy);
                    let _ = init_tx.send(Err(
                        "Could not map XK_S to an X11 keycode for global Ctrl+S.".to_string(),
                    ));
                    return;
                }

                let atom_name = CString::new("SNAPIX_HOTKEY_STOP").unwrap_or_default();
                let stop_atom = XInternAtom(dpy, atom_name.as_ptr(), 0);

                GRAB_ERROR_SEEN.store(false, Ordering::SeqCst);
                let prev_handler = XSetErrorHandler(Some(grab_error_handler));

                let mods = grab_modifier_variants();
                for m in mods {
                    XGrabKey(
                        dpy,
                        keycode as c_int,
                        m as c_uint,
                        root,
                        0,
                        GRAB_MODE_ASYNC,
                        GRAB_MODE_ASYNC,
                    );
                }
                XSync(dpy, 0);
                XSetErrorHandler(prev_handler);

                if GRAB_ERROR_SEEN.load(Ordering::SeqCst) {
                    for m in mods {
                        XUngrabKey(dpy, keycode as c_int, m as c_uint, root);
                    }
                    XSync(dpy, 0);
                    XCloseDisplay(dpy);
                    let _ = init_tx.send(Err(
                        "Ctrl+S is already grabbed by another application or desktop shortcut."
                            .to_string(),
                    ));
                    return;
                }

                if init_tx.send(Ok((root as u64, stop_atom as u64))).is_err() {
                    for m in mods {
                        XUngrabKey(dpy, keycode as c_int, m as c_uint, root);
                    }
                    XSync(dpy, 0);
                    XCloseDisplay(dpy);
                    return;
                }

                let mut ev = XEvent { pad: [0; 24] };
                while !stop_cl.load(Ordering::SeqCst) {
                    XNextEvent(dpy, &mut ev);
                    let ev_type = ev.type_;
                    if ev_type == CLIENT_MESSAGE && ev.xclient.message_type == stop_atom {
                        break;
                    }
                    if ev_type == KEY_PRESS
                        && ev.xkey.keycode == keycode as c_uint
                        && !stop_cl.load(Ordering::SeqCst)
                    {
                        on_trigger();
                    }
                }

                for m in mods {
                    XUngrabKey(dpy, keycode as c_int, m as c_uint, root);
                }
                XSync(dpy, 0);
                XCloseDisplay(dpy);
            })
            .map_err(|e| format!("Failed to spawn X11 hotkey thread: {e}"))?;

        match init_rx.recv() {
            Ok(Ok((root_window, stop_atom))) => Ok(GlobalHotkeyGuard {
                stop_flag,
                root_window,
                stop_atom,
                thread: Some(handle),
            }),
            Ok(Err(msg)) => {
                let _ = handle.join();
                Err(msg)
            }
            Err(_) => {
                let _ = handle.join();
                Err("X11 hotkey thread exited unexpectedly during initialization.".to_string())
            }
        }
    }
}

// ============================================================================
// Shortcut Status Detection
// ============================================================================

fn detect_shortcut_status(session: SessionType) -> ShortcutStatus {
    match session {
        SessionType::X11 => ShortcutStatus::WindowFocusedOnly {
            reason: "Ctrl+S works when a Snapix window is focused. For system-wide capture on \
                     Linux Mint Cinnamon, open System Settings → Keyboard → Shortcuts → Custom \
                     Shortcuts and bind Ctrl+S to `snapix --capture`."
                .to_string(),
        },
        SessionType::Wayland => ShortcutStatus::Unavailable {
            reason: "Global shortcuts on Wayland require XDG Desktop Portal GlobalShortcuts \
                     support from the compositor. Use 'Capture Now' or configure a desktop \
                     shortcut to run `snapix --capture`."
                .to_string(),
        },
        SessionType::Unknown => ShortcutStatus::Unavailable {
            reason: "Could not detect X11 or Wayland session type. Use 'Capture Now' manually."
                .to_string(),
        },
    }
}

// ============================================================================
// UI Helpers
// ============================================================================

fn set_status(state: &Rc<RefCell<AppState>>, message: impl Into<String>) {
    let msg = message.into();
    let mut s = state.borrow_mut();
    s.status_message = msg.clone();
    if let Some(ref label) = s.status_label {
        label.set_text(&msg);
    }
}

fn update_mode_buttons(state: &Rc<RefCell<AppState>>) {
    let s = state.borrow();
    if let Some(ref area_btn) = s.mode_area_btn {
        if s.settings.mode == CaptureMode::AreaSelection {
            area_btn.add_css_class("suggested-action");
        } else {
            area_btn.remove_css_class("suggested-action");
        }
    }
    if let Some(ref full_btn) = s.mode_full_btn {
        if s.settings.mode == CaptureMode::FullScreen {
            full_btn.add_css_class("suggested-action");
        } else {
            full_btn.remove_css_class("suggested-action");
        }
    }
}

fn update_copy_last_sensitivity(state: &Rc<RefCell<AppState>>) {
    let s = state.borrow();
    let has_capture = s.last_capture.is_some();
    if let Some(ref btn) = s.copy_last_btn {
        btn.set_sensitive(has_capture);
    }
}

fn trigger_capture(app: &Application, state: &Rc<RefCell<AppState>>) {
    let mode = state.borrow().settings.mode;
    match mode {
        CaptureMode::FullScreen => {
            set_status(state, "Capturing full screen...");
            run_capture_job(app, state, capture_full_screen);
        }
        CaptureMode::AreaSelection => {
            show_area_selection_overlay(app, state);
        }
    }
}

fn on_capture_complete(app: &Application, state: &Rc<RefCell<AppState>>, result: CaptureResult) {
    let auto_copy = state.borrow().settings.auto_copy;
    let dims = format!("{} × {} px", result.width, result.height);
    let mode_label = result.mode.label();

    // Replace previous capture so old full-resolution buffer is dropped immediately.
    state.borrow_mut().last_capture = Some(result.clone());
    update_copy_last_sensitivity(state);

    let mut status = format!("Captured {mode_label} ({dims})");
    if auto_copy {
        let main_window = state.borrow().main_window.clone();
        if let Some(win) = main_window {
            match copy_png_to_clipboard(&win, &result.png_bytes) {
                Ok(()) => status.push_str(" — Copied PNG to clipboard"),
                Err(e) => status.push_str(&format!(" — Clipboard error: {e}")),
            }
        }
    }
    set_status(state, status);
    show_preview_window(app, state);
}

fn save_capture_to_disk(
    state: &Rc<RefCell<AppState>>,
    result: &CaptureResult,
) -> Result<PathBuf, String> {
    let (save_dir, template) = {
        let s = state.borrow();
        (
            s.settings.save_dir.clone(),
            s.settings.filename_template.clone(),
        )
    };
    let filename = format_filename(&template, &result.timestamp)?;
    let target = resolve_non_colliding_path(&save_dir, &filename);
    atomic_write(&target, &result.png_bytes)?;
    Ok(target)
}

// ============================================================================
// Desktop Frame Backdrop
// ============================================================================
//
// Why the overlay paints a grabbed desktop frame instead of relying on window
// opacity:
//
// A GTK4 toplevel only shows the live desktop through itself when the GDK
// surface really has per-pixel alpha *and* the X11 compositor blends ARGB
// windows. On plain X11 sessions (no compositor, or a compositor that does not
// pick the ARGB visual for this window) a translucent window is composited as an
// opaque one, so the user sees a solid rectangle instead of the desktop.
//
// Snapix therefore grabs the desktop *before* mapping the overlay, paints that
// still frame as the canvas backdrop, and crops the final PNG out of the very
// same frame. That keeps the desktop visible on every X11/Wayland/compositor
// combination and makes it impossible for the overlay to appear in the shot.

/// A full-monitor desktop grab in RGBA8, row-major, `width * height * 4` bytes.
#[derive(Debug)]
pub struct DesktopFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl DesktopFrame {
    pub fn new(width: u32, height: u32, rgba: Vec<u8>) -> Result<Self, String> {
        if width == 0 || height == 0 {
            return Err("Desktop frame has zero dimensions.".to_string());
        }
        let pixels = u64::from(width) * u64::from(height);
        if pixels > MAX_CAPTURE_PIXELS {
            return Err(format!("Desktop frame ({width}x{height}) is too large."));
        }
        let expected = width as usize * height as usize * 4;
        if rgba.len() != expected {
            return Err(format!("Desktop frame size mismatch: got {}.", rgba.len()));
        }
        Ok(Self {
            width,
            height,
            rgba,
        })
    }
}

/// Everything the overlay needs from the pre-captured desktop: the cairo surface
/// used as backdrop and the raw frame used to crop the final PNG.
struct FrozenDesktop {
    surface: Option<ImageSurface>,
    frame: Option<DesktopFrame>,
}

impl FrozenDesktop {
    fn new(frame: DesktopFrame, surface: Option<ImageSurface>) -> Self {
        Self {
            surface,
            frame: Some(frame),
        }
    }

    fn empty() -> Self {
        Self {
            surface: None,
            frame: None,
        }
    }
}

type BackdropCell = Rc<RefCell<Option<ImageSurface>>>;
type FrameCell = Rc<RefCell<Option<DesktopFrame>>>;

/// Logical monitor geometry, used to match a GDK monitor against an xcap monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MonitorGeom {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Pick the monitor that best matches `target`.
///
/// GDK reports logical coordinates (already divided by the display scale factor)
/// while xcap reports physical pixels, so monitors are compared through the
/// implied scale instead of assuming a 1:1 pixel mapping.
pub fn pick_monitor_index(monitors: &[MonitorGeom], target: Option<MonitorGeom>) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    if let Some(target) = target {
        if target.width > 0 && target.height > 0 {
            for (index, monitor) in monitors.iter().enumerate() {
                if monitor.width == 0 || monitor.height == 0 {
                    continue;
                }
                let scale_x = f64::from(monitor.width) / f64::from(target.width);
                let scale_y = f64::from(monitor.height) / f64::from(target.height);
                if (scale_x - scale_y).abs() > 0.02 {
                    continue;
                }
                let origin_x = (f64::from(target.x) * scale_x).round() as i32;
                let origin_y = (f64::from(target.y) * scale_y).round() as i32;
                if monitor.x == origin_x && monitor.y == origin_y {
                    return Some(index);
                }
            }
        }
    }
    monitors
        .iter()
        .position(|monitor| monitor.primary)
        .or(Some(0))
}

/// Grab the desktop of the monitor matching `target`, falling back to the primary
/// monitor when the target cannot be resolved.
fn capture_desktop_frame(target: Option<MonitorGeom>) -> Result<DesktopFrame, String> {
    let monitors = Monitor::all().map_err(|e| format!("Failed to enumerate monitors: {e}"))?;
    let geometries: Vec<MonitorGeom> = monitors
        .iter()
        .map(|monitor| MonitorGeom {
            x: monitor.x().unwrap_or(0),
            y: monitor.y().unwrap_or(0),
            width: monitor.width().unwrap_or(0),
            height: monitor.height().unwrap_or(0),
            primary: monitor.is_primary().unwrap_or(false),
        })
        .collect();
    let selected = pick_monitor_index(&geometries, target);
    let index = selected.ok_or_else(|| "No monitors detected.".to_string())?;
    let image = monitors[index]
        .capture_image()
        .map_err(|e| format!("Desktop grab failed: {e}"))?;
    DesktopFrame::new(image.width(), image.height(), image.into_raw())
}

/// Resolve the monitor a Snapix window currently lives on.
///
/// This has to run while the window is still mapped: hiding a window unrealizes
/// its GDK surface, which is what the monitor lookup is based on.
fn monitor_target_for_window(
    window: Option<&ApplicationWindow>,
) -> Option<(gdk4::Monitor, MonitorGeom)> {
    let window = window?;
    let surface = window.surface()?;
    let monitor = surface.display().monitor_at_surface(&surface)?;
    let geometry = monitor.geometry();
    let target = MonitorGeom {
        x: geometry.x(),
        y: geometry.y(),
        width: geometry.width().max(0) as u32,
        height: geometry.height().max(0) as u32,
        primary: false,
    };
    Some((monitor, target))
}

/// Convert an RGBA frame into a cairo surface usable as the overlay backdrop.
///
/// cairo's 24-bit RGB format is stored as native-endian `0x00RRGGBB` (BGR byte
/// order on little-endian machines), so red and blue are swapped while copying
/// and the padding byte of each pixel is left untouched.
pub fn desktop_frame_to_surface(frame: &DesktopFrame) -> Result<ImageSurface, String> {
    let width = i32::try_from(frame.width).map_err(|_| "Frame too wide.".to_string())?;
    let height = i32::try_from(frame.height).map_err(|_| "Frame too tall.".to_string())?;
    let created = ImageSurface::create(cairo::Format::Rgb24, width, height);
    let mut surface = created.map_err(|e| format!("Cannot allocate backdrop: {e}"))?;
    let raw_stride = surface.stride();
    let stride = usize::try_from(raw_stride).map_err(|_| "Invalid stride.".to_string())?;
    let row_bytes = frame.width as usize * 4;
    let needed = stride * height as usize;
    {
        let borrowed = surface.data();
        let mut data = borrowed.map_err(|e| format!("Cannot write backdrop: {e}"))?;
        if data.len() < needed {
            return Err("Backdrop buffer is too small.".to_string());
        }
        for (row, source_row) in frame.rgba.chunks_exact(row_bytes).enumerate() {
            let start = row * stride;
            let destination_row = &mut data[start..start + row_bytes];
            for column in 0..frame.width as usize {
                let offset = column * 4;
                destination_row[offset] = source_row[offset + 2];
                destination_row[offset + 1] = source_row[offset + 1];
                destination_row[offset + 2] = source_row[offset];
            }
        }
    }
    surface.mark_dirty();
    Ok(surface)
}

// ============================================================================
// Selection Canvas Rendering
// ============================================================================

/// Paint the desktop backdrop scaled onto the whole canvas.
fn paint_backdrop(cr: &cairo::Context, backdrop: Option<&ImageSurface>, width: f64, height: f64) {
    if let Some(surface) = backdrop {
        let source_width = f64::from(surface.width());
        let source_height = f64::from(surface.height());
        if source_width > 0.0 && source_height > 0.0 {
            let scale_x = width / source_width;
            let scale_y = height / source_height;
            let matrix = Matrix::new(scale_x, 0.0, 0.0, scale_y, 0.0, 0.0);
            let pattern = SurfacePattern::create(surface);
            pattern.set_filter(Filter::Bilinear);
            pattern.set_matrix(matrix);
            if cr.set_source(&pattern).is_ok() {
                let _ = cr.paint();
                return;
            }
        }
    }
    let (r, g, b) = OVERLAY_FALLBACK_RGB;
    cr.set_source_rgb(r, g, b);
    cr.rectangle(0.0, 0.0, width, height);
    let _ = cr.fill();
}

/// Draw a small dark pill with `text` at (`x`, `y`) and return its size.
fn paint_label_pill(cr: &cairo::Context, text: &str, x: f64, y: f64) -> (f64, f64) {
    cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Bold);
    cr.set_font_size(SELECTION_LABEL_FONT_SIZE);
    let Ok(extents) = cr.text_extents(text) else {
        return (0.0, 0.0);
    };
    let padding_x = 8.0;
    let padding_y = 5.0;
    let width = extents.width() + padding_x * 2.0;
    let height = extents.height() + padding_y * 2.0;

    cr.set_source_rgba(0.04, 0.05, 0.07, 0.78);
    cr.rectangle(x, y, width, height);
    let _ = cr.fill();

    let text_x = x + padding_x - extents.x_bearing();
    let text_y = y + padding_y - extents.y_bearing();
    cr.set_source_rgba(1.0, 1.0, 1.0, 0.96);
    cr.move_to(text_x, text_y);
    let _ = cr.show_text(text);
    (width, height)
}

/// Draw the selection border: a dark outline for contrast plus the accent line.
fn paint_selection_border(cr: &cairo::Context, rect: SelectionRect) {
    let (x, y) = (f64::from(rect.x), f64::from(rect.y));
    let (width, height) = (f64::from(rect.width), f64::from(rect.height));

    cr.set_source_rgba(0.0, 0.0, 0.0, 0.55);
    cr.set_line_width(SELECTION_BORDER_WIDTH + 2.0);
    cr.rectangle(x, y, width, height);
    let _ = cr.stroke();

    let (r, g, b) = SELECTION_ACCENT_RGB;
    cr.set_source_rgba(r, g, b, 1.0);
    cr.set_line_width(SELECTION_BORDER_WIDTH);
    cr.rectangle(x, y, width, height);
    let _ = cr.stroke();
}

/// Draw the live `width × height` readout next to the selection.
fn paint_dimension_label(
    cr: &cairo::Context,
    rect: SelectionRect,
    canvas_width: f64,
    canvas_height: f64,
) {
    let text = format!("{} × {} px", rect.width, rect.height);
    cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Bold);
    cr.set_font_size(SELECTION_LABEL_FONT_SIZE);
    let Ok(extents) = cr.text_extents(&text) else {
        return;
    };
    let pill_width = extents.width() + 16.0;
    let pill_height = extents.height() + 10.0;

    let mut x = f64::from(rect.x);
    let mut y = f64::from(rect.bottom()) + 8.0;
    if y + pill_height > canvas_height {
        y = f64::from(rect.bottom()) - pill_height - 8.0;
    }
    if y < 0.0 {
        y = f64::from(rect.y) + 8.0;
    }
    if x + pill_width > canvas_width {
        x = canvas_width - pill_width - 4.0;
    }
    let x = x.max(4.0);
    paint_label_pill(cr, &text, x, y);
}

/// Draw the "drag to select" hint shown before a drag starts.
fn paint_hint(cr: &cairo::Context, canvas_width: f64) {
    const HINT: &str = "Drag to select an area - Esc to cancel";
    cr.select_font_face("Sans", FontSlant::Normal, FontWeight::Bold);
    cr.set_font_size(SELECTION_LABEL_FONT_SIZE);
    let Ok(extents) = cr.text_extents(HINT) else {
        return;
    };
    let width = extents.width() + 20.0;
    let x = ((canvas_width - width) / 2.0).max(4.0);
    paint_label_pill(cr, HINT, x, 28.0);
}

/// Render the whole selection canvas: desktop backdrop, dimmed surroundings, a
/// perfectly clear selection window, its border and the live pixel dimensions.
pub fn paint_selection_canvas(
    cr: &cairo::Context,
    backdrop: Option<&ImageSurface>,
    canvas_width: f64,
    canvas_height: f64,
    selection: Option<SelectionRect>,
) {
    if canvas_width <= 0.0 || canvas_height <= 0.0 {
        return;
    }

    paint_backdrop(cr, backdrop, canvas_width, canvas_height);

    let selection = selection.filter(|rect| rect.width > 0 && rect.height > 0);
    let Some(rect) = selection else {
        paint_hint(cr, canvas_width);
        return;
    };

    // Dim everything, then repaint the untouched backdrop inside the selection so
    // the region under inspection stays crisp and fully visible.
    cr.set_source_rgba(0.0, 0.0, 0.0, SELECTION_DIM_ALPHA);
    cr.rectangle(0.0, 0.0, canvas_width, canvas_height);
    let _ = cr.fill();

    let (x, y) = (f64::from(rect.x), f64::from(rect.y));
    let (width, height) = (f64::from(rect.width), f64::from(rect.height));
    let _ = cr.save();
    cr.rectangle(x, y, width, height);
    cr.clip();
    paint_backdrop(cr, backdrop, canvas_width, canvas_height);
    let _ = cr.restore();

    paint_selection_border(cr, rect);
    paint_dimension_label(cr, rect, canvas_width, canvas_height);
}

/// Crop the selection out of a pre-captured desktop frame.
///
/// `canvas_width`/`canvas_height` are the logical size of the overlay the user
/// dragged on while the frame holds physical pixels, so the ratio between the two
/// is exactly the display scale factor.
pub fn capture_region_from_frame(
    frame: &DesktopFrame,
    rect: SelectionRect,
    canvas_width: f64,
    canvas_height: f64,
) -> Result<CaptureResult, String> {
    if canvas_width <= 0.0 || canvas_height <= 0.0 {
        return Err("Selection canvas has no size.".to_string());
    }
    if !rect.is_valid(MIN_SELECTION_PX) {
        return Err("Selection is too small.".to_string());
    }

    let scale_x = f64::from(frame.width) / canvas_width;
    let scale_y = f64::from(frame.height) / canvas_height;
    // Move the logical selection into frame pixels, then keep it inside the frame.
    let scaled = rect.scaled(scale_x, scale_y);
    let crop = scaled.clamped_to(frame.width as i32, frame.height as i32);

    if crop.width == 0 || crop.height == 0 {
        return Err("Selection is outside the captured display.".to_string());
    }
    let crop_width = crop.width as u32;
    let crop_height = crop.height as u32;
    if crop_width < MIN_SELECTION_PX as u32 || crop_height < MIN_SELECTION_PX as u32 {
        return Err("Selection is too small after scaling.".to_string());
    }

    let frame_row_bytes = frame.width as usize * 4;
    let crop_row_bytes = crop_width as usize * 4;
    let mut pixels = Vec::with_capacity(crop_row_bytes * crop_height as usize);
    for row in crop.y..crop.bottom() {
        let start = row as usize * frame_row_bytes + crop.x as usize * 4;
        pixels.extend_from_slice(&frame.rgba[start..start + crop_row_bytes]);
    }

    let png_bytes = encode_rgba_to_png(crop_width, crop_height, &pixels)?;
    Ok(CaptureResult {
        png_bytes,
        width: crop_width,
        height: crop_height,
        mode: CaptureMode::AreaSelection,
        timestamp: Local::now(),
    })
}

// ============================================================================
// Area Selection Overlay Window
// ============================================================================

type DragCoordinates = (f64, f64, f64, f64);
type DragState = Rc<RefCell<Option<DragCoordinates>>>;
/// Snapix windows hidden while the desktop frame is grabbed.
type RestoreState = Rc<RefCell<Option<Vec<Window>>>>;

/// Convert the raw drag coordinates into a normalized selection rectangle.
fn selection_from_drag(coords: Option<DragCoordinates>) -> Option<SelectionRect> {
    let (sx, sy, cx, cy) = coords?;
    Some(SelectionRect::from_points(sx, sy, cx, cy))
}

/// Hide Snapix's own windows so they cannot become part of the desktop frame.
fn hide_snapix_windows(state: &Rc<RefCell<AppState>>) -> Vec<Window> {
    let candidates = {
        let s = state.borrow();
        let mut windows: Vec<Window> = Vec::new();
        if let Some(win) = s.main_window.clone() {
            windows.push(win.upcast::<Window>());
        }
        if let Some(win) = s.preview_window.clone() {
            windows.push(win);
        }
        windows
    };
    let mut hidden = Vec::new();
    for window in candidates {
        if window.is_visible() {
            window.set_visible(false);
            hidden.push(window);
        }
    }
    hidden
}

/// Restore the windows hidden by [`hide_snapix_windows`]; safe to call twice.
fn restore_snapix_windows(restore: &RestoreState) {
    let windows = restore.borrow_mut().take();
    if let Some(windows) = windows {
        for window in windows {
            window.set_visible(true);
        }
    }
}

/// Run a capture job off the GTK main thread and report the result back on it.
fn run_capture_job<F>(app: &Application, state: &Rc<RefCell<AppState>>, job: F)
where
    F: FnOnce() -> Result<CaptureResult, String> + Send + 'static,
{
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let _ = sender.send(job());
    });

    let app_cl = app.clone();
    let state_cl = Rc::clone(state);
    glib::timeout_add_local(
        std::time::Duration::from_millis(25),
        move || match receiver.try_recv() {
            Ok(Ok(result)) => {
                on_capture_complete(&app_cl, &state_cl, result);
                glib::ControlFlow::Break
            }
            Ok(Err(err)) => {
                set_status(&state_cl, format!("Capture error: {err}"));
                glib::ControlFlow::Break
            }
            Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
            Err(mpsc::TryRecvError::Disconnected) => {
                set_status(&state_cl, "Capture thread terminated unexpectedly.");
                glib::ControlFlow::Break
            }
        },
    );
}

/// Start an area selection: hide Snapix, grab the desktop, then map the overlay.
fn show_area_selection_overlay(app: &Application, state: &Rc<RefCell<AppState>>) {
    // Resolve the monitor *before* hiding windows, because hiding unrealizes the
    // GDK surface the monitor lookup is based on.
    let target = {
        let main_window = state.borrow().main_window.clone();
        monitor_target_for_window(main_window.as_ref())
    };
    let (monitor, geometry) = target.unzip();

    let restore: RestoreState = Rc::new(RefCell::new(Some(hide_snapix_windows(state))));

    let app_cl = app.clone();
    let state_cl = Rc::clone(state);
    glib::timeout_add_local_once(
        std::time::Duration::from_millis(OVERLAY_HIDE_SETTLE_MS),
        move || {
            let desktop = match capture_desktop_frame(geometry) {
                Ok(frame) => match desktop_frame_to_surface(&frame) {
                    Ok(surface) => FrozenDesktop::new(frame, Some(surface)),
                    Err(err) => {
                        set_status(&state_cl, format!("Backdrop error: {err}"));
                        FrozenDesktop::new(frame, None)
                    }
                },
                Err(err) => {
                    set_status(&state_cl, format!("Desktop grab error: {err}"));
                    FrozenDesktop::empty()
                }
            };
            let overlay = build_selection_overlay(&app_cl, &state_cl, monitor, desktop, restore);
            overlay.present();
        },
    );
}

/// Build the fullscreen selection overlay for one monitor.
fn build_selection_overlay(
    app: &Application,
    state: &Rc<RefCell<AppState>>,
    monitor: Option<gdk4::Monitor>,
    desktop: FrozenDesktop,
    restore: RestoreState,
) -> Window {
    let overlay = Window::builder()
        .application(app)
        .title("Snapix Area Selection")
        .decorated(false)
        .modal(true)
        .build();
    if let Some(monitor) = monitor.as_ref() {
        overlay.fullscreen_on_monitor(monitor);
    } else {
        overlay.fullscreen();
    }

    let backdrop_cell: BackdropCell = Rc::new(RefCell::new(desktop.surface));
    let frame_cell: FrameCell = Rc::new(RefCell::new(desktop.frame));
    let drag_state: DragState = Rc::new(RefCell::new(None));

    let drawing_area = DrawingArea::new();
    drawing_area.set_hexpand(true);
    drawing_area.set_vexpand(true);
    drawing_area.set_cursor_from_name(Some("crosshair"));

    {
        let drag_state = Rc::clone(&drag_state);
        let backdrop_cell = Rc::clone(&backdrop_cell);
        drawing_area.set_draw_func(move |_area, cr, width, height| {
            // Copy the drag coordinates out of the borrow before painting: holding
            // the `Ref` across the paint call keeps the cell borrowed and would
            // make any later `borrow_mut()` panic.
            let current = *drag_state.borrow();
            let selection = selection_from_drag(current);
            paint_selection_canvas(
                cr,
                backdrop_cell.borrow().as_ref(),
                f64::from(width),
                f64::from(height),
                selection,
            );
        });
    }

    let drag = GestureDrag::new();
    {
        let drag_state = Rc::clone(&drag_state);
        let da = drawing_area.clone();
        drag.connect_drag_begin(move |_g, x, y| {
            *drag_state.borrow_mut() = Some((x, y, x, y));
            da.queue_draw();
        });
    }
    {
        let drag_state = Rc::clone(&drag_state);
        let da = drawing_area.clone();
        drag.connect_drag_update(move |_g, ox, oy| {
            // Copy the start point out of the immutable borrow first so the mutable
            // borrow below does not overlap it (see the RefCell fixes in PR #2).
            let current = *drag_state.borrow();
            if let Some((sx, sy, _, _)) = current {
                *drag_state.borrow_mut() = Some((sx, sy, sx + ox, sy + oy));
                da.queue_draw();
            }
        });
    }
    {
        let drag_state = Rc::clone(&drag_state);
        let frame_cell = Rc::clone(&frame_cell);
        let overlay_cl = overlay.clone();
        let app_cl = app.clone();
        let state_cl = Rc::clone(state);
        let restore_cl = Rc::clone(&restore);
        let da = drawing_area.clone();
        drag.connect_drag_end(move |_g, ox, oy| {
            let coords = drag_state.borrow_mut().take();
            // Read the canvas size before closing: unmapping the overlay may clear
            // the widget allocation.
            let canvas = (f64::from(da.width()), f64::from(da.height()));
            overlay_cl.close();
            restore_snapix_windows(&restore_cl);

            let Some((sx, sy, _, _)) = coords else {
                return;
            };
            let rect = SelectionRect::from_points(sx, sy, sx + ox, sy + oy);
            if !rect.is_valid(MIN_SELECTION_PX) {
                set_status(&state_cl, "Area selection cancelled (too small).");
                return;
            }

            // Move the frozen frame out of the cell before the job runs so the
            // capture never holds a `RefCell` borrow across a UI callback.
            let frozen = frame_cell.borrow_mut().take();
            if let Some(frame) = frozen {
                set_status(&state_cl, "Capturing area selection...");
                run_capture_job(&app_cl, &state_cl, move || {
                    capture_region_from_frame(&frame, rect, canvas.0, canvas.1)
                });
            } else {
                // No frozen frame was available: the overlay is already hidden, so
                // fall back to the live screen grab used by earlier versions.
                let app_inner = app_cl.clone();
                let state_inner = Rc::clone(&state_cl);
                glib::timeout_add_local_once(std::time::Duration::from_millis(160), move || {
                    match capture_region(rect) {
                        Ok(result) => on_capture_complete(&app_inner, &state_inner, result),
                        Err(err) => set_status(&state_inner, format!("Capture error: {err}")),
                    }
                });
            }
        });
    }
    drawing_area.add_controller(drag);

    let key_ctrl = EventControllerKey::new();
    {
        let drag_state = Rc::clone(&drag_state);
        let overlay_cl = overlay.clone();
        let state_cl = Rc::clone(state);
        let restore_cl = Rc::clone(&restore);
        key_ctrl.connect_key_pressed(move |_ctrl, key, _code, _mods| {
            if key == gdk4::Key::Escape {
                drag_state.borrow_mut().take();
                overlay_cl.close();
                restore_snapix_windows(&restore_cl);
                set_status(&state_cl, "Area selection cancelled.");
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    overlay.add_controller(key_ctrl);

    // Safety net: never leave the main window hidden if the overlay is torn down
    // by anything other than drag-end or Escape.
    {
        let restore_cl = Rc::clone(&restore);
        overlay.connect_close_request(move |_| {
            restore_snapix_windows(&restore_cl);
            glib::Propagation::Proceed
        });
    }

    overlay.set_child(Some(&drawing_area));
    overlay
}

// ============================================================================
// Preview Window
// ============================================================================

fn show_preview_window(app: &Application, state: &Rc<RefCell<AppState>>) {
    let capture = match state.borrow().last_capture.clone() {
        Some(c) => c,
        None => return,
    };

    let old_preview = state.borrow_mut().preview_window.take();
    if let Some(old) = old_preview {
        old.close();
    }

    let win = Window::builder()
        .application(app)
        .title("Snapix Preview")
        .default_width(720)
        .default_height(480)
        .build();
    apply_window_icon(&win);

    let vbox = GtkBox::new(Orientation::Vertical, 8);
    vbox.set_margin_top(10);
    vbox.set_margin_bottom(10);
    vbox.set_margin_start(10);
    vbox.set_margin_end(10);

    let info_label = Label::new(Some(&format!(
        "{}  •  {} × {} px",
        capture.mode.label(),
        capture.width,
        capture.height
    )));
    info_label.set_halign(Align::Start);
    vbox.append(&info_label);

    let scroller = ScrolledWindow::builder()
        .hexpand(true)
        .vexpand(true)
        .build();
    let bytes = glib::Bytes::from(&capture.png_bytes);
    if let Ok(texture) = gdk4::Texture::from_bytes(&bytes) {
        let picture = Picture::for_paintable(&texture);
        picture.set_can_shrink(true);
        scroller.set_child(Some(&picture));
    } else {
        scroller.set_child(Some(&Label::new(Some("Unable to render preview image."))));
    }
    vbox.append(&scroller);

    let btn_row = GtkBox::new(Orientation::Horizontal, 8);
    btn_row.set_halign(Align::End);

    let copy_btn = Button::with_label("Copy PNG");
    {
        let state_cl = Rc::clone(state);
        let win_cl = win.clone();
        copy_btn.connect_clicked(move |_| {
            // Extract the PNG bytes out of the immutable borrow before mutating state
            // via `set_status`. Previously `if let Some(ref c) = state_cl.borrow()...`
            // kept the immutable Ref alive while `set_status` performed `borrow_mut()`,
            // causing a "RefCell already borrowed" panic.
            let bytes = state_cl
                .borrow()
                .last_capture
                .as_ref()
                .map(|c| c.png_bytes.clone());
            if let Some(bytes) = bytes {
                match copy_png_to_clipboard(&win_cl, &bytes) {
                    Ok(()) => set_status(&state_cl, "Copied PNG image to clipboard."),
                    Err(e) => set_status(&state_cl, format!("Clipboard error: {e}")),
                }
            }
        });
    }
    btn_row.append(&copy_btn);

    let save_btn = Button::with_label("Save PNG");
    save_btn.add_css_class("suggested-action");
    {
        let state_cl = Rc::clone(state);
        save_btn.connect_clicked(move |_| {
            let cap = state_cl.borrow().last_capture.clone();
            if let Some(c) = cap {
                match save_capture_to_disk(&state_cl, &c) {
                    Ok(path) => set_status(&state_cl, format!("Saved to {}", path.display())),
                    Err(e) => set_status(&state_cl, format!("Save error: {e}")),
                }
            }
        });
    }
    btn_row.append(&save_btn);

    let close_btn = Button::with_label("Close");
    {
        let win_cl = win.clone();
        close_btn.connect_clicked(move |_| win_cl.close());
    }
    btn_row.append(&close_btn);

    vbox.append(&btn_row);
    win.set_child(Some(&vbox));

    {
        let state_cl = Rc::clone(state);
        win.connect_close_request(move |_| {
            state_cl.borrow_mut().preview_window = None;
            glib::Propagation::Proceed
        });
    }

    state.borrow_mut().preview_window = Some(win.clone());
    win.present();
}

// ============================================================================
// Settings Window
// ============================================================================

fn show_settings_window(app: &Application, state: &Rc<RefCell<AppState>>) {
    let existing = state.borrow().settings_window.clone();
    if let Some(existing) = existing {
        existing.present();
        return;
    }

    let win = Window::builder()
        .application(app)
        .title("Snapix Settings")
        .default_width(480)
        .resizable(false)
        .build();
    apply_window_icon(&win);

    let vbox = GtkBox::new(Orientation::Vertical, 10);
    vbox.set_margin_top(14);
    vbox.set_margin_bottom(14);
    vbox.set_margin_start(14);
    vbox.set_margin_end(14);

    let current = state.borrow().settings.clone();

    // Save directory
    let dir_label = Label::new(Some("Save Directory"));
    dir_label.set_halign(Align::Start);
    let dir_entry = Entry::new();
    dir_entry.set_text(&current.save_dir.display().to_string());
    vbox.append(&dir_label);
    vbox.append(&dir_entry);

    // Filename template
    let tpl_label = Label::new(Some("Filename Template (strftime)"));
    tpl_label.set_halign(Align::Start);
    let tpl_entry = Entry::new();
    tpl_entry.set_text(&current.filename_template);
    vbox.append(&tpl_label);
    vbox.append(&tpl_entry);

    // Auto-copy
    let auto_copy_chk = CheckButton::with_label("Auto-copy PNG to clipboard after capture");
    auto_copy_chk.set_active(current.auto_copy);
    vbox.append(&auto_copy_chk);

    // Autostart
    let autostart_chk =
        CheckButton::with_label("Start Snapix automatically at login (XDG autostart)");
    autostart_chk.set_active(current.autostart);
    vbox.append(&autostart_chk);

    vbox.append(&Separator::new(Orientation::Horizontal));

    // Shortcut & session info
    let (session_lbl, shortcut_summary, shortcut_detail) = {
        let s = state.borrow();
        (
            s.session.label().to_string(),
            s.shortcut_status.summary(),
            s.shortcut_status.detail().to_string(),
        )
    };
    let shortcut_hdr = Label::new(Some(&format!(
        "Session: {session_lbl}  •  {shortcut_summary}"
    )));
    shortcut_hdr.set_halign(Align::Start);
    shortcut_hdr.set_wrap(true);
    vbox.append(&shortcut_hdr);

    let shortcut_help = Label::new(Some(&shortcut_detail));
    shortcut_help.set_halign(Align::Start);
    shortcut_help.set_wrap(true);
    vbox.append(&shortcut_help);

    let retry_btn = Button::with_label("Retry Shortcut Detection");
    {
        let state_cl = Rc::clone(state);
        let hdr_cl = shortcut_hdr.clone();
        let help_cl = shortcut_help.clone();
        retry_btn.connect_clicked(move |_| {
            let status = detect_shortcut_status(state_cl.borrow().session);
            hdr_cl.set_text(&format!(
                "Session: {}  •  {}",
                state_cl.borrow().session.label(),
                status.summary()
            ));
            help_cl.set_text(status.detail());
            let mut s = state_cl.borrow_mut();
            s.shortcut_status = status.clone();
            if let Some(ref lbl) = s.shortcut_label {
                lbl.set_text(&status.summary());
            }
        });
    }
    vbox.append(&retry_btn);

    vbox.append(&Separator::new(Orientation::Horizontal));

    // Performance snapshot (on demand)
    let perf = PerformanceSnapshot::read_current();
    let perf_label = Label::new(Some(&format!(
        "Snapix process memory (RSS): {:.2} MiB  (Virtual: {:.2} MiB)",
        perf.rss_mib(),
        perf.vms_mib()
    )));
    perf_label.set_halign(Align::Start);
    vbox.append(&perf_label);

    let refresh_perf_btn = Button::with_label("Refresh Memory Usage");
    {
        let perf_lbl_cl = perf_label.clone();
        refresh_perf_btn.connect_clicked(move |_| {
            let p = PerformanceSnapshot::read_current();
            perf_lbl_cl.set_text(&format!(
                "Snapix process memory (RSS): {:.2} MiB  (Virtual: {:.2} MiB)",
                p.rss_mib(),
                p.vms_mib()
            ));
        });
    }
    vbox.append(&refresh_perf_btn);

    // Save / Close buttons
    let btn_row = GtkBox::new(Orientation::Horizontal, 8);
    btn_row.set_halign(Align::End);

    let save_btn = Button::with_label("Save Settings");
    save_btn.add_css_class("suggested-action");
    {
        let state_cl = Rc::clone(state);
        let win_cl = win.clone();
        save_btn.connect_clicked(move |_| {
            let tpl = tpl_entry.text().to_string();
            if let Err(err) = format_filename(&tpl, &Local::now()) {
                set_status(&state_cl, format!("Invalid filename template: {err}"));
                return;
            }
            let new_autostart = autostart_chk.is_active();
            let mut msg = "Settings saved.".to_string();
            let status_label = {
                let mut s = state_cl.borrow_mut();
                s.settings.save_dir = PathBuf::from(dir_entry.text().to_string());
                s.settings.filename_template = tpl;
                s.settings.auto_copy = auto_copy_chk.is_active();
                s.settings.autostart = new_autostart;

                if let Err(e) = save_settings(&s.settings) {
                    msg = format!("Settings save error: {e}");
                } else if let Err(e) = sync_autostart(new_autostart) {
                    msg = format!("Autostart update error: {e}");
                }
                s.status_message = msg.clone();
                s.status_label.clone()
            };
            if let Some(lbl) = status_label {
                lbl.set_text(&msg);
            }
            // The close-request callback clears `settings_window` through the same
            // `RefCell`, so the mutable borrow must be released before closing.
            win_cl.close();
        });
    }
    btn_row.append(&save_btn);

    let close_btn = Button::with_label("Close");
    {
        let win_cl = win.clone();
        close_btn.connect_clicked(move |_| win_cl.close());
    }
    btn_row.append(&close_btn);
    vbox.append(&btn_row);

    win.set_child(Some(&vbox));
    {
        let state_cl = Rc::clone(state);
        win.connect_close_request(move |_| {
            state_cl.borrow_mut().settings_window = None;
            glib::Propagation::Proceed
        });
    }
    state.borrow_mut().settings_window = Some(win.clone());
    win.present();
}

// ============================================================================
// Application Icon
// ============================================================================

/// Decode the compiled-in brand icon into a texture.
///
/// Reading the PNG from the binary (instead of `assets/snapix-icon.png`) means the
/// icon shows up no matter where Snapix is started from: a relative path resolved
/// against the working directory was the reason the brand image used to fall back
/// to a missing-icon placeholder.
fn app_icon_texture() -> Option<gdk4::Texture> {
    let bytes = glib::Bytes::from_static(APP_ICON_PNG);
    gdk4::Texture::from_bytes(&bytes).ok()
}

/// Build the branded image shown in the main window header row.
fn brand_icon_image() -> Image {
    let image = match app_icon_texture() {
        Some(texture) => Image::from_paintable(Some(&texture)),
        None => Image::from_icon_name(APP_ICON_NAME),
    };
    image.set_pixel_size(BRAND_ICON_PIXEL_SIZE);
    image
}

/// Point a window at the installed icon theme entry so title bars, Cinnamon's
/// taskbar and the window switcher can resolve `com.justmearlandolol.snapix`.
fn apply_window_icon(window: &impl IsA<Window>) {
    window.set_icon_name(Some(APP_ICON_NAME));
}

// ============================================================================
// Main Window
// ============================================================================

fn build_main_window(app: &Application, state: &Rc<RefCell<AppState>>) {
    let header = HeaderBar::new();
    let title = Label::new(Some(APP_NAME));
    title.add_css_class("title");
    header.set_title_widget(Some(&title));

    let win = ApplicationWindow::builder()
        .application(app)
        .title(APP_NAME)
        .default_width(380)
        .resizable(false)
        .build();
    win.set_titlebar(Some(&header));
    apply_window_icon(&win);

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(16);
    vbox.set_margin_end(16);

    // Branding row
    let brand_row = GtkBox::new(Orientation::Horizontal, 10);
    brand_row.set_halign(Align::Center);
    brand_row.append(&brand_icon_image());
    let name_lbl = Label::new(Some(APP_NAME));
    name_lbl.add_css_class("title-2");
    brand_row.append(&name_lbl);
    vbox.append(&brand_row);

    // Exactly two capture mode options
    let mode_row = GtkBox::new(Orientation::Horizontal, 6);
    mode_row.set_homogeneous(true);
    mode_row.add_css_class("linked");

    let area_btn = Button::with_label("Area Selection");
    let full_btn = Button::with_label("Full Screen");
    {
        let state_cl = Rc::clone(state);
        area_btn.connect_clicked(move |_| {
            {
                let mut s = state_cl.borrow_mut();
                s.settings.mode = CaptureMode::AreaSelection;
                let _ = save_settings(&s.settings);
            }
            update_mode_buttons(&state_cl);
            set_status(&state_cl, "Mode: Area Selection");
        });
    }
    {
        let state_cl = Rc::clone(state);
        full_btn.connect_clicked(move |_| {
            {
                let mut s = state_cl.borrow_mut();
                s.settings.mode = CaptureMode::FullScreen;
                let _ = save_settings(&s.settings);
            }
            update_mode_buttons(&state_cl);
            set_status(&state_cl, "Mode: Full Screen");
        });
    }
    mode_row.append(&area_btn);
    mode_row.append(&full_btn);
    vbox.append(&mode_row);

    // Primary Capture button
    let capture_btn = Button::with_label("Capture Now");
    capture_btn.add_css_class("suggested-action");
    {
        let app_cl = app.clone();
        let state_cl = Rc::clone(state);
        capture_btn.connect_clicked(move |_| {
            trigger_capture(&app_cl, &state_cl);
        });
    }
    vbox.append(&capture_btn);

    // Secondary actions
    let copy_last_btn = Button::with_label("Copy Last Screenshot");
    copy_last_btn.set_sensitive(false);
    {
        let state_cl = Rc::clone(state);
        let win_cl = win.clone();
        copy_last_btn.connect_clicked(move |_| {
            // Extract the PNG bytes out of the immutable borrow before mutating state
            // via `set_status`. Previously `if let Some(ref c) = state_cl.borrow()...`
            // kept the immutable Ref alive while `set_status` performed `borrow_mut()`,
            // causing a "RefCell already borrowed" panic.
            let bytes = state_cl
                .borrow()
                .last_capture
                .as_ref()
                .map(|c| c.png_bytes.clone());
            if let Some(bytes) = bytes {
                match copy_png_to_clipboard(&win_cl, &bytes) {
                    Ok(()) => set_status(&state_cl, "Copied last screenshot to clipboard."),
                    Err(e) => set_status(&state_cl, format!("Clipboard error: {e}")),
                }
            }
        });
    }
    vbox.append(&copy_last_btn);

    let bottom_row = GtkBox::new(Orientation::Horizontal, 8);
    bottom_row.set_homogeneous(true);

    let settings_btn = Button::with_label("Settings");
    {
        let app_cl = app.clone();
        let state_cl = Rc::clone(state);
        settings_btn.connect_clicked(move |_| {
            show_settings_window(&app_cl, &state_cl);
        });
    }
    bottom_row.append(&settings_btn);

    let quit_btn = Button::with_label("Quit Snapix");
    quit_btn.add_css_class("destructive-action");
    {
        let app_cl = app.clone();
        quit_btn.connect_clicked(move |_| {
            app_cl.quit();
        });
    }
    bottom_row.append(&quit_btn);
    vbox.append(&bottom_row);

    vbox.append(&Separator::new(Orientation::Horizontal));

    let shortcut_label = Label::new(Some(&state.borrow().shortcut_status.summary()));
    shortcut_label.set_halign(Align::Start);
    shortcut_label.set_wrap(true);
    vbox.append(&shortcut_label);

    let status_label = Label::new(Some(&state.borrow().status_message));
    status_label.set_halign(Align::Start);
    status_label.set_wrap(true);
    vbox.append(&status_label);

    // Window-focused Ctrl+S handler
    let key_ctrl = EventControllerKey::new();
    {
        let app_cl = app.clone();
        let state_cl = Rc::clone(state);
        key_ctrl.connect_key_pressed(move |_ctrl, key, _code, mods| {
            let is_ctrl = mods.contains(gdk4::ModifierType::CONTROL_MASK);
            if is_ctrl && (key == gdk4::Key::s || key == gdk4::Key::S) {
                trigger_capture(&app_cl, &state_cl);
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    win.add_controller(key_ctrl);

    // Hide on close so the background process remains active
    {
        let win_cl = win.clone();
        win.connect_close_request(move |_| {
            win_cl.set_visible(false);
            glib::Propagation::Stop
        });
    }

    win.set_child(Some(&vbox));

    {
        let mut s = state.borrow_mut();
        s.main_window = Some(win.clone());
        s.status_label = Some(status_label);
        s.copy_last_btn = Some(copy_last_btn);
        s.shortcut_label = Some(shortcut_label);
        s.mode_area_btn = Some(area_btn);
        s.mode_full_btn = Some(full_btn);
    }
    update_mode_buttons(state);
    win.present();
}

// ============================================================================
// Entry Point
// ============================================================================

thread_local! {
    static UI_CONTEXT: RefCell<Option<(Application, Rc<RefCell<AppState>>)>> =
        const { RefCell::new(None) };
}

fn main() {
    let app = Application::builder()
        .application_id(APP_ID)
        .flags(gtk4::gio::ApplicationFlags::HANDLES_COMMAND_LINE)
        .build();

    let (settings, load_warn) = load_settings();
    let session = SessionType::detect();
    let shortcut_status = detect_shortcut_status(session);
    let initial_status = load_warn.unwrap_or_else(|| "Ready.".to_string());

    let state = Rc::new(RefCell::new(AppState {
        settings,
        last_capture: None,
        session,
        shortcut_status,
        status_message: initial_status,
        main_window: None,
        preview_window: None,
        settings_window: None,
        status_label: None,
        copy_last_btn: None,
        shortcut_label: None,
        mode_area_btn: None,
        mode_full_btn: None,
    }));

    let hold_guard: Rc<RefCell<Option<gtk4::gio::ApplicationHoldGuard>>> =
        Rc::new(RefCell::new(None));
    let hotkey_guard: Rc<RefCell<Option<GlobalHotkeyGuard>>> = Rc::new(RefCell::new(None));

    {
        let state_cl = Rc::clone(&state);
        let hold_cl = Rc::clone(&hold_guard);
        let hotkey_cl = Rc::clone(&hotkey_guard);
        app.connect_startup(move |app| {
            // Register the application icon for every window (X11 title bars, taskbar,
            // window switcher). The theme lookup uses the installed `hicolor` entry,
            // while the in-app brand image is compiled into the binary.
            Window::set_default_icon_name(APP_ICON_NAME);

            // Keep the process alive when all windows are hidden (background mode).
            *hold_cl.borrow_mut() = Some(app.hold());

            UI_CONTEXT.with(|ctx| {
                *ctx.borrow_mut() = Some((app.clone(), Rc::clone(&state_cl)));
            });

            // Register global Ctrl+S shortcut once on X11. Do not silently claim global
            // support if registration fails (e.g., BadAccess conflict or Wayland).
            if state_cl.borrow().session == SessionType::X11 && hotkey_cl.borrow().is_none() {
                match GlobalHotkeyGuard::register_x11_ctrl_s(|| {
                    glib::idle_add(|| {
                        UI_CONTEXT.with(|ctx| {
                            if let Some((app, state)) = ctx.borrow().as_ref() {
                                trigger_capture(app, state);
                            }
                        });
                        glib::ControlFlow::Break
                    });
                }) {
                    Ok(guard) => {
                        *hotkey_cl.borrow_mut() = Some(guard);
                        state_cl.borrow_mut().shortcut_status = ShortcutStatus::GlobalActive {
                            backend: "X11".to_string(),
                            detail: "Ctrl+S is registered globally on X11 (XGrabKey). Works \
                                     while Snapix is visible, minimized, or hidden in the \
                                     background."
                                .to_string(),
                        };
                    }
                    Err(reason) => {
                        state_cl.borrow_mut().shortcut_status =
                            ShortcutStatus::Unavailable { reason };
                    }
                }
            }
        });
    }

    {
        let state_cl = Rc::clone(&state);
        app.connect_command_line(move |app, cmd_line| {
            let args = cmd_line.arguments();
            let capture_requested = parse_capture_flag(&args);

            // Clone the window handle and release the immutable borrow before building
            // or presenting UI. In edition 2021, an `if let` scrutinee borrow can remain
            // alive through the `else` branch, whose window setup takes `borrow_mut()`.
            let main_window = state_cl.borrow().main_window.clone();
            if let Some(win) = main_window {
                win.present();
            } else {
                build_main_window(app, &state_cl);
            }

            if capture_requested {
                // Give the main window a moment to be mapped: the first capture resolves
                // its monitor from the window surface, and the frozen desktop frame must
                // not contain a half-drawn Snapix window.
                let app_cl = app.clone();
                let state_cl2 = Rc::clone(&state_cl);
                glib::timeout_add_local_once(std::time::Duration::from_millis(250), move || {
                    trigger_capture(&app_cl, &state_cl2);
                });
            }
            0
        });
    }

    {
        let hold_cl = Rc::clone(&hold_guard);
        let hotkey_cl = Rc::clone(&hotkey_guard);
        app.connect_shutdown(move |_| {
            if let Some(mut guard) = hotkey_cl.borrow_mut().take() {
                guard.unregister();
            }
            UI_CONTEXT.with(|ctx| {
                *ctx.borrow_mut() = None;
            });
            let _ = hold_cl.borrow_mut().take();
        });
    }

    app.run();
}

// ============================================================================
// Unit Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn test_filename_timestamp_formatting() {
        let dt = Local.with_ymd_and_hms(2026, 5, 14, 9, 30, 45).unwrap();
        let name = format_filename(DEFAULT_FILENAME_TEMPLATE, &dt).unwrap();
        assert_eq!(name, "Snapix_2026-05-14_09-30-45.png");
    }

    #[test]
    fn test_filename_appends_png_extension_and_rejects_traversal() {
        let dt = Local.with_ymd_and_hms(2026, 5, 14, 9, 30, 45).unwrap();
        assert_eq!(format_filename("shot_%Y", &dt).unwrap(), "shot_2026.png");
        assert!(format_filename("../evil.png", &dt).is_err());
        assert!(format_filename("dir/file.png", &dt).is_err());
        assert!(format_filename("   ", &dt).is_err());
    }

    #[test]
    fn test_collision_suffixing() {
        let dir = std::env::temp_dir().join(format!("snapix_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        let p0 = resolve_non_colliding_path(&dir, "shot.png");
        assert_eq!(p0, dir.join("shot.png"));
        fs::write(&p0, b"a").unwrap();

        let p1 = resolve_non_colliding_path(&dir, "shot.png");
        assert_eq!(p1, dir.join("shot_1.png"));
        fs::write(&p1, b"b").unwrap();

        let p2 = resolve_non_colliding_path(&dir, "shot.png");
        assert_eq!(p2, dir.join("shot_2.png"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_settings_defaults_and_serde() {
        let defaults = Settings::default();
        assert_eq!(defaults.mode, CaptureMode::AreaSelection);
        assert!(defaults.auto_copy);
        assert!(!defaults.autostart);
        assert_eq!(defaults.filename_template, DEFAULT_FILENAME_TEMPLATE);

        let json = serde_json::to_string(&defaults).unwrap();
        let parsed: Settings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, defaults);
    }

    #[test]
    fn test_selection_rect_normalization_and_min_size() {
        let r = SelectionRect::from_points(200.0, 150.0, 100.0, 50.0);
        assert_eq!(r.x, 100);
        assert_eq!(r.y, 50);
        assert_eq!(r.width, 100);
        assert_eq!(r.height, 100);
        assert!(r.is_valid(MIN_SELECTION_PX));

        let tiny = SelectionRect::from_points(10.0, 10.0, 14.0, 14.0);
        assert!(!tiny.is_valid(MIN_SELECTION_PX));
    }

    #[test]
    fn test_png_encoding_signature_and_decode() {
        let rgba = vec![
            255u8, 0, 0, 255, 0, 255, 0, 255, 0, 0, 255, 255, 255, 255, 0, 255,
        ];
        let png = encode_rgba_to_png(2, 2, &rgba).unwrap();
        assert_eq!(&png[..8], &[137, 80, 78, 71, 13, 10, 26, 10]);
        let decoded = image::load_from_memory(&png).unwrap();
        assert_eq!(decoded.width(), 2);
        assert_eq!(decoded.height(), 2);
    }

    #[test]
    fn test_proc_status_rss_parsing() {
        let sample = "Name:\tsnapix\nVmSize:\t  123456 kB\nVmRSS:\t   20480 kB\n";
        let snap = PerformanceSnapshot::parse_proc_status(sample);
        assert_eq!(snap.rss_kib, 20480);
        assert_eq!(snap.vms_kib, 123456);
        assert!((snap.rss_mib() - 20.0).abs() < 0.01);
    }

    fn borrow_panics(f: impl FnOnce()) -> bool {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).is_err()
    }

    // The old `if let` pattern keeps the immutable `Ref` alive while the callback
    // takes a mutable borrow. Copying the coordinates first releases it before the
    // mutable borrow, matching the drag-update callback fix.
    #[test]
    fn test_area_selection_drag_update_no_nested_borrow_panic() {
        let drag_state: DragState = Rc::new(RefCell::new(Some((0.0, 0.0, 0.0, 0.0))));

        let old_drag = Rc::clone(&drag_state);
        assert!(borrow_panics(|| {
            if let Some((sx, sy, _, _)) = *old_drag.borrow() {
                *old_drag.borrow_mut() = Some((sx, sy, sx + 10.0, sy + 10.0));
            }
        }));

        assert!(!borrow_panics(|| {
            let current = *drag_state.borrow();
            if let Some((sx, sy, _, _)) = current {
                *drag_state.borrow_mut() = Some((sx, sy, sx + 10.0, sy + 10.0));
            }
        }));
        assert_eq!(*drag_state.borrow(), Some((0.0, 0.0, 10.0, 10.0)));
    }

    // The copy handlers previously held `state.borrow()` through `ref c` while
    // `set_status` called `borrow_mut()`. Extracting the bytes first releases the
    // immutable borrow before any status update.
    #[test]
    fn test_copy_last_capture_no_nested_borrow_panic() {
        struct Capture {
            bytes: Vec<u8>,
        }
        struct State {
            last_capture: Option<Capture>,
        }

        let state = Rc::new(RefCell::new(State {
            last_capture: Some(Capture {
                bytes: vec![1, 2, 3],
            }),
        }));

        let old_state = Rc::clone(&state);
        assert!(borrow_panics(|| {
            if let Some(ref c) = old_state.borrow().last_capture {
                assert!(!c.bytes.is_empty());
                old_state.borrow_mut().last_capture = None;
            }
        }));

        assert!(!borrow_panics(|| {
            let bytes = state
                .borrow()
                .last_capture
                .as_ref()
                .map(|c| c.bytes.clone());
            if let Some(bytes) = bytes {
                assert_eq!(bytes, vec![1, 2, 3]);
                state.borrow_mut().last_capture = None;
            }
        }));
        assert!(state.borrow().last_capture.is_none());
    }

    // On first activation, `main_window` is `None`. The old `if let ... else`
    // scrutinee borrow remained alive in the `else` branch on edition 2021, while
    // window construction took `borrow_mut()` at the reported panic location.
    #[test]
    fn test_main_window_activation_releases_borrow_before_build() {
        struct State {
            main_window: Option<u32>,
        }

        let state = Rc::new(RefCell::new(State { main_window: None }));
        let old_state = Rc::clone(&state);
        assert!(borrow_panics(|| {
            if let Some(ref win) = old_state.borrow().main_window {
                assert_eq!(*win, 1);
            } else {
                old_state.borrow_mut().main_window = Some(1);
            }
        }));

        let main_window = state.borrow().main_window;
        if let Some(win) = main_window {
            assert_eq!(win, 1);
        } else {
            state.borrow_mut().main_window = Some(1);
        }
        assert_eq!(state.borrow().main_window, Some(1));
    }

    // ------------------------------------------------------------------
    // Selection overlay rendering / frozen-frame crop regressions
    // ------------------------------------------------------------------

    /// Read one pixel from a 24-bit cairo surface as `(r, g, b)`.
    /// cairo stores `0x00RRGGBB` little-endian, i.e. the bytes are B, G, R, pad.
    fn rgb_at(surface: &mut ImageSurface, x: i32, y: i32) -> (u8, u8, u8) {
        let stride = usize::try_from(surface.stride()).unwrap();
        let data = surface.data().expect("surface data");
        let offset = y as usize * stride + x as usize * 4;
        (data[offset + 2], data[offset + 1], data[offset])
    }

    fn solid_frame(width: u32, height: u32, rgba: [u8; 4]) -> DesktopFrame {
        let pixels = rgba.repeat((width * height) as usize);
        DesktopFrame::new(width, height, pixels).unwrap()
    }

    fn frame_with_coordinates(width: u32, height: u32) -> DesktopFrame {
        let mut rgba = Vec::new();
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[x as u8, y as u8, 0, 255]);
            }
        }
        DesktopFrame::new(width, height, rgba).unwrap()
    }

    #[test]
    fn test_desktop_frame_validation() {
        assert!(DesktopFrame::new(0, 10, Vec::new()).is_err());
        assert!(DesktopFrame::new(2, 2, vec![0; 8]).is_err());
        assert!(DesktopFrame::new(2, 2, vec![0; 16]).is_ok());
    }

    #[test]
    fn test_desktop_frame_to_surface_preserves_rgb_channels() {
        let mut rgba = Vec::new();
        rgba.extend_from_slice(&[10, 20, 30, 255]);
        rgba.extend_from_slice(&[200, 150, 100, 255]);
        let frame = DesktopFrame::new(2, 1, rgba).unwrap();
        let mut surface = desktop_frame_to_surface(&frame).unwrap();
        surface.flush();
        assert_eq!(rgb_at(&mut surface, 0, 0), (10, 20, 30));
        assert_eq!(rgb_at(&mut surface, 1, 0), (200, 150, 100));
    }

    // Before a drag starts the canvas must show the untouched desktop: no dim
    // layer and certainly no solid replacement colour.
    #[test]
    fn test_paint_selection_canvas_keeps_desktop_visible_before_drag() {
        let frame = solid_frame(20, 20, [200, 100, 50, 255]);
        let backdrop = desktop_frame_to_surface(&frame).unwrap();
        let mut canvas = ImageSurface::create(cairo::Format::Rgb24, 20, 20).unwrap();
        {
            let cr = cairo::Context::new(&canvas).unwrap();
            paint_selection_canvas(&cr, Some(&backdrop), 20.0, 20.0, None);
        }
        canvas.flush();
        assert_eq!(rgb_at(&mut canvas, 10, 5), (200, 100, 50));
    }

    // While dragging: surroundings are dimmed and the selection stays pixel-clear.
    #[test]
    fn test_paint_selection_canvas_dims_outside_and_clears_selection() {
        let frame = solid_frame(20, 20, [200, 100, 50, 255]);
        let backdrop = desktop_frame_to_surface(&frame).unwrap();
        let mut canvas = ImageSurface::create(cairo::Format::Rgb24, 20, 20).unwrap();
        let selection = SelectionRect {
            x: 5,
            y: 5,
            width: 10,
            height: 10,
        };
        {
            let cr = cairo::Context::new(&canvas).unwrap();
            paint_selection_canvas(&cr, Some(&backdrop), 20.0, 20.0, Some(selection));
        }
        canvas.flush();

        let (r, g, b) = rgb_at(&mut canvas, 10, 10);
        assert_eq!((r, g, b), (200, 100, 50), "selection must stay clear");

        let (r, g, b) = rgb_at(&mut canvas, 1, 1);
        assert!((i32::from(r) - 110).abs() <= 3, "red was {r}");
        assert!((i32::from(g) - 55).abs() <= 3, "green was {g}");
        assert!((i32::from(b) - 28).abs() <= 3, "blue was {b}");
        assert!(r > 0 && g > 0, "the dim layer must not be black");
    }

    #[test]
    fn test_paint_selection_canvas_without_backdrop_stays_dark() {
        let mut canvas = ImageSurface::create(cairo::Format::Rgb24, 600, 60).unwrap();
        {
            let cr = cairo::Context::new(&canvas).unwrap();
            paint_selection_canvas(&cr, None, 600.0, 60.0, None);
        }
        canvas.flush();
        let (r, g, b) = rgb_at(&mut canvas, 2, 55);
        assert!(r <= 40 && g <= 40 && b <= 45, "got {r},{g},{b}");
    }

    #[test]
    fn test_paint_selection_canvas_ignores_empty_canvas() {
        let canvas = ImageSurface::create(cairo::Format::Rgb24, 4, 4).unwrap();
        {
            let cr = cairo::Context::new(&canvas).unwrap();
            paint_selection_canvas(&cr, None, 0.0, 0.0, None);
        }
        canvas.flush();
    }

    #[test]
    fn test_selection_from_drag_normalizes_direction() {
        let forward = selection_from_drag(Some((10.0, 20.0, 40.0, 60.0))).unwrap();
        let backward = selection_from_drag(Some((40.0, 60.0, 10.0, 20.0))).unwrap();
        assert_eq!(forward, backward);
        assert_eq!(forward.x, 10);
        assert_eq!(forward.y, 20);
        assert_eq!(forward.width, 30);
        assert_eq!(forward.height, 40);
        assert!(selection_from_drag(None).is_none());
    }

    #[test]
    fn test_selection_rect_scaling_and_clamping() {
        let rect = SelectionRect {
            x: 10,
            y: 20,
            width: 30,
            height: 40,
        };
        assert_eq!(rect.right(), 40);
        assert_eq!(rect.bottom(), 60);

        let scaled = SelectionRect {
            x: 20,
            y: 40,
            width: 60,
            height: 80,
        };
        assert_eq!(rect.scaled(2.0, 2.0), scaled);

        let clamped = SelectionRect {
            x: 10,
            y: 20,
            width: 10,
            height: 10,
        };
        assert_eq!(rect.clamped_to(20, 30), clamped);
    }

    #[test]
    fn test_capture_region_from_frame_crops_requested_area() {
        let frame = frame_with_coordinates(32, 32);
        let rect = SelectionRect {
            x: 4,
            y: 6,
            width: 10,
            height: 8,
        };
        let result = capture_region_from_frame(&frame, rect, 32.0, 32.0).unwrap();
        assert_eq!(result.width, 10);
        assert_eq!(result.height, 8);
        assert_eq!(result.mode, CaptureMode::AreaSelection);

        let decoded = image::load_from_memory(&result.png_bytes).unwrap();
        assert_eq!(decoded.width(), 10);
        assert_eq!(decoded.height(), 8);
        let pixels = decoded.to_rgba8();
        assert_eq!(pixels.get_pixel(0, 0).0, [4, 6, 0, 255]);
        assert_eq!(pixels.get_pixel(9, 7).0, [13, 13, 0, 255]);
    }

    // The overlay canvas is measured in logical pixels while the frozen frame is
    // physical, so a 2x display must double the crop exactly once.
    #[test]
    fn test_capture_region_from_frame_applies_display_scale() {
        let frame = frame_with_coordinates(32, 32);
        let rect = SelectionRect {
            x: 2,
            y: 3,
            width: 8,
            height: 8,
        };
        let result = capture_region_from_frame(&frame, rect, 16.0, 16.0).unwrap();
        assert_eq!(result.width, 16);
        assert_eq!(result.height, 16);
        let decoded = image::load_from_memory(&result.png_bytes).unwrap();
        let pixels = decoded.to_rgba8();
        assert_eq!(pixels.get_pixel(0, 0).0, [4, 6, 0, 255]);
        assert_eq!(pixels.get_pixel(1, 1).0, [5, 7, 0, 255]);
    }

    #[test]
    fn test_capture_region_from_frame_rejects_invalid_selections() {
        let frame = solid_frame(10, 10, [255, 255, 255, 255]);
        let tiny = SelectionRect {
            x: 1,
            y: 1,
            width: 2,
            height: 2,
        };
        let tiny_result = capture_region_from_frame(&frame, tiny, 10.0, 10.0);
        assert!(tiny_result.is_err());

        let outside = SelectionRect {
            x: 40,
            y: 40,
            width: 10,
            height: 10,
        };
        let clipped = capture_region_from_frame(&frame, outside, 10.0, 10.0);
        assert!(clipped.is_err());

        let valid = SelectionRect {
            x: 1,
            y: 1,
            width: 5,
            height: 5,
        };
        assert!(capture_region_from_frame(&frame, valid, 0.0, 0.0).is_err());
    }

    #[test]
    fn test_capture_region_from_frame_clamps_to_frame_bounds() {
        let frame = solid_frame(20, 20, [200, 0, 0, 255]);
        let rect = SelectionRect {
            x: 10,
            y: 10,
            width: 14,
            height: 14,
        };
        let result = capture_region_from_frame(&frame, rect, 20.0, 20.0).unwrap();
        assert_eq!(result.width, 10);
        assert_eq!(result.height, 10);
    }

    #[test]
    fn test_pick_monitor_index_matches_scaled_monitor() {
        let monitors = [
            MonitorGeom {
                x: 0,
                y: 0,
                width: 2880,
                height: 1800,
                primary: true,
            },
            MonitorGeom {
                x: 2880,
                y: 0,
                width: 1920,
                height: 1080,
                primary: false,
            },
        ];
        // GDK reports logical geometry: the second monitor starts at x=1440 on a
        // 2x display, while xcap reports its physical origin of 2880.
        let second = MonitorGeom {
            x: 1440,
            y: 0,
            width: 960,
            height: 540,
            primary: false,
        };
        assert_eq!(pick_monitor_index(&monitors, Some(second)), Some(1));

        let first = MonitorGeom {
            x: 0,
            y: 0,
            width: 1440,
            height: 900,
            primary: false,
        };
        assert_eq!(pick_monitor_index(&monitors, Some(first)), Some(0));
        assert_eq!(pick_monitor_index(&monitors, None), Some(0));
        assert!(pick_monitor_index(&[], None).is_none());
    }

    #[test]
    fn test_pick_monitor_index_falls_back_to_primary() {
        let monitors = [
            MonitorGeom {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                primary: false,
            },
            MonitorGeom {
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                primary: true,
            },
        ];
        let unrelated = MonitorGeom {
            x: 5000,
            y: 5000,
            width: 800,
            height: 600,
            primary: false,
        };
        assert_eq!(pick_monitor_index(&monitors, Some(unrelated)), Some(1));
    }

    // ------------------------------------------------------------------
    // Application icon regressions
    // ------------------------------------------------------------------

    #[test]
    fn test_embedded_app_icon_is_valid_png() {
        let decoded = image::load_from_memory(APP_ICON_PNG).expect("embedded icon");
        assert_eq!(decoded.width(), 256);
        assert_eq!(decoded.height(), 256);
    }

    #[test]
    fn test_icon_theme_assets_exist_for_standard_sizes() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("assets/icons/hicolor");
        for size in [16u32, 24, 32, 48, 64, 128, 256, 512] {
            let dir = format!("{size}x{size}");
            let path = root.join(dir).join("apps").join(icon_file_name());
            assert!(path.is_file(), "missing icon asset: {}", path.display());
            let bytes = fs::read(&path).unwrap();
            let decoded = image::load_from_memory(&bytes).unwrap();
            assert_eq!(decoded.width(), size);
            assert_eq!(decoded.height(), size);
        }
    }

    fn icon_file_name() -> String {
        format!("{APP_ICON_NAME}.png")
    }

    #[test]
    fn test_desktop_entry_matches_application_id() {
        // Launcher shipped inside the release archive.
        const DESKTOP_ENTRY_FILE: &str = "com.justmearlandolol.snapix.desktop";
        assert_eq!(DESKTOP_ENTRY_FILE, format!("{APP_ID}.desktop"));
        let entry = include_str!("../packaging/com.justmearlandolol.snapix.desktop");
        for key in ["Type=Application", "Exec=snapix", "Terminal=false"] {
            assert!(entry.contains(key), "missing {key}");
        }
        let icon = format!("Icon={APP_ICON_NAME}");
        assert!(entry.contains(&icon), "Icon= must match icon name");
        let wm_class = format!("StartupWMClass={APP_ID}");
        assert!(entry.contains(&wm_class), "StartupWMClass must match");
    }

    #[test]
    fn test_global_active_shortcut_status_formatting() {
        let status = ShortcutStatus::GlobalActive {
            backend: "X11".to_string(),
            detail: "Global XGrabKey active".to_string(),
        };
        assert_eq!(status.summary(), "Ctrl+S — Global active (X11)");
        assert_eq!(status.detail(), "Global XGrabKey active");
    }

    #[test]
    fn test_grab_modifier_variants_cover_lock_keys() {
        let mods = grab_modifier_variants();
        assert_eq!(mods.len(), 4);
        assert!(mods.contains(&GRAB_MOD_BASE));
        assert!(mods.contains(&(GRAB_MOD_BASE | GRAB_MOD_CAPS)));
        assert!(mods.contains(&(GRAB_MOD_BASE | GRAB_MOD_NUM)));
        assert!(mods.contains(&(GRAB_MOD_BASE | GRAB_MOD_CAPS | GRAB_MOD_NUM)));
    }

    #[test]
    fn test_parse_capture_flag() {
        assert!(!parse_capture_flag(&["snapix"]));
        assert!(!parse_capture_flag(&["snapix", "--other"]));
        assert!(parse_capture_flag(&["snapix", "--capture"]));
        assert!(parse_capture_flag(&["snapix", "--foo", "--capture"]));
    }
}
