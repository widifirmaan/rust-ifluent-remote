# iFluent Remote - Remote iPhone from Windows PC

Portable Windows desktop app that mirrors and controls an iPhone from a PC over local Wi-Fi with automatic Tailscale fallback, built in Rust with a pure Win32/Liquid Glass UI and no WebView. Screen streaming, touch and keyboard input, hardware buttons, PIN unlock, and two-way text/file clipboard are packed into a single portable exe with all assets embedded.

![Rust](https://img.shields.io/badge/Rust-stable-CE422B?style=for-the-badge&logo=rust&logoColor=white)
![Windows](https://img.shields.io/badge/Windows-10%20%2F%2011-0078D6?style=for-the-badge&logo=windows&logoColor=white)
![Win32](https://img.shields.io/badge/Win32-native-5C2D91?style=for-the-badge)
![License](https://img.shields.io/badge/License-MIT-3DA639?style=for-the-badge&logo=opensourceinitiative&logoColor=white)

iFluent Remote pairs an iPhone over USB once, then reconnects wirelessly through mDNS `_remotepairing._tcp` on the local network or directly to the iPhone's Tailscale IP when the Wi-Fi is isolated. The frameless window draws only the iPhone screen and floating controls on a transparent backdrop, with draggable/resizable window edges and its own minimize and close buttons. Everything the app writes lives in `data/` beside the exe, so the folder is portable and deleting `data/` resets the app to the first-run wizard.

## Features

- **First-run Wizard (`src/app.rs`, `src/ui/wizard.rs`):** USB pairing with automatic USB scanning every 1.5 s, DDI cryptex installation from embedded assets, readiness gate for iOS 27+ and active Developer Mode, automatically hidden Developer Mode instructions once the mode is active, automatic Tailscale scanning every 6 s that lists all tailnet peers, and encrypted PIN/password storage for auto unlock.
- **Screen Streaming (`src/display.rs`, `src/hevc.rs`, `src/swdecode.rs`):** CoreDevice DisplayService plus RTP/HEVC with RTCP feedback enabled, repeated IDR requests while a keyframe is pending, adaptive rotation from `getdisplayinfo`, and software H.265 decoding straight into the layered window.
- **Touch, Keyboard, and Hardware Buttons (`src/input.rs`):** Indigo HID pointer input (tap, swipe, drag, long press), keyboard forwarding, and hardware buttons filtered per iPhone model: Home, Side/Lock, Volume +/-, Mute, Brightness +/- (with a temporary HID pulse only during active clipboard sync, never changing Auto-Lock), Siri, Action, and Camera Control.
- **Auto Unlock (`src/input.rs`):** Wake and unlock from the PC using the stored PIN/password with the Home wake, settle, click, and type sequence from `agent-iphone`.
- **Seamless Clipboard (`src/clipboard.rs`, `src/pasteboard.rs`):** Two-way text and file sync over the CoreDevice pasteboard service with SHA-256 verification, byte-based progress bars, and cancel. iPhone to PC streams files up to 1 GiB without hardcoded file types; PC to iPhone publishes single files up to 32 MiB inline under their concrete UTI, rejecting larger files, multi-file, empty, or unknown types with a notice.
- **Connection Handling (`src/device/network.rs`, `src/device/tailscale.rs`):** Local Wi-Fi via cached IP, multicast mDNS, unicast QU mDNS, a `/24` lockdown scan, and RPPairing/lockdown tunnel fallbacks, with direct-IP Tailscale fallback, USB Wi-Fi wake, cable-plugged modal offering USB re-pair or continue over cable, and a "Switching Connection" overlay while the tunnel reconnects. Embedded `tailscale.exe` is unpacked under `data/tools/`.
- **Automatic Dependencies (`src/deps.rs`):** Missing Apple Mobile Device Support and Tailscale are installed through elevated winget; a declined UAC prompt is retried every 2 seconds until approved.
- **Portable Storage (`src/paths.rs`, `src/vault.rs`):** Single exe, no installer. Pairing records, settings, logs, caches, clipboard files, and XChaCha20-Poly1305 sealed secrets stay under `data/`; `TEMP`/`TMP` are redirected to `data/tmp`.

## Tech Stack

| Layer | Technology | Role |
| :--- | :--- | :--- |
| **Language** | Rust 2021 (GNU toolchain) | Whole application |
| **Win32 Shell** | `windows-sys` 0.101 | Frameless layered window, timers, clipboard, input, GDI blit |
| **Rendering** | `tiny-skia` 0.11, `cosmic-text` 0.12, `fontdb` 0.16 | In-process Liquid Glass pixmaps, text shaping, embedded icons |
| **iPhone Link** | `idevice` 0.1.69, `jktcp` 0.1.8 (vendored patch) | USB pairing, RemoteXPC tunnel, display stream, Indigo HID, pasteboard |
| **Media** | `rust_h265` 0.5, `flate2` 1.2 | HEVC software decoding and stream offer compression |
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

   Connect the iPhone by USB, trust the PC, pick the iPhone that appears automatically, enable Developer Mode if asked, select the iPhone's Tailscale peer, then enter the PIN and password for auto unlock. Pairing data and secrets are saved under `data\` beside the exe.

The app reads and writes only `data\` next to the executable. Copy the exe and `data\` folder together to move the setup to another PC; delete `data\` to reset to the wizard. Runtime logs go to `data\logs\ifluent-remote.log`.

## Author

**Widi Firmansyah** - [widifirmaan.web.id](https://widifirmaan.web.id)
