//! Pure-Rust Windows shell: a frameless, per-pixel transparent layered window
//! (`WS_EX_LAYERED` + `UpdateLayeredWindow`) that uploads the RGBA pixmap
//! painted by the in-process renderer. No WebView, no browser, no IPC server.

mod icons;
mod paint;
mod render;
mod state;
mod text;
mod widgets;
mod wizard;

use std::ffi::c_void;
use std::mem::size_of;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicIsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;
use tiny_skia::Pixmap;
use tokio::runtime::Runtime;
use tokio::sync::mpsc::UnboundedSender;
use windows_sys::Win32::Foundation::{
    GetLastError, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
};
use windows_sys::Win32::Graphics::Gdi::{
    CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, GetMonitorInfoW,
    MonitorFromRect, MonitorFromWindow, ReleaseDC, ScreenToClient, SelectObject, BITMAPINFO,
    BITMAPINFOHEADER, BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HDC, HGDIOBJ, HMONITOR,
    MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, VK_A, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP, VK_V, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, IsIconic, KillTimer,
    LoadCursorW, PostMessageW, PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow,
    SetTimer, SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW,
    TranslateMessage, UpdateLayeredWindow, CS_DBLCLKS,
    CREATESTRUCTW, GWLP_USERDATA, HTCLIENT, HWND_TOP, IDC_ARROW, IDC_HAND, IDC_IBEAM, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SPI_GETWORKAREA, SPI_SETWORKAREA,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_MINIMIZE, SW_SHOW, ULW_ALPHA, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE,
    WM_DISPLAYCHANGE, WM_DROPFILES, WM_DPICHANGED, WM_ENDSESSION, WM_ERASEBKGND, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL,
    WM_NCCREATE, WM_PAINT, WM_QUERYENDSESSION, WM_RBUTTONUP, WM_SETCURSOR, WM_SETTINGCHANGE,
    WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_MINIMIZEBOX, WS_POPUP,
};

use crate::app::{Command, Emit, Engine};
use crate::config::ConfigStore;
use crate::vault::Vault;
use crate::video::VideoBus;
use crate::win;

use render::{CursorKind, HitAction, RenderOutput, Renderer, ResizeDir, SettingsRowKind};
use state::next_idle_timeout;
use state::{ConfirmKind, FocusField, OverlayAction, ToastKind, UiState};

const WM_EVENT: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 16;
const MIN_W: i32 = 480;
const MIN_H: i32 = 720;
// Worst-case ordered teardown on close: clipboard stop 2 s, HID lock ack 2 s,
// HID task join 3 s, media stop 2 s plus up to 1 s per task join. Keep the
// grace above that budget so the process does not exit before the Lock job
// reaches the iPhone.
const CLOSE_GRACE: Duration = Duration::from_secs(15);
const TOUCH_INTERVAL: Duration = Duration::from_millis(16);
/// Hard cap on files accepted from one Explorer drop. Beyond this the window
/// would enqueue thousands of uploads without a human able to track them.
const MAX_DROP_PATHS: usize = 4096;

enum Drag {
    None,
    Window {
        cursor: POINT,
        origin: RECT,
    },
    Resize {
        dir: ResizeDir,
        cursor: POINT,
        origin: RECT,
    },
    Touch {
        last_x: f64,
        last_y: f64,
        last_sent: Instant,
        pending: Option<(f64, f64)>,
    },
}

struct Cursors {
    arrow: isize,
    hand: isize,
    ibeam: isize,
    size_ns: isize,
    size_we: isize,
    size_nwse: isize,
    size_nesw: isize,
    size_all: isize,
}

impl Cursors {
    unsafe fn load() -> Self {
        let load = |id| LoadCursorW(null_mut(), id) as isize;
        Self {
            arrow: load(IDC_ARROW),
            hand: load(IDC_HAND),
            ibeam: load(IDC_IBEAM),
            size_ns: load(IDC_SIZENS),
            size_we: load(IDC_SIZEWE),
            size_nwse: load(IDC_SIZENWSE),
            size_nesw: load(IDC_SIZENESW),
            size_all: load(IDC_SIZEALL),
        }
    }

    fn for_kind(&self, kind: CursorKind) -> isize {
        match kind {
            CursorKind::Arrow => self.arrow,
            CursorKind::Hand => self.hand,
            CursorKind::IBeam => self.ibeam,
            CursorKind::SizeNS => self.size_ns,
            CursorKind::SizeWE => self.size_we,
            CursorKind::SizeNWSE => self.size_nwse,
            CursorKind::SizeNESW => self.size_nesw,
            CursorKind::SizeAll => self.size_all,
        }
    }
}

/// Top-down 32-bit DIB section that owns the layered window's backing bits.
struct GdiSurface {
    dc: HDC,
    bmp: isize,
    old: HGDIOBJ,
    bits: *mut u8,
    w: u32,
    h: u32,
}

impl GdiSurface {
    unsafe fn new(w: u32, h: u32) -> Option<Self> {
        if w == 0 || h == 0 {
            return None;
        }
        let dc = CreateCompatibleDC(null_mut());
        if dc.is_null() {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w as i32,
                biHeight: -(h as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = null_mut();
        let bmp = CreateDIBSection(dc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
        if bmp.is_null() || bits.is_null() {
            DeleteDC(dc);
            return None;
        }
        let old = SelectObject(dc, bmp);
        Some(Self {
            dc,
            bmp: bmp as isize,
            old,
            bits: bits as *mut u8,
            w,
            h,
        })
    }

    fn upload(&self, hwnd: HWND, pix: &Pixmap) {
        if pix.width() != self.w || pix.height() != self.h {
            return;
        }
        let src = pix.data();
        // tiny-skia hands back premultiplied RGBA; GDI wants premultiplied BGRA.
        // An alpha of 0 is raised to 1 so transparent pixels still hit-test.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, src.len()) };
        for (s, d) in src.as_chunks::<4>().0.iter().zip(dst.as_chunks_mut::<4>().0.iter_mut()) {
            let a = s[3];
            if a == 0 {
                d[0] = 0;
                d[1] = 0;
                d[2] = 0;
                d[3] = 1;
            } else {
                d[0] = s[2];
                d[1] = s[1];
                d[2] = s[0];
                d[3] = a;
            }
        }
        let blend = BLENDFUNCTION {
            BlendOp: 0,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1,
        };
        let src_pt = POINT { x: 0, y: 0 };
        let size = SIZE {
            cx: self.w as i32,
            cy: self.h as i32,
        };
        unsafe {
            let screen_dc = GetDC(hwnd);
            let ok = UpdateLayeredWindow(
                hwnd,
                screen_dc,
                null(),
                &size,
                self.dc,
                &src_pt,
                0,
                &blend,
                ULW_ALPHA,
            );
            if ok == 0 {
                tracing::warn!("UpdateLayeredWindow failed: {}", GetLastError());
            }
            ReleaseDC(hwnd, screen_dc);
        }
    }
}

impl Drop for GdiSurface {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp as HGDIOBJ);
            DeleteDC(self.dc);
        }
    }
}

struct Shell {
    hwnd: HWND,
    cmd_tx: UnboundedSender<Command>,
    events: Arc<Mutex<Vec<(String, Value)>>>,
    video: VideoBus,
    state: UiState,
    renderer: Renderer,
    pixmap: Pixmap,
    gdi: Option<GdiSurface>,
    output: Option<RenderOutput>,
    last_video_gen: u64,
    maximized: bool,
    saved_rect: Option<RECT>,
    mouse: Option<(f32, f32)>,
    tracking_leave: bool,
    pressed: Option<HitAction>,
    drag: Drag,
    cursors: Cursors,
    timer_on: bool,
    closing: bool,
    close_deadline: Option<Instant>,
    exit_requested: bool,
}

impl Shell {
    fn send(&self, cmd: Command) {
        let _ = self.cmd_tx.send(cmd);
    }

    fn ensure_size(&mut self, w: u32, h: u32) -> bool {
        if w == 0 || h == 0 {
            return false;
        }
        if self.gdi.as_ref().map(|g| g.w == w && g.h == h).unwrap_or(false) {
            return false;
        }
        let Some(pix) = Pixmap::new(w, h) else {
            return false;
        };
        match unsafe { GdiSurface::new(w, h) } {
            Some(gdi) => {
                self.pixmap = pix;
                self.gdi = Some(gdi);
                true
            }
            None => false,
        }
    }

    fn paint(&mut self, now: Instant) {
        let (snap, gen) = self.video.snapshot_with_generation();
        let output = self.renderer.render(
            &mut self.pixmap,
            &mut self.state,
            &snap,
            now,
            self.mouse,
            self.maximized,
        );
        if let Some(gdi) = &self.gdi {
            gdi.upload(self.hwnd, &self.pixmap);
        }
        // Record the generation that was actually snapshotted, not the live
        // counter after painting: a frame published mid-paint stays pending
        // and triggers the next tick's repaint.
        self.last_video_gen = gen;
        self.output = Some(output);
        self.sync_timer();
    }

    fn sync_timer(&mut self) {
        let animating = self.output.as_ref().map(|o| o.animating).unwrap_or(false);
        let touching = matches!(self.drag, Drag::Touch { .. });
        let desired = self.closing
            || self.state.media_running
            || touching
            || animating
            || self.state.needs_scan_timer();
        if desired && !self.timer_on {
            unsafe {
                SetTimer(self.hwnd, TIMER_ID, TIMER_MS, None);
            }
            self.timer_on = true;
        } else if !desired && self.timer_on {
            unsafe {
                KillTimer(self.hwnd, TIMER_ID);
            }
            self.timer_on = false;
        }
    }

    fn process_events(&mut self, now: Instant) {
        let drained: Vec<(String, Value)> = match self.events.lock() {
            Ok(mut q) => q.drain(..).collect(),
            Err(_) => Vec::new(),
        };
        for (name, payload) in drained {
            if name == "exit" {
                tracing::info!("engine requested exit");
                self.exit_requested = true;
                break;
            }
            let cmds = self.state.on_engine_event(&name, &payload, now);
            for cmd in cmds {
                self.send(cmd);
            }
        }
    }

    fn quit(&mut self) {
        self.exit_requested = true;
        unsafe {
            PostQuitMessage(0);
        }
    }

    fn hit_at(&self, x: f32, y: f32) -> Option<(HitAction, CursorKind)> {
        let out = self.output.as_ref()?;
        out.hits
            .iter()
            .rev()
            .find(|h| h.contains(x, y))
            .map(|h| (h.action.clone(), h.cursor))
    }

    fn client_cursor(&mut self, lparam: LPARAM) -> (f32, f32) {
        let x = (lparam & 0xffff) as u16 as i16 as f32;
        let y = ((lparam >> 16) & 0xffff) as u16 as i16 as f32;
        (x, y)
    }

    fn screen_to_client(&self, x: i32, y: i32) -> (f32, f32) {
        let mut p = POINT { x, y };
        unsafe {
            ScreenToClient(self.hwnd, &mut p);
        }
        (p.x as f32, p.y as f32)
    }

    fn touch_coords(&self, x: f32, y: f32) -> (f64, f64) {
        let Some(out) = &self.output else {
            return (0.5, 0.5);
        };
        let [sx0, sy0, sw, sh] = out.stage;
        let cw = sw.max(1.0) as f64;
        let ch = sh.max(1.0) as f64;
        let sx = ((x - sx0) as f64).clamp(0.0, cw);
        let sy = ((y - sy0) as f64).clamp(0.0, ch);
        let sideways = out.vr.abs() % 180 == 90;
        let dw = if sideways { ch } else { cw };
        let dh = if sideways { cw } else { ch };
        let dx = sx - cw / 2.0;
        let dy = sy - ch / 2.0;
        let rad = -(out.vr as f64) * std::f64::consts::PI / 180.0;
        let (sin, cos) = rad.sin_cos();
        let bx = dx * cos - dy * sin + dw / 2.0;
        let by = dx * sin + dy * cos + dh / 2.0;
        ((bx / dw).clamp(0.0, 1.0), (by / dh).clamp(0.0, 1.0))
    }

    fn streaming_input(&self) -> bool {
        self.state.connected && self.state.media_running && !self.state.any_modal_open()
    }

    fn can_touch(&self) -> bool {
        self.streaming_input() && !matches!(self.drag, Drag::Touch { .. })
    }

    fn send_pointer(&self, action: &str, x: f64, y: f64) {
        self.send(Command::RemotePointer {
            action: action.to_string(),
            x,
            y,
        });
    }

    fn refresh_cursor(&mut self) {
        let Some(out) = &self.output else {
            return;
        };
        if let Some((x, y)) = self.mouse {
            let kind = self.renderer.cursor_at(out, x, y);
            let h = self.cursors.for_kind(kind);
            unsafe {
                SetCursor(h as _);
            }
        }
    }

    fn start_touch(&mut self, x: f32, y: f32, now: Instant) {
        let (nx, ny) = self.touch_coords(x, y);
        unsafe {
            SetCapture(self.hwnd);
        }
        self.drag = Drag::Touch {
            last_x: nx,
            last_y: ny,
            last_sent: now,
            pending: None,
        };
        self.send_pointer("down", nx, ny);
    }

    fn end_touch(&mut self, cancelled: bool, x: f32, y: f32) {
        let Drag::Touch {
            last_x, last_y, ..
        } = self.drag
        else {
            return;
        };
        self.drag = Drag::None;
        if !cancelled && self.state.connected && self.state.media_running {
            let (nx, ny) = self.touch_coords(x, y);
            self.send_pointer("up", nx, ny);
        } else if cancelled && self.state.connected && self.state.media_running {
            self.send_pointer("up", last_x, last_y);
        }
        unsafe {
            ReleaseCapture();
        }
    }

    fn flush_touch(&mut self, now: Instant) {
        let Drag::Touch {
            last_sent,
            pending,
            ..
        } = &mut self.drag
        else {
            return;
        };
        if now.saturating_duration_since(*last_sent) >= TOUCH_INTERVAL {
            if let Some((px, py)) = pending.take() {
                *last_sent = now;
                self.send(Command::RemotePointer {
                    action: "move".to_string(),
                    x: px,
                    y: py,
                });
            }
        }
    }

    fn cancel_drag(&mut self) {
        if let Drag::Touch {
            last_x, last_y, ..
        } = std::mem::replace(&mut self.drag, Drag::None)
        {
            if self.state.connected && self.state.media_running {
                self.send_pointer("up", last_x, last_y);
            }
        }
        self.pressed = None;
    }

    fn set_window_rect(&mut self, rect: RECT) {
        unsafe {
            SetWindowPos(
                self.hwnd,
                HWND_TOP,
                rect.left,
                rect.top,
                rect.right - rect.left,
                rect.bottom - rect.top,
                SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
            );
        }
    }

    fn toggle_maximize(&mut self) {
        if !self.maximized {
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0 {
                return;
            }
            let work = monitor_work_for_window(self.hwnd);
            self.saved_rect = Some(rect);
            self.maximized = true;
            let fitted = work
                .map(|work| fit_work_aspect(work, aspect_of(rect)))
                .unwrap_or(rect);
            self.set_window_rect(fitted);
        } else {
            self.maximized = false;
            if let Some(rect) = self.saved_rect.take() {
                // The monitor layout may have changed while maximized; keep
                // the restored window inside the current work area and aspect.
                let fitted = monitor_work_for_window(self.hwnd)
                    .map(|work| constrain_aspect_rect(rect, work, aspect_of(rect)))
                    .unwrap_or(rect);
                self.set_window_rect(fitted);
            }
        }
    }

    /// Keeps the window usable after a display/resolution/DPI/work-area
    /// change: a maximized window refits the current monitor work area, and a
    /// normal window shrinks if needed and moves fully back inside it while
    /// preserving its aspect ratio. Returns without touching minimized state.
    fn refit_for_display(&mut self) {
        if unsafe { IsIconic(self.hwnd) } != 0 {
            return;
        }
        let Some(work) = monitor_work_for_window(self.hwnd) else {
            return;
        };
        let mut rect = RECT::default();
        if unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0 {
            return;
        }
        let fitted = if self.maximized {
            let aspect = self.saved_rect.map(aspect_of).unwrap_or_else(|| aspect_of(rect));
            fit_work_aspect(work, aspect)
        } else {
            constrain_aspect_rect(rect, work, aspect_of(rect))
        };
        self.set_window_rect(fitted);
    }

    fn request_close(&mut self) {
        if self.closing {
            return;
        }
        self.closing = true;
        self.close_deadline = Some(Instant::now() + CLOSE_GRACE);
        tracing::info!("window close requested");
        self.send(Command::Quit);
        unsafe {
            ShowWindow(self.hwnd, SW_HIDE);
        }
        self.sync_timer();
    }

    /// Runs the ordered engine teardown on Windows shutdown/logoff. Called
    /// inside `WM_ENDSESSION` with the window procedure already borrowing
    /// `Shell`, so it drains queued engine events directly and briefly sleeps
    /// instead of pumping a nested `DispatchMessageW` (which would alias the
    /// mutable shell pointer).
    fn finish_for_session_end(&mut self) {
        self.request_close();
        while !self.exit_requested {
            if self
                .close_deadline
                .is_some_and(|deadline| Instant::now() >= deadline)
            {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
            self.process_events(Instant::now());
        }
        self.quit();
    }

    fn dispatch(&mut self, action: HitAction, now: Instant) {
        match action {
            HitAction::Block | HitAction::Stage | HitAction::Resize(_) | HitAction::DragWindow => {}
            HitAction::Overlay => match self.state.overlay_action {
                OverlayAction::OpenWizard => {
                    let cmds = self.state.open_overlay_wizard(now);
                    for cmd in cmds {
                        self.send(cmd);
                    }
                }
                OverlayAction::Resume => self.send(Command::Resume),
                OverlayAction::Connect => self.send(Command::Connect),
                OverlayAction::None => {}
            },
            HitAction::RailButton(id) => {
                if self.state.connected {
                    self.send(Command::RemoteButton { name: id.clone() });
                    self.state.flash_button = Some((id, now));
                }
            }
            HitAction::Unlock => {
                if self.state.connected {
                    self.send(Command::RemoteUnlock);
                    self.state.flash_button = Some(("unlock".to_string(), now));
                }
            }
            HitAction::SettingsToggle => {
                if self.state.settings_open {
                    // Same rule as the sheet's close button/Escape: a dirty
                    // credential is saved instead of silently discarded.
                    if let Some(cmd) = settings_close_action(&mut self.state) {
                        self.send(cmd);
                    }
                } else {
                    self.state.open_settings();
                }
            }
            HitAction::SettingsRow(SettingsRowKind::IdleTimeout) => {
                let seconds = next_idle_timeout(self.state.settings.idle_seconds);
                // Update optimistically so rapid clicks advance through the
                // presets; the engine's idle_timeout reply confirms the same
                // value once persisted.
                self.state.settings.idle_seconds = seconds;
                self.send(Command::SetIdleSeconds { seconds });
            }
            HitAction::SettingsRow(SettingsRowKind::Repair) => {
                // Re-pair is only available while the paired iPhone is
                // attached over USB; a stale rendered hit must not open the
                // destructive confirm after the cable was removed.
                if self.state.usb_present {
                    // Wiping data/ is destructive; confirm first. The engine
                    // does the wipe and emits the authoritative init_state that
                    // reopens the wizard, so the UI never opens a wizard ahead
                    // of it.
                    self.state.open_confirm(ConfirmKind::SettingsRepair);
                }
            }
            HitAction::SettingsRow(SettingsRowKind::Cred) => {
                self.state.focus_field(FocusField::SettingsCred, now);
                unsafe {
                    SetFocus(self.hwnd);
                }
            }
            HitAction::SettingsRow(kind) => {
                let step = match kind {
                    SettingsRowKind::Repair => unreachable!("handled above"),
                    SettingsRowKind::Tailscale => 3,
                    SettingsRowKind::Cred | SettingsRowKind::IdleTimeout => {
                        unreachable!("handled above")
                    }
                };
                let cmds = self.state.open_wizard_at(step, now);
                for cmd in cmds {
                    self.send(cmd);
                }
                unsafe {
                    SetFocus(self.hwnd);
                }
            }
            HitAction::SettingsClose => {
                if let Some(cmd) = settings_close_action(&mut self.state) {
                    self.send(cmd);
                }
            }
            HitAction::Minimize => unsafe {
                ShowWindow(self.hwnd, SW_MINIMIZE);
            },
            HitAction::Close => self.request_close(),
            HitAction::WizardClose => {
                // `WizardClose` alone bumps the engine's pair/prepare epochs
                // and cancels both tasks. Sending `CancelPair` first would
                // let a racing `PairDone` emit a cancel error between the two
                // commands that can land in a quickly reopened wizard.
                for cmd in self.state.close_wizard() {
                    self.send(cmd);
                }
            }
            HitAction::UsbDevice(i) => {
                if let Some(d) = self.state.usb_devices.get(i) {
                    self.state.selected_usb = Some(d.udid.clone());
                }
            }
            HitAction::Pair => {
                if let Some(udid) = self.state.selected_usb.clone() {
                    if !self.state.pair_running {
                        self.state.pair_running = true;
                        self.state.pair_cancelled = false;
                        self.state.wizard_ready = false;
                        self.state.developer_mode = None;
                        self.state.prepare_running = false;
                        self.state.prepare_error.clear();
                        self.state.pair_error = None;
                        self.send(Command::PairUsb { udid: Some(udid) });
                    }
                }
            }
            HitAction::CancelPair => {
                self.state.pair_cancelled = true;
                self.send(Command::CancelPair);
            }
            HitAction::CheckDevice => {
                if !self.state.prepare_running {
                    self.state.wizard_ready = false;
                    self.state.prepare_running = true;
                    self.state.prepare_error.clear();
                    self.state.prepare_msg = "Memeriksa iPhone…".into();
                    self.send(Command::PrepareDevice);
                }
            }
            HitAction::ToTailscale => {
                let cmds = self.state.set_wizard_step(3, now);
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            HitAction::RepairAgain => {
                self.state.wizard_ready = false;
                self.state.developer_mode = None;
                self.state.prepare_running = false;
                self.state.prepare_error.clear();
                self.state.prepare_msg.clear();
                let mut cmds = self.state.set_wizard_step(1, now);
                cmds.extend(self.state.refresh_usb(now));
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            HitAction::TsDevice(i) => self.state.select_ts_device(i),
            HitAction::ToCreds => {
                let cmds = self.state.set_wizard_step(4, now);
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            HitAction::BackStep2 => {
                let cmds = self.state.set_wizard_step(2, now);
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            HitAction::BackStep3 => {
                let cmds = self.state.set_wizard_step(3, now);
                for cmd in cmds {
                    self.send(cmd);
                }
            }
            HitAction::Focus(field) => {
                self.state.focus_field(field, now);
                unsafe {
                    SetFocus(self.hwnd);
                }
            }
            HitAction::Finish => {
                if self.state.begin_finish() {
                    self.state.cred_error = None;
                    let (tailscale_host, tailscale_name, tailscale_ip) =
                        self.state.ts_selection();
                    self.send(Command::FinishWizard {
                        tailscale_host,
                        tailscale_name,
                        tailscale_ip,
                        secret: self.state.wizard_secret.clone(),
                    });
                }
            }
            HitAction::ClipCancel => {
                if let Some(cmd) = self.state.clip_cancel_clicked() {
                    self.send(cmd);
                }
            }
            HitAction::CableUsb => {
                self.state.cable_modal_open = false;
                self.send(Command::CableChoice {
                    action: "usb".to_string(),
                });
            }
            HitAction::CableRepair => {
                // Re-pair wipes data/; confirm inside the stage before the
                // engine tears the session down.
                self.state.open_confirm(ConfirmKind::CableRepair);
            }
            HitAction::ConfirmYes => match self.state.confirm_kind {
                Some(ConfirmKind::SettingsRepair) => {
                    self.state.close_confirm();
                    self.state.close_settings();
                    self.send(Command::Repair);
                    unsafe {
                        SetFocus(self.hwnd);
                    }
                }
                Some(ConfirmKind::CableRepair) => {
                    self.state.close_confirm();
                    self.state.cable_modal_open = false;
                    self.send(Command::CableChoice {
                        action: "repair".to_string(),
                    });
                }
                None => self.state.close_confirm(),
            },
            HitAction::ConfirmNo => self.state.close_confirm(),
        }
    }

    fn on_lbuttondown(&mut self, lparam: LPARAM, now: Instant, double: bool) {
        let (x, y) = self.client_cursor(lparam);
        self.mouse = Some((x, y));
        let hit = self.hit_at(x, y);
        let action = hit.as_ref().map(|(a, _)| a.clone());
        if !click_keeps_field_focus(action.as_ref()) && self.state.focus != FocusField::None {
            self.state.clear_focus();
        }
        match action {
            None => {
                if double {
                    self.toggle_maximize();
                } else if !self.maximized {
                    let mut origin = RECT::default();
                    let mut cursor = POINT::default();
                    unsafe {
                        GetWindowRect(self.hwnd, &mut origin);
                        GetCursorPos(&mut cursor);
                        SetCapture(self.hwnd);
                    }
                    self.drag = Drag::Window { cursor, origin };
                }
            }
            Some(HitAction::Resize(dir)) => {
                let mut origin = RECT::default();
                let mut cursor = POINT::default();
                unsafe {
                    GetWindowRect(self.hwnd, &mut origin);
                    GetCursorPos(&mut cursor);
                    SetCapture(self.hwnd);
                }
                self.drag = Drag::Resize { dir, cursor, origin };
            }
            Some(HitAction::DragWindow) => {
                let mut origin = RECT::default();
                let mut cursor = POINT::default();
                unsafe {
                    GetWindowRect(self.hwnd, &mut origin);
                    GetCursorPos(&mut cursor);
                    SetCapture(self.hwnd);
                }
                self.drag = Drag::Window { cursor, origin };
            }
            Some(HitAction::Stage) => {
                if self.can_touch() {
                    self.start_touch(x, y, now);
                }
            }
            Some(HitAction::Block) => {}
            Some(other) => {
                if !double {
                    self.pressed = Some(other);
                    unsafe {
                        SetCapture(self.hwnd);
                    }
                }
            }
        }
        self.paint(now);
    }

    fn on_lbuttonup(&mut self, lparam: LPARAM, now: Instant) {
        let (x, y) = self.client_cursor(lparam);
        self.mouse = Some((x, y));
        if matches!(self.drag, Drag::Touch { .. }) {
            self.end_touch(false, x, y);
            self.paint(now);
            return;
        }
        match std::mem::replace(&mut self.drag, Drag::None) {
            Drag::Window { .. } | Drag::Resize { .. } => unsafe {
                ReleaseCapture();
            },
            Drag::Touch { .. } | Drag::None => {}
        }
        if let Some(pressed) = self.pressed.take() {
            let same = self.hit_at(x, y).map(|(a, _)| a == pressed).unwrap_or(false);
            if same {
                self.dispatch(pressed, now);
            }
            unsafe {
                ReleaseCapture();
            }
        }
        self.paint(now);
    }

    fn on_mousemove(&mut self, lparam: LPARAM, now: Instant) {
        let (x, y) = self.client_cursor(lparam);
        self.mouse = Some((x, y));
        if !self.tracking_leave {
            let mut tme = TRACKMOUSEEVENT {
                cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                dwFlags: TME_LEAVE,
                hwndTrack: self.hwnd,
                dwHoverTime: 0,
            };
            unsafe {
                TrackMouseEvent(&mut tme);
            }
            self.tracking_leave = true;
        }
        let (nx, ny) = self.touch_coords(x, y);
        match &mut self.drag {
            Drag::Touch {
                last_x,
                last_y,
                last_sent,
                pending,
            } => {
                *last_x = nx;
                *last_y = ny;
                if now.saturating_duration_since(*last_sent) >= TOUCH_INTERVAL {
                    *last_sent = now;
                    *pending = None;
                    self.send_pointer("move", nx, ny);
                } else {
                    *pending = Some((nx, ny));
                }
                self.sync_timer();
            }
            Drag::Window { cursor, origin } => {
                let mut cur = POINT::default();
                unsafe {
                    GetCursorPos(&mut cur);
                }
                let dx = cur.x - cursor.x;
                let dy = cur.y - cursor.y;
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        origin.left + dx,
                        origin.top + dy,
                        0,
                        0,
                        SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            Drag::Resize { dir, cursor, origin } => {
                let mut cur = POINT::default();
                unsafe {
                    GetCursorPos(&mut cur);
                }
                let dx = cur.x - cursor.x;
                let dy = cur.y - cursor.y;
                let rect = resize_aspect(*origin, *dir, dx, dy, aspect_of(*origin));
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        rect.left,
                        rect.top,
                        rect.right - rect.left,
                        rect.bottom - rect.top,
                        SWP_NOZORDER | SWP_NOACTIVATE,
                    );
                }
            }
            Drag::None => {
                self.paint(now);
            }
        }
    }

    fn on_wheel(&mut self, wparam: WPARAM, lparam: LPARAM, now: Instant) {
        if !self.state.wizard_open {
            return;
        }
        let sx = (lparam & 0xffff) as u16 as i16 as i32;
        let sy = ((lparam >> 16) & 0xffff) as u16 as i16 as i32;
        let (x, y) = self.screen_to_client(sx, sy);
        self.mouse = Some((x, y));
        let delta = ((wparam >> 16) & 0xffff) as u16 as i16 as f32;
        let max = self
            .output
            .as_ref()
            .map(|o| o.wizard_scroll_max)
            .unwrap_or(0.0)
            .max(0.0);
        let step = -(delta / 120.0) * 120.0;
        let before = self.state.wizard_scroll;
        self.state.wizard_scroll = (before + step).clamp(0.0, max);
        if (self.state.wizard_scroll - before).abs() > 0.01 {
            self.paint(now);
        }
    }

    fn on_keydown(&mut self, vk: u32, now: Instant) {
        if self.state.focus != FocusField::None {
            let ctrl = is_down(VK_CONTROL as i32);
            let alt = is_down(VK_MENU as i32);
            let win_key = is_down(VK_LWIN as i32) || is_down(VK_RWIN as i32);
            let field_shortcut = field_ctrl_shortcut(ctrl, alt, win_key);
            match vk {
                v if v == VK_BACK as u32 => {
                    if self.state.backspace(now) {
                        self.paint(now);
                    }
                }
                v if v == VK_DELETE as u32 => {
                    if self.state.delete_forward(now) {
                        self.paint(now);
                    }
                }
                v if v == VK_A as u32 && field_shortcut => {
                    if self.state.select_all(now) {
                        self.paint(now);
                    }
                }
                v if v == VK_V as u32 && field_shortcut => {
                    // Bound the clipboard read before state truncates to the
                    // 4096-character field cap, leaving headroom for stripped
                    // control characters.
                    let limit = state::MAX_FIELD_CHARS * 16;
                    if let Some(text) = win::clipboard_read_text_bounded(limit) {
                        if self.state.paste_text(&text, now) {
                            self.paint(now);
                        }
                    }
                }
                v if v == VK_ESCAPE as u32 => {
                    self.state.clear_focus();
                    self.paint(now);
                }
                _ => {}
            }
            return;
        }
        if vk == VK_ESCAPE as u32 && self.state.confirm_open {
            self.state.close_confirm();
            self.paint(now);
            return;
        }
        if vk == VK_ESCAPE as u32 && self.state.settings_open {
            if let Some(cmd) = settings_close_action(&mut self.state) {
                self.send(cmd);
            }
            self.paint(now);
            return;
        }
        if self.state.any_modal_open() {
            return;
        }
        if !(self.state.connected && self.state.media_running) {
            return;
        }
        let ctrl = is_down(VK_CONTROL as i32);
        let alt = is_down(VK_MENU as i32);
        let win_key = is_down(VK_LWIN as i32) || is_down(VK_RWIN as i32);
        let shift = is_down(VK_SHIFT as i32);
        if let Some((name, modifiers)) = remote_key_chord(vk, ctrl, alt, win_key, shift) {
            self.send(Command::RemoteKey {
                text: None,
                name: Some(name),
                modifiers,
            });
        }
    }

    fn on_char(&mut self, wparam: WPARAM, now: Instant) {
        let Some(ch) = char::from_u32(wparam as u32) else {
            return;
        };
        if self.state.focus != FocusField::None {
            if ch.is_control() {
                return;
            }
            if self.state.type_char(ch, now) {
                self.paint(now);
            }
            return;
        }
        if ch.is_control() {
            return;
        }
        if !self.streaming_input() {
            return;
        }
        let ctrl = is_down(VK_CONTROL as i32);
        let alt = is_down(VK_MENU as i32);
        let win_key = is_down(VK_LWIN as i32) || is_down(VK_RWIN as i32);
        let altgr = is_altgr(ctrl, alt, win_key);
        if (ctrl || alt || win_key) && !altgr {
            return;
        }
        if ch == ' ' {
            self.send(Command::RemoteKey {
                text: None,
                name: Some("space".to_string()),
                modifiers: Vec::new(),
            });
        } else {
            self.send(Command::RemoteKey {
                text: Some(ch.to_string()),
                name: None,
                modifiers: Vec::new(),
            });
        }
    }

    fn on_message(&mut self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        let now = Instant::now();
        match msg {
            WM_TIMER => {
                if wparam == TIMER_ID {
                    self.process_events(now);
                    if self.exit_requested {
                        self.quit();
                        return Some(0);
                    }
                    if self.closing {
                        if self.close_deadline.map(|d| now >= d).unwrap_or(false) {
                            self.quit();
                        }
                        return Some(0);
                    }
                    self.flush_touch(now);
                    for cmd in self.state.poll_scans(now) {
                        self.send(cmd);
                    }
                    let ticked = self.state.tick(now);
                    let video_changed = self.video.generation() != self.last_video_gen;
                    let animating = self
                        .output
                        .as_ref()
                        .map(|o| o.animating)
                        .unwrap_or(true);
                    if ticked || video_changed || animating {
                        self.paint(now);
                    } else {
                        self.sync_timer();
                    }
                    return Some(0);
                }
                None
            }
            WM_EVENT => {
                self.process_events(now);
                if self.exit_requested {
                    self.quit();
                    return Some(0);
                }
                self.paint(now);
                Some(0)
            }
            WM_SIZE => {
                let mut rect = RECT::default();
                if unsafe { GetClientRect(self.hwnd, &mut rect) } != 0 {
                    let w = (rect.right - rect.left).max(1) as u32;
                    let h = (rect.bottom - rect.top).max(1) as u32;
                    if self.ensure_size(w, h) {
                        self.paint(now);
                    }
                }
                Some(0)
            }
            WM_DPICHANGED => {
                let suggested = lparam as *const RECT;
                if !suggested.is_null() {
                    let suggested = unsafe { *suggested };
                    let aspect = {
                        let mut current = RECT::default();
                        if unsafe { GetWindowRect(self.hwnd, &mut current) } != 0 {
                            aspect_of(current)
                        } else {
                            aspect_of(suggested)
                        }
                    };
                    let monitor = unsafe { MonitorFromRect(&suggested, MONITOR_DEFAULTTONEAREST) };
                    let work = monitor_work(monitor).unwrap_or(suggested);
                    let fitted = if self.maximized {
                        fit_work_aspect(work, aspect)
                    } else {
                        constrain_aspect_rect(suggested, work, aspect)
                    };
                    self.set_window_rect(fitted);
                }
                Some(0)
            }
            WM_DISPLAYCHANGE => {
                self.refit_for_display();
                Some(0)
            }
            WM_SETTINGCHANGE => {
                if wparam == SPI_SETWORKAREA as usize {
                    self.refit_for_display();
                }
                Some(0)
            }
            WM_PAINT => {
                unsafe {
                    let mut ps: windows_sys::Win32::Graphics::Gdi::PAINTSTRUCT =
                        std::mem::zeroed();
                    windows_sys::Win32::Graphics::Gdi::BeginPaint(self.hwnd, &mut ps);
                    windows_sys::Win32::Graphics::Gdi::EndPaint(self.hwnd, &ps);
                }
                Some(0)
            }
            WM_ERASEBKGND => Some(1),
            WM_MOUSEMOVE => {
                self.on_mousemove(lparam, now);
                Some(0)
            }
            WM_MOUSELEAVE => {
                self.tracking_leave = false;
                if !matches!(self.drag, Drag::Touch { .. }) {
                    self.mouse = None;
                    self.paint(now);
                }
                Some(0)
            }
            WM_LBUTTONDOWN => {
                self.on_lbuttondown(lparam, now, false);
                Some(0)
            }
            WM_LBUTTONDBLCLK => {
                self.on_lbuttondown(lparam, now, true);
                Some(0)
            }
            WM_LBUTTONUP => {
                self.on_lbuttonup(lparam, now);
                Some(0)
            }
            WM_RBUTTONUP => {
                let (x, y) = self.client_cursor(lparam);
                if let Some((HitAction::Stage, _)) = self.hit_at(x, y) {
                    if self.state.connected
                        && self.state.media_running
                        && !self.state.any_modal_open()
                    {
                        self.send(Command::RemoteButton {
                            name: "home".to_string(),
                        });
                    }
                }
                Some(0)
            }
            WM_CAPTURECHANGED => {
                self.cancel_drag();
                Some(0)
            }
            WM_KILLFOCUS => {
                self.cancel_drag();
                if self.state.focus != FocusField::None {
                    self.state.clear_focus();
                    self.paint(now);
                }
                Some(0)
            }
            WM_MOUSEWHEEL => {
                self.on_wheel(wparam, lparam, now);
                Some(0)
            }
            WM_KEYDOWN => {
                self.on_keydown(wparam as u32, now);
                Some(0)
            }
            WM_CHAR => {
                self.on_char(wparam, now);
                Some(0)
            }
            WM_SETCURSOR => {
                let hit_test = (lparam & 0xffff) as u32;
                if hit_test == HTCLIENT {
                    self.refresh_cursor();
                    return Some(1);
                }
                None
            }
            WM_QUERYENDSESSION => Some(1),
            WM_ENDSESSION => {
                if wparam != 0 {
                    self.finish_for_session_end();
                }
                Some(0)
            }
            WM_DROPFILES => {
                let hdrop = wparam as HDROP;
                if drop_is_ignored(self.closing, self.state.any_modal_open()) {
                    // Closing teardown or a modal wizard/settings/cable/confirm
                    // sheet owns the stage; ignore drops instead of starting an
                    // upload that would fail against a non-active session or
                    // steal focus behind the modal.
                    unsafe {
                        DragFinish(hdrop);
                    }
                    return Some(0);
                }
                let mut paths = Vec::new();
                let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
                let total = count as usize;
                for i in 0..count.min(MAX_DROP_PATHS as u32) {
                    let len = unsafe { DragQueryFileW(hdrop, i, null_mut(), 0) };
                    if len == 0 {
                        continue;
                    }
                    let mut buf = vec![0u16; len as usize + 1];
                    let wrote = unsafe {
                        DragQueryFileW(hdrop, i, buf.as_mut_ptr(), buf.len() as u32)
                    };
                    if wrote > 0 {
                        paths.push(String::from_utf16_lossy(&buf[..wrote as usize]));
                    }
                }
                unsafe {
                    DragFinish(hdrop);
                }
                if let Some(warning) = drop_overflow_warning(total) {
                    self.state.toast(&warning, ToastKind::Warn, now);
                    self.paint(now);
                }
                if !paths.is_empty() {
                    self.send(Command::UploadFiles { paths });
                }
                Some(0)
            }
            WM_CLOSE => {
                self.request_close();
                Some(0)
            }
            _ => None,
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_NCCREATE {
        let cs = lparam as *const CREATESTRUCTW;
        if !cs.is_null() {
            let shell = (*cs).lpCreateParams as *mut Shell;
            if !shell.is_null() {
                SetWindowLongPtrW(hwnd, GWLP_USERDATA, shell as isize);
                (*shell).hwnd = hwnd;
            }
        }
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut Shell;
    if ptr.is_null() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    let shell = &mut *ptr;
    match shell.on_message(msg, wparam, lparam) {
        Some(result) => result,
        None => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn is_down(vk: i32) -> bool {
    unsafe { (GetKeyState(vk) as u16 & 0x8000) != 0 }
}

/// Non-character keys that map to a named HID usage on their own.
fn named_key(vk: u32) -> Option<&'static str> {
    Some(match vk {
        v if v == VK_RETURN as u32 => "enter",
        v if v == VK_BACK as u32 => "backspace",
        v if v == VK_DELETE as u32 => "delete",
        v if v == VK_ESCAPE as u32 => "esc",
        v if v == VK_TAB as u32 => "tab",
        v if v == VK_UP as u32 => "up",
        v if v == VK_DOWN as u32 => "down",
        v if v == VK_LEFT as u32 => "left",
        v if v == VK_RIGHT as u32 => "right",
        v if v == VK_HOME as u32 => "home",
        v if v == VK_END as u32 => "end",
        v if v == VK_PRIOR as u32 => "pageup",
        v if v == VK_NEXT as u32 => "pagedown",
        _ => return None,
    })
}

/// Key part of a shortcut chord. Letters and digits arrive as their ASCII
/// virtual-key codes on Windows; OEM punctuation and numpad keys map to the
/// same printable characters accepted by `input::parse_key`, and named keys
/// reuse `named_key`.
fn shortcut_key(vk: u32) -> Option<String> {
    match vk {
        0x41..=0x5A => Some(((vk as u8) as char).to_ascii_lowercase().to_string()),
        0x30..=0x39 => Some(((vk as u8) as char).to_string()),
        0x20 => Some("space".to_string()),
        // US-layout OEM keys: ; = , - . / ` [ \ ] '
        0xBA => Some(";".to_string()),
        0xBB => Some("=".to_string()),
        0xBC => Some(",".to_string()),
        0xBD => Some("-".to_string()),
        0xBE => Some(".".to_string()),
        0xBF => Some("/".to_string()),
        0xC0 => Some("`".to_string()),
        0xDB => Some("[".to_string()),
        0xDC => Some("\\".to_string()),
        0xDD => Some("]".to_string()),
        0xDE => Some("'".to_string()),
        // VK_OEM_102 (the extra ISO key beside left Shift) is backslash on
        // the common US/ISO layout used by the rest of this map.
        0xE2 => Some("\\".to_string()),
        // Numpad digits and operators.
        0x60..=0x69 => Some(((b'0' + (vk - 0x60) as u8) as char).to_string()),
        0x6A => Some("*".to_string()),
        0x6B => Some("+".to_string()),
        0x6C => Some(",".to_string()),
        0x6D => Some("-".to_string()),
        0x6E => Some(".".to_string()),
        0x6F => Some("/".to_string()),
        other => named_key(other).map(str::to_string),
    }
}

/// On Windows AltGr arrives as Ctrl+Alt without Win. Many keyboard layouts use
/// it to produce characters through WM_CHAR, so it must never be treated as a
/// Ctrl/Win shortcut chord.
fn is_altgr(ctrl: bool, alt: bool, win_key: bool) -> bool {
    ctrl && alt && !win_key
}

/// True when Ctrl is a shortcut modifier for the focused text field (Ctrl+A
/// select all, Ctrl+V paste). AltGr combinations stay text input so layout
/// characters such as `@` reach the field instead of pasting the clipboard.
fn field_ctrl_shortcut(ctrl: bool, alt: bool, win_key: bool) -> bool {
    ctrl && !is_altgr(ctrl, alt, win_key)
}

/// Resolves a non-text key press into the remote key name and modifiers.
/// Modifier chords become shortcuts (Ctrl/Win -> Command), while plain named
/// keys still carry Shift so Shift+Tab, Shift+Arrow, Shift+Home/End and
/// Shift+Delete reach iOS with the same selection behavior as a hardware
/// keyboard. AltGr (Ctrl+Alt without Win) is left to WM_CHAR for characters.
fn remote_key_chord(
    vk: u32,
    ctrl: bool,
    alt: bool,
    win_key: bool,
    shift: bool,
) -> Option<(String, Vec<String>)> {
    let altgr = is_altgr(ctrl, alt, win_key);
    if (ctrl || alt || win_key) && !altgr {
        let name = shortcut_key(vk)?;
        let mut modifiers = Vec::new();
        if ctrl || win_key {
            // iOS hardware keyboards use Command for select all / copy /
            // paste / cut / undo, while Windows users press Ctrl (or Win).
            modifiers.push("cmd".to_string());
        }
        if alt {
            modifiers.push("alt".to_string());
        }
        if shift {
            modifiers.push("shift".to_string());
        }
        Some((name, modifiers))
    } else {
        let name = named_key(vk)?;
        let mut modifiers = Vec::new();
        if shift {
            modifiers.push("shift".to_string());
        }
        Some((name.to_string(), modifiers))
    }
}

/// A click on a focusable field keeps focus until its action runs; every
/// other click (buttons, stage, title bar, modal backdrop) blurs it.
fn click_keeps_field_focus(action: Option<&HitAction>) -> bool {
    matches!(
        action,
        Some(HitAction::Focus(_)) | Some(HitAction::SettingsRow(SettingsRowKind::Cred))
    )
}

/// Drops are ignored during close teardown and while a modal owns the stage.
fn drop_is_ignored(closing: bool, modal_open: bool) -> bool {
    closing || modal_open
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

const EVENT_QUEUE_CAP: usize = 4096;

/// Lifecycle/terminal events that must survive a flood of progress or
/// clipboard traffic. Dropping one of these wedges modals or misses a final
/// state transition.
fn is_critical_event(name: &str) -> bool {
    matches!(
        name,
        "exit"
            | "init_state"
            | "pair_done"
            | "pair_error"
            | "wizard_ready"
            | "wizard_error"
            | "wizard_done"
            | "wizard_prepare_error"
            | "disconnected"
            | "connection_error"
            | "cable_detected"
            | "cable_gone"
            | "usb_presence"
            | "settings_updated"
            | "tailscale_error"
            | "usb_error"
    )
}

/// Bounded event queue that drops the oldest non-critical event first. If the
/// queue is somehow all critical, the oldest is dropped to keep the cap hard.
fn enqueue_event(q: &mut Vec<(String, Value)>, name: &str, payload: Value, cap: usize) {
    if q.len() >= cap {
        if let Some(pos) = q.iter().position(|(n, _)| !is_critical_event(n)) {
            q.remove(pos);
        } else {
            q.remove(0);
        }
        tracing::warn!(event = name, cap, "UI event queue full; dropped oldest event");
    }
    q.push((name.to_string(), payload));
}

fn make_emit(events: Arc<Mutex<Vec<(String, Value)>>>, hwnd: Arc<AtomicIsize>) -> Emit {
    Arc::new(move |name: &str, payload: Value| {
        if let Ok(mut q) = events.lock() {
            enqueue_event(&mut q, name, payload, EVENT_QUEUE_CAP);
        }
        let h = hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                PostMessageW(h as HWND, WM_EVENT, 0, 0);
            }
        }
    })
}

/// Closing the settings sheet from the rail toggle, the close button or
/// Escape. A dirty credential is sent for saving and the sheet stays open
/// until `settings_updated` confirms (or a validation error keeps it open);
/// an unchanged field closes locally right away. Returns the command to send.
fn settings_close_action(state: &mut UiState) -> Option<Command> {
    if state.settings_credential_dirty() {
        if state.settings_secret_pending.as_deref() == Some(state.settings_secret.as_str()) {
            return None;
        }
        state.settings_secret_pending = Some(state.settings_secret.clone());
        Some(Command::SetUnlockSecret {
            secret: state.settings_secret.clone(),
        })
    } else {
        state.close_settings();
        None
    }
}

/// Warning shown when one drop exceeds `MAX_DROP_PATHS`; `None` for normal
/// drops so they stay silent.
fn drop_overflow_warning(total: usize) -> Option<String> {
    (total > MAX_DROP_PATHS).then(|| {
        format!(
            "Terlalu banyak file ({total}); hanya {MAX_DROP_PATHS} file pertama yang dikirim."
        )
    })
}

const START_ASPECT: f64 = 2.0 / 3.0;

fn aspect_of(rect: RECT) -> f64 {
    let w = (rect.right - rect.left).max(1) as f64;
    let h = (rect.bottom - rect.top).max(1) as f64;
    (w / h).clamp(0.2, 5.0)
}

fn monitor_work(monitor: HMONITOR) -> Option<RECT> {
    if monitor.is_null() {
        return None;
    }
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    if unsafe { GetMonitorInfoW(monitor, &mut mi) } == 0 {
        return None;
    }
    Some(mi.rcWork)
}

fn monitor_work_for_window(hwnd: HWND) -> Option<RECT> {
    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    monitor_work(monitor)
}

/// Keeps a window's requested height, derives its width from the locked
/// aspect ratio, shrinks it when the work area is smaller, enforces the
/// minimum size when the work area allows it, and moves it fully inside the
/// work area instead of leaving it off-screen after monitor/dock changes.
fn constrain_aspect_rect(rect: RECT, work: RECT, aspect: f64) -> RECT {
    let aspect = aspect.clamp(0.2, 5.0);
    let work_w = (work.right - work.left).max(1) as f64;
    let work_h = (work.bottom - work.top).max(1) as f64;
    let mut h = ((rect.bottom - rect.top).max(1) as f64).min(work_h);
    let mut w = h * aspect;
    if w > work_w {
        w = work_w;
        h = w / aspect;
    }
    let min_w = (MIN_W as f64).max((MIN_H as f64) * aspect);
    let min_h = min_w / aspect;
    if w < min_w && min_w <= work_w && min_h <= work_h {
        w = min_w;
        h = min_h;
    }
    let w = w.round().max(1.0) as i32;
    let h = h.round().max(1.0) as i32;
    let max_left = (work.right - w).max(work.left);
    let max_top = (work.bottom - h).max(work.top);
    let left = rect.left.clamp(work.left, max_left);
    let top = rect.top.clamp(work.top, max_top);
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

/// Fits a window with the given aspect ratio into the work area, using its
/// full height and deriving the width (or the width when the work area is
/// narrower than that). Keeps the taskbar and any dock untouched.
fn fit_work_aspect(work: RECT, aspect: f64) -> RECT {
    let aspect = aspect.clamp(0.2, 5.0);
    let work_w = (work.right - work.left).max(1) as f64;
    let work_h = (work.bottom - work.top).max(1) as f64;
    let mut h = work_h;
    let mut w = (h * aspect).round();
    if w > work_w {
        w = work_w;
        h = (w / aspect).round().min(work_h);
    }
    let w = w.max(1.0) as i32;
    let h = h.max(1.0) as i32;
    let x = work.left + ((work.right - work.left) - w) / 2;
    let y = work.top + ((work.bottom - work.top) - h) / 2;
    RECT {
        left: x,
        top: y,
        right: x + w,
        bottom: y + h,
    }
}

/// Aspect-locked resize from the window edges and corners. The opposite edge
/// or corner stays fixed, edges center the orthogonal axis, and the minimum
/// size is enforced without distorting the ratio.
fn resize_aspect(origin: RECT, dir: ResizeDir, dx: i32, dy: i32, aspect: f64) -> RECT {
    let aspect = aspect.clamp(0.2, 5.0);
    let ow = (origin.right - origin.left).max(1) as f64;
    let oh = (origin.bottom - origin.top).max(1) as f64;
    let min_w = MIN_W as f64;
    let min_h = MIN_H as f64;
    let wants_w = matches!(dir, ResizeDir::E | ResizeDir::W);
    let wants_h = matches!(dir, ResizeDir::N | ResizeDir::S);
    let west = matches!(dir, ResizeDir::W | ResizeDir::NW | ResizeDir::SW);
    let east = matches!(dir, ResizeDir::E | ResizeDir::NE | ResizeDir::SE);
    let north = matches!(dir, ResizeDir::N | ResizeDir::NW | ResizeDir::NE);
    let south = matches!(dir, ResizeDir::S | ResizeDir::SW | ResizeDir::SE);
    let candidate_w = ow + if east { dx as f64 } else { -dx as f64 };
    let candidate_h = oh + if south { dy as f64 } else { -dy as f64 };
    let mut w;
    let mut h;
    if wants_w {
        w = candidate_w;
        h = w / aspect;
    } else if wants_h {
        h = candidate_h;
        w = h * aspect;
    } else {
        let scale_w = (candidate_w / ow - 1.0).abs();
        let scale_h = (candidate_h / oh - 1.0).abs();
        if scale_w >= scale_h {
            w = candidate_w;
            h = w / aspect;
        } else {
            h = candidate_h;
            w = h * aspect;
        }
    }
    // Both minimum dimensions must hold at the current ratio.
    let floor_w = min_w.max(min_h * aspect);
    if w < floor_w {
        w = floor_w;
        h = w / aspect;
    }
    if h * aspect < floor_w {
        h = floor_w / aspect;
        w = h * aspect;
    }
    let w = w.round().max(1.0) as i32;
    let h = h.round().max(1.0) as i32;
    let left = if west {
        origin.right - w
    } else if east {
        origin.left
    } else {
        let cx = origin.left + (origin.right - origin.left) / 2;
        cx - w / 2
    };
    let top = if north {
        origin.bottom - h
    } else if south {
        origin.top
    } else {
        let cy = origin.top + (origin.bottom - origin.top) / 2;
        cy - h / 2
    };
    RECT {
        left,
        top,
        right: left + w,
        bottom: top + h,
    }
}

fn initial_rect() -> (i32, i32, i32, i32) {
    let mut work = RECT::default();
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_GETWORKAREA,
            0,
            &mut work as *mut RECT as *mut c_void,
            0,
        )
    };
    if ok == 0 || work.right <= work.left || work.bottom <= work.top {
        let sw = unsafe { GetSystemMetrics(SM_CXSCREEN) }.max(1280);
        let sh = unsafe { GetSystemMetrics(SM_CYSCREEN) }.max(720);
        work = RECT {
            left: 0,
            top: 0,
            right: sw,
            bottom: sh,
        };
    }
    let rect = fit_work_aspect(work, START_ASPECT);
    (
        rect.left,
        rect.top,
        rect.right - rect.left,
        rect.bottom - rect.top,
    )
}

fn fatal(message: &str) -> ! {
    win::message_box_error("iFluent Remote", message);
    std::process::exit(1);
}

/// Runs the UI until the window closes and the engine has finished teardown.
pub fn run(
    _paths: crate::paths::AppPaths,
    runtime: Runtime,
    video: VideoBus,
    config: Arc<ConfigStore>,
    vault: Arc<Vault>,
    no_tail: bool,
) -> ! {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let hwnd_slot = Arc::new(AtomicIsize::new(0));
    let emit = make_emit(events.clone(), hwnd_slot.clone());
    let emit_for_deps = emit.clone();
    let (engine, cmd_tx, cmd_rx) = Engine::new(
        config,
        vault,
        video.clone(),
        emit,
        crate::device::sending_host(),
        no_tail,
    );
    runtime.spawn(engine.run(cmd_rx));

    let hinstance = unsafe { GetModuleHandleW(null()) };
    let class_name = wide("iFluentRemoteGlass");
    let title = wide("iFluent Remote");
    let wnd_class = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style: CS_DBLCLKS,
        lpfnWndProc: Some(wnd_proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: null_mut(),
        hCursor: unsafe { LoadCursorW(null_mut(), IDC_ARROW) },
        hbrBackground: null_mut(),
        lpszMenuName: null(),
        lpszClassName: class_name.as_ptr(),
        hIconSm: null_mut(),
    };
    if unsafe { RegisterClassExW(&wnd_class) } == 0 {
        let err = unsafe { GetLastError() };
        // ERROR_CLASS_ALREADY_EXISTS = 1410 is harmless on a warm restart.
        if err != 1410 {
            fatal(&format!("Kelas jendela tidak bisa didaftarkan (kode {err})."));
        }
    }

    let cursors = unsafe { Cursors::load() };
    let (x, y, w, h) = initial_rect();
    let now = Instant::now();
    let mut shell = Box::new(Shell {
        hwnd: null_mut(),
        cmd_tx,
        events,
        video,
        state: UiState::default(),
        renderer: Renderer::new(),
        pixmap: Pixmap::new(1, 1).unwrap_or_else(|| fatal("Pixmap tidak bisa dibuat.")),
        gdi: None,
        output: None,
        last_video_gen: 0,
        maximized: false,
        saved_rect: None,
        mouse: None,
        tracking_leave: false,
        pressed: None,
        drag: Drag::None,
        cursors,
        timer_on: false,
        closing: false,
        close_deadline: None,
        exit_requested: false,
    });
    let shell_ptr: *mut Shell = &mut *shell;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_LAYERED,
            class_name.as_ptr(),
            title.as_ptr(),
            WS_POPUP | WS_MINIMIZEBOX,
            x,
            y,
            w,
            h,
            null_mut(),
            null_mut(),
            hinstance,
            shell_ptr as *const c_void,
        )
    };
    if hwnd.is_null() {
        fatal("Jendela aplikasi tidak bisa dibuat.");
    }
    shell.hwnd = hwnd;
    unsafe {
        // WS_EX_ACCEPTFILES: Explorer drops arrive as WM_DROPFILES.
        DragAcceptFiles(hwnd, 1);
    }
    hwnd_slot.store(hwnd as isize, Ordering::Release);
    let _leak = Box::into_raw(shell);
    let shell: &mut Shell = unsafe { &mut *shell_ptr };

    // WM_SIZE during CreateWindowExW may have already allocated the surface;
    // in that case ensure_size is a no-op and only the presence check matters.
    shell.ensure_size(w as u32, h as u32);
    if shell.gdi.is_none() {
        fatal("Permukaan gambar tidak bisa dialokasikan.");
    }
    shell.paint(now);
    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        SetForegroundWindow(hwnd);
        SetFocus(hwnd);
    }
    shell.send(Command::Ready);
    // First-launch dependency bootstrap runs off the UI thread once the
    // window can receive events: winget installs Apple Mobile Device Support
    // and Tailscale only when either is missing, and failures surface as a
    // warning notice instead of staying only in the log file.
    crate::deps::spawn_auto_install(no_tail, move |failed| {
        if let Some(message) = crate::deps::failure_notice(&failed) {
            emit_for_deps("notice", serde_json::json!({ "kind": "warning", "message": message }));
        }
    });

    let mut msg: MSG = unsafe { std::mem::zeroed() };
    loop {
        let ret = unsafe { GetMessageW(&mut msg, null_mut(), 0, 0) };
        if ret <= 0 {
            break;
        }
        unsafe {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
    tracing::info!("UI loop ended, exiting");
    std::process::exit(0);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32, top: i32, w: i32, h: i32) -> RECT {
        RECT {
            left,
            top,
            right: left + w,
            bottom: top + h,
        }
    }

    fn size(r: RECT) -> (i32, i32) {
        (r.right - r.left, r.bottom - r.top)
    }

    #[test]
    fn initial_rect_uses_full_work_height_and_keeps_aspect() {
        let work = rect(0, 0, 1920, 1040);
        let r = fit_work_aspect(work, START_ASPECT);
        assert_eq!(size(r), (693, 1040));
        assert_eq!((r.left, r.top), (613, 0));
        // Narrow work area: width caps and height shrinks to keep the ratio.
        let narrow = rect(100, 40, 500, 1040);
        let r = fit_work_aspect(narrow, START_ASPECT);
        assert_eq!(size(r), (500, 750));
        assert_eq!((r.left, r.top), (100, 185));
    }

    #[test]
    fn resize_aspect_anchors_opposite_edges_and_corners() {
        let origin = rect(100, 100, 600, 900);
        let aspect = aspect_of(origin);
        // East: left fixed, vertical center fixed, width drives height.
        let e = resize_aspect(origin, ResizeDir::E, 30, 0, aspect);
        assert_eq!((e.left, e.top), (100, 78));
        assert_eq!(size(e), (630, 945));
        // West: right fixed.
        let w = resize_aspect(origin, ResizeDir::W, -30, 0, aspect);
        assert_eq!((w.right, w.top), (700, 78));
        assert_eq!(size(w), (630, 945));
        // South: top fixed, horizontal center fixed.
        let s = resize_aspect(origin, ResizeDir::S, 0, 30, aspect);
        assert_eq!((s.left, s.top), (90, 100));
        assert_eq!(size(s), (620, 930));
        // North: bottom fixed.
        let n = resize_aspect(origin, ResizeDir::N, 0, -30, aspect);
        assert_eq!((n.left, n.bottom), (90, 1000));
        assert_eq!(size(n), (620, 930));
        // South-east: width delta dominates, opposite corner stays.
        let se = resize_aspect(origin, ResizeDir::SE, 30, 15, aspect);
        assert_eq!((se.left, se.top), (100, 100));
        assert_eq!(size(se), (630, 945));
        // North-west: bottom-right stays.
        let nw = resize_aspect(origin, ResizeDir::NW, -30, -15, aspect);
        assert_eq!((nw.right, nw.bottom), (700, 1000));
        assert_eq!(size(nw), (630, 945));
        // Minimum size preserves the ratio without distorting it.
        let tiny = resize_aspect(origin, ResizeDir::SE, -590, -890, aspect);
        assert_eq!(size(tiny), (480, 720));
        // Every edge keeps a 2:3 ratio within rounding.
        for (dir, dx, dy) in [
            (ResizeDir::E, 77, 0),
            (ResizeDir::W, 77, 0),
            (ResizeDir::N, 0, 61),
            (ResizeDir::S, 0, 61),
            (ResizeDir::NE, 40, -20),
            (ResizeDir::SW, -25, 33),
        ] {
            let r = resize_aspect(origin, dir, dx, dy, aspect);
            let (rw, rh) = size(r);
            assert!((rw as f64 / rh as f64 - aspect).abs() < 0.002);
        }
    }

    #[test]
    fn closing_settings_saves_a_dirty_credential_and_otherwise_closes_locally() {
        let now = std::time::Instant::now();
        let mut state = UiState::default();
        state.open_settings();
        state.settings.unlock_secret = "1234".into();
        state.sync_settings_credential();
        // Unchanged: close immediately, no command.
        assert!(settings_close_action(&mut state).is_none());
        assert!(!state.settings_open);

        // Dirty: send the edited credential and leave the sheet open for the
        // engine's settings_updated / validation error reply.
        state.open_settings();
        state.settings_secret = "hunter2".into();
        let cmd = settings_close_action(&mut state).expect("dirty field must save");
        assert!(state.settings_open);
        match cmd {
            Command::SetUnlockSecret { secret } => assert_eq!(secret, "hunter2"),
            other => panic!("unexpected command: {other:?}"),
        }
        // Clearing the stored credential is also a dirty edit.
        state.settings_secret.clear();
        assert!(matches!(
            settings_close_action(&mut state),
            Some(Command::SetUnlockSecret { secret }) if secret.is_empty()
        ));
        // Repeating the close action while the same value is pending must not
        // enqueue a duplicate save.
        assert!(settings_close_action(&mut state).is_none());
        // settings_updated confirms the save and clears the dirty flag.
        state.on_engine_event(
            "settings_updated",
            &serde_json::json!({ "hasUnlock": false, "unlockSecret": "" }),
            now,
        );
        assert!(!state.settings_open);
        assert!(!state.settings_credential_dirty());
    }

    #[test]
    fn event_queue_drops_oldest_non_critical_and_keeps_critical() {
        let mut q: Vec<(String, serde_json::Value)> = Vec::new();
        let cap = 4;
        enqueue_event(&mut q, "init_state", serde_json::json!({}), cap);
        for i in 0..6 {
            enqueue_event(&mut q, "clipboard", serde_json::json!({ "n": i }), cap);
        }
        assert_eq!(q.len(), cap);
        assert_eq!(q[0].0, "init_state", "critical lifecycle event survives");
        assert_eq!(q[1].1["n"], 3, "oldest non-critical traffic dropped first");
        enqueue_event(&mut q, "exit", serde_json::json!({}), cap);
        assert_eq!(q.len(), cap);
        assert!(q.iter().any(|(n, _)| n == "init_state"));
        assert!(q.iter().any(|(n, _)| n == "exit"));
    }

    #[test]
    fn drop_overflow_warning_only_triggers_past_the_cap() {
        assert!(drop_overflow_warning(0).is_none());
        assert!(drop_overflow_warning(MAX_DROP_PATHS).is_none());
        let warning = drop_overflow_warning(MAX_DROP_PATHS + 1).expect("overflow is reported");
        assert!(warning.contains(&(MAX_DROP_PATHS + 1).to_string()));
        assert!(warning.contains(&MAX_DROP_PATHS.to_string()));
    }

    #[test]
    fn maximize_fits_work_area_without_covering_taskbar() {
        let work = rect(0, 0, 1600, 1000);
        let r = fit_work_aspect(work, START_ASPECT);
        assert_eq!(size(r), (667, 1000));
        assert_eq!((r.left, r.top), (466, 0));
        assert!(r.bottom <= work.bottom && r.right <= work.right);
        // Landscape aspect uses full height and keeps ratio too.
        let landscape = fit_work_aspect(work, 16.0 / 9.0);
        assert_eq!(size(landscape), (1600, 900));
        assert_eq!((landscape.left, landscape.top), (0, 50));
    }

    #[test]
    fn shortcut_punctuation_and_numpad_map_to_real_hid_usages() {
        for vk in [
            0xBA, 0xBB, 0xBC, 0xBD, 0xBE, 0xBF, 0xC0, 0xDB, 0xDC, 0xDD, 0xDE, 0xE2, 0x60,
            0x61, 0x62, 0x63, 0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D,
            0x6E, 0x6F,
        ] {
            let name = shortcut_key(vk).unwrap_or_else(|| panic!("vk {vk:#x} should map"));
            assert!(
                crate::input::parse_key(&name).is_some(),
                "vk {vk:#x} -> {name} must resolve to a HID usage"
            );
        }
        assert_eq!(
            remote_key_chord(0xBA, true, false, false, false),
            Some((";".to_string(), vec!["cmd".to_string()]))
        );
        assert_eq!(
            remote_key_chord(0xBB, true, false, false, true),
            Some((
                "=".to_string(),
                vec!["cmd".to_string(), "shift".to_string()]
            ))
        );
        assert_eq!(
            remote_key_chord(0x6D, true, false, false, false),
            Some(("-".to_string(), vec!["cmd".to_string()]))
        );
        assert_eq!(remote_key_chord(0x6D, false, false, false, false), None);
    }

    #[test]
    fn display_changes_keep_window_inside_work_area_and_aspect_ratio() {
        let work = rect(0, 0, 1366, 728);
        // A window wider/taller than the work area shrinks preserving 2:3.
        let oversized = rect(100, 100, 900, 1350);
        let fitted = constrain_aspect_rect(oversized, work, aspect_of(oversized));
        assert_eq!(size(fitted), (485, 728));
        assert!(fitted.left >= work.left && fitted.right <= work.right);
        assert!(fitted.top >= work.top && fitted.bottom <= work.bottom);
        // An off-screen window shrinks to the work height and returns fully
        // inside the new monitor while keeping its aspect ratio.
        let offscreen = rect(1800, -50, 600, 900);
        let fitted = constrain_aspect_rect(offscreen, work, aspect_of(offscreen));
        assert_eq!(size(fitted), (485, 728));
        assert_eq!((fitted.left, fitted.top, fitted.right, fitted.bottom), (881, 0, 1366, 728));
        // Shrinking below the minimum grows back to 480x720 when work allows.
        let tiny = rect(10, 10, 100, 150);
        let fitted = constrain_aspect_rect(tiny, work, aspect_of(tiny));
        assert_eq!(size(fitted), (480, 720));
        // A work area too small for the minimum still caps a larger window to
        // the work area instead of overflowing it.
        let small_work = rect(0, 0, 320, 480);
        let fitted = constrain_aspect_rect(oversized, small_work, aspect_of(oversized));
        assert_eq!(size(fitted), (320, 480));
    }

    #[test]
    fn remote_key_chord_preserves_shift_and_maps_shortcuts() {
        assert_eq!(
            remote_key_chord(VK_TAB as u32, false, false, false, true),
            Some(("tab".to_string(), vec!["shift".to_string()]))
        );
        assert_eq!(
            remote_key_chord(VK_LEFT as u32, false, false, false, true),
            Some(("left".to_string(), vec!["shift".to_string()]))
        );
        assert_eq!(
            remote_key_chord(VK_TAB as u32, false, false, false, false),
            Some(("tab".to_string(), Vec::new()))
        );
        assert_eq!(
            remote_key_chord(0x5A, true, false, false, true),
            Some((
                "z".to_string(),
                vec!["cmd".to_string(), "shift".to_string()]
            ))
        );
        // AltGr does not become a shortcut chord.
        assert_eq!(
            remote_key_chord(VK_RETURN as u32, true, true, false, false),
            Some(("enter".to_string(), Vec::new()))
        );
        assert_eq!(remote_key_chord(0x5A, true, true, false, false), None);
        // Bare letters are typed through WM_CHAR, not as named keys.
        assert_eq!(remote_key_chord(0x41, false, false, false, false), None);
    }

    #[test]
    fn altgr_is_not_a_field_or_remote_shortcut() {
        assert!(!is_altgr(false, false, false));
        assert!(!is_altgr(true, false, false));
        assert!(is_altgr(true, true, false));
        assert!(!is_altgr(true, true, true));
        assert!(field_ctrl_shortcut(true, false, false));
        assert!(!field_ctrl_shortcut(true, true, false));
        assert!(field_ctrl_shortcut(true, true, true));
        assert!(!field_ctrl_shortcut(false, false, false));
    }

    #[test]
    fn clicks_outside_fields_blur_but_field_hits_keep_focus() {
        assert!(click_keeps_field_focus(Some(&HitAction::Focus(
            FocusField::Cred
        ))));
        assert!(click_keeps_field_focus(Some(&HitAction::SettingsRow(
            SettingsRowKind::Cred
        ))));
        assert!(!click_keeps_field_focus(Some(&HitAction::Stage)));
        assert!(!click_keeps_field_focus(Some(&HitAction::Block)));
        assert!(!click_keeps_field_focus(None));
    }

    #[test]
    fn drops_are_ignored_while_closing_or_modal() {
        assert!(drop_is_ignored(true, false));
        assert!(drop_is_ignored(false, true));
        assert!(!drop_is_ignored(false, false));
    }
}
