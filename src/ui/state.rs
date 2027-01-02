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
/// Upper bound for credential and Tailscale address fields, shared by typing
/// and paste so a stuck key or huge clipboard payload cannot stall paint.
pub(super) const MAX_FIELD_CHARS: usize = 4096;

#[derive(Clone, Debug, Default)]
pub struct SettingsState {
    pub device_name: String,
    pub product_type: String,
    pub udid: String,
    pub tailscale_host: String,
    pub tailscale_name: String,
    pub tailscale_ip: String,
    pub idle_seconds: u64,
    pub unlock_secret: String,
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
        if let Some(n) = v.get("idleSeconds").and_then(Value::as_u64) {
            self.idle_seconds = n;
        }
        if let Some(s) = v.get("unlockSecret").and_then(Value::as_str) {
            self.unlock_secret = s.to_string();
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
    Cred,
    SettingsCred,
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

/// Maps engine progress stage keys to the heading shown in the pairing card.
/// Unknown keys stay out of the UI instead of leaking protocol identifiers.
fn pair_stage_label(stage: &str) -> &'static str {
    match stage {
        "connecting" => "Menghubungkan",
        "waiting_trust" => "Menunggu Trust",
        "waiting_unlock" => "iPhone terkunci",
        "saving" => "Menyimpan pairing",
        "remote_pairing" => "Menyiapkan Remote Pairing",
        "wifi_enable" => "Mengaktifkan Wi-Fi",
        _ => "Memproses…",
    }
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
    /// Paired iPhone currently attached over USB, as reported by the engine.
    /// Settings only enables Re-pair while this is true.
    pub usb_present: bool,
    pub phase: String,
    pub phase_message: String,
    pub media_reason: String,
    pub media_message: String,
    pub settings_open: bool,
    pub wizard_ready: bool,
    /// Last Developer Mode status reported for the just-paired iPhone.
    pub developer_mode: Option<bool>,
    pub prepare_running: bool,
    pub prepare_error: String,
    pub prepare_msg: String,
    pub wizard_step: u8,
    pub wizard_open: bool,
    /// Monotonic id of the open wizard instance. Bumped on open and close;
    /// engine events must echo the current id to touch wizard state.
    pub wizard_id: u64,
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
    pub ts_scan_pending: bool,
    pub next_ts_scan: Option<Instant>,
    pub ts_error: Option<String>,
    pub cred_error: Option<String>,
    /// Single unlock credential typed in the wizard (empty = no password).
    pub wizard_secret: String,
    /// Direct credential editor in the settings sheet.
    pub settings_secret: String,
    pub settings_secret_original: String,
    /// Last credential value sent to the engine with `SetUnlockSecret`; used
    /// to recognise the matching `settings_updated` reply and drop stale ones.
    pub settings_secret_pending: Option<String>,
    pub focus: FocusField,
    pub focus_since: Instant,
    /// The entire focused field is selected (Ctrl+A): the next typed or
    /// pasted text replaces it, and Backspace/Delete clear it.
    pub field_selected: bool,

    /// Set when Finish was sent and no `wizard_done`/`wizard_error` came back
    /// yet; blocks a double-click from sending a second FinishWizard.
    pub finish_pending: bool,
    pub cable_modal_open: bool,
    pub cable_lead: String,
    pub confirm_open: bool,
    pub confirm_kind: Option<ConfirmKind>,

    pub overlay_action: OverlayAction,
    pub clip: ClipCard,
    pub toasts: Vec<Toast>,
    pub notice: Option<Notice>,

    pub flash_button: Option<(String, Instant)>,
    pub field_blink: Instant,
}

/// Which destructive action the yes/no confirmation modal is guarding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConfirmKind {
    SettingsRepair,
    CableRepair,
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
            settings: SettingsState::default(),
            buttons: Vec::new(),
            connected: false,
            media_running: false,
            transport: None,
            usb_present: false,
            phase: "idle".into(),
            phase_message: String::new(),
            media_reason: "disconnected".into(),
            media_message: String::new(),
            settings_open: false,
            wizard_ready: false,
            developer_mode: None,
            prepare_running: false,
            prepare_error: String::new(),
            prepare_msg: String::new(),
            wizard_step: 1,
            wizard_open: false,
            wizard_id: 0,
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
            ts_scan_pending: false,
            next_ts_scan: None,
            ts_error: None,
            cred_error: None,
            wizard_secret: String::new(),
            settings_secret: String::new(),
            settings_secret_original: String::new(),
            settings_secret_pending: None,
            focus: FocusField::None,
            focus_since: Instant::now(),
            field_selected: false,
            finish_pending: false,
            cable_modal_open: false,
            cable_lead: "Pilih mau memasangkan ulang atau melanjutkan remote lewat kabel.".into(),
            confirm_open: false,
            confirm_kind: None,
            overlay_action: OverlayAction::None,
            clip: ClipCard::default(),
            toasts: Vec::new(),
            notice: None,
            flash_button: None,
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

fn grow_field(target: &mut String, ch: char) -> bool {
    if target.chars().count() >= MAX_FIELD_CHARS {
        return false;
    }
    target.push(ch);
    true
}

fn insert_pasted(target: &mut String, text: &str, replace_selected: bool) -> bool {
    let mut clean = text.chars().filter(|c| !c.is_control());
    if replace_selected {
        let chars: Vec<char> = clean.take(MAX_FIELD_CHARS).collect();
        if chars.is_empty() {
            return false;
        }
        target.clear();
        target.extend(chars);
        return true;
    }
    let room = MAX_FIELD_CHARS.saturating_sub(target.chars().count());
    if room == 0 {
        return false;
    }
    let before = target.len();
    target.extend(clean.by_ref().take(room));
    target.len() != before
}

fn str_field<'a>(v: &'a Value, key: &str) -> &'a str {
    v.get(key).and_then(Value::as_str).unwrap_or("")
}

fn event_wizard_id(v: &Value) -> Option<u64> {
    v.get("wizardId").and_then(Value::as_u64)
}

impl UiState {
    /// True when a wizard-scoped event belongs to the currently open wizard.
    /// Untagged events (older tests/fixtures) are accepted while open; every
    /// engine event carries `wizardId` so stale results from a closed wizard
    /// instance are dropped.
    fn wizard_event_is_current(&self, ev: &Value) -> bool {
        self.wizard_open && event_wizard_id(ev).is_none_or(|id| id == self.wizard_id)
    }

    pub fn should_stream(&self) -> bool {
        self.connected && self.media_running
    }

    pub fn any_modal_open(&self) -> bool {
        self.wizard_open || self.cable_modal_open || self.settings_open || self.confirm_open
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
                    sub = "Layar iPhone tidak berubah beberapa saat, jadi stream dimatikan agar iPhone tidak selalu aktif. Tekan Lanjutkan untuk melanjutkan.".into();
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
        } else if matches!(self.media_reason.as_str(), "reconnecting" | "stalled") {
            // A torn-down session clears `connected`, but the media reason is
            // still the best description of what happened on screen.
            title = "Switching Connection".into();
            sub = "Menyambung ulang ke iPhone secara otomatis.".into();
            quiet = false;
            self.overlay_action = OverlayAction::None;
        } else if self.media_reason == "error" {
            title = "Stream layar gagal".into();
            sub = if self.media_message.is_empty() {
                "Tekan Hubungkan untuk mencoba lagi.".into()
            } else {
                self.media_message.clone()
            };
            action_label = "Hubungkan".into();
            self.overlay_action = OverlayAction::Connect;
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
        // A reply from a save sent before a forced close must not close or
        // toast over the freshly opened sheet; only a save sent by this
        // editor session can confirm it.
        self.settings_secret_pending = None;
        self.sync_settings_credential();
        self.close_confirm();
        self.settings_open = true;
    }

    pub fn close_settings(&mut self) {
        self.settings_open = false;
        self.settings_secret_pending = None;
        self.clear_focus();
    }

    /// Force-closes the sheet because another modal takes the stage (wizard
    /// shortcut or cable prompt). A dirty credential is still sent for saving
    /// so typed input is not silently discarded; a duplicate save already in
    /// flight for the same value is not resent.
    pub fn close_settings_saving_dirty(&mut self) -> Option<Command> {
        // Only an open editor has anything to save; repeated forced closes
        // after the sheet is already gone must not re-emit the same save.
        if !self.settings_open {
            return None;
        }
        let mut cmd = None;
        if self.settings_credential_dirty() {
            let secret = self.settings_secret.clone();
            if self.settings_secret_pending.as_deref() != Some(secret.as_str()) {
                self.settings_secret_pending = Some(secret.clone());
                cmd = Some(Command::SetUnlockSecret { secret });
            }
        }
        self.close_settings();
        cmd
    }

    // ---- confirm ---------------------------------------------------------

    pub fn open_confirm(&mut self, kind: ConfirmKind) {
        self.confirm_kind = Some(kind);
        self.confirm_open = true;
        self.clear_focus();
    }

    pub fn close_confirm(&mut self) {
        self.confirm_open = false;
        self.confirm_kind = None;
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
            && !self.pair_running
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
        self.clear_focus();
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
        let mut cmds = Vec::new();
        if let Some(cmd) = self.close_settings_saving_dirty() {
            cmds.push(cmd);
        }
        self.close_confirm();
        self.cable_modal_open = false;
        self.usb_present = false;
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
        self.wizard_id = self.wizard_id.wrapping_add(1);
        let wizard_id = self.wizard_id;
        self.wizard_open = true;
        self.render_usb_selection();
        self.apply_tailscale_selection();
        cmds.push(Command::WizardOpen { id: wizard_id });
        cmds.extend(self.set_wizard_step(step, now));
        if step == 1 {
            cmds.extend(self.refresh_usb(now));
        }
        cmds
    }

    pub fn close_wizard(&mut self) -> Vec<Command> {
        self.wizard_id = self.wizard_id.wrapping_add(1);
        self.wizard_open = false;
        self.finish_pending = false;
        self.clear_focus();
        // Mirror the engine: closing cancels an in-flight readiness check and
        // pairing task, so no spinner or pending result survives a reopen.
        if self.prepare_running {
            self.prepare_running = false;
            self.wizard_ready = false;
        }
        self.prepare_msg.clear();
        self.prepare_error.clear();
        self.pair_running = false;
        self.pair_cancelled = false;
        self.pair_progress = None;
        // No scan scheduled for this wizard may keep polling or keep a
        // spinner armed after it closes.
        self.usb_scan_pending = false;
        self.next_usb_scan = None;
        self.ts_scan_pending = false;
        self.next_ts_scan = None;
        self.close_confirm();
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

    // Single unlock credential lives on the state so the renderer can mask it.
    pub fn pin_clear(&mut self) {
        self.wizard_secret.clear();
        if self.focus == FocusField::Cred {
            self.field_selected = false;
        }
    }

    /// Syncs the settings credential editor with the engine snapshot.
    pub fn sync_settings_credential(&mut self) {
        self.settings_secret_original = self.settings.unlock_secret.clone();
        self.settings_secret = self.settings.unlock_secret.clone();
        if self.focus == FocusField::SettingsCred {
            self.field_selected = false;
        }
    }

    /// True when the settings credential field differs from the stored one,
    /// flipping the sheet CTA from "Selesai" to "Simpan".
    pub fn settings_credential_dirty(&self) -> bool {
        self.settings_secret != self.settings_secret_original
    }

    fn focused_field_is_empty(&self) -> bool {
        match self.focus {
            FocusField::TsIp => self.ts_ip.is_empty(),
            FocusField::Cred => self.wizard_secret.is_empty(),
            FocusField::SettingsCred => self.settings_secret.is_empty(),
            FocusField::None => true,
        }
    }

    pub fn clear_focus(&mut self) {
        self.focus = FocusField::None;
        self.field_selected = false;
    }

    pub fn focus_field(&mut self, field: FocusField, now: Instant) {
        if self.focus != field {
            self.field_selected = false;
        }
        self.focus = field;
        self.focus_since = now;
        self.field_blink = now;
    }

    /// Selects the whole focused field (Ctrl+A). Returns true when the
    /// selection state changed so the shell repaints the highlight.
    pub fn select_all(&mut self, now: Instant) -> bool {
        if self.focus == FocusField::None || self.focused_field_is_empty() {
            self.field_selected = false;
            return false;
        }
        self.field_blink = now;
        if self.field_selected {
            return false;
        }
        self.field_selected = true;
        true
    }

    pub fn type_char(&mut self, ch: char, now: Instant) -> bool {
        let mut changed = false;
        if !ch.is_control() {
            match self.focus {
                FocusField::TsIp => {
                    if self.field_selected && !self.ts_ip.is_empty() {
                        self.ts_ip.clear();
                        self.ts_ip.push(ch);
                        self.ts_ip_edited();
                        changed = true;
                    } else {
                        self.field_selected = false;
                        if grow_field(&mut self.ts_ip, ch) {
                            self.ts_ip_edited();
                            changed = true;
                        }
                    }
                }
                FocusField::Cred => {
                    if self.field_selected && !self.wizard_secret.is_empty() {
                        self.wizard_secret.clear();
                        self.wizard_secret.push(ch);
                        changed = true;
                    } else {
                        self.field_selected = false;
                        changed = grow_field(&mut self.wizard_secret, ch);
                    }
                }
                FocusField::SettingsCred => {
                    if self.field_selected && !self.settings_secret.is_empty() {
                        self.settings_secret.clear();
                        self.settings_secret.push(ch);
                        changed = true;
                    } else {
                        self.field_selected = false;
                        changed = grow_field(&mut self.settings_secret, ch);
                    }
                }
                FocusField::None => {}
            }
        }
        if changed {
            self.field_selected = false;
            self.field_blink = now;
        }
        changed
    }

    /// Inserts clipboard text into the focused field, stripping control
    /// characters so a copied line ending or password-manager note cannot
    /// produce a value the engine will reject later. Capped to keep a huge
    /// clipboard payload from stalling the paint loop.
    pub fn paste_text(&mut self, text: &str, now: Instant) -> bool {
        let mut changed = false;
        match self.focus {
            FocusField::TsIp => {
                let mut chars: Vec<char> = text
                    .trim()
                    .chars()
                    .filter(|c| !c.is_control())
                    .collect();
                if chars.is_empty() {
                    return false;
                }
                if self.field_selected {
                    chars.truncate(MAX_FIELD_CHARS);
                    if !chars.is_empty() {
                        self.ts_ip.clear();
                        self.ts_ip.extend(chars);
                        self.ts_ip_edited();
                        changed = true;
                    }
                } else {
                    let current = self.ts_ip.chars().count();
                    let room = MAX_FIELD_CHARS.saturating_sub(current);
                    chars.truncate(room);
                    if !chars.is_empty() {
                        self.ts_ip.extend(chars);
                        self.ts_ip_edited();
                        changed = true;
                    }
                }
            }
            FocusField::Cred => {
                changed = insert_pasted(&mut self.wizard_secret, text, self.field_selected);
            }
            FocusField::SettingsCred => {
                changed = insert_pasted(&mut self.settings_secret, text, self.field_selected);
            }
            FocusField::None => {}
        }
        if changed {
            self.field_selected = false;
            self.field_blink = now;
        }
        changed
    }

    pub fn backspace(&mut self, now: Instant) -> bool {
        let mut changed = false;
        match self.focus {
            FocusField::TsIp => {
                if self.field_selected {
                    self.field_selected = false;
                    if !self.ts_ip.is_empty() {
                        self.ts_ip.clear();
                        self.ts_ip_edited();
                        changed = true;
                    }
                } else if self.ts_ip.pop().is_some() {
                    self.ts_ip_edited();
                    changed = true;
                }
            }
            FocusField::Cred => {
                if self.field_selected {
                    self.field_selected = false;
                    changed = !self.wizard_secret.is_empty();
                    self.wizard_secret.clear();
                } else {
                    changed = self.wizard_secret.pop().is_some();
                }
            }
            FocusField::SettingsCred => {
                if self.field_selected {
                    self.field_selected = false;
                    changed = !self.settings_secret.is_empty();
                    self.settings_secret.clear();
                } else {
                    changed = self.settings_secret.pop().is_some();
                }
            }
            FocusField::None => {}
        }
        if changed {
            self.field_blink = now;
        }
        changed
    }

    /// Forward Delete: with a full-field selection it clears the field; with
    /// only the trailing caret it behaves like a no-op (Windows users get
    /// Backspace for the character before the caret).
    pub fn delete_forward(&mut self, now: Instant) -> bool {
        if self.focus == FocusField::None {
            return false;
        }
        if !self.field_selected {
            return false;
        }
        self.field_selected = false;
        let mut changed = false;
        match self.focus {
            FocusField::TsIp => {
                if !self.ts_ip.is_empty() {
                    self.ts_ip.clear();
                    self.ts_ip_edited();
                    changed = true;
                }
            }
            FocusField::Cred => {
                changed = !self.wizard_secret.is_empty();
                self.wizard_secret.clear();
            }
            FocusField::SettingsCred => {
                changed = !self.settings_secret.is_empty();
                self.settings_secret.clear();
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
                    "host_text_too_large",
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
            "cancelled" => "cancelled",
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
    }

    // ---- engine events ---------------------------------------------------

    pub fn on_engine_event(&mut self, name: &str, ev: &Value, now: Instant) -> Vec<Command> {
        let mut cmds = Vec::new();
        match name {
            "init_state" => cmds = self.on_init_state(ev, now),
            "usb_list" => {
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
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
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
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
                if self.wizard_event_is_current(ev) && self.pair_running && !self.pair_cancelled {
                    let stage = str_field(ev, "stage");
                    let message = str_field(ev, "message");
                    self.pair_progress = Some(ProgressBox {
                        stage: pair_stage_label(stage).to_string(),
                        message: message.to_string(),
                    });
                }
            }
            "pair_done" => cmds = self.on_pair_done(ev, now),
            "wizard_prepare_progress" => {
                if self.wizard_event_is_current(ev) && self.prepare_running && !self.pair_running {
                    self.prepare_error.clear();
                    self.prepare_msg = str_field(ev, "message").to_string();
                }
            }
            "wizard_ready" => {
                // A readiness result queued just before a pairing took over the
                // stage must not mark the new pairing ready in the UI.
                if self.wizard_event_is_current(ev) && !self.pair_running {
                    self.wizard_ready = true;
                    self.developer_mode = Some(true);
                    self.prepare_running = false;
                    self.prepare_error.clear();
                }
            }
            "wizard_prepare_error" => {
                if self.wizard_event_is_current(ev) && !self.pair_running {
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
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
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
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
                self.ts_scan_pending = false;
                self.ts_devices = parse_tailscale_list(ev);
                let current_ip = self.ts_ip.trim().to_string();
                if let Some(sel) = &self.selected_ts {
                    if !self.ts_devices.iter().any(|d| &d.key() == sel) {
                        self.selected_ts = None;
                    }
                }
                if self.selected_ts.is_none() && !current_ip.is_empty() {
                    self.apply_tailscale_selection();
                }
                if self.selected_ts.is_none() && !self.ts_touched && current_ip.is_empty() {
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
                        self.ts_error = None;
                    }
                }
                self.ts_hint = if !self.ts_devices.is_empty() {
                    "Pilih perangkat Tailscale, atau isi IP manual di bawah.".into()
                } else {
                    "Tidak ada perangkat Tailscale ditemukan. Boleh dilewati atau isi IP manual.".into()
                };
            }
            "tailscale_error" => {
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
                self.ts_scan_pending = false;
                self.ts_devices.clear();
                self.selected_ts = None;
                let msg = str_field(ev, "message");
                let msg = if msg.is_empty() {
                    "Tailscale tidak tersedia.".to_string()
                } else {
                    msg.to_string()
                };
                self.ts_hint = format!("{msg} Boleh dilewati atau isi IP manual.");
            }
            "wizard_error" => {
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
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
                    "busy" => {
                        // Rejected Finish while pairing/prepare runs or the
                        // wizard already closed: clear pending above and show
                        // the reason on the current step without navigating.
                        self.cred_error = Some(msg);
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
                self.has_unlock = ev
                    .get("hasUnlock")
                    .and_then(Value::as_bool)
                    .unwrap_or(!self.settings.unlock_secret.is_empty());
                // A completion from an older wizard instance that raced with
                // close/reopen must not close the new wizard or clear its
                // pending Finish; only the global settings above land.
                if !self.wizard_event_is_current(ev) {
                    return cmds;
                }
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
                // The session is gone: no cable prompt, cable re-pair
                // confirmation or stale transfer card may linger over an idle
                // window.
                self.cable_modal_open = false;
                if self.confirm_kind == Some(ConfirmKind::CableRepair) {
                    self.close_confirm();
                }
                self.hide_clip_card();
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
                    && matches!(
                        self.media_reason.as_str(),
                        "stalled" | "error" | "reconnecting" | "disconnected"
                    )
                {
                    self.connected = false;
                    self.transport = None;
                    // These reasons mean the session is tearing down; the
                    // engine drops its late upload/clipboard events, so the
                    // progress card must not stay frozen as active.
                    self.hide_clip_card();
                }
            }
            "clipboard" => self.on_clipboard_event(ev, now),
            "upload" => self.on_upload_event(ev, now),
            "idle_timeout" => {
                if let Some(n) = ev.get("seconds").and_then(Value::as_u64) {
                    self.settings.idle_seconds = n;
                }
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
            "settings_updated" => {
                if ev.get("ok").and_then(Value::as_bool) == Some(false) {
                    // Rejected save (validation/vault error): the sheet stays
                    // open on the edited value. Drop the pending handshake only
                    // when this failure belongs to the save it is waiting for;
                    // a stale failure must not cancel a newer in-flight save.
                    let stale_failure = match (
                        self.settings_secret_pending.as_deref(),
                        ev.get("attempted").and_then(Value::as_str),
                    ) {
                        (Some(pending), Some(attempted)) => pending != attempted,
                        _ => false,
                    };
                    if !stale_failure {
                        self.settings_secret_pending = None;
                    }
                    return cmds;
                }
                if let Some(has) = ev.get("hasUnlock").and_then(Value::as_bool) {
                    self.has_unlock = has;
                }
                if let Some(s) = ev.get("unlockSecret").and_then(Value::as_str) {
                    let was_dirty = self.settings_credential_dirty();
                    self.settings.unlock_secret = s.to_string();
                    let matches_pending = self
                        .settings_secret_pending
                        .as_deref()
                        .map(|p| p.trim() == s);
                    if matches_pending == Some(false) {
                        // Reply for an older save while a newer one is in
                        // flight: the engine now stores `s`, but the newer
                        // edit stays in the editor and the sheet stays open.
                        self.settings_secret_original = s.to_string();
                        return cmds;
                    }
                    if matches_pending == Some(true) {
                        self.settings_secret_pending = None;
                        if self.settings_secret.trim() != s {
                            // The save landed, but the field was edited again
                            // while waiting for the reply; keep the newer edit
                            // and its dirty state instead of clobbering it.
                            self.settings_secret_original = s.to_string();
                            return cmds;
                        }
                        self.settings_secret = s.to_string();
                        self.settings_secret_original = s.to_string();
                        self.close_settings();
                        self.toast("Kredensial unlock disimpan.", ToastKind::Success, now);
                        return cmds;
                    }
                    // No save is awaited by this editor session (reply from a
                    // save whose sheet was force-closed or a reopened one):
                    // sync the stored snapshot, but never close a sheet that
                    // is open now and never clobber an unsaved edit.
                    if self.settings_open && was_dirty {
                        self.settings_secret_original = s.to_string();
                        return cmds;
                    }
                    self.settings_secret = s.to_string();
                    self.settings_secret_original = s.to_string();
                }
            }
            "usb_presence" => {
                let present = ev.get("present").and_then(Value::as_bool).unwrap_or(false);
                self.usb_present = present;
                if !present && self.confirm_kind == Some(ConfirmKind::SettingsRepair) {
                    // The cable disappeared while the destructive confirm was
                    // open; Re-pair is no longer available.
                    self.close_confirm();
                }
            }
            "cable_detected" => {
                // The wizard owns the stage: a cable plugged while the user
                // is in wizard (including settings shortcuts and repair) must
                // never stack the cable modal over it.
                if self.wizard_open {
                    return cmds;
                }
                self.usb_present = true;
                // The cable prompt sits above the settings sheet; save any
                // dirty credential and close the sheet and confirm so modals
                // never stack.
                if let Some(cmd) = self.close_settings_saving_dirty() {
                    cmds.push(cmd);
                }
                self.close_confirm();
                self.clear_focus();
                self.cable_modal_open = true;
                let name = str_field(ev, "name");
                let name = if name.is_empty() { "iPhone" } else { name };
                self.cable_lead = format!(
                    "{name} terdeteksi lewat kabel. Mau memasangkan ulang atau melanjutkan remote lewat kabel?"
                );
            }
            "cable_gone" => {
                self.cable_modal_open = false;
                if self.confirm_kind == Some(ConfirmKind::CableRepair) {
                    self.close_confirm();
                }
            }
            _ => {}
        }
        cmds
    }

    /// Clears every transient wizard/pairing/cable field. `init_state` fires at
    /// startup and after a re-pair wipe, so no half-finished pairing state from
    /// the previous `data/` may leak into the fresh wizard.
    fn reset_wizard_session(&mut self) {
        // `init_state` fires at startup and after a re-pair wipe; a settings
        // sheet or pending save from the previous data/ must not stay on top
        // of the fresh wizard.
        self.close_settings();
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
        self.usb_devices.clear();
        self.selected_usb = None;
        self.ts_scan_pending = false;
        self.next_ts_scan = None;
        self.ts_devices.clear();
        self.ts_touched = false;
        self.selected_ts = None;
        self.ts_ip.clear();
        self.ts_error = None;
        self.cred_error = None;
        self.wizard_secret.clear();
        self.settings_secret_pending = None;
        self.clear_focus();
        self.cable_modal_open = false;
        self.usb_present = false;
        self.hide_clip_card();
        self.close_confirm();
    }

    fn on_init_state(&mut self, ev: &Value, now: Instant) -> Vec<Command> {
        self.reset_wizard_session();
        self.usb_present = ev.get("usbPresent").and_then(Value::as_bool).unwrap_or(false);
        self.wizard_done = ev.get("wizardDone").and_then(Value::as_bool).unwrap_or(false);
        self.has_pairing = ev.get("hasPairing").and_then(Value::as_bool).unwrap_or(false);
        self.has_unlock = ev.get("hasUnlock").and_then(Value::as_bool).unwrap_or(false);
        if let Some(s) = ev.get("settings") {
            self.settings = SettingsState::default();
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
        self.sync_settings_credential();
        if !self.wizard_done {
            self.open_wizard_at(1, now)
        } else {
            self.close_wizard()
        }
    }

    fn on_pair_done(&mut self, ev: &Value, now: Instant) -> Vec<Command> {
        // `pair_done` is only emitted after the engine committed the pairing
        // (a cancel that wins engine-side arrives as `pair_error`). A cancel
        // click that raced the completion must not leave the wizard stuck on
        // step 1 while the engine already saved records and runs prepare.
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
        if !self.wizard_open {
            // The pairing result arrived after the wizard was closed. Keep
            // the remembered device identity, but never reopen or advance a
            // closed wizard.
            self.pair_running = false;
            self.pair_cancelled = false;
            self.pair_progress = None;
            self.wizard_ready = false;
            self.prepare_running = false;
            self.developer_mode = None;
            return Vec::new();
        }
        if !self.wizard_event_is_current(ev) {
            // Committed result from a previous wizard instance. Settings and
            // pairing identity were synced above; never touch the new
            // wizard's step/spinner state.
            return Vec::new();
        }
        self.pair_running = false;
        self.pair_cancelled = false;
        self.pair_progress = None;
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
        if self.flash_button.is_some() {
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
            "host_text_too_large",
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
        // Disconnected with a media reason still reports what happened.
        s.phase = "idle".into();
        s.media_reason = "reconnecting".into();
        let v = s.overlay();
        assert_eq!(v.title, "Switching Connection");
        assert!(!v.quiet);
        s.media_reason = "error".into();
        s.media_message = "stream putus".into();
        let v = s.overlay();
        assert_eq!(v.title, "Stream layar gagal");
        assert_eq!(v.sub, "stream putus");
        assert_eq!(v.action_label, "Hubungkan");
        assert_eq!(s.overlay_action, OverlayAction::Connect);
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
    fn paste_strips_controls_and_respects_focus_and_cap() {
        let now = Instant::now();
        let mut s = UiState {
            focus: FocusField::TsIp,
            ..Default::default()
        };
        assert!(s.paste_text(" 100.64.0.2\r\n", now));
        assert_eq!(s.ts_ip, "100.64.0.2");
        s.focus = FocusField::Cred;
        assert!(s.paste_text(" hunter\t2\n", now));
        assert_eq!(s.wizard_secret, " hunter2");
        s.focus = FocusField::SettingsCred;
        assert!(s.paste_text("new-pass", now));
        assert_eq!(s.settings_secret, "new-pass");
        // Oversized clipboard input is capped instead of freezing paint.
        s.focus = FocusField::Cred;
        let huge = "x".repeat(5000);
        assert!(s.paste_text(&huge, now));
        assert_eq!(s.wizard_secret.chars().count(), 4096);
        // No field focused: paste is a no-op and does not claim a change.
        s.focus = FocusField::None;
        assert!(!s.paste_text("ignored", now));
    }

    #[test]
    fn type_char_shares_field_cap_and_ignores_controls() {
        let now = Instant::now();
        let mut s = UiState {
            focus: FocusField::Cred,
            ..Default::default()
        };
        assert!(!s.type_char('\n', now));
        assert!(!s.type_char('\t', now));
        for _ in 0..MAX_FIELD_CHARS {
            assert!(s.type_char('a', now));
        }
        assert!(!s.type_char('b', now));
        assert_eq!(s.wizard_secret.chars().count(), MAX_FIELD_CHARS);
        // Backspace frees room for one more typed character.
        assert!(s.backspace(now));
        assert!(s.type_char('b', now));
        assert_eq!(s.wizard_secret.chars().count(), MAX_FIELD_CHARS);
        // The Tailscale field shares the same cap.
        s.focus = FocusField::TsIp;
        for _ in 0..MAX_FIELD_CHARS {
            assert!(s.type_char('1', now));
        }
        assert!(!s.type_char('2', now));
        assert_eq!(s.ts_ip.chars().count(), MAX_FIELD_CHARS);
    }

    #[test]
    fn begin_finish_blocks_double_submit_until_a_result_arrives() {
        let mut s = UiState {
            wizard_open: true,
            ..Default::default()
        };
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
    fn busy_finish_rejection_clears_pending_without_changing_step() {
        let mut s = UiState {
            wizard_open: true,
            wizard_step: 4,
            ..Default::default()
        };
        let now = Instant::now();
        assert!(s.begin_finish());
        let cmds = s.on_engine_event(
            "wizard_error",
            &json!({"field":"busy","message":"Pemasangan masih berjalan."}),
            now,
        );
        assert!(cmds.is_empty());
        assert!(!s.finish_pending);
        assert_eq!(s.wizard_step, 4);
        assert_eq!(s.cred_error.as_deref(), Some("Pemasangan masih berjalan."));
        // The user can retry immediately instead of being stuck pending.
        assert!(s.begin_finish());
    }

    #[test]
    fn prepare_completion_is_dropped_while_pairing_owns_the_wizard() {
        let mut s = UiState {
            wizard_open: true,
            wizard_step: 2,
            prepare_running: true,
            prepare_msg: "checking".into(),
            ..Default::default()
        };
        let now = Instant::now();
        s.pair_running = true;
        s.on_engine_event("wizard_ready", &json!({}), now);
        assert!(!s.wizard_ready, "stale ready must not land over pairing");
        assert!(s.prepare_running);
        s.on_engine_event("wizard_prepare_error", &json!({"message": "old"}), now);
        assert!(s.prepare_running);
        assert!(s.prepare_error.is_empty());
        s.on_engine_event(
            "wizard_prepare_progress",
            &json!({"message": "old progress"}),
            now,
        );
        assert_eq!(s.prepare_msg, "checking");

        s.pair_running = false;
        s.on_engine_event("wizard_ready", &json!({}), now);
        assert!(s.wizard_ready);
        assert!(!s.prepare_running);
    }

    #[test]
    fn init_state_closes_an_open_settings_sheet_and_pending_save() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings_secret_pending = Some("hunter2".into());
        s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": false,
                "hasPairing": false,
                "settings": {},
                "buttons": []
            }),
            now,
        );
        assert!(!s.settings_open);
        assert!(s.settings_secret_pending.is_none());
        assert!(s.wizard_open);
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
    fn pair_done_after_cancel_click_advances_because_engine_committed() {
        let mut s = UiState {
            wizard_open: true,
            wizard_step: 1,
            ..Default::default()
        };
        let now = Instant::now();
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
        assert_eq!(s.wizard_step, 2);
        assert!(cmds.is_empty(), "engine owns prepare; UI only advances");
        assert!(!s.pair_cancelled);
        assert!(s.prepare_running);
        assert_eq!(s.developer_mode, Some(true));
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
        s.prepare_running = true;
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
    fn wizard_id_filters_stale_events_after_close_and_reopen() {
        let mut s = UiState::default();
        let now = Instant::now();
        let cmds = s.open_wizard_at(1, now);
        let first_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .expect("wizard open carries an id");
        assert!(first_id > 0);
        s.pair_running = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"wizardId": first_id, "stage":"waiting_trust", "message":"ok"}),
            now,
        );
        assert_eq!(s.pair_progress.as_ref().unwrap().stage, "Menunggu Trust");

        let _ = s.close_wizard();
        let cmds = s.open_wizard_at(1, now);
        let second_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .expect("reopened wizard carries a new id");
        assert_ne!(first_id, second_id);
        assert!(s.pair_progress.is_none());
        s.wizard_ready = false;

        s.pair_running = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"wizardId": first_id, "stage":"stale", "message":"old"}),
            now,
        );
        assert!(s.pair_progress.is_none(), "stale progress dropped");
        s.on_engine_event(
            "wizard_prepare_progress",
            &json!({"wizardId": first_id, "message":"old"}),
            now,
        );
        assert!(!s.prepare_running);
        assert!(s.prepare_msg.is_empty());
        s.on_engine_event("wizard_ready", &json!({"wizardId": first_id}), now);
        assert!(!s.wizard_ready);
        s.on_engine_event(
            "wizard_prepare_error",
            &json!({"wizardId": first_id, "message":"old"}),
            now,
        );
        assert!(!s.prepare_running);
        assert!(s.prepare_error.is_empty());
        s.on_engine_event(
            "pair_error",
            &json!({"wizardId": first_id, "message":"old"}),
            now,
        );
        assert!(s.pair_error.is_none());
        assert!(s.pair_running, "stale pair_error must not clear the live flag");
        assert!(s.begin_finish());
        s.on_engine_event(
            "wizard_error",
            &json!({"wizardId": first_id, "field":"secret", "message":"old"}),
            now,
        );
        assert!(s.finish_pending, "stale wizard_error must not clear pending");
        assert_eq!(s.wizard_step, 1);
        assert!(s.cred_error.is_none());

        // A committed pairing from the previous wizard syncs device identity
        // but must not touch the reopened wizard's step or spinner.
        let cmds = s.on_engine_event(
            "pair_done",
            &json!({
                "wizardId": first_id,
                "udid":"U9",
                "deviceName":"iPhone 9",
                "productType":"iPhone18,1"
            }),
            now,
        );
        assert!(cmds.is_empty());
        assert_eq!(s.wizard_step, 1);
        assert!(s.pair_running, "stale pair_done must not stop current pairing");
        assert_eq!(s.settings.udid, "U9");
        assert_eq!(s.settings.device_name, "iPhone 9");
        assert!(s.has_pairing);

        // A completion queued while pairing still runs is dropped; events
        // tagged with the current id land once pairing no longer owns the
        // stage.
        s.on_engine_event("wizard_ready", &json!({"wizardId": second_id}), now);
        assert!(!s.wizard_ready, "ready is ignored while pairing runs");
        s.pair_running = false;
        s.on_engine_event("wizard_ready", &json!({"wizardId": second_id}), now);
        assert!(s.wizard_ready);
        s.pair_running = true;
        s.on_engine_event(
            "pair_error",
            &json!({"wizardId": second_id, "message":"boom"}),
            now,
        );
        assert_eq!(s.pair_error.as_deref(), Some("boom"));
        assert!(!s.pair_running);
    }

    #[test]
    fn stale_wizard_done_does_not_close_a_reopened_wizard() {
        let mut s = UiState::default();
        let now = Instant::now();
        let cmds = s.open_wizard_at(1, now);
        let first_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .expect("wizard open carries an id");
        let _ = s.close_wizard();
        let cmds = s.open_wizard_at(1, now);
        let second_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .expect("reopened wizard carries an id");
        assert_ne!(first_id, second_id);
        s.prepare_running = true;
        s.finish_pending = true;
        s.has_pairing = false;

        let cmds = s.on_engine_event(
            "wizard_done",
            &json!({
                "wizardId": first_id,
                "settings": {"deviceName": "iPhone Old"},
                "buttons": [],
                "hasUnlock": true
            }),
            now,
        );
        assert!(cmds.is_empty());
        assert!(s.wizard_open, "stale completion must not close the new wizard");
        assert_eq!(s.wizard_id, second_id);
        assert!(s.prepare_running);
        assert!(s.finish_pending);
        assert_eq!(s.settings.device_name, "iPhone Old");
        assert!(s.wizard_done);
        assert!(s.has_pairing);
        assert!(s.has_unlock);

        // The current wizard's completion still closes normally.
        let cmds = s.on_engine_event(
            "wizard_done",
            &json!({"wizardId": second_id, "settings": {}, "buttons": []}),
            now,
        );
        assert!(cmds.iter().any(|c| matches!(c, Command::WizardClose)));
        assert!(!s.wizard_open);
        assert!(!s.prepare_running);
        assert!(!s.finish_pending);
    }

    #[test]
    fn stale_settings_updated_does_not_clobber_a_newer_credential_edit() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings.unlock_secret = "1234".into();
        s.sync_settings_credential();
        s.settings_secret = "hunter2".into();
        s.settings_secret_pending = Some("hunter2".into());

        // User keeps typing while the save is in flight. The reply confirms
        // "hunter2" was stored, but the newer field contents stay editable.
        s.settings_secret = "hunter2x".into();
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "hunter2"}),
            now,
        );
        assert!(s.settings_open);
        assert_eq!(s.settings_secret, "hunter2x");
        assert_eq!(s.settings_secret_original, "hunter2");
        assert_eq!(s.settings.unlock_secret, "hunter2");
        assert!(s.settings_credential_dirty());
        assert!(s.settings_secret_pending.is_none());
        assert!(s.has_unlock);

        // A second save's reply for an older value while the latest save is
        // pending must not overwrite the editor or close the sheet.
        s.settings_secret_pending = Some("hunter2y".into());
        s.settings_secret = "hunter2y".into();
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "hunter3"}),
            now,
        );
        assert!(s.settings_open);
        assert_eq!(s.settings_secret, "hunter2y");
        assert_eq!(s.settings_secret_original, "hunter3");
        assert_eq!(
            s.settings_secret_pending.as_deref(),
            Some("hunter2y"),
            "the pending newer save survives an older reply"
        );
        assert!(s.settings_credential_dirty());

        // The matching reply closes the sheet and normalizes the field.
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "hunter2y"}),
            now,
        );
        assert!(!s.settings_open);
        assert_eq!(s.settings_secret, "hunter2y");
        assert_eq!(s.settings_secret_original, "hunter2y");
        assert!(!s.settings_credential_dirty());
    }

    #[test]
    fn stale_settings_reply_after_cable_close_and_reopen_does_not_close_or_clobber() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings.unlock_secret = "1234".into();
        s.sync_settings_credential();
        s.settings_secret = "hunter2".into();
        s.settings_secret_pending = Some("hunter2".into());

        // A cable prompt force-closes the sheet while the save is in flight;
        // the pending handshake must be dropped with the sheet.
        s.on_engine_event("cable_detected", &json!({"name": "Widew"}), now);
        assert!(!s.settings_open);
        assert!(s.settings_secret_pending.is_none());

        // Reopening before the stale reply lands syncs the old stored value.
        s.open_settings();
        assert_eq!(s.settings_secret, "1234");

        // The stale reply updates the stored snapshot, but must not close the
        // reopened sheet nor leave its editor out of sync when untouched.
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "hunter2"}),
            now,
        );
        assert!(s.settings_open);
        assert_eq!(s.settings.unlock_secret, "hunter2");
        assert_eq!(s.settings_secret, "hunter2");
        assert_eq!(s.settings_secret_original, "hunter2");
        assert!(!s.settings_credential_dirty());

        // If the user typed a newer value before the stale reply, keep it
        // dirty and keep the sheet open.
        s.close_settings();
        s.settings.unlock_secret = "hunter2".into();
        s.open_settings();
        s.settings_secret = "newer".into();
        assert!(s.settings_credential_dirty());
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "stale"}),
            now,
        );
        assert!(s.settings_open);
        assert_eq!(s.settings_secret, "newer");
        assert_eq!(s.settings_secret_original, "stale");
        assert!(s.settings_credential_dirty());
    }

    #[test]
    fn stale_scan_results_after_close_or_reopen_are_dropped() {
        let mut s = UiState::default();
        let now = Instant::now();
        let cmds = s.open_wizard_at(1, now);
        let first_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .unwrap();
        s.on_engine_event(
            "usb_list",
            &json!({"wizardId": first_id, "devices": [{"udid": "U1", "name": "iPhone"}]}),
            now,
        );
        assert_eq!(s.usb_devices.len(), 1);

        let _ = s.close_wizard();
        assert!(!s.usb_scan_pending);
        assert!(s.next_usb_scan.is_none());
        assert!(!s.ts_scan_pending);
        assert!(s.next_ts_scan.is_none());

        // A scan result emitted before the close command reached the engine
        // must not mutate the closed wizard.
        s.on_engine_event(
            "usb_list",
            &json!({"wizardId": first_id, "devices": []}),
            now,
        );
        s.on_engine_event(
            "tailscale_list",
            &json!({"wizardId": first_id, "devices": [{"hostname":"x","dns_name":"x.ts.net","ip":"100.64.0.2"}]}),
            now,
        );
        assert_eq!(s.usb_devices.len(), 1);
        assert!(s.ts_devices.is_empty());

        // Reopen: old wizard-id scan replies are dropped even if the cache
        // has been replaced by the new wizard's scan in the meantime.
        let cmds = s.open_wizard_at(1, now);
        let second_id = cmds
            .iter()
            .find_map(|c| match c {
                Command::WizardOpen { id } => Some(*id),
                _ => None,
            })
            .unwrap();
        assert_ne!(first_id, second_id);
        s.on_engine_event(
            "usb_list",
            &json!({"wizardId": second_id, "devices": [{"udid": "U2", "name": "iPhone 2"}]}),
            now,
        );
        s.on_engine_event(
            "usb_list",
            &json!({"wizardId": first_id, "devices": []}),
            now,
        );
        assert_eq!(s.usb_devices.len(), 1);
        assert_eq!(s.usb_devices[0].udid, "U2");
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
        s.pair_running = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"stage":"connecting","message":"Mencari iPhone"}),
            now,
        );
        let p = s.pair_progress.as_ref().unwrap();
        assert_eq!(p.stage, "Menghubungkan");
        assert_eq!(p.message, "Mencari iPhone");
    }

    #[test]
    fn pair_and_prepare_progress_require_their_own_running_state() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.wizard_open = true;
        s.wizard_id = 1;
        s.prepare_running = true;

        // Prepare progress cannot land while a pairing has taken over the stage.
        s.pair_running = true;
        s.on_engine_event(
            "wizard_prepare_progress",
            &json!({"wizardId": 1, "message": "stale prepare"}),
            now,
        );
        assert!(s.prepare_msg.is_empty());

        // Pair progress is dropped after cancel until a new pairing starts.
        s.pair_cancelled = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"wizardId": 1, "stage": "trust", "message": "late"}),
            now,
        );
        assert!(s.pair_progress.is_none());
        s.pair_cancelled = false;
        s.pair_running = false;
        s.on_engine_event(
            "pair_progress",
            &json!({"wizardId": 1, "stage": "trust", "message": "not running"}),
            now,
        );
        assert!(s.pair_progress.is_none());

        s.pair_running = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"wizardId": 1, "stage": "waiting_trust", "message": "live"}),
            now,
        );
        assert_eq!(s.pair_progress.as_ref().unwrap().stage, "Menunggu Trust");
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
        assert!(cmds.iter().any(|c| matches!(c, Command::WizardOpen { .. })));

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
            focus: FocusField::Cred,
            ..Default::default()
        };
        let cmds = s.close_wizard();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Command::WizardClose));
        assert!(!s.wizard_open);
        assert!(!s.finish_pending);
        assert_eq!(s.focus, FocusField::None);
    }

    #[test]
    fn pair_progress_after_cancel_is_ignored_until_pair_done_clears_it() {
        let mut s = UiState {
            wizard_open: true,
            ..Default::default()
        };
        let now = Instant::now();
        s.pair_running = true;
        s.pair_cancelled = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"stage":"late","message":"must not paint"}),
            now,
        );
        assert!(s.pair_progress.is_none(), "late progress after cancel is dropped");
        // pair_done consumes the cancel flag and reports no further progress.
        s.on_engine_event(
            "pair_done",
            &json!({"udid":"U1","deviceName":"iPhone","productType":"iPhone15,5"}),
            now,
        );
        assert!(!s.pair_cancelled);
        assert!(!s.pair_running);
        assert!(s.pair_progress.is_none());
        // A fresh wizard open + progress after the cancel clears lands again.
        s.pair_running = true;
        s.on_engine_event(
            "pair_progress",
            &json!({"stage":"waiting_trust","message":"Menunggu Trust"}),
            now,
        );
        assert_eq!(s.pair_progress.as_ref().unwrap().stage, "Menunggu Trust");
    }

    #[test]
    fn pair_stage_keys_render_as_user_facing_headings() {
        assert_eq!(pair_stage_label("connecting"), "Menghubungkan");
        assert_eq!(pair_stage_label("waiting_trust"), "Menunggu Trust");
        assert_eq!(pair_stage_label("waiting_unlock"), "iPhone terkunci");
        assert_eq!(pair_stage_label("saving"), "Menyimpan pairing");
        assert_eq!(pair_stage_label("remote_pairing"), "Menyiapkan Remote Pairing");
        assert_eq!(pair_stage_label("wifi_enable"), "Mengaktifkan Wi-Fi");
        assert_eq!(pair_stage_label("internal_key"), "Memproses…");
        assert_eq!(pair_stage_label(""), "Memproses…");
    }

    #[test]
    fn failed_settings_reply_clears_pending_without_closing_the_sheet() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings.unlock_secret = "hunter2".into();
        s.sync_settings_credential();
        s.settings_secret = "12".into();
        assert!(s.settings_credential_dirty());
        s.settings_secret_pending = Some("12".into());
        s.on_engine_event(
            "settings_updated",
            &json!({"ok": false, "attempted": "12", "error": "PIN angka harus 4-8 digit."}),
            now,
        );
        assert!(s.settings_open, "rejected save leaves the sheet open");
        assert!(s.settings_secret_pending.is_none());
        assert_eq!(s.settings_secret, "12");
        assert_eq!(s.settings.unlock_secret, "hunter2");
        assert!(s.settings_credential_dirty());
    }

    #[test]
    fn stale_failed_settings_reply_preserves_a_newer_pending_save() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings.unlock_secret = "hunter2".into();
        s.sync_settings_credential();
        s.settings_secret = "12".into();
        s.settings_secret_pending = Some("12".into());

        // A newer valid edit is sent before the failure for "12" lands.
        s.settings_secret = "1234".into();
        s.settings_secret_pending = Some("1234".into());
        s.on_engine_event(
            "settings_updated",
            &json!({"ok": false, "attempted": "12", "error": "PIN angka harus 4-8 digit."}),
            now,
        );
        assert!(s.settings_open);
        assert_eq!(
            s.settings_secret_pending.as_deref(),
            Some("1234"),
            "an older failure must not cancel the newer save handshake"
        );
        assert_eq!(s.settings_secret, "1234");
        assert_eq!(s.settings.unlock_secret, "hunter2");
        assert!(s.settings_credential_dirty());

        // The matching success still closes the sheet and toasts.
        let cmds = s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "1234"}),
            now,
        );
        assert!(cmds.is_empty());
        assert!(!s.settings_open);
        assert!(s.settings_secret_pending.is_none());
        assert_eq!(s.settings_secret, "1234");
        assert_eq!(s.settings_secret_original, "1234");
        assert!(!s.settings_credential_dirty());
    }

    #[test]
    fn settings_updated_closes_sheet_and_clears_dirty_flag() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.settings.unlock_secret = "1234".into();
        s.sync_settings_credential();
        s.settings_secret = "hunter2".into();
        assert!(s.settings_credential_dirty());
        s.settings_secret_pending = Some("hunter2".into());
        s.on_engine_event(
            "settings_updated",
            &json!({"hasUnlock": true, "unlockSecret": "hunter2"}),
            now,
        );
        assert!(!s.settings_open);
        assert!(!s.settings_credential_dirty());
        assert_eq!(s.settings_secret, "hunter2");
        assert_eq!(s.settings_secret_original, "hunter2");
        assert!(s.has_unlock);
        // A validation error is only a notice: the sheet stays open and the
        // edited value remains ready to fix.
        s.open_settings();
        s.settings_secret = "12".into();
        assert!(s.settings_credential_dirty());
        s.on_engine_event(
            "notice",
            &json!({"kind":"error","message":"PIN angka harus 4-8 digit."}),
            now,
        );
        assert!(s.settings_open);
        assert!(s.settings_credential_dirty());
        assert_eq!(s.settings_secret, "12");
    }

    #[test]
    fn cable_detected_closes_settings_and_confirm_and_ignores_open_wizard() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.open_settings();
        s.open_confirm(ConfirmKind::SettingsRepair);
        s.focus_field(FocusField::SettingsCred, now);
        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(s.cable_modal_open);
        assert!(s.usb_present, "cable prompt implies USB presence");
        assert!(!s.settings_open, "cable prompt closes the settings sheet");
        assert!(!s.confirm_open && s.confirm_kind.is_none());
        assert_eq!(s.focus, FocusField::None);
        assert!(s.cable_lead.contains("Widew"));

        // While the wizard is open the cable event is ignored entirely.
        s.cable_modal_open = false;
        s.usb_present = false;
        s.wizard_open = true;
        s.open_settings();
        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(!s.cable_modal_open);
        assert!(!s.usb_present, "ignored cable event must not flip presence");
        assert!(s.settings_open, "ignored cable event leaves other modals alone");
    }

    #[test]
    fn usb_presence_tracks_init_state_and_closes_settings_confirm_on_unplug() {
        let now = Instant::now();
        let mut s = UiState::default();
        assert!(!s.usb_present);

        s.open_settings();
        s.on_engine_event("usb_presence", &json!({"present": true}), now);
        assert!(s.usb_present);
        s.open_confirm(ConfirmKind::SettingsRepair);
        s.focus_field(FocusField::SettingsCred, now);

        // Unplug clears presence and dismisses the destructive confirm, but
        // leaves the settings sheet open with Re-pair disabled.
        s.on_engine_event("usb_presence", &json!({"present": false}), now);
        assert!(!s.usb_present);
        assert!(!s.confirm_open && s.confirm_kind.is_none());
        assert!(s.settings_open);

        // Manual disconnect/cable_gone retains presence; only the engine's
        // usb_presence signal (or init_state) owns the flag.
        s.close_settings();
        s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
        assert!(s.usb_present);
        s.on_engine_event("cable_gone", &json!({}), now);
        assert!(s.usb_present);
        s.on_engine_event("disconnected", &json!({"reason":"Diputuskan oleh pengguna."}), now);
        assert!(s.usb_present);

        let cmds = s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": true,
                "hasPairing": true,
                "settings": {},
                "buttons": [],
                "usbPresent": true
            }),
            now,
        );
        assert!(s.usb_present);
        assert!(s.wizard_done);
        assert!(!s.settings_open);
        assert!(cmds.iter().any(|c| matches!(c, Command::WizardClose)));

        s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": false,
                "hasPairing": false,
                "settings": {},
                "buttons": [],
                "usbPresent": false
            }),
            now,
        );
        assert!(!s.usb_present);
        assert!(s.wizard_open);
    }

    #[test]
    fn cable_disconnect_and_gone_clear_only_cable_confirmation() {
        let now = Instant::now();
        for event in ["cable_gone", "disconnected"] {
            let mut s = UiState::default();
            s.on_engine_event("cable_detected", &json!({"name":"Widew"}), now);
            s.open_confirm(ConfirmKind::CableRepair);
            assert!(s.cable_modal_open && s.confirm_open);
            s.on_engine_event(event, &json!({}), now);
            assert!(!s.cable_modal_open, "{event}");
            assert!(!s.confirm_open, "{event} clears cable repair confirm");
            assert!(s.confirm_kind.is_none(), "{event}");
        }
        // A settings repair confirm is not a cable confirm and is not
        // silently dropped by cable_gone.
        let mut s = UiState::default();
        s.open_confirm(ConfirmKind::SettingsRepair);
        s.on_engine_event("cable_gone", &json!({}), Instant::now());
        assert!(s.confirm_open);
        assert_eq!(s.confirm_kind, Some(ConfirmKind::SettingsRepair));
    }

    #[test]
    fn confirm_modal_open_and_close_roundtrip() {
        let mut s = UiState::default();
        s.focus_field(FocusField::Cred, Instant::now());
        s.open_confirm(ConfirmKind::CableRepair);
        assert!(s.confirm_open);
        assert_eq!(s.confirm_kind, Some(ConfirmKind::CableRepair));
        assert_eq!(s.focus, FocusField::None);
        s.close_confirm();
        assert!(!s.confirm_open);
        assert_eq!(s.confirm_kind, None);
    }

    #[test]
    fn clip_card_hides_on_teardown_reasons_but_survives_pause() {
        let now = Instant::now();
        let mut s = UiState {
            connected: true,
            transport: Some("wifi".into()),
            ..Default::default()
        };
        s.clip.visible = true;
        s.clip.active = true;
        s.clip.hide_at = Some(now + Duration::from_secs(5));
        s.on_engine_event("media_state", &json!({"running":false,"reason":"paused"}), now);
        assert!(s.clip.visible, "paused keeps the transfer card");
        assert!(s.clip.active);
        s.on_engine_event("media_state", &json!({"running":false,"reason":"idle"}), now);
        assert!(s.clip.visible, "idle keeps the transfer card");
        for reason in ["stalled", "error", "reconnecting", "disconnected"] {
            s.connected = true;
            s.transport = Some("wifi".into());
            s.clip.visible = true;
            s.clip.active = true;
            s.clip.hide_at = Some(now + Duration::from_secs(5));
            s.on_engine_event(
                "media_state",
                &json!({"running":false,"reason":reason}),
                now,
            );
            assert!(!s.clip.visible, "{reason} hides clip card");
            assert!(!s.clip.active, "{reason}");
            assert!(s.clip.hide_at.is_none(), "{reason}");
            assert!(!s.connected, "{reason}");
            assert!(s.transport.is_none(), "{reason}");
        }
        // Disconnected event also clears an active card.
        s.clip.visible = true;
        s.clip.active = true;
        s.on_engine_event("disconnected", &json!({"reason":"x"}), now);
        assert!(!s.clip.visible);
        assert!(!s.clip.active);
    }

    #[test]
    fn init_state_clears_cached_scan_lists_and_wizard_transients() {
        let mut s = UiState::default();
        let now = Instant::now();
        s.usb_devices.push(UsbDevice {
            udid: "U1".into(),
            name: "iPhone".into(),
        });
        s.selected_usb = Some("U1".into());
        s.ts_devices.push(TailscaleDevice {
            hostname: "iphone".into(),
            dns_name: "iphone.ts.net".into(),
            ip: "100.64.0.1".into(),
        });
        s.selected_ts = Some("100.64.0.1".into());
        s.ts_ip = "100.64.0.1".into();
        s.wizard_open = true;
        s.wizard_ready = true;
        s.prepare_running = true;
        s.pair_running = true;
        s.pair_cancelled = true;
        s.pair_progress = Some(ProgressBox {
            stage: "trust".into(),
            message: "wait".into(),
        });
        s.cable_modal_open = true;
        s.open_confirm(ConfirmKind::CableRepair);
        s.clip.visible = true;
        s.clip.active = true;

        s.on_engine_event(
            "init_state",
            &json!({
                "wizardDone": false,
                "hasPairing": false,
                "settings": {},
                "buttons": [],
                "connected": false,
                "mediaRunning": false
            }),
            now,
        );
        assert!(s.usb_devices.is_empty());
        assert!(s.selected_usb.is_none());
        assert!(s.ts_devices.is_empty());
        assert!(s.selected_ts.is_none());
        assert!(s.ts_ip.is_empty());
        assert!(!s.wizard_ready);
        assert!(!s.prepare_running);
        assert!(!s.pair_running);
        assert!(!s.pair_cancelled);
        assert!(s.pair_progress.is_none());
        assert!(!s.cable_modal_open);
        assert!(!s.confirm_open);
        assert!(!s.clip.visible);
        assert!(s.wizard_open, "fresh wizard reopens at step 1");
        assert_eq!(s.wizard_step, 1);
    }

    #[test]
    fn close_wizard_clears_inflight_prepare_and_pair_state_only_when_running() {
        let mut s = UiState {
            wizard_open: true,
            wizard_ready: true,
            ..Default::default()
        };
        // Idle ready flag survives closing (only in-flight work is invalidated).
        let cmds = s.close_wizard();
        assert_eq!(cmds.len(), 1);
        assert!(matches!(cmds[0], Command::WizardClose));
        assert!(s.wizard_ready);
        assert!(!s.wizard_open);

        let mut s = UiState {
            wizard_open: true,
            wizard_ready: true,
            prepare_running: true,
            prepare_msg: "checking".into(),
            prepare_error: "old".into(),
            pair_running: true,
            pair_cancelled: true,
            pair_progress: Some(ProgressBox {
                stage: "trust".into(),
                message: "wait".into(),
            }),
            ..Default::default()
        };
        s.open_confirm(ConfirmKind::CableRepair);
        let cmds = s.close_wizard();
        assert_eq!(cmds.len(), 1, "only WizardClose; no separate CancelPair");
        assert!(matches!(cmds[0], Command::WizardClose));
        assert!(!s.wizard_open);
        assert!(!s.prepare_running);
        assert!(!s.wizard_ready, "in-flight prepare invalidates ready");
        assert!(s.prepare_msg.is_empty());
        assert!(s.prepare_error.is_empty());
        assert!(!s.pair_running);
        assert!(!s.pair_cancelled);
        assert!(s.pair_progress.is_none());
        assert!(!s.confirm_open && s.confirm_kind.is_none());
    }

    #[test]
    fn forced_close_saves_dirty_credential_once_for_wizard_and_cable() {
        let now = Instant::now();
        let mut s = UiState::default();
        s.open_settings();
        s.settings.unlock_secret = "1234".into();
        s.sync_settings_credential();
        s.settings_secret = "hunter2".into();

        let cmds = s.open_wizard_at(1, now);
        assert!(s.wizard_open && !s.settings_open);
        assert_eq!(
            cmds.iter()
                .filter(|c| matches!(c, Command::SetUnlockSecret { .. }))
                .count(),
            1
        );
        assert!(s.settings_secret_pending.is_none());
        assert!(s.close_settings_saving_dirty().is_none());

        // Same edit arriving through the cable path before the first reply is
        // not sent twice.
        let mut s = UiState::default();
        s.open_settings();
        s.settings.unlock_secret = "1234".into();
        s.sync_settings_credential();
        s.settings_secret = "hunter2".into();
        s.settings_secret_pending = Some("hunter2".into());
        let cmds = s.on_engine_event("cable_detected", &json!({"name": "Widew"}), now);
        assert!(!s.settings_open && s.cable_modal_open);
        assert!(!cmds.iter().any(|c| matches!(c, Command::SetUnlockSecret { .. })));
    }

    #[test]
    fn tailscale_error_clears_selection_but_keeps_manual_ip() {
        let now = Instant::now();
        let mut s = UiState {
            wizard_open: true,
            wizard_step: 3,
            ..Default::default()
        };
        s.on_engine_event(
            "tailscale_list",
            &json!({"devices":[{"hostname":"phone","dns_name":"iphone.tail.ts.net","ip":"100.64.0.2"}]}),
            now,
        );
        assert!(s.selected_ts.is_some());
        s.ts_ip = "100.64.0.77".into();
        s.on_engine_event("tailscale_error", &json!({"message":"down"}), now);
        assert!(s.selected_ts.is_none());
        assert!(s.ts_devices.is_empty());
        assert_eq!(s.ts_ip, "100.64.0.77");
    }

    #[test]
    fn tailscale_error_allows_skip_manual_ip_and_recovers_on_next_scan() {
        let now = Instant::now();
        let mut s = UiState {
            wizard_open: true,
            wizard_step: 3,
            ..Default::default()
        };
        let cmds = s.refresh_tailscale(now);
        assert!(cmds.iter().any(|c| matches!(c, Command::ListTailscale)));
        assert!(s.ts_scan_pending);

        s.on_engine_event(
            "tailscale_error",
            &json!({"message":"Tailscale di PC ini belum login (NeedsLogin). Buka aplikasi Tailscale."}),
            now,
        );
        assert!(!s.ts_scan_pending);
        assert!(s.ts_devices.is_empty());
        assert!(s.ts_hint.contains("NeedsLogin"), "{}", s.ts_hint);
        assert!(s.ts_hint.contains("dilewati"), "{}", s.ts_hint);
        // Skipping Tailscale is valid: empty selection still finishes.
        assert_eq!(s.ts_selection(), (String::new(), String::new(), String::new()));

        // User can enter a manual IP even while Tailscale is logged out.
        s.ts_ip = "100.64.0.77".into();
        s.ts_ip_edited();
        assert_eq!(
            s.ts_selection(),
            (String::new(), String::new(), "100.64.0.77".to_string())
        );

        // The 6-second poll stays armed and recovers once Tailscale logs in.
        let later = now + Duration::from_millis(TAILSCALE_SCAN_INTERVAL_MS);
        let cmds = s.poll_scans(later);
        assert!(cmds.iter().any(|c| matches!(c, Command::ListTailscale)));
        assert!(s.ts_scan_pending);
        s.on_engine_event(
            "tailscale_list",
            &json!({"devices":[{"hostname":"iphone","dns_name":"iphone.tail.ts.net","ip":"100.64.0.2"}]}),
            later,
        );
        assert!(!s.ts_scan_pending);
        assert_eq!(s.ts_devices.len(), 1);
        // A manual IP is never overwritten by an unrelated discovered peer.
        assert!(s.selected_ts.is_none());
        assert_eq!(s.ts_ip, "100.64.0.77");
        assert_eq!(
            s.ts_selection(),
            (String::new(), String::new(), "100.64.0.77".to_string())
        );
        assert!(s.ts_hint.contains("IP manual"));
    }

    #[test]
    fn select_all_replaces_or_clears_the_focused_field() {
        let now = Instant::now();
        let mut s = UiState::default();
        s.focus_field(FocusField::TsIp, now);
        assert!(!s.select_all(now), "empty field has nothing to select");
        s.ts_ip = "100.64.0.1".into();
        assert!(s.select_all(now));
        assert!(s.field_selected);
        assert!(!s.select_all(now));
        assert!(s.type_char('5', now));
        assert_eq!(s.ts_ip, "5");
        assert!(!s.field_selected);

        // Paste replaces the selection and strips controls/outer spaces.
        s.ts_ip = "old".into();
        assert!(s.select_all(now));
        assert!(s.paste_text(" 100.64.0.2\r\n", now));
        assert_eq!(s.ts_ip, "100.64.0.2");
        assert!(!s.field_selected);

        // Backspace and Delete clear selected credentials.
        s.focus_field(FocusField::Cred, now);
        s.wizard_secret = "hunter2".into();
        assert!(s.select_all(now));
        assert!(s.backspace(now));
        assert!(s.wizard_secret.is_empty());
        assert!(!s.field_selected);
        s.focus_field(FocusField::SettingsCred, now);
        s.settings_secret = "hunter2".into();
        assert!(s.select_all(now));
        assert!(s.delete_forward(now));
        assert!(s.settings_secret.is_empty());
        assert!(!s.delete_forward(now));

        // Selection is cleared when focus changes or the field loses focus.
        s.settings_secret = "abc".into();
        assert!(s.select_all(now));
        s.focus_field(FocusField::Cred, now);
        assert!(!s.field_selected);
        s.focus_field(FocusField::SettingsCred, now);
        assert!(s.select_all(now));
        s.clear_focus();
        assert_eq!(s.focus, FocusField::None);
        assert!(!s.field_selected);

        // A selection at the cap can still be replaced, and a control-only
        // paste leaves the selection intact.
        s.focus_field(FocusField::Cred, now);
        s.wizard_secret = "a".repeat(MAX_FIELD_CHARS);
        assert!(s.select_all(now));
        assert!(!s.paste_text("\r\n", now));
        assert!(s.field_selected);
        assert!(s.paste_text("new", now));
        assert_eq!(s.wizard_secret, "new");
        assert!(!s.field_selected);
    }
}
