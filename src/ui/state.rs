//! UI state machine: pure data plus engine event handlers. Event names,
//! strings, and timers match the original reference viewer behaviour.

use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::app::Command;
use crate::config::IDLE_OPTIONS_SECONDS;

/// Wizard auto-scan cadence: USB is cheap and must catch a plug-in quickly;
/// Tailscale status spawns the embedded CLI, so it refreshes at a slower pace.
const USB_SCAN_INTERVAL_MS: u64 = 1500;
const TAILSCALE_SCAN_INTERVAL_MS: u64 = 6000;

#[derive(Clone, Debug, Default)]
pub struct SettingsState {
    pub device_name: String,
    pub product_type: String,
    pub udid: String,
    pub tailscale_host: String,
    pub tailscale_name: String,
    pub tailscale_ip: String,
    pub clipboard_sync: bool,
    pub idle_seconds: u64,
}

impl SettingsState {
    fn merge(&mut self, v: &Value) {
        if let Some(s) = v.get("deviceName").and_then(Value::as_str) {
            self.device_name = s.to_string();
        }
        if let Some(s) = v.get("productType").and_then(Value::as_str) {
            self.product_type = s.to_string();
        }
        if let Some(s) = v.get("udid").and_then(Value::as_str) {
            self.udid = s.to_string();
        }
        if let Some(s) = v.get("tailscaleHost").and_then(Value::as_str) {
            self.tailscale_host = s.to_string();
        }
        if let Some(s) = v.get("tailscaleName").and_then(Value::as_str) {
            self.tailscale_name = s.to_string();
        }
        if let Some(s) = v.get("tailscaleIp").and_then(Value::as_str) {
            self.tailscale_ip = s.to_string();
        }
        if let Some(b) = v.get("clipboardSync").and_then(Value::as_bool) {
            self.clipboard_sync = b;
        }
        if let Some(n) = v.get("idleSeconds").and_then(Value::as_u64) {
            self.idle_seconds = n;
        }
    }
}

#[derive(Clone, Debug)]
pub struct UsbDevice {
    pub udid: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct TailscaleDevice {
    pub hostname: String,
    pub dns_name: String,
    pub ip: String,
}

impl TailscaleDevice {
    pub fn key(&self) -> String {
        if !self.ip.is_empty() {
            self.ip.clone()
        } else if !self.dns_name.is_empty() {
            self.dns_name.clone()
        } else {
            self.hostname.clone()
        }
    }
    pub fn short_label(&self) -> String {
        let short = self.dns_name.split('.').next().unwrap_or("");
        if !short.is_empty() {
            return short.to_string();
        }
        if !self.hostname.is_empty() {
            return self.hostname.clone();
        }
        if !self.ip.is_empty() {
            return self.ip.clone();
        }
        "Perangkat".to_string()
    }
}

#[derive(Clone, Debug)]
pub struct RailButton {
    pub id: String,
    pub symbol: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusField {
    None,
    TsIp,
    Pin,
    Password,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastKind {
    Info,
    Warn,
    Error,
    Success,
}

#[derive(Clone, Debug)]
pub struct Toast {
    pub message: String,
    pub kind: ToastKind,
    pub created: Instant,
}

pub const TOAST_LIFETIME: Duration = Duration::from_millis(5200);
pub const TOAST_FADE: Duration = Duration::from_millis(300);
pub const NOTICE_LIFETIME: Duration = Duration::from_millis(9000);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipKind {
    Progress,
    Done,
    Cancelled,
    Error,
    Info,
}

#[derive(Clone, Debug)]
pub struct ClipCard {
    pub visible: bool,
    pub kind: ClipKind,
    pub title: String,
    pub sub: String,
    pub pct: f64,
    pub active: bool,
    pub hide_at: Option<Instant>,
}

impl Default for ClipCard {
    fn default() -> Self {
        Self {
            visible: false,
            kind: ClipKind::Progress,
            title: "Menyalin ke iPhone".into(),
            sub: String::new(),
            pct: 0.0,
            active: false,
            hide_at: None,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Notice {
    pub message: String,
    pub kind: &'static str,
    pub expires: Instant,
}

#[derive(Clone, Debug, Default)]
pub struct ProgressBox {
    pub stage: String,
    pub message: String,
}

pub struct UiState {
    pub wizard_done: bool,
    pub has_pairing: bool,
    pub has_unlock: bool,
    pub settings: SettingsState,
    pub buttons: Vec<RailButton>,
    pub connected: bool,
    pub media_running: bool,
    pub transport: Option<String>,
    pub phase: String,
    pub phase_message: String,
    pub media_reason: String,
    pub media_message: String,
    pub clipboard_enabled: bool,
    pub settings_open: bool,
    pub wizard_ready: bool,
    /// Last Developer Mode status reported for the just-paired iPhone.
    pub developer_mode: Option<bool>,
    pub prepare_running: bool,
    pub prepare_error: String,
    pub prepare_msg: String,
    pub wizard_step: u8,
    pub wizard_open: bool,
    pub wizard_scroll: f32,

    pub usb_devices: Vec<UsbDevice>,
    pub selected_usb: Option<String>,
    pub usb_hint: String,
    pub usb_force_extras: bool,
    pub usb_scan_pending: bool,
    pub next_usb_scan: Option<Instant>,
    pub pair_running: bool,
    pub pair_cancelled: bool,
    pub pair_progress: Option<ProgressBox>,
    pub pair_error: Option<String>,

    pub ts_devices: Vec<TailscaleDevice>,
    pub selected_ts: Option<String>,
    pub ts_touched: bool,
    pub ts_ip: String,
    pub ts_hint: String,
    pub ts_force_extras: bool,
    pub ts_scan_pending: bool,
    pub next_ts_scan: Option<Instant>,
    pub ts_error: Option<String>,
    pub cred_error: Option<String>,
    pub wizard_pin: String,
    pub wizard_password: String,
    pub focus: FocusField,
    pub focus_since: Instant,

    /// Set when Finish was sent and no `wizard_done`/`wizard_error` came back
    /// yet; blocks a double-click from sending a second FinishWizard.
    pub finish_pending: bool,
    pub cable_modal_open: bool,
    pub cable_lead: String,

    pub overlay_action: OverlayAction,
    pub clip: ClipCard,
    pub toasts: Vec<Toast>,
    pub notice: Option<Notice>,

    pub flash_button: Option<(String, Instant)>,
    pub settings_clicked: Option<Instant>,
    pub field_blink: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OverlayAction {
    None,
    OpenWizard,
    Resume,
    Connect,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            wizard_done: false,
            has_pairing: false,
            has_unlock: false,
            settings: SettingsState {
                clipboard_sync: true,
                ..Default::default()
            },
            buttons: Vec::new(),
            connected: false,
            media_running: false,
            transport: None,
            phase: "idle".into(),
            phase_message: String::new(),
            media_reason: "disconnected".into(),
            media_message: String::new(),
            clipboard_enabled: true,
            settings_open: false,
            wizard_ready: false,
            developer_mode: None,
            prepare_running: false,
            prepare_error: String::new(),
            prepare_msg: String::new(),
            wizard_step: 1,
            wizard_open: false,
            wizard_scroll: 0.0,
            usb_devices: Vec::new(),
            selected_usb: None,
            usb_hint: "Mendeteksi iPhone lewat kabel USB…".into(),
            usb_force_extras: true,
            usb_scan_pending: false,
            next_usb_scan: None,
            pair_running: false,
            pair_cancelled: false,
            pair_progress: None,
            pair_error: None,
            ts_devices: Vec::new(),
            selected_ts: None,
            ts_touched: false,
            ts_ip: String::new(),
            ts_hint: "Memindai Tailscale di komputer ini…".into(),
            ts_force_extras: true,
            ts_scan_pending: false,
            next_ts_scan: None,
            ts_error: None,
            cred_error: None,
            wizard_pin: String::new(),
            wizard_password: String::new(),
            focus: FocusField::None,
            focus_since: Instant::now(),
            finish_pending: false,
            cable_modal_open: false,
            cable_lead: "Pilih mau memasangkan ulang atau melanjutkan remote lewat kabel.".into(),
            overlay_action: OverlayAction::None,
            clip: ClipCard::default(),
            toasts: Vec::new(),
            notice: None,
            flash_button: None,
            settings_clicked: None,
            field_blink: Instant::now(),
        }
    }
}

pub fn fmt_bytes(n: u64) -> String {
    if n == 0 {
        return "0 B".into();
    }
    if n < 1024 {
        return format!("{n} B");
    }
    let units = ["KB", "MB", "GB", "TB"];
    let mut value = n as f64 / 1024.0;
    let mut i = 0usize;
    while value >= 1024.0 && i < units.len() - 1 {
        value /= 1024.0;
        i += 1;
    }
    let text = if value >= 100.0 {
        format!("{value:.0}")
    } else if value >= 10.0 {
        format!("{value:.1}")
    } else {
        let s = format!("{value:.2}");
        let trimmed = s.trim_end_matches('0').trim_end_matches('.');
        trimmed.to_string()
    };
    format!("{text} {}", units[i])
}

/// Label for the idle timeout setting; 0 means the stream never auto-stops.
pub fn idle_timeout_label(seconds: u64) -> String {
    if seconds == 0 {
        "Selalu aktif".into()
    } else if seconds.is_multiple_of(60) {
        format!("{} menit", seconds / 60)
    } else {
        format!("{seconds} detik")
    }
}

/// Next preset in `IDLE_OPTIONS_SECONDS`, wrapping from the longest back to 0.
pub fn next_idle_timeout(current: u64) -> u64 {
    IDLE_OPTIONS_SECONDS
        .iter()
        .copied()
        .find(|&value| value > current)
        .unwrap_or(IDLE_OPTIONS_SECONDS[0])
}

fn progress_sub(done: u64, total: u64, pct: i64) -> String {
    if total > 0 {
        format!("{} dari {} ({}%)", fmt_bytes(done), fmt_bytes(total), pct)
    } else {
        fmt_bytes(done)
    }
}

fn transport_label(t: &str) -> &str {
    match t {
        "wifi" => "WiFi",
        "tailscale" => "Tailscale",
        "usb" => "Kabel",
        other => other,
    }
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

impl UiState {
    pub fn should_stream(&self) -> bool {
        self.connected && self.media_running
    }

    pub fn any_modal_open(&self) -> bool {
        self.wizard_open || self.cable_modal_open || self.settings_open
    }

    pub fn device_name(&self) -> &str {
        if self.settings.device_name.is_empty() {
            "iPhone"
        } else {
            &self.settings.device_name
        }
    }

    pub fn connection_label(&self) -> String {
        if !self.connected {
            return "—".into();
        }
        match &self.transport {
            Some(t) if !t.is_empty() => transport_label(t).to_string(),
            _ => "—".into(),
        }
    }

    // ---- toasts / notice -------------------------------------------------

    pub fn toast(&mut self, message: &str, kind: ToastKind, now: Instant) {
        if message.is_empty() {
            return;
        }
        self.toasts.push(Toast {
            message: message.to_string(),
            kind,
            created: now,
        });
        while self.toasts.len() > 4 {
            self.toasts.remove(0);
        }
    }

    pub fn sidebar_notice(&mut self, message: &str, kind: &'static str, now: Instant) {
        if message.is_empty() {
            self.notice = None;
            return;
        }
        self.notice = Some(Notice {
            message: message.to_string(),
            kind,
            expires: now + NOTICE_LIFETIME,
        });
    }

    // ---- overlay ---------------------------------------------------------

    /// Port of `renderOverlay`: updates the overlay action and returns
    /// `(hidden, title, sub, label, quiet, spinning)`.
    pub fn overlay(&mut self) -> OverlayView {
        if self.should_stream() || self.media_running {
            self.overlay_action = OverlayAction::None;
            return OverlayView {
                hidden: true,
                ..Default::default()
            };
        }
        let s = &self.settings;
        let title;
        let sub;
        let mut action_label = String::new();
        let mut quiet = true;
        if !self.wizard_done {
            title = "Wizard belum selesai".to_string();
            sub = "Hubungkan iPhone lewat kabel USB untuk pairing, Developer Mode, Tailscale, dan auto unlock.".to_string();
            action_label = "Buka Wizard".into();
            self.overlay_action = OverlayAction::OpenWizard;
        } else if self.connected {
            match self.media_reason.as_str() {
                "paused" => {
                    title = "Stream dijeda".into();
                    sub = "Tekan Lanjutkan untuk menampilkan layar iPhone lagi.".into();
                    action_label = "Lanjutkan Stream".into();
                    self.overlay_action = OverlayAction::Resume;
                }
                "idle" => {
                    title = "Stream dihentikan".into();
                    sub = "Tidak ada input beberapa saat, jadi stream dimatikan agar iPhone tidak selalu aktif. Tekan Lanjutkan untuk melanjutkan.".into();
                    action_label = "Lanjutkan Stream".into();
                    self.overlay_action = OverlayAction::Resume;
                }
                "reconnecting" | "stalled" => {
                    title = "Switching Connection".into();
                    sub = "Menyambung ulang ke iPhone secara otomatis…".into();
                    quiet = false;
                    self.overlay_action = OverlayAction::None;
                }
                "error" => {
                    title = "Stream layar gagal".into();
                    sub = if self.media_message.is_empty() {
                        "Tekan Lanjutkan Stream untuk mencoba lagi.".into()
                    } else {
                        self.media_message.clone()
                    };
                    action_label = "Lanjutkan Stream".into();
                    self.overlay_action = OverlayAction::Resume;
                }
                _ => {
                    title = "Stream tidak aktif".into();
                    sub = "Tekan Lanjutkan untuk memulai stream layar.".into();
                    action_label = "Lanjutkan Stream".into();
                    self.overlay_action = OverlayAction::Resume;
                }
            }
        } else if matches!(
            self.phase.as_str(),
            "connecting" | "wifi" | "tailscale" | "reconnecting"
        ) {
            if self.phase == "reconnecting" {
                title = "Switching Connection".into();
                sub = if self.phase_message.is_empty() {
                    "Menyambung ulang ke iPhone secara otomatis…".into()
                } else {
                    self.phase_message.clone()
                };
                quiet = false;
            } else {
                title = "Menghubungkan…".into();
                sub = if self.phase_message.is_empty() {
                    "Mencari iPhone…".into()
                } else {
                    self.phase_message.clone()
                };
                quiet = false;
            }
            self.overlay_action = OverlayAction::None;
        } else {
            title = if s.device_name.is_empty() {
                "iPhone siap".into()
            } else {
                s.device_name.clone()
            };
            let last = if self.phase == "idle"
                && !self.phase_message.is_empty()
                && self.phase_message != "Tidak terhubung."
            {
                self.phase_message.clone()
            } else {
                String::new()
            };
            sub = if last.is_empty() {
                "Tekan Hubungkan untuk me-remote iPhone lewat WiFi lokal, dengan fallback Tailscale.".into()
            } else {
                last
            };
            action_label = "Hubungkan".into();
            self.overlay_action = OverlayAction::Connect;
        }
        OverlayView {
            hidden: false,
            title,
            sub,
            action_label,
            quiet,
        }
    }

    // ---- settings --------------------------------------------------------

    pub fn open_settings(&mut self) {
        self.settings_open = true;
    }

    pub fn close_settings(&mut self) {
        self.settings_open = false;
    }

    // ---- wizard ----------------------------------------------------------

    pub fn open_overlay_wizard(&mut self, now: Instant) -> Vec<Command> {
        let step = if !self.has_pairing {
            1
        } else if !self.wizard_ready {
            2
        } else {
            3
        };
        self.open_wizard_at(step, now)
    }

    pub fn refresh_usb(&mut self, now: Instant) -> Vec<Command> {
        self.usb_hint = "Mendeteksi iPhone lewat kabel USB…".into();
        self.usb_force_extras = true;
        self.usb_scan_pending = true;
        self.next_usb_scan = Some(now + Duration::from_millis(USB_SCAN_INTERVAL_MS));
        vec![Command::ListUsb]
    }

    pub fn refresh_tailscale(&mut self, now: Instant) -> Vec<Command> {
        self.ts_hint = "Memindai Tailscale di komputer ini…".into();
        self.ts_force_extras = true;
        self.ts_scan_pending = true;
        self.next_ts_scan = Some(now + Duration::from_millis(TAILSCALE_SCAN_INTERVAL_MS));
        vec![Command::ListTailscale]
    }

    /// True while the wizard is on a pane that polls devices on its own, so
    /// the shell's timer keeps running until the user moves on.
    pub fn needs_scan_timer(&self) -> bool {
        self.wizard_open && matches!(self.wizard_step, 1 | 3)
    }

    /// Issues the next automatic USB / Tailscale scan when its cadence is due.
    /// At most one scan per list is in flight; the reply clears the pending bit.
    pub fn poll_scans(&mut self, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();
        if !self.wizard_open {
            return cmds;
        }
        if self.wizard_step == 1
            && !self.pair_running
            && !self.usb_scan_pending
            && self.next_usb_scan.is_some_and(|at| now >= at)
        {
            self.usb_scan_pending = true;
            self.next_usb_scan = Some(now + Duration::from_millis(USB_SCAN_INTERVAL_MS));
            cmds.push(Command::ListUsb);
        }
        if self.wizard_step == 3
            && !self.ts_scan_pending
            && self.next_ts_scan.is_some_and(|at| now >= at)
        {
            self.ts_scan_pending = true;
            self.next_ts_scan = Some(now + Duration::from_millis(TAILSCALE_SCAN_INTERVAL_MS));
            cmds.push(Command::ListTailscale);
        }
        cmds
    }

    pub fn set_wizard_step(&mut self, step: u8, now: Instant) -> Vec<Command> {
        self.wizard_step = step;
        self.wizard_scroll = 0.0;
        self.focus = FocusField::None;
        let mut cmds = Vec::new();
        if step == 3 {
            self.ts_error = None;
            if !self.ts_touched {
                self.ts_ip = self.settings.tailscale_ip.clone();
            }
            self.preselect_tailscale();
            cmds.extend(self.refresh_tailscale(now));
        }
        if step == 4 {
            self.cred_error = None;
        }
        let _ = now;
        cmds
    }

    pub fn open_wizard_at(&mut self, step: u8, now: Instant) -> Vec<Command> {
        self.close_settings();
        self.cable_modal_open = false;
        self.finish_pending = false;
        self.pair_error = None;
        self.pair_progress = None;
        self.cred_error = None;
        self.ts_error = None;
        self.pin_clear();
        self.ts_touched = false;
        self.selected_ts = None;
        self.ts_ip.clear();
        if !self.settings.udid.is_empty()
            && self.usb_devices.iter().any(|d| d.udid == self.settings.udid)
        {
            self.selected_usb = Some(self.settings.udid.clone());
        }
        self.wizard_open = true;
        self.render_usb_selection();
        self.apply_tailscale_selection();
        let mut cmds = vec![Command::WizardOpen];
        cmds.extend(self.set_wizard_step(step, now));
        if step == 1 {
            cmds.extend(self.refresh_usb(now));
        }
        cmds
    }

    pub fn close_wizard(&mut self) -> Vec<Command> {
        self.wizard_open = false;
        self.finish_pending = false;
        self.focus = FocusField::None;
        vec![Command::WizardClose]
    }

    /// Reserves the Finish action. Returns false while a previous
    /// `FinishWizard` is still waiting for `wizard_done` / `wizard_error`, so
    /// a double-click cannot tear down a connection twice.
    pub fn begin_finish(&mut self) -> bool {
        if self.finish_pending {
            return false;
        }
        self.finish_pending = true;
        true
    }

    /// Developer Mode instructions are only useful while the mode is off or
    /// still unchecked; once the device reports it active, hide the guide.
    pub fn developer_guide_visible(&self) -> bool {
        !(self.wizard_ready || self.developer_mode == Some(true))
    }

    pub fn render_usb_selection(&mut self) {
        let valid = self
            .selected_usb
            .as_ref()
            .map(|u| self.usb_devices.iter().any(|d| &d.udid == u))
            .unwrap_or(false);
        if !self.usb_devices.is_empty() && !valid {
            self.selected_usb = Some(self.usb_devices[0].udid.clone());
        }
        if self.usb_devices.is_empty() {
            self.selected_usb = None;
        }
    }

    fn apply_tailscale_selection(&mut self) {
        let typed = self.ts_ip.trim().to_string();
        if !typed.is_empty() {
            if let Some(m) = self.ts_devices.iter().find(|d| d.ip == typed) {
                self.selected_ts = Some(m.key());
            }
        }
    }

    pub fn preselect_tailscale(&mut self) {
        if self.ts_ip.trim().is_empty() {
            return;
        }
        self.apply_tailscale_selection();
    }

    pub fn select_ts_device(&mut self, idx: usize) {
        if let Some(d) = self.ts_devices.get(idx).cloned() {
            self.selected_ts = Some(d.key());
            self.ts_touched = true;
            self.ts_ip = d.ip.clone();
            self.ts_error = None;
        }
    }

    pub fn ts_ip_edited(&mut self) {
        self.ts_touched = true;
        self.selected_ts = None;
        self.ts_error = None;
    }

    pub fn ts_selection(&self) -> (String, String, String) {
        let ip = self.ts_ip.trim().to_string();
        if let Some(sel) = &self.selected_ts {
            if let Some(d) = self.ts_devices.iter().find(|d| &d.key() == sel) {
                let host = if !d.dns_name.is_empty() {
                    d.dns_name.clone()
                } else {
                    d.hostname.clone()
                };
                let name = if !d.hostname.is_empty() {
                    d.hostname.clone()
                } else {
                    d.dns_name.clone()
                };
                let ip = if d.ip.is_empty() { ip } else { d.ip.clone() };
                return (host, name, ip);
            }
        }
        (String::new(), String::new(), ip)
    }

    // PIN / password live on the state so the renderer can mask them.
    pub fn pin_clear(&mut self) {
        self.wizard_pin.clear();
        self.wizard_password.clear();
    }

    pub fn focus_field(&mut self, field: FocusField, now: Instant) {
        self.focus = field;
        self.focus_since = now;
        self.field_blink = now;
    }

    pub fn type_char(&mut self, ch: char, now: Instant) -> bool {
        let mut changed = false;
        match self.focus {
            FocusField::TsIp => {
                if !ch.is_control() {
                    self.ts_ip.push(ch);
                    self.ts_ip_edited();
                    changed = true;
                }
            }
            FocusField::Pin => {
                if ch.is_ascii_digit() && self.wizard_pin.chars().count() < 8 {
                    self.wizard_pin.push(ch);
                    changed = true;
                }
            }
            FocusField::Password => {
                if !ch.is_control() {
                    self.wizard_password.push(ch);
                    changed = true;
                }
            }
            FocusField::None => {}
        }
        if changed {
            self.field_blink = now;
        }
        changed
    }

    pub fn backspace(&mut self, now: Instant) -> bool {
        let mut changed = false;
        match self.focus {
            FocusField::TsIp => {
                if self.ts_ip.pop().is_some() {
                    self.ts_ip_edited();
                    changed = true;
                }
            }
            FocusField::Pin => {
                changed = self.wizard_pin.pop().is_some();
            }
            FocusField::Password => {
                changed = self.wizard_password.pop().is_some();
            }
            FocusField::None => {}
        }
        if changed {
            self.field_blink = now;
        }
        changed
    }

    // ---- clipboard -------------------------------------------------------

    fn clear_clip_timer(&mut self) {
        self.clip.hide_at = None;
    }

    fn show_clip_card(&mut self, kind: ClipKind) {
        self.clip.kind = kind;
        self.clip.visible = true;
    }

    pub fn hide_clip_card(&mut self) {
        self.clip.hide_at = None;
        self.clip.active = false;
        self.clip.visible = false;
    }

    fn schedule_clip_hide(&mut self, now: Instant, ms: u64) {
        self.clip.hide_at = Some(now + Duration::from_millis(ms));
    }

    pub fn clip_cancel_clicked(&mut self) -> Option<Command> {
        if self.clip.active {
            Some(Command::ClipboardCancel)
        } else {
            self.hide_clip_card();
            None
        }
    }

    pub fn on_clipboard_event(&mut self, ev: &Value, now: Instant) {
        let ty = str_field(ev, "type");
        match ty {
            "progress" => {
                let total = ev.get("total").and_then(Value::as_u64).unwrap_or(0);
                let done = ev.get("done").and_then(Value::as_u64).unwrap_or(0);
                let phase = str_field(ev, "phase");
                let pct: i64 = ev
                    .get("pct")
                    .and_then(Value::as_u64)
                    .map(|v| v.min(100) as i64)
                    .unwrap_or_else(|| {
                        if total > 0 {
                            (((done as f64 / total as f64) * 100.0).round() as i64).clamp(0, 100)
                        } else if phase == "done" {
                            100
                        } else {
                            0
                        }
                    });
                self.clip.title = match str_field(ev, "direction") {
                    "host_to_device" => "Menyalin ke iPhone".into(),
                    "device_to_host" => "Menyalin dari iPhone".into(),
                    _ => "Sinkron clipboard".into(),
                };
                self.clip.sub = progress_sub(done, total, pct);
                self.clip.pct = pct as f64;
                match phase {
                    "start" | "progress" => {
                        self.clear_clip_timer();
                        let reset = self.clip.visible
                            && matches!(
                                self.clip.kind,
                                ClipKind::Done | ClipKind::Cancelled | ClipKind::Error | ClipKind::Info
                            );
                        if !self.clip.visible || reset {
                            self.show_clip_card(ClipKind::Progress);
                        }
                        self.clip.active = true;
                    }
                    "done" => {
                        self.clip.active = false;
                        self.clip.pct = 100.0;
                        self.clip.sub = if total > 0 {
                            format!("{} · selesai", fmt_bytes(total))
                        } else {
                            "Selesai".into()
                        };
                        self.show_clip_card(ClipKind::Done);
                        self.schedule_clip_hide(now, 900);
                    }
                    "cancelled" => {
                        self.clip.active = false;
                        self.clip.sub = format!("Dibatalkan · {}", progress_sub(done, total, pct));
                        self.show_clip_card(ClipKind::Cancelled);
                        self.schedule_clip_hide(now, 1400);
                    }
                    _ => {
                        self.clip.active = false;
                        self.clip.sub = format!("Gagal · {}", progress_sub(done, total, pct));
                        self.show_clip_card(ClipKind::Error);
                        self.schedule_clip_hide(now, 1800);
                    }
                }
            }
            "synced" => {
                let dir = match str_field(ev, "direction") {
                    "host_to_device" => "ke iPhone",
                    "device_to_host" => "dari iPhone",
                    _ => "",
                };
                let kind_raw = str_field(ev, "kind");
                let kind = match kind_raw {
                    "text" => "Teks",
                    "file" => "File",
                    "" => "Item",
                    other => other,
                };
                let bytes = ev.get("bytes").and_then(Value::as_u64).unwrap_or(0);
                let had_card = self.clip.visible;
                self.clip.active = false;
                self.clip.pct = 100.0;
                self.clip.title = format!("Tersinkron {dir}");
                self.clip.sub = format!("{kind} · {}", fmt_bytes(bytes));
                self.show_clip_card(if had_card { ClipKind::Done } else { ClipKind::Info });
                self.schedule_clip_hide(now, 1200);
            }
            "notice" => {
                let kind = str_field(ev, "kind");
                let message = str_field(ev, "message");
                if kind == "cancelled" {
                    self.toast(message, ToastKind::Info, now);
                    return;
                }
                const CLIP_NOTICE_KINDS: &[&str] = &[
                    "non_text_unsupported",
                    "host_file_error",
                    "host_file_multiple",
                    "host_file_empty",
                    "host_file_too_large",
                    "host_file_unknown_type",
                    "host_file_verify_failed",
                    "host_write_failed",
                    "device_remote",
                    "device_non_text",
                    "device_file_unavailable",
                    "device_file_error",
                    "device_files_too_large",
                    "device_file_multiple",
                    "device_missing_data",
                    "device_unavailable",
                ];
                if CLIP_NOTICE_KINDS.contains(&kind) {
                    self.sidebar_notice(message, "warning", now);
                } else {
                    self.toast(message, ToastKind::Info, now);
                }
            }
            _ => {}
        }
    }

    /// Drag-in uploads from Explorer reuse the clipboard progress card so a
    /// transfer always shows bytes actually sent.
    fn on_upload_event(&mut self, ev: &Value, now: Instant) {
        let phase = str_field(ev, "phase");
        let done = ev.get("done").and_then(Value::as_u64).unwrap_or(0);
        let total = ev.get("total").and_then(Value::as_u64).unwrap_or(0);
        let name = str_field(ev, "name");
        let mapped = match phase {
            "start" | "progress" => "progress",
            "done" => "done",
            _ => "error",
        };
        let mut value = json!({
            "type": "progress",
            "direction": "host_to_device",
            "phase": mapped,
            "done": done,
            "total": total,
        });
        if let Some(obj) = value.as_object_mut() {
            obj.insert("pct".into(), ev.get("pct").cloned().unwrap_or(json!(0)));
        }
        self.on_clipboard_event(&value, now);
        if !name.is_empty() && matches!(phase, "start" | "progress") {
            self.clip.title = "Mengirim file ke iPhone".into();
        }
        if phase == "done" {
            self.clip.title = "Terkirim ke iFluent".into();
            self.clip.sub = if total > 0 {
                format!("{} · selesai", fmt_bytes(total))
            } else {
                "Selesai".into()
            };
        } else if phase == "error" {
            self.clip.title = "Gagal mengirim file".into();
        }
        if let Some(err) = ev.get("error").and_then(Value::as_str) {
            if !err.is_empty() {
                self.toast(err, ToastKind::Error, now);
            }
        }
    }

    // ---- engine events ---------------------------------------------------

    pub fn on_engine_event(&mut self, name: &str, ev: &Value, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();
        match name {
            "init_state" => cmds = self.on_init_state(ev, now),
            "usb_list" => {
                self.usb_scan_pending = false;
                self.usb_devices = parse_usb_list(ev);
                self.usb_hint = if !self.usb_devices.is_empty() {
                    "Pilih iPhone lalu tekan Pair iPhone.".into()
                } else {
                    "Tidak ada iPhone terdeteksi. Cek kabel, buka kunci layar, dan tekan Trust di iPhone.".into()
                };
                self.render_usb_selection();
                self.usb_force_extras = false;
            }
            "usb_error" => {
                self.usb_scan_pending = false;
                self.usb_devices.clear();
                self.render_usb_selection();
                let msg = str_field(ev, "message");
                self.usb_hint = if msg.is_empty() {
                    "Gagal membaca daftar USB.".into()
                } else {
                    msg.to_string()
                };
                self.usb_force_extras = true;
            }
            "pair_progress" => {
                if self.wizard_open {
                    let stage = str_field(ev, "stage");
                    let message = str_field(ev, "message");
                    let text = if stage.is_empty() { "Memproses…" } else { stage };
                    self.pair_progress = Some(ProgressBox {
                        stage: text.to_string(),
                        message: message.to_string(),
                    });
                }
            }
            "pair_done" => cmds = self.on_pair_done(ev, now),
            "wizard_prepare_progress" => {
                if self.wizard_open {
                    self.prepare_running = true;
                    self.prepare_error.clear();
                    self.prepare_msg = str_field(ev, "message").to_string();
                }
            }
            "wizard_ready" => {
                if self.wizard_open {
                    self.wizard_ready = true;
                    self.developer_mode = Some(true);
                    self.prepare_running = false;
                    self.prepare_error.clear();
                }
            }
            "wizard_prepare_error" => {
                if self.wizard_open {
                    self.wizard_ready = false;
                    self.prepare_running = false;
                    let msg = str_field(ev, "message");
                    self.prepare_error = if msg.is_empty() {
                        "Pemeriksaan iPhone gagal.".into()
                    } else {
                        msg.to_string()
                    };
                }
            }
            "pair_error" => {
                self.pair_running = false;
                let msg = str_field(ev, "message");
                let msg = if msg.is_empty() {
                    "Pairing gagal.".to_string()
                } else {
                    msg.to_string()
                };
                self.pair_progress = None;
                self.render_usb_selection();
                if self.pair_cancelled {
                    self.pair_cancelled = false;
                    return Vec::new();
                }
                if self.wizard_open {
                    self.pair_error = Some(msg);
                }
            }
            "tailscale_list" => {
                self.ts_scan_pending = false;
                self.ts_devices = parse_tailscale_list(ev);
                let current_ip = self.ts_ip.trim().to_string();
                if let Some(sel) = &self.selected_ts {
                    if !self.ts_devices.iter().any(|d| &d.key() == sel) {
                        self.selected_ts = None;
                    }
                }
                if self.selected_ts.is_none() && !current_ip.is_empty() {
                    self.preselect_tailscale();
                }
                if self.selected_ts.is_none() && !self.ts_touched {
                    let saved = if !self.settings.tailscale_ip.is_empty() {
                        self.ts_devices
                            .iter()
                            .find(|d| d.ip == self.settings.tailscale_ip)
                            .cloned()
                    } else {
                        None
                    };
                    let pick = saved.or_else(|| self.ts_devices.first().cloned());
                    if let Some(p) = pick {
                        self.selected_ts = Some(p.key());
                        self.ts_ip = p.ip.clone();
                    }
                }
                self.ts_hint = if !self.ts_devices.is_empty() {
                    "Pilih perangkat Tailscale, atau isi IP manual di bawah.".into()
                } else {
                    "Tidak ada perangkat Tailscale ditemukan. Boleh dilewati atau isi IP manual.".into()
                };
                self.ts_force_extras = false;
            }
            "tailscale_error" => {
                self.ts_scan_pending = false;
                self.ts_devices.clear();
                let msg = str_field(ev, "message");
                let msg = if msg.is_empty() {
                    "Tailscale tidak tersedia.".to_string()
                } else {
                    msg.to_string()
                };
                self.ts_hint = format!("{msg} Boleh dilewati atau isi IP manual.");
                self.ts_force_extras = true;
            }
            "wizard_error" => {
                self.finish_pending = false;
                let field = str_field(ev, "field");
                let msg = str_field(ev, "message");
                let msg = if msg.is_empty() {
                    "Data wizard tidak valid.".to_string()
                } else {
                    msg.to_string()
                };
                let mut out = Vec::new();
                match field {
                    "readiness" => {
                        self.wizard_ready = false;
                        self.prepare_running = false;
                        self.prepare_error = msg;
                        out.extend(self.set_wizard_step(2, now));
                    }
                    "pairing" => {
                        out.extend(self.set_wizard_step(1, now));
                        self.pair_error = Some(msg);
                    }
                    "tailscaleIp" => {
                        out.extend(self.set_wizard_step(3, now));
                        self.ts_error = Some(msg);
                    }
                    _ => {
                        out.extend(self.set_wizard_step(4, now));
                        self.cred_error = Some(msg);
                    }
                }
                return out;
            }
            "wizard_done" => {
                if let Some(s) = ev.get("settings") {
                    self.settings.merge(s);
                }
                if ev.get("buttons").is_some_and(Value::is_array) {
                    self.buttons = parse_buttons(ev);
                }
                self.wizard_done = true;
                self.has_pairing = true;
                self.has_unlock = true;
                self.wizard_ready = false;
                self.prepare_running = false;
                self.prepare_error.clear();
                self.finish_pending = false;
                cmds.extend(self.close_wizard());
                self.toast(
                    "Wizard selesai. Semua layanan siap. Menghubungkan ke iPhone…",
                    ToastKind::Success,
                    now,
                );
            }
            "status" => {
                let phase = str_field(ev, "phase");
                self.phase = if phase.is_empty() {
                    "idle".into()
                } else {
                    phase.to_string()
                };
                self.phase_message = str_field(ev, "message").to_string();
                if self.phase == "connected" {
                    if let Some(t) = ev.get("transport").and_then(Value::as_str) {
                        self.transport = Some(t.to_string());
                    }
                } else if self.phase == "idle" {
                    self.connected = false;
                    self.transport = None;
                }
            }
            "connected" => {
                self.connected = true;
                self.transport = ev
                    .get("transport")
                    .and_then(Value::as_str)
                    .map(str::to_string);
                if let Some(n) = ev.get("deviceName").and_then(Value::as_str) {
                    if !n.is_empty() {
                        self.settings.device_name = n.to_string();
                    }
                }
            }
            "connection_error" => {
                let msg = str_field(ev, "message");
                let msg = if msg.is_empty() {
                    "Kesalahan koneksi."
                } else {
                    msg
                };
                self.toast(msg, ToastKind::Error, now);
                self.sidebar_notice(msg, "error", now);
            }
            "disconnected" => {
                self.connected = false;
                self.media_running = false;
                self.transport = None;
                self.media_reason = "disconnected".into();
                self.media_message.clear();
                if let Some(r) = ev.get("reason").and_then(Value::as_str) {
                    if !r.is_empty() {
                        self.toast(r, ToastKind::Info, now);
                    }
                }
            }
            "media_state" => {
                self.media_running = ev.get("running").and_then(Value::as_bool).unwrap_or(false);
                if self.media_running {
                    self.media_reason = "active".into();
                } else {
                    let r = str_field(ev, "reason");
                    self.media_reason = if r.is_empty() {
                        "disconnected".into()
                    } else {
                        r.to_string()
                    };
                }
                self.media_message = ev
                    .get("message")
                    .and_then(Value::as_str)
                    .map(str::to_string)
                    .unwrap_or_default();
                if !self.media_running
                    && (self.media_reason == "stalled" || self.media_reason == "error")
                {
                    self.connected = false;
                    self.transport = None;
                }
            }
            "clipboard" => self.on_clipboard_event(ev, now),
            "upload" => self.on_upload_event(ev, now),
            "idle_timeout" => {
                if let Some(n) = ev.get("seconds").and_then(Value::as_u64) {
                    self.settings.idle_seconds = n;
                }
            }
            "clipboard_state" => {
                self.clipboard_enabled = ev.get("enabled").and_then(Value::as_bool).unwrap_or(false);
                self.toast(
                    if self.clipboard_enabled {
                        "Sinkron clipboard diaktifkan."
                    } else {
                        "Sinkron clipboard dimatikan."
                    },
                    ToastKind::Info,
                    now,
                );
            }
            "notice" => {
                let kind = str_field(ev, "kind");
                let message = str_field(ev, "message");
                if kind.is_empty() && message.is_empty() {
                    // keep default info semantics from app.js
                }
                match kind {
                    "error" => {
                        self.toast(message, ToastKind::Error, now);
                        self.sidebar_notice(message, "error", now);
                    }
                    "warning" | "warn" => {
                        self.toast(message, ToastKind::Warn, now);
                    }
                    "success" => self.toast(message, ToastKind::Success, now),
                    _ => self.toast(message, ToastKind::Info, now),
                }
            }
            "cable_detected" => {
                // The wizard owns the stage: a cable plugged while the user
                // is in wizard (including settings shortcuts and repair) must
                // never stack the cable modal over it.
                if self.wizard_open {
                    return cmds;
                }
                self.cable_modal_open = true;
                let name = str_field(ev, "name");
                let name = if name.is_empty() { "iPhone" } else { name };
                self.cable_lead = format!(
                    "{name} terdeteksi lewat kabel. Mau memasangkan ulang atau melanjutkan remote lewat kabel?"
                );
            }
            "cable_gone" => {
                self.cable_modal_open = false;
            }
            _ => {}
        }
        cmds
    }

    /// Clears every transient wizard/pairing/cable field. `init_state` fires at
    /// startup and after a re-pair wipe, so no half-finished pairing state from
    /// the previous `data/` may leak into the fresh wizard.
    fn reset_wizard_session(&mut self) {
        self.wizard_ready = false;
        self.developer_mode = None;
        self.prepare_running = false;
        self.prepare_error.clear();
        self.prepare_msg.clear();
        self.wizard_scroll = 0.0;
        self.pair_running = false;
        self.pair_cancelled = false;
        self.finish_pending = false;
        self.pair_progress = None;
        self.pair_error = None;
        self.usb_scan_pending = false;
        self.next_usb_scan = None;
        self.ts_scan_pending = false;
        self.next_ts_scan = None;
        self.ts_touched = false;
        self.selected_ts = None;
        self.ts_ip.clear();
        self.ts_error = None;
        self.cred_error = None;
        self.wizard_pin.clear();
        self.wizard_password.clear();
        self.focus = FocusField::None;
        self.cable_modal_open = false;
    }

    fn on_init_state(&mut self, ev: &Value, now: Instant) -> Vec<Command> {
        self.reset_wizard_session();
        self.wizard_done = ev.get("wizardDone").and_then(Value::as_bool).unwrap_or(false);
        self.has_pairing = ev.get("hasPairing").and_then(Value::as_bool).unwrap_or(false);
        self.has_unlock = ev.get("hasUnlock").and_then(Value::as_bool).unwrap_or(false);
        if let Some(s) = ev.get("settings") {
            self.settings = SettingsState {
                clipboard_sync: true,
                ..Default::default()
            };
            self.settings.merge(s);
        }
        self.buttons = parse_buttons(ev);
        self.connected = ev.get("connected").and_then(Value::as_bool).unwrap_or(false);
        self.media_running = ev.get("mediaRunning").and_then(Value::as_bool).unwrap_or(false);
        self.transport = ev
            .get("transport")
            .and_then(Value::as_str)
            .map(str::to_string);
        self.phase = if self.connected {
            "connected".into()
        } else {
            "idle".into()
        };
        self.phase_message.clear();
        self.media_reason = if self.media_running {
            "active".into()
        } else {
            "disconnected".into()
        };
        self.media_message.clear();
        self.clipboard_enabled = self.settings.clipboard_sync;
        if !self.wizard_done {
            self.open_wizard_at(1, now)
        } else {
            self.close_wizard()
        }
    }

    fn on_pair_done(&mut self, ev: &Value, now: Instant) -> Vec<Command> {
        let cancelled = self.pair_cancelled;
        self.pair_running = false;
        self.pair_cancelled = false;
        self.pair_progress = None;
        let device_name = str_field(ev, "deviceName");
        let product_type = str_field(ev, "productType");
        let udid = str_field(ev, "udid");
        let warnings = warnings_text(ev);
        if !device_name.is_empty() {
            self.settings.device_name = device_name.to_string();
        }
        if !product_type.is_empty() {
            self.settings.product_type = product_type.to_string();
        }
        if !udid.is_empty() {
            self.settings.udid = udid.to_string();
        }
        self.has_pairing = true;
        if !warnings.is_empty() {
            self.toast(&warnings, ToastKind::Warn, now);
        }
        if cancelled || !self.wizard_open {
            // The pairing result arrived after the wizard was closed or
            // cancelled. Keep the remembered device identity, but never
            // reopen or advance a closed wizard.
            self.wizard_ready = false;
            self.prepare_running = false;
            self.developer_mode = None;
            return Vec::new();
        }
        self.pair_error = None;
        self.developer_mode = ev.get("developerMode").and_then(Value::as_bool);
        self.wizard_ready = false;
        self.prepare_error.clear();
        self.prepare_running = true;
        self.prepare_msg = "Memeriksa status Developer Mode…".into();
        self.set_wizard_step(2, now)
    }

    /// Advances deadline-driven UI (toasts, clip card, notice, cable auto-hide).
    /// Returns true when the visible state changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let mut dirty = false;
        let before = self.toasts.len();
        self.toasts
            .retain(|t| now.duration_since(t.created) < TOAST_LIFETIME + TOAST_FADE);
        if self.toasts.len() != before {
            dirty = true;
        }
        if let Some(n) = &self.notice {
            if now >= n.expires {
                self.notice = None;
                dirty = true;
            }
        }
        if let Some(deadline) = self.clip.hide_at {
            if now >= deadline {
                self.clip.hide_at = None;
                if !self.clip.active && self.clip.visible {
                    self.hide_clip_card();
                    dirty = true;
                }
            }
        }
        if let Some((_, at)) = &self.flash_button {
            if now.duration_since(*at) >= Duration::from_millis(180) {
                self.flash_button = None;
                dirty = true;
            }
        }
        if let Some(at) = self.settings_clicked {
            if now.duration_since(at) >= Duration::from_millis(180) {
                self.settings_clicked = None;
            }
        }
        dirty
    }

    /// True while something on screen animates and needs periodic repaint.
    pub fn animating(&self, now: Instant) -> bool {
        if !self.toasts.is_empty() || self.notice.is_some() {
            return true;
        }
        if self.clip.visible && (self.clip.active || self.clip.hide_at.is_some()) {
            return true;
        }
        if self.flash_button.is_some() || self.settings_clicked.is_some() {
            return true;
        }
        if self.focus != FocusField::None {
            return true;
        }
        if self.overlay_spinning() || self.spinner_visible() {
            return true;
        }
        let _ = now;
        false
    }

    /// True when the overlay orb spins (connecting or switching connection)
    /// rather than resting as a quiet diamond.
    pub fn overlay_spinning(&self) -> bool {
        if self.should_stream() || self.media_running || !self.wizard_done {
            return false;
        }
        if self.connected {
            return matches!(self.media_reason.as_str(), "reconnecting" | "stalled");
        }
        matches!(
            self.phase.as_str(),
            "connecting" | "wifi" | "tailscale" | "reconnecting"
        )
    }

    /// True while any progress box with a spinner is on screen.
    pub fn spinner_visible(&self) -> bool {
        if self.wizard_open {
            match self.wizard_step {
                1 if self.pair_progress.is_some() => return true,
                2 if self.prepare_running => return true,
                _ => {}
            }
        }
        false
    }
}

/// Overlay text state produced by `renderOverlay`.
#[derive(Clone, Debug, Default)]
pub struct OverlayView {
    pub hidden: bool,
    pub title: String,
    pub sub: String,
    pub action_label: String,
    pub quiet: bool,
}

fn parse_usb_list(ev: &Value) -> Vec<UsbDevice> {
    ev.get("devices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|d| UsbDevice {
                    udid: str_field(d, "udid").to_string(),
                    name: str_field(d, "name").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_tailscale_list(ev: &Value) -> Vec<TailscaleDevice> {
    ev.get("devices")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|d| TailscaleDevice {
                    hostname: str_field(d, "hostname").to_string(),
                    dns_name: str_field(d, "dns_name").to_string(),
                    ip: str_field(d, "ip").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn parse_buttons(ev: &Value) -> Vec<RailButton> {
    ev.get("buttons")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .map(|b| RailButton {
                    id: str_field(b, "id").to_string(),
                    symbol: str_field(b, "symbol").to_string(),
                })
                .collect()
        })
        .unwrap_or_default()
}

fn warnings_text(ev: &Value) -> String {
    ev.get("warnings")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn fmt_bytes_matches_viewer() {
        assert_eq!(fmt_bytes(0), "0 B");
        assert_eq!(fmt_bytes(1023), "1023 B");
        assert_eq!(fmt_bytes(1024), "1 KB");
        assert_eq!(fmt_bytes(1536), "1.5 KB");
        assert_eq!(fmt_bytes(10 * 1024 * 1024), "10.0 MB");
        assert_eq!(fmt_bytes(150 * 1024 * 1024), "150 MB");
        assert_eq!(fmt_bytes(1024 * 1024 * 1024), "1 GB");
        assert_eq!(fmt_bytes(1024_u64.pow(4)), "1 TB");
    }

    #[test]
    fn wizard_flow_events_port_state() {
        let mut s = UiState::default();
        let now = Instant::now();
        let cmds = s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": false,
                "hasPairing": false,
                "hasUnlock": false,
                "settings": {"deviceName": "Widew", "udid": "U1", "clipboardSync": true, "idleSeconds": 50},
                "buttons": [{"id":"home","label":"Home","symbol":"house"}],
                "connected": false,
                "mediaRunning": false
            }),
            now,
        );
        assert!(s.wizard_open);
        assert_eq!(s.wizard_step, 1);
        assert!(cmds.iter().any(|c| matches!(c, Command::ListUsb)));
        s.on_engine_event("usb_list", &json!({"devices":[{"udid":"U1","name":"iPhone Wid"}]}), now);
        assert_eq!(s.selected_usb.as_deref(), Some("U1"));
        assert!(!s.usb_force_extras);
        s.on_engine_event("pair_done", &json!({"purpose":"wizard","udid":"U1","deviceName":"iPhone Wid","productType":"iPhone15,5"}), now);
        assert_eq!(s.wizard_step, 2);
        assert!(s.prepare_running);
        s.on_engine_event("wizard_ready", &json!({}), now);
        assert!(s.wizard_ready);
        s.on_engine_event("wizard_error", &json!({"field":"tailscaleIp","message":"IP salah"}), now);
        assert_eq!(s.wizard_step, 3);
        assert_eq!(s.ts_error.as_deref(), Some("IP salah"));
        s.on_engine_event("wizard_done", &json!({"settings":{"deviceName":"iPhone Wid"}}), now);
        assert!(!s.wizard_open);
        assert!(s.wizard_done);
    }

    #[test]
    fn wizard_polls_usb_and_tailscale_on_its_own() {
        let mut s = UiState::default();
        let now = Instant::now();
        let cmds = s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": false,
                "hasPairing": false,
                "hasUnlock": false,
                "settings": {},
                "buttons": [],
                "connected": false,
                "mediaRunning": false
            }),
            now,
        );
        assert!(cmds.iter().any(|c| matches!(c, Command::ListUsb)));
        assert!(s.needs_scan_timer());
        assert!(s.poll_scans(now + Duration::from_millis(1499)).is_empty());
        assert!(s.poll_scans(now + Duration::from_millis(2000)).is_empty(), "scan is already in flight");
        s.on_engine_event("usb_list", &json!({"devices":[{"udid":"U1","name":"iPhone"}]}), now);
        let cmds = s.poll_scans(now + Duration::from_millis(1500));
        assert!(cmds.iter().any(|c| matches!(c, Command::ListUsb)));
        assert!(s.poll_scans(now + Duration::from_millis(1600)).is_empty());
        s.on_engine_event("usb_error", &json!({"message":"no"}).clone(), now);

        let cmds = s.set_wizard_step(3, now);
        assert!(cmds.iter().any(|c| matches!(c, Command::ListTailscale)));
        assert!(s.poll_scans(now + Duration::from_millis(1000)).is_empty());
        s.on_engine_event("tailscale_list", &json!({"devices":[]}), now);
        assert!(s.poll_scans(now + Duration::from_millis(5999)).is_empty());
        let cmds = s.poll_scans(now + Duration::from_millis(6000));
        assert!(cmds.iter().any(|c| matches!(c, Command::ListTailscale)));
        assert!(s.poll_scans(now + Duration::from_millis(6100)).is_empty());
        s.on_engine_event("tailscale_error", &json!({"message":"down"}), now);
        let cmds = s.poll_scans(now + Duration::from_millis(12000));
        assert!(cmds.iter().any(|c| matches!(c, Command::ListTailscale)));
        let cmds = s.close_wizard();
        assert!(cmds.iter().any(|c| matches!(c, Command::WizardClose)));
        assert!(!s.needs_scan_timer());
        assert!(s.poll_scans(now + Duration::from_millis(60000)).is_empty());
    }

    #[test]
    fn developer_guide_hides_once_mode_is_active() {
        let mut s = UiState::default();
        assert!(s.developer_guide_visible());
        s.developer_mode = Some(false);
        assert!(s.developer_guide_visible());
        s.developer_mode = Some(true);
        assert!(!s.developer_guide_visible());
        s.developer_mode = None;
        s.wizard_ready = true;
        assert!(!s.developer_guide_visible());
        s.wizard_ready = false;

        let now = Instant::now();
        s.pair_running = true;
        s.wizard_open = true;
        s.on_engine_event(
            "pair_done",
            &json!({"purpose":"wizard","udid":"U1","deviceName":"iPhone","productType":"iPhone15,5","developerMode":true}),
            now,
        );
        assert_eq!(s.developer_mode, Some(true));
        assert!(!s.developer_guide_visible());
        assert_eq!(s.wizard_step, 2);
    }

    #[test]
    fn tailscale_selection_prefers_short_dns_and_saved_ip() {
        let mut s = UiState {
            wizard_open: true,
            ..Default::default()
        };
        s.settings.tailscale_ip = "100.64.0.9".into();
        s.on_engine_event(
            "tailscale_list",
            &json!({"devices":[
                {"hostname":"phone","dns_name":"iphone-widi.tail.ts.net","ip":"100.64.0.2"},
                {"hostname":"ipad","dns_name":"ipad-rumah.tail.ts.net","ip":"100.64.0.9"}
            ]}),
            Instant::now(),
        );
        assert_eq!(s.selected_ts.as_deref(), Some("100.64.0.9"));
        assert_eq!(s.ts_ip, "100.64.0.9");
        assert_eq!(s.ts_devices[0].short_label(), "iphone-widi");
        let (host, name, ip) = s.ts_selection();
        assert_eq!(host, "ipad-rumah.tail.ts.net");
        assert_eq!(name, "ipad");
        assert_eq!(ip, "100.64.0.9");
    }

    #[test]
    fn clipboard_progress_and_timers() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_clipboard_event(
            &json!({"type":"progress","direction":"host_to_device","phase":"progress","done":512,"total":1024}),
            now,
        );
        assert!(s.clip.visible && s.clip.active);
        assert_eq!(s.clip.pct, 50.0);
        assert_eq!(s.clip.sub, "512 B dari 1 KB (50%)");
        s.on_clipboard_event(
            &json!({"type":"progress","direction":"host_to_device","phase":"done","done":1024,"total":1024}),
            now,
        );
        assert_eq!(s.clip.kind, ClipKind::Done);
        assert_eq!(s.clip.title, "Menyalin ke iPhone");
        assert_eq!(s.clip.sub, "1 KB · selesai");
        assert!(!s.tick(now + Duration::from_millis(899)));
        assert!(s.tick(now + Duration::from_millis(901)));
        assert!(!s.clip.visible);
    }

    #[test]
    fn clipboard_progress_uses_producer_percentage_and_device_direction() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_clipboard_event(
            &json!({"type":"progress","direction":"host_to_device","phase":"progress","stage":"data","done":536870912,"total":1073741824,"pct":50}),
            now,
        );
        assert!(s.clip.visible && s.clip.active);
        assert_eq!(s.clip.title, "Menyalin ke iPhone");
        assert_eq!(s.clip.pct, 50.0);
        assert_eq!(s.clip.sub, "512 MB dari 1 GB (50%)");
        s.on_clipboard_event(
            &json!({"type":"progress","direction":"device_to_host","phase":"progress","stage":"data","done":805306368,"total":1073741824,"pct":75}),
            now,
        );
        assert_eq!(s.clip.title, "Menyalin dari iPhone");
        assert_eq!(s.clip.pct, 75.0);
        assert_eq!(s.clip.sub, "768 MB dari 1 GB (75%)");
        assert_eq!(s.clip.kind, ClipKind::Progress);
    }

    #[test]
    fn host_file_rejections_are_sidebar_warnings() {
        let mut s = UiState::default();
        let now = Instant::now();
        for kind in [
            "host_file_multiple",
            "host_file_empty",
            "host_file_too_large",
            "host_file_unknown_type",
            "host_file_verify_failed",
        ] {
            s.on_clipboard_event(
                &json!({"type":"notice","kind":kind,"message":"x"}),
                now,
            );
            let notice = s.notice.as_ref().expect("sidebar notice");
            assert_eq!(notice.kind, "warning", "{kind}");
            assert_eq!(notice.message, "x", "{kind}");
        }
    }

    #[test]
    fn overlay_branches_match_reference() {
        let mut s = UiState::default();
        let v = s.overlay();
        assert_eq!(v.title, "Wizard belum selesai");
        assert_eq!(v.action_label, "Buka Wizard");
        s.wizard_done = true;
        s.settings.device_name = "Widew".into();
        s.toasts.clear();
        let v = s.overlay();
        assert_eq!(v.title, "Widew");
        assert_eq!(v.action_label, "Hubungkan");
        s.connected = true;
        s.media_reason = "paused".into();
        let v = s.overlay();
        assert_eq!(v.title, "Stream dijeda");
        assert_eq!(v.action_label, "Lanjutkan Stream");
        s.media_reason = "stalled".into();
        let v = s.overlay();
        assert_eq!(v.title, "Switching Connection");
        assert!(!v.quiet);
        assert!(v.action_label.is_empty());
        s.media_reason = "reconnecting".into();
        let v = s.overlay();
        assert_eq!(v.title, "Switching Connection");
        assert!(!v.quiet);
        assert!(v.action_label.is_empty());
        s.connected = false;
        s.phase = "reconnecting".into();
        let v = s.overlay();
        assert_eq!(v.title, "Switching Connection");
        assert!(!v.quiet);
        assert!(s.overlay_spinning());
    }

    #[test]
    fn idle_timeout_cycles_minutes_and_zero_stays_always_on() {
        assert_eq!(idle_timeout_label(0), "Selalu aktif");
        assert_eq!(idle_timeout_label(60), "1 menit");
        assert_eq!(idle_timeout_label(120), "2 menit");
        assert_eq!(next_idle_timeout(0), 60);
        assert_eq!(next_idle_timeout(60), 120);
        assert_eq!(next_idle_timeout(3600), 0);
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": true,
                "hasPairing": true,
                "settings": {"idleSeconds": 0},
                "buttons": [],
                "connected": false,
                "mediaRunning": false
            }),
            now,
        );
        assert_eq!(s.settings.idle_seconds, 0);
        s.on_engine_event("idle_timeout", &json!({"seconds": 120}), now);
        assert_eq!(s.settings.idle_seconds, 120);
    }

    #[test]
    fn begin_finish_blocks_double_submit_until_a_result_arrives() {
        let mut s = UiState::default();
        let now = Instant::now();
        assert!(s.begin_finish());
        assert!(!s.begin_finish());
        s.on_engine_event(
            "wizard_error",
            &json!({"field":"pin","message":"PIN harus 4-8 digit angka."}),
            now,
        );
        assert!(!s.finish_pending);
        assert!(s.begin_finish());
        assert!(!s.begin_finish());
        s.on_engine_event(
            "wizard_done",
            &json!({"settings":{},"buttons":[]}),
            now,
        );
        assert!(!s.finish_pending);
    }

    #[test]
    fn pair_done_with_closed_wizard_keeps_it_closed_and_idle() {
        let mut s = UiState::default();
        let now = Instant::now();
        let step = s.wizard_step;
        s.pair_running = true;
        s.wizard_open = false;
        let cmds = s.on_engine_event(
            "pair_done",
            &json!({
                "purpose":"wizard",
                "udid":"U9",
                "deviceName":"iPhone 17",
                "productType":"iPhone18,1",
                "developerMode":true
            }),
            now,
        );
        assert!(cmds.is_empty());
        assert!(!s.pair_running);
        assert!(!s.wizard_open, "a closed wizard must not reopen on late pair_done");
        assert_eq!(s.wizard_step, step);
        assert!(!s.wizard_ready);
        assert!(!s.prepare_running);
        assert_eq!(s.developer_mode, None);
        assert_eq!(s.settings.udid, "U9");
        assert_eq!(s.settings.device_name, "iPhone 17");
        assert_eq!(s.settings.product_type, "iPhone18,1");
        assert!(s.has_pairing);
    }

    #[test]
    fn cancelled_pair_done_does_not_advance_an_open_wizard() {
        let mut s = UiState {
            wizard_open: true,
            ..Default::default()
        };
        let now = Instant::now();
        let step = s.wizard_step;
        s.pair_running = true;
        s.pair_cancelled = true;
        let cmds = s.on_engine_event(
            "pair_done",
            &json!({
                "purpose":"wizard",
                "udid":"U1",
                "deviceName":"iPhone",
                "productType":"iPhone15,5",
                "developerMode":true
            }),
            now,
        );
        assert!(cmds.is_empty());
        assert!(!s.pair_cancelled);
        assert!(!s.prepare_running);
        assert_eq!(s.wizard_step, step);
        assert_eq!(s.developer_mode, None);
        assert_eq!(s.settings.udid, "U1");
    }

    #[test]
    fn prepare_events_are_ignored_while_the_wizard_is_closed() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_engine_event("wizard_prepare_progress", &json!({"message":"prepare"}), now);
        assert!(!s.prepare_running);
        assert!(s.prepare_msg.is_empty());
        s.on_engine_event("wizard_ready", &json!({}), now);
        assert!(!s.wizard_ready);
        assert_eq!(s.developer_mode, None);
        s.on_engine_event("wizard_prepare_error", &json!({"message":"fail"}), now);
        assert!(!s.prepare_running);
        assert!(s.prepare_error.is_empty());

        s.wizard_open = true;
        s.on_engine_event("wizard_prepare_progress", &json!({"message":"prepare"}), now);
        assert!(s.prepare_running);
        assert_eq!(s.prepare_msg, "prepare");
        s.on_engine_event("wizard_ready", &json!({}), now);
        assert!(s.wizard_ready);
        assert!(!s.prepare_running);
        s.on_engine_event("pair_error", &json!({"message":"boom"}), now);
        assert_eq!(s.pair_error.as_deref(), Some("boom"));
    }

    #[test]
    fn pair_progress_only_lands_while_the_wizard_is_open() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_engine_event(
            "pair_progress",
            &json!({"stage":"connecting","message":"Mencari iPhone"}),
            now,
        );
        assert!(s.pair_progress.is_none());
        s.wizard_open = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"stage":"connecting","message":"Mencari iPhone"}),
            now,
        );
        let p = s.pair_progress.as_ref().unwrap();
        assert_eq!(p.stage, "connecting");
        assert_eq!(p.message, "Mencari iPhone");
    }

    #[test]
    fn cable_gone_closes_the_cable_modal() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(s.cable_modal_open);
        s.on_engine_event("cable_gone", &json!({}), now);
        assert!(!s.cable_modal_open);
    }

    #[test]
    fn wizard_open_suppresses_cable_modal_and_closes_any_open_prompt() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(s.cable_modal_open);

        let cmds = s.open_wizard_at(1, now);
        assert!(s.wizard_open);
        assert!(!s.cable_modal_open);
        assert!(cmds.iter().any(|c| matches!(c, Command::WizardOpen)));

        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(!s.cable_modal_open, "cable must not stack over an open wizard");

        s.on_engine_event("cable_gone", &json!({}), now);
        assert!(!s.cable_modal_open);
    }

    #[test]
    fn wizard_close_returns_wizard_close_command() {
        let mut s = UiState {
            wizard_open: true,
            finish_pending: true,
            focus: FocusField::Pin,
            ..Default::default()
        };
        let cmds = s.close_wizard();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Command::WizardClose));
        assert!(!s.wizard_open);
        assert!(!s.finish_pending);
        assert_eq!(s.focus, FocusField::None);
    }
}
