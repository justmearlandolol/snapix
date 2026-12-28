//! Snapix — Lightweight Linux screenshot utility inspired by Mysnap.
//!
//! All Rust application logic lives in this single file (`src/main.rs`):
//! - Application startup, single-instance guard, and background-first lifecycle
//! - Native GTK4 main window, preview window, settings window, and area-selection overlay
//! - Exactly two capture modes: `AreaSelection` and `FullScreen`
//! - Session detection (X11 / Wayland) and honest global shortcut (`Ctrl+S`) status reporting
//! - PNG encoding, atomic file saving with collision suffixing, and `image/png` clipboard copy
//! - Persistent XDG settings and optional user-controlled XDG autostart
//! - On-demand process memory (RSS) reporting from `/proc/self/status`
//! - Unit tests for core logic

use std::cell::RefCell;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;

use chrono::Local;
use gdk4::glib;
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
const DEFAULT_FILENAME_TEMPLATE: &str = "Snapix_%Y-%m-%d_%H-%M-%S.png";
const MIN_SELECTION_PX: i32 = 8;
const MAX_CAPTURE_PIXELS: u64 = 100_000_000; // Safety guard against unbounded allocation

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
    /// Local accelerator is active while a Snapix window is focused.
    WindowFocusedOnly { reason: String },
    /// Registration failed due to a conflict or unsupported environment.
    Unavailable { reason: String },
}

impl ShortcutStatus {
    fn summary(&self) -> String {
        match self {
            ShortcutStatus::WindowFocusedOnly { .. } => {
                "Ctrl+S — Window-focused only (configure Cinnamon shortcut for global)".to_string()
            }
            ShortcutStatus::Unavailable { .. } => "Ctrl+S — Unavailable".to_string(),
        }
    }

    fn detail(&self) -> &str {
        match self {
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
             Icon=snapix\n\
             Terminal=false\n\
             Categories=Utility;Graphics;\n\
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
            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                let _ = tx.send(capture_full_screen());
            });
            let state_cl = Rc::clone(state);
            let app_cl = app.clone();
            glib::timeout_add_local(std::time::Duration::from_millis(30), move || {
                match rx.try_recv() {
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
                }
            });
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
// Area Selection Overlay Window
// ============================================================================

type DragCoordinates = (f64, f64, f64, f64);
type DragState = Rc<RefCell<Option<DragCoordinates>>>;

fn show_area_selection_overlay(app: &Application, state: &Rc<RefCell<AppState>>) {
    let overlay = Window::builder()
        .application(app)
        .title("Snapix Area Selection")
        .decorated(false)
        .modal(true)
        .build();
    overlay.fullscreen();

    let drawing_area = DrawingArea::new();
    drawing_area.set_hexpand(true);
    drawing_area.set_vexpand(true);

    let drag_state: DragState = Rc::new(RefCell::new(None));

    {
        let drag_state = Rc::clone(&drag_state);
        drawing_area.set_draw_func(move |_area, cr, width, height| {
            // Subtle dim layer
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.35);
            cr.rectangle(0.0, 0.0, width as f64, height as f64);
            let _ = cr.fill();

            let current = *drag_state.borrow();
            if let Some((sx, sy, cx, cy)) = current {
                let rect = SelectionRect::from_points(sx, sy, cx, cy);
                // Clear inside selection
                cr.set_operator(gtk4::cairo::Operator::Clear);
                cr.rectangle(
                    rect.x as f64,
                    rect.y as f64,
                    rect.width as f64,
                    rect.height as f64,
                );
                let _ = cr.fill();
                cr.set_operator(gtk4::cairo::Operator::Over);

                // Outline
                cr.set_source_rgba(0.95, 0.72, 0.12, 1.0);
                cr.set_line_width(2.0);
                cr.rectangle(
                    rect.x as f64,
                    rect.y as f64,
                    rect.width as f64,
                    rect.height as f64,
                );
                let _ = cr.stroke();
            }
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
            // Copy the current start point out of the immutable borrow first so the
            // mutable borrow below does not overlap it. Holding `*drag_state.borrow()`
            // across the `if let` kept the immutable Ref alive and made the following
            // `borrow_mut()` panic with "RefCell already borrowed".
            let current = *drag_state.borrow();
            if let Some((sx, sy, _, _)) = current {
                *drag_state.borrow_mut() = Some((sx, sy, sx + ox, sy + oy));
                da.queue_draw();
            }
        });
    }
    {
        let drag_state = Rc::clone(&drag_state);
        let overlay_cl = overlay.clone();
        let app_cl = app.clone();
        let state_cl = Rc::clone(state);
        drag.connect_drag_end(move |_g, ox, oy| {
            let coords = drag_state.borrow_mut().take();
            overlay_cl.close();
            if let Some((sx, sy, _, _)) = coords {
                let rect = SelectionRect::from_points(sx, sy, sx + ox, sy + oy);
                if !rect.is_valid(MIN_SELECTION_PX) {
                    set_status(&state_cl, "Selection cancelled (too small).");
                    return;
                }
                let app_inner = app_cl.clone();
                let state_inner = Rc::clone(&state_cl);
                // Small delay so the overlay is completely hidden before capture.
                glib::timeout_add_local_once(std::time::Duration::from_millis(120), move || {
                    match capture_region(rect) {
                        Ok(result) => on_capture_complete(&app_inner, &state_inner, result),
                        Err(err) => set_status(&state_inner, format!("Area capture error: {err}")),
                    }
                });
            }
        });
    }
    drawing_area.add_controller(drag);

    let key_ctrl = EventControllerKey::new();
    {
        let overlay_cl = overlay.clone();
        let state_cl = Rc::clone(state);
        key_ctrl.connect_key_pressed(move |_ctrl, key, _code, _mods| {
            if key == gdk4::Key::Escape {
                overlay_cl.close();
                set_status(&state_cl, "Area selection cancelled.");
                glib::Propagation::Stop
            } else {
                glib::Propagation::Proceed
            }
        });
    }
    overlay.add_controller(key_ctrl);

    overlay.set_child(Some(&drawing_area));
    overlay.present();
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

    let vbox = GtkBox::new(Orientation::Vertical, 12);
    vbox.set_margin_top(16);
    vbox.set_margin_bottom(16);
    vbox.set_margin_start(16);
    vbox.set_margin_end(16);

    // Branding row
    let brand_row = GtkBox::new(Orientation::Horizontal, 10);
    brand_row.set_halign(Align::Center);
    let icon_path = Path::new("assets/snapix-icon.png");
    let icon = if icon_path.exists() {
        let img = Image::from_file(icon_path);
        img.set_pixel_size(40);
        img
    } else {
        let img = Image::from_icon_name("snapix");
        img.set_pixel_size(40);
        img
    };
    brand_row.append(&icon);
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

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let capture_on_launch = args.iter().any(|a| a == "--capture");

    let app = Application::builder().application_id(APP_ID).build();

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

    app.connect_activate(move |app| {
        // Clone the window handle and release the immutable borrow before building
        // or presenting UI. In edition 2021, an `if let` scrutinee borrow can remain
        // alive through the `else` branch, whose window setup takes `borrow_mut()`.
        let main_window = state.borrow().main_window.clone();
        if let Some(win) = main_window {
            win.present();
        } else {
            build_main_window(app, &state);
        }
        if capture_on_launch {
            trigger_capture(app, &state);
        }
    });

    app.run_with_args(&[] as &[&str]);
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
}
