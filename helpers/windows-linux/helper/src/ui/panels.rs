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

/// Wakes the overlay as soon as a state line arrives, so an idle capsule never polls.
static REPAINT: std::sync::OnceLock<egui::Context> = std::sync::OnceLock::new();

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
                    if let Some(ctx) = REPAINT.get() {
                        ctx.request_repaint();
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
    /// Follow the system appearance, re-checked while the window lives.
    dark: bool,
    theme_checked: Instant,
    excluded: bool,
}

/// The visible capsule.
const PILL_W: f32 = 320.0;
const PILL_H: f32 = 34.0;
/// A hairline of room around the capsule for its antialiased edge.
const MARGIN: f32 = 6.0;
const OVERLAY_SIZE: [f32; 2] = [PILL_W + 2.0 * MARGIN, PILL_H + 2.0 * MARGIN];
/// The window top, chosen so the capsule keeps its 26 px gap below the work area.
const OVERLAY_Y: f32 = 26.0 - MARGIN;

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
        while let Some(line) = next_line() {
            let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
            match v.get("state").and_then(Value::as_str) {
                Some("active") => {
                    self.text = texts::overlay_using(v["agent"].as_str().unwrap_or(""), v["app"].as_str().unwrap_or(""));
                    self.stopped = false;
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
            // A still capsule has nothing to animate: wake up only to follow the theme.
            ctx.request_repaint_after(Duration::from_secs(2));
        }
        if self.theme_checked.elapsed() > Duration::from_secs(2) {
            self.theme_checked = Instant::now();
            let dark = system_dark();
            if dark != self.dark {
                self.dark = dark;
                self.palette = Palette::for_mode(dark);
            }
        }
        let p = self.palette.clone();
        egui::CentralPanel::default()
            .frame(egui::Frame::none())
            .show(ctx, |ui| {
                let window = ui.max_rect();
                let pill = egui::Rect::from_center_size(window.center(), vec2(PILL_W, PILL_H));
                let rounding = Rounding::same(PILL_H * 0.5);
                // One opaque pane, no glow: white on a light desktop, black on a dark one,
                // with a hairline edge so it reads on a same-coloured background.
                let (fill, edge) = if self.dark {
                    (Color32::BLACK, Color32::from_white_alpha(24))
                } else {
                    (Color32::WHITE, Color32::from_black_alpha(24))
                };
                ui.painter().rect_filled(pill, rounding, fill);
                ui.painter().rect_stroke(pill, rounding, Stroke::new(1.0_f32, edge));
                let c = pos2(pill.left() + 19.0, pill.center().y);
                ui.painter().circle_filled(c, 3.5, if self.stopped { p.dot_stopped } else { p.dot });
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
            let _ = REPAINT.set(cc.egui_ctx.clone());
            Ok(Box::new(Overlay {
                text: String::new(),
                stopped: false,
                visible: true,
                placed: None,
                // The pane is opaque, so its content follows the system appearance.
                palette: Palette::current(),
                dark: system_dark(),
                theme_checked: Instant::now(),
                excluded: false,
            }))
        }),
    )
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
