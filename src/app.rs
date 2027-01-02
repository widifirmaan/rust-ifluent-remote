//! Application engine: wizard flow, connection supervisor, media lifecycle,
//! HID input queue, unlock/startup automation, always-on clipboard and cable detection.
//!
//! Everything here is driven by `Command` values from the UI and reports back
//! through the `Emit` callback. The engine never touches windowing APIs.

use std::collections::{HashSet, VecDeque};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand::RngExt as _;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::mpsc::{self, UnboundedReceiver, UnboundedSender};
use tokio::sync::{oneshot, watch};
use tokio::task::JoinHandle;

use crate::clipboard::{self, ClipboardEvent, ClipboardHandle, ClipboardSignal};
use crate::config::{valid_idle_seconds, ConfigStore, Settings};
use crate::device::{
    ddi, network, tailscale, usb, ConnectError, ConnectFailure, Session, Transport,
};
use crate::display::{self, MediaEvent, MediaHandle};
use crate::files;
use crate::input::{self, Hid};
use crate::logging;
use crate::vault::{encode_b64, Secrets, Vault};
use crate::video::VideoBus;

pub type Emit = Arc<dyn Fn(&str, Value) + Send + Sync>;
type Progress = Arc<dyn Fn(&str) + Send + Sync>;

const CABLE_POLL_EVERY_TICKS: u32 = 2;
const HID_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const HID_STOP_JOIN_TIMEOUT: Duration = Duration::from_secs(3);
const HID_RECONNECT_BACKOFF: Duration = Duration::from_secs(1);
const KEEP_AWAKE_PULSE: Duration = Duration::from_secs(12);
const KEEP_AWAKE_PULSE_TIMEOUT: Duration = Duration::from_secs(1);
const KEEP_AWAKE_HOLD: Duration = Duration::from_secs(30);
const HID_KEEP_AWAKE_RETRY: Duration = Duration::from_secs(5);
/// After this many failed Indigo connects for startup/resume automation, tell
/// the user once that the automation is still retrying in the background.
const HID_AUTOMATION_NOTICE_AFTER: u32 = 3;
/// How long a cancelled connect task may take to kill and reap a Tailscale
/// status CLI child before the task is aborted outright.
const CONNECT_CLI_STOP_GRACE: Duration = Duration::from_millis(400);

/// Deadline of the temporary screen keep-awake window. Only an in-flight
/// clipboard transfer extends it; it expires on its own if the transfer task
/// disappears, so the iPhone's Auto-Lock is never disabled permanently.
#[derive(Default)]
struct SyncAwake {
    until: Option<Instant>,
}

impl SyncAwake {
    fn extend(&mut self, now: Instant) {
        self.until = Some(now + KEEP_AWAKE_HOLD);
    }

    fn clear(&mut self) {
        self.until = None;
    }

    fn active(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| now < until)
    }
}

fn awake_active(awake: &Arc<Mutex<SyncAwake>>, now: Instant) -> bool {
    awake.lock().map(|guard| guard.active(now)).unwrap_or(false)
}

/// UI → engine commands. The renderer sends one `Command` per user action.
#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", rename_all_fields = "camelCase")]
pub enum Command {
    Ready,
    ListUsb,
    PairUsb {
        #[serde(default)]
        udid: Option<String>,
    },
    CancelPair,
    PrepareDevice,
    ListTailscale,
    FinishWizard {
        #[serde(default)]
        tailscale_host: String,
        #[serde(default)]
        tailscale_name: String,
        #[serde(default)]
        tailscale_ip: String,
        /// Single unlock credential: PIN or full password, empty = none.
        #[serde(default)]
        secret: String,
    },
    /// Direct credential edit from the settings sheet.
    SetUnlockSecret {
        #[serde(default)]
        secret: String,
    },
    Connect,
    Disconnect,
    Pause,
    Resume,
    RemotePointer {
        action: String,
        x: f64,
        y: f64,
    },
    RemoteKey {
        #[serde(default)]
        text: Option<String>,
        #[serde(default)]
        name: Option<String>,
        /// Modifier names (`cmd`, `shift`, `alt`, `ctrl`). Empty for a plain
        /// key tap; non-empty sends a held chord such as Cmd+A / Cmd+C.
        #[serde(default)]
        modifiers: Vec<String>,
    },
    RemoteButton {
        name: String,
    },
    RemoteUnlock,
    ClipboardCancel,
    SetIdleSeconds {
        seconds: u64,
    },
    CableChoice {
        action: String,
    },
    /// Re-pair from any entry point (settings, cable modal, wizard): stop the
    /// session, wipe `data/`, and let the engine-authoritative `init_state`
    /// reopen the wizard. Keeps modal state synchronized so no cable prompt
    /// races an open wizard.
    Repair,
    /// The UI wizard opened / closed; suppresses the cable prompt while the
    /// user is in the wizard and re-arms it on close. `id` identifies this
    /// open instance so events from a previous wizard cannot land in it.
    WizardOpen {
        #[serde(default)]
        id: u64,
    },
    WizardClose,
    /// Files dropped from Windows Explorer; uploaded to the iPhone's
    /// `iFluent` folder under the Temporary file-service domain.
    UploadFiles {
        paths: Vec<String>,
    },
    Quit,
}

enum Internal {
    ConnectDone {
        epoch: u64,
        transport: Transport,
        result: Result<Session, ConnectError>,
    },
    /// Progress line from a connect task. Routed through the engine loop so
    /// an attempt cancelled or superseded cannot paint `connecting`/`wifi`
    /// over a later idle/disconnected state after its cancel check passed.
    ConnectStatus {
        epoch: u64,
        phase: &'static str,
        message: String,
    },
    /// Progress line from a USB pairing task. Routed through the engine loop
    /// so a pairing cancelled or superseded cannot paint progress after its
    /// cancel check passed.
    PairProgress {
        epoch: u64,
        wizard_id: u64,
        stage: String,
        message: String,
    },
    PairDone {
        epoch: u64,
        result: Result<usb::PairedInfo, String>,
    },
    /// Progress line from the wizard readiness check, also epoch-validated so
    /// a stale check cannot re-arm the spinner or overwrite the error text.
    WizardPrepareProgress {
        epoch: u64,
        wizard_id: u64,
        message: String,
    },
    WizardPrepareDone {
        epoch: u64,
        result: Result<(), ConnectError>,
    },
    UsbList {
        epoch: u64,
        result: Result<Vec<usb::UsbDevice>, String>,
    },
    TailscaleList {
        epoch: u64,
        result: Result<Vec<tailscale::TailscaleDevice>, String>,
    },
    /// HID worker notice tagged with the session generation that produced it.
    HidNotice {
        generation: u64,
        kind: &'static str,
        message: String,
    },
    /// Startup automation or resume unlock completed successfully for a
    /// specific media stream. Forwarding audio is unlocked only while the
    /// session generation and audio epoch still match the live stream.
    AudioReady {
        generation: u64,
        audio_epoch: u64,
    },
    /// Upload activity from the session generation that started it, routed
    /// through the engine loop so stale transfers cannot paint over the next
    /// session or a disconnected UI.
    Upload {
        generation: u64,
        upload_id: u64,
        message: UploadMessage,
    },
    /// Result of a background USB-presence probe for the cable prompt.
    /// Validated against the cable epoch, session generation and current
    /// settings before touching the modal, so a slow probe cannot reopen a
    /// dismissed prompt or race a newly connected USB session.
    CableProbe {
        id: u64,
        epoch: u64,
        generation: u64,
        udid: String,
        present: bool,
    },
}

enum UploadMessage {
    Event {
        phase: &'static str,
        done: u64,
        total: u64,
        name: String,
        error: Option<String>,
    },
    Notice {
        kind: &'static str,
        message: String,
    },
    /// Sent once when the upload task exits, including early exits where no
    /// terminal progress event was produced (empty queue, cancellation).
    Finished,
}

/// What an upload message owned by the current batch should emit.
enum UploadOut {
    Event {
        phase: &'static str,
        done: u64,
        total: u64,
        name: String,
        error: Option<String>,
    },
    Notice(&'static str, String),
    None,
}

/// True while the current batch still blocks a new upload. Terminal events
/// set `cancel` so a new batch can start immediately even though the id stays
/// owned until `Finished` lets the trailing notice land.
fn upload_busy(slot: &Option<ActiveUpload>) -> bool {
    slot.as_ref()
        .is_some_and(|u| !u.cancel.load(Ordering::Relaxed))
}

/// Applies one upload message for `upload_id` to the active batch slot.
/// Messages from an older/cancelled batch id are dropped (`UploadOut::None`
/// with no state change). The terminal event sets `cancel` but keeps the id
/// owned so the task's trailing terminal notice still matches; `Finished`
/// clears the slot.
fn apply_upload_message(
    slot: &mut Option<ActiveUpload>,
    upload_id: u64,
    message: UploadMessage,
) -> UploadOut {
    let owns_card = slot.as_ref().is_some_and(|u| u.id == upload_id);
    if !owns_card {
        return UploadOut::None;
    }
    match message {
        UploadMessage::Event {
            phase,
            done,
            total,
            name,
            error,
        } => {
            if let Some(u) = slot.as_mut() {
                u.done = done;
                u.total = total;
                if matches!(phase, "done" | "cancelled" | "error") {
                    u.cancel.store(true, Ordering::Relaxed);
                }
            }
            UploadOut::Event {
                phase,
                done,
                total,
                name,
                error,
            }
        }
        UploadMessage::Notice { kind, message } => UploadOut::Notice(kind, message),
        UploadMessage::Finished => {
            *slot = None;
            UploadOut::None
        }
    }
}

/// Clears the active upload id first and returns its last known progress so
/// the caller can settle the card with a cancelled event. Later events from
/// the winding-down task no longer match any batch id.
fn cancel_active_upload(slot: &mut Option<ActiveUpload>) -> Option<(u64, u64)> {
    slot.take().map(|u| {
        u.cancel.store(true, Ordering::Relaxed);
        (u.done, u.total)
    })
}

/// Picks a destination name inside `iFluent/` that is unique within this
/// drop batch. Explorer can include same-named files from different folders;
/// uploading both as `iFluent/<name>` would collide or overwrite on the
/// phone. Collisions are compared case-insensitively (iOS volumes are) and
/// the ` (n)` suffix is inserted before the extension.
fn unique_upload_name(used: &mut HashSet<String>, name: &str) -> String {
    if used.insert(name.to_lowercase()) {
        return name.to_string();
    }
    let (stem, ext) = match name.rfind('.') {
        Some(idx) if idx > 0 => (&name[..idx], &name[idx..]),
        _ => (name, ""),
    };
    let mut n = 2u32;
    loop {
        let candidate = format!("{stem} ({n}){ext}");
        if used.insert(candidate.to_lowercase()) {
            return candidate;
        }
        n += 1;
    }
}

fn upload_event_is_current(
    active_generation: Option<u64>,
    session_generation: u64,
    generation: u64,
) -> bool {
    active_generation == Some(generation) && session_generation == generation
}

/// A cancelled/closed pairing task must not keep painting progress into a
/// freshly reopened wizard. Progress is routed through the engine loop and
/// re-validated against the pairing epoch there, so a TOCTOU after the cancel
/// check cannot leak a stale line.
fn report_pair_progress(
    internal: &UnboundedSender<Internal>,
    cancel: &Arc<AtomicBool>,
    epoch: u64,
    wizard_id: u64,
    stage: &str,
    message: &str,
) {
    if cancel.load(Ordering::Relaxed) {
        return;
    }
    let _ = internal.send(Internal::PairProgress {
        epoch,
        wizard_id,
        stage: stage.to_string(),
        message: message.to_string(),
    });
}

/// Decision for applying an async USB-presence probe to the cable prompt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CableProbeAction {
    Ignore,
    /// The live session runs over USB and the cable is still attached:
    /// remember presence and dismiss any prompt opened before settling.
    UsbActivePresent,
    /// The live USB session lost its cable: clear presence, tear down the
    /// dead tunnel and fall back to Wi-Fi/Tailscale immediately.
    UsbActiveAbsent,
    /// Cable reported attached while on another idle/active transport.
    Present,
    /// Cable reported unplugged: clear presence and dismiss the prompt.
    Absent,
}

#[allow(clippy::too_many_arguments)]
fn cable_probe_action(
    epoch_ok: bool,
    generation_ok: bool,
    wizard_active: bool,
    pairing: bool,
    settings_match: bool,
    connecting: bool,
    transport: Option<Transport>,
    present: bool,
) -> CableProbeAction {
    if !epoch_ok || !generation_ok || wizard_active || pairing || !settings_match || connecting {
        return CableProbeAction::Ignore;
    }
    if transport == Some(Transport::Usb) {
        return if present {
            CableProbeAction::UsbActivePresent
        } else {
            CableProbeAction::UsbActiveAbsent
        };
    }
    if present {
        CableProbeAction::Present
    } else {
        CableProbeAction::Absent
    }
}

/// How a connect attempt should choose transports. `Auto` probes USB and
/// prefers it when attached; `UsbOnly` is used after accepting the cable
/// prompt; `NetworkOnly` skips USB after it was just observed unplugged so the
/// fallback cannot bounce back onto a stale usb_present result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ConnectMode {
    Auto,
    UsbOnly,
    NetworkOnly,
}

/// Frame-still screen-idle state for the active session. Fresh content frames
/// (the bus activity counter ignores duplicate frames and status-bar clock
/// ticks) and the clipboard keep-awake window extend `last_activity`; PC input
/// does not.
fn note_stream_activity(
    media_running: bool,
    frame_gen: u64,
    last_frame_gen: &mut u64,
    last_activity: &mut Instant,
    awake: bool,
    now: Instant,
) {
    if media_running && frame_gen != *last_frame_gen {
        *last_frame_gen = frame_gen;
        *last_activity = now;
    }
    if awake {
        *last_activity = now;
    }
}

fn idle_timeout_expired(
    media_running: bool,
    idle_seconds: u64,
    last_activity: Instant,
    now: Instant,
) -> bool {
    media_running && idle_seconds > 0 && now.duration_since(last_activity) >= Duration::from_secs(idle_seconds)
}

/// Audio forwarding only unlocks for the startup/resume attempt belonging to
/// the live session and media stream; a completion queued before pause or
/// reconnect carries an older generation/epoch and must be ignored.
fn audio_ready_is_current(
    generation: u64,
    audio_epoch: u64,
    active_generation: u64,
    active_audio_epoch: u64,
) -> bool {
    audio_epoch != 0
        && generation == active_generation
        && audio_epoch == active_audio_epoch
}

enum HidJob {
    Pointer { action: String, x: f64, y: f64 },
    Text(String),
    KeyName(String),
    KeyCombo { modifiers: Vec<String>, name: String },
    Button(String),
    Unlock { secret: String },
    /// Auto-unlock after a paused/idle stream resumes; unlocks audio only
    /// when this specific resume attempt succeeds.
    ResumeUnlock { secret: String, audio_epoch: u64 },
    /// Startup automation after a paired connection: unlock, then lower
    /// brightness and volume to their floors, then unlock audio forwarding.
    Startup { secret: String, audio_epoch: u64 },
}

struct HidHandle {
    tx: UnboundedSender<HidJob>,
    /// Priority channel for the stop-time Lock request. It is selected ahead
    /// of queued input and can interrupt a long job at its next safe boundary
    /// so teardown never waits behind startup automation or a long text.
    lock_tx: UnboundedSender<oneshot::Sender<bool>>,
    /// Cancellation flag set on stop; long HID jobs poll it between complete
    /// reports and exit without leaving a key or button held down.
    cancel: watch::Sender<bool>,
    task: JoinHandle<()>,
}

/// Audio epochs belong to startup/resume automation jobs; these are retried
/// after a transient Indigo connect failure instead of being dropped, so
/// audio forwarding and level floors still happen once HID comes up.
fn hid_audio_epoch(job: &HidJob) -> Option<u64> {
    match job {
        HidJob::Startup { audio_epoch, .. } | HidJob::ResumeUnlock { audio_epoch, .. } => {
            Some(*audio_epoch)
        }
        _ => None,
    }
}

/// Pairing material needed to open a fresh tunnel on the same transport after
/// installing the Developer Disk Image.
#[derive(Clone)]
struct ReconnectCtx {
    udid: String,
    host_id: String,
    sending_host: String,
    rp: Vec<u8>,
    pair_record: Vec<u8>,
    tailscale_ip: Option<IpAddr>,
    config: Arc<ConfigStore>,
}

impl ReconnectCtx {
    fn cached_wifi_ip(&self) -> Option<IpAddr> {
        self.config.get().wifi_ip.parse().ok()
    }

    fn remember_wifi_ip(&self, ip: IpAddr) {
        if !ip.is_ipv4() {
            return;
        }
        let text = ip.to_string();
        if self.config.get().wifi_ip == text {
            return;
        }
        // The connect task can finish after a re-pair wipe replaced the
        // settings with a new host identity; never write the old phone's IP
        // back into the fresh data tree.
        let host_id = self.host_id.clone();
        match self
            .config
            .update_if(|s| s.host_id == host_id, |s| s.wifi_ip = text.clone())
        {
            Ok(true) => tracing::info!("IP Wi-Fi iPhone disimpan: {text}"),
            Ok(false) => tracing::warn!("IP Wi-Fi dari sesi lama diabaikan: {text}"),
            Err(e) => tracing::warn!("gagal menyimpan IP Wi-Fi iPhone: {e}"),
        }
    }

    async fn connect(&self, transport: Transport) -> Result<Session, ConnectError> {
        match transport {
            Transport::Usb => usb::connect(&self.udid)
                .await
                .map_err(|e| ConnectError::transient(format!("Koneksi lewat kabel gagal: {e}"))),
            Transport::Wifi => {
                let (session, ip) = network::connect_wifi(
                    &self.sending_host,
                    &self.rp,
                    &self.pair_record,
                    self.cached_wifi_ip(),
                )
                .await?;
                self.remember_wifi_ip(ip);
                Ok(session)
            }
            Transport::Tailscale => {
                let ip = self.tailscale_ip.ok_or_else(|| {
                    ConnectError::transient("Tailscale belum dipilih di wizard.")
                })?;
                network::connect_tailscale(ip, 0, &self.sending_host, &self.rp).await
            }
        }
    }

    async fn reconnect(&self, transport: Transport) -> Result<Session, ConnectError> {
        self.connect(transport).await
    }
}

struct Active {
    session: Session,
    /// Session generation; clipboard, media watchdog and HID notices from an
    /// older session are dropped instead of touching this one.
    generation: u64,
    hid: Option<HidHandle>,
    media: Option<MediaHandle>,
    clipboard: Option<ClipboardHandle>,
    awake: Arc<Mutex<SyncAwake>>,
    /// Baseline for frame-still idle detection: last observed frame counter
    /// and the last time a fresh frame (or an active clipboard keep-awake
    /// window) proved the stream was still needed.
    last_frame_gen: u64,
    last_activity: Instant,
    idle_seconds: u64,
    transport: Transport,
    /// Monotonic id for upload batches in this session and the batch that
    /// currently owns the progress card/cancel button. Only that batch's
    /// events are forwarded, so a winding-down upload (cancelled or
    /// torn down) cannot paint over a newer one.
    next_upload_id: u64,
    active_upload: Option<ActiveUpload>,
    /// Background Wi-Fi-over-USB wake task for this session; aborted on
    /// teardown so a stale wake cannot race the next connection.
    wake_task: Option<JoinHandle<()>>,
    /// Incremented for each startup/resume automation job on the current
    /// media stream; `AudioReady` from a paused or superseded stream is stale.
    audio_epoch: u64,
}

struct ActiveUpload {
    id: u64,
    cancel: Arc<AtomicBool>,
    done: u64,
    total: u64,
}

enum State {
    Idle,
    Connecting { task: JoinHandle<()> },
    Active(Box<Active>),
}

/// A post-await step of a command. If newer UI commands arrived while the
/// command was awaiting teardown/stop work, the loop processes those commands
/// first and only then runs this continuation, revalidating the captured
/// intent epochs/state so a superseded step (wizard closed, cancelled, wiped,
/// disconnected) cannot spawn background work.
enum Deferred {
    StartPair {
        udid: Option<String>,
        wizard_id: u64,
        intent: u64,
    },
    FinishConnect {
        intent: u64,
    },
    CableUsbConnect {
        ctx: ReconnectCtx,
        intent: u64,
    },
}

pub struct Engine {
    config: Arc<ConfigStore>,
    vault: Arc<Vault>,
    video: VideoBus,
    emit: Emit,
    sending_host: String,
    /// `--no-tail` simulation: Tailscale status queries fail as logged out and
    /// never extract or spawn the embedded CLI.
    no_tail: bool,
    state: State,
    rotation: Arc<AtomicI32>,
    media_tx: UnboundedSender<MediaEvent>,
    media_rx: Option<UnboundedReceiver<MediaEvent>>,
    clip_evt_tx: UnboundedSender<(u64, ClipboardEvent)>,
    clip_evt_rx: Option<UnboundedReceiver<(u64, ClipboardEvent)>>,
    clip_sig_tx: UnboundedSender<ClipboardSignal>,
    clip_sig_rx: Option<UnboundedReceiver<ClipboardSignal>>,
    /// Incremented for every live session and on teardown; clipboard, media
    /// watchdog and HID events from an older session are ignored.
    session_generation: u64,
    /// Bumped for every connect attempt and on cancel/teardown; stale
    /// `ConnectDone` results are dropped.
    connect_epoch: u64,
    /// Cancel flag owned by the in-flight connect task. Replaced on every
    /// attempt, set on disconnect/wipe/re-pair.
    connect_cancel: Arc<AtomicBool>,
    /// Watch cancellation for the Tailscale status preflight inside the
    /// in-flight connect task, so its CLI child is killed and reaped before a
    /// re-pair wipe deletes `data/tools/`.
    connect_cli_cancel: Option<watch::Sender<bool>>,
    /// True while that Tailscale status preflight is running; only then does
    /// cancelling a connect wait briefly for the task instead of aborting it.
    connect_cli_running: Arc<AtomicBool>,
    /// Bumped for every USB scan; older USB results are dropped so a slow scan
    /// cannot overwrite a newer list or repopulate a wiped UI. Independent
    /// from the Tailscale epoch so one list's scan never drops the other's
    /// reply and leaves its pending flag stuck.
    usb_scan_epoch: u64,
    ts_scan_epoch: u64,
    /// Cancellation and task handle for the in-flight Tailscale scan. The
    /// scan runs the extracted `data/tools/tailscale.exe`; cancellation kills
    /// and reaps the CLI so a re-pair wipe can delete `data/tools/` safely
    /// and a stale scan cannot re-extract the CLI after the wipe.
    ts_scan_cancel: Option<watch::Sender<bool>>,
    ts_scan_task: Option<JoinHandle<()>>,
    internal_tx: UnboundedSender<Internal>,
    internal_rx: Option<UnboundedReceiver<Internal>>,
    reconnect_at: Option<Instant>,
    backoff_attempt: u32,
    /// Set when an active USB session lost its cable and fell back to the
    /// network. Automatic retries stay network-only until the user explicitly
    /// picks USB from the replug prompt, reconnects manually, or restarts the
    /// wizard/pairing flow; otherwise a retry could silently grab USB again.
    network_only_reconnect: bool,
    pair_running: bool,
    /// Bumped whenever a pairing starts or is discarded by a re-pair wipe.
    /// `PairDone` from an older epoch is dropped instead of saving stale
    /// pairing records into a cleaned `data/`.
    pair_epoch: u64,
    /// Cancel flag owned by the pairing task of the current epoch. A new
    /// pairing gets a fresh flag so a late cancel from the previous wizard
    /// cannot cancel it.
    pair_cancel: Arc<AtomicBool>,
    /// Handle of the in-flight pairing task, aborted on wizard close and
    /// re-pair wipe so an exiting attempt cannot overlap the next one.
    pair_task: Option<JoinHandle<()>>,
    prepare_running: bool,
    prepare_epoch: u64,
    /// Cancel flag owned by the in-flight wizard readiness check. Set when a
    /// new pairing starts or data/ is wiped.
    prepare_cancel: Arc<AtomicBool>,
    /// Handle of the in-flight readiness-check task, aborted when pairing
    /// restarts, the wizard closes, or `data/` is wiped.
    prepare_task: Option<JoinHandle<()>>,
    wizard_ready: bool,
    wizard_paired: bool,
    /// Identity of the currently open UI wizard; mirrored into every
    /// wizard-scoped event so stale results are dropped UI-side.
    wizard_id: u64,
    cable_present: bool,
    cable_modal_open: bool,
    /// Bumped when the cable-prompt context changes (wizard, disconnect,
    /// session start/end). Probes carrying an older epoch are dropped.
    cable_epoch: u64,
    /// Identity of the latest spawned probe; only its reply clears the
    /// in-flight flag, so a stale probe cannot unblock a newer one early.
    cable_probe_id: u64,
    cable_probe_running: bool,
    /// Mirrors the UI wizard/modal: while true the cable prompt must never
    /// open behind or on top of the wizard.
    wizard_active: bool,
    /// Lifecycle epochs bumped at intent-changing command boundaries so
    /// deferred post-await continuations can detect a newer user intent.
    pair_intent_epoch: u64,
    connect_intent_epoch: u64,
    /// Commands that arrived while an async handler was awaiting, plus
    /// continuations waiting for those commands to linearize first.
    backlog: VecDeque<Command>,
    deferred: VecDeque<Deferred>,
    ready: bool,
}

impl Engine {
    /// Builds the engine, the command sender the UI keeps, and the command
    /// receiver to hand to [`Engine::run`] on the tokio runtime.
    pub fn new(
        config: Arc<ConfigStore>,
        vault: Arc<Vault>,
        video: VideoBus,
        emit: Emit,
        sending_host: String,
        no_tail: bool,
    ) -> (Self, UnboundedSender<Command>, UnboundedReceiver<Command>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let (internal_tx, internal_rx) = mpsc::unbounded_channel();
        let (media_tx, media_rx) = mpsc::unbounded_channel();
        let (clip_evt_tx, clip_evt_rx) = mpsc::unbounded_channel();
        let (clip_sig_tx, clip_sig_rx) = mpsc::unbounded_channel();
        let engine = Self {
            config,
            vault,
            video,
            emit,
            sending_host,
            no_tail,
            state: State::Idle,
            rotation: Arc::new(AtomicI32::new(0)),
            media_tx,
            media_rx: Some(media_rx),
            clip_evt_tx,
            clip_evt_rx: Some(clip_evt_rx),
            clip_sig_tx,
            clip_sig_rx: Some(clip_sig_rx),
            session_generation: 0,
            connect_epoch: 0,
            connect_cancel: Arc::new(AtomicBool::new(false)),
            connect_cli_cancel: None,
            connect_cli_running: Arc::new(AtomicBool::new(false)),
            usb_scan_epoch: 0,
            ts_scan_epoch: 0,
            ts_scan_cancel: None,
            ts_scan_task: None,
            internal_tx,
            internal_rx: Some(internal_rx),
            reconnect_at: None,
            backoff_attempt: 0,
            network_only_reconnect: false,
            pair_running: false,
            pair_epoch: 0,
            pair_cancel: Arc::new(AtomicBool::new(false)),
            pair_task: None,
            wizard_id: 0,
            prepare_running: false,
            prepare_epoch: 0,
            prepare_cancel: Arc::new(AtomicBool::new(false)),
            prepare_task: None,
            wizard_ready: false,
            wizard_paired: false,
            cable_present: false,
            cable_modal_open: false,
            cable_epoch: 0,
            cable_probe_id: 0,
            cable_probe_running: false,
            wizard_active: false,
            pair_intent_epoch: 0,
            connect_intent_epoch: 0,
            backlog: VecDeque::new(),
            deferred: VecDeque::new(),
            ready: false,
        };
        (engine, cmd_tx, cmd_rx)
    }

    fn emit(&self, name: &str, payload: Value) {
        (self.emit)(name, payload);
    }

    /// Wizard-scoped event tagged with the open wizard instance. The UI
    /// drops events whose `wizardId` no longer matches, so a late prepare or
    /// pair result cannot mutate a wizard that was closed and reopened.
    fn emit_wizard(&self, name: &str, mut payload: Value) {
        if let Some(obj) = payload.as_object_mut() {
            obj.insert("wizardId".into(), json!(self.wizard_id));
        }
        self.emit(name, payload);
    }

    fn notice(&self, kind: &'static str, message: impl Into<String>) {
        self.emit("notice", json!({ "kind": kind, "message": message.into() }));
    }

    pub async fn run(mut self, mut cmd_rx: UnboundedReceiver<Command>) {
        let mut internal_rx = self.internal_rx.take().expect("internal receiver");
        let mut media_rx = self.media_rx.take().expect("media receiver");
        let mut clip_rx = self.clip_evt_rx.take().expect("clipboard receiver");
        let mut clip_sig_rx = self.clip_sig_rx.take().expect("clipboard signal receiver");
        let mut ticker = tokio::time::interval(Duration::from_secs(1));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        ticker.tick().await;
        let mut cable_counter: u32 = 0;

        loop {
            // Commands that queued behind an awaited handler, and post-await
            // continuations, are linearized explicitly: newer commands first,
            // then continuations that revalidate their captured intent.
            if let Some(c) = self.backlog.pop_front() {
                if self.handle_command_inner(c, Some(&mut cmd_rx)).await {
                    break;
                }
                continue;
            }
            if !self.deferred.is_empty() {
                while let Ok(c) = cmd_rx.try_recv() {
                    self.backlog.push_back(c);
                }
                if !self.backlog.is_empty() {
                    continue;
                }
                let action = self.deferred.pop_front().expect("deferred action");
                self.run_deferred(action);
                continue;
            }
            tokio::select! {
                // UI commands describe the user's current intent and must be
                // linearized before queued async completions. Without `biased`,
                // a `WizardClose` and a just-finished `PairDone` could both be
                // ready and select! could commit pairing records (and start
                // the readiness gate) for a wizard the user already closed.
                biased;
                cmd = cmd_rx.recv() => {
                    match cmd {
                        Some(c) => {
                            if self.handle_command_inner(c, Some(&mut cmd_rx)).await {
                                break;
                            }
                        }
                        None => break,
                    }
                }
                internal = internal_rx.recv() => {
                    if let Some(ev) = internal {
                        self.handle_internal(ev).await;
                    }
                }
                media = media_rx.recv() => {
                    if let Some(ev) = media {
                        self.handle_media(ev).await;
                    }
                }
                clip = clip_rx.recv() => {
                    if let Some((generation, ev)) = clip {
                        self.forward_clipboard_event(generation, ev);
                    }
                }
                signal = clip_sig_rx.recv() => {
                    if let Some(signal) = signal {
                        self.handle_clipboard_signal(signal).await;
                    }
                }
                _ = ticker.tick() => {
                    self.tick().await;
                    cable_counter = cable_counter.wrapping_add(1);
                    if cable_counter >= CABLE_POLL_EVERY_TICKS {
                        cable_counter = 0;
                        self.poll_cable().await;
                    }
                }
            }
        }
        let state = std::mem::replace(&mut self.state, State::Idle);
        self.teardown_state(state).await;
        self.reconnect_at = None;
        self.invalidate_scan_epochs();
        self.stop_tailscale_scan().await;
        self.emit("exit", json!({}));
    }

    #[cfg(test)]
    async fn handle_command(&mut self, cmd: Command) -> bool {
        self.handle_command_inner(cmd, None).await
    }

    /// Drains commands that queued while an async handler was awaiting into
    /// the backlog so the loop linearizes newer user intent before running
    /// the handler's post-await continuation.
    fn newer_commands_queued(
        &mut self,
        rx: Option<&mut UnboundedReceiver<Command>>,
    ) -> bool {
        let Some(rx) = rx else {
            return false;
        };
        let mut queued = false;
        while let Ok(cmd) = rx.try_recv() {
            self.backlog.push_back(cmd);
            queued = true;
        }
        queued
    }

    fn drop_pending_pair_start(&mut self) -> bool {
        let before = self.deferred.len();
        self.deferred
            .retain(|action| !matches!(action, Deferred::StartPair { .. }));
        self.deferred.len() != before
    }

    fn run_deferred(&mut self, action: Deferred) {
        match action {
            Deferred::StartPair {
                udid,
                wizard_id,
                intent,
            } => {
                if !self.wizard_active
                    || self.wizard_id != wizard_id
                    || self.pair_intent_epoch != intent
                    || self.pair_running
                {
                    return;
                }
                self.start_pair(udid);
            }
            Deferred::FinishConnect { intent } => {
                if self.connect_intent_epoch != intent
                    || self.pair_running
                    || !matches!(self.state, State::Idle)
                {
                    return;
                }
                self.backoff_attempt = 0;
                self.begin_connect();
            }
            Deferred::CableUsbConnect { ctx, intent } => {
                if self.connect_intent_epoch != intent
                    || self.wizard_active
                    || self.pair_running
                    || !matches!(self.state, State::Idle)
                {
                    return;
                }
                self.spawn_connect_task(ctx, ConnectMode::UsbOnly);
                self.emit(
                    "media_state",
                    json!({ "running": false, "reason": "reconnecting" }),
                );
                self.emit(
                    "status",
                    json!({ "phase": "connecting", "message": "Menghubungkan lewat kabel USB..." }),
                );
            }
        }
    }

    async fn handle_command_inner(
        &mut self,
        cmd: Command,
        cmd_rx: Option<&mut UnboundedReceiver<Command>>,
    ) -> bool {
        match cmd {
            Command::Ready => {
                self.ready = true;
                self.on_ready();
            }
            Command::ListUsb => {
                // Device scans belong to an open wizard. A delayed scan
                // command must not spawn work after the wizard closed.
                if self.wizard_active {
                    self.spawn_usb_list();
                }
            }
            Command::PairUsb { udid } => {
                // Pairing belongs to an open wizard. A delayed command that
                // arrives after the wizard closed must not start a trust
                // prompt over a running session in the background.
                if self.wizard_active {
                    self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
                    let intent = self.pair_intent_epoch;
                    self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
                    let wizard_id = self.wizard_id;
                    let udid = udid.filter(|u| !u.is_empty());
                    // Pairing writes new trust records for this host. Never
                    // leave a mirror/stream alive or a reconnect timer armed
                    // while the iPhone is showing the Trust dialog: stop the
                    // old session first so the prompt cannot pop up on top of
                    // a running mirror or a reconnect racing the pairing.
                    if !self.pair_running {
                        self.reconnect_at = None;
                        self.backoff_attempt = 0;
                        if matches!(self.state, State::Active(_) | State::Connecting { .. }) {
                            tracing::info!("pairing lewat USB dimulai; sesi aktif dihentikan dulu");
                            self.disconnect("Memasangkan ulang iPhone lewat USB.").await;
                            if self.newer_commands_queued(cmd_rx) {
                                self.deferred.push_back(Deferred::StartPair {
                                    udid,
                                    wizard_id,
                                    intent,
                                });
                                return false;
                            }
                        }
                    }
                    self.start_pair(udid);
                }
            }
            Command::CancelPair => {
                self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
                self.pair_cancel.store(true, Ordering::Relaxed);
                // Cancelling while the start is still waiting for the old
                // session teardown must settle the wizard too, not leave the
                // UI spinner armed for a pairing that never starts.
                if !self.pair_running && self.drop_pending_pair_start() {
                    self.emit_wizard(
                        "pair_error",
                        json!({ "message": "Pemasangan dibatalkan." }),
                    );
                }
            }
            Command::PrepareDevice => self.start_wizard_prepare(),
            Command::ListTailscale => {
                // The Tailscale scan runs/extracts `data/tools/tailscale.exe`.
                // Ignore a delayed command once the wizard is closed so it
                // cannot start against a tree that is being wiped or idle.
                if self.wizard_active {
                    self.spawn_tailscale_list();
                }
            }
            Command::FinishWizard {
                tailscale_host,
                tailscale_name,
                tailscale_ip,
                secret,
            } => {
                self.finish_wizard(
                    tailscale_host,
                    tailscale_name,
                    tailscale_ip,
                    secret,
                    cmd_rx,
                )
                .await
            }
            Command::SetUnlockSecret { secret } => self.set_unlock_secret(secret),
            Command::Connect => self.manual_connect(),
            Command::Disconnect => {
                self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
                self.disconnect("Diputuskan oleh pengguna.").await
            }
            Command::Pause => self.stop_media("paused".to_string()).await,
            Command::Resume => {
                self.resume().await;
            }
            Command::RemotePointer { action, x, y } => {
                self.send_hid(HidJob::Pointer { action, x, y });
            }
            Command::RemoteKey {
                text,
                name,
                modifiers,
            } => {
                if let Some(name) = name.filter(|n| !n.trim().is_empty()) {
                    if modifiers.is_empty() {
                        self.send_hid(HidJob::KeyName(name));
                    } else {
                        self.send_hid(HidJob::KeyCombo { modifiers, name });
                    }
                } else if let Some(text) = text.filter(|t| !t.is_empty()) {
                    self.send_hid(HidJob::Text(text));
                }
            }
            Command::RemoteButton { name } => self.send_hid(HidJob::Button(name)),
            Command::RemoteUnlock => self.unlock().await,
            Command::ClipboardCancel => self.cancel_clipboard(),
            Command::SetIdleSeconds { seconds } => self.set_idle_seconds(seconds),
            Command::CableChoice { action } => self.cable_choice(&action, cmd_rx).await,
            Command::Repair => {
                // Re-pair requires the paired iPhone to be attached over USB.
                // The UI disables the row while absent; revalidate engine-side
                // so a delayed/double-clicked command after an unplug cannot
                // wipe data/ without a cable to pair again.
                if !self.cable_present {
                    self.notice(
                        "error",
                        "Re-pair hanya tersedia saat iPhone terdeteksi lewat kabel USB.",
                    );
                } else {
                    self.wipe_and_restart_wizard().await;
                }
            }
            Command::WizardOpen { id } => self.on_wizard_open(id),
            Command::WizardClose => self.on_wizard_close(),
            Command::UploadFiles { paths } => self.start_upload(paths),
            Command::Quit => return true,
        }
        false
    }

    fn on_ready(&mut self) {
        let settings = self.config.get();
        let secrets = vault_secrets_logged(&self.vault, "startup");
        let has_pairing = secrets.rp_pairing().is_some();
        // Pairing records or the device identity gone while the wizard was
        // marked done: the device must be paired again, fall back to wizard.
        if settings.wizard_done && (!has_pairing || settings.udid.is_empty()) {
            let _ = self.config.update(|s| s.wizard_done = false);
        }
        self.emit_init();
        let settings = self.config.get();
        if settings.wizard_done && has_pairing && matches!(self.state, State::Idle) {
            self.begin_connect();
        }
    }

    /// Updates the paired-iPhone USB presence signal and notifies the UI when
    /// it changes. Settings uses this to gate its Re-pair row; the cable
    /// prompt separately emits `cable_detected`.
    fn set_usb_presence(&mut self, present: bool) {
        if self.cable_present != present {
            self.cable_present = present;
            self.emit("usb_presence", json!({ "present": present }));
        }
    }

    fn emit_init(&self) {
        // (emit_init remains the single authoritative snapshot for the UI.)
        let secrets = vault_secrets_logged(&self.vault, "init state");
        let has_pairing = secrets.rp_pairing().is_some();
        let has_unlock = secrets.unlock_secret().is_some();
        let settings = self.config.get();
        let wizard_done = settings.wizard_done && has_pairing && !settings.udid.is_empty();
        let (connected, media_running, transport) = match &self.state {
            State::Active(a) => (true, a.media.is_some(), Some(a.transport)),
            _ => (false, false, None),
        };
        self.emit(
            "init_state",
            json!({
                "wizardDone": wizard_done,
                "hasPairing": has_pairing,
                "hasUnlock": has_unlock,
                "settings": self.settings_json(),
                "buttons": input::buttons_for(&settings.product_type),
                "connected": connected,
                "mediaRunning": media_running,
                "transport": transport,
                "idleSeconds": settings.idle_seconds,
                "usbPresent": self.cable_present,
            }),
        );
    }

    fn settings_json(&self) -> Value {
        let s = self.config.get();
        let unlock_secret = vault_secrets_logged(&self.vault, "settings snapshot")
            .unlock_secret()
            .map(str::to_string)
            .unwrap_or_default();
        json!({
            "deviceName": s.device_name,
            "productType": s.product_type,
            "udid": s.udid,
            "tailscaleHost": s.tailscale_host,
            "tailscaleName": s.tailscale_name,
            "tailscaleIp": s.tailscale_ip,
            "idleSeconds": s.idle_seconds,
            "unlockSecret": unlock_secret,
        })
    }

    // ---- wizard / pairing ------------------------------------------------

    fn spawn_usb_list(&mut self) {
        self.usb_scan_epoch = self.usb_scan_epoch.wrapping_add(1);
        let epoch = self.usb_scan_epoch;
        let internal = self.internal_tx.clone();
        tokio::spawn(async move {
            let result = usb::list_usb_devices().await;
            let _ = internal.send(Internal::UsbList { epoch, result });
        });
    }

    fn spawn_tailscale_list(&mut self) {
        self.ts_scan_epoch = self.ts_scan_epoch.wrapping_add(1);
        let epoch = self.ts_scan_epoch;
        // Cancel the previous scan and chain its handle: the new task awaits
        // it before touching `data/tools/`, so only one scan extracts/runs at
        // a time while the command loop never blocks on the old child.
        if let Some(cancel) = self.ts_scan_cancel.take() {
            let _ = cancel.send(true);
        }
        let previous = self.ts_scan_task.take();
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        self.ts_scan_cancel = Some(cancel_tx);
        let internal = self.internal_tx.clone();
        let tools = self.config.paths().tools.clone();
        let no_tail = self.no_tail;
        let task = tokio::spawn(async move {
            if let Some(prev) = previous {
                let _ = prev.await;
            }
            let result = tailscale::list_devices(&tools, &mut cancel_rx, no_tail).await;
            let _ = internal.send(Internal::TailscaleList { epoch, result });
        });
        self.ts_scan_task = Some(task);
    }

    /// Cancels the in-flight Tailscale scan and waits for its CLI child to be
    /// reaped. After this returns no process is reading `data/tools/` and no
    /// late scan can write or extract into `data/`.
    async fn stop_tailscale_scan(&mut self) {
        if let Some(cancel) = self.ts_scan_cancel.take() {
            let _ = cancel.send(true);
        }
        if let Some(task) = self.ts_scan_task.take() {
            let _ = task.await;
        }
    }

    fn start_pair(&mut self, udid: Option<String>) {
        if self.pair_running {
            self.notice("info", "Pemasangan sedang berlangsung. Tunggu atau batalkan dulu.");
            return;
        }
        // An armed reconnect timer must never fire into a pairing session.
        self.reconnect_at = None;
        self.backoff_attempt = 0;
        self.network_only_reconnect = false;
        // Pairing supersedes any pending cable prompt/probe: the wizard owns
        // the stage and an in-flight probe reply must not reopen the modal.
        self.invalidate_cable_probe();
        self.close_cable_modal();
        self.pair_running = true;
        // A fresh pairing invalidates any earlier readiness check or pairing
        // task: the wizard must run the Developer Mode / DDI gate again, and a
        // late `WizardPrepareDone` must not mark the new pairing ready. Mark
        // the pairing fresh only once it actually succeeds, so a cancelled or
        // failed attempt does not leave the readiness gate armed.
        self.wizard_paired = false;
        self.wizard_ready = false;
        self.prepare_running = false;
        self.prepare_cancel.store(true, Ordering::Relaxed);
        self.prepare_cancel = Arc::new(AtomicBool::new(false));
        if let Some(task) = self.prepare_task.take() {
            task.abort();
        }
        self.prepare_epoch = self.prepare_epoch.wrapping_add(1);
        if let Some(task) = self.pair_task.take() {
            task.abort();
        }

        self.pair_epoch = self.pair_epoch.wrapping_add(1);
        let pair_epoch = self.pair_epoch;
        let cancel = Arc::new(AtomicBool::new(false));
        self.pair_cancel = cancel.clone();
        let host_id = self.config.get().host_id;
        let sending_host = self.sending_host.clone();
        let internal = self.internal_tx.clone();
        let wizard_id = self.wizard_id;
        let task = tokio::spawn(async move {
            let progress_cancel = cancel.clone();
            let progress_internal = internal.clone();
            let progress = move |stage: &str, message: &str| {
                report_pair_progress(
                    &progress_internal,
                    &progress_cancel,
                    pair_epoch,
                    wizard_id,
                    stage,
                    message,
                );
            };
            let result = usb::pair(&host_id, &sending_host, udid.as_deref(), cancel, progress).await;
            let _ = internal.send(Internal::PairDone {
                epoch: pair_epoch,
                result,
            });
        });
        self.pair_task = Some(task);
    }

    /// Runs the wizard's readiness gate: Developer Mode must be on, the DDI is
    /// installed from the embedded assets, and a fresh USB tunnel must
    /// advertise every CoreDevice service. The wizard cannot finish until this
    /// succeeds.
    fn start_wizard_prepare(&mut self) {
        if !self.wizard_active || self.prepare_running || self.pair_running {
            // Readiness checks only run for the open wizard and never
            // alongside a pairing that is still writing trust records.
            return;
        }
        let secrets = match self.vault.load() {
            Ok(secrets) => secrets,
            Err(e) => {
                self.emit_wizard(
                    "wizard_prepare_error",
                    json!({
                        "message": format!(
                            "data/secrets.enc tidak bisa dibaca ({e}). Pasangkan ulang iPhone lewat USB untuk memulihkan."
                        )
                    }),
                );
                return;
            }
        };
        let (Some(rp), Some(pair_record)) = (secrets.rp_pairing(), secrets.pair_record()) else {
            self.emit_wizard(
                "wizard_prepare_error",
                json!({ "message": "Data pairing tidak ditemukan di data/. Pasangkan ulang iPhone lewat USB." }),
            );
            return;
        };
        let settings = self.config.get();
        if settings.udid.is_empty() {
            self.emit_wizard(
                "wizard_prepare_error",
                json!({ "message": "Belum ada iPhone yang dipasangkan. Pasangkan lewat USB dulu." }),
            );
            return;
        }
        self.prepare_running = true;
        self.wizard_ready = false;
        self.prepare_cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        self.prepare_cancel = cancel.clone();
        if let Some(task) = self.prepare_task.take() {
            task.abort();
        }
        self.prepare_epoch = self.prepare_epoch.wrapping_add(1);
        let epoch = self.prepare_epoch;
        let udid = settings.udid;
        let host_id = settings.host_id;
        let sending_host = self.sending_host.clone();
        let ddi_root = self.config.paths().ddi.clone();
        let pair_record = pair_record.clone();
        let config = self.config.clone();
        let internal = self.internal_tx.clone();
        let wizard_id = self.wizard_id;
        let task = tokio::spawn(async move {
            let progress: Progress = Arc::new({
                let internal = internal.clone();
                let cancel = cancel.clone();
                move |message: &str| {
                    if cancel.load(Ordering::Relaxed) {
                        return;
                    }
                    let _ = internal.send(Internal::WizardPrepareProgress {
                        epoch,
                        wizard_id,
                        message: message.to_string(),
                    });
                }
            });
            let result = prepare_wizard_device(
                &udid,
                &host_id,
                &sending_host,
                &rp,
                &pair_record,
                &ddi_root,
                &config,
                &progress,
                &cancel,
            )
            .await;
            let _ = internal.send(Internal::WizardPrepareDone { epoch, result });
        });
        self.prepare_task = Some(task);
    }

    /// Records a successful pairing: saves trust records/settings and emits
    /// `pair_done` with warnings. Returns false (and emits `pair_error`) when
    /// either file could not be persisted, so the wizard never advances on a
    /// half-written pairing and the readiness check does not start against it.
    fn record_pair_done(&mut self, info: &usb::PairedInfo) -> bool {
        if let Err(e) = self.save_pairing(info) {
            self.notice("error", format!("Gagal menyimpan pairing: {e}"));
            self.emit_wizard(
                "pair_error",
                json!({ "message": format!("Gagal menyimpan data pairing: {e}") }),
            );
            return false;
        }
        self.wizard_paired = true;
        let warnings = usb::pairing_warnings(info.developer_mode, info.product_version.as_deref());
        self.emit_wizard(
            "pair_done",
            json!({
                "purpose": "wizard",
                "udid": info.udid,
                "deviceName": info.device_name,
                "productType": info.product_type,
                "developerMode": info.developer_mode,
                "productVersion": info.product_version,
                "warnings": warnings,
            }),
        );
        true
    }

    fn save_pairing(&self, info: &usb::PairedInfo) -> Result<(), String> {
        // A corrupt/unreadable ciphertext must never block re-pairing: move it
        // aside and start from an empty record so the fresh trust records can
        // be saved. Real I/O failures still abort and are reported.
        let previous = self
            .vault
            .load_for_repair()
            .map_err(|e| format!("data/secrets.enc tidak bisa dibaca: {e}"))?;
        let mut next = previous.clone();
        next.pair_record_b64 = encode_b64(&info.pair_record);
        next.rp_pairing_b64 = encode_b64(&info.rp_pairing);
        self.commit_vault_and_config(&previous, &next, |s| {
            s.udid = info.udid.clone();
            s.device_name = info.device_name.clone();
            s.product_type = info.product_type.clone();
        })
    }

    /// Writes the encrypted vault and non-secret settings as one logical unit.
    /// The vault is saved first; if the settings write fails the previous vault
    /// contents are restored so pairing records and settings never describe
    /// different pairing generations after a failed save.
    fn commit_vault_and_config<F>(
        &self,
        previous: &Secrets,
        next: &Secrets,
        update: F,
    ) -> Result<(), String>
    where
        F: FnOnce(&mut Settings),
    {
        self.vault
            .save(next)
            .map_err(|e| format!("Gagal menyimpan data/ terenkripsi: {e}"))?;
        if let Err(e) = self.config.update(update) {
            return Err(match self.vault.save(previous) {
                Ok(()) => format!("Gagal menyimpan pengaturan: {e}"),
                Err(rollback) => {
                    tracing::error!(
                        "rollback secrets.enc gagal setelah simpan pengaturan gagal: {rollback}"
                    );
                    format!(
                        "Gagal menyimpan pengaturan: {e}; data/ terenkripsi juga gagal dikembalikan: {rollback}"
                    )
                }
            });
        }
        Ok(())
    }

    /// Finishes onboarding/settings wizard. Returns without touching data/
    /// when the wizard was closed before this command reached the engine.
    async fn finish_wizard(
        &mut self,
        tailscale_host: String,
        tailscale_name: String,
        tailscale_ip: String,
        secret: String,
        cmd_rx: Option<&mut UnboundedReceiver<Command>>,
    ) {
        // A pairing or readiness check owns the device records; a delayed
        // FinishWizard from an earlier wizard instance must not save settings
        // or config while those tasks are still writing or inspecting. Always
        // reply so a UI that reserved `finish_pending` reaches a terminal
        // state instead of leaving the Finish button permanently disabled.
        if !self.wizard_active || self.pair_running || self.prepare_running {
            let message = if !self.wizard_active {
                "Wizard sudah ditutup. Buka ulang wizard untuk menyelesaikan.".to_string()
            } else {
                "Pemasangan atau pemeriksaan iPhone masih berjalan. Tunggu sampai selesai."
                    .to_string()
            };
            self.emit_wizard(
                "wizard_error",
                json!({ "field": "busy", "message": message }),
            );
            return;
        }
        let secret = match validate_unlock_secret(&secret) {
            Ok(s) => s,
            Err(message) => {
                self.emit_wizard("wizard_error", json!({ "field": "secret", "message": message }));
                return;
            }
        };
        let tailscale_ip = tailscale_ip.trim().to_string();
        if !tailscale_ip.is_empty() && tailscale_ip.parse::<IpAddr>().is_err() {
            self.emit_wizard(
                "wizard_error",
                json!({ "field": "tailscaleIp", "message": "Alamat IP Tailscale tidak valid." }),
            );
            return;
        }
        let previous = match self.vault.load() {
            Ok(s) => s,
            Err(e) => {
                self.emit_wizard(
                    "wizard_error",
                    json!({ "field": "secret", "message": format!("data/secrets.enc tidak bisa dibaca: {e}. Pairing ulang untuk memulihkan.") }),
                );
                return;
            }
        };
        if previous.rp_pairing().is_none() {
            self.emit_wizard(
                "wizard_error",
                json!({ "field": "pairing", "message": "Pairing iPhone lewat USB dulu sebelum menyelesaikan wizard." }),
            );
            return;
        }
        // The readiness gate is mandatory on first run and after every fresh
        // pairing. Once the wizard is done, the settings shortcuts may change
        // Tailscale / PIN / password without re-running the USB check.
        if (self.wizard_paired || !self.config.get().wizard_done) && !self.wizard_ready {
            self.emit_wizard(
                "wizard_error",
                json!({ "field": "readiness", "message": "Selesaikan langkah Developer Mode: tekan \"Periksa & siapkan iPhone\" sampai semua layanan remote siap." }),
            );
            return;
        }
        let was_done = self.config.get().wizard_done;
        let freshly_paired = self.wizard_paired;
        let mut secrets = previous.clone();
        secrets.set_unlock_secret(&secret);
        if let Err(e) = self.commit_vault_and_config(&previous, &secrets, |s| {
            s.tailscale_host = tailscale_host.trim().to_string();
            s.tailscale_name = tailscale_name.trim().to_string();
            s.tailscale_ip = tailscale_ip;
            s.wizard_done = true;
        }) {
            self.emit_wizard(
                "wizard_error",
                json!({ "field": "secret", "message": e }),
            );
            return;
        }
        self.wizard_paired = false;
        self.wizard_ready = false;
        // Finishing supersedes any pairing start still waiting for the old
        // session teardown and any connect intent still pending.
        self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
        self.drop_pending_pair_start();
        self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
        let connect_intent = self.connect_intent_epoch;
        // Keep `wizard_active` set until the UI processes `wizard_done` and
        // sends `WizardClose`; otherwise the cable poll could open a prompt
        // while the wizard is still on screen and the UI would ignore it.
        self.set_usb_presence(false);
        let buttons = input::buttons_for(&self.config.get().product_type);
        self.emit_wizard(
            "wizard_done",
            json!({
                "settings": self.settings_json(),
                "buttons": buttons,
                "hasUnlock": !secret.is_empty(),
            }),
        );
        // Editing Tailscale / PIN / password from settings keeps the live
        // session untouched: the pairing records did not change. Fresh
        // onboarding or a new pairing tears down the old session so the next
        // tunnel authenticates with the new records.
        let active = matches!(self.state, State::Active(_));
        if finish_keeps_active(was_done, freshly_paired, active) {
            return;
        }
        if !matches!(self.state, State::Idle) {
            self.disconnect("Wizard selesai. Menyambung ulang dengan pairing baru...").await;
            if self.newer_commands_queued(cmd_rx) {
                self.deferred.push_back(Deferred::FinishConnect {
                    intent: connect_intent,
                });
                return;
            }
        }
        self.backoff_attempt = 0;
        self.begin_connect();
    }

    fn set_unlock_secret(&mut self, secret: String) {
        // Echo the raw attempted value on failure so the UI can tell whether
        // this reply belongs to its current in-flight save or a superseded one.
        let attempted = secret.clone();
        let rejected = |engine: &Self, message: String| {
            engine.notice("error", message.clone());
            // Explicit failure reply so the settings sheet drops its pending
            // handshake instead of waiting forever after a rejected save.
            engine.emit(
                "settings_updated",
                json!({ "ok": false, "error": message, "attempted": attempted }),
            );
        };
        let secret = match validate_unlock_secret(&attempted) {
            Ok(s) => s,
            Err(message) => {
                rejected(self, message);
                return;
            }
        };
        let mut secrets = match self.vault.load() {
            Ok(s) => s,
            Err(e) => {
                rejected(self, format!("data/secrets.enc tidak bisa dibaca: {e}"));
                return;
            }
        };
        secrets.set_unlock_secret(&secret);
        if let Err(e) = self.vault.save(&secrets) {
            rejected(self, format!("Gagal menyimpan data/ terenkripsi: {e}"));
            return;
        }
        self.emit(
            "settings_updated",
            json!({
                "ok": true,
                "hasUnlock": !secret.is_empty(),
                "unlockSecret": secret,
            }),
        );
    }

    // ---- connect / reconnect / teardown ----------------------------------

    /// Stops the current `State`, giving a Tailscale status preflight in a
    /// connecting task a short grace window to kill and reap its CLI child
    /// before aborting, so a following wipe can delete `data/tools/` safely.
    async fn teardown_state(&mut self, state: State) {
        self.connect_cancel.store(true, Ordering::Relaxed);
        if let Some(cancel) = self.connect_cli_cancel.take() {
            let _ = cancel.send(true);
        }
        match state {
            State::Connecting { mut task } => {
                let graceful = self.connect_cli_running.load(Ordering::Relaxed)
                    && tokio::time::timeout(CONNECT_CLI_STOP_GRACE, &mut task)
                        .await
                        .is_ok();
                if !graceful {
                    task.abort();
                }
            }
            State::Active(active) => teardown(*active).await,
            State::Idle => {}
        }
        self.connect_cli_running = Arc::new(AtomicBool::new(false));
    }

    /// Spawns one connect attempt and assigns `State::Connecting` before any
    /// status event can reach the UI. `UsbOnly` skips the USB presence probe
    /// and runs the USB tunnel directly (the cable prompt already proved it);
    /// `NetworkOnly` skips USB after an unplug so Wi-Fi/Tailscale takes over.
    fn spawn_connect_task(&mut self, ctx: ReconnectCtx, mode: ConnectMode) {
        self.invalidate_cable_probe();
        self.close_cable_modal();
        self.reconnect_at = None;
        self.backoff_attempt = 0;
        self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
        self.connect_cancel.store(true, Ordering::Relaxed);
        if let Some(cancel) = self.connect_cli_cancel.take() {
            let _ = cancel.send(true);
        }
        self.connect_epoch = self.connect_epoch.wrapping_add(1);
        let epoch = self.connect_epoch;
        let cancel = Arc::new(AtomicBool::new(false));
        self.connect_cancel = cancel.clone();
        let (cli_cancel_tx, mut cli_cancel_rx) = watch::channel(false);
        self.connect_cli_cancel = Some(cli_cancel_tx);
        let cli_running = Arc::new(AtomicBool::new(false));
        self.connect_cli_running = cli_running.clone();
        let ddi_root = self.config.paths().ddi.clone();
        let tools_dir = ctx.config.paths().tools.clone();
        let no_tail = self.no_tail;
        let internal = self.internal_tx.clone();
        let task = tokio::spawn(async move {
            let cancelled = || cancel.load(Ordering::Relaxed);
            let status = |phase: &'static str, message: String| {
                if !cancelled() {
                    send_connect_status(&internal, epoch, phase, message);
                }
            };
            if cancelled() {
                return;
            }
            let plan = match mode {
                ConnectMode::Auto => {
                    status("connecting", "Memeriksa kabel USB...".into());
                    let usb_attached = usb::usb_present(&ctx.udid).await;
                    if cancelled() {
                        return;
                    }
                    // While the paired cable is attached, USB is the only
                    // candidate: falling through to Wi-Fi/Tailscale would
                    // silently demote a live cable session and hide a broken
                    // USB tunnel behind a retry loop.
                    connect_plan_for_mode(ConnectMode::Auto, usb_attached, ctx.tailscale_ip.is_some())
                }
                other => connect_plan_for_mode(other, false, ctx.tailscale_ip.is_some()),
            };
            let progress = status_progress_cancellable(internal.clone(), epoch, cancel.clone());
            let mut failures: Vec<(Transport, ConnectError)> = Vec::new();
            let mut connected: Option<(Transport, Session)> = None;
            for transport in plan {
                if cancelled() {
                    return;
                }
                if transport == Transport::Tailscale {
                    // Fail fast with the real reason (not logged in, stopped,
                    // needs approval) instead of a generic TCP timeout.
                    status("tailscale", "Memeriksa Tailscale di PC ini...".into());
                    cli_running.store(true, Ordering::Relaxed);
                    let ready =
                        tailscale::ensure_ready(&tools_dir, &mut cli_cancel_rx, no_tail).await;
                    cli_running.store(false, Ordering::Relaxed);
                    if cancelled() {
                        return;
                    }
                    if let Err(message) = ready {
                        failures.push((transport, ConnectError::transient(message)));
                        continue;
                    }
                }
                match transport {
                    Transport::Usb => status(
                        "connecting",
                        "Menghubungkan ke iPhone lewat kabel USB...".into(),
                    ),
                    Transport::Wifi => status(
                        "wifi",
                        "Mencari iPhone di Wi-Fi lokal...".into(),
                    ),
                    Transport::Tailscale => status(
                        "tailscale",
                        format!(
                            "Mencoba Tailscale {}...",
                            ctx.tailscale_ip.map(|ip| ip.to_string()).unwrap_or_default()
                        ),
                    ),
                }
                let attempt = ctx.connect(transport).await;
                if cancelled() {
                    return;
                }
                match attempt {
                    Ok(session) => {
                        connected = Some((transport, session));
                        break;
                    }
                    Err(e) => failures.push((transport, e)),
                }
            }
            let (transport, result) = match connected {
                Some((transport, session)) => {
                    let result = prepare_session(
                        session,
                        transport,
                        &ctx,
                        &ddi_root,
                        &progress,
                        &cancel,
                    )
                    .await;
                    (transport, result)
                }
                None => {
                    let (transport, error) =
                        aggregate_connect_failures(failures, ctx.tailscale_ip.is_some());
                    (transport, Err(error))
                }
            };
            if cancelled() {
                return;
            }
            let _ = internal.send(Internal::ConnectDone {
                epoch,
                transport,
                result,
            });
        });
        self.state = State::Connecting { task };
    }

    fn begin_connect(&mut self) {
        self.begin_connect_with(ConnectMode::Auto);
    }

    fn begin_connect_with(&mut self, mode: ConnectMode) {
        if !matches!(self.state, State::Idle) {
            return;
        }
        // Pairing owns the device/USB path until it commits or is cancelled.
        if self.pair_running {
            return;
        }
        let settings = self.config.get();
        let secrets = match self.vault.load() {
            Ok(secrets) => secrets,
            Err(e) => {
                self.emit(
                    "connection_error",
                    json!({
                        "message": format!(
                            "data/secrets.enc tidak bisa dibaca ({e}). Pasangkan ulang iPhone lewat USB untuk memulihkan."
                        )
                    }),
                );
                return;
            }
        };
        let Some(rp) = secrets.rp_pairing() else {
            self.emit(
                "connection_error",
                json!({ "message": "Data pairing tidak ditemukan di data/. Pasangkan ulang iPhone lewat USB." }),
            );
            return;
        };
        let pair_record = secrets.pair_record().unwrap_or_default();
        if settings.udid.is_empty() {
            let _ = self.config.update(|s| s.wizard_done = false);
            self.emit_init();
            self.emit(
                "connection_error",
                json!({ "message": "Belum ada iPhone yang dipasangkan. Jalankan wizard pairing lewat USB." }),
            );
            return;
        }
        let tailscale_ip: Option<IpAddr> = settings.tailscale_ip.parse().ok();
        let ctx = ReconnectCtx {
            udid: settings.udid,
            host_id: settings.host_id,
            sending_host: self.sending_host.clone(),
            rp,
            pair_record,
            tailscale_ip,
            config: self.config.clone(),
        };
        self.spawn_connect_task(ctx, mode);
        let message = match mode {
            ConnectMode::NetworkOnly => "Kabel USB dicabut. Beralih ke Wi-Fi/Tailscale...",
            _ => "Menghubungkan ke iPhone...",
        };
        self.emit(
            "status",
            json!({ "phase": "connecting", "message": message }),
        );
    }

    fn schedule_reconnect(&mut self) {
        if !self.config.get().wizard_done || self.pair_running {
            return;
        }
        if !matches!(self.state, State::Idle) {
            return;
        }
        self.backoff_attempt = self.backoff_attempt.saturating_add(1);
        let shift = (self.backoff_attempt - 1).min(4);
        let base_ms = (1000u64 << shift).min(10_000);
        let jitter = rand::rng().random_range(0..600u64);
        let delay = Duration::from_millis(base_ms + jitter);
        self.reconnect_at = Some(Instant::now() + delay);
        self.emit(
            "status",
            json!({
                "phase": "reconnecting",
                "message": format!("Mencoba lagi dalam {:.1} detik...", delay.as_secs_f32()),
            }),
        );
    }

    fn manual_connect(&mut self) {
        if !matches!(self.state, State::Idle) || self.pair_running || self.wizard_active {
            return;
        }
        let settings = self.config.get();
        let has_pairing = vault_secrets_logged(&self.vault, "manual connect")
            .rp_pairing()
            .is_some();
        if !settings.wizard_done || !has_pairing {
            self.on_ready();
            return;
        }
        self.network_only_reconnect = false;
        self.backoff_attempt = 0;
        self.reconnect_at = None;
        self.begin_connect();
    }

    async fn disconnect(&mut self, reason: impl Into<String>) {
        let reason = reason.into();
        self.reconnect_at = None;
        self.backoff_attempt = 0;
        self.network_only_reconnect = false;
        let cable_was_open = self.cable_modal_open;
        self.cable_modal_open = false;
        self.invalidate_cable_probe();
        // `cable_present` is intentionally retained: a manual disconnect
        // while the cable stays attached must not immediately re-prompt the
        // cable choice modal on the next poll. Wizard open/close re-arms it
        // and a probe reporting the cable gone clears it.
        self.connect_cancel.store(true, Ordering::Relaxed);
        self.connect_epoch = self.connect_epoch.wrapping_add(1);
        let state = std::mem::replace(&mut self.state, State::Idle);
        self.teardown_state(state).await;
        self.session_generation = self.session_generation.wrapping_add(1);
        self.drain_stale_events();
        if cable_was_open {
            self.emit("cable_gone", json!({}));
        }
        self.emit("media_state", json!({ "running": false, "reason": "disconnected" }));
        self.emit("disconnected", json!({ "reason": reason }));
        self.emit("status", json!({ "phase": "idle", "message": "Tidak terhubung." }));
    }

    async fn start_active(&mut self, session: Session, transport: Transport) -> Result<(), String> {
        self.session_generation = self.session_generation.wrapping_add(1);
        let generation = self.session_generation;
        self.invalidate_cable_probe();
        self.close_cable_modal();
        // Discard queued events from the previous session before the new
        // components exist; draining after display::start could swallow a
        // fresh stall from the new watchdog.
        self.drain_stale_events();
        let media = display::start(
            &session,
            self.video.clone(),
            self.rotation.clone(),
            self.media_tx.clone(),
            generation,
        )
        .await
        .map_err(|e| format!("Stream layar gagal dimulai: {e}"))?;
        let settings = self.config.get();
        let clipboard = Some(clipboard::start(
            session.clone(),
            self.config.paths().clipboard.clone(),
            self.clip_evt_tx.clone(),
            generation,
            self.clip_sig_tx.clone(),
        ));
        let mut active = Active {
            generation,
            hid: None,
            media: Some(media),
            clipboard,
            awake: Arc::new(Mutex::new(SyncAwake::default())),
            last_frame_gen: self.video.activity_generation(),
            last_activity: Instant::now(),
            idle_seconds: settings.idle_seconds,
            transport,
            session,
            next_upload_id: 0,
            active_upload: None,
            wake_task: None,
            audio_epoch: 0,
        };
        self.spawn_hid(&mut active);
        let name = if settings.device_name.is_empty() {
            "iPhone".to_string()
        } else {
            settings.device_name
        };
        // Publish the active state before emitting anything: the UI reacts to
        // `connected`/`media_state` with commands (Disconnect, Pause, HID) that
        // must see the live session, not a stale Connecting/Idle state.
        self.state = State::Active(Box::new(active));
        if transport == Transport::Usb {
            // A live USB tunnel proves the cable is attached even before the
            // first periodic probe returns; this enables settings Re-pair
            // immediately and lets an unplug probe clear it accurately.
            self.set_usb_presence(true);
        }
        self.backoff_attempt = 0;
        if transport == Transport::Usb {
            // A live USB tunnel means the network-only unplug fallback no
            // longer applies; future retries may prefer USB again.
            self.network_only_reconnect = false;
            if let State::Active(active) = &mut self.state {
                Self::spawn_usb_wifi_wake(&self.vault, &self.config, &self.sending_host, active);
            }
        }
        self.queue_startup_setup();
        self.emit("connected", json!({ "transport": transport, "deviceName": name }));
        self.emit(
            "status",
            json!({ "phase": "connected", "message": format!("Terhubung lewat {}", transport.label()), "transport": transport }),
        );
        self.emit("media_state", json!({ "running": true, "reason": "active" }));
        Ok(())
    }

    /// While a USB tunnel is live, enable iOS Wi-Fi lockdown and wake the
    /// Remote Pairing Wi-Fi listener in the background so unplugging the
    /// cable can fall straight into local Wi-Fi. The task is stored on the
    /// session and aborted by teardown so it cannot outlive it.
    fn spawn_usb_wifi_wake(
        vault: &Vault,
        config: &ConfigStore,
        sending_host: &str,
        active: &mut Active,
    ) {
        let Some(rp) = vault_secrets_logged(vault, "wake Wi-Fi").rp_pairing() else {
            return;
        };
        let settings = config.get();
        if settings.udid.is_empty() {
            return;
        }
        let udid = settings.udid;
        let sending_host = sending_host.to_string();
        let task = tokio::spawn(async move {
            if usb::wake_wifi_over_usb(&udid, &rp, &sending_host).await {
                tracing::info!("Wi-Fi lockdown & Remote Pairing siap lewat USB untuk {udid}");
            } else {
                tracing::debug!("wake Wi-Fi lewat USB tidak terkonfirmasi untuk {udid}");
            }
        });
        active.wake_task = Some(task);
    }

    /// Queues the automatic wake/unlock + brightness/volume floor routine
    /// whenever a paired session becomes active. A device without a stored
    /// unlock secret still wakes, clicks Home for the prompt, and gets dimmed
    /// and muted; the secret is simply empty.
    fn queue_startup_setup(&mut self) {
        let secret = startup_secret(&self.vault);
        if let State::Active(active) = &mut self.state {
            active.audio_epoch = active.audio_epoch.wrapping_add(1).max(1);
            let audio_epoch = active.audio_epoch;
            if let Some(hid) = &active.hid {
                if hid
                    .tx
                    .send(HidJob::Startup { secret, audio_epoch })
                    .is_err()
                {
                    tracing::warn!("antrean startup automation terputus");
                }
            }
        }
    }

    fn spawn_hid(&self, active: &mut Active) {
        let (tx, rx) = mpsc::unbounded_channel();
        let (lock_tx, lock_rx) = mpsc::unbounded_channel();
        let (cancel, cancel_rx) = watch::channel(false);
        let task = tokio::spawn(hid_worker(
            active.session.clone(),
            rx,
            lock_rx,
            cancel_rx,
            self.internal_tx.clone(),
            active.awake.clone(),
            active.generation,
        ));
        active.hid = Some(HidHandle {
            tx,
            lock_tx,
            cancel,
            task,
        });
    }

    fn drain_media_events(&mut self) {
        if let Some(rx) = self.media_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
    }

    fn drain_clipboard_events(&mut self) {
        if let Some(rx) = self.clip_evt_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
        if let Some(rx) = self.clip_sig_rx.as_mut() {
            while rx.try_recv().is_ok() {}
        }
    }

    fn drain_stale_events(&mut self) {
        self.drain_media_events();
        self.drain_clipboard_events();
    }

    // ---- media -----------------------------------------------------------

    async fn handle_media(&mut self, event: MediaEvent) {
        match event {
            MediaEvent::Stalled { generation } => {
                let active_media = matches!(
                    &self.state,
                    State::Active(a) if a.media.is_some()
                        && a.generation == generation
                        && self.session_generation == generation
                );
                if !active_media {
                    return;
                }
                self.emit(
                    "connection_error",
                    json!({ "message": "Stream layar berhenti mengirim data (stall). Menyambung ulang..." }),
                );
                self.emit("media_state", json!({ "running": false, "reason": "reconnecting" }));
                let state = std::mem::replace(&mut self.state, State::Idle);
                if let State::Active(active) = state {
                    teardown(*active).await;
                }
                self.session_generation = self.session_generation.wrapping_add(1);
                self.invalidate_cable_probe();
                self.close_cable_modal();
                self.drain_stale_events();
                self.schedule_reconnect();
            }
        }
    }

    async fn stop_media(&mut self, reason: String) {
        let (media, hid, awake) = {
            let State::Active(active) = &mut self.state else {
                return;
            };
            let Some(media) = active.media.take() else {
                return;
            };
            (media, active.hid.take(), active.awake.clone())
        };
        stop_hid(hid, &awake).await;
        media.stop().await;
        // The watchdog is joined inside media.stop, but its last message may
        // already sit in the channel; clear it so a paused session cannot
        // consume a stale same-generation stall after resume.
        self.drain_media_events();
        self.emit("media_state", json!({ "running": false, "reason": reason }));
        tracing::debug!("media stream dihentikan: {reason}");
    }

    /// Starts the media stream again on the live tunnel. Returns whether a
    /// stream is running afterwards.
    async fn resume(&mut self) -> bool {
        let active = match std::mem::replace(&mut self.state, State::Idle) {
            State::Active(a) => a,
            other => {
                self.state = other;
                return false;
            }
        };
        if active.media.is_some() {
            self.state = State::Active(active);
            return true;
        }
        // Drop any late stall queued by the stopped watchdog before the new
        // display is started; draining afterwards would eat a fresh event.
        self.drain_media_events();
        let started = display::start(
            &active.session,
            self.video.clone(),
            self.rotation.clone(),
            self.media_tx.clone(),
            active.generation,
        )
        .await;
        match started {
            Ok(media) => {
                let mut active = active;
                active.media = Some(media);
                active.last_frame_gen = self.video.activity_generation();
                active.last_activity = Instant::now();
                self.spawn_hid(&mut active);
                // Resuming the stream must also wake/unlock the iPhone; the
                // user already pressed Lanjutkan, so this needs no extra step.
                let secret = vault_secrets_logged(&self.vault, "resume unlock")
                    .unlock_secret()
                    .map(str::to_string)
                    .unwrap_or_default();
                active.audio_epoch = active.audio_epoch.wrapping_add(1).max(1);
                let audio_epoch = active.audio_epoch;
                if let Some(hid) = &active.hid {
                    if hid
                        .tx
                        .send(HidJob::ResumeUnlock { secret, audio_epoch })
                        .is_err()
                    {
                        tracing::warn!("antrean resume unlock terputus");
                    }
                }
                let transport = active.transport;
                // Restore Active before emitting: a Disconnect/Pause triggered
                // by the resumed UI event must tear down this session.
                self.state = State::Active(active);
                self.emit("media_state", json!({ "running": true, "reason": "resumed" }));
                self.emit(
                    "status",
                    json!({ "phase": "connected", "message": format!("Terhubung lewat {}", transport.label()), "transport": transport }),
                );
                true
            }
            Err(e) => {
                self.emit(
                    "connection_error",
                    json!({ "message": format!("Stream layar gagal dimulai ulang: {e}") }),
                );
                self.emit("media_state", json!({ "running": false, "reason": "error", "message": e }));
                teardown(*active).await;
                self.session_generation = self.session_generation.wrapping_add(1);
                self.invalidate_cable_probe();
                self.close_cable_modal();
                self.drain_stale_events();
                self.schedule_reconnect();
                false
            }
        }
    }

    async fn tick(&mut self) {
        if let Some(at) = self.reconnect_at {
            // A reconnect timer must not start a tunnel behind an open wizard
            // or dismiss an open cable replug prompt; keep it armed and fire
            // once the obstruction clears. After a USB unplug fallback the
            // retry stays network-only so it can never silently grab USB
            // before the user picks it from the prompt.
            if Instant::now() >= at && !self.wizard_active && !self.cable_modal_open {
                self.reconnect_at = None;
                if matches!(self.state, State::Idle) && !self.pair_running {
                    let mode = if self.network_only_reconnect {
                        ConnectMode::NetworkOnly
                    } else {
                        ConnectMode::Auto
                    };
                    self.begin_connect_with(mode);
                }
            }
        }
        let frame_gen = self.video.activity_generation();
        if let State::Active(a) = &mut self.state {
            let now = Instant::now();
            // Screen timeout follows frame arrival, not PC input: a still
            // stream times out even while the user clicks around. A running
            // clipboard transfer still extends the screen-on window.
            let awake = awake_active(&a.awake, now);
            note_stream_activity(
                a.media.is_some(),
                frame_gen,
                &mut a.last_frame_gen,
                &mut a.last_activity,
                awake,
                now,
            );
        }
        let idle = match &self.state {
            // 0 means the stream stays on until the user pauses or disconnects.
            State::Active(a) => {
                idle_timeout_expired(a.media.is_some(), a.idle_seconds, a.last_activity, Instant::now())
            }
            _ => false,
        };
        if idle {
            tracing::info!("stream dihentikan: layar iPhone tidak berubah (idle timeout)");
            self.stop_media("idle".to_string()).await;
        }
    }

    fn send_hid(&mut self, job: HidJob) {
        let emit = self.emit.clone();
        if let State::Active(active) = &mut self.state {
            if let Some(hid) = &active.hid {
                if hid.tx.send(job).is_err() {
                    emit(
                        "notice",
                        json!({ "kind": "error", "message": "Antrean input terputus. Tekan Lanjutkan atau sambung ulang." }),
                    );
                }
            } else {
                emit(
                    "notice",
                    json!({ "kind": "info", "message": "Stream sedang dijeda. Tekan Lanjutkan untuk mengaktifkan input." }),
                );
            }
        } else {
            emit(
                "notice",
                json!({ "kind": "info", "message": "Belum terhubung ke iPhone." }),
            );
        }
    }

    async fn unlock(&mut self) {
        let secret = vault_secrets_logged(&self.vault, "unlock")
            .unlock_secret()
            .map(str::to_string)
            .unwrap_or_default();
        if !matches!(self.state, State::Active(_)) {
            return;
        }
        let needs_resume = matches!(&self.state, State::Active(a) if a.media.is_none());
        if needs_resume {
            // resume() auto-unlocks once the stream is back; a failure has
            // already reported and scheduled a reconnect.
            let _ = self.resume().await;
            return;
        }
        self.send_hid(HidJob::Unlock { secret });
    }

    /// Uploads dropped files into the iPhone's `iFluent` folder (Temporary
    /// domain). Progress is emitted as aggregate bytes handed to the data
    /// port; each file is capped and cancelled at the next boundary when the
    /// session tears down.
    fn start_upload(&mut self, paths: Vec<String>) {
        if !matches!(self.state, State::Active(_)) {
            self.notice("error", "Belum terhubung ke iPhone. Sambungkan dulu sebelum mengirim file.");
            return;
        }
        if let State::Active(active) = &self.state {
            if upload_busy(&active.active_upload) {
                self.notice(
                    "info",
                    "Unggahan sebelumnya masih berjalan. Tunggu selesai atau batalkan dulu.",
                );
                return;
            }
        }
        let (session, generation, internal, upload_id, cancel) = match &mut self.state {
            State::Active(active) => {
                let upload_id = active.next_upload_id.wrapping_add(1);
                active.next_upload_id = upload_id;
                let cancel = Arc::new(AtomicBool::new(false));
                active.active_upload = Some(ActiveUpload {
                    id: upload_id,
                    cancel: cancel.clone(),
                    done: 0,
                    total: 0,
                });
                (
                    active.session.clone(),
                    active.generation,
                    self.internal_tx.clone(),
                    upload_id,
                    cancel,
                )
            }
            _ => return,
        };
        let files: Vec<PathBuf> = paths.into_iter().map(PathBuf::from).collect();
        tokio::spawn(async move {
            let _finish = UploadFinished {
                internal: internal.clone(),
                generation,
                upload_id,
            };
            let upload_cancel = cancel;
            let cancelled = || upload_cancel.load(Ordering::Relaxed);
            if cancelled() {
                return;
            }
            let mut queue: Vec<(PathBuf, String, u64)> = Vec::new();
            let mut total: u64 = 0;
            let mut used_names: HashSet<String> = HashSet::new();
            for path in files {
                if cancelled() {
                    return;
                }
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                match std::fs::metadata(&path) {
                    Ok(meta) if meta.is_file() => {
                        if meta.len() > files::MAX_FILE_SIZE {
                            send_upload_notice(
                                &internal,
                                generation,
                                upload_id,
                                "error",
                                format!("{name}: ukuran melebihi batas 1 GiB."),
                            );
                            continue;
                        }
                        let remote_name = unique_upload_name(&mut used_names, &name);
                        total = total.saturating_add(meta.len());
                        queue.push((path, remote_name, meta.len()));
                    }
                    Ok(_) => send_upload_notice(
                        &internal,
                        generation,
                        upload_id,
                        "error",
                        format!("{name}: hanya file yang didukung (bukan folder)."),
                    ),
                    Err(e) => send_upload_notice(
                        &internal,
                        generation,
                        upload_id,
                        "error",
                        format!("{name}: tidak bisa dibaca ({e})."),
                    ),
                }
            }
            if queue.is_empty() || cancelled() {
                return;
            }
            let count = queue.len();
            tracing::info!("unggah dimulai: {count} file, {total} B ke Temporary/iFluent");
            send_upload_event(
                &internal,
                generation,
                upload_id,
                "start",
                0,
                total,
                format!("Mengirim {count} file ke iFluent"),
                None,
            );
            let mut sent: u64 = 0;
            let mut ok_count = 0usize;
            let cancel_once = |sent: u64, total: u64, failed_name: &str| {
                send_upload_event(
                    &internal,
                    generation,
                    upload_id,
                    "cancelled",
                    sent,
                    total,
                    failed_name.to_string(),
                    None,
                );
                send_upload_notice(
                    &internal,
                    generation,
                    upload_id,
                    "info",
                    format!("Unggahan {failed_name} dibatalkan karena sesi berakhir."),
                );
            };
            for (path, name, size) in queue {
                if cancelled() {
                    cancel_once(sent, total, &name);
                    return;
                }
                let mut progress = |done: u64, _file_total: u64| {
                    if !cancelled() {
                        send_upload_event(
                            &internal,
                            generation,
                            upload_id,
                            "progress",
                            sent.saturating_add(done),
                            total,
                            name.clone(),
                            None,
                        );
                    }
                };
                let mut transfer = files::Transfer {
                    is_cancelled: &cancelled,
                    on_progress: &mut progress,
                };
                match files::upload_to_ifluent(&session, &path, &name, size, &mut transfer).await {
                    Ok(written) => {
                        sent = sent.saturating_add(written);
                        ok_count += 1;
                        if cancelled() {
                            cancel_once(sent, total, &name);
                            return;
                        }
                    }
                    Err(e) => {
                        if cancelled() {
                            cancel_once(sent, total, &name);
                            return;
                        }
                        tracing::warn!("unggah {name} gagal: {e}");
                        send_upload_event(
                            &internal,
                            generation,
                            upload_id,
                            "error",
                            sent,
                            total,
                            name.clone(),
                            Some(e.clone()),
                        );
                        send_upload_notice(
                            &internal,
                            generation,
                            upload_id,
                            "error",
                            format!("Gagal mengirim {name}: {e}"),
                        );
                        return;
                    }
                }
            }
            if cancelled() {
                return;
            }
            tracing::info!("unggah selesai: {ok_count} file, {total} B ke Temporary/iFluent");
            send_upload_event(
                &internal,
                generation,
                upload_id,
                "done",
                total,
                total,
                format!("{ok_count} file tersimpan di folder iFluent (Temporary)"),
                None,
            );
            send_upload_notice(
                &internal,
                generation,
                upload_id,
                "success",
                format!("{ok_count} file dikirim ke folder iFluent di iPhone."),
            );
        });
    }

    fn set_idle_seconds(&mut self, seconds: u64) {
        if !valid_idle_seconds(seconds) {
            return;
        }
        if let Err(e) = self.config.update(|s| s.idle_seconds = seconds) {
            self.notice("error", format!("Gagal menyimpan pengaturan timeout layar: {e}"));
            return;
        }
        if let State::Active(active) = &mut self.state {
            active.idle_seconds = seconds;
            // A new timeout starts counting from the change, not from the last
            // input under the old value.
            active.last_activity = Instant::now();
        }
        tracing::debug!("idle timeout set to {seconds} s");
        self.emit("idle_timeout", json!({ "seconds": seconds }));
    }

    fn cancel_clipboard(&mut self) {
        let cancelled_upload = match &mut self.state {
            State::Active(active) => {
                if let Some(handle) = &active.clipboard {
                    handle.cancel();
                }
                cancel_active_upload(&mut active.active_upload)
            }
            _ => None,
        };
        if let Some((done, total)) = cancelled_upload {
            // Clearing the active upload id first means the winding-down
            // task's later events are dropped; the card is settled here.
            self.emit("upload", upload_payload("cancelled", done, total, "", None));
        }
    }

    fn forward_clipboard_event(&mut self, generation: u64, event: ClipboardEvent) {
        let active_generation = match &self.state {
            State::Active(active) => Some(active.generation),
            _ => None,
        };
        if !clipboard_event_is_current(active_generation, self.session_generation, generation) {
            return;
        }
        if let State::Active(active) = &self.state {
            if let Ok(mut awake) = active.awake.lock() {
                match &event {
                    ClipboardEvent::Progress { phase, .. }
                        if !matches!(*phase, "done" | "cancelled") =>
                    {
                        awake.extend(Instant::now());
                    }
                    _ => awake.clear(),
                }
            }
        }
        self.emit("clipboard", serde_json::to_value(event).unwrap_or(Value::Null));
    }

    async fn handle_clipboard_signal(&mut self, signal: ClipboardSignal) {
        let ClipboardSignal::SessionLost { generation } = signal;
        if generation != self.session_generation || !matches!(self.state, State::Active(_)) {
            return;
        }
        tracing::warn!("clipboard reported a dead tunnel; reconnecting");
        self.emit(
            "connection_error",
            json!({ "message": "Tunnel ke iPhone terputus. Menyambung ulang..." }),
        );
        self.emit("media_state", json!({ "running": false, "reason": "reconnecting" }));
        let state = std::mem::replace(&mut self.state, State::Idle);
        if let State::Active(active) = state {
            teardown(*active).await;
        }
        self.session_generation = self.session_generation.wrapping_add(1);
        self.invalidate_cable_probe();
        self.close_cable_modal();
        self.drain_stale_events();
        self.schedule_reconnect();
    }

    // ---- cable -----------------------------------------------------------

    fn on_wizard_open(&mut self, id: u64) {
        if id != self.wizard_id {
            // A new wizard instance supersedes any task still running for the
            // previous one; its late completion must not land in this wizard.
            self.cancel_wizard_tasks();
        }
        self.wizard_id = id;
        self.wizard_active = true;
        self.network_only_reconnect = false;
        // A new wizard instance supersedes any deferred pairing start or
        // connect continuation from the previous wizard/state.
        self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
        self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
        self.deferred.clear();
        // Any scan started for an earlier wizard instance is stale from this
        // point on, even if the new instance has the same wizard id.
        self.invalidate_scan_epochs();
        self.invalidate_cable_probe();
        // Re-arm cable detection after the wizard closes so a cable still
        // attached at that point prompts once, not never.
        self.set_usb_presence(false);
        self.close_cable_modal();
    }

    fn on_wizard_close(&mut self) {
        let was_active = self.wizard_active;
        self.wizard_active = false;
        // A closed wizard supersedes a pairing start still waiting for the old
        // session teardown. The connect intent epoch is deliberately not
        // bumped: `FinishWizard` auto-connects after the UI's expected close.
        self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
        self.drop_pending_pair_start();
        // A scan result that lands after the wizard closed must not repopulate
        // the device cache or re-arm a spinner for the next open.
        self.invalidate_scan_epochs();
        self.invalidate_cable_probe();
        // A spurious close when no wizard was open (the startup init_state on
        // a paired device) must not clear presence learned from a live USB
        // session before the next cable probe re-confirms it.
        if was_active {
            self.set_usb_presence(false);
            self.close_cable_modal();
        }
        // A closed wizard must not become ready or finish pairing in the
        // background. Invalidate any in-flight prepare/pair task so its late
        // completion cannot arm readiness or save pairing records after the
        // user walked away; the next open starts from a clean check.
        self.cancel_wizard_tasks();
    }

    fn invalidate_scan_epochs(&mut self) {
        self.usb_scan_epoch = self.usb_scan_epoch.wrapping_add(1);
        self.ts_scan_epoch = self.ts_scan_epoch.wrapping_add(1);
        if let Some(cancel) = &self.ts_scan_cancel {
            let _ = cancel.send(true);
        }
    }

    /// Cancels in-flight pairing and readiness tasks and bumps both epochs so
    /// their results are dropped. Used when the wizard closes or is replaced
    /// by a new instance.
    fn cancel_wizard_tasks(&mut self) {
        if self.prepare_running {
            self.prepare_running = false;
            self.wizard_ready = false;
            self.prepare_cancel.store(true, Ordering::Relaxed);
            self.prepare_cancel = Arc::new(AtomicBool::new(false));
            if let Some(task) = self.prepare_task.take() {
                task.abort();
            }
            self.prepare_epoch = self.prepare_epoch.wrapping_add(1);
        }
        if self.pair_running {
            self.pair_cancel.store(true, Ordering::Relaxed);
            self.pair_cancel = Arc::new(AtomicBool::new(false));
            if let Some(task) = self.pair_task.take() {
                task.abort();
            }
            self.pair_epoch = self.pair_epoch.wrapping_add(1);
            self.pair_running = false;
            self.wizard_paired = false;
        }
    }

    /// Invalidates any in-flight cable probe and re-arms detection for the new
    /// state. Called whenever the modal context changes.
    fn invalidate_cable_probe(&mut self) {
        self.cable_epoch = self.cable_epoch.wrapping_add(1);
        self.cable_probe_running = false;
    }

    fn close_cable_modal(&mut self) {
        if self.cable_modal_open {
            self.cable_modal_open = false;
            self.emit("cable_gone", json!({}));
        }
    }

    async fn poll_cable(&mut self) {
        if self.wizard_active || self.pair_running {
            self.close_cable_modal();
            return;
        }
        let settings = self.config.get();
        if settings.udid.is_empty() || !settings.wizard_done {
            // A cleared/re-paired config must not leave a stale cable prompt
            // covering the fresh wizard.
            self.set_usb_presence(false);
            self.close_cable_modal();
            return;
        }
        if matches!(self.state, State::Connecting { .. }) {
            // Never pop the cable prompt over an in-flight connection: the
            // connect task is already choosing USB first when the cable is
            // attached, and prompting here would leave the modal covering a
            // live USB session once the transport settles.
            self.close_cable_modal();
            return;
        }
        // Probe in every settled state, including an active USB session:
        // only a fresh probe can notice the cable was unplugged and trigger
        // the immediate Wi-Fi/Tailscale fallback. The probe is spawned
        // instead of awaited inline: the engine loop must keep processing
        // commands/events while usbmuxd is queried, and the reply is
        // revalidated against the epoch/session before use.
        if self.cable_probe_running {
            return;
        }
        let udid = settings.udid.clone();
        let generation = self.session_generation;
        let epoch = self.cable_epoch;
        self.cable_probe_id = self.cable_probe_id.wrapping_add(1);
        let id = self.cable_probe_id;
        self.cable_probe_running = true;
        let internal = self.internal_tx.clone();
        tokio::spawn(async move {
            let present = usb::usb_present(&udid).await;
            let _ = internal.send(Internal::CableProbe {
                id,
                epoch,
                generation,
                udid,
                present,
            });
        });
    }

    async fn apply_cable_probe(&mut self, epoch: u64, generation: u64, udid: &str, present: bool) {
        // Revalidate after the await: the wizard may have opened, the pairing
        // may have been wiped, or the transport may have settled to USB while
        // the probe was in flight. Stale states must not open or close modals.
        let settings_now = self.config.get();
        let (connecting, transport_now) = match &self.state {
            State::Active(a) => (false, Some(a.transport)),
            State::Connecting { .. } => (true, None),
            State::Idle => (false, None),
        };
        let action = cable_probe_action(
            epoch == self.cable_epoch,
            generation == self.session_generation,
            self.wizard_active,
            self.pair_running,
            settings_now.udid == udid && settings_now.wizard_done,
            connecting,
            transport_now,
            present,
        );
        match action {
            CableProbeAction::Ignore => {}
            CableProbeAction::UsbActivePresent => {
                self.set_usb_presence(true);
                self.close_cable_modal();
            }
            CableProbeAction::UsbActiveAbsent => {
                self.set_usb_presence(false);
                self.close_cable_modal();
                self.fallback_from_usb_unplug().await;
            }
            CableProbeAction::Present => {
                let was_present = self.cable_present;
                self.set_usb_presence(true);
                if !was_present && !self.cable_modal_open {
                    self.cable_modal_open = true;
                    self.emit(
                        "cable_detected",
                        json!({ "udid": udid, "name": settings_now.device_name }),
                    );
                }
            }
            CableProbeAction::Absent => {
                self.set_usb_presence(false);
                self.close_cable_modal();
            }
        }
    }

    /// Tears down an active USB session whose cable just disappeared and
    /// immediately starts a network-only connect attempt (local Wi-Fi first,
    /// then Tailscale when configured).
    async fn fallback_from_usb_unplug(&mut self) {
        self.reconnect_at = None;
        self.backoff_attempt = 0;
        self.network_only_reconnect = true;
        let state = std::mem::replace(&mut self.state, State::Idle);
        if let State::Active(active) = state {
            teardown(*active).await;
        }
        self.session_generation = self.session_generation.wrapping_add(1);
        self.invalidate_cable_probe();
        self.drain_stale_events();
        self.emit(
            "media_state",
            json!({ "running": false, "reason": "reconnecting" }),
        );
        self.begin_connect_with(ConnectMode::NetworkOnly);
    }

    async fn cable_choice(
        &mut self,
        action: &str,
        cmd_rx: Option<&mut UnboundedReceiver<Command>>,
    ) {
        // A delayed click must not tear down a live session after the modal
        // was dismissed (cable unplugged, wizard opened, disconnect).
        if !self.cable_modal_open || self.wizard_active {
            return;
        }
        self.invalidate_cable_probe();
        match action {
            "usb" => {
                // The UI closes its copy as soon as the choice is clicked;
                // keep the engine copy in sync on every early return so a
                // dismissed prompt is never left authoritative.
                // A pairing owns the USB link; a delayed "usb" click must not
                // tear down or reconnect over it. Repair below still cancels
                // the pairing and wipes, which is its purpose.
                if self.pair_running {
                    self.close_cable_modal();
                    return;
                }
                self.network_only_reconnect = false;
                self.close_cable_modal();
                let settings = self.config.get();
                if settings.udid.is_empty() {
                    self.notice("error", "Belum ada iPhone yang dipasangkan.");
                    return;
                }
                let secrets = match self.vault.load() {
                    Ok(secrets) => secrets,
                    Err(e) => {
                        self.notice(
                            "error",
                            format!(
                                "data/secrets.enc tidak bisa dibaca ({e}). Pasangkan ulang iPhone lewat USB untuk memulihkan."
                            ),
                        );
                        return;
                    }
                };
                let Some(rp) = secrets.rp_pairing() else {
                    self.notice(
                        "error",
                        "Data pairing tidak ditemukan di data/. Pasangkan ulang iPhone lewat USB.",
                    );
                    return;
                };
                let pair_record = secrets.pair_record().unwrap_or_default();
                self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
                let intent = self.connect_intent_epoch;
                self.connect_cancel.store(true, Ordering::Relaxed);
                let state = std::mem::replace(&mut self.state, State::Idle);
                self.teardown_state(state).await;
                self.session_generation = self.session_generation.wrapping_add(1);
                self.drain_stale_events();
                let tailscale_ip = settings.tailscale_ip.parse().ok();
                let ctx = ReconnectCtx {
                    udid: settings.udid,
                    host_id: settings.host_id,
                    sending_host: self.sending_host.clone(),
                    rp,
                    pair_record,
                    tailscale_ip,
                    config: self.config.clone(),
                };
                if self.newer_commands_queued(cmd_rx) {
                    self.deferred
                        .push_back(Deferred::CableUsbConnect { ctx, intent });
                    return;
                }
                self.spawn_connect_task(ctx, ConnectMode::UsbOnly);
                self.emit("media_state", json!({ "running": false, "reason": "reconnecting" }));
                self.emit(
                    "status",
                    json!({ "phase": "connecting", "message": "Menghubungkan lewat kabel USB..." }),
                );
            }
            "repair" => {
                // Keep wipe_and_restart_wizard responsible for closing the
                // modal and notifying the UI; it clears cable state itself.
                self.wipe_and_restart_wizard().await;
            }
            _ => {}
        }
    }

    /// Re-pair from the cable modal: stop the live session cleanly, delete
    /// everything under `data/` (old pairing, secrets, key, clipboard scratch,
    /// logs, cached tools and DDI), generate a fresh host identity/key, and
    /// reopen the wizard at step 1. The next pairing runs against a clean
    /// slate instead of mixing old and new pairing records.
    async fn wipe_and_restart_wizard(&mut self) {
        // Bump both epochs first: any in-flight pairing or readiness check is
        // now stale and its completion is dropped instead of repopulating the
        // freshly wiped data/.
        self.pair_cancel.store(true, Ordering::Relaxed);
        if let Some(task) = self.pair_task.take() {
            task.abort();
        }
        self.pair_epoch = self.pair_epoch.wrapping_add(1);
        self.pair_running = false;
        self.prepare_running = false;
        self.prepare_cancel.store(true, Ordering::Relaxed);
        self.prepare_cancel = Arc::new(AtomicBool::new(false));
        if let Some(task) = self.prepare_task.take() {
            task.abort();
        }
        self.prepare_epoch = self.prepare_epoch.wrapping_add(1);
        self.pair_intent_epoch = self.pair_intent_epoch.wrapping_add(1);
        self.connect_intent_epoch = self.connect_intent_epoch.wrapping_add(1);
        self.deferred.clear();
        self.network_only_reconnect = false;
        self.connect_cancel.store(true, Ordering::Relaxed);
        self.connect_epoch = self.connect_epoch.wrapping_add(1);
        self.invalidate_scan_epochs();
        self.wizard_paired = false;
        self.wizard_ready = false;
        let cable_was_open = self.cable_modal_open;
        self.cable_modal_open = false;
        self.set_usb_presence(false);
        self.invalidate_cable_probe();
        self.wizard_active = true;
        self.reconnect_at = None;
        self.backoff_attempt = 0;
        let state = std::mem::replace(&mut self.state, State::Idle);
        self.teardown_state(state).await;
        self.session_generation = self.session_generation.wrapping_add(1);
        self.drain_stale_events();
        if cable_was_open {
            self.emit("cable_gone", json!({}));
        }
        self.emit("media_state", json!({ "running": false, "reason": "disconnected" }));
        self.emit(
            "disconnected",
            json!({ "reason": "Data pairing dihapus. Jalankan wizard ulang lewat USB." }),
        );

        // The Tailscale scan runs `data/tools/tailscale.exe`; cancel and reap
        // it before the tree is removed so the exe is not locked on Windows
        // and the cancelled scan cannot re-extract it after the wipe.
        self.stop_tailscale_scan().await;
        logging::detach();
        let wipe = self.config.paths().wipe_data();
        if let Err(e) = &wipe {
            tracing::error!("wipe data gagal sebagian: {e}");
            self.notice("error", format!("Gagal menghapus sebagian data/: {e}"));
        }
        if let Err(e) = self.config.reset() {
            self.notice("error", format!("Gagal membuat pengaturan baru: {e}"));
        }
        if let Err(e) = self.vault.reset() {
            self.notice("error", format!("Gagal membuat kunci enkripsi baru: {e}"));
        }
        tracing::info!("data pairing dihapus; wizard dimulai ulang");
        self.emit(
            "status",
            json!({ "phase": "idle", "message": "Data pairing dihapus. Pasangkan ulang iPhone lewat USB." }),
        );
        // `init_state` carries wizardDone=false/hasPairing=false; the UI opens
        // the wizard at step 1 and starts a fresh USB scan from that event.
        self.emit_init();
    }

    // ---- internal task results -------------------------------------------

    async fn handle_internal(&mut self, event: Internal) {
        match event {
            Internal::ConnectDone {
                epoch,
                transport,
                result,
            } => {
                if epoch != self.connect_epoch || !matches!(self.state, State::Connecting { .. }) {
                    return;
                }
                self.connect_cli_cancel = None;
                self.connect_cli_running = Arc::new(AtomicBool::new(false));
                match result {
                    Ok(session) => {
                        self.reconnect_at = None;
                        match self.start_active(session, transport).await {
                            Ok(()) => {}
                            Err(e) => {
                                tracing::warn!("sesi aktif gagal dimulai lewat {}: {e}", transport.label());
                                self.invalidate_cable_probe();
                                self.close_cable_modal();
                                self.drain_stale_events();
                                self.state = State::Idle;
                                self.emit("connection_error", json!({ "message": e }));
                                self.emit("media_state", json!({ "running": false, "reason": "error", "message": e }));
                                self.schedule_reconnect();
                            }
                        }
                    }
                    Err(e) => {
                        tracing::warn!("koneksi gagal: {}", e.message);
                        // Every failed attempt ends the same way: drop stale
                        // probe/prompt/events so nothing from the attempt can
                        // reopen a modal over the idle UI.
                        self.invalidate_cable_probe();
                        self.close_cable_modal();
                        self.drain_stale_events();
                        self.state = State::Idle;
                        self.emit("connection_error", json!({ "message": e.message }));
                        match e.kind {
                            ConnectFailure::Transient => self.schedule_reconnect(),
                            ConnectFailure::PairingRejected => {
                                // The device does not accept the stored pairing
                                // records; backoff retries would loop forever.
                                self.reconnect_at = None;
                                self.backoff_attempt = 0;
                                self.emit(
                                    "status",
                                    json!({ "phase": "idle", "message": "Pairing ditolak iPhone. Pasangkan ulang lewat USB (colokkan kabel lalu pilih Pairing ulang)." }),
                                );
                                self.emit(
                                    "media_state",
                                    json!({ "running": false, "reason": "disconnected" }),
                                );
                            }
                            ConnectFailure::NotReady => {
                                // Developer Mode / DDI / iOS state cannot change by
                                // retrying on a timer; wait for the user.
                                self.reconnect_at = None;
                                self.backoff_attempt = 0;
                                self.emit(
                                    "status",
                                    json!({ "phase": "idle", "message": "iPhone belum siap untuk remote. Aktifkan Developer Mode di iPhone lalu tekan Hubungkan." }),
                                );
                                self.emit(
                                    "media_state",
                                    json!({ "running": false, "reason": "disconnected" }),
                                );
                            }
                        }
                    }
                }
            }
            Internal::PairProgress {
                epoch,
                wizard_id,
                stage,
                message,
            } => {
                if epoch != self.pair_epoch
                    || self.pair_cancel.load(Ordering::Relaxed)
                    || !self.pair_running
                    || wizard_id != self.wizard_id
                {
                    return;
                }
                self.emit_wizard(
                    "pair_progress",
                    json!({ "stage": stage, "message": message }),
                );
            }
            Internal::WizardPrepareProgress {
                epoch,
                wizard_id,
                message,
            } => {
                if epoch != self.prepare_epoch
                    || self.prepare_cancel.load(Ordering::Relaxed)
                    || !self.prepare_running
                    || wizard_id != self.wizard_id
                {
                    return;
                }
                self.emit_wizard(
                    "wizard_prepare_progress",
                    json!({ "message": message }),
                );
            }
            Internal::PairDone { epoch, result } => {
                if epoch != self.pair_epoch || !self.pair_running {
                    // Result from a pairing discarded by a re-pair wipe, a
                    // wizard close, or a superseded attempt; never touch
                    // data/ or the current wizard state.
                    return;
                }
                self.pair_running = false;
                self.pair_task = None;
                if self.pair_cancel.load(Ordering::Relaxed) {
                    // The user cancelled while the pairing completed. Drop the
                    // result instead of saving records for a closed wizard.
                    self.emit_wizard("pair_error", json!({ "message": "Pemasangan dibatalkan." }));
                    return;
                }
                match result {
                    Ok(info) => {
                        // Only run the readiness gate after a durable save;
                        // a failed save keeps the wizard on the pairing step
                        // with the reported error instead of checking a ghost.
                        if self.record_pair_done(&info) {
                            self.start_wizard_prepare();
                        }
                    }
                    Err(e) => {
                        self.emit_wizard("pair_error", json!({ "message": e }));
                    }
                }
            }
            Internal::WizardPrepareDone { epoch, result } => {
                if epoch != self.prepare_epoch
                    || self.prepare_cancel.load(Ordering::Relaxed)
                    || !self.prepare_running
                {
                    return;
                }
                self.prepare_running = false;
                self.prepare_task = None;
                match result {
                    Ok(()) => {
                        self.wizard_ready = true;
                        self.emit_wizard("wizard_ready", json!({}));
                    }
                    Err(e) => {
                        self.wizard_ready = false;
                        self.emit_wizard("wizard_prepare_error", json!({ "message": e.message }));
                    }
                }
            }
            Internal::ConnectStatus {
                epoch,
                phase,
                message,
            } => {
                if epoch != self.connect_epoch || !matches!(self.state, State::Connecting { .. }) {
                    return;
                }
                self.emit("status", json!({ "phase": phase, "message": message }));
            }
            Internal::UsbList { epoch, result } => {
                if epoch != self.usb_scan_epoch {
                    return;
                }
                match result {
                    Ok(devices) => self.emit_wizard("usb_list", json!({ "devices": devices })),
                    Err(e) => self.emit_wizard("usb_error", json!({ "message": e })),
                }
            }
            Internal::TailscaleList { epoch, result } => {
                if epoch != self.ts_scan_epoch {
                    return;
                }
                self.ts_scan_task = None;
                self.ts_scan_cancel = None;
                match result {
                    Ok(devices) => self.emit_wizard("tailscale_list", json!({ "devices": devices })),
                    Err(e) => self.emit_wizard("tailscale_error", json!({ "message": e })),
                }
            }
            Internal::HidNotice {
                generation,
                kind,
                message,
            } => {
                if generation != self.session_generation
                    || !matches!(&self.state, State::Active(a) if a.generation == generation)
                {
                    return;
                }
                self.notice(kind, message);
            }
            Internal::AudioReady {
                generation,
                audio_epoch,
            } => {
                let current = match &self.state {
                    State::Active(active) => audio_ready_is_current(
                        generation,
                        audio_epoch,
                        active.generation,
                        active.audio_epoch,
                    ) && self.session_generation == generation,
                    _ => false,
                };
                if !current {
                    return;
                }
                if let State::Active(active) = &self.state {
                    if let Some(media) = &active.media {
                        media.enable_audio();
                    }
                }
            }
            Internal::Upload {
                generation,
                upload_id,
                message,
            } => {
                let active_generation = match &self.state {
                    State::Active(active) => Some(active.generation),
                    _ => None,
                };
                if !upload_event_is_current(active_generation, self.session_generation, generation) {
                    return;
                }
                let out = {
                    let State::Active(active) = &mut self.state else {
                        return;
                    };
                    // Only the batch that currently owns the card may update
                    // it; a cancelled/old task winding down is dropped.
                    apply_upload_message(&mut active.active_upload, upload_id, message)
                };
                match out {
                    UploadOut::Event {
                        phase,
                        done,
                        total,
                        name,
                        error,
                    } => self.emit(
                        "upload",
                        upload_payload(phase, done, total, &name, error.as_deref()),
                    ),
                    UploadOut::Notice(kind, message) => self.notice(kind, message),
                    UploadOut::None => {}
                }
            }
            Internal::CableProbe {
                id,
                epoch,
                generation,
                udid,
                present,
            } => {
                if id == self.cable_probe_id {
                    self.cable_probe_running = false;
                }
                self.apply_cable_probe(epoch, generation, &udid, present)
                    .await;
            }
        }
    }
}

// Upload event fields mirror the wire/UI payload one-to-one; splitting them
// into a struct only to satisfy the argument-count lint adds noise.
#[allow(clippy::too_many_arguments)]
fn send_upload_event(
    internal: &UnboundedSender<Internal>,
    generation: u64,
    upload_id: u64,
    phase: &'static str,
    done: u64,
    total: u64,
    name: String,
    error: Option<String>,
) {
    let _ = internal.send(Internal::Upload {
        generation,
        upload_id,
        message: UploadMessage::Event {
            phase,
            done,
            total,
            name,
            error,
        },
    });
}

fn send_upload_notice(
    internal: &UnboundedSender<Internal>,
    generation: u64,
    upload_id: u64,
    kind: &'static str,
    message: String,
) {
    let _ = internal.send(Internal::Upload {
        generation,
        upload_id,
        message: UploadMessage::Notice { kind, message },
    });
}

/// Signals the engine that the batch exited so its id can be cleared even on
/// early returns that never emit a terminal progress event.
struct UploadFinished {
    internal: UnboundedSender<Internal>,
    generation: u64,
    upload_id: u64,
}

impl Drop for UploadFinished {
    fn drop(&mut self) {
        let _ = self.internal.send(Internal::Upload {
            generation: self.generation,
            upload_id: self.upload_id,
            message: UploadMessage::Finished,
        });
    }
}

fn upload_payload(
    phase: &str,
    done: u64,
    total: u64,
    name: &str,
    error: Option<&str>,
) -> Value {
    let pct = if total > 0 {
        ((done as f64 / total as f64) * 100.0).round().clamp(0.0, 100.0) as u64
    } else if phase == "done" {
        100
    } else {
        0
    };
    let mut payload = json!({
        "phase": phase,
        "done": done,
        "total": total,
        "pct": pct,
        "name": name,
    });
    if let Some(error) = error {
        payload["error"] = json!(error);
    }
    payload
}

/// Finishing the wizard from the settings shortcuts only edits Tailscale /
/// PIN / password while a live session is already running; that session must
/// survive. Fresh onboarding or a newly paired device needs a fresh connect.
/// Validates the single unlock credential field. Empty means "no password".
/// A numeric-only value must be a 4–8 digit PIN; anything else is treated as
/// a full password (spaces preserved, control characters rejected).
fn validate_unlock_secret(secret: &str) -> Result<String, String> {
    if secret.chars().any(char::is_control) {
        return Err("PIN/password tidak boleh memuat karakter kontrol.".into());
    }
    if !secret.is_ascii() {
        return Err(
            "PIN/password hanya boleh memuat karakter ASCII (huruf, angka, simbol standar).".into(),
        );
    }
    let trimmed = secret.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.chars().all(|c| c.is_ascii_digit())
        && !(4..=8).contains(&trimmed.chars().count())
    {
        return Err("PIN angka harus 4-8 digit. Isi password lengkap untuk kunci lain.".into());
    }
    Ok(trimmed.to_string())
}

fn finish_keeps_active(was_done: bool, freshly_paired: bool, active: bool) -> bool {
    was_done && !freshly_paired && active
}

/// Transport order for a fresh connection attempt. A paired iPhone on the
/// cable gets USB only; otherwise local Wi-Fi is tried before the Tailscale
/// peer. USB failures are reported instead of being masked by a Wi-Fi
/// fallback, so the UI never claims Wi-Fi while the cable is attached.
fn connect_plan(usb_attached: bool, tailscale_configured: bool) -> Vec<Transport> {
    if usb_attached {
        return vec![Transport::Usb];
    }
    let mut plan = vec![Transport::Wifi];
    if tailscale_configured {
        plan.push(Transport::Tailscale);
    }
    plan
}

/// Transport plan for an explicit connect mode. `NetworkOnly` never includes
/// USB even if a stale presence result says the cable is attached, so the
/// unplug fallback cannot bounce straight back onto the dead USB tunnel.
fn connect_plan_for_mode(
    mode: ConnectMode,
    usb_attached: bool,
    tailscale_configured: bool,
) -> Vec<Transport> {
    match mode {
        ConnectMode::UsbOnly => vec![Transport::Usb],
        ConnectMode::NetworkOnly => connect_plan(false, tailscale_configured),
        ConnectMode::Auto => connect_plan(usb_attached, tailscale_configured),
    }
}

/// Combines every failed transport attempt into the single error surfaced by
/// the connection supervisor. A pairing rejection anywhere is terminal, and
/// the message keeps each transport's reason in attempt order.
fn aggregate_connect_failures(
    failures: Vec<(Transport, ConnectError)>,
    tailscale_configured: bool,
) -> (Transport, ConnectError) {
    let rejected = failures
        .iter()
        .any(|(_, error)| error.kind == ConnectFailure::PairingRejected);
    let message = failures
        .iter()
        .map(|(transport, error)| format!("{}: {}", transport.label(), error.message))
        .collect::<Vec<_>>()
        .join(" | ");
    let message = if tailscale_configured {
        message
    } else if message.is_empty() {
        "Tailscale belum dipilih di wizard, fallback tidak tersedia.".to_string()
    } else {
        format!("{message} | Tailscale belum dipilih di wizard, fallback tidak tersedia.")
    };
    let transport = failures
        .last()
        .map(|(transport, _)| *transport)
        .unwrap_or(Transport::Wifi);
    let kind = if rejected {
        ConnectFailure::PairingRejected
    } else {
        ConnectFailure::Transient
    };
    (
        transport,
        ConnectError {
            kind,
            message,
        },
    )
}

fn not_ready_message(missing: &[&str], reason: &str) -> String {
    format!(
        "iPhone terhubung, tetapi layanan remote belum aktif: {reason}\n\nDi iPhone: Settings > Privacy & Security > Developer Mode, nyalakan, restart iPhone, buka kunci layar, lalu tekan Hubungkan.\n\nLayanan yang belum tersedia: {}",
        missing.join(", ")
    )
}

/// Sends a connect progress line through the engine loop. The task-side
/// cancel flag only avoids queueing work for an abandoned attempt; the engine
/// checks the epoch and `State::Connecting` before emitting so a line that
/// raced with disconnect/teardown can never repaint the status bar.
fn send_connect_status(
    internal: &UnboundedSender<Internal>,
    epoch: u64,
    phase: &'static str,
    message: String,
) {
    let _ = internal.send(Internal::ConnectStatus {
        epoch,
        phase,
        message,
    });
}

/// Progress sink for connection attempts: the status bar behind the wizard.
/// Routed through `Internal::ConnectStatus` so a detached DDI helper cannot
/// paint progress over the next connection or a disconnected UI.
fn status_progress_cancellable(
    internal: UnboundedSender<Internal>,
    epoch: u64,
    cancel: Arc<AtomicBool>,
) -> Progress {
    Arc::new(move |message: &str| {
        if cancel.load(Ordering::Relaxed) {
            return;
        }
        send_connect_status(&internal, epoch, "connecting", message.to_string());
    })
}

/// Wizard readiness gate, run over USB after pairing and whenever the user
/// presses "Periksa & siapkan iPhone": Developer Mode must be on, the DDI must
/// install from the embedded assets, and a fresh tunnel must advertise every
/// CoreDevice service.
#[allow(clippy::too_many_arguments)]
async fn prepare_wizard_device(
    udid: &str,
    host_id: &str,
    sending_host: &str,
    rp: &[u8],
    pair_record: &[u8],
    ddi_root: &Path,
    config: &Arc<ConfigStore>,
    progress: &Progress,
    cancel: &Arc<AtomicBool>,
) -> Result<(), ConnectError> {
    if cancel.load(Ordering::Relaxed) {
        return Err(ConnectError::transient("Pemeriksaan dibatalkan."));
    }
    progress("Memeriksa status Developer Mode di iPhone...");
    let state = usb::device_state(udid, pair_record)
        .await
        .map_err(ConnectError::transient)?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ConnectError::transient("Pemeriksaan dibatalkan."));
    }
    let major = state
        .product_version
        .as_deref()
        .and_then(|v| v.split('.').next())
        .and_then(|m| m.parse::<u32>().ok());
    if major.is_some_and(|m| m < 27) {
        return Err(ConnectError::not_ready(format!(
            "iOS {} belum didukung. Stream layar dan input membutuhkan iOS 27 atau lebih baru.",
            state.product_version.as_deref().unwrap_or("?")
        )));
    }
    match state.developer_mode {
        Some(true) => {}
        Some(false) => {
            return Err(ConnectError::not_ready(
                "Developer Mode masih nonaktif di iPhone. Di iPhone: Settings > Privacy & Security > Developer Mode, nyalakan, tekan Restart, lalu setelah iPhone menyala buka kunci layar dan tekan Turn On."
                    .to_string(),
            ))
        }
        None => {
            return Err(ConnectError::not_ready(
                "Status Developer Mode tidak terbaca. Buka kunci layar iPhone lalu tekan \"Periksa & siapkan iPhone\"."
                    .to_string(),
            ))
        }
    }
    progress("Menyambung ke iPhone lewat kabel USB...");
    let session = usb::connect(udid).await.map_err(|e| {
        ConnectError::transient(format!(
            "Koneksi USB ke iPhone gagal: {e}. Pastikan layar terbuka dan kabel terpasang, lalu periksa lagi."
        ))
    })?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ConnectError::transient("Pemeriksaan dibatalkan."));
    }
    let ctx = ReconnectCtx {
        udid: udid.to_string(),
        host_id: host_id.to_string(),
        sending_host: sending_host.to_string(),
        rp: rp.to_vec(),
        pair_record: pair_record.to_vec(),
        tailscale_ip: None,
        config: config.clone(),
    };
    prepare_session(session, Transport::Usb, &ctx, ddi_root, progress, cancel).await?;
    if cancel.load(Ordering::Relaxed) {
        return Err(ConnectError::transient("Pemeriksaan dibatalkan."));
    }
    progress("Semua layanan remote siap.");
    Ok(())
}

/// Makes sure the tunnel advertises the CoreDevice services. If the Developer
/// Disk Image is missing or installed but unmounted, it is installed through
/// `cryptexd` and the tunnel is reopened, because `remotepairingd` only
/// advertises those services on a fresh RSD handshake after the DDI is mounted.
async fn prepare_session(
    session: Session,
    transport: Transport,
    ctx: &ReconnectCtx,
    ddi_root: &Path,
    progress: &Progress,
    cancel: &Arc<AtomicBool>,
) -> Result<Session, ConnectError> {
    let check_cancel = || -> Result<(), ConnectError> {
        if cancel.load(Ordering::Relaxed) {
            return Err(ConnectError::transient("Koneksi dibatalkan."));
        }
        Ok(())
    };
    check_cancel()?;
    let missing = session.missing_core_services();
    if missing.is_empty() {
        return Ok(session);
    }
    tracing::warn!("layanan CoreDevice tidak diiklankan: {}", missing.join(", "));
    if !ddi::available(&session) {
        return Err(ConnectError::not_ready(not_ready_message(
            &missing,
            "Developer Mode belum aktif atau iOS di bawah 27.",
        )));
    }
    progress("Menyiapkan Developer Disk Image di iPhone...");
    ensure_ddi(
        session.clone(),
        ddi_root.to_path_buf(),
        false,
        progress.clone(),
        cancel.clone(),
    )
    .await
    .map_err(|e| {
        if cancel.load(Ordering::Relaxed) {
            ConnectError::transient("Koneksi dibatalkan.")
        } else {
            ConnectError::not_ready(not_ready_message(
                &missing,
                &format!("Developer Disk Image gagal dipasang: {e}"),
            ))
        }
    })?;
    check_cancel()?;
    drop(session);
    progress("Menyambung ulang setelah Developer Disk Image terpasang...");
    let session = ctx.reconnect(transport).await?;
    check_cancel()?;
    let missing = session.missing_core_services();
    if missing.is_empty() {
        return Ok(session);
    }
    tracing::warn!(
        "layanan CoreDevice tetap belum diiklankan setelah DDI dipasang: {}",
        missing.join(", ")
    );
    if !ddi::available(&session) {
        return Err(ConnectError::not_ready(not_ready_message(
            &missing,
            "cryptexd tidak diiklankan setelah pemasangan ulang.",
        )));
    }
    // Installed but not mounted (e.g. after an image-mounter unmount): replace
    // it once before giving up. Reference: cryptexd auto_install_ddi.
    progress("Memasang ulang Developer Disk Image yang tidak termuat...");
    ensure_ddi(
        session.clone(),
        ddi_root.to_path_buf(),
        true,
        progress.clone(),
        cancel.clone(),
    )
    .await
    .map_err(|e| {
        if cancel.load(Ordering::Relaxed) {
            ConnectError::transient("Koneksi dibatalkan.")
        } else {
            ConnectError::not_ready(not_ready_message(
                &missing,
                &format!("Developer Disk Image gagal dipasang ulang: {e}"),
            ))
        }
    })?;
    check_cancel()?;
    drop(session);
    progress("Menyambung ulang setelah pemasangan ulang Developer Disk Image...");
    let session = ctx.reconnect(transport).await?;
    check_cancel()?;
    let missing = session.missing_core_services();
    if missing.is_empty() {
        return Ok(session);
    }
    Err(ConnectError::not_ready(not_ready_message(
        &missing,
        "layanan CoreDevice tetap tidak muncul setelah Developer Disk Image dipasang ulang. Coba restart iPhone.",
    )))
}

/// Runs `ddi::ensure` on its own current-thread runtime. `idevice 0.1.69`'s
/// cryptexd futures are not provably `Send` (an RPITIT `connect_rsd` over a
/// boxed stream), so they cannot be awaited directly from a `tokio::spawn`ed
/// task on the shared runtime.
async fn ensure_ddi(
    session: Session,
    ddi_root: PathBuf,
    replace: bool,
    progress: Progress,
    cancel: Arc<AtomicBool>,
) -> Result<(), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("Pemasangan DDI dibatalkan.".to_string());
    }
    let helper_cancel = cancel.clone();
    let result = tokio::task::spawn_blocking(move || {
        if helper_cancel.load(Ordering::Relaxed) {
            return Err("Pemasangan DDI dibatalkan.".to_string());
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|e| format!("runtime DDI gagal dibuat: {e}"))?;
        let inner = runtime.block_on(ddi::ensure(
            &session,
            &ddi_root,
            replace,
            progress.as_ref(),
            &helper_cancel,
        ));
        if helper_cancel.load(Ordering::Relaxed) {
            return Err("Pemasangan DDI dibatalkan.".to_string());
        }
        inner
    })
    .await
    .map_err(|e| format!("tugas pemasangan DDI gagal: {e}"))?;
    if cancel.load(Ordering::Relaxed) {
        return Err("Pemasangan DDI dibatalkan.".to_string());
    }
    result
}

/// Stops a session in a fixed order: signal transfer/wake cancellation, clear
/// the temporary keep-awake window, press Lock, then stop media. The lock is
/// best effort because the phone may already be unreachable; the timeouts
/// keep user-visible disconnect and app close bounded.
async fn teardown(active: Active) {
    let Active {
        clipboard,
        hid,
        media,
        awake,
        active_upload,
        wake_task,
        ..
    } = active;
    if let Some(upload) = active_upload {
        upload.cancel.store(true, Ordering::Relaxed);
    }
    if let Some(task) = wake_task {
        task.abort();
    }
    clear_awake(&awake);
    if let Some(clip) = clipboard {
        clip.stop().await;
    }
    stop_hid(hid, &awake).await;
    if let Some(media) = media {
        media.stop().await;
    }
}

/// Only events from the live session generation may reach the UI. The
/// clipboard task is stopped on teardown, but an event already buffered in the
/// channel must never leak into the next session.
fn clipboard_event_is_current(
    active_generation: Option<u64>,
    session_generation: u64,
    generation: u64,
) -> bool {
    active_generation == Some(generation) && session_generation == generation
}

/// Stored unlock secret for startup automation, or an empty string when the
/// device has no PIN/password configured so wake/click and level floors still
/// run.
fn startup_secret(vault: &Vault) -> String {
    vault_secrets_logged(vault, "startup automation")
        .unlock_secret()
        .map(str::to_string)
        .unwrap_or_default()
}

/// Loads the vault for non-destructive display/automation paths. Errors are
/// logged instead of silently pretending the vault is empty; repair flows use
/// `load_for_repair` so a new pairing can still be written.
fn vault_secrets_logged(vault: &Vault, context: &str) -> Secrets {
    match vault.load() {
        Ok(secrets) => secrets,
        Err(e) => {
            tracing::warn!("gagal membaca data/secrets.enc saat {context}: {e}");
            Secrets::default()
        }
    }
}

fn clear_awake(awake: &Arc<Mutex<SyncAwake>>) {
    if let Ok(mut guard) = awake.lock() {
        guard.clear();
    }
}

async fn stop_hid(hid: Option<HidHandle>, awake: &Arc<Mutex<SyncAwake>>) {
    clear_awake(awake);
    let Some(HidHandle {
        tx,
        lock_tx,
        cancel,
        mut task,
    }) = hid
    else {
        return;
    };
    // Ask the worker to finish its current job at the next safe boundary and
    // put the Lock request on the priority channel so it cannot sit behind
    // queued input or a long startup/text job.
    let _ = cancel.send(true);
    let (ack_tx, ack_rx) = oneshot::channel();
    if lock_tx.send(ack_tx).is_ok() {
        match tokio::time::timeout(HID_STOP_TIMEOUT, ack_rx).await {
            Ok(Ok(true)) => tracing::debug!("iPhone dikunci sebelum sesi berhenti"),
            _ => tracing::debug!("lock saat stop tidak terkirim (sesi mungkin sudah putus)"),
        }
    }
    drop(tx);
    drop(lock_tx);
    if tokio::time::timeout(HID_STOP_JOIN_TIMEOUT, &mut task)
        .await
        .is_err()
    {
        task.abort();
    }
}

async fn press_lock(session: &Session, hid: Option<Hid>) -> (Option<Hid>, bool) {
    let mut hid = hid;
    if hid.is_none() {
        match tokio::time::timeout(HID_STOP_TIMEOUT, Hid::connect(session)).await {
            Ok(Ok(h)) => hid = Some(h),
            _ => return (None, false),
        }
    }
    let Some(h) = hid.as_mut() else {
        return (None, false);
    };
    match tokio::time::timeout(HID_STOP_TIMEOUT, h.press_button("lock")).await {
        Ok(Ok(())) => (hid, true),
        _ => (None, false),
    }
}

/// Tries the existing Indigo stream first, then one fresh connection. A failed
/// press drops the stream so the caller does not keep a stale client around.
async fn lock_before_stop(session: &Session, hid: &mut Option<Hid>) -> bool {
    let (next, ok) = press_lock(session, hid.take()).await;
    *hid = next;
    if ok {
        return true;
    }
    let (retry, ok) = press_lock(session, None).await;
    *hid = if ok { retry } else { None };
    ok
}

async fn fulfill_lock(
    session: &Session,
    hid: &mut Option<Hid>,
    awake: &Arc<Mutex<SyncAwake>>,
    ack: oneshot::Sender<bool>,
) {
    clear_awake(awake);
    let ok = lock_before_stop(session, hid).await;
    let _ = ack.send(ok);
}

enum HidConnectOutcome {
    Connected(Box<Hid>),
    LockHandled,
    Failed(String),
}

/// Connects Indigo unless a priority Lock request arrives first. Dropping a
/// pending connect future is safe because it has not sent any HID report yet.
async fn connect_or_serve_lock(
    session: &Session,
    lock_rx: &mut UnboundedReceiver<oneshot::Sender<bool>>,
    hid: &mut Option<Hid>,
    awake: &Arc<Mutex<SyncAwake>>,
) -> HidConnectOutcome {
    tokio::select! {
        biased;
        ack = lock_rx.recv() => {
            if let Some(ack) = ack {
                fulfill_lock(session, hid, awake, ack).await;
            }
            HidConnectOutcome::LockHandled
        }
        res = Hid::connect(session) => match res {
            Ok(h) => HidConnectOutcome::Connected(Box::new(h)),
            Err(e) => HidConnectOutcome::Failed(e),
        },
    }
}

/// Executes one HID job. Returns whether the Indigo connection stays usable.
/// Cancellation is honored between complete HID reports; when it fires the
/// result is discarded so teardown can serve the priority Lock and nothing
/// stale (such as AudioReady) reaches the engine.
async fn execute_hid_job(
    hid: &mut Hid,
    job: HidJob,
    cancel: &mut watch::Receiver<bool>,
    internal: &UnboundedSender<Internal>,
    generation: u64,
) -> bool {
    let audio_epoch = hid_audio_epoch(&job);
    let result: Result<Option<String>, String> = match job {
        HidJob::Pointer { action, x, y } => hid.pointer(&action, x, y).await.map(|_| None),
        HidJob::Text(text) => match hid.type_text(&text, cancel).await {
            Ok(report) => {
                if report.skipped > 0 {
                    Ok(Some(format!(
                        "{} karakter diketik, {} karakter non-ASCII dilewati (keyboard US).",
                        report.typed, report.skipped
                    )))
                } else {
                    Ok(None)
                }
            }
            Err(e) => Err(e),
        },
        HidJob::KeyName(name) => hid.press_named_key(&name).await.map(|_| None),
        HidJob::KeyCombo { modifiers, name } => {
            hid.press_combo(&modifiers, &name).await.map(|_| None)
        }
        HidJob::Button(name) => hid.press_button(&name).await.map(|_| None),
        HidJob::Unlock { secret } => hid.unlock(&secret, cancel).await.map(|_| None),
        HidJob::ResumeUnlock { secret, .. } => hid.unlock(&secret, cancel).await.map(|_| None),
        HidJob::Startup { secret, .. } => hid.startup_setup(&secret, cancel).await.map(|_| None),
    };
    if *cancel.borrow() {
        return true;
    }
    match result {
        Ok(message) => {
            if let Some(audio_epoch) = audio_epoch {
                let _ = internal.send(Internal::AudioReady {
                    generation,
                    audio_epoch,
                });
            }
            if let Some(message) = message {
                let _ = internal.send(Internal::HidNotice {
                    generation,
                    kind: "success",
                    message,
                });
            }
            true
        }
        Err(e) => {
            // Drop the Indigo connection so the next job reconnects; the
            // device auth-gates HID on the live media stream.
            let _ = internal.send(Internal::HidNotice {
                generation,
                kind: "error",
                message: e,
            });
            false
        }
    }
}

enum HidWorkerTurn {
    Job(HidJob),
    Pulse,
}

async fn hid_worker(
    session: Session,
    mut rx: UnboundedReceiver<HidJob>,
    mut lock_rx: UnboundedReceiver<oneshot::Sender<bool>>,
    mut cancel: watch::Receiver<bool>,
    internal: UnboundedSender<Internal>,
    awake: Arc<Mutex<SyncAwake>>,
    generation: u64,
) {
    let mut hid: Option<Hid> = None;
    let mut retry_at: Option<Instant> = None;
    let mut pending_auto: Option<HidJob> = None;
    let mut auto_retry_at: Option<Instant> = None;
    let mut auto_failures: u32 = 0;
    let mut last_pulse: Option<Instant> = None;
    let mut pulse_tick = tokio::time::interval(Duration::from_secs(1));
    pulse_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    pulse_tick.tick().await;
    'worker: loop {
        if *cancel.borrow() {
            // Stop requested: ignore queued input and serve the priority Lock
            // from stop_hid without running any more jobs.
            if let Some(ack) = lock_rx.recv().await {
                fulfill_lock(&session, &mut hid, &awake, ack).await;
            }
            break;
        }
        if hid.is_some() {
            if let Some(job) = pending_auto.take() {
                if *cancel.borrow() {
                    continue 'worker;
                }
                auto_retry_at = None;
                auto_failures = 0;
                let keep = match hid.as_mut() {
                    Some(h) => {
                        execute_hid_job(h, job, &mut cancel, &internal, generation).await
                    }
                    None => true,
                };
                if !keep {
                    hid = None;
                }
                continue 'worker;
            }
        }
        if hid.is_none()
            && pending_auto.is_some()
            && auto_retry_at.is_some_and(|at| Instant::now() >= at)
        {
            match connect_or_serve_lock(&session, &mut lock_rx, &mut hid, &awake).await {
                HidConnectOutcome::Connected(h) => {
                    hid = Some(*h);
                    retry_at = None;
                    auto_retry_at = None;
                    auto_failures = 0;
                    continue 'worker;
                }
                HidConnectOutcome::LockHandled => {
                    retry_at = None;
                    continue 'worker;
                }
                HidConnectOutcome::Failed(e) => {
                    auto_failures = auto_failures.saturating_add(1);
                    auto_retry_at = Some(Instant::now() + HID_RECONNECT_BACKOFF);
                    tracing::debug!(
                        "HID automation belum tersambung (percobaan {auto_failures}): {e}"
                    );
                    if auto_failures == HID_AUTOMATION_NOTICE_AFTER {
                        let _ = internal.send(Internal::HidNotice {
                            generation,
                            kind: "warning",
                            message: "HID iPhone belum siap; otomasi startup/resume dicoba ulang otomatis."
                                .into(),
                        });
                    }
                    continue 'worker;
                }
            }
        }
        let auto_wait = auto_retry_at
            .map(|at| at.saturating_duration_since(Instant::now()))
            .unwrap_or(Duration::from_secs(3600));
        let turn = tokio::select! {
            biased;
            ack = lock_rx.recv() => {
                match ack {
                    Some(ack) => fulfill_lock(&session, &mut hid, &awake, ack).await,
                    None => break 'worker,
                }
                retry_at = None;
                if *cancel.borrow() {
                    break 'worker;
                }
                continue 'worker;
            }
            _ = tokio::time::sleep(auto_wait),
                if hid.is_none() && pending_auto.is_some() && auto_retry_at.is_some() =>
            {
                continue 'worker;
            }
            job = rx.recv() => match job {
                Some(job) => HidWorkerTurn::Job(job),
                None => break 'worker,
            },
            _ = pulse_tick.tick() => HidWorkerTurn::Pulse,
        };
        let job = match turn {
            HidWorkerTurn::Job(job) => job,
            HidWorkerTurn::Pulse => {
                let now = Instant::now();
                if !awake_active(&awake, now) {
                    last_pulse = None;
                    continue 'worker;
                }
                if last_pulse.is_some_and(|at| now.duration_since(at) < KEEP_AWAKE_PULSE) {
                    continue 'worker;
                }
                if hid.is_none() {
                    if retry_at.is_some_and(|at| now < at) {
                        continue 'worker;
                    }
                    // Keep-awake is best effort: if the Indigo gate is closed
                    // (stream paused, device locked) retry quietly without
                    // spamming the UI like an explicit user input would. The
                    // connect stays interruptible by a priority Lock request.
                    match connect_or_serve_lock(&session, &mut lock_rx, &mut hid, &awake).await {
                        HidConnectOutcome::Connected(h) => {
                            hid = Some(*h);
                            retry_at = None;
                        }
                        HidConnectOutcome::LockHandled => {
                            retry_at = None;
                            if *cancel.borrow() {
                                break 'worker;
                            }
                            continue 'worker;
                        }
                        HidConnectOutcome::Failed(_) => {
                            retry_at = Some(now + HID_KEEP_AWAKE_RETRY);
                            continue 'worker;
                        }
                    }
                }
                if *cancel.borrow() {
                    continue 'worker;
                }
                if let Some(h) = hid.as_mut() {
                    // A hung keep-awake pulse must never block input or the
                    // stop-time Lock indefinitely; drop the stale connection
                    // and retry after the cooldown.
                    match tokio::time::timeout(KEEP_AWAKE_PULSE_TIMEOUT, h.keep_awake_pulse())
                        .await
                    {
                        Ok(Ok(())) => {
                            tracing::debug!("keep-awake pulse sent during clipboard sync");
                            last_pulse = Some(Instant::now());
                        }
                        Ok(Err(_)) | Err(_) => {
                            hid = None;
                            retry_at = Some(Instant::now() + HID_KEEP_AWAKE_RETRY);
                            last_pulse = None;
                        }
                    }
                }
                continue 'worker;
            }
        };
        if *cancel.borrow() {
            continue 'worker;
        }
        let automation = hid_audio_epoch(&job).is_some();
        if hid.is_none() {
            if automation {
                match connect_or_serve_lock(&session, &mut lock_rx, &mut hid, &awake).await {
                    HidConnectOutcome::Connected(h) => {
                        hid = Some(*h);
                        retry_at = None;
                        auto_failures = 0;
                        auto_retry_at = None;
                    }
                    HidConnectOutcome::LockHandled => {
                        retry_at = None;
                        if *cancel.borrow() {
                            break 'worker;
                        }
                        continue 'worker;
                    }
                    HidConnectOutcome::Failed(e) => {
                        pending_auto = Some(job);
                        auto_failures = 1;
                        auto_retry_at = Some(Instant::now() + HID_RECONNECT_BACKOFF);
                        tracing::debug!("HID automation gagal tersambung, dijadwalkan ulang: {e}");
                        continue 'worker;
                    }
                }
            } else {
                // While the Indigo stream is down, drop queued input for one
                // cooldown window instead of hammering connect and spamming the UI.
                if retry_at.is_some_and(|at| Instant::now() < at) {
                    continue 'worker;
                }
                match connect_or_serve_lock(&session, &mut lock_rx, &mut hid, &awake).await {
                    HidConnectOutcome::Connected(h) => {
                        hid = Some(*h);
                        retry_at = None;
                    }
                    HidConnectOutcome::LockHandled => {
                        retry_at = None;
                        if *cancel.borrow() {
                            break 'worker;
                        }
                        continue 'worker;
                    }
                    HidConnectOutcome::Failed(e) => {
                        retry_at = Some(Instant::now() + HID_RECONNECT_BACKOFF);
                        let _ = internal.send(Internal::HidNotice {
                            generation,
                            kind: "error",
                            message: e,
                        });
                        continue 'worker;
                    }
                }
            }
        }
        let keep = match hid.as_mut() {
            Some(h) => execute_hid_job(h, job, &mut cancel, &internal, generation).await,
            None => true,
        };
        if !keep {
            hid = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_json_uses_cmd_tag_and_camel_fields() {
        let c: Command =
            serde_json::from_str(r#"{"cmd":"finish_wizard","tailscaleHost":"h","secret":"1234"}"#).unwrap();
        match c {
            Command::FinishWizard {
                tailscale_host,
                secret,
                tailscale_ip,
                tailscale_name,
            } => {
                assert_eq!(tailscale_host, "h");
                assert_eq!(secret, "1234");
                assert!(tailscale_ip.is_empty());
                assert!(tailscale_name.is_empty());
            }
            other => panic!("unexpected: {other:?}"),
        }
        let c: Command = serde_json::from_str(r#"{"cmd":"set_unlock_secret","secret":"hunter2"}"#).unwrap();
        assert!(matches!(c, Command::SetUnlockSecret { secret } if secret == "hunter2"));
        let c: Command = serde_json::from_str(r#"{"cmd":"repair"}"#).unwrap();
        assert!(matches!(c, Command::Repair));
        let c: Command = serde_json::from_str(r#"{"cmd":"wizard_open"}"#).unwrap();
        assert!(matches!(c, Command::WizardOpen { id: 0 }));
        let c: Command = serde_json::from_str(r#"{"cmd":"wizard_close"}"#).unwrap();
        assert!(matches!(c, Command::WizardClose));
        let c: Command = serde_json::from_str(r#"{"cmd":"remote_pointer","action":"down","x":0.5,"y":0.25}"#).unwrap();
        assert!(matches!(c, Command::RemotePointer { action, .. } if action == "down"));
        let c: Command = serde_json::from_str(r#"{"cmd":"remote_key","name":"backspace"}"#).unwrap();
        assert!(matches!(
            c,
            Command::RemoteKey {
                text: None,
                name: Some(n),
                modifiers,
            } if n == "backspace" && modifiers.is_empty()
        ));
        let c = serde_json::from_str::<Command>(
            r#"{"cmd":"remote_key","name":"a","modifiers":["cmd"]}"#,
        )
        .unwrap();
        assert!(matches!(
            c,
            Command::RemoteKey {
                name: Some(n),
                modifiers,
                ..
            } if n == "a" && modifiers == vec!["cmd".to_string()]
        ));
        let c: Command = serde_json::from_str(r#"{"cmd":"pair_usb"}"#).unwrap();
        assert!(matches!(c, Command::PairUsb { udid: None }));
        let c: Command =
            serde_json::from_str(r#"{"cmd":"set_idle_seconds","seconds":120}"#).unwrap();
        assert!(matches!(c, Command::SetIdleSeconds { seconds: 120 }));
    }

    #[test]
    fn audio_ready_matches_generation_and_epoch_only() {
        assert!(audio_ready_is_current(3, 1, 3, 1));
        assert!(!audio_ready_is_current(2, 1, 3, 1));
        assert!(!audio_ready_is_current(3, 1, 3, 2));
        assert!(!audio_ready_is_current(3, 0, 3, 0));
    }

    #[test]
    fn sync_awake_extends_only_while_a_transfer_runs_and_expires_on_its_own() {
        let t0 = Instant::now();
        let mut awake = SyncAwake::default();
        assert!(!awake.active(t0));
        awake.extend(t0);
        assert!(awake.active(t0 + Duration::from_secs(29)));
        assert!(!awake.active(t0 + KEEP_AWAKE_HOLD));
        // A progress event arriving later keeps the window sliding.
        awake.extend(t0 + Duration::from_secs(10));
        assert!(awake.active(t0 + Duration::from_secs(39)));
        // An abandoned transfer stops keeping the phone awake after the hold.
        assert!(!awake.active(t0 + Duration::from_secs(40)));
        awake.clear();
        assert!(!awake.active(t0));
    }

    #[tokio::test]
    async fn stop_hid_clears_keep_awake_even_without_a_worker() {
        let awake = Arc::new(Mutex::new(SyncAwake::default()));
        awake.lock().unwrap().extend(Instant::now());
        assert!(awake_active(&awake, Instant::now()));
        stop_hid(None, &awake).await;
        assert!(!awake_active(&awake, Instant::now()));
    }

    #[test]
    fn audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not() {
        assert_eq!(
            hid_audio_epoch(&HidJob::Startup {
                secret: "1234".into(),
                audio_epoch: 7,
            }),
            Some(7)
        );
        assert_eq!(
            hid_audio_epoch(&HidJob::ResumeUnlock {
                secret: String::new(),
                audio_epoch: 9,
            }),
            Some(9)
        );
        assert_eq!(hid_audio_epoch(&HidJob::Text("a".into())), None);
        assert_eq!(hid_audio_epoch(&HidJob::Button("lock".into())), None);
    }

    #[tokio::test]
    async fn stop_hid_cancels_then_serves_priority_lock_ahead_of_queued_input() {
        let awake = Arc::new(Mutex::new(SyncAwake::default()));
        awake.lock().unwrap().extend(Instant::now());
        let (tx, mut rx) = mpsc::unbounded_channel::<HidJob>();
        let (lock_tx, mut lock_rx) = mpsc::unbounded_channel::<oneshot::Sender<bool>>();
        let (cancel, mut cancel_rx) = watch::channel(false);
        // A queued input job must not delay the stop-time lock.
        tx.send(HidJob::Button("home".into())).unwrap();
        let (queued_tx, queued_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            // Simulate a worker cancelled between safe HID steps: it must
            // serve the priority lock without consuming queued input.
            while !*cancel_rx.borrow() {
                if cancel_rx.changed().await.is_err() {
                    break;
                }
            }
            if let Some(ack) = lock_rx.recv().await {
                let _ = ack.send(true);
            }
            // Stopping ignores queued input; the channel still holds the
            // never-processed Button job.
            let _ = queued_tx.send(rx.try_recv().is_ok());
        });
        let handle = HidHandle {
            tx,
            lock_tx,
            cancel,
            task,
        };
        tokio::time::timeout(Duration::from_secs(1), stop_hid(Some(handle), &awake))
            .await
            .expect("stop_hid must not wait for queued input");
        assert!(queued_rx.await.unwrap());
        assert!(!awake_active(&awake, Instant::now()));
    }

    #[test]
    fn connect_plan_prefers_usb_then_wifi_then_tailscale() {
        assert_eq!(connect_plan(true, true), vec![Transport::Usb]);
        assert_eq!(connect_plan(true, false), vec![Transport::Usb]);
        assert_eq!(
            connect_plan(false, true),
            vec![Transport::Wifi, Transport::Tailscale]
        );
        assert_eq!(connect_plan(false, false), vec![Transport::Wifi]);
    }

    #[test]
    fn connect_plan_for_mode_honors_usb_and_network_only() {
        assert_eq!(
            connect_plan_for_mode(ConnectMode::UsbOnly, false, false),
            vec![Transport::Usb]
        );
        assert_eq!(
            connect_plan_for_mode(ConnectMode::NetworkOnly, true, true),
            vec![Transport::Wifi, Transport::Tailscale]
        );
        assert_eq!(
            connect_plan_for_mode(ConnectMode::NetworkOnly, true, false),
            vec![Transport::Wifi]
        );
        assert_eq!(
            connect_plan_for_mode(ConnectMode::Auto, true, true),
            vec![Transport::Usb]
        );
        assert_eq!(
            connect_plan_for_mode(ConnectMode::Auto, false, true),
            vec![Transport::Wifi, Transport::Tailscale]
        );
    }

    #[test]
    fn connect_failure_aggregate_preserves_order_and_pairing_rejection() {
        let (transport, error) = aggregate_connect_failures(
            vec![
                (
                    Transport::Wifi,
                    ConnectError::transient("tidak ditemukan"),
                ),
                (
                    Transport::Tailscale,
                    ConnectError::pairing_rejected("ditolak"),
                ),
            ],
            true,
        );
        assert_eq!(transport, Transport::Tailscale);
        assert_eq!(error.kind, ConnectFailure::PairingRejected);
        assert_eq!(
            error.message,
            "Wi-Fi lokal: tidak ditemukan | Tailscale: ditolak"
        );
        let (transport, error) = aggregate_connect_failures(
            vec![(Transport::Usb, ConnectError::transient("kabel putus"))],
            false,
        );
        assert_eq!(transport, Transport::Usb);
        assert_eq!(error.kind, ConnectFailure::Transient);
        assert_eq!(
            error.message,
            "Kabel USB: kabel putus | Tailscale belum dipilih di wizard, fallback tidak tersedia."
        );
    }

    fn scratch(tag: &str) -> PathBuf {
        use std::fs;
        use std::time::{SystemTime, UNIX_EPOCH};
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("ifluent-app-{tag}-{stamp}"));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    type Events = Arc<Mutex<Vec<(String, Value)>>>;

    fn engine_with_recording(
        dir: &Path,
    ) -> (Engine, Events, Arc<ConfigStore>, Arc<Vault>) {
        let paths = crate::paths::AppPaths::from_exe_dir(dir.to_path_buf()).unwrap();
        let config = ConfigStore::open(paths.clone()).unwrap();
        let vault = Arc::new(Vault::open(paths).unwrap());
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let emit: Emit = Arc::new(move |name, payload| {
            sink.lock().unwrap().push((name.to_string(), payload));
        });
        let (engine, _cmd_tx, _cmd_rx) = Engine::new(
            config.clone(),
            vault.clone(),
            VideoBus::new(),
            emit,
            "test-host".to_string(),
            false,
        );
        (engine, events, config, vault)
    }

    fn paired_info() -> usb::PairedInfo {
        usb::PairedInfo {
            udid: "00008120-0018748A0CC3601E".into(),
            device_name: "Widew".into(),
            product_type: "iPhone15,5".into(),
            product_version: Some("27.2".into()),
            developer_mode: Some(true),
            pair_record: vec![1, 2, 3],
            rp_pairing: vec![4, 5, 6],
        }
    }

    #[test]
    fn finish_keeps_active_only_for_settings_shortcuts_on_a_live_session() {
        assert!(finish_keeps_active(true, false, true));
        assert!(!finish_keeps_active(false, false, true));
        assert!(!finish_keeps_active(true, true, true));
        assert!(!finish_keeps_active(true, false, false));
        assert!(!finish_keeps_active(true, true, false));
        assert!(!finish_keeps_active(false, true, false));
    }

    #[tokio::test]
    async fn pair_and_prepare_done_require_their_running_state() {
        let dir = scratch("done-running-guards");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        engine.wizard_id = 9;
        engine.wizard_active = true;
        engine.pair_epoch = 3;
        engine.prepare_epoch = 4;
        // Matching epoch but no live task: a late completion must not clear
        // another stage's state or touch the wizard.
        engine
            .handle_internal(Internal::PairDone {
                epoch: 3,
                result: Ok(paired_info()),
            })
            .await;
        assert!(config.get().udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        assert!(events.lock().unwrap().is_empty());

        engine
            .handle_internal(Internal::WizardPrepareDone {
                epoch: 4,
                result: Ok(()),
            })
            .await;
        assert!(!engine.wizard_ready);
        assert!(events.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn begin_connect_invalidates_an_inflight_cable_probe() {
        let dir = scratch("connect-probe");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_probe_running = true;
        engine.cable_probe_id = 5;
        let old_epoch = engine.cable_epoch;
        engine.begin_connect();
        assert!(!engine.cable_probe_running);
        assert_eq!(engine.cable_epoch, old_epoch.wrapping_add(1));
        assert!(matches!(engine.state, State::Connecting { .. }));
        // A probe spawned before the attempt cannot open the prompt over it.
        engine
            .handle_internal(Internal::CableProbe {
                id: 5,
                epoch: old_epoch,
                generation: engine.session_generation,
                udid: "U1".into(),
                present: true,
            })
            .await;
        assert!(!engine.cable_modal_open);
        assert!(!events.lock().unwrap().iter().any(|(n, _)| n == "cable_detected"));
        if let State::Connecting { task } = engine.state {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn finish_wizard_is_ignored_while_pair_or_prepare_runs() {
        let dir = scratch("finish-running");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.on_wizard_open(4);
        engine.pair_running = true;
        assert!(!engine
            .handle_command(Command::FinishWizard {
                tailscale_host: "peer".into(),
                tailscale_name: "iPhone".into(),
                tailscale_ip: "".into(),
                secret: "1234".into(),
            })
            .await);
        {
            let ev = events.lock().unwrap();
            assert!(ev.iter().any(|(name, payload)| name == "wizard_error"
                && payload["wizardId"] == 4
                && payload["field"] == "busy"));
        }
        assert_eq!(config.get().tailscale_host, "");

        events.lock().unwrap().clear();
        engine.pair_running = false;
        engine.prepare_running = true;
        assert!(!engine
            .handle_command(Command::FinishWizard {
                tailscale_host: "peer".into(),
                tailscale_name: "iPhone".into(),
                tailscale_ip: "".into(),
                secret: "1234".into(),
            })
            .await);
        {
            let ev = events.lock().unwrap();
            assert!(ev.iter().any(|(name, payload)| name == "wizard_error"
                && payload["wizardId"] == 4
                && payload["field"] == "busy"));
        }
        assert!(vault.load().unwrap().unlock_secret().is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn damaged_secrets_can_be_replaced_by_a_fresh_pairing() {
        let dir = scratch("secrets-repair");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        let paths = crate::paths::AppPaths::from_exe_dir(dir.clone()).unwrap();
        vault
            .save(&crate::vault::Secrets {
                secret: "1234".into(),
                ..Default::default()
            })
            .unwrap();
        std::fs::write(paths.secrets_file(), b"corrupted-ciphertext").unwrap();
        engine.on_wizard_open(5);
        assert!(engine.record_pair_done(&paired_info()));
        let saved = vault.load().unwrap();
        assert_eq!(saved.rp_pairing(), Some(vec![4, 5, 6]));
        assert_eq!(config.get().udid, "00008120-0018748A0CC3601E");
        let backup = dir.join("data").join("secrets.enc.corrupt");
        assert_eq!(std::fs::read(&backup).unwrap(), b"corrupted-ciphertext");
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "pair_done"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_pair_done_is_dropped_without_saving_records() {
        let dir = scratch("stale-pair");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        engine.pair_epoch = 3;
        engine.pair_running = true;
        engine
            .handle_internal(Internal::PairDone {
                epoch: 2,
                result: Ok(paired_info()),
            })
            .await;
        assert!(engine.pair_running, "stale result must not clear the live flag");
        assert!(config.get().udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        assert!(events.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cancelled_pair_done_reports_error_without_saving_records() {
        let dir = scratch("cancelled-pair");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        engine.pair_epoch = 4;
        engine.pair_running = true;
        engine.pair_cancel = Arc::new(AtomicBool::new(true));
        engine
            .handle_internal(Internal::PairDone {
                epoch: 4,
                result: Ok(paired_info()),
            })
            .await;
        assert!(!engine.pair_running);
        assert!(config.get().udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        let ev = events.lock().unwrap();
        assert!(ev
            .iter()
            .any(|(name, payload)| name == "pair_error"
                && payload["message"] == "Pemasangan dibatalkan."));
        assert!(!ev.iter().any(|(name, _)| name == "pair_done"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn queued_wizard_close_wins_over_queued_pair_done() {
        let dir = scratch("close-before-pair-done");
        let paths = crate::paths::AppPaths::from_exe_dir(dir.clone()).unwrap();
        let config = ConfigStore::open(paths.clone()).unwrap();
        let vault = Arc::new(Vault::open(paths).unwrap());
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let emit: Emit = Arc::new(move |name, payload| {
            sink.lock().unwrap().push((name.to_string(), payload));
        });
        let (mut engine, cmd_tx, cmd_rx) = Engine::new(
            config.clone(),
            vault.clone(),
            VideoBus::new(),
            emit,
            "test-host".to_string(),
            false,
        );
        engine.wizard_id = 7;
        engine.wizard_active = true;
        engine.pair_epoch = 1;
        engine.pair_running = true;

        // Both messages are queued before the run loop starts, so both
        // channels are ready on its first poll. The close command must be
        // linearized first, making the pairing completion stale before it can
        // persist trust records or start the readiness gate.
        cmd_tx.send(Command::WizardClose).unwrap();
        engine
            .internal_tx
            .send(Internal::PairDone {
                epoch: 1,
                result: Ok(paired_info()),
            })
            .unwrap();
        cmd_tx.send(Command::Quit).unwrap();
        drop(cmd_tx);
        tokio::time::timeout(Duration::from_secs(2), engine.run(cmd_rx))
            .await
            .expect("engine exits on Quit");

        assert!(config.get().udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        let ev = events.lock().unwrap();
        assert!(!ev.iter().any(|(name, _)| name == "pair_done"));
        assert!(!ev.iter().any(|(name, _)| name == "pair_error"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn engine_with_channel(
        dir: &Path,
    ) -> (
        Engine,
        Events,
        Arc<ConfigStore>,
        Arc<Vault>,
        UnboundedSender<Command>,
        UnboundedReceiver<Command>,
    ) {
        let paths = crate::paths::AppPaths::from_exe_dir(dir.to_path_buf()).unwrap();
        let config = ConfigStore::open(paths.clone()).unwrap();
        let vault = Arc::new(Vault::open(paths).unwrap());
        let events: Events = Arc::new(Mutex::new(Vec::new()));
        let sink = events.clone();
        let emit: Emit = Arc::new(move |name, payload| {
            sink.lock().unwrap().push((name.to_string(), payload));
        });
        let (engine, cmd_tx, cmd_rx) = Engine::new(
            config.clone(),
            vault.clone(),
            VideoBus::new(),
            emit,
            "test-host".to_string(),
            false,
        );
        (engine, events, config, vault, cmd_tx, cmd_rx)
    }

    async fn drain_backlog_and_deferred(
        engine: &mut Engine,
        cmd_rx: &mut UnboundedReceiver<Command>,
    ) {
        while let Some(cmd) = engine.backlog.pop_front() {
            engine.handle_command_inner(cmd, Some(cmd_rx)).await;
        }
        while let Some(action) = engine.deferred.pop_front() {
            engine.run_deferred(action);
        }
    }

    #[tokio::test]
    async fn deferred_pair_start_is_dropped_when_wizard_close_queued_during_teardown() {
        let dir = scratch("deferred-pair-close");
        let (mut engine, events, _config, _vault, cmd_tx, mut cmd_rx) =
            engine_with_channel(&dir);
        engine.wizard_id = 7;
        engine.wizard_active = true;
        let task = tokio::spawn(async { std::future::pending::<()>().await });
        engine.state = State::Connecting { task };

        // WizardClose is already queued by the time PairUsb returns from its
        // teardown await. The deferred start must not survive the close.
        cmd_tx.send(Command::WizardClose).unwrap();
        engine
            .handle_command_inner(
                Command::PairUsb {
                    udid: Some("U1".into()),
                },
                Some(&mut cmd_rx),
            )
            .await;
        assert!(matches!(engine.state, State::Idle));
        assert!(matches!(engine.backlog.front(), Some(Command::WizardClose)));
        assert!(engine
            .deferred
            .iter()
            .any(|d| matches!(d, Deferred::StartPair { .. })));

        drain_backlog_and_deferred(&mut engine, &mut cmd_rx).await;
        assert!(!engine.wizard_active);
        assert!(!engine.pair_running);
        assert!(engine.pair_task.is_none());
        assert!(!events.lock().unwrap().iter().any(|(n, _)| n == "pair_done"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn deferred_pair_start_is_cancelled_by_queued_cancel_pair() {
        let dir = scratch("deferred-pair-cancel");
        let (mut engine, events, _config, _vault, cmd_tx, mut cmd_rx) =
            engine_with_channel(&dir);
        engine.wizard_id = 7;
        engine.wizard_active = true;
        let task = tokio::spawn(async { std::future::pending::<()>().await });
        engine.state = State::Connecting { task };

        cmd_tx.send(Command::CancelPair).unwrap();
        engine
            .handle_command_inner(
                Command::PairUsb {
                    udid: Some("U1".into()),
                },
                Some(&mut cmd_rx),
            )
            .await;
        assert!(engine
            .deferred
            .iter()
            .any(|d| matches!(d, Deferred::StartPair { .. })));

        drain_backlog_and_deferred(&mut engine, &mut cmd_rx).await;
        assert!(!engine.pair_running);
        assert!(engine.pair_task.is_none());
        let ev = events.lock().unwrap();
        assert!(ev
            .iter()
            .any(|(n, p)| n == "pair_error" && p["message"] == "Pemasangan dibatalkan."));
        assert!(!ev.iter().any(|(n, _)| n == "pair_done"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn finish_ready_engine(
        dir: &Path,
    ) -> (
        Engine,
        Events,
        Arc<ConfigStore>,
        UnboundedSender<Command>,
        UnboundedReceiver<Command>,
    ) {
        let (mut engine, events, config, vault, cmd_tx, cmd_rx) = engine_with_channel(dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = false;
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.wizard_id = 5;
        engine.wizard_active = true;
        engine.wizard_paired = true;
        engine.wizard_ready = true;
        let task = tokio::spawn(async { std::future::pending::<()>().await });
        engine.state = State::Connecting { task };
        (engine, events, config, cmd_tx, cmd_rx)
    }

    #[tokio::test]
    async fn finish_wizard_auto_connect_survives_queued_wizard_close() {
        let dir = scratch("finish-connect-close");
        let (mut engine, _events, config, cmd_tx, mut cmd_rx) =
            finish_ready_engine(&dir).await;
        cmd_tx.send(Command::WizardClose).unwrap();
        engine
            .handle_command_inner(
                Command::FinishWizard {
                    tailscale_host: "peer".into(),
                    tailscale_name: "iPhone".into(),
                    tailscale_ip: "".into(),
                    secret: "1234".into(),
                },
                Some(&mut cmd_rx),
            )
            .await;
        assert!(config.get().wizard_done);
        assert!(engine
            .deferred
            .iter()
            .any(|d| matches!(d, Deferred::FinishConnect { .. })));
        drain_backlog_and_deferred(&mut engine, &mut cmd_rx).await;
        assert!(!engine.wizard_active);
        assert!(
            matches!(engine.state, State::Connecting { .. }),
            "finish must still auto-connect after the queued WizardClose"
        );
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn finish_wizard_auto_connect_is_dropped_after_queued_disconnect() {
        let dir = scratch("finish-connect-disconnect");
        let (mut engine, _events, _config, cmd_tx, mut cmd_rx) =
            finish_ready_engine(&dir).await;
        cmd_tx.send(Command::WizardClose).unwrap();
        cmd_tx.send(Command::Disconnect).unwrap();
        engine
            .handle_command_inner(
                Command::FinishWizard {
                    tailscale_host: "peer".into(),
                    tailscale_name: "iPhone".into(),
                    tailscale_ip: "".into(),
                    secret: "1234".into(),
                },
                Some(&mut cmd_rx),
            )
            .await;
        drain_backlog_and_deferred(&mut engine, &mut cmd_rx).await;
        assert!(matches!(engine.state, State::Idle));
        assert!(engine.deferred.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cable_usb_deferred_connect_is_dropped_when_wizard_opens() {
        let dir = scratch("cable-usb-wizard");
        let (mut engine, events, config, vault, cmd_tx, mut cmd_rx) =
            engine_with_channel(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_modal_open = true;
        engine.cable_present = true;
        let task = tokio::spawn(async { std::future::pending::<()>().await });
        engine.state = State::Connecting { task };
        events.lock().unwrap().clear();

        cmd_tx.send(Command::WizardOpen { id: 9 }).unwrap();
        engine
            .handle_command_inner(
                Command::CableChoice {
                    action: "usb".into(),
                },
                Some(&mut cmd_rx),
            )
            .await;
        assert!(engine
            .deferred
            .iter()
            .any(|d| matches!(d, Deferred::CableUsbConnect { .. })));
        drain_backlog_and_deferred(&mut engine, &mut cmd_rx).await;
        assert!(engine.wizard_active);
        assert!(matches!(engine.state, State::Idle));
        assert!(engine.deferred.is_empty());
        let ev = events.lock().unwrap();
        assert!(!ev.iter().any(|(n, p)| {
            n == "status" && p["message"] == "Menghubungkan lewat kabel USB..."
        }));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rescan_tailscale_cancels_previous_and_chains_handle() {
        let dir = scratch("ts-scan-chain");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_active = true;
        let (old_tx, mut old_rx) = watch::channel(false);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_task = stopped.clone();
        let prev = tokio::spawn(async move {
            let _ = old_rx.changed().await;
            stopped_task.store(true, Ordering::SeqCst);
        });
        engine.ts_scan_cancel = Some(old_tx);
        engine.ts_scan_task = Some(prev);
        engine.spawn_tailscale_list();
        // Cancel the new scan before the chained task can do real work.
        engine
            .ts_scan_cancel
            .as_ref()
            .unwrap()
            .send(true)
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), engine.stop_tailscale_scan())
            .await
            .expect("chained scan reaps promptly");
        assert!(stopped.load(Ordering::SeqCst));
        assert!(engine.ts_scan_cancel.is_none());
        assert!(engine.ts_scan_task.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn no_tail_scan_reports_simulated_logged_out_without_extracting_cli() {
        let dir = scratch("no-tail-scan");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        engine.no_tail = true;
        engine.wizard_active = true;
        assert!(!engine.handle_command(Command::ListTailscale).await);
        let internal = tokio::time::timeout(
            Duration::from_secs(5),
            engine.internal_rx.as_mut().unwrap().recv(),
        )
        .await
        .expect("simulated scan finishes promptly")
        .expect("internal result");
        engine.handle_internal(internal).await;
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "tailscale_error");
        assert_eq!(
            ev[0].1["message"],
            crate::device::tailscale::NO_TAIL_SIMULATION_ERROR
        );
        drop(ev);
        assert!(!config.paths().tools.join("tailscale.exe").exists());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_wizard_prepare_done_is_ignored() {
        let dir = scratch("stale-prepare");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.prepare_epoch = 5;
        engine.prepare_running = true;
        engine
            .handle_internal(Internal::WizardPrepareDone {
                epoch: 4,
                result: Ok(()),
            })
            .await;
        assert!(engine.prepare_running);
        assert!(!engine.wizard_ready);
        assert!(events.lock().unwrap().is_empty());

        engine
            .handle_internal(Internal::WizardPrepareDone {
                epoch: 4,
                result: Err(ConnectError::transient("stale failure")),
            })
            .await;
        assert!(engine.prepare_running);
        assert!(events.lock().unwrap().is_empty());

        engine
            .handle_internal(Internal::WizardPrepareDone {
                epoch: 5,
                result: Ok(()),
            })
            .await;
        assert!(!engine.prepare_running);
        assert!(engine.wizard_ready);
        assert_eq!(events.lock().unwrap().last().unwrap().0, "wizard_ready");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn start_pair_invalidates_prepare_state_and_uses_a_fresh_cancel_flag() {
        let dir = scratch("start-pair");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_ready = true;
        engine.prepare_running = true;
        engine.prepare_epoch = 4;
        engine.start_pair(Some("U1".into()));
        assert_eq!(engine.prepare_epoch, 5);
        assert_eq!(engine.pair_epoch, 1);
        assert!(!engine.wizard_ready);
        assert!(!engine.prepare_running);
        assert!(
            !engine.wizard_paired,
            "fresh pairing only counts once PairDone succeeds"
        );
        assert!(engine.pair_running);
        let first_cancel = engine.pair_cancel.clone();
        assert!(!first_cancel.load(Ordering::Relaxed));

        first_cancel.store(true, Ordering::Relaxed);
        engine.pair_running = false;
        engine.start_pair(Some("U1".into()));
        assert_eq!(engine.pair_epoch, 2);
        assert_eq!(engine.prepare_epoch, 6);
        assert!(!engine.pair_cancel.load(Ordering::Relaxed));
        assert_ne!(
            Arc::as_ptr(&first_cancel),
            Arc::as_ptr(&engine.pair_cancel)
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wipe_and_restart_wizard_bumps_epochs_and_rejects_stale_pair_done() {
        let dir = scratch("wipe");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        use crate::vault::Secrets;
        config
            .update(|s| {
                s.udid = "OLD-UDID".into();
                s.device_name = "Old Phone".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.9".into();
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        let old_host = config.get().host_id.clone();
        let scratch_file = config.paths().clipboard.join("old.bin");
        std::fs::write(&scratch_file, b"old").unwrap();

        engine.pair_epoch = 7;
        engine.prepare_epoch = 11;
        engine.pair_running = true;
        engine.wizard_paired = true;
        engine.wizard_ready = true;
        engine.prepare_running = true;
        engine.cable_modal_open = true;
        engine.network_only_reconnect = true;

        engine
            .handle_command(Command::CableChoice {
                action: "repair".into(),
            })
            .await;
        assert!(!engine.network_only_reconnect);
        assert_eq!(engine.pair_epoch, 8);
        assert_eq!(engine.prepare_epoch, 12);
        assert!(!engine.pair_running);
        assert!(!engine.prepare_running);
        assert!(!engine.wizard_paired);
        assert!(!engine.wizard_ready);
        assert!(!engine.cable_modal_open);
        let fresh = config.get();
        assert_ne!(fresh.host_id, old_host);
        assert!(fresh.udid.is_empty());
        assert!(!fresh.wizard_done);
        assert!(fresh.tailscale_ip.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        assert!(!scratch_file.exists(), "data/ scratch files are wiped");
        assert!(events.lock().unwrap().iter().any(|(name, payload)| {
            name == "init_state"
                && payload["wizardDone"] == false
                && payload["hasPairing"] == false
        }));

        events.lock().unwrap().clear();
        engine
            .handle_internal(Internal::PairDone {
                epoch: 7,
                result: Ok(paired_info()),
            })
            .await;
        assert!(config.get().udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        assert!(events.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn repair_command_wipes_data_and_marks_wizard_active() {
        let dir = scratch("repair-cmd");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        use crate::vault::Secrets;
        config
            .update(|s| {
                s.udid = "OLD-UDID".into();
                s.device_name = "Old Phone".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.9".into();
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_modal_open = true;
        engine.cable_present = true;
        engine.wizard_active = false;
        events.lock().unwrap().clear();

        assert!(!engine.handle_command(Command::Repair).await);
        assert!(engine.wizard_active);
        assert!(!engine.cable_modal_open);
        assert!(!engine.cable_present);
        let fresh = config.get();
        assert!(!fresh.wizard_done);
        assert!(fresh.udid.is_empty());
        assert!(vault.load().unwrap().rp_pairing().is_none());
        let recorded = events.lock().unwrap().clone();
        assert!(recorded.iter().any(|(name, payload)| {
            name == "init_state"
                && payload["wizardDone"] == false
                && payload["hasPairing"] == false
        }));
        assert!(!recorded.iter().any(|(name, _)| name == "cable_detected"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn repair_command_requires_usb_presence_before_wiping_data() {
        let dir = scratch("repair-no-usb");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        use crate::vault::Secrets;
        config
            .update(|s| {
                s.udid = "OLD-UDID".into();
                s.device_name = "Old Phone".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.9".into();
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_present = false;
        engine.wizard_active = false;
        events.lock().unwrap().clear();

        assert!(!engine.handle_command(Command::Repair).await);
        assert!(!engine.wizard_active);
        assert_eq!(config.get().udid, "OLD-UDID");
        assert!(config.get().wizard_done);
        assert_eq!(config.get().tailscale_ip, "100.64.0.9");
        assert_eq!(vault.load().unwrap().rp_pairing(), Some(vec![4, 5, 6]));
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(name, payload)| {
            name == "notice"
                && payload["kind"] == "error"
                && payload["message"]
                    == "Re-pair hanya tersedia saat iPhone terdeteksi lewat kabel USB."
        }));
        assert!(!ev.iter().any(|(name, _)| name == "init_state"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn usb_presence_is_published_on_change_and_in_init_state() {
        let dir = scratch("usb-presence-events");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.emit_init();
        {
            let ev = events.lock().unwrap();
            let init = ev.iter().find(|(n, _)| n == "init_state").unwrap();
            assert_eq!(init.1["usbPresent"], false);
        }

        events.lock().unwrap().clear();
        engine.set_usb_presence(true);
        assert!(engine.cable_present);
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "usb_presence");
            assert_eq!(ev[0].1["present"], true);
        }

        events.lock().unwrap().clear();
        engine.set_usb_presence(true);
        assert!(events.lock().unwrap().is_empty(), "unchanged presence is not re-emitted");
        engine.emit_init();
        {
            let ev = events.lock().unwrap();
            let init = ev.iter().find(|(n, _)| n == "init_state").unwrap();
            assert_eq!(init.1["usbPresent"], true);
        }

        events.lock().unwrap().clear();
        engine.set_usb_presence(false);
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "usb_presence");
        assert_eq!(ev[0].1["present"], false);
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn usb_unplug_fallback_starts_network_only_connect() {
        let dir = scratch("usb-unplug-fallback");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        use crate::vault::Secrets;
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.2".into();
            })
            .unwrap();
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_present = true;
        engine.session_generation = 9;
        engine.cable_probe_running = true;
        engine.reconnect_at = Some(Instant::now());
        engine.backoff_attempt = 4;
        events.lock().unwrap().clear();

        engine.fallback_from_usb_unplug().await;
        assert_eq!(engine.session_generation, 10);
        assert!(!engine.cable_probe_running);
        assert!(engine.reconnect_at.is_none());
        assert_eq!(engine.backoff_attempt, 0);
        assert!(matches!(engine.state, State::Connecting { .. }));
        {
            let ev = events.lock().unwrap();
            assert!(ev.iter().any(|(name, payload)| {
                name == "media_state" && payload["reason"] == "reconnecting"
            }));
            assert!(ev.iter().any(|(name, payload)| {
                name == "status"
                    && payload["phase"] == "connecting"
                    && payload["message"] == "Kabel USB dicabut. Beralih ke Wi-Fi/Tailscale..."
            }));
        }
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn usb_unplug_fallback_retries_network_only_and_preserves_replug_prompt() {
        let dir = scratch("usb-fallback-retry-prompt");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
                s.tailscale_ip = "100.64.0.2".into();
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();

        engine.cable_present = true;
        engine.fallback_from_usb_unplug().await;
        assert!(engine.network_only_reconnect);
        // The real unplug path clears presence in UsbActiveAbsent before
        // calling the fallback; mirror that so the replug is observed as new.
        engine.cable_present = false;
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }

        // Model the immediate network-only attempt failing transiently and
        // leaving a due reconnect timer.
        engine.backoff_attempt = 0;
        engine.schedule_reconnect();
        engine.reconnect_at = Some(Instant::now() - Duration::from_millis(1));
        events.lock().unwrap().clear();

        // Replug while idle: the probe opens the prompt. The due retry must not
        // dismiss it or connect USB behind it.
        engine
            .apply_cable_probe(engine.cable_epoch, engine.session_generation, "U1", true)
            .await;
        assert!(engine.cable_present);
        assert!(engine.cable_modal_open);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(n, _)| n == "cable_detected"));
        engine.tick().await;
        assert!(engine.cable_modal_open, "due retry must wait for the prompt");
        assert!(engine.reconnect_at.is_some());
        assert!(matches!(engine.state, State::Idle));

        // Unplugging closes the prompt; the held retry then fires, but stays
        // network-only instead of probing USB again.
        events.lock().unwrap().clear();
        engine
            .apply_cable_probe(engine.cable_epoch, engine.session_generation, "U1", false)
            .await;
        assert!(!engine.cable_present);
        assert!(!engine.cable_modal_open);
        engine.tick().await;
        assert!(engine.reconnect_at.is_none());
        assert!(matches!(engine.state, State::Connecting { .. }));
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(name, payload)| {
            name == "status"
                && payload["message"] == "Kabel USB dicabut. Beralih ke Wi-Fi/Tailscale..."
        }));
        drop(ev);
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cable_choice_usb_clears_network_only_reconnect_mode() {
        let dir = scratch("cable-choice-clears-network-only");
        let (mut engine, _events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_modal_open = true;
        engine.cable_present = true;
        engine.network_only_reconnect = true;

        assert!(!engine
            .handle_command(Command::CableChoice {
                action: "usb".into(),
            })
            .await);
        assert!(!engine.network_only_reconnect);
        assert!(!engine.cable_modal_open);
        assert!(matches!(engine.state, State::Connecting { .. }));
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconnect_timer_waits_while_cable_prompt_is_open() {
        let dir = scratch("reconnect-cable-modal");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.cable_modal_open = true;
        engine.reconnect_at = Some(Instant::now() - Duration::from_secs(1));
        events.lock().unwrap().clear();

        engine.tick().await;
        assert!(engine.cable_modal_open, "tick must not dismiss replug prompt");
        assert!(engine.reconnect_at.is_some(), "timer stays armed");
        assert!(matches!(engine.state, State::Idle));
        assert!(!events.lock().unwrap().iter().any(|(n, _)| n == "cable_gone"));

        engine.cable_modal_open = false;
        engine.tick().await;
        assert!(engine.reconnect_at.is_none());
        assert!(matches!(engine.state, State::Connecting { .. }));
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn ready_emits_fresh_or_paired_init_and_only_paired_starts_connect() {
        let fresh = scratch("ready-fresh");
        let (mut engine, events, _config, _vault) = engine_with_recording(&fresh);
        assert!(!engine.handle_command(Command::Ready).await);
        {
            let ev = events.lock().unwrap();
            let init = ev.iter().find(|(n, _)| n == "init_state").expect("init_state");
            assert_eq!(init.1["wizardDone"], false);
            assert_eq!(init.1["hasPairing"], false);
            assert_eq!(init.1["usbPresent"], false);
            assert!(!ev.iter().any(|(n, _)| n == "status"));
        }
        assert!(matches!(engine.state, State::Idle));
        let _ = std::fs::remove_dir_all(fresh);

        let paired = scratch("ready-paired");
        let (mut engine, events, config, vault) = engine_with_recording(&paired);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        assert!(!engine.handle_command(Command::Ready).await);
        {
            let ev = events.lock().unwrap();
            let init = ev.iter().find(|(n, _)| n == "init_state").expect("init_state");
            assert_eq!(init.1["wizardDone"], true);
            assert_eq!(init.1["hasPairing"], true);
            assert!(ev
                .iter()
                .any(|(n, p)| n == "status" && p["message"] == "Menghubungkan ke iPhone..."));
        }
        assert!(matches!(engine.state, State::Connecting { .. }));
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(paired);
    }

    #[tokio::test]
    async fn spurious_wizard_close_does_not_clear_usb_presence() {
        let dir = scratch("spurious-wizard-close");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        engine.cable_present = true;
        engine.wizard_active = false;
        events.lock().unwrap().clear();

        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(engine.cable_present, "close without an open wizard is a no-op for presence");
        assert!(!events
            .lock()
            .unwrap()
            .iter()
            .any(|(n, _)| n == "usb_presence"));

        // A real wizard session still clears presence on open and close.
        assert!(!engine.handle_command(Command::WizardOpen { id: 1 }).await);
        assert!(!engine.cable_present);
        engine.cable_present = true;
        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(!engine.cable_present);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_connect_done_is_dropped_by_epoch() {
        let dir = scratch("stale-connect");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        let task = tokio::spawn(async {});
        engine.state = State::Connecting { task };
        engine.connect_epoch = 2;
        engine
            .handle_internal(Internal::ConnectDone {
                epoch: 1,
                transport: Transport::Wifi,
                result: Err(ConnectError::transient("stale failure")),
            })
            .await;
        assert!(matches!(engine.state, State::Connecting { .. }));
        assert!(events.lock().unwrap().is_empty());
        if let State::Connecting { task } = engine.state {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_pair_and_prepare_progress_are_dropped_by_epoch_and_state() {
        let dir = scratch("stale-task-progress");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_id = 7;
        engine.wizard_active = true;
        engine.pair_running = true;
        engine.pair_epoch = 3;
        engine.prepare_running = true;
        engine.prepare_epoch = 5;

        // Current epoch and active state land with the wizard id.
        engine
            .handle_internal(Internal::PairProgress {
                epoch: 3,
                wizard_id: 7,
                stage: "trust".into(),
                message: "Menunggu Trust".into(),
            })
            .await;
        engine
            .handle_internal(Internal::WizardPrepareProgress {
                epoch: 5,
                wizard_id: 7,
                message: "Menyiapkan DDI".into(),
            })
            .await;
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 2);
            assert_eq!(ev[0].0, "pair_progress");
            assert_eq!(ev[0].1["wizardId"], 7);
            assert_eq!(ev[0].1["stage"], "trust");
            assert_eq!(ev[1].0, "wizard_prepare_progress");
            assert_eq!(ev[1].1["wizardId"], 7);
            assert_eq!(ev[1].1["message"], "Menyiapkan DDI");
        }

        // Superseded epochs, mismatched wizard id, or no longer running are
        // dropped even when the task-side cancel check had already passed.
        for (epoch, wizard_id) in [(2, 7), (3, 6)] {
            engine
                .handle_internal(Internal::PairProgress {
                    epoch,
                    wizard_id,
                    stage: "connecting".into(),
                    message: "stale".into(),
                })
                .await;
        }
        for (epoch, wizard_id) in [(4, 7), (5, 6)] {
            engine
                .handle_internal(Internal::WizardPrepareProgress {
                    epoch,
                    wizard_id,
                    message: "stale".into(),
                })
                .await;
        }
        assert_eq!(events.lock().unwrap().len(), 2);

        engine.pair_running = false;
        engine.prepare_running = false;
        engine
            .handle_internal(Internal::PairProgress {
                epoch: 3,
                wizard_id: 7,
                stage: "connecting".into(),
                message: "late".into(),
            })
            .await;
        engine
            .handle_internal(Internal::WizardPrepareProgress {
                epoch: 5,
                wizard_id: 7,
                message: "late".into(),
            })
            .await;
        assert_eq!(events.lock().unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stop_tailscale_scan_signals_cancel_and_reaps_task() {
        let dir = scratch("stop-ts-scan");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let stopped = Arc::new(AtomicBool::new(false));
        let stopped_task = stopped.clone();
        let task = tokio::spawn(async move {
            let _ = cancel_rx.changed().await;
            stopped_task.store(true, Ordering::SeqCst);
        });
        engine.ts_scan_cancel = Some(cancel_tx);
        engine.ts_scan_task = Some(task);
        engine.stop_tailscale_scan().await;
        assert!(stopped.load(Ordering::SeqCst));
        assert!(engine.ts_scan_cancel.is_none());
        assert!(engine.ts_scan_task.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    struct DropFlag(Arc<AtomicBool>);

    impl Drop for DropFlag {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    async fn wait_dropped(flag: &AtomicBool) {
        for _ in 0..50 {
            if flag.load(Ordering::SeqCst) {
                return;
            }
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test]
    async fn teardown_state_waits_for_tailscale_cli_cancel_to_reap_before_wiping() {
        let dir = scratch("teardown-grace");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        let (cancel_tx, mut cancel_rx) = watch::channel(false);
        let reaped = Arc::new(AtomicBool::new(false));
        let reaped_task = reaped.clone();
        let task = tokio::spawn(async move {
            let _ = cancel_rx.changed().await;
            reaped_task.store(true, Ordering::SeqCst);
        });
        engine.connect_cli_cancel = Some(cancel_tx);
        engine.connect_cli_running = Arc::new(AtomicBool::new(true));
        engine.teardown_state(State::Connecting { task }).await;
        assert!(reaped.load(Ordering::SeqCst));
        assert!(engine.connect_cancel.load(Ordering::Relaxed));
        assert!(engine.connect_cli_cancel.is_none());
        assert!(!engine.connect_cli_running.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn teardown_state_aborts_connect_task_when_no_tailscale_cli_is_running() {
        let dir = scratch("teardown-abort");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_task = dropped.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = DropFlag(dropped_task);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        let _ = started_rx.await;
        engine.connect_cli_cancel = Some(watch::channel(false).0);
        engine.connect_cli_running = Arc::new(AtomicBool::new(false));
        let started = Instant::now();
        engine.teardown_state(State::Connecting { task }).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed < CONNECT_CLI_STOP_GRACE / 2,
            "no CLI child to reap; teardown waited {elapsed:?}"
        );
        wait_dropped(&dropped).await;
        assert!(dropped.load(Ordering::SeqCst), "idle-CLI task must be aborted");
        assert!(engine.connect_cli_cancel.is_none());
        assert!(!engine.connect_cli_running.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn teardown_state_aborts_a_tailscale_cli_task_that_ignores_cancel_after_grace() {
        let dir = scratch("teardown-grace-timeout");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_task = dropped.clone();
        let (started_tx, started_rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let _guard = DropFlag(dropped_task);
            let _ = started_tx.send(());
            std::future::pending::<()>().await;
        });
        let _ = started_rx.await;
        engine.connect_cli_cancel = Some(watch::channel(false).0);
        engine.connect_cli_running = Arc::new(AtomicBool::new(true));
        let started = Instant::now();
        engine.teardown_state(State::Connecting { task }).await;
        let elapsed = started.elapsed();
        assert!(
            elapsed >= CONNECT_CLI_STOP_GRACE - Duration::from_millis(25),
            "must allow the grace window before aborting, waited {elapsed:?}"
        );
        assert!(elapsed < CONNECT_CLI_STOP_GRACE * 5, "teardown hung {elapsed:?}");
        wait_dropped(&dropped).await;
        assert!(dropped.load(Ordering::SeqCst), "stuck CLI task must be aborted");
        assert!(engine.connect_cli_cancel.is_none());
        assert!(!engine.connect_cli_running.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_scan_results_are_dropped_by_epoch() {
        let dir = scratch("stale-scan");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.usb_scan_epoch = 2;
        engine.ts_scan_epoch = 2;
        engine
            .handle_internal(Internal::UsbList {
                epoch: 1,
                result: Ok(Vec::new()),
            })
            .await;
        engine
            .handle_internal(Internal::TailscaleList {
                epoch: 1,
                result: Err("stale".into()),
            })
            .await;
        assert!(events.lock().unwrap().is_empty());
        engine
            .handle_internal(Internal::UsbList {
                epoch: 2,
                result: Ok(Vec::new()),
            })
            .await;
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "usb_list");
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn scan_commands_are_ignored_while_the_wizard_is_closed() {
        let dir = scratch("scan-closed");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_active = false;
        let usb_epoch = engine.usb_scan_epoch;
        let ts_epoch = engine.ts_scan_epoch;
        assert!(!engine.handle_command(Command::ListUsb).await);
        assert!(!engine.handle_command(Command::ListTailscale).await);
        assert_eq!(engine.usb_scan_epoch, usb_epoch);
        assert_eq!(engine.ts_scan_epoch, ts_epoch);
        assert!(engine.ts_scan_task.is_none());
        assert!(engine.ts_scan_cancel.is_none());
        assert!(events.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_connect_status_is_dropped_by_epoch_and_state() {
        let dir = scratch("stale-connect-status");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        let epoch = engine.connect_epoch;
        let task = tokio::spawn(async { std::future::pending::<()>().await });
        engine.state = State::Connecting { task };

        // Current epoch while still Connecting lands normally.
        engine
            .handle_internal(Internal::ConnectStatus {
                epoch,
                phase: "wifi",
                message: "Mencari iPhone di Wi-Fi lokal...".into(),
            })
            .await;
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "status");
            assert_eq!(ev[0].1["phase"], "wifi");
        }

        // Superseded epoch is dropped even though state is still Connecting.
        engine
            .handle_internal(Internal::ConnectStatus {
                epoch: epoch.wrapping_add(1),
                phase: "tailscale",
                message: "stale".into(),
            })
            .await;
        assert_eq!(events.lock().unwrap().len(), 1);

        // Disconnect made the state Idle; a same-epoch line that passed the
        // task-side cancel check before teardown cannot repaint connecting.
        if let State::Connecting { task } = std::mem::replace(&mut engine.state, State::Idle) {
            task.abort();
        }
        engine
            .handle_internal(Internal::ConnectStatus {
                epoch,
                phase: "connecting",
                message: "late".into(),
            })
            .await;
        assert_eq!(events.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wizard_close_and_open_invalidate_inflight_scan_epochs() {
        let dir = scratch("scan-wizard-epochs");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);

        assert!(!engine.handle_command(Command::WizardOpen { id: 5 }).await);
        let usb_before = engine.usb_scan_epoch;
        let ts_before = engine.ts_scan_epoch;
        assert!(usb_before > 0 && ts_before > 0);

        // Scan replies from the previous instance are dropped after close.
        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(engine.usb_scan_epoch > usb_before);
        assert!(engine.ts_scan_epoch > ts_before);
        engine
            .handle_internal(Internal::UsbList {
                epoch: usb_before,
                result: Ok(Vec::new()),
            })
            .await;
        engine
            .handle_internal(Internal::TailscaleList {
                epoch: ts_before,
                result: Err("stale".into()),
            })
            .await;
        assert!(events.lock().unwrap().is_empty());

        // New wizard open bumps again: replies from the closed run cannot
        // arrive after reopen either.
        let usb_closed = engine.usb_scan_epoch;
        let ts_closed = engine.ts_scan_epoch;
        assert!(!engine.handle_command(Command::WizardOpen { id: 6 }).await);
        assert!(engine.usb_scan_epoch > usb_closed);
        assert!(engine.ts_scan_epoch > ts_closed);
        engine
            .handle_internal(Internal::UsbList {
                epoch: usb_closed,
                result: Ok(Vec::new()),
            })
            .await;
        assert!(events.lock().unwrap().is_empty());

        // Current replies are tagged with the open wizard id for UI filtering.
        engine
            .handle_internal(Internal::UsbList {
                epoch: engine.usb_scan_epoch,
                result: Ok(Vec::new()),
            })
            .await;
        let ev = events.lock().unwrap();
        assert_eq!(ev.len(), 1);
        assert_eq!(ev[0].0, "usb_list");
        assert_eq!(ev[0].1["wizardId"], 6);
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_session_notices_and_clipboard_events_are_dropped() {
        let dir = scratch("stale-session");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.session_generation = 3;
        engine
            .handle_internal(Internal::HidNotice {
                generation: 2,
                kind: "error",
                message: "old".into(),
            })
            .await;
        engine.forward_clipboard_event(
            2,
            ClipboardEvent::Notice {
                kind: "device_remote",
                message: "old".into(),
            },
        );
        assert!(events.lock().unwrap().is_empty());
        assert!(clipboard_event_is_current(Some(3), 3, 3));
        assert!(!clipboard_event_is_current(None, 3, 3));
        assert!(!clipboard_event_is_current(Some(4), 3, 3));
        assert!(!clipboard_event_is_current(Some(2), 3, 2));
        // No active session at generation 3: a matching number must still
        // not produce a notice.
        engine
            .handle_internal(Internal::HidNotice {
                generation: 3,
                kind: "error",
                message: "current".into(),
            })
            .await;
        assert!(events.lock().unwrap().is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_media_stall_is_ignored() {
        let dir = scratch("stale-stall");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.session_generation = 4;
        engine.handle_media(MediaEvent::Stalled { generation: 3 }).await;
        assert!(events.lock().unwrap().is_empty());
        assert!(matches!(engine.state, State::Idle));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wizard_open_suppresses_cable_poll_and_wizard_close_rearms() {
        let dir = scratch("wizard-cable");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.cable_modal_open = true;
        engine.cable_present = true;
        events.lock().unwrap().clear();

        assert!(!engine.handle_command(Command::WizardOpen { id: 1 }).await);
        assert!(engine.wizard_active);
        assert!(!engine.cable_modal_open);
        assert!(!engine.cable_present);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "cable_gone"));

        events.lock().unwrap().clear();
        engine.cable_modal_open = true;
        engine.poll_cable().await;
        assert!(!engine.cable_modal_open);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "cable_gone"));

        events.lock().unwrap().clear();
        engine.cable_present = true;
        engine.poll_cable().await;
        assert!(!engine.cable_modal_open);
        assert!(!events
            .lock()
            .unwrap()
            .iter()
            .any(|(name, _)| name == "cable_detected"));

        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(!engine.wizard_active);
        assert!(!engine.cable_present);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn active_upload(id: u64, cancel: &Arc<AtomicBool>) -> Option<ActiveUpload> {
        Some(ActiveUpload {
            id,
            cancel: cancel.clone(),
            done: 0,
            total: 0,
        })
    }

    #[test]
    fn upload_batch_keeps_terminal_notice_and_drops_stale_ids() {
        let cancel1 = Arc::new(AtomicBool::new(false));
        let mut slot = active_upload(1, &cancel1);
        assert!(upload_busy(&slot));

        let out = apply_upload_message(
            &mut slot,
            1,
            UploadMessage::Event {
                phase: "done",
                done: 10,
                total: 10,
                name: "a.bin".into(),
                error: None,
            },
        );
        assert!(matches!(out, UploadOut::Event { phase: "done", .. }));
        // Terminal event frees the slot for a new batch immediately, but the
        // id stays owned until `Finished` so the trailing notice lands.
        assert!(!upload_busy(&slot));
        assert_eq!(slot.as_ref().unwrap().id, 1);
        assert_eq!(slot.as_ref().unwrap().done, 10);
        assert_eq!(slot.as_ref().unwrap().total, 10);
        assert!(cancel1.load(Ordering::Relaxed));
        let out = apply_upload_message(
            &mut slot,
            1,
            UploadMessage::Notice {
                kind: "success",
                message: "ok".into(),
            },
        );
        assert!(matches!(out, UploadOut::Notice("success", msg) if msg == "ok"));

        // A stale id (older task) cannot clear or mutate the current batch.
        let cancel2 = Arc::new(AtomicBool::new(false));
        slot = active_upload(2, &cancel2);
        let out = apply_upload_message(&mut slot, 1, UploadMessage::Finished);
        assert!(matches!(out, UploadOut::None));
        assert_eq!(slot.as_ref().unwrap().id, 2);
        let out = apply_upload_message(
            &mut slot,
            1,
            UploadMessage::Notice {
                kind: "error",
                message: "old".into(),
            },
        );
        assert!(matches!(out, UploadOut::None));
        assert!(!cancel2.load(Ordering::Relaxed));
        assert_eq!(slot.as_ref().unwrap().done, 0);

        // Current batch's Finished clears the slot, and an old id's Finished
        // arriving later is a no-op.
        let out = apply_upload_message(&mut slot, 2, UploadMessage::Finished);
        assert!(matches!(out, UploadOut::None));
        assert!(slot.is_none());
        let out = apply_upload_message(&mut slot, 2, UploadMessage::Finished);
        assert!(matches!(out, UploadOut::None));
    }

    #[test]
    fn upload_names_are_deduped_case_insensitively_without_losing_extensions() {
        let mut used = HashSet::new();
        assert_eq!(unique_upload_name(&mut used, "photo.jpg"), "photo.jpg");
        assert_eq!(unique_upload_name(&mut used, "photo.jpg"), "photo (2).jpg");
        assert_eq!(unique_upload_name(&mut used, "PHOTO.JPG"), "PHOTO (3).JPG");
        // A naturally named " (2)" file reserves its own slot, so the next
        // duplicate skips over it.
        assert_eq!(unique_upload_name(&mut used, "photo (2).jpg"), "photo (2) (2).jpg");
        assert_eq!(unique_upload_name(&mut used, "readme"), "readme");
        assert_eq!(unique_upload_name(&mut used, "README"), "README (2)");
        // Dotfiles have no extension to preserve.
        assert_eq!(unique_upload_name(&mut used, ".env"), ".env");
        assert_eq!(unique_upload_name(&mut used, ".env"), ".env (2)");
        assert_eq!(unique_upload_name(&mut used, "archive.tar.gz"), "archive.tar.gz");
        assert_eq!(
            unique_upload_name(&mut used, "archive.tar.gz"),
            "archive.tar (2).gz"
        );
    }

    #[test]
    fn cancel_active_upload_clears_id_and_marks_cancel() {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut slot = active_upload(3, &cancel);
        slot.as_mut().unwrap().done = 4;
        slot.as_mut().unwrap().total = 8;
        let progress = cancel_active_upload(&mut slot);
        assert_eq!(progress, Some((4, 8)));
        assert!(slot.is_none());
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(cancel_active_upload(&mut slot), None);
    }

    #[test]
    fn upload_event_requires_matching_session_and_active_generation() {
        assert!(upload_event_is_current(Some(5), 5, 5));
        assert!(!upload_event_is_current(None, 5, 5));
        assert!(!upload_event_is_current(Some(5), 6, 5));
        assert!(!upload_event_is_current(Some(5), 5, 4));
    }

    #[test]
    fn upload_payload_computes_percentage_and_error() {
        let p = upload_payload("progress", 5, 10, "a.bin", None);
        assert_eq!(p["phase"], "progress");
        assert_eq!(p["pct"], 50);
        assert_eq!(p["name"], "a.bin");
        assert!(p.get("error").is_none());
        assert_eq!(upload_payload("done", 0, 0, "", None)["pct"], 100);
        assert_eq!(upload_payload("cancelled", 0, 0, "", None)["pct"], 0);
        let p = upload_payload("error", 1, 3, "x", Some("gagal"));
        assert_eq!(p["pct"], 33);
        assert_eq!(p["error"], "gagal");
        // Out-of-range progress is clamped.
        assert_eq!(upload_payload("progress", 20, 10, "", None)["pct"], 100);
    }

    #[tokio::test]
    async fn pair_progress_is_suppressed_once_cancelled() {
        let dir = scratch("pair-progress-live");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_id = 7;
        engine.pair_running = true;
        engine.pair_epoch = 1;
        let internal = engine.internal_tx.clone();
        let cancel = engine.pair_cancel.clone();
        report_pair_progress(&internal, &cancel, 1, 7, "trust", "Menunggu Trust");
        if let Some(Internal::PairProgress {
            epoch,
            wizard_id,
            stage,
            message,
        }) = engine.internal_rx.as_mut().unwrap().recv().await
        {
            engine
                .handle_internal(Internal::PairProgress {
                    epoch,
                    wizard_id,
                    stage,
                    message,
                })
                .await;
        }
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "pair_progress");
            assert_eq!(ev[0].1["wizardId"], 7);
            assert_eq!(ev[0].1["stage"], "trust");
            assert_eq!(ev[0].1["message"], "Menunggu Trust");
        }
        cancel.store(true, Ordering::Relaxed);
        report_pair_progress(&internal, &cancel, 1, 7, "trust", "late");
        assert!(engine.internal_rx.as_mut().unwrap().try_recv().is_err());
        assert_eq!(events.lock().unwrap().len(), 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn frame_still_timeout_ignores_same_frame_and_pc_input() {
        let t0 = Instant::now();
        let mut last_gen = 0;
        let mut last_activity = t0;
        let secs = |n: u64| t0 + Duration::from_secs(n);

        // Same frame generation (no fresh frame) does not extend activity.
        note_stream_activity(true, 0, &mut last_gen, &mut last_activity, false, secs(10));
        assert_eq!(last_activity, t0);
        // A fresh frame extends it.
        note_stream_activity(true, 1, &mut last_gen, &mut last_activity, false, secs(20));
        assert_eq!(last_gen, 1);
        assert_eq!(last_activity, secs(20));
        // Same fresh frame again without new frame keeps the old timestamp.
        note_stream_activity(true, 1, &mut last_gen, &mut last_activity, false, secs(30));
        assert_eq!(last_activity, secs(20));
        // Active clipboard keep-awake extends even without a new frame.
        note_stream_activity(true, 1, &mut last_gen, &mut last_activity, true, secs(35));
        assert_eq!(last_activity, secs(35));
        // Paused media (no stream) ignores frame counter changes.
        note_stream_activity(false, 2, &mut last_gen, &mut last_activity, false, secs(40));
        assert_eq!(last_activity, secs(35));
        assert_eq!(last_gen, 1);

        let base = secs(100);
        assert!(!idle_timeout_expired(true, 60, base, base + Duration::from_secs(59)));
        assert!(idle_timeout_expired(true, 60, base, base + Duration::from_secs(60)));
        // 0 = always on; paused stream never times out.
        assert!(!idle_timeout_expired(true, 0, base, base + Duration::from_secs(3600)));
        assert!(!idle_timeout_expired(false, 60, base, base + Duration::from_secs(3600)));
    }

    #[test]
    fn cable_probe_action_rejects_stale_and_connecting_states() {
        use CableProbeAction::*;
        // (epoch_ok, generation_ok, wizard_active, pairing, settings_match, connecting, transport, present)
        assert_eq!(cable_probe_action(false, true, false, false, true, false, None, true), Ignore);
        assert_eq!(cable_probe_action(true, false, false, false, true, false, None, true), Ignore);
        assert_eq!(cable_probe_action(true, true, true, false, true, false, None, true), Ignore);
        assert_eq!(cable_probe_action(true, true, false, true, true, false, None, true), Ignore);
        assert_eq!(cable_probe_action(true, true, false, false, false, false, None, true), Ignore);
        assert_eq!(cable_probe_action(true, true, false, false, true, true, None, true), Ignore);
        assert_eq!(
            cable_probe_action(true, true, false, false, true, false, Some(Transport::Usb), true),
            UsbActivePresent
        );
        assert_eq!(
            cable_probe_action(true, true, false, false, true, false, Some(Transport::Usb), false),
            UsbActiveAbsent
        );
        assert_eq!(
            cable_probe_action(true, true, false, false, true, false, None, true),
            Present
        );
        assert_eq!(
            cable_probe_action(true, true, false, false, true, false, Some(Transport::Wifi), false),
            Absent
        );
    }

    #[tokio::test]
    async fn poll_cable_closes_modal_without_valid_config_or_while_connecting() {
        let dir = scratch("poll-cable-guard");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        engine.cable_present = true;
        engine.cable_modal_open = true;
        // Empty udid / wizard not done: clear presence and close the stale
        // prompt covering the fresh wizard.
        engine.poll_cable().await;
        assert!(!engine.cable_modal_open);
        assert!(!engine.cable_present);
        assert!(events.lock().unwrap().iter().any(|(n, _)| n == "cable_gone"));

        events.lock().unwrap().clear();
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        engine.cable_present = true;
        engine.cable_modal_open = true;
        let task = tokio::spawn(async {});
        engine.state = State::Connecting { task };
        engine.poll_cable().await;
        assert!(!engine.cable_modal_open);
        assert!(engine.cable_present, "connecting must not clear presence");
        assert!(events.lock().unwrap().iter().any(|(n, _)| n == "cable_gone"));
        if let State::Connecting { task } = engine.state {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cable_probe_applies_only_current_context_and_suppresses_duplicates() {
        let dir = scratch("cable-probe");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.device_name = "Widew".into();
                s.wizard_done = true;
            })
            .unwrap();
        engine.session_generation = 5;
        engine.cable_epoch = 2;

        // Stale epoch, generation, wizard-active, wrong UDID: all ignored.
        engine.apply_cable_probe(1, 5, "U1", true).await;
        engine.apply_cable_probe(2, 4, "U1", true).await;
        engine.wizard_active = true;
        engine.apply_cable_probe(2, 5, "U1", true).await;
        engine.wizard_active = false;
        engine.apply_cable_probe(2, 5, "OTHER", true).await;
        assert!(!engine.cable_present);
        assert!(!engine.cable_modal_open);
        assert!(events.lock().unwrap().is_empty());

        // Current probe opens the modal once and publishes presence.
        engine.apply_cable_probe(2, 5, "U1", true).await;
        assert!(engine.cable_present);
        assert!(engine.cable_modal_open);
        let detected = events
            .lock()
            .unwrap()
            .iter()
            .filter(|(n, _)| n == "cable_detected")
            .count();
        assert_eq!(detected, 1);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(n, p)| n == "usb_presence" && p["present"] == true));
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .find(|(n, _)| n == "cable_detected")
                .unwrap()
                .1["name"],
            "Widew"
        );

        // A duplicate "present" reply while already known is not re-emitted.
        engine.cable_modal_open = false;
        engine.apply_cable_probe(2, 5, "U1", true).await;
        assert!(!engine.cable_modal_open);
        assert_eq!(
            events
                .lock()
                .unwrap()
                .iter()
                .filter(|(n, _)| n == "cable_detected")
                .count(),
            1
        );

        // Unplug closes the prompt and clears presence.
        engine.cable_modal_open = true;
        events.lock().unwrap().clear();
        engine.apply_cable_probe(2, 5, "U1", false).await;
        assert!(!engine.cable_present);
        assert!(!engine.cable_modal_open);
        assert!(events.lock().unwrap().iter().any(|(n, _)| n == "cable_gone"));
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(n, p)| n == "usb_presence" && p["present"] == false));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn stale_cable_probe_reply_does_not_clear_running_flag_early() {
        let dir = scratch("cable-probe-id");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        engine.session_generation = 5;
        engine.cable_epoch = 2;
        engine.cable_probe_id = 7;
        engine.cable_probe_running = true;

        // Older probe id: must not clear the running flag or touch the modal
        // (stale epoch too).
        engine
            .handle_internal(Internal::CableProbe {
                id: 6,
                epoch: 1,
                generation: 5,
                udid: "U1".into(),
                present: true,
            })
            .await;
        assert!(engine.cable_probe_running);
        assert!(!engine.cable_modal_open);
        assert!(events.lock().unwrap().is_empty());

        // Current probe id clears the flag and applies.
        engine
            .handle_internal(Internal::CableProbe {
                id: 7,
                epoch: 2,
                generation: 5,
                udid: "U1".into(),
                present: true,
            })
            .await;
        assert!(!engine.cable_probe_running);
        assert!(engine.cable_modal_open);
        assert!(engine.cable_present);
        assert!(events.lock().unwrap().iter().any(|(n, _)| n == "cable_detected"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn disconnect_emits_cable_gone_and_retains_presence() {
        let dir = scratch("disconnect-cable");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.cable_present = true;
        engine.cable_modal_open = true;
        engine.session_generation = 4;
        assert!(!engine.handle_command(Command::Disconnect).await);
        assert!(!engine.cable_modal_open);
        assert!(engine.cable_present, "manual disconnect keeps cable presence");
        assert_eq!(engine.session_generation, 5);
        let ev = events.lock().unwrap();
        assert!(ev.iter().any(|(n, _)| n == "cable_gone"));
        assert!(ev
            .iter()
            .any(|(n, p)| n == "disconnected" && p["reason"] == "Diputuskan oleh pengguna."));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cable_choice_requires_an_open_modal_and_closed_wizard() {
        let dir = scratch("cable-choice-guard");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.cable_modal_open = false;
        engine.wizard_active = false;
        assert!(!engine
            .handle_command(Command::CableChoice {
                action: "usb".into(),
            })
            .await);
        assert!(events.lock().unwrap().is_empty());

        engine.cable_modal_open = true;
        engine.wizard_active = true;
        assert!(!engine
            .handle_command(Command::CableChoice {
                action: "usb".into(),
            })
            .await);
        assert!(events.lock().unwrap().is_empty());
        assert!(engine.cable_modal_open, "guarded choice leaves state alone");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn successful_pair_done_records_pairing_once() {
        let dir = scratch("pair-done-ok");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        engine.wizard_paired = false;
        engine.wizard_id = 11;
        let info = paired_info();
        engine.record_pair_done(&info);
        assert!(engine.wizard_paired);
        let settings = config.get();
        assert_eq!(settings.udid, info.udid);
        assert_eq!(settings.device_name, info.device_name);
        assert_eq!(settings.product_type, info.product_type);
        let secrets = vault.load().unwrap();
        assert_eq!(secrets.pair_record().unwrap(), vec![1, 2, 3]);
        assert_eq!(secrets.rp_pairing().unwrap(), vec![4, 5, 6]);
        let ev = events.lock().unwrap();
        let done = ev
            .iter()
            .find(|(n, _)| n == "pair_done")
            .expect("pair_done event");
        assert_eq!(done.1["udid"], info.udid);
        assert_eq!(done.1["deviceName"], info.device_name);
        assert_eq!(done.1["developerMode"], true);
        assert_eq!(done.1["wizardId"], 11);
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_config_save_rolls_back_pairing_vault_and_blocks_pair_done() {
        let dir = scratch("pair-done-rollback");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        engine.wizard_paired = false;
        engine.wizard_id = 9;
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[9, 9, 9]),
                rp_pairing_b64: encode_b64(&[8, 8, 8]),
                secret: "old".into(),
                ..Default::default()
            })
            .unwrap();
        let settings_path = config.paths().settings_file();
        std::fs::remove_file(&settings_path).unwrap();
        std::fs::create_dir_all(&settings_path).unwrap();

        assert!(!engine.record_pair_done(&paired_info()));
        assert!(!engine.wizard_paired);
        let secrets = vault.load().unwrap();
        assert_eq!(secrets.pair_record().unwrap(), vec![9, 9, 9]);
        assert_eq!(secrets.rp_pairing().unwrap(), vec![8, 8, 8]);
        assert_eq!(secrets.unlock_secret(), Some("old"));
        assert_eq!(config.get().udid, "");
        let ev = events.lock().unwrap();
        assert!(!ev.iter().any(|(n, _)| n == "pair_done"));
        assert!(ev
            .iter()
            .any(|(n, p)| n == "pair_error" && p["wizardId"] == 9));
        assert!(ev
            .iter()
            .any(|(n, p)| n == "notice" && p["kind"] == "error"));
        drop(ev);
        std::fs::remove_dir_all(&settings_path).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn failed_finish_wizard_save_keeps_previous_vault_and_wizard_open() {
        let dir = scratch("finish-rollback");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        vault
            .save(&Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                secret: "old".into(),
                ..Default::default()
            })
            .unwrap();
        engine.wizard_active = true;
        engine.wizard_paired = true;
        engine.wizard_ready = true;
        engine.wizard_id = 5;
        let settings_path = config.paths().settings_file();
        std::fs::remove_file(&settings_path).unwrap();
        std::fs::create_dir_all(&settings_path).unwrap();

        assert!(!engine
            .handle_command(Command::FinishWizard {
                tailscale_host: "peer".into(),
                tailscale_name: "iPhone".into(),
                tailscale_ip: "100.64.0.2".into(),
                secret: "9999".into(),
            })
            .await);
        assert_eq!(vault.load().unwrap().unlock_secret(), Some("old"));
        assert_eq!(config.get().tailscale_ip, "");
        assert!(!config.get().wizard_done);
        let ev = events.lock().unwrap();
        assert!(!ev.iter().any(|(n, _)| n == "wizard_done"));
        assert!(ev.iter().any(|(n, p)| n == "wizard_error" && p["wizardId"] == 5));
        drop(ev);
        std::fs::remove_dir_all(&settings_path).unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn cable_choice_usb_failure_closes_modal_and_surfaces_error() {
        let dir = scratch("cable-choice-fail");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.cable_modal_open = true;
        engine.cable_present = true;
        assert!(!engine
            .handle_command(Command::CableChoice {
                action: "usb".into(),
            })
            .await);
        assert!(!engine.cable_modal_open);
        assert!(events
            .lock()
            .unwrap()
            .iter()
            .any(|(n, p)| n == "notice" && p["kind"] == "error"));

        // A pairing owns the USB link; the delayed click must close the modal
        // too instead of leaving engine state authoritative.
        events.lock().unwrap().clear();
        engine.cable_modal_open = true;
        engine.pair_running = true;
        assert!(!engine
            .handle_command(Command::CableChoice {
                action: "usb".into(),
            })
            .await);
        assert!(!engine.cable_modal_open);
        let ev = events.lock().unwrap();
        assert!(ev.iter().all(|(n, _)| n == "cable_gone"));
        assert!(!ev.iter().any(|(n, _)| n == "connection_error"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn connect_done_failure_cleans_modal_and_stale_probe_state() {
        let dir = scratch("connect-done-fail");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        let task = tokio::spawn(async {});
        engine.state = State::Connecting { task };
        engine.connect_epoch = 4;
        engine.cable_modal_open = true;
        engine.cable_present = true;
        engine.cable_probe_running = true;
        engine
            .handle_internal(Internal::ConnectDone {
                epoch: 4,
                transport: Transport::Wifi,
                result: Err(ConnectError::transient("wifi down")),
            })
            .await;
        assert!(matches!(engine.state, State::Idle));
        assert!(!engine.cable_modal_open);
        assert!(!engine.cable_probe_running);
        let ev = events.lock().unwrap();
        assert!(ev
            .iter()
            .any(|(n, p)| n == "connection_error" && p["message"] == "wifi down"));
        assert!(!ev.iter().any(|(n, _)| n == "cable_detected"));
        drop(ev);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlock_secret_validation_accepts_empty_pin_and_password() {
        assert_eq!(validate_unlock_secret("").unwrap(), "");
        assert_eq!(validate_unlock_secret("   ").unwrap(), "");
        assert_eq!(validate_unlock_secret("1234").unwrap(), "1234");
        assert_eq!(validate_unlock_secret("12345678").unwrap(), "12345678");
        assert_eq!(validate_unlock_secret(" 1234 ").unwrap(), "1234");
        assert_eq!(validate_unlock_secret("hunter2").unwrap(), "hunter2");
        assert_eq!(validate_unlock_secret("correct horse").unwrap(), "correct horse");
        assert_eq!(validate_unlock_secret("p@ss W0rd!").unwrap(), "p@ss W0rd!");
        assert!(validate_unlock_secret("123").is_err());
        assert!(validate_unlock_secret("123456789").is_err());
        assert!(validate_unlock_secret("12\n34").is_err());
        assert!(validate_unlock_secret("pass\tword").is_err());
        // HID typing maps ASCII only; a non-ASCII secret would silently fail
        // to unlock, so reject it while the user can still fix it.
        assert!(validate_unlock_secret("pässword").is_err());
        assert!(validate_unlock_secret("密码1234").is_err());
        assert!(validate_unlock_secret("1234😀").is_err());
    }

    #[tokio::test]
    async fn set_unlock_secret_saves_single_credential_and_clears_legacy_fields() {
        let dir = scratch("set-secret");
        let (mut engine, events, _config, vault) = engine_with_recording(&dir);
        use crate::vault::Secrets;
        vault
            .save(&Secrets {
                pin: "0000".into(),
                password: "legacy".into(),
                ..Default::default()
            })
            .unwrap();
        // Invalid numeric PIN is rejected with an error notice plus an
        // explicit failed reply so the sheet can drop its pending handshake.
        assert!(!engine
            .handle_command(Command::SetUnlockSecret {
                secret: "12".into(),
            })
            .await);
        assert_eq!(vault.load().unwrap().unlock_secret(), Some("legacy"));
        {
            let ev = events.lock().unwrap();
            assert!(ev
                .iter()
                .any(|(n, p)| n == "notice" && p["kind"] == "error"));
            let rejected = ev
                .iter()
                .find(|(n, _)| n == "settings_updated")
                .expect("failed settings_updated reply");
            assert_eq!(rejected.1["ok"], false);
            assert_eq!(rejected.1["attempted"], "12");
            assert!(rejected.1.get("unlockSecret").is_none());
        }

        events.lock().unwrap().clear();
        assert!(!engine
            .handle_command(Command::SetUnlockSecret {
                secret: "hunter2".into(),
            })
            .await);
        let secrets = vault.load().unwrap();
        assert_eq!(secrets.secret, "hunter2");
        assert!(secrets.pin.is_empty());
        assert!(secrets.password.is_empty());
        assert_eq!(secrets.unlock_secret(), Some("hunter2"));
        {
            let ev = events.lock().unwrap();
            let updated = ev
                .iter()
                .find(|(n, _)| n == "settings_updated")
                .expect("settings_updated");
            assert_eq!(updated.1["hasUnlock"], true);
            assert_eq!(updated.1["unlockSecret"], "hunter2");
        }

        // Empty clears the credential and reports hasUnlock=false.
        events.lock().unwrap().clear();
        assert!(!engine
            .handle_command(Command::SetUnlockSecret {
                secret: String::new(),
            })
            .await);
        assert_eq!(vault.load().unwrap().unlock_secret(), None);
        {
            let ev = events.lock().unwrap();
            let updated = ev
                .iter()
                .find(|(n, _)| n == "settings_updated")
                .expect("settings_updated");
            assert_eq!(updated.1["hasUnlock"], false);
            assert_eq!(updated.1["unlockSecret"], "");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wizard_close_preserves_ready_when_no_prepare_is_running() {
        let dir = scratch("wizard-close-ready");
        let (mut engine, events, _config, _vault) = engine_with_recording(&dir);
        engine.wizard_ready = true;
        engine.prepare_running = false;
        engine.pair_epoch = 3;
        engine.prepare_epoch = 5;
        engine.wizard_paired = true;
        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(engine.wizard_ready, "idle ready flag survives close");
        assert!(engine.wizard_paired);
        assert_eq!(engine.pair_epoch, 3);
        assert_eq!(engine.prepare_epoch, 5);
        assert!(events.lock().unwrap().is_empty());

        // In-flight prepare/pair are invalidated and their epochs bumped.
        engine.prepare_running = true;
        engine.pair_running = true;
        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(!engine.prepare_running);
        assert!(!engine.wizard_ready);
        assert_eq!(engine.prepare_epoch, 6);
        assert!(!engine.pair_running);
        assert!(!engine.wizard_paired);
        assert_eq!(engine.pair_epoch, 4);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wizard_close_aborts_inflight_pair_and_prepare_tasks() {
        let dir = scratch("wizard-close-abort");
        let (mut engine, _events, _config, _vault) = engine_with_recording(&dir);
        let pair_ran = Arc::new(AtomicBool::new(false));
        let same_pair = pair_ran.clone();
        engine.pair_running = true;
        engine.pair_task = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            same_pair.store(true, Ordering::Relaxed);
        }));
        let prepare_ran = Arc::new(AtomicBool::new(false));
        let same_prepare = prepare_ran.clone();
        engine.prepare_running = true;
        engine.prepare_task = Some(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            same_prepare.store(true, Ordering::Relaxed);
        }));
        assert!(!engine.handle_command(Command::WizardClose).await);
        assert!(engine.pair_task.is_none());
        assert!(engine.prepare_task.is_none());
        tokio::time::sleep(Duration::from_millis(120)).await;
        assert!(!pair_ran.load(Ordering::Relaxed), "pair task was aborted");
        assert!(!prepare_ran.load(Ordering::Relaxed), "prepare task was aborted");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn startup_secret_is_empty_without_credential_and_reads_stored_secret() {
        use crate::vault::Secrets;
        let dir = scratch("startup-secret");
        let paths = crate::paths::AppPaths::from_exe_dir(dir.clone()).unwrap();
        let vault = Vault::open(paths).unwrap();
        assert_eq!(startup_secret(&vault), "");
        vault
            .save(&Secrets {
                secret: "482913".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(startup_secret(&vault), "482913");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn wizard_scoped_events_carry_wizard_id_and_finish_noops_when_closed() {
        let dir = scratch("wizard-id");
        let (mut engine, events, config, _vault) = engine_with_recording(&dir);
        assert!(!engine.wizard_active);
        // A FinishWizard that arrives after the wizard closed must not save
        // anything, but it still replies so a reserved Finish never sticks.
        assert!(!engine
            .handle_command(Command::FinishWizard {
                tailscale_host: "peer".into(),
                tailscale_name: "iPhone".into(),
                tailscale_ip: "100.64.0.2".into(),
                secret: "12".into(),
            })
            .await);
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "wizard_error");
            assert_eq!(ev[0].1["field"], "busy");
            assert_eq!(ev[0].1["wizardId"], 0);
        }
        assert!(!config.get().wizard_done);
        assert!(config.get().tailscale_ip.is_empty());
        events.lock().unwrap().clear();

        engine.on_wizard_open(42);
        assert!(engine.wizard_active);
        assert_eq!(engine.wizard_id, 42);
        assert!(!engine
            .handle_command(Command::FinishWizard {
                tailscale_host: "peer".into(),
                tailscale_name: "iPhone".into(),
                tailscale_ip: "100.64.0.2".into(),
                secret: "12".into(),
            })
            .await);
        {
            let ev = events.lock().unwrap();
            assert_eq!(ev.len(), 1);
            assert_eq!(ev[0].0, "wizard_error");
            assert_eq!(ev[0].1["wizardId"], 42);
            assert_eq!(ev[0].1["field"], "secret");
        }
        assert!(!config.get().wizard_done);
        events.lock().unwrap().clear();

        engine.record_pair_done(&paired_info());
        {
            let ev = events.lock().unwrap();
            let done = ev
                .iter()
                .find(|(n, _)| n == "pair_done")
                .expect("pair_done");
            assert_eq!(done.1["wizardId"], 42);
        }
        events.lock().unwrap().clear();

        engine.prepare_running = true;
        engine.prepare_epoch = 9;
        engine
            .handle_internal(Internal::WizardPrepareDone {
                epoch: 9,
                result: Ok(()),
            })
            .await;
        assert!(engine.wizard_ready);
        {
            let ev = events.lock().unwrap();
            let ready = ev
                .iter()
                .find(|(n, _)| n == "wizard_ready")
                .expect("wizard_ready");
            assert_eq!(ready.1["wizardId"], 42);
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn pair_clears_reconnect_timer_and_connect_refuses_while_pairing() {
        let dir = scratch("pair-reconnect-guard");
        let (mut engine, _events, config, _vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();

        engine.pair_running = true;
        engine.begin_connect();
        assert!(
            matches!(engine.state, State::Idle),
            "connect must wait for the pairing to finish"
        );
        engine.manual_connect();
        assert!(matches!(engine.state, State::Idle));
        engine.reconnect_at = None;
        engine.backoff_attempt = 0;
        engine.schedule_reconnect();
        assert!(
            engine.reconnect_at.is_none(),
            "reconnect timer must not arm while pairing"
        );
        assert_eq!(engine.backoff_attempt, 0);
        engine.pair_running = false;

        // A PairUsb that arrives while no wizard is open must be ignored and
        // must not touch the reconnect timer or start a trust prompt.
        engine.reconnect_at = Some(Instant::now() + Duration::from_secs(30));
        engine.backoff_attempt = 4;
        assert!(!engine
            .handle_command(Command::PairUsb {
                udid: Some("U1".into()),
            })
            .await);
        assert!(!engine.pair_running);
        assert_eq!(engine.pair_epoch, 0);
        assert!(engine.reconnect_at.is_some());
        assert_eq!(engine.backoff_attempt, 4);

        // With the wizard open the same command clears the timer and starts.
        assert!(!engine.handle_command(Command::WizardOpen { id: 1 }).await);
        assert!(!engine
            .handle_command(Command::PairUsb {
                udid: Some("U1".into()),
            })
            .await);
        assert!(engine.reconnect_at.is_none());
        assert_eq!(engine.backoff_attempt, 0);
        assert!(engine.pair_running);
        assert_eq!(engine.pair_epoch, 1);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn reconnect_timer_holds_while_the_wizard_is_open() {
        let dir = scratch("reconnect-wizard");
        let (mut engine, _events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();
        engine.reconnect_at = Some(Instant::now() - Duration::from_secs(1));

        engine.wizard_active = true;
        engine.manual_connect();
        assert!(matches!(engine.state, State::Idle));
        engine.tick().await;
        assert!(
            engine.reconnect_at.is_some(),
            "timer stays armed while the wizard is open"
        );
        assert!(matches!(engine.state, State::Idle));

        engine.wizard_active = false;
        engine.tick().await;
        assert!(engine.reconnect_at.is_none());
        assert!(matches!(engine.state, State::Connecting { .. }));
        if let State::Connecting { task } = engine.state {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn prepare_and_pairing_guards_block_stale_wizard_work() {
        let dir = scratch("wizard-guards");
        let (mut engine, events, config, vault) = engine_with_recording(&dir);
        config
            .update(|s| {
                s.udid = "U1".into();
                s.wizard_done = true;
            })
            .unwrap();
        vault
            .save(&crate::vault::Secrets {
                pair_record_b64: encode_b64(&[1, 2, 3]),
                rp_pairing_b64: encode_b64(&[4, 5, 6]),
                ..Default::default()
            })
            .unwrap();

        // PrepareDevice with the wizard closed is ignored (no error spam, no
        // task started).
        assert!(!engine.handle_command(Command::PrepareDevice).await);
        assert!(!engine.prepare_running);
        assert!(events.lock().unwrap().is_empty());

        // While pairing runs, a PrepareDevice click cannot start the
        // readiness gate over the half-written pairing.
        engine.wizard_active = true;
        engine.wizard_id = 3;
        engine.pair_running = true;
        assert!(!engine.handle_command(Command::PrepareDevice).await);
        assert!(!engine.prepare_running);
        assert!(events.lock().unwrap().is_empty());

        // Cable prompt/probe stay closed while pairing owns the USB link.
        engine.cable_present = true;
        engine.cable_modal_open = true;
        engine.poll_cable().await;
        assert!(!engine.cable_modal_open);
        assert_eq!(engine.cable_probe_id, 0, "no probe spawned while pairing");
        assert!(events.lock().unwrap().iter().any(|(n, _)| n == "cable_gone"));
        engine.cable_modal_open = true;
        events.lock().unwrap().clear();
        engine
            .handle_command(Command::CableChoice {
                action: "repair".into(),
            })
            .await;
        assert!(engine.cable_modal_open, "delayed choice ignored while pairing");
        assert_eq!(engine.pair_epoch, 0);

        // A new wizard instance cancels tasks left from the previous one and
        // bumps their epochs so late completions cannot land.
        let task = tokio::spawn(async {});
        engine.pair_running = false;
        engine.wizard_paired = true;
        engine.pair_epoch = 5;
        engine.pair_running = true;
        engine.prepare_running = true;
        engine.wizard_ready = true;
        engine.prepare_epoch = 8;
        engine.pair_task = Some(tokio::spawn(async {}));
        engine.prepare_task = Some(tokio::spawn(async {}));
        assert!(!engine.handle_command(Command::WizardOpen { id: 4 }).await);
        assert_eq!(engine.wizard_id, 4);
        assert_eq!(engine.pair_epoch, 6);
        assert_eq!(engine.prepare_epoch, 9);
        assert!(!engine.pair_running);
        assert!(!engine.prepare_running);
        assert!(!engine.wizard_paired);
        assert!(!engine.wizard_ready);
        assert!(engine.pair_task.is_none());
        assert!(engine.prepare_task.is_none());
        task.abort();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn remember_wifi_ip_ignores_a_stale_host_after_repair() {
        let dir = scratch("wifi-ip-stale");
        let paths = crate::paths::AppPaths::from_exe_dir(dir.clone()).unwrap();
        let config = ConfigStore::open(paths).unwrap();
        let old_host = config.get().host_id.clone();
        let ctx = ReconnectCtx {
            udid: "U1".into(),
            host_id: old_host,
            sending_host: "BENCH-PC".into(),
            rp: vec![4, 5, 6],
            pair_record: vec![1, 2, 3],
            tailscale_ip: None,
            config: config.clone(),
        };
        // Network callers must publish the human sending host, not the UUID
        // stored as host_id or the identifier embedded in the pairing file.
        assert_eq!(ctx.sending_host, "BENCH-PC");
        assert_ne!(ctx.host_id, ctx.sending_host);
        ctx.remember_wifi_ip("192.168.1.7".parse().unwrap());
        assert_eq!(config.get().wifi_ip, "192.168.1.7");

        // Re-pair swaps the host identity; a connect task from the old
        // session finishing late must not restore the old phone's IP into
        // the fresh data/ tree.
        let fresh = config.reset().unwrap();
        ctx.remember_wifi_ip("192.168.1.9".parse().unwrap());
        assert!(config.get().wifi_ip.is_empty());
        assert_eq!(config.get().host_id, fresh.host_id);

        // IPv6 addresses are never persisted as the Wi-Fi hint.
        let new_ctx = ReconnectCtx {
            host_id: fresh.host_id.clone(),
            ..ctx
        };
        new_ctx.remember_wifi_ip("fe80::1".parse().unwrap());
        assert!(config.get().wifi_ip.is_empty());
        let _ = std::fs::remove_dir_all(dir);
    }
}
