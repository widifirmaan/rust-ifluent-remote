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
    MonitorFromWindow, ReleaseDC, ScreenToClient, SelectObject, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, BLENDFUNCTION, DIB_RGB_COLORS, HDC, HGDIOBJ, MONITORINFO, MONITOR_DEFAULTTONEAREST,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::WM_MOUSELEAVE;
use windows_sys::Win32::UI::Shell::{DragAcceptFiles, DragFinish, DragQueryFileW, HDROP};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, VK_BACK, VK_CONTROL,
    VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR,
    VK_RETURN, VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP, TME_LEAVE, TRACKMOUSEEVENT,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetClientRect, GetCursorPos,
    GetMessageW, GetSystemMetrics, GetWindowLongPtrW, GetWindowRect, KillTimer, LoadCursorW,
    PostMessageW, PostQuitMessage, RegisterClassExW, SetCursor, SetForegroundWindow, SetTimer,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, SystemParametersInfoW, TranslateMessage,
    UpdateLayeredWindow, CS_DBLCLKS,
    CREATESTRUCTW, GWLP_USERDATA, HTCLIENT, HWND_TOP, IDC_ARROW, IDC_HAND, IDC_IBEAM, IDC_SIZEALL,
    IDC_SIZENESW, IDC_SIZENS, IDC_SIZENWSE, IDC_SIZEWE, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SPI_GETWORKAREA,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER, SW_HIDE,
    SW_MINIMIZE, SW_SHOW, ULW_ALPHA, WM_APP, WM_CAPTURECHANGED, WM_CHAR, WM_CLOSE,
    WM_ERASEBKGND, WM_KEYDOWN, WM_KILLFOCUS, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP,
    WM_DROPFILES, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCCREATE, WM_PAINT, WM_RBUTTONUP, WM_SETCURSOR,
    WM_SIZE, WM_TIMER, WNDCLASSEXW, WS_EX_LAYERED, WS_MINIMIZEBOX, WS_POPUP,
};

use crate::app::{Command, Emit, Engine};
use crate::config::ConfigStore;
use crate::vault::Vault;
use crate::video::VideoBus;
use crate::win;

use render::{CursorKind, HitAction, RenderOutput, Renderer, ResizeDir, SettingsRowKind};
use state::next_idle_timeout;
use state::{FocusField, OverlayAction, ProgressBox, Purpose, UiState};

const WM_EVENT: u32 = WM_APP + 1;
const TIMER_ID: usize = 1;
const TIMER_MS: u32 = 16;
const MIN_W: i32 = 480;
const MIN_H: i32 = 720;
const CLOSE_GRACE: Duration = Duration::from_secs(8);
const TOUCH_INTERVAL: Duration = Duration::from_millis(16);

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
        let snap = self.video.snapshot();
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
        self.last_video_gen = self.video.generation();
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

    fn toggle_maximize(&mut self) {
        if !self.maximized {
            let mut rect = RECT::default();
            if unsafe { GetWindowRect(self.hwnd, &mut rect) } == 0 {
                return;
            }
            let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
            mi.cbSize = size_of::<MONITORINFO>() as u32;
            let monitor = unsafe { MonitorFromWindow(self.hwnd, MONITOR_DEFAULTTONEAREST) };
            let mut work = rect;
            if !monitor.is_null() && unsafe { GetMonitorInfoW(monitor, &mut mi) } != 0 {
                work = mi.rcWork;
            }
            self.saved_rect = Some(rect);
            self.maximized = true;
            unsafe {
                SetWindowPos(
                    self.hwnd,
                    HWND_TOP,
                    work.left,
                    work.top,
                    work.right - work.left,
                    work.bottom - work.top,
                    SWP_FRAMECHANGED | SWP_NOOWNERZORDER,
                );
            }
        } else {
            self.maximized = false;
            if let Some(rect) = self.saved_rect.take() {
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
        }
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
            HitAction::ClipToggle => {
                self.send(Command::ClipboardToggle {
                    enabled: !self.state.clipboard_enabled,
                });
            }
            HitAction::SettingsToggle => {
                if self.state.settings_open {
                    self.state.close_settings();
                } else {
                    self.state.open_settings();
                }
            }
            HitAction::SettingsRow(SettingsRowKind::IdleTimeout) => {
                let seconds = next_idle_timeout(self.state.settings.idle_seconds);
                self.send(Command::SetIdleSeconds { seconds });
            }
            HitAction::SettingsRow(kind) => {
                self.state.close_settings();
                self.state.pair_purpose = Some(Purpose::Wizard);
                let step = match kind {
                    SettingsRowKind::Repair => 1,
                    SettingsRowKind::Tailscale => 3,
                    SettingsRowKind::Pin | SettingsRowKind::Password => 4,
                    SettingsRowKind::IdleTimeout => unreachable!("handled above"),
                };
                let cmds = self.state.open_wizard_at(step, now);
                for cmd in cmds {
                    self.send(cmd);
                }
                if !self.state.wizard_open {
                    self.state.wizard_open = true;
                }
                match kind {
                    SettingsRowKind::Pin => self.state.focus_field(FocusField::Pin, now),
                    SettingsRowKind::Password => self.state.focus_field(FocusField::Password, now),
                    _ => {}
                }
                unsafe {
                    SetFocus(self.hwnd);
                }
            }
            HitAction::SettingsClose => self.state.close_settings(),
            HitAction::Minimize => unsafe {
                ShowWindow(self.hwnd, SW_MINIMIZE);
            },
            HitAction::Close => self.request_close(),
            HitAction::WizardClose => {
                self.state.pair_cancelled = true;
                self.send(Command::CancelPair);
                self.state.close_wizard();
            }
            HitAction::UsbDevice(i) => {
                if let Some(d) = self.state.usb_devices.get(i) {
                    self.state.selected_usb = Some(d.udid.clone());
                }
            }
            HitAction::Pair => {
                if let Some(udid) = self.state.selected_usb.clone() {
                    if !self.state.pair_running {
                        self.state.pair_purpose = Some(Purpose::Wizard);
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
                    self.state.pair_purpose = Some(Purpose::Wizard);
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
                self.state.cred_error = None;
                let (tailscale_host, tailscale_name, tailscale_ip) = self.state.ts_selection();
                self.send(Command::FinishWizard {
                    tailscale_host,
                    tailscale_name,
                    tailscale_ip,
                    pin: self.state.wizard_pin.trim().to_string(),
                    password: self.state.wizard_password.clone(),
                });
            }
            HitAction::ClipCancel => {
                if let Some(cmd) = self.state.clip_cancel_clicked() {
                    self.send(cmd);
                }
            }
            HitAction::CableUsb => {
                self.state.cable_modal_open = false;
                self.state.reset_repair_ui();
                self.send(Command::CableChoice {
                    action: "usb".to_string(),
                });
            }
            HitAction::CableRepair => {
                self.state.pair_purpose = Some(Purpose::Repair);
                self.state.pair_cancelled = false;
                self.state.repair_active = true;
                self.state.repair_error = None;
                self.state.repair_done = None;
                self.state.repair_progress = Some(ProgressBox {
                    stage: "Menyiapkan pemasangan ulang…".into(),
                    message: String::new(),
                });
                self.state.cable_busy = true;
                self.send(Command::CableChoice {
                    action: "repair".to_string(),
                });
            }
            HitAction::RepairCancel => {
                self.state.pair_cancelled = true;
                self.send(Command::CancelPair);
            }
        }
    }

    fn on_lbuttondown(&mut self, lparam: LPARAM, now: Instant, double: bool) {
        let (x, y) = self.client_cursor(lparam);
        self.mouse = Some((x, y));
        let hit = self.hit_at(x, y);
        let action = hit.as_ref().map(|(a, _)| a.clone());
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
                let mut left = origin.left;
                let mut top = origin.top;
                let mut right = origin.right;
                let mut bottom = origin.bottom;
                if matches!(dir, ResizeDir::W | ResizeDir::NW | ResizeDir::SW) {
                    left = (origin.left + dx).min(origin.right - MIN_W);
                }
                if matches!(dir, ResizeDir::E | ResizeDir::NE | ResizeDir::SE) {
                    right = (origin.right + dx).max(origin.left + MIN_W);
                }
                if matches!(dir, ResizeDir::N | ResizeDir::NW | ResizeDir::NE) {
                    top = (origin.top + dy).min(origin.bottom - MIN_H);
                }
                if matches!(dir, ResizeDir::S | ResizeDir::SW | ResizeDir::SE) {
                    bottom = (origin.bottom + dy).max(origin.top + MIN_H);
                }
                unsafe {
                    SetWindowPos(
                        self.hwnd,
                        null_mut(),
                        left,
                        top,
                        right - left,
                        bottom - top,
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
            match vk {
                v if v == VK_BACK as u32 => {
                    if self.state.backspace(now) {
                        self.paint(now);
                    }
                }
                v if v == VK_ESCAPE as u32 => {
                    self.state.focus = FocusField::None;
                    self.paint(now);
                }
                _ => {}
            }
            return;
        }
        if vk == VK_ESCAPE as u32 && self.state.settings_open {
            self.state.close_settings();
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
        // AltGr arrives as Ctrl+Alt without Win; let it through as a text
        // character instead of turning it into a shortcut chord.
        let altgr = ctrl && alt && !win_key;
        if (ctrl || alt || win_key) && !altgr {
            let Some(name) = shortcut_key(vk) else {
                return;
            };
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
            self.send(Command::RemoteKey {
                text: None,
                name: Some(name),
                modifiers,
            });
            return;
        }
        let Some(name) = named_key(vk) else {
            return;
        };
        self.send(Command::RemoteKey {
            text: None,
            name: Some(name.to_string()),
            modifiers: Vec::new(),
        });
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
        let altgr = ctrl && alt && !win_key;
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
                    if self.state.connected && !self.state.any_modal_open() {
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
                    self.state.focus = FocusField::None;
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
            WM_DROPFILES => {
                let hdrop = wparam as HDROP;
                let mut paths = Vec::new();
                let count = unsafe { DragQueryFileW(hdrop, u32::MAX, null_mut(), 0) };
                for i in 0..count.min(4096) {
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
/// virtual-key codes on Windows; named keys reuse `named_key`.
fn shortcut_key(vk: u32) -> Option<String> {
    match vk {
        0x41..=0x5A => Some(((vk as u8) as char).to_ascii_lowercase().to_string()),
        0x30..=0x39 => Some(((vk as u8) as char).to_string()),
        0x20 => Some("space".to_string()),
        other => named_key(other).map(str::to_string),
    }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn make_emit(events: Arc<Mutex<Vec<(String, Value)>>>, hwnd: Arc<AtomicIsize>) -> Emit {
    Arc::new(move |name: &str, payload: Value| {
        if let Ok(mut q) = events.lock() {
            if q.len() > 4096 {
                q.remove(0);
            }
            q.push((name.to_string(), payload));
        }
        let h = hwnd.load(Ordering::Acquire);
        if h != 0 {
            unsafe {
                PostMessageW(h as HWND, WM_EVENT, 0, 0);
            }
        }
    })
}

fn sending_host() -> String {
    std::env::var("COMPUTERNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "ifluent-remote".to_string())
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
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    let h = ((work_h as f32 * 0.92) as i32).clamp(720, 1080).min(work_h);
    let w = ((h as f32 * 2.0 / 3.0) as i32).clamp(MIN_W, work_w.max(MIN_W));
    let x = work.left + (work_w - w) / 2;
    let y = work.top + (work_h - h) / 2;
    (x, y, w, h)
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
) -> ! {
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let events: Arc<Mutex<Vec<(String, Value)>>> = Arc::new(Mutex::new(Vec::new()));
    let hwnd_slot = Arc::new(AtomicIsize::new(0));
    let emit = make_emit(events.clone(), hwnd_slot.clone());
    let (engine, cmd_tx, cmd_rx) = Engine::new(
        config,
        vault,
        video.clone(),
        emit,
        sending_host(),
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
