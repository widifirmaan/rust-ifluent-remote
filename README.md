# iFluent Remote - Remote iPhone from Windows PC

Portable Windows desktop app that mirrors and controls an iPhone from a PC over USB, local Wi-Fi with automatic Tailscale fallback, built in Rust with a pure Win32/Liquid Glass UI and no WebView. Screen streaming (720p-cap tier), touch and keyboard input, shortcut chords, model-filtered hardware buttons, single PIN/password auto unlock and startup automation, always-on two-way text/file clipboard, audio forwarding over the same transport, drag-in file upload, and iOS-style in-screen alerts are packed into a single portable exe with all assets embedded.

![Rust](https://img.shields.io/badge/Rust-stable-CE422B?style=for-the-badge&logo=rust&logoColor=white)
![Windows](https://img.shields.io/badge/Windows-10%20%2F%2011-0078D6?style=for-the-badge&logo=windows&logoColor=white)
![Win32](https://img.shields.io/badge/Win32-native-5C2D91?style=for-the-badge)
![License](https://img.shields.io/badge/License-MIT-3DA639?style=for-the-badge&logo=opensourceinitiative&logoColor=white)

iFluent Remote pairs an iPhone over USB once, then reconnects over the highest-priority available transport: USB cable (`USB` is tried alone while attached), local Wi-Fi through mDNS `_remotepairing._tcp` / cached IP / unicast QU / `/24` lockdown scan, then the iPhone's Tailscale IP when configured. The frameless window draws only the iPhone screen and floating controls on a transparent backdrop, uses its own close/minimize controls, and keeps the screen aspect-locked (2:3 start, full work-area height, taskbar/dock untouched) while resizing. Everything the app writes lives in `data/` beside the exe, so the folder is portable and deleting `data/` resets the app to the first-run wizard.

## Features

- **First-run Wizard (`src/app.rs`, `src/ui/wizard.rs`):** iOS 27-style glass onboarding centered inside the phone stage. USB pairing with automatic USB scanning every 1.5 s, one lockdown Pair request while the Trust prompt is pending (with the active session stopped first), DDI cryptex installation from embedded assets, readiness gate for iOS 27+ and active Developer Mode, automatically hidden Developer Mode instructions once the mode is active, automatic Tailscale scanning every 6 s listing all tailnet peers, and one unlock credential field (4-8 digit PIN or full password; empty means no password) sealed in `data/secrets.enc`.
- **Device-aware Stage (`src/specs.rs`, `src/ui/render.rs`):** Stage size follows the attached device's physical diagonal in inches (`DESIGN_PX_PER_INCH = 272`) and the live frame aspect; corner radius comes from the model's own corner ratio, clipped to the real rounded stage. Built-in specs cover iPhone/iPad families through iPhone 18 Pro, iPhone 18 Pro Max, and iPhone Duo (no base iPhone 18 identifier exists in Apple's lineup/dataset; unknown models fall back to a 6.1" iPhone spec). Every stage layer (video, wizard, cable prompt, settings, confirm dialog, masks, hit rects) shares an integer pixel rectangle so rounded edges stay clean without black bars.
- **Screen Streaming (`src/display.rs`, `src/hevc.rs`, `src/swdecode.rs`):** CoreDevice DisplayService plus RTP/HEVC with RTCP feedback enabled, repeated IDR requests while a keyframe is pending, adaptive rotation from `getdisplayinfo`, and software H.265 decoding straight into the layered window, capped to a 720p tier (`MAX_OUTPUT_SIDE = 1280` on the longest side after rotation).
- **Touch, Keyboard, and Hardware Buttons (`src/input.rs`):** Indigo HID pointer input (tap, swipe, drag, long press), keyboard forwarding, modifier chords (Ctrl/Win+A/C/V and similar), and hardware buttons filtered per iPhone model: Home, Side/Lock, Volume +/-, Mute, Brightness +/- (with a temporary Indigo keep-awake pulse only during active clipboard sync; Auto-Lock is never changed), Siri, Action, and Camera Control.
- **Auto Unlock, Startup Automation, and Safe Stop (`src/input.rs`, `src/app.rs`):** On launch with a paired device the app auto-connects, unlocks the iPhone (Home wake, settle, click, type credential, Return), lowers brightness and volume through 16 bounded decrement presses each, and forwards audio. Resuming a paused stream auto-unlocks again. Pause, idle timeout, disconnect, and close clear keep-awake, then send Lock (best effort, bounded by timeouts); close runs ordered teardown within a 15 s grace period. Unlock no longer emits success or missing-secret notices; "Lanjutkan Stream" resumes the stream and auto-unlocks again with the stored credential (wake/click only when empty).
- **Frame-still Screen Timeout (`src/app.rs`, `src/video.rs`):** The idle timer follows actual screen content changes, not PC input or raw frame count: `VideoBus` samples a coarse 32x64 RGB grid outside the top status-bar band, so duplicate frames, codec noise, and clock/battery ticks never reset the countdown while typing, scrolling, taps, and video keep the stream alive. A still screen times out even while the pointer is active; a running clipboard transfer extends the keep-awake window. `0` means always on; default is 60 s. Any timeout change restarts the countdown.
- **Always-on Clipboard (`src/clipboard.rs`, `src/pasteboard.rs`):** No clipboard toggle; sync starts with every live session (there is no switch button or command). Two-way text and file sync over the CoreDevice pasteboard service with SHA-256 verification, byte-based progress bars, and cancel. iPhone to PC streams files up to 1 GiB without hardcoded file types; PC to iPhone publishes a single file up to 32 MiB inline under its concrete UTI, rejecting larger files, multi-file, empty, or unknown types with a notice.
- **Drag-in Upload (`src/files.rs`):** Dropping files from Windows Explorer onto the window streams them through CoreDevice FileService (`ProposeFile`/`FileData` <= 500 B inline, `ProposeEmptyFile`, 256 KiB chunks, 1 GiB per-file cap) into the `iFluent` folder in the Temporary domain. The folder is created with explicit `0o755` mode and repaired to `mobile:mobile` ownership when needed (`CreateDirectory`/`SetAttributes`/`GetAttributes`), matching the reference FileService wire behavior. Batches are isolated by upload id, duplicate concurrent batches are rejected until finished/cancelled, cancel settles the card immediately, and stale events/notices from earlier batches are dropped. Platform limit: iOS does not expose the Temporary domain in Files "On My iPhone" without a companion FileProvider app.
- **Audio Forwarding (`src/audio.rs`, `src/display.rs`):** AAC-ELD RTP audio shares the same session and transport as video (USB, local Wi-Fi, or Tailscale; no Bluetooth), decoded with `rusty_aac` and played through WASAPI shared polling on the default render device.
- **Connection Handling (`src/device/network.rs`, `src/device/tailscale.rs`, `src/app.rs`):** USB -> local Wi-Fi -> Tailscale priority, cached IP, multicast and unicast QU mDNS, a `/24` lockdown scan, RPPairing/lockdown tunnel fallbacks, USB Wi-Fi wake, and a "Switching Connection" overlay while reconnecting. Cable prompts use an async USB probe guarded by cable epoch, session generation, settings, and transport; wizard activity suppresses the prompt and closes stale ones. Plugging the cable offers "Lanjut via kabel" or "Re-pair"; re-pair asks yes/no in an in-stage confirm dialog, then wipes `data/` and restarts the wizard.
- **Window and Floating UI (`src/ui/`):** Transparent backdrop, top drag handle, own Close-before-Minimize controls, aspect-locked resize from all edges/corners, maximize fits work-area height and restore returns the prior rect. The side rail is top-aligned to the stage with half the previous gap (portrait 21, landscape 26). Controls (unlock, hardware buttons, brightness) are enabled only while connected with a running stream and no settings/cable/wizard/confirm modal; settings stay enabled unless cable/wizard/confirm is open. Settings and modals render in the center of the phone stage; iOS-style in-screen alerts stack newest first (max 3). Settings holds 5 rows: Re-pair, Tailscale, inline PIN/Password field, screen timeout, and a CTA that reads "Simpan" when the credential field changed or "Selesai" otherwise; closing the sheet with a dirty field saves it, clean closes locally.
- **Automatic Dependencies (`src/deps.rs`):** Missing Apple Mobile Device Support and Tailscale are installed through elevated winget; a declined UAC prompt is retried every 2 seconds until approved.
- **Portable Storage (`src/paths.rs`, `src/vault.rs`):** Single exe, no installer. Pairing records, settings, logs, caches, clipboard files, and XChaCha20-Poly1305 sealed secrets stay under `data/`; `TEMP`/`TMP` are redirected to `data/tmp`.

## Tech Stack

| Layer | Technology | Role |
| :--- | :--- | :--- |
| **Language** | Rust 2021 (GNU toolchain) | Whole application |
| **Win32 Shell** | `windows-sys` 0.101 | Frameless layered window, timers, clipboard, input, drag-drop, GDI blit |
| **Rendering** | `tiny-skia` 0.11, `cosmic-text` 0.12, `fontdb` 0.16 | In-process Liquid Glass pixmaps, text shaping, embedded icons |
| **iPhone Link** | `idevice` 0.1.69, `jktcp` 0.1.8 (vendored patch) | USB pairing, RemoteXPC tunnel, display stream, Indigo HID, pasteboard, FileService |
| **Media** | `rust_h265` 0.5, `rusty_aac` 2.3.1, `wasapi` 0.29, `flate2` 1.2 | HEVC software decoding, AAC-ELD audio decode, WASAPI playback, offer compression |
| **Network & Security** | `mdns-sd` 0.23, `tokio` 1.55, `chacha20poly1305` 0.10, `sha2` 0.10 | Wi-Fi discovery, async I/O, secret vault, transfer integrity |
| **Embedded Assets** | `include_bytes!` | Tailscale CLI (`src/vendor/tailscale.exe`) and DDI `27C47` (`src/vendor/ddi/`) |
| **Build** | Cargo release profile (`lto = "thin"`, `strip`, `panic = "abort"`) | Portable x64 executable |

## Download

- **Release:** [iFluent Remote v1.1.0](https://github.com/widifirmaan/rust-ifluent-remote/releases/tag/v1.1.0) - portable Windows x64 exe attached to the release.

## Local Setup

### Prerequisites

- Windows 10 or 11 (x64)
- Rust with the GNU toolchain the releases use:

  ```powershell
  rustup default stable-x86_64-pc-windows-gnu
  ```

- iPhone on iOS 27+ with Developer Mode enabled
- Apple Mobile Device driver (for USB pairing) and Tailscale installed and logged in on both PC and iPhone (for the fallback route)

### Quick Start

1. **Clone and build**

   ```powershell
   git clone https://github.com/widifirmaan/rust-ifluent-remote.git
   cd rust-ifluent-remote
   cargo build --release
   ```

2. **Run the app**

   ```powershell
   .\target\release\ifluent-remote.exe
   ```

3. **Complete the wizard**

   Connect the iPhone by USB, trust the PC, pick the iPhone that appears automatically, enable Developer Mode if asked, select the iPhone's Tailscale peer, then enter one unlock credential (4-8 digit PIN or full password; leave empty for no password). Pairing data and secrets are saved under `data\` beside the exe.

   To exercise the wizard/connect fallback as if Tailscale were logged out on this PC without touching the real service or triggering Tailscale installation, launch with `--no-tail` (the typo `---no-tail` is also accepted). USB and local Wi-Fi transports continue to work normally.

### Checks

```powershell
cargo test --release
cargo clippy --all-targets -- -D warnings
```

The app reads and writes only `data\` next to the executable. Copy the exe and `data\` folder together to move the setup to another PC; delete `data\` to reset to the wizard. Runtime logs go to `data\logs\ifluent-remote.log`. Current verified offline suite: 336 tests passed.

## Platform Limits

- **Drag-out from the iPhone screen to Explorer:** not possible through exposed APIs; the display stream yields pixels and HID only sends input, with no UIKit drag session or file grab. Copy on the iPhone to sync files through the 1 GiB clipboard path instead.
- **Uploaded `iFluent` folder in Files:** files land in CoreDevice's `Temporary/iFluent`; iOS does not show that domain in Files "On My iPhone" without a companion FileProvider app.
- **PC -> iPhone clipboard above 32 MiB or multi-file:** rejected with a notice (iOS inline pasteboard limit); single files up to 32 MiB pass under their concrete UTI.
- **Physical validation backlog:** real speaker audio, drag-in Explorer drop/UAC deps path, startup automation/lock-on-close, cable-vs-Wi-Fi reconnect evidence, hardware buttons on newer models, full 1 GiB transfer, and frame-still/timeout behavior on a live iPhone still need hardware verification. Details and offline evidence are in `AUDIT.md`.

## Author

**Widi Firmansyah** - [widifirmaan.web.id](https://widifirmaan.web.id)
