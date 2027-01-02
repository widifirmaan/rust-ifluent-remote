//! HID input, hardware buttons, display geometry and lock state.
//!
//! Protocol references:
//! - Indigo HID events: idevice `services/core_device/hid.rs`,
//!   pymobiledevice3 `remote/core_device/hid_service.py`.
//! - Key map: idevice `tools/src/hid.rs` (`ascii_to_usage`, `parse_key`).
//! - Buttons: idevice `tools/src/hid.rs`, pymobiledevice3 `cli/developer/core_device.py`,
//!   agent-iphone `agent-iphone-protocol/src/hid_keys.rs`.
//! - Display info/rotation and lock state: pymobiledevice3
//!   `remote/core_device/device_info.py`.

use idevice::core_device::hid::{
    ButtonState, DigitizerEdge, DigitizerEventType, DigitizerTarget, IndigoHidClient,
};
use idevice::core_device::CoreDeviceServiceClient;
use idevice::ReadWrite;
use serde::Serialize;
use tokio::sync::watch;

use crate::device::Session;

/// Returned by cancellable HID operations when stop/teardown asked the worker
/// to stop at the next safe boundary (never in the middle of a key/button).
pub const HID_CANCELLED: &str = "Operasi HID dibatalkan.";

fn check_cancel(cancel: &watch::Receiver<bool>) -> Result<(), String> {
    if *cancel.borrow() {
        Err(HID_CANCELLED.to_string())
    } else {
        Ok(())
    }
}

/// Sleep that wakes immediately when teardown cancels the current HID job.
/// Only used between complete HID reports, so cancelling never leaves a key
/// or button held down.
async fn pause(ms: u64, cancel: &mut watch::Receiver<bool>) -> Result<(), String> {
    check_cancel(cancel)?;
    let deadline =
        tokio::time::Instant::now() + std::time::Duration::from_millis(ms);
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => return Ok(()),
            changed = cancel.changed() => {
                match changed {
                    Ok(()) => check_cancel(cancel)?,
                    // A closed cancel channel means the worker handle is gone;
                    // never treat it as an early successful pause.
                    Err(_) => return Err(HID_CANCELLED.to_string()),
                }
            }
        }
    }
}

pub const DEVICE_INFO_SERVICE: &str = "com.apple.coredevice.deviceinfo";
const FEATURE_GET_DISPLAY_INFO: &str = "com.apple.coredevice.feature.getdisplayinfo";

const KEY_LEFT_CTRL: u64 = 0xE0;
const KEY_LEFT_SHIFT: u64 = 0xE1;
const KEY_LEFT_ALT: u64 = 0xE2;
const KEY_LEFT_GUI: u64 = 0xE3;
const KEY_RIGHT_CTRL: u64 = 0xE4;
const KEY_RIGHT_SHIFT: u64 = 0xE5;
const KEY_RIGHT_ALT: u64 = 0xE6;
const KEY_RIGHT_GUI: u64 = 0xE7;
const KEY_RETURN: u64 = 0x28;
const KEY_GAP_MS: u64 = 12;
const HOME_USAGE_PAGE: u64 = 0x0C;
const HOME_USAGE_CODE: u64 = 0x40;
/// Wake press and click timings from agent-iphone `unlock.rs`:
/// `WAKE_PRESS_MS = 300` (wakes the display), `WAKE_SETTLE = 1200 ms`, then the
/// 150 ms Home click raises the authentication sheet on the lit lock screen.
const UNLOCK_WAKE_MS: u64 = 300;
const UNLOCK_WAKE_SETTLE_MS: u64 = 1200;
const UNLOCK_CLICK_MS: u64 = 150;
const UNLOCK_PROMPT_SETTLE_MS: u64 = 800;
/// Non-intrusive keep-awake pulse: Consumer page usage 0x00 resets
/// SpringBoard's backlight idle timer without touching Auto-Lock or injecting
/// input (agent-iphone `hid_keys.rs` `INDIGO_KEEP_AWAKE_USAGE_*`).
const KEEP_AWAKE_USAGE_PAGE: u64 = 0x0C;
const KEEP_AWAKE_USAGE_CODE: u64 = 0x00;

/// Supported hardware buttons. Every entry is a HID Consumer page usage that
/// iOS's Indigo HID backend accepts (`idevice` `IndigoHidClient::send_button`
/// forwards arbitrary `usagePage`/`usageCode` values). Brightness uses the
/// USB HID Usage Tables Consumer page: 0x6F Brightness Increment and
/// 0x70 Brightness Decrement.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct ButtonDef {
    pub id: &'static str,
    pub label: &'static str,
    pub symbol: &'static str,
    #[serde(skip)]
    pub usage_page: u64,
    #[serde(skip)]
    pub usage_code: u64,
    #[serde(skip)]
    pub hold_ms: u64,
}

/// Hold times: Home 150 ms (agent-iphone), Lock 250 ms (go-ios
/// `ios/hid/button.go`; 400 ms registered as a long press on the physical
/// iPhone 15 and opened Siri), Siri 1200 ms (long press),
/// idevice/pymobiledevice3 for the rest, and agent-iphone for the newer
/// Action/Camera buttons.
/// Mute uses 0x0C:0xE2 (idevice + pymobiledevice3 agree; agent-iphone lists
/// 0x0B:0x2E for the telephony page). Brightness increment/decrement are the
/// standard Consumer page usages 0x6F/0x70; a press steps the level once and
/// repeated presses are sent as separate Indigo button down/up pairs.
pub const BUTTONS: &[ButtonDef] = &[
    ButtonDef { id: "home", label: "Home", symbol: "house", usage_page: 0x0C, usage_code: 0x40, hold_ms: 150 },
    ButtonDef { id: "lock", label: "Side / Lock", symbol: "lock", usage_page: 0x0C, usage_code: 0x30, hold_ms: 250 },
    ButtonDef { id: "volume_up", label: "Volume +", symbol: "speaker.plus", usage_page: 0x0C, usage_code: 0xE9, hold_ms: 80 },
    ButtonDef { id: "volume_down", label: "Volume −", symbol: "speaker.minus", usage_page: 0x0C, usage_code: 0xEA, hold_ms: 80 },
    ButtonDef { id: "mute", label: "Mute", symbol: "speaker.slash", usage_page: 0x0C, usage_code: 0xE2, hold_ms: 80 },
    ButtonDef { id: "brightness_up", label: "Brightness +", symbol: "sun.max", usage_page: 0x0C, usage_code: 0x6F, hold_ms: 80 },
    ButtonDef { id: "brightness_down", label: "Brightness −", symbol: "sun.min", usage_page: 0x0C, usage_code: 0x70, hold_ms: 80 },
    ButtonDef { id: "siri", label: "Siri", symbol: "waveform", usage_page: 0x0C, usage_code: 0xCF, hold_ms: 1200 },
    ButtonDef { id: "action", label: "Action", symbol: "button.programmable", usage_page: 0x0B, usage_code: 0x2D, hold_ms: 120 },
    ButtonDef { id: "camera", label: "Camera Control", symbol: "camera", usage_page: 0xFF00, usage_code: 0x66, hold_ms: 100 },
];

pub fn button(id: &str) -> Option<&'static ButtonDef> {
    BUTTONS.iter().find(|b| b.id == id)
}

/// `(major, minor)` from an Apple product string such as `iPhone16,2`.
fn iphone_model(product_type: &str) -> Option<(u32, u32)> {
    let rest = product_type.trim().strip_prefix("iPhone")?;
    let (major, minor) = rest.split_once(',')?;
    Some((major.parse().ok()?, minor.parse().ok()?))
}

/// Whether the model physically has the given button.
///
/// Action Button: iPhone 15 Pro / Pro Max (`iPhone16,1`, `iPhone16,2`) and
/// every iPhone 16 or newer (`iPhone17,x` and up, including 16e/17e).
/// Camera Control: iPhone 16 / 17 / 18 models except the entry models
/// iPhone 16e (`iPhone17,5`) and iPhone 17e (`iPhone18,5`), whose External
/// Buttons list (Apple tech specs) has no Camera Control. Models without the
/// hardware are hidden from the rail instead of sending HID usages the phone
/// ignores.
pub fn supports_button(product_type: &str, id: &str) -> bool {
    let model = iphone_model(product_type);
    match id {
        "action" => model.is_some_and(|(major, minor)| major >= 17 || (major == 16 && minor <= 2)),
        "camera" => {
            model.is_some_and(|(major, _)| major >= 17)
                && !matches!(product_type.trim(), "iPhone17,5" | "iPhone18,5")
        }
        _ => true,
    }
}

/// Hardware buttons present on the paired model, in rail order.
pub fn buttons_for(product_type: &str) -> Vec<&'static ButtonDef> {
    BUTTONS
        .iter()
        .filter(|b| supports_button(product_type, b.id))
        .collect()
}

/// Display geometry from `getdisplayinfo`.
#[derive(Debug, Clone, Copy, Serialize)]
pub struct DisplayInfo {
    pub display_id: i64,
    pub width: u32,
    pub height: u32,
    pub rotation: i32,
}

#[derive(Debug, Clone, Copy)]
struct DisplayCandidate {
    id: i64,
    width: u32,
    height: u32,
    rotation: i32,
    external: bool,
    active: bool,
    lit: bool,
    primary: bool,
}

fn value_i64(v: &plist::Value) -> Option<i64> {
    v.as_signed_integer().or_else(|| v.as_unsigned_integer().and_then(|n| i64::try_from(n).ok()))
}

/// Rotation degrees to turn native-orientation frames upright
/// (`pymobiledevice3` `_ORIENTATION_DEGREES`).
pub fn rotation_degrees(orientation: &str) -> i32 {
    match orientation {
        "rot90" => 90,
        "rot180" => 180,
        "rot270" => -90,
        _ => 0,
    }
}

fn parse_display(value: &plist::Value) -> Option<DisplayInfo> {
    let displays = value.as_dictionary()?.get("displays")?.as_array()?;
    let mut candidates: Vec<DisplayCandidate> = Vec::new();
    for entry in displays {
        let Some(d) = entry.as_dictionary() else { continue };
        let Some(id) = d.get("displayId").and_then(value_i64) else { continue };
        let size = d
            .get("currentMode")
            .and_then(|m| m.as_dictionary())
            .and_then(|m| m.get("size"))
            .and_then(|s| s.as_array());
        let (width, height) = match size {
            Some(arr) if arr.len() >= 2 => {
                let w = arr[0].as_real().unwrap_or(0.0).round();
                let h = arr[1].as_real().unwrap_or(0.0).round();
                if w > 0.0 && h > 0.0 {
                    (w as u32, h as u32)
                } else {
                    (0, 0)
                }
            }
            _ => (0, 0),
        };
        let orientation = d
            .get("currentOrientation")
            .and_then(|o| o.as_string())
            .unwrap_or("rot0");
        let external = d.get("external").and_then(|v| v.as_boolean()).unwrap_or(false);
        let active = d.get("active").and_then(|v| v.as_boolean()).unwrap_or(false);
        let backlight = d
            .get("backlightState")
            .and_then(|v| v.as_string())
            .unwrap_or("off");
        let primary = d.get("primary").and_then(|v| v.as_boolean()).unwrap_or(false);
        candidates.push(DisplayCandidate {
            id,
            width,
            height,
            rotation: rotation_degrees(orientation),
            external,
            active,
            lit: backlight != "off",
            primary,
        });
    }
    if candidates.is_empty() {
        return None;
    }
    // Active built-in panel, else built-in with lit backlight, else primary,
    // else the first entry (pymobiledevice3 `select_display`).
    let picked = candidates
        .iter()
        .find(|c| !c.external && c.active)
        .or_else(|| candidates.iter().find(|c| !c.external && c.lit))
        .or_else(|| candidates.iter().find(|c| c.primary))
        .or_else(|| candidates.first())?;
    Some(DisplayInfo {
        display_id: picked.id,
        width: picked.width,
        height: picked.height,
        rotation: picked.rotation,
    })
}

async fn device_info_client(session: &Session) -> Result<CoreDeviceServiceClient<idevice::tcp::handle::StreamHandle>, String> {
    let port = session
        .service_port(DEVICE_INFO_SERVICE)
        .ok_or_else(|| format!("Layanan {DEVICE_INFO_SERVICE} tidak diiklankan iPhone."))?;
    let mut adapter = session.adapter.clone();
    let stream = adapter
        .connect(port)
        .await
        .map_err(|e| format!("Koneksi deviceinfo gagal: {e}"))?;
    CoreDeviceServiceClient::new(stream)
        .await
        .map_err(|e| format!("Handshake deviceinfo gagal: {e}"))
}

pub async fn query_display_info(session: &Session) -> Result<DisplayInfo, String> {
    let mut client = device_info_client(session).await?;
    let value = client
        .invoke_with_plist(FEATURE_GET_DISPLAY_INFO, plist::Dictionary::new())
        .await
        .map_err(|e| format!("getdisplayinfo gagal: {e}"))?;
    parse_display(&value).ok_or_else(|| "getdisplayinfo tidak memuat display aktif.".to_string())
}

/// US-layout ASCII to HID Keyboard/Keypad usage + Shift flag.
pub fn ascii_to_usage(c: char) -> Option<(u64, bool)> {
    Some(match c {
        'a'..='z' => (0x04 + (c as u64 - 'a' as u64), false),
        'A'..='Z' => (0x04 + (c as u64 - 'A' as u64), true),
        '1'..='9' => (0x1E + (c as u64 - '1' as u64), false),
        '0' => (0x27, false),
        '\n' => (0x28, false),
        '\t' => (0x2B, false),
        ' ' => (0x2C, false),
        '!' => (0x1E, true),
        '@' => (0x1F, true),
        '#' => (0x20, true),
        '$' => (0x21, true),
        '%' => (0x22, true),
        '^' => (0x23, true),
        '&' => (0x24, true),
        '*' => (0x25, true),
        '(' => (0x26, true),
        ')' => (0x27, true),
        '-' => (0x2D, false),
        '_' => (0x2D, true),
        '=' => (0x2E, false),
        '+' => (0x2E, true),
        '[' => (0x2F, false),
        '{' => (0x2F, true),
        ']' => (0x30, false),
        '}' => (0x30, true),
        '\\' => (0x31, false),
        '|' => (0x31, true),
        ';' => (0x33, false),
        ':' => (0x33, true),
        '\'' => (0x34, false),
        '"' => (0x34, true),
        '`' => (0x35, false),
        '~' => (0x35, true),
        ',' => (0x36, false),
        '<' => (0x36, true),
        '.' => (0x37, false),
        '>' => (0x37, true),
        '/' => (0x38, false),
        '?' => (0x38, true),
        _ => return None,
    })
}

/// Modifier name to HID Keyboard/Keypad usage (USB HID Usage Tables 10,
/// Keyboard/Keypad page 0x07: 0xE0–0xE7 left/right Ctrl, Shift, Alt, GUI).
/// `cmd` / `meta` / `gui` all address the left GUI key, which iOS treats as
/// Command (hardware-keyboard Cmd+A, Cmd+C, Cmd+V).
pub fn modifier_usage(name: &str) -> Option<u64> {
    match name.trim().to_ascii_lowercase().as_str() {
        "ctrl" | "control" => Some(KEY_LEFT_CTRL),
        "shift" => Some(KEY_LEFT_SHIFT),
        "alt" | "option" | "opt" => Some(KEY_LEFT_ALT),
        "cmd" | "command" | "meta" | "gui" | "win" => Some(KEY_LEFT_GUI),
        "rctrl" => Some(KEY_RIGHT_CTRL),
        "rshift" => Some(KEY_RIGHT_SHIFT),
        "ralt" => Some(KEY_RIGHT_ALT),
        "rcmd" | "rgui" => Some(KEY_RIGHT_GUI),
        _ => None,
    }
}

/// Named key, single printable character (US layout), or hex/decimal HID
/// keyboard usage. Single letters must resolve to their HID usage (0x04..)
/// rather than be mistaken for bare hex digits, so combos like `a` or `c`
/// work.
pub fn parse_key(name: &str) -> Option<u64> {
    let lower = name.trim().to_ascii_lowercase();
    match lower.as_str() {
        "return" | "enter" => return Some(0x28),
        "esc" | "escape" => return Some(0x29),
        "backspace" => return Some(0x2A),
        "delete" | "del" => return Some(0x4C),
        "tab" => return Some(0x2B),
        "space" => return Some(0x2C),
        "right" => return Some(0x4F),
        "left" => return Some(0x50),
        "down" => return Some(0x51),
        "up" => return Some(0x52),
        "home" => return Some(0x4A),
        "end" => return Some(0x4D),
        "pageup" => return Some(0x4B),
        "pagedown" => return Some(0x4E),
        _ => {}
    }
    // Single printable ASCII characters go through the US keymap; this covers
    // every letter, digit and symbol a keyboard shortcut can carry.
    let mut chars = name.trim().chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        if let Some((usage, _)) = ascii_to_usage(c) {
            return Some(usage);
        }
    }
    let other = lower.as_str();
    let raw = other.strip_prefix("0x").unwrap_or(other);
    u64::from_str_radix(raw, 16).ok().filter(|u| *u <= 0xFF)
}

/// Outcome of a typed string: how many characters were sent and skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TypeReport {
    pub typed: usize,
    pub skipped: usize,
}

/// Live Indigo HID connection plus touch-state bookkeeping.
pub struct Hid {
    client: IndigoHidClient<Box<dyn ReadWrite>>,
    touching: Option<(f64, f64)>,
}

const INDIGO_SERVICE: &str = "com.apple.coredevice.hid.indigo";

impl Hid {
    pub async fn connect(session: &Session) -> Result<Self, String> {
        let port = session
            .service_port(INDIGO_SERVICE)
            .ok_or_else(|| format!("Layanan {INDIGO_SERVICE} tidak diiklankan iPhone."))?;
        let mut adapter = session.adapter.clone();
        let stream = adapter
            .connect(port)
            .await
            .map_err(|e| format!("Koneksi HID Indigo gagal: {e}"))?;
        let boxed: Box<dyn ReadWrite> = Box::new(stream);
        let client = <IndigoHidClient<Box<dyn ReadWrite>> as idevice::RsdService>::from_stream(
            boxed,
        )
        .await
        .map_err(|e| format!("Layanan HID Indigo tidak tersedia: {e}"))?;
        Ok(Self { client, touching: None })
    }

    async fn key(&mut self, usage: u64, shift: bool) -> Result<(), String> {
        if shift {
            self.client
                .send_keyboard(KEY_LEFT_SHIFT, ButtonState::Down)
                .await
                .map_err(|e| format!("Shift down gagal: {e}"))?;
        }
        let result = if let Err(e) = self
            .client
            .send_keyboard(usage, ButtonState::Down)
            .await
        {
            Err(format!("Tombol down gagal: {e}"))
        } else {
            tokio::time::sleep(std::time::Duration::from_millis(KEY_GAP_MS)).await;
            match self.client.send_keyboard(usage, ButtonState::Up).await {
                Err(e) => Err(format!("Tombol up gagal: {e}")),
                Ok(()) => {
                    if shift {
                        self.client
                            .send_keyboard(KEY_LEFT_SHIFT, ButtonState::Up)
                            .await
                            .map_err(|e| format!("Shift up gagal: {e}"))?;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(KEY_GAP_MS)).await;
                    Ok(())
                }
            }
        };
        if result.is_err() && shift {
            // Never leave Shift held on the phone if the key tap failed.
            let _ = self
                .client
                .send_keyboard(KEY_LEFT_SHIFT, ButtonState::Up)
                .await;
        }
        result
    }

    pub async fn type_text(
        &mut self,
        text: &str,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<TypeReport, String> {
        let mut report = TypeReport { typed: 0, skipped: 0 };
        for ch in text.chars() {
            check_cancel(cancel)?;
            match ascii_to_usage(ch) {
                Some((usage, shift)) => {
                    self.key(usage, shift).await?;
                    report.typed += 1;
                }
                None => report.skipped += 1,
            }
        }
        Ok(report)
    }

    pub async fn press_named_key(&mut self, name: &str) -> Result<(), String> {
        let usage = parse_key(name).ok_or_else(|| format!("Tombol keyboard tidak dikenal: {name}"))?;
        self.key(usage, false).await
    }

    /// Presses a modifier chord (for example Cmd+A or Cmd+Shift+Z). Modifiers
    /// are held in the order given, the key is tapped, then the modifiers are
    /// released in reverse order. On any send failure the already-pressed
    /// modifiers are released best-effort so the phone is never left with a
    /// stuck modifier.
    pub async fn press_combo(&mut self, modifiers: &[String], key: &str) -> Result<(), String> {
        let key_usage =
            parse_key(key).ok_or_else(|| format!("Tombol keyboard tidak dikenal: {key}"))?;
        let mut usages = Vec::with_capacity(modifiers.len());
        for name in modifiers {
            let usage = modifier_usage(name)
                .ok_or_else(|| format!("Modifier keyboard tidak dikenal: {name}"))?;
            if let Err(e) = self
                .client
                .send_keyboard(usage, ButtonState::Down)
                .await
            {
                self.release_modifiers(&usages).await;
                return Err(format!("Modifier {name} down gagal: {e}"));
            }
            usages.push(usage);
        }
        let down = self
            .client
            .send_keyboard(key_usage, ButtonState::Down)
            .await;
        let result = match down {
            Ok(()) => {
                tokio::time::sleep(std::time::Duration::from_millis(KEY_GAP_MS)).await;
                let up = self
                    .client
                    .send_keyboard(key_usage, ButtonState::Up)
                    .await;
                tokio::time::sleep(std::time::Duration::from_millis(KEY_GAP_MS)).await;
                up.map_err(|e| format!("Tombol up gagal: {e}"))
            }
            Err(e) => Err(format!("Tombol down gagal: {e}")),
        };
        self.release_modifiers(&usages).await;
        result
    }

    async fn release_modifiers(&mut self, usages: &[u64]) {
        for usage in usages.iter().rev() {
            let _ = self
                .client
                .send_keyboard(*usage, ButtonState::Up)
                .await;
        }
    }

    pub async fn press_button(&mut self, id: &str) -> Result<(), String> {
        let def = button(id).ok_or_else(|| format!("Tombol hardware tidak didukung: {id}"))?;
        self.client
            .send_button(def.usage_page, def.usage_code, ButtonState::Down)
            .await
            .map_err(|e| format!("Tombol {} down gagal: {e}", def.label))?;
        tokio::time::sleep(std::time::Duration::from_millis(def.hold_ms)).await;
        self.client
            .send_button(def.usage_page, def.usage_code, ButtonState::Up)
            .await
            .map_err(|e| format!("Tombol {} up gagal: {e}", def.label))
    }

    /// One keep-awake pulse for the duration of an active clipboard sync.
    pub async fn keep_awake_pulse(&mut self) -> Result<(), String> {
        self.client
            .send_button(KEEP_AWAKE_USAGE_PAGE, KEEP_AWAKE_USAGE_CODE, ButtonState::Down)
            .await
            .map_err(|e| format!("Keep-awake down gagal: {e}"))?;
        self.client
            .send_button(KEEP_AWAKE_USAGE_PAGE, KEEP_AWAKE_USAGE_CODE, ButtonState::Up)
            .await
            .map_err(|e| format!("Keep-awake up gagal: {e}"))
    }

    async fn digitizer(&mut self, x: f64, y: f64, event: DigitizerEventType) -> Result<(), String> {
        let x = x.clamp(0.0, 1.0);
        let y = y.clamp(0.0, 1.0);
        self.client
            .send_digitizer((x, y), None, event, DigitizerEdge::None, DigitizerTarget::MainScreen)
            .await
            .map_err(|e| format!("Event sentuh gagal: {e}"))
    }

    /// `action` is `down`, `move`, or `up`; x/y are normalized 0..1 in the
    /// device buffer's orientation.
    pub async fn pointer(&mut self, action: &str, x: f64, y: f64) -> Result<(), String> {
        match action {
            "down" => {
                if let Some((px, py)) = self.touching.take() {
                    let _ = self.digitizer(px, py, DigitizerEventType::End).await;
                }
                self.digitizer(x, y, DigitizerEventType::Start).await?;
                self.touching = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
                Ok(())
            }
            "move" => {
                if self.touching.is_none() {
                    return Ok(());
                }
                self.touching = Some((x.clamp(0.0, 1.0), y.clamp(0.0, 1.0)));
                self.digitizer(x, y, DigitizerEventType::Position).await?;
                tokio::time::sleep(std::time::Duration::from_millis(16)).await;
                Ok(())
            }
            "up" => {
                if self.touching.take().is_none() {
                    return Ok(());
                }
                self.digitizer(x, y, DigitizerEventType::End).await
            }
            other => Err(format!("Aksi pointer tidak dikenal: {other}")),
        }
    }

    async fn home_press(&mut self, hold_ms: u64) -> Result<(), String> {
        self.client
            .send_button(HOME_USAGE_PAGE, HOME_USAGE_CODE, ButtonState::Down)
            .await
            .map_err(|e| format!("Home down gagal: {e}"))?;
        tokio::time::sleep(std::time::Duration::from_millis(hold_ms)).await;
        self.client
            .send_button(HOME_USAGE_PAGE, HOME_USAGE_CODE, ButtonState::Up)
            .await
            .map_err(|e| format!("Home up gagal: {e}"))
    }

    /// Wake the display with a long Home press, click Home on the lit lock
    /// screen to raise the authentication sheet (agent-iphone `unlock.rs`),
    /// then type the password/PIN and Return without touching the screen.
    /// Media stream must already be active (HID auth gate).
    pub async fn unlock(
        &mut self,
        secret: &str,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<String, String> {
        check_cancel(cancel)?;
        self.home_press(UNLOCK_WAKE_MS).await?;
        pause(UNLOCK_WAKE_SETTLE_MS, cancel).await?;
        check_cancel(cancel)?;
        self.home_press(UNLOCK_CLICK_MS).await?;
        pause(UNLOCK_PROMPT_SETTLE_MS, cancel).await?;
        check_cancel(cancel)?;
        if secret.is_empty() {
            return Ok(String::new());
        }
        self.type_text(secret, cancel).await?;
        check_cancel(cancel)?;
        self.key(KEY_RETURN, false).await?;
        Ok(String::new())
    }

    /// Startup automation: unlock the device, then step brightness and volume
    /// down to their floors. iOS only exposes incremental Consumer HID steps
    /// (0x70 Brightness Decrement, 0xEA Volume Decrement), not an absolute
    /// setter, so the only documented way to reach the floor is repeated
    /// presses. iOS has 16 brightness steps; 16 bounded presses each is enough
    /// to saturate both levels regardless of the starting value. A press below
    /// the floor is a no-op. Cancellation is checked between complete HID
    /// reports so a stop request never leaves a button held down.
    pub async fn startup_setup(
        &mut self,
        secret: &str,
        cancel: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        self.unlock(secret, cancel).await?;
        for id in startup_press_sequence() {
            check_cancel(cancel)?;
            self.press_button(id).await?;
        }
        Ok(())
    }
}

/// Number of decrement presses per control during startup automation. iOS's
/// brightness slider has 16 steps, so 16 presses cover any starting level.
pub const STARTUP_LEVEL_DECREMENTS: usize = 16;

/// Ordered Consumer HID button presses run after the startup unlock.
pub fn startup_press_sequence() -> Vec<&'static str> {
    let mut presses = Vec::with_capacity(STARTUP_LEVEL_DECREMENTS * 2);
    presses.extend(std::iter::repeat_n("brightness_down", STARTUP_LEVEL_DECREMENTS));
    presses.extend(std::iter::repeat_n("volume_down", STARTUP_LEVEL_DECREMENTS));
    presses
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_covers_letters_digits_and_shifted_symbols() {
        assert_eq!(ascii_to_usage('a'), Some((0x04, false)));
        assert_eq!(ascii_to_usage('z'), Some((0x1D, false)));
        assert_eq!(ascii_to_usage('A'), Some((0x04, true)));
        assert_eq!(ascii_to_usage('1'), Some((0x1E, false)));
        assert_eq!(ascii_to_usage('0'), Some((0x27, false)));
        assert_eq!(ascii_to_usage('?'), Some((0x38, true)));
        assert_eq!(ascii_to_usage('\n'), Some((0x28, false)));
        assert_eq!(ascii_to_usage('é'), None);
        assert_eq!(ascii_to_usage('€'), None);
    }

    #[test]
    fn named_keys_and_hex_usages_parse() {
        assert_eq!(parse_key("return"), Some(0x28));
        assert_eq!(parse_key("BackSpace"), Some(0x2A));
        assert_eq!(parse_key("0x52"), Some(0x52));
        assert_eq!(parse_key("nope"), None);
        assert_eq!(parse_key("0x100"), None);
    }

    #[test]
    fn shortcut_keys_and_modifiers_map_to_hid_usages() {
        // Letters must hit the keymap, not be interpreted as single hex digits.
        assert_eq!(parse_key("a"), Some(0x04));
        assert_eq!(parse_key("c"), Some(0x06));
        assert_eq!(parse_key("v"), Some(0x19));
        assert_eq!(parse_key("1"), Some(0x1E));
        assert_eq!(parse_key("Z"), Some(0x1D));
        assert_eq!(modifier_usage("cmd"), Some(KEY_LEFT_GUI));
        assert_eq!(modifier_usage("Control"), Some(KEY_LEFT_CTRL));
        assert_eq!(modifier_usage("shift"), Some(KEY_LEFT_SHIFT));
        assert_eq!(modifier_usage("option"), Some(KEY_LEFT_ALT));
        assert_eq!(modifier_usage("bogus"), None);
    }

    #[tokio::test]
    async fn cancellation_wakes_long_pauses_without_sending_anything() {
        // Already-cancelled jobs fail before waiting.
        let (already_tx, mut already_rx) = watch::channel(false);
        already_tx.send(true).unwrap();
        assert_eq!(
            pause(60_000, &mut already_rx).await.unwrap_err(),
            HID_CANCELLED
        );
        // With no cancellation the full pause would be far longer than the
        // test deadline; cancelling wakes it immediately after the current
        // complete HID report.
        let (cancel_tx, mut rx) = watch::channel(false);
        let started = std::time::Instant::now();
        let wake = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            let _ = cancel_tx.send(true);
        });
        assert_eq!(pause(60_000, &mut rx).await.unwrap_err(), HID_CANCELLED);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
        wake.await.unwrap();
    }

    #[tokio::test]
    async fn closed_cancel_channel_aborts_pause_instead_of_returning_early() {
        let (cancel_tx, mut rx) = watch::channel(false);
        drop(cancel_tx);
        let started = std::time::Instant::now();
        assert_eq!(pause(60_000, &mut rx).await.unwrap_err(), HID_CANCELLED);
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    #[test]
    fn startup_sequence_dims_brightness_then_volume_within_bounds() {
        let sequence = startup_press_sequence();
        assert_eq!(sequence.len(), STARTUP_LEVEL_DECREMENTS * 2);
        assert!(sequence[..STARTUP_LEVEL_DECREMENTS]
            .iter()
            .all(|id| *id == "brightness_down"));
        assert!(sequence[STARTUP_LEVEL_DECREMENTS..]
            .iter()
            .all(|id| *id == "volume_down"));
        assert!(sequence.iter().all(|id| button(id).is_some()));
    }

    #[test]
    fn buttons_are_unique_and_have_hold_times() {
        let mut ids: Vec<&str> = BUTTONS.iter().map(|b| b.id).collect();
        ids.sort_unstable();
        ids.dedup();
        assert_eq!(ids.len(), BUTTONS.len());
        assert!(BUTTONS.iter().all(|b| b.hold_ms >= 50));
        assert!(button("home").is_some());
        let up = button("brightness_up").unwrap();
        let down = button("brightness_down").unwrap();
        assert_eq!((up.usage_page, up.usage_code), (0x0C, 0x6F));
        assert_eq!((down.usage_page, down.usage_code), (0x0C, 0x70));
        assert_eq!(button("home").unwrap().usage_code, 0x40);
        assert_eq!(button("lock").unwrap().usage_code, 0x30);
        assert_eq!(button("lock").unwrap().hold_ms, 250);
        assert_eq!(button("volume_up").unwrap().usage_code, 0xE9);
        assert_eq!(button("volume_down").unwrap().usage_code, 0xEA);
        assert_eq!(button("mute").unwrap().usage_code, 0xE2);
        assert_eq!(button("siri").unwrap().usage_code, 0xCF);
        assert_eq!(button("action").unwrap().usage_code, 0x2D);
        assert_eq!(button("camera").unwrap().usage_code, 0x66);
        assert!(button("brightness").is_none());
    }

    #[test]
    fn hardware_buttons_follow_model_capabilities() {
        let ids = |p: &str| -> Vec<&'static str> { buttons_for(p).into_iter().map(|b| b.id).collect() };
        assert!(!ids("iPhone15,5").contains(&"action"));
        assert!(!ids("iPhone15,5").contains(&"camera"));
        assert!(ids("iPhone15,5").contains(&"siri"));
        assert!(ids("iPhone16,1").contains(&"action"));
        assert!(!ids("iPhone16,1").contains(&"camera"));
        assert!(ids("iPhone16,2").contains(&"action"));
        assert!(ids("iPhone17,1").contains(&"action"));
        assert!(ids("iPhone17,1").contains(&"camera"));
        assert!(ids("iPhone17,5").contains(&"action"));
        assert!(!ids("iPhone17,5").contains(&"camera"));
        assert!(ids("iPhone18,5").contains(&"action"));
        assert!(!ids("iPhone18,5").contains(&"camera"));
        assert!(ids("iPhone18,4").contains(&"camera"));
        assert!(!ids("").contains(&"action"));
        assert!(!ids("iPad13,1").contains(&"camera"));
        assert_eq!(buttons_for("iPhone15,5").len(), BUTTONS.len() - 2);
        assert_eq!(ids("iPhone16e"), ids(""));
        assert_eq!(buttons_for("iPhone17,5").len(), BUTTONS.len() - 1);
        assert_eq!(buttons_for("iPhone17,1").len(), BUTTONS.len());
    }

    #[test]
    fn rotation_matches_reference_map() {
        assert_eq!(rotation_degrees("rot0"), 0);
        assert_eq!(rotation_degrees("rot90"), 90);
        assert_eq!(rotation_degrees("rot180"), 180);
        assert_eq!(rotation_degrees("rot270"), -90);
        assert_eq!(rotation_degrees("weird"), 0);
    }

    #[test]
    fn display_selection_prefers_active_builtin_then_primary() {
        let xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict><key>displays</key><array>
<dict><key>displayId</key><integer>3</integer><key>external</key><true/><key>active</key><true/><key>currentMode</key><dict><key>size</key><array><integer>1920</integer><integer>1080</integer></array></dict><key>currentOrientation</key><string>rot0</string></dict>
<dict><key>displayId</key><integer>1</integer><key>external</key><false/><key>active</key><false/><key>primary</key><true/><key>currentMode</key><dict><key>size</key><array><real>1179.0</real><real>2556.0</real></array></dict><key>currentOrientation</key><string>rot90</string></dict>
</array></dict></plist>"#;
        let value = plist::Value::from_reader_xml(xml.as_bytes()).unwrap();
        let info = parse_display(&value).unwrap();
        assert_eq!(info.display_id, 1);
        assert_eq!(info.width, 1179);
        assert_eq!(info.height, 2556);
        assert_eq!(info.rotation, 90);
    }
}
