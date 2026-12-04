//! The three helper windows, each run as its own small process (`--ui <mode>`) so the
//! service never blocks on a UI event loop:
//!   approval  the approval card; prints the choice and exits
//!   overlay   the status pill with Stop; reads states on stdin, prints `stop`
//!   preview   the live preview; reads frames on stdin

use std::io::{BufRead, Write};
use std::sync::mpsc::{channel, Receiver};
use std::time::{Duration, Instant};

use eframe::egui::{self, pos2, vec2, Color32, RichText, Rounding, Stroke, ViewportCommand};
use serde_json::Value;
use turbo_core::texts;

use super::theme::{system_dark, Palette};

/// Whether this process's windows are transparent (set by `ui::run`, which falls back to an
/// opaque window where OpenGL has no transparent configuration).
static TRANSPARENT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(true);

pub fn set_transparent(t: bool) {
    TRANSPARENT.store(t, std::sync::atomic::Ordering::SeqCst);
}

fn transparent() -> bool {
    TRANSPARENT.load(std::sync::atomic::Ordering::SeqCst)
}

/// What shows behind the rounded panel: nothing, or the panel colour on an opaque window.
fn background(p: &Palette) -> [f32; 4] {
    if transparent() {
        [0.0; 4]
    } else {
        p.surface.to_normalized_gamma_f32()
    }
}

/// The next line from stdin, if one is waiting. One reader per process, shared by every
/// attempt (the opaque-window fallback keeps the lines that already arrived).
fn next_line() -> Option<String> {
    LINES.get_or_init(|| std::sync::Mutex::new(spawn_stdin_reader())).lock().unwrap().try_recv().ok()
}

static LINES: std::sync::OnceLock<std::sync::Mutex<Receiver<String>>> = std::sync::OnceLock::new();

/// Start reading stdin now, before any window exists: the helper must never wait on a
/// window that has not drawn yet (hidden windows may never draw).
pub fn start_reading_stdin() {
    LINES.get_or_init(|| std::sync::Mutex::new(spawn_stdin_reader()));
}

fn spawn_stdin_reader() -> Receiver<String> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        for line in std::io::stdin().lock().lines() {
            match line {
                Ok(l) => {
                    if tx.send(l).is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send("{\"state\":\"quit\"}".into());
    });
    rx
}

/// Wayland lets no client place its windows or keep them above others, and hides the
/// keyboard from other clients (no Esc to stop).
fn wayland_session() -> bool {
    cfg!(target_os = "linux") && std::env::var("WAYLAND_DISPLAY").is_ok_and(|v| !v.is_empty())
}

/// An X11 display is reachable and winit's X11 keyboard library is installed.
#[cfg(target_os = "linux")]
fn x11_windows_available() -> bool {
    let lib_loads = ["libxkbcommon-x11.so.0", "libxkbcommon-x11.so"].iter().any(|name| {
        let c = std::ffi::CString::new(*name).unwrap();
        let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_LAZY) };
        !h.is_null() && unsafe { libc::dlclose(h) } == 0
    });
    lib_loads && x11rb::rust_connection::RustConnection::connect(None).is_ok()
}

/// egui's bundled fonts have no CJK glyphs, so app names in Chinese would show as boxes.
/// Pull in a system face when one is available (DengXian, then SimHei).
fn install_fonts(ctx: &egui::Context) {
    let candidates = [
        "C:\\Windows\\Fonts\\Deng.ttf",
        "C:\\Windows\\Fonts\\simhei.ttf",
        "C:\\Windows\\Fonts\\msyh.ttc",
    ];
    for path in candidates {
        let Ok(bytes) = std::fs::read(path) else { continue };
        let mut fonts = egui::FontDefinitions::default();
        fonts.font_data.insert("cjk".to_owned(), egui::FontData::from_owned(bytes).into());
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            fonts.families.entry(family).or_default().push("cjk".to_owned());
        }
        ctx.set_fonts(fonts);
        return;
    }
}

static DRAWN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn first_frame() {
    if !DRAWN.swap(true, std::sync::atomic::Ordering::SeqCst) {
        // Tell the helper the window is really up; it restarts one that never draws.
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "drawn");
        let _ = out.flush();
    }
}

/// Whether the window has drawn its first frame (the watchdog in `ui::run` waits for it).
pub fn drawn() -> bool {
    DRAWN.load(std::sync::atomic::Ordering::SeqCst)
}

fn base_options(size: [f32; 2], title: &str, active: bool) -> eframe::NativeOptions {
    // In a Wayland session with X11 compatibility, run as an X11 window: it may then sit at
    // the screen edge and stay on top, as everywhere else.
    #[cfg(target_os = "linux")]
    let event_loop_builder: Option<eframe::EventLoopBuilderHook> = (wayland_session() && x11_windows_available()).then(|| {
        Box::new(|b: &mut eframe::EventLoopBuilder<eframe::UserEvent>| {
            use winit::platform::x11::EventLoopBuilderExtX11;
            b.with_x11();
        }) as eframe::EventLoopBuilderHook
    });
    #[cfg(not(target_os = "linux"))]
    let event_loop_builder = None;
    eframe::NativeOptions {
        renderer: eframe::Renderer::Glow,
        event_loop_builder,
        viewport: egui::ViewportBuilder::default()
            .with_title(title)
            .with_inner_size(size)
            .with_decorations(false)
            .with_transparent(transparent())
            .with_always_on_top()
            .with_resizable(false)
            .with_taskbar(false)
            // X11 desktops list normal windows in their docks; these are helper panels.
            .with_window_type(egui::X11WindowType::Utility)
            .with_active(active),
        ..Default::default()
    }
}

/// Keep a helper window out of screenshots and recordings where the OS allows it.
#[allow(unused_variables)]
fn exclude_from_capture(frame: &eframe::Frame) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
        if let Ok(h) = frame.window_handle() {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                let hwnd = HWND(w.hwnd.get() as *mut _);
                unsafe {
                    let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                    // Opaque windows (Direct3D): let Windows 11 round the corners.
                    use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND};
                    let round = DWMWCP_ROUND;
                    let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &round as *const _ as *const _, std::mem::size_of_val(&round) as u32);
                }
            }
        }
    }
}

/// Keep a helper window in a place derived from the monitor it is on. Re-placing when
/// the monitor size changes matters on a rotating display: the window keeps its old
/// coordinates otherwise and ends up hanging off the new, narrower screen edge.
fn place(ctx: &egui::Context, placed: &mut Option<egui::Vec2>, f: impl Fn(egui::Vec2) -> egui::Pos2) {
    if let Some(m) = ctx.input(|i| i.viewport().monitor_size) {
        if m.x > 0.0 && *placed != Some(m) {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(f(m)));
            *placed = Some(m);
        }
    }
}

/// Glue the status capsule to the top centre of the monitor it currently sits on.
///
/// egui's viewport info is a snapshot that only refreshes with window events, and the old
/// one-shot placement froze the window at the coordinates of whatever orientation was
/// current when it first appeared. On a pivoted display (portrait) that leaves the capsule
/// at the right edge, half off-screen. Ask Windows for the live monitor geometry and the
/// live window rect every frame instead: rotation, resolution changes and monitor hot-plug
/// all collapse into "the desired rect differs from the actual one", which is one cheap
/// comparison and no window message to miss.
#[cfg(windows)]
fn pin_to_monitor(ctx: &egui::Context, frame: &eframe::Frame) {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST};
    use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, SetWindowPos, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER};
    let Some(hwnd) = window_hwnd(frame) else { return };
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() {
            return;
        }
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return;
        }
        let width = rect.right - rect.left;
        // rcWork leaves out a taskbar docked to a side; centre on the usable desktop.
        let work = info.rcWork;
        let x = work.left + ((work.right - work.left - width) / 2).max(0);
        let y = work.top + (OVERLAY_Y * ctx.pixels_per_point()).round() as i32;
        if (rect.left, rect.top) != (x, y) {
            let _ = SetWindowPos(hwnd, None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
    }
}

// ------------------------------------------------------------------ approval

struct Approval {
    req: Value,
    palette: Palette,
    shown: Instant,
    /// The monitor size this window was last placed for.
    placed: Option<egui::Vec2>,
    focus_set: bool,
    done: bool,
    size: [f32; 2],
    excluded: bool,
}

const ARM_DELAY: Duration = Duration::from_millis(750);

impl Approval {
    fn finish(&mut self, ctx: &egui::Context, choice: &str) {
        if self.done {
            return;
        }
        self.done = true;
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{choice}");
        let _ = out.flush();
        ctx.send_viewport_cmd(ViewportCommand::Close);
    }

    fn s(&self, key: &str) -> String {
        self.req.get(key).and_then(Value::as_str).unwrap_or("").to_string()
    }
}

impl eframe::App for Approval {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        background(&self.palette)
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        first_frame();
        if !self.excluded {
            exclude_from_capture(frame);
            self.excluded = true;
        }
        let size = self.size;
        place(ctx, &mut self.placed, |m| pos2(((m.x - size[0]) / 2.0).max(0.0), ((m.y - size[1]) / 2.5).max(0.0)));
        let timeout = self.req.get("timeoutSecs").and_then(Value::as_u64).unwrap_or(120);
        if self.shown.elapsed() > Duration::from_secs(timeout) || ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.finish(ctx, "deny");
            return;
        }
        let armed = self.shown.elapsed() >= ARM_DELAY;
        if !armed {
            ctx.request_repaint_after(ARM_DELAY.saturating_sub(self.shown.elapsed()));
        } else {
            ctx.request_repaint_after(Duration::from_millis(500));
        }
        let p = self.palette.clone();
        let agent = self.s("agent");
        let app = self.s("appName");
        let mut choice: Option<&str> = None;
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(p.surface).stroke(Stroke::new(1.0_f32, p.border)).rounding(Rounding::same(18.0)).inner_margin(20.0))
            .show(ctx, |ui| {
                ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                ui.horizontal(|ui| {
                    let (rect, _) = ui.allocate_exact_size(vec2(40.0, 40.0), egui::Sense::hover());
                    ui.painter().rect_filled(rect, 10.0, p.primary_fill);
                    let initial = app.chars().next().map(|c| c.to_uppercase().to_string()).unwrap_or_default();
                    ui.painter().text(rect.center(), egui::Align2::CENTER_CENTER, initial, egui::FontId::proportional(20.0), p.primary_text);
                    ui.vertical(|ui| {
                        ui.label(RichText::new(texts::approval_title(&agent, &app)).size(15.0).strong().color(p.text));
                        ui.label(RichText::new(texts::APPROVAL_SUBTITLE).size(12.0).color(p.text_secondary));
                    });
                });
                ui.add_space(10.0);
                ui.label(RichText::new(texts::approval_intro(&agent)).size(13.0).strong().color(p.text));
                for b in texts::approval_bullets(&app) {
                    ui.label(RichText::new(format!("•  {b}")).size(13.0).color(p.text_secondary));
                }
                ui.add_space(4.0);
                ui.label(RichText::new(format!("⚠  {}", texts::approval_sensitive(&agent, &app))).size(12.0).color(p.warning));
                ui.add_space(4.0);
                ui.label(RichText::new(format!("{}  ·  {}", texts::APPROVAL_STOP_HINT, self.s("appId"))).size(11.0).color(p.text_tertiary));
                ui.add_space(10.0);
                let w = ui.available_width();
                let primary = egui::Button::new(RichText::new(texts::BUTTON_SESSION).size(13.0).color(p.primary_text))
                    .fill(p.primary_fill)
                    .rounding(10.0);
                if ui.add_enabled_ui(armed, |ui| ui.add_sized([w, 34.0], primary)).inner.clicked() {
                    choice = Some("session");
                }
                let once = egui::Button::new(RichText::new(texts::BUTTON_ONCE).size(13.0).color(p.button_text))
                    .fill(p.button_fill)
                    .stroke(Stroke::new(1.0_f32, p.button_border))
                    .rounding(10.0)
                    .min_size(vec2(w, 34.0));
                if ui.add_enabled(armed, once).clicked() {
                    choice = Some("once");
                }
                let deny = ui.add_sized(
                    [w, 30.0],
                    egui::Button::new(RichText::new(texts::BUTTON_DENY).size(13.0).color(p.text_button)).fill(Color32::TRANSPARENT),
                );
                if !self.focus_set {
                    deny.request_focus();
                    self.focus_set = true;
                }
                if deny.clicked() {
                    choice = Some("deny");
                }
            });
        if let Some(c) = choice {
            self.finish(ctx, c);
        }
    }
}

pub fn run_approval(json: &str) -> eframe::Result<()> {
    let req: Value = serde_json::from_str(json).unwrap_or(Value::Null);
    let size = [380.0, 400.0];
    let title = texts::approval_title(req.get("agent").and_then(Value::as_str).unwrap_or(""), req.get("appName").and_then(Value::as_str).unwrap_or(""));
    eframe::run_native(
        &title,
        base_options(size, &title, true),
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(Approval {
                req,
                palette: Palette::current(),
                shown: Instant::now(),
                placed: None,
                focus_set: false,
                done: false,
                size,
                excluded: false,
            }))
        }),
    )
}

// ------------------------------------------------------------------ overlay

struct Overlay {
    text: String,
    stopped: bool,
    visible: bool,
    /// The monitor size this window was last placed for (non-Windows path; Windows
    /// re-pins against the live monitor rect every frame).
    #[cfg_attr(windows, allow(dead_code))]
    placed: Option<egui::Vec2>,
    palette: Palette,
    /// The soft halo around the capsule, built from an SDF mask (white RGB, alpha = falloff)
    /// so it is tinted per frame without re-uploading anything.
    glow_core: egui::TextureHandle,
    glow_bloom: egui::TextureHandle,
    /// The frosted backdrop under the capsule: the screen behind it, blurred by hand.
    glass: Option<egui::TextureHandle>,
    glass_seen: Vec<Color32>,
    /// Follow the system appearance, re-checked while the window lives.
    dark: bool,
    theme_checked: Instant,
    started: Instant,
    pulse_at: Option<Instant>,
    /// The frosted backdrop is re-grabbed a few times a second, not every frame: it costs a
    /// screen read-back and a blur, and the screen behind a status capsule rarely moves.
    glass_at: Instant,
    excluded: bool,
    /// CUT_UI_CAPTURE_AFTER has already been applied.
    capture_opened: bool,
}

/// The visible capsule.
const PILL_W: f32 = 320.0;
const PILL_H: f32 = 34.0;
/// Room around the capsule for the breathing halo.
const GLOW: f32 = 38.0;
const OVERLAY_SIZE: [f32; 2] = [PILL_W + 2.0 * GLOW, PILL_H + 2.0 * GLOW];
const OVERLAY_Y: f32 = -12.0;

impl eframe::App for Overlay {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        background(&self.palette)
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        first_frame();
        if !self.excluded {
            overlay_window(frame);
            self.excluded = true;
        }
        #[cfg(windows)]
        if !self.capture_opened {
            let due = std::env::var("CUT_UI_CAPTURE_AFTER")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .is_some_and(|ms| self.started.elapsed() >= Duration::from_millis(ms));
            if due {
                open_capture(frame);
                self.capture_opened = true;
            }
        }
        while let Some(line) = next_line() {
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            match v.get("state").and_then(Value::as_str) {
                Some("active") => {
                    self.text = texts::overlay_using(v["agent"].as_str().unwrap_or(""), v["app"].as_str().unwrap_or(""));
                    self.stopped = false;
                    self.pulse_at = Some(Instant::now());
                    if !self.visible {
                        self.visible = true;
                        ctx.send_viewport_cmd(ViewportCommand::Visible(true));
                    }
                }
                Some("stopped") => {
                    self.text = texts::OVERLAY_STOPPED.into();
                    self.stopped = true;
                }
                Some("hidden") => {
                    self.visible = false;
                    ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                }
                Some("quit") => ctx.send_viewport_cmd(ViewportCommand::Close),
                _ => {}
            }
        }
        // On Windows ask for the live monitor rect rather than egui's cached one: a rotating
        // display is exactly where the cache goes stale.
        #[cfg(windows)]
        pin_to_monitor(ctx, frame);
        #[cfg(not(windows))]
        place(ctx, &mut self.placed, |m| pos2(((m.x - OVERLAY_SIZE[0]) / 2.0).max(0.0), OVERLAY_Y));
        if self.visible {
            // 30 fps only while a pulse plays out; the idle breath reads fine at 20.
            let pulsing = self.pulse_at.is_some_and(|p| p.elapsed() < Duration::from_millis(1200));
            ctx.request_repaint_after(Duration::from_millis(if pulsing { 33 } else { 50 }));
        }
        if self.theme_checked.elapsed() > Duration::from_secs(2) {
            self.theme_checked = Instant::now();
            self.dark = system_dark();
        }
        #[cfg(windows)]
        if self.visible && !glass_off() && !glass_frozen(self.started) && self.glass_at.elapsed() >= Duration::from_millis(160) {
            self.glass_at = Instant::now();
            self.refresh_glass(ctx, frame);
        }
        let t = self.started.elapsed().as_secs_f32();
        let pulse = if self.stopped {
            0.0
        } else {
            self.pulse_at.map(|p| (-p.elapsed().as_secs_f32() / 0.65).exp()).unwrap_or(0.0)
        };
        let p = self.palette.clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let window = ui.max_rect();
                let pill = egui::Rect::from_center_size(window.center(), vec2(PILL_W, PILL_H));
                let (core_tint, bloom_tint, rim_light) = glow_palette(t, pulse, self.stopped, self.dark);
                let full = egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0));
                // A soft capsule shadow seats the pane on a light page; on a dark desktop it
                // would read as a dirty smudge, so it only appears in the light appearance.
                if !self.dark {
                    let sh = window.translate(vec2(0.0, 1.5));
                    ui.painter().image(self.glow_bloom.id(), sh, full, Color32::from_black_alpha(16));
                }
                ui.painter().image(self.glow_bloom.id(), window, full, bloom_tint);
                ui.painter().image(self.glow_core.id(), window, full, core_tint);
                let rounding = Rounding::same(PILL_H * 0.5);
                let glass = if glass_off() { None } else { self.glass.as_ref() };
                let flat = std::env::var_os("CUT_GLASS_FLAT").is_some();
                if let Some(tex) = glass {
                    if flat {
                        ui.painter().image(tex.id(), pill, egui::Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                    } else {
                        ui.painter().add(egui::Shape::mesh(glass_mesh(pill, tex.id())));
                    }
                }
                let plain = std::env::var_os("CUT_GLASS_PLAIN").is_some();
                if !flat && !plain {
                    // No backdrop to frost (capture unavailable or glass off): the translucent
                    // tint alone still lets what is underneath show through.
                    ui.painter().rect_filled(pill, rounding, glass_tint(self.dark));
                    // A dark hairline keeps a white pane visible on a white page; the bright
                    // rim on top gives it the curved-glass highlight.
                    // 10 was invisible against a white page, which made the Stop button look
                    // like it floated outside the capsule; 24 keeps it a hairline and makes
                    // the capsule's real extent readable on white.
                    ui.painter().rect_stroke(pill, rounding, Stroke::new(1.0_f32, Color32::from_black_alpha(24)));
                    ui.painter().add(egui::Shape::mesh(glass_sheen(pill)));
                    ui.painter().add(egui::Shape::mesh(glass_rim(pill, rim_light)));
                }
                let _ = p.border;
                let c = pos2(pill.left() + 19.0, pill.center().y);
                if self.stopped {
                    ui.painter().circle_filled(c, 4.0, p.dot_stopped);
                } else {
                    let cyc = (self.started.elapsed().as_secs_f32() % 1.6) / 1.6;
                    let halo = p.dot.gamma_multiply(0.55 * (1.0 - cyc));
                    ui.painter().circle_filled(c, 4.0 + 6.4 * cyc, halo);
                    ui.painter().circle_filled(c, 4.0, p.dot);
                }
                let label_rect = egui::Rect::from_min_max(
                    pos2(pill.left() + 36.0, pill.center().y - 11.0),
                    pos2(pill.right() - 102.0, pill.center().y + 11.0),
                );
                ui.put(label_rect, egui::Label::new(RichText::new(&self.text).size(12.0).color(p.text)).truncate());
                let stop_rect = egui::Rect::from_min_size(
                    pos2(pill.right() - 6.0 - 88.0, pill.center().y - 11.0),
                    vec2(88.0, 22.0),
                );
                // The clickable Stop is exactly the drawn button: one rect, so a layout
                // change can never leave the hit area behind the visual one.
                #[cfg(windows)]
                {
                    let s = ctx.pixels_per_point();
                    hit_test::set_hit([
                        (stop_rect.left() * s).round() as i32,
                        (stop_rect.top() * s).round() as i32,
                        (stop_rect.right() * s).round() as i32,
                        (stop_rect.bottom() * s).round() as i32,
                    ]);
                }
                let label = if wayland_session() { "■ Stop" } else { "■ Stop  esc" };
                let stop = egui::Button::new(RichText::new(label).size(11.0).color(p.stop_text))
                    .fill(p.stop_fill)
                    .stroke(Stroke::new(1.0_f32, p.stop_border))
                    .rounding(11.0);
                if ui.put(stop_rect, stop).clicked() && !self.stopped {
                    let mut out = std::io::stdout().lock();
                    let _ = writeln!(out, "stop");
                    let _ = out.flush();
                }
            });
    }
}

pub fn run_overlay() -> eframe::Result<()> {
    eframe::run_native(
        "Computer Use Turbo status",
        {
            let mut o = base_options(OVERLAY_SIZE, "Computer Use Turbo status", false);
            o.viewport = o.viewport.with_window_type(egui::X11WindowType::Notification);
            o
        },
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(Overlay {
                text: String::new(),
                stopped: false,
                visible: true,
                placed: None,
                // The pane is white glass in both appearances, so its content keeps the
                // light treatment (dark text); only the halo follows the system theme.
                palette: Palette::for_mode(false),
                glow_core: glow_texture(&cc.egui_ctx, "cut-overlay-glow-core", 6.0),
                glow_bloom: glow_texture(&cc.egui_ctx, "cut-overlay-glow-bloom", 12.0),
                glass: None,
                glass_seen: Vec::new(),
                dark: system_dark(),
                theme_checked: Instant::now(),
                started: Instant::now(),
                pulse_at: None,
                glass_at: Instant::now() - Duration::from_secs(1),
                excluded: false,
                capture_opened: std::env::var_os("CUT_UI_CAPTURE").is_some(),
            }))
        }),
    )
}

/// CUT_GLASS_OFF=1: skip the screen capture (screenshots and machines where capture is
/// unavailable) and draw the pane as a plain translucent fill.
fn glass_off() -> bool {
    std::env::var_os("CUT_GLASS_OFF").is_some()
}

/// CUT_GLASS_FREEZE=<ms>: stop refreshing the backdrop after that many milliseconds.
/// Lets a screenshot show the real frosted content while the window itself is capturable.
fn glass_frozen(started: Instant) -> bool {
    std::env::var("CUT_GLASS_FREEZE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|ms| started.elapsed() >= Duration::from_millis(ms))
}

/// The glass tint: a bright pane in light mode, a smoked pane in dark mode.
fn glass_tint(dark: bool) -> Color32 {
    // Clear white glass in both appearances: the halo carries the theme, the pane stays a
    // light frosted white so the content underneath is never hidden behind a dark slab.
    let _ = dark;
    // The blurred backdrop carries the colour; this veil is what makes it read as white
    // glass rather than a hole in the page.
    Color32::from_rgba_unmultiplied(255, 255, 255, 16)
}

/// A capsule-shaped textured mesh, so the frosted backdrop is clipped to the rounded ends
/// instead of a rectangle, with a one-pixel feathered rim.
fn glass_mesh(pill: egui::Rect, tex: egui::TextureId) -> egui::Mesh {
    let center = pill.center();
    let r = pill.height() * 0.5;
    let uv = |p: egui::Pos2| pos2((p.x - pill.left()) / pill.width(), (p.y - pill.top()) / pill.height());
    let mut mesh = egui::Mesh::with_texture(tex);
    mesh.vertices.push(egui::epaint::Vertex { pos: center, uv: uv(center), color: Color32::WHITE });
    // Concentric rings: the outermost one samples the backdrop slightly zoomed, which
    // bends the background near the rim the way a thick glass edge does.
    let rings: [(f32, f32); 3] = [(0.56, 1.0), (0.82, 1.0), (1.0, 0.94)];
    let steps = 20;
    let per = 4 * (steps + 1);
    let mut starts = Vec::with_capacity(rings.len());
    for (scale, zoom) in rings {
        starts.push(mesh.vertices.len() as u32);
        for p in stadium_points(pill, r, steps) {
            let pos = center + (p - center) * scale;
            let sample = center + (p - center) * scale * zoom;
            mesh.vertices.push(egui::epaint::Vertex { pos, uv: uv(sample), color: Color32::WHITE });
        }
    }
    // Center fan to the first ring.
    for i in 0..per {
        let a = 1 + i as u32;
        let b = 1 + ((i + 1) % per) as u32;
        mesh.add_triangle(0, a, b);
    }
    // Bridging rings.
    for w in 0..starts.len() - 1 {
        let (o, n) = (starts[w], starts[w + 1]);
        for i in 0..per {
            let j = (i + 1) % per;
            let (a, b) = (o + i as u32, o + j as u32);
            let (c, d) = (n + i as u32, n + j as u32);
            mesh.add_triangle(a, b, c);
            mesh.add_triangle(b, d, c);
        }
    }
    // Feathered rim: fades the last pixel instead of a hard cut.
    let feather = mesh.vertices.len() as u32;
    for p in stadium_points(pill, r, steps) {
        let pos = center + (p - center) * 1.025;
        let sample = center + (p - center) * 0.955;
        mesh.vertices.push(egui::epaint::Vertex { pos, uv: uv(sample), color: Color32::TRANSPARENT });
    }
    let last = *starts.last().unwrap();
    for i in 0..per {
        let j = (i + 1) % per;
        mesh.add_triangle(last + i as u32, last + j as u32, feather + i as u32);
        mesh.add_triangle(last + j as u32, feather + j as u32, feather + i as u32);
    }
    mesh
}

/// The glossy rim of the glass: bright along the top, almost gone at the bottom, with a
/// faint dark hairline so a white pane still reads as an edge on a white page.
fn glass_rim(pill: egui::Rect, light: (u8, u8, u8)) -> egui::Mesh {
    // The rim picks up a little of the halo's colour, so the capsule looks lit by its own
    // glow instead of sitting next to it.
    let mix = |v: u8| (255.0 * 0.74 + v as f32 * 0.26) as u8;
    let (lr, lg, lb) = (mix(light.0), mix(light.1), mix(light.2));
    let center = pill.center();
    let r = pill.height() * 0.5;
    let steps = 28;
    let inner = 1.35 / r; // 1.35 px inset, as a fraction of the radius
    let mut mesh = egui::Mesh::default();
    let base = mesh.vertices.len() as u32;
    let outer_pts = stadium_points(pill, r, steps);
    for p in &outer_pts {
        let t = ((p.y - pill.top()) / pill.height()).clamp(0.0, 1.0);
        let a = (30.0 + 190.0 * (1.0 - t).powf(1.7)) as u8;
        mesh.vertices.push(egui::epaint::Vertex { pos: *p, uv: egui::Pos2::ZERO, color: Color32::from_rgba_unmultiplied(lr, lg, lb, a) });
    }
    for p in &outer_pts {
        let pos = center + (*p - center) * (1.0 - inner);
        let t = ((pos.y - pill.top()) / pill.height()).clamp(0.0, 1.0);
        let a = (16.0 + 104.0 * (1.0 - t).powf(1.7)) as u8;
        mesh.vertices.push(egui::epaint::Vertex { pos, uv: egui::Pos2::ZERO, color: Color32::from_rgba_unmultiplied(lr, lg, lb, a) });
    }
    let per = outer_pts.len() as u32;
    for i in 0..per {
        let j = (i + 1) % per;
        mesh.add_triangle(base + i, base + j, base + per + i);
        mesh.add_triangle(base + j, base + per + j, base + per + i);
    }
    mesh
}

/// A soft white sheen over the top half: the "liquid" highlight of the glass.
fn glass_sheen(pill: egui::Rect) -> egui::Mesh {
    let center = pill.center();
    let r = pill.height() * 0.5;
    let steps = 24;
    let pts = stadium_points(pill, r, steps);
    let top_count = 2 * (steps + 1);
    let mut mesh = egui::Mesh::default();
    mesh.vertices.push(egui::epaint::Vertex { pos: center, uv: egui::Pos2::ZERO, color: Color32::TRANSPARENT });
    for p in pts.iter().take(top_count) {
        let t = ((p.y - pill.top()) / pill.height()).clamp(0.0, 1.0);
        let a = (24.0 * (1.0 - t * 2.0).max(0.0)) as u8;
        mesh.vertices.push(egui::epaint::Vertex { pos: *p, uv: egui::Pos2::ZERO, color: Color32::from_rgba_unmultiplied(255, 255, 255, a) });
    }
    for i in 1..top_count as u32 {
        mesh.add_triangle(0, i, i + 1);
    }
    mesh
}

/// Perimeter of a stadium (rounded rectangle with radius = half its height).
fn stadium_points(rect: egui::Rect, r: f32, steps: usize) -> Vec<egui::Pos2> {
    use std::f32::consts::PI;
    let corners = [
        (pos2(rect.left() + r, rect.top() + r), PI, 1.5 * PI),
        (pos2(rect.right() - r, rect.top() + r), 1.5 * PI, 2.0 * PI),
        (pos2(rect.right() - r, rect.bottom() - r), 0.0, 0.5 * PI),
        (pos2(rect.left() + r, rect.bottom() - r), 0.5 * PI, PI),
    ];
    let mut pts = Vec::with_capacity(steps * 4);
    for (c, a0, a1) in corners {
        for i in 0..=steps {
            let a = a0 + (a1 - a0) * i as f32 / steps as f32;
            pts.push(pos2(c.x + r * a.cos(), c.y + r * a.sin()));
        }
    }
    pts
}

impl Overlay {
    /// Keep the frosted backdrop under the capsule up to date: capture the screen behind it
    /// (our window is excluded from capture), blur it by hand, upload when it changed.
    #[cfg(windows)]
    fn refresh_glass(&mut self, ctx: &egui::Context, frame: &eframe::Frame) {
        let Some((wx, wy)) = window_origin(frame) else { return };
        let ppp = ctx.pixels_per_point();
        let x = wx + (GLOW * ppp).round() as i32;
        let y = wy + (GLOW * ppp).round() as i32;
        let w = (PILL_W * ppp).round() as i32;
        let h = (PILL_H * ppp).round() as i32;
        let Some(raw) = capture_rect(x, y, w, h) else { return };
        let image = frost(&raw, w as usize, h as usize);
        if image.pixels == self.glass_seen {
            return;
        }
        match &mut self.glass {
            Some(tex) => tex.set(image.clone(), egui::TextureOptions::LINEAR),
            None => self.glass = Some(ctx.load_texture("cut-overlay-glass", image.clone(), egui::TextureOptions::LINEAR)),
        }
        // CUT_GLASS_DUMP=1: drop the frosted backdrop to a file for inspection.
        if std::env::var_os("CUT_GLASS_DUMP").is_some() {
            let [w, h] = image.size;
            let mut out = image::RgbaImage::new(w as u32, h as u32);
            for (i, c) in image.pixels.iter().enumerate() {
                out.put_pixel((i % w) as u32, (i / w) as u32, image::Rgba([c.r(), c.g(), c.b(), 255]));
            }
            let _ = out.save(std::env::temp_dir().join("cut-glass.png"));
        }
        self.glass_seen = image.pixels;
    }
}

#[cfg(windows)]
fn window_origin(frame: &eframe::Frame) -> Option<(i32, i32)> {
    use windows::Win32::Foundation::RECT;
    use windows::Win32::UI::WindowsAndMessaging::GetWindowRect;
    let hwnd = window_hwnd(frame)?;
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect).ok()? };
    Some((rect.left, rect.top))
}

#[cfg(windows)]
fn window_hwnd(frame: &eframe::Frame) -> Option<windows::Win32::Foundation::HWND> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use windows::Win32::Foundation::HWND;
    if let Ok(h) = frame.window_handle() {
        if let RawWindowHandle::Win32(w) = h.as_raw() {
            return Some(HWND(w.hwnd.get() as *mut _));
        }
    }
    None
}

/// CUT_UI_CAPTURE_AFTER=<ms>: start excluded (the frost sees the real desktop), then let
/// screenshots see the window once the backdrop is frozen.
#[cfg(windows)]
fn open_capture(frame: &eframe::Frame) {
    use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_NONE};
    if let Some(hwnd) = window_hwnd(frame) {
        unsafe {
            let _ = SetWindowDisplayAffinity(hwnd, WDA_NONE);
        }
    }
}

/// The pixels of a screen rectangle (BGRA from GDI), row-major.
#[cfg(windows)]
fn capture_rect(x: i32, y: i32, w: i32, h: i32) -> Option<Vec<Color32>> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Gdi::{
        BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, DeleteDC, DeleteObject, GetDC, GetDIBits, ReleaseDC, SelectObject,
        BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, SRCCOPY,
    };
    if w <= 0 || h <= 0 {
        return None;
    }
    unsafe {
        let desktop = HWND::default();
        let screen = GetDC(desktop);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(screen);
        let bmp = CreateCompatibleBitmap(screen, w, h);
        let old = SelectObject(mem, bmp);
        let ok = BitBlt(mem, 0, 0, w, h, screen, x, y, SRCCOPY).is_ok();
        let mut info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut buf = vec![0u8; (w * h * 4) as usize];
        let lines = GetDIBits(mem, bmp, 0, h as u32, Some(buf.as_mut_ptr() as *mut _), &mut info, DIB_RGB_COLORS);
        SelectObject(mem, old);
        let _ = DeleteObject(bmp);
        let _ = DeleteDC(mem);
        ReleaseDC(desktop, screen);
        if !ok || lines == 0 {
            return None;
        }
        let mut out = Vec::with_capacity((w * h) as usize);
        for i in 0..(w * h) as usize {
            out.push(Color32::from_rgb(buf[i * 4 + 2], buf[i * 4 + 1], buf[i * 4]));
        }
        Some(out)
    }
}

/// Shrink, blur and desaturate — the frosted part of the glass.
fn frost(src: &[Color32], w: usize, h: usize) -> egui::ColorImage {
    let f = 2usize;
    let dw = (w / f).max(1);
    let dh = (h / f).max(1);
    let mut small = vec![(0u32, 0u32, 0u32); dw * dh];
    for y in 0..dh {
        for x in 0..dw {
            let (mut r, mut g, mut b, mut n) = (0u32, 0u32, 0u32, 0u32);
            for yy in 0..f {
                for xx in 0..f {
                    let sx = (x * f + xx).min(w.saturating_sub(1));
                    let sy = (y * f + yy).min(h.saturating_sub(1));
                    let c = src[sy * w + sx];
                    r += c.r() as u32;
                    g += c.g() as u32;
                    b += c.b() as u32;
                    n += 1;
                }
            }
            small[y * dw + x] = (r / n, g / n, b / n);
        }
    }
    // A true Gaussian: the page behind melts into colour and large shapes, so its text
    // never fights the capsule's own text. This is the frosted part of the glass.
    small = gaussian_blur(&small, dw, dh, 4.0);
    let mut pixels = Vec::with_capacity(dw * dh);
    for (r, g, b) in small {
        // Glass keeps the colours of what is behind it: lift saturation a little and
        // pull only a few percent towards white, instead of washing everything out.
        let luma = (r * 77 + g * 150 + b * 29) >> 8;
        // Vibrancy: keep the colours of the page, and stretch the contrast a little so
        // the soft shapes behind the glass still read instead of turning into milk.
        let mix = |c: u32| {
            let v = luma as f32 + (c as f32 - luma as f32) * 1.22;
            let v = 255.0 + (v - 255.0) * 1.18;
            (v * 0.99 + 255.0 * 0.01).clamp(0.0, 255.0) as u8
        };
        pixels.push(Color32::from_rgb(mix(r), mix(g), mix(b)));
    }
    egui::ColorImage { size: [dw, dh], pixels }
}

fn gaussian_blur(img: &[(u32, u32, u32)], w: usize, h: usize, sigma: f32) -> Vec<(u32, u32, u32)> {
    let radius = (sigma * 3.0).ceil() as i32;
    let mut kernel = Vec::with_capacity((2 * radius + 1) as usize);
    let mut total = 0.0f32;
    for i in -radius..=radius {
        let v = (-(i * i) as f32 / (2.0 * sigma * sigma)).exp();
        kernel.push(v);
        total += v;
    }
    for k in &mut kernel {
        *k /= total;
    }
    let row = |src: &[(u32, u32, u32)], y: usize, x: i32| -> (u32, u32, u32) {
        let sx = x.clamp(0, w as i32 - 1) as usize;
        src[y * w + sx]
    };
    let mut tmp = vec![(0u32, 0u32, 0u32); w * h];
    for y in 0..h {
        for x in 0..w as i32 {
            let (mut r, mut g, mut b) = (0f32, 0f32, 0f32);
            for (ki, k) in kernel.iter().enumerate() {
                let (rr, gg, bb) = row(img, y, x + ki as i32 - radius);
                r += rr as f32 * k;
                g += gg as f32 * k;
                b += bb as f32 * k;
            }
            tmp[y * w + x as usize] = (r as u32, g as u32, b as u32);
        }
    }
    let col = |src: &[(u32, u32, u32)], x: usize, y: i32| -> (u32, u32, u32) {
        let sy = y.clamp(0, h as i32 - 1) as usize;
        src[sy * w + x]
    };
    let mut out = vec![(0u32, 0u32, 0u32); w * h];
    for y in 0..h as i32 {
        for x in 0..w {
            let (mut r, mut g, mut b) = (0f32, 0f32, 0f32);
            for (ki, k) in kernel.iter().enumerate() {
                let (rr, gg, bb) = col(&tmp, x, y + ki as i32 - radius);
                r += rr as f32 * k;
                g += gg as f32 * k;
                b += bb as f32 * k;
            }
            out[y as usize * w + x] = (r as u32, g as u32, b as u32);
        }
    }
    out
}

/// One-time window setup for the status capsule: no system border, quiet capture
/// exclusion, and hit-testing that only claims the capsule.
#[allow(unused_variables)]
fn overlay_window(frame: &eframe::Frame) {
    #[cfg(windows)]
    {
        use raw_window_handle::{HasWindowHandle, RawWindowHandle};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{
            DwmSetWindowAttribute, DWMWA_BORDER_COLOR, DWMWA_COLOR_NONE, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_DONOTROUND,
        };
        if let Ok(h) = frame.window_handle() {
            if let RawWindowHandle::Win32(w) = h.as_raw() {
                let hwnd = HWND(w.hwnd.get() as *mut _);
                unsafe {
                    // CUT_UI_CAPTURE=1: keep it capturable (layout checks and screenshots).
                    if std::env::var_os("CUT_UI_CAPTURE").is_none() {
                        use windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};
                        let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                    }
                    // A system window border reads as a stray outline around the halo.
                    let none = DWMWA_COLOR_NONE;
                    let _ = DwmSetWindowAttribute(hwnd, DWMWA_BORDER_COLOR, &none as *const _ as *const _, std::mem::size_of_val(&none) as u32);
                    // Windows 11 hangs a frame and a drop shadow on windows whose corner
                    // preference is ROUND; on a transparent capsule that reads as a square
                    // outline around the halo. The content rounds itself, so keep the
                    // window square and the shadow stays away.
                    let square = DWMWCP_DONOTROUND;
                    let _ = DwmSetWindowAttribute(hwnd, DWMWA_WINDOW_CORNER_PREFERENCE, &square as *const _ as *const _, std::mem::size_of_val(&square) as u32);
                    hit_test::install(hwnd);
                }
            }
        }
    }
}

/// Builds the halo once: a Gaussian falloff from the capsule's rounded-rectangle SDF,
/// stored as a white texture whose alpha carries the shape. Each frame only tints it.
fn glow_texture(ctx: &egui::Context, name: &str, sigma: f32) -> egui::TextureHandle {
    let w = OVERLAY_SIZE[0] as usize;
    let h = OVERLAY_SIZE[1] as usize;
    let mut img = egui::ColorImage::new([w, h], Color32::TRANSPARENT);
    let hw = PILL_W * 0.5;
    let hh = PILL_H * 0.5;
    let r = PILL_H * 0.5;
    let cx = w as f32 * 0.5;
    let cy = h as f32 * 0.5;
    for y in 0..h {
        for x in 0..w {
            let px = x as f32 + 0.5 - cx;
            let py = y as f32 + 0.5 - cy;
            // Signed distance to a stadium (the capsule): 0 on its edge, <0 inside.
            let qx = px.abs() - (hw - r);
            let qy = py.abs() - (hh - r);
            let outside = (qx.max(0.0) * qx.max(0.0) + qy.max(0.0) * qy.max(0.0)).sqrt();
            let d = outside + qx.max(qy).min(0.0) - r;
            if d <= 0.0 {
                continue;
            }
            let a = (-(d * d) / (2.0 * sigma * sigma)).exp();
            if a < 0.002 {
                continue;
            }
            // A little grain in the falloff: 8-bit alpha bands into rings on a large soft
            // glow, and that banding is what reads as plastic. Dither it away.
            let n = ((x as f32 * 12.9898 + y as f32 * 78.233).sin() * 43758.5453).fract().abs();
            // Fade the last pixels to zero so a wide bloom does not end in a hard rectangle
            // at the window edge.
            let edge = (x as f32).min((w - 1 - x) as f32).min(y as f32).min((h - 1 - y) as f32);
            let mask = (edge / 12.0).clamp(0.0, 1.0);
            // End the halo on a capsule offset from the pill instead of on the window
            // rectangle: its silhouette stays a stadium at every distance, so no square
            // outline can show up around the glow.
            let fade = ((32.0 - d) / 10.0).clamp(0.0, 1.0);
            let a = (a * (0.965 + 0.07 * n) * mask * mask * (3.0 - 2.0 * mask) * fade * fade * (3.0 - 2.0 * fade)).min(1.0);
            img[(x, y)] = Color32::from_rgba_unmultiplied(255, 255, 255, (a * 255.0) as u8);
        }
    }
    ctx.load_texture(name, img, egui::TextureOptions::LINEAR)
}

/// Tint for the halo: one palette on dark desktops (emitted light) and one on light ones
/// (a coloured shadow), always following the system appearance.
fn glow_palette(t: f32, pulse: f32, stopped: bool, dark: bool) -> (Color32, Color32, (u8, u8, u8)) {
    let tau = std::f32::consts::TAU;
    if stopped {
        let a = 0.16 + 0.05 * (0.5 + 0.5 * (t * tau / 3.6).sin());
        return (
            Color32::from_rgba_unmultiplied(255, 214, 210, (a * 230.0) as u8),
            Color32::from_rgba_unmultiplied(214, 64, 52, (a * 150.0) as u8),
            (255, 196, 190),
        );
    }
    // Two drifts at different speeds so the hue never reads as an obvious loop.
    let breath = 0.5 + 0.5 * (t * tau / 4.6).sin();
    let hue = if dark {
        // Dark desktop: blue drifting into violet.
        0.600 + 0.080 * (t * tau / 9.0).sin() + 0.020 * (t * tau / 3.1).sin() + 0.030 * pulse
    } else {
        // Light desktop: a warm violet-pink shadow reads on a white page; a cool cyan at
        // low alpha disappears into it.
        0.840 + 0.055 * (t * tau / 10.5).sin() + 0.018 * (t * tau / 3.4).sin() + 0.025 * pulse
    };
    // Light has a white-hot core and a saturated outer bloom, the way a real glow reads;
    // a single flat colour is exactly what looks like plastic.
    let bloom_hue = hue + if dark { 0.055 } else { 0.045 };
    let (cr, cg, cb) = hsv_rgb(hue, if dark { 0.34 } else { 0.28 }, 1.0);
    let (br, bg, bb) = hsv_rgb(bloom_hue, if dark { 0.96 } else { 0.80 }, 1.0);
    let (a_core, a_bloom) = if dark {
        ((0.12 + 0.19 * breath + 0.42 * pulse).min(0.82), (0.10 + 0.18 * breath + 0.30 * pulse).min(0.60))
    } else {
        // A coloured shadow needs more body than emitted light to register on white.
        ((0.14 + 0.20 * breath + 0.40 * pulse).min(0.78), (0.13 + 0.20 * breath + 0.32 * pulse).min(0.62))
    };
    (
        Color32::from_rgba_unmultiplied(cr, cg, cb, (a_core * 255.0) as u8),
        Color32::from_rgba_unmultiplied(br, bg, bb, (a_bloom * 255.0) as u8),
        hsv_rgb(hue, 0.55, 1.0),
    )
}

fn hsv_rgb(h: f32, s: f32, v: f32) -> (u8, u8, u8) {
    let h = h.rem_euclid(1.0) * 6.0;
    let i = h.floor() as i32;
    let f = h - i as f32;
    let p = v * (1.0 - s);
    let q = v * (1.0 - s * f);
    let t = v * (1.0 - s * (1.0 - f));
    let (r, g, b) = match i % 6 {
        0 => (v, t, p),
        1 => (q, v, p),
        2 => (p, v, t),
        3 => (p, q, v),
        4 => (t, p, v),
        _ => (v, p, q),
    };
    ((r * 255.0) as u8, (g * 255.0) as u8, (b * 255.0) as u8)
}

/// The overlay window is larger than the capsule (the halo needs room), so hit-testing
/// delegates clicks outside the capsule to the window below.
#[cfg(windows)]
mod hit_test {
    use std::sync::atomic::{AtomicIsize, Ordering};
    use std::sync::Mutex;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::Graphics::Gdi::ScreenToClient;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallWindowProcW, DefWindowProcW, SetWindowLongPtrW, GWLP_WNDPROC, HTTRANSPARENT, WNDPROC, WM_NCHITTEST,
    };

    static ORIG: AtomicIsize = AtomicIsize::new(0);
    static PILL: Mutex<[i32; 4]> = Mutex::new([0, 0, 0, 0]);

    /// CUT_UI_TRACE=1: log the hit rect and every hit test on stderr, for diagnosing
    /// "the Stop is there but the click goes through" reports.
    fn trace() -> bool {
        static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *ON.get_or_init(|| std::env::var_os("CUT_UI_TRACE").is_some())
    }

    pub fn set_hit(ltrb: [i32; 4]) {
        let mut cur = PILL.lock().unwrap();
        if *cur != ltrb {
            if trace() {
                eprintln!("hit rect {:?}", ltrb);
            }
            *cur = ltrb;
        }
    }

    pub fn install(hwnd: HWND) {
        if ORIG.load(Ordering::SeqCst) != 0 {
            return;
        }
        let f: unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT = proc;
        let old = unsafe { SetWindowLongPtrW(hwnd, GWLP_WNDPROC, f as usize as isize) };
        if old != 0 {
            ORIG.store(old, Ordering::SeqCst);
        }
    }

    unsafe extern "system" fn proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
        if msg == WM_NCHITTEST {
            // The message carries the screen point in lParam (signed 16-bit halves).
            let mut pt = POINT {
                x: (lp.0 & 0xFFFF) as u16 as i16 as i32,
                y: ((lp.0 >> 16) & 0xFFFF) as u16 as i16 as i32,
            };
            if trace() {
                eprintln!("raw screen={},{}", pt.x, pt.y);
            }
            let _ = ScreenToClient(hwnd, &mut pt);
            let r = *PILL.lock().unwrap();
            let inside = pt.x >= r[0] && pt.y >= r[1] && pt.x < r[2] && pt.y < r[3];
            if trace() {
                let mut wr = windows::Win32::Foundation::RECT::default();
                let _ = windows::Win32::UI::WindowsAndMessaging::GetWindowRect(hwnd, &mut wr);
                let mut org = POINT { x: 0, y: 0 };
                let _ = windows::Win32::Graphics::Gdi::ClientToScreen(hwnd, &mut org);
                eprintln!(
                    "nchittest client={},{} rect={:?} inside={} win=[{},{},{},{}] clientorigin={},{}",
                    pt.x, pt.y, r, inside, wr.left, wr.top, wr.right, wr.bottom, org.x, org.y
                );
            }
            if !inside {
                return LRESULT(HTTRANSPARENT as isize);
            }
        }
        let orig = ORIG.load(Ordering::SeqCst);
        if orig == 0 {
            return DefWindowProcW(hwnd, msg, wp, lp);
        }
        let prev: WNDPROC = std::mem::transmute(orig);
        CallWindowProcW(prev, hwnd, msg, wp, lp)
    }
}

// ------------------------------------------------------------------ preview

struct Preview {
    texture: Option<egui::TextureHandle>,
    aspect: f32,
    anchor: Option<[f32; 4]>,
    last_pos: Option<egui::Pos2>,
    visible: bool,
    palette: Palette,
    excluded: bool,
}

const PREVIEW_W: f32 = 320.0;

impl eframe::App for Preview {
    fn clear_color(&self, _: &egui::Visuals) -> [f32; 4] {
        background(&self.palette)
    }

    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        first_frame();
        if !self.excluded {
            exclude_from_capture(frame);
            self.excluded = true;
        }
        let mut latest: Option<Value> = None;
        while let Some(line) = next_line() {
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            match v.get("cmd").and_then(Value::as_str) {
                Some("frame") => latest = Some(v),
                Some("hide") => {
                    latest = None;
                    if self.visible {
                        self.visible = false;
                        ctx.send_viewport_cmd(ViewportCommand::Visible(false));
                    }
                }
                Some("quit") => ctx.send_viewport_cmd(ViewportCommand::Close),
                _ => {}
            }
        }
        if let Some(v) = latest {
            if let Some(bytes) = v.get("jpeg").and_then(Value::as_str).and_then(turbo_core::b64::decode) {
                if let Ok(img) = image::load_from_memory(&bytes) {
                    let rgba = img.to_rgba8();
                    let (w, h) = rgba.dimensions();
                    self.aspect = w as f32 / h.max(1) as f32;
                    let ci = egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], rgba.as_raw());
                    match &mut self.texture {
                        Some(t) => t.set(ci, egui::TextureOptions::LINEAR),
                        None => self.texture = Some(ctx.load_texture("preview", ci, egui::TextureOptions::LINEAR)),
                    }
                }
            }
            self.anchor = v.get("anchor").and_then(Value::as_array).and_then(|a| {
                let f: Vec<f32> = a.iter().filter_map(Value::as_f64).map(|x| x as f32).collect();
                (f.len() == 4).then(|| [f[0], f[1], f[2], f[3]])
            });
            if !self.visible {
                self.visible = true;
                ctx.send_viewport_cmd(ViewportCommand::Visible(true));
            }
        }
        let image_h = (PREVIEW_W / self.aspect.max(0.2)).clamp(120.0, 240.0);
        let size = vec2(PREVIEW_W, image_h);
        ctx.send_viewport_cmd(ViewportCommand::InnerSize(size));
        let monitor = ctx.input(|i| i.viewport().monitor_size).unwrap_or(vec2(1920.0, 1080.0));
        let pos = match self.anchor {
            Some([x, y, w, _]) => pos2((x + w - 16.0 - PREVIEW_W).max(0.0), y + 56.0),
            None => pos2(monitor.x - PREVIEW_W - 16.0, 64.0),
        };
        if self.last_pos != Some(pos) {
            ctx.send_viewport_cmd(ViewportCommand::OuterPosition(pos));
            self.last_pos = Some(pos);
        }
        let p = self.palette.clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(p.preview_bg).stroke(Stroke::new(1.0_f32, p.border)).rounding(Rounding::same(12.0)).inner_margin(3.0))
            .show(ctx, |ui| {
                if let Some(t) = &self.texture {
                    let avail = ui.available_size();
                    ui.add(egui::Image::new((t.id(), avail)).rounding(9.0));
                }
            });
        ctx.request_repaint_after(Duration::from_millis(100));
    }
}

pub fn run_preview() -> eframe::Result<()> {
    eframe::run_native(
        "Computer Use Turbo live preview",
        base_options([PREVIEW_W, 200.0], "Computer Use Turbo live preview", false),
        Box::new(move |cc| {
            install_fonts(&cc.egui_ctx);
            Ok(Box::new(Preview {
                texture: None,
                aspect: 16.0 / 10.0,
                anchor: None,
                last_pos: None,
                visible: true,
                palette: Palette::current(),
                excluded: false,
            }))
        }),
    )
}
