# iFluent Remote — audit dan status verifikasi

Dokumen ini mencatat arsitektur final, keputusan implementasi, sumber referensi,
bukti yang sudah dijalankan, dan batas platform yang tersisa. Hanya yang benar-
benar dijalankan pada iPhone fisik (`Widew`, iPhone 15 / `iPhone15,5`, iOS 27.2
`24B119`, UDID `00008120-0018748A0CC3601E`) yang dicatat sebagai bukti live.
Item milestone yang ditambahkan setelah sesi iPhone terakhir (commit `dcf4f17`
sampai `5688c0a`) diverifikasi offline lewat unit test, `cargo clippy`, dan
`cargo build --release`; validasi di perangkat menunggu iPhone tersambung.

## Arsitektur final

- **Pure Rust UI, tanpa WebView/browser/IPC.** `src/ui/` adalah shell Win32
  frameless (`WS_POPUP` + `WS_EX_LAYERED` + `UpdateLayeredWindow`) yang melukis
  RGBA pixmap in-process memakai `tiny-skia`, `cosmic-text`, `fontdb`.
  Renderer: `src/ui/{state,text,icons,paint,render,widgets,wizard}.rs`.
- **Engine terpisah dari windowing.** `src/app.rs` menerima `Command` dari UI dan
  mengirim event lewat callback `Emit`; tidak menyentuh API window.
- **Stream layar.** `src/display.rs` memakai CoreDevice DisplayService + RTP/HEVC
  (`src/hevc.rs`, dekompresi `rust_h265` di `src/swdecode.rs`), output RGBA ke
  `VideoBus` (`src/video.rs`) dengan rotasi dari `getdisplayinfo`. Render dibatasi
  ke tier 720p (`swdecode::MAX_OUTPUT_SIDE = 1280`, lihat §10).
- **Audio.** Sesi audio yang sama dengan display (`build_screen_audio_offer`,
  `build_start_audio_parameters`), RTP audio ke UDP lokal, decode AAC-ELD
  (`src/audio.rs`, `rusty_aac`), output WASAPI shared polling. Lihat §15.
- **Input.** `src/input.rs`: Indigo HID untuk pointer, keyboard (termasuk modifier
  chord, §13), tombol hardware, unlock, dan startup automation (§16);
  `src/app.rs` menjalankan worker HID dengan backoff reconnect.
- **Clipboard.** `src/clipboard.rs` + `src/pasteboard.rs`: teks dua arah dan file
  lewat `com.apple.coredevice.pasteboardservice`.
  - Device -> PC: protokol pasteboard promise (polling `PULL allPromised`,
    deskripsi file `thresholdData`, stream `PULL thresholdData` terpisah dengan
    cek change ID sebelum/sesudah, fallback `public.file-url` lewat FileService
    Temporary, teks secondary dengan deadline 15 s). File di-stream ke
    `data/clipboard/incoming-*` dengan SHA-256, progress per 200 ms, bisa
    dibatalkan, batas 1 GiB (`files::MAX_FILE_SIZE`).
  - PC -> iPhone: **hanya inline** untuk satu file host sampai 32 MiB. Bytes
    dikirim sebagai satu item pasteboard di bawah UTI konkret
    (`inline_set_request`), lalu daftar pasteboard diverifikasi dan payload
    <= 1 MiB dibaca ulang untuk dicocokkan SHA-256-nya. iOS menamai file dari
    UTI display name (CopiaGo README: "iOS may rename it"); nama asli tidak
    dipertahankan pasteboard. File > 32 MiB, multi-file, file kosong, dan UTI
    tidak dikenal (`public.data`) ditolak dengan notice, bukan dianggap synced.
- **Upload file (drag-in).** `src/files.rs`: CoreDevice FileService streaming
  (`ProposeFile` / `FileData` inline <= 500 B / `ProposeEmptyFile` / header
  `rwb!FILE` 40 byte / chunk 256 KiB / cap 1 GiB / cancel) ke domain
  `Temporary` di `iFluent/`. Dipicu drag file Windows ke window (§11).
- **Koneksi.** `src/device/usb.rs` (pairing + USB tunnel/CDTunnel + wake Wi-Fi
  lewat USB), `network.rs` (cached IP Wi-Fi, mDNS multicast, unicast QU
  `_remotepairing._tcp.local.`, scan `/24` port 62078, RPPairing lalu fallback
  lockdown `RemotePairingLockdownService`/`CoreDeviceProxy`, fallback Tailscale
  ke IP langsung), `ddi.rs` (DDI tertanam), `tailscale.rs` (CLI tertanam).
  Urutan transport mengikuti `connect_plan` (§14).
  Reconnect mengirim `media_state` dengan reason `reconnecting` saat tunnel
  putus/stall; overlay menampilkan judul "Switching Connection" dengan orb
  berputar untuk `reconnecting`/`stalled` dan phase `reconnecting`.
- **Dependensi sistem.** `src/deps.rs` memasang Apple Mobile Device Support dan
  Tailscale lewat winget saat launch bila belum siap (§12).
- **Penyimpanan.** `src/paths.rs`: seluruh state di `<exe>/data/`
  (`settings.json`, `key.bin`, `secrets.enc`, `logs/`, `clipboard/`, `tmp/`,
  `tools/`, `ddi/`). `src/main.rs` mengalihkan `TEMP`/`TMP` ke `data/tmp`.
  Rahasia disegel XChaCha20-Poly1305 di `src/vault.rs`. `tailscale.exe` dan aset
  DDI `27C47` tertanam di exe lewat `include_bytes!`. `AppPaths::wipe_data()`
  menghapus seluruh isi `data/` untuk re-pair (§17).

## Sumber referensi

- `reference/pymobiledevice3/pymobiledevice3/remote/core_device/`:
  `screen_stream.py`, `vnc_server.py`, `hevc_av.py`, `media_stream_offer.py`,
  `MOTION_TEAR_FINDINGS.md`, `hid_service.py`, `pasteboard_service.py`,
  `file_service.py`, `device_info.py`, `cryptexd.py`, `aac_eld.py`,
  `audio_player.py`, `rtp.py`.
- `reference/idevice/` (`services/core_device/hid.rs`, `tools/src/hid.rs`,
  `core_device` negotiation/display).
- `reference/agent-iphone/`:
  `crates/agent-iphone-core/src/unlock.rs` (urutan/timing unlock),
  `crates/agent-iphone-protocol/src/{hid_keys.rs,pasteboard_pool.rs}`,
  `docs/lifecycle-and-keep-awake.md` (keep-awake Indigo).
- `reference/go-ios/ios/hid/button.go` (hold Lock 250 ms),
  `ios/fileservice/{fileservice.go,datatransfer.go}` (wire FileService).
- `reference/CopiaGo/crates/copiago-device/src/pasteboard/` (`pasteboard.rs`,
  `content.rs`, `content/text.rs`, `file_offer.rs`, `file_transfer.rs`,
  `file_receive.rs`), `copiago-core/src/clip.rs` (`MAX_OUTBOUND_BYTES`,
  UTI/ekstensi), `docs/qa/large-file-transfer.md`.
- `reference/iDock/crates/idock-ios/src/file_bridge/` (`mod.rs`, `export.rs`,
  `upload.rs`, `apps.rs`) — pembanding: upload ke `/Documents` app via House
  Arrest dan export `/DCIM` via AFC; keduanya butuh layanan yang tidak diekspos
  CoreDevice ke Files "On My iPhone" dari PC (lihat Batas platform).
- `aryansbtloe/apple-device-screen-specs` (`data/devices.min.json`) untuk
  inci/resolusi/radius tiap product type, cross-check dengan
  `reference/CopiaGo/.../device_info.rs`, ios-resolution.com, DeviceKit.
- `reference/ui-rules/*.png` untuk tampilan. `LOOP.md` untuk spesifikasi.
  Figma `100--Apple-iOS-27-Screens--Community-` sebagai acuan bahasa visual
  wizard (tidak bisa diakses langsung dari build; gaya hero/glass diturunkan
  dari aturan `ui-rules` dan screenshot iOS 27).

## Keputusan dan bukti terverifikasi

### 1. Stream layar tidak beku saat frame delta hilang
- Akar masalah dari `MOTION_TEAR_FINDINGS.md`: offer video bawaan mengirim
  `VideoSettings.allowRTCPFB = 0`, sehingga perangkat mengabaikan FIR.
- Perbaikan `src/display.rs`: `build_video_offer` sendiri dengan
  `allowRTCPFB = 1`; permintaan IDR diulang tiap `IDR_MIN_INTERVAL` (700 ms)
  selama `needs_key`; `RESYNC_TIMEOUT` 10 s memutus loop RTP agar watchdog
  memulai ulang stream. Test `video_offer_enables_rtcp_feedback`.
- Live: delta drop -> `requesting IDR` -> `keyframe accepted` ~52–57 ms.

### 2. Tombol hardware dan filter kemampuan model
- Pemetaan di `src/input.rs` (`BUTTONS`): Home `0x0C:0x40` 150 ms, Lock
  `0x0C:0x30` 250 ms, Volume `0x0C:0xE9/0xEA` 80 ms, Mute `0x0C:0xE2` 80 ms,
  Brightness `0x0C:0x6F/0x70` 80 ms, Siri `0x0C:0xCF` 1200 ms, Action
  `0x0B:0x2D` 120 ms, Camera Control `0xFF00:0x66` 100 ms.
- **Lock 250 ms** mengikuti `reference/go-ios/ios/hid/button.go`; 400 ms
  terdaftar sebagai long press di iPhone 15 fisik dan membuka Siri, jadi
  diturunkan ke 250 ms dan live-verified tidak lagi memicu Siri.
- Action ada di `iPhone16,1/2` (15 Pro/Pro Max) dan major >= 17 (termasuk
  16e/17e). Camera Control ada di major >= 17 kecuali `iPhone17,5` (16e) dan
  `iPhone18,5` (17e); iPhone Air (`iPhone18,4`) punya keduanya. Model tak
  dikenal menyembunyikan keduanya. `buttons_for` dipakai di `emit_init` dan
  `wizard_done`; rail UI memfilter dari daftar itu. Terverifikasi live pada
  `iPhone15,5`: 8 tombol, Action/Camera tersembunyi.
- Mute memakai `0x0C:0xE2` (dua referensi: `pymobiledevice3` dan `idevice`);
  `go-ios` `0x0B:0x2E` adalah posisi ring/silent switch, bukan press.

### 3. Unlock dari PC
- Urutan `src/input.rs` mengikuti `reference/agent-iphone/crates/agent-iphone-core/src/unlock.rs`:
  Home 300 ms (wake) -> settle 1200 ms -> Home 150 ms (klik yang memunculkan
  authentication sheet) -> settle 800 ms -> ketik PIN -> Return.
- Live: wake/unlock dari PC berhasil pada iPhone fisik; PIN/password tersimpan
  terenkripsi di `data/secrets.enc`, tidak pernah di log atau argumen proses.

### 4. Clipboard keep-awake (deviasi tercatat)
- `LOOP.md` baris 70 melarang keep-awake/input palsu secara umum. Untuk
  transfer clipboard yang sedang aktif saja, `src/app.rs` (`SyncAwake`) memakai
  pulse Indigo HID `0x0C:0x00` (Consumer usage 0x00) setiap 12 s selama
  maksimal 30 s sejak aktivitas sync terakhir, dengan retry 5 s bila gagal.
  Sumber: `agent-iphone` `hid_keys.rs` `INDIGO_KEEP_AWAKE_USAGE_*` dan
  `docs/lifecycle-and-keep-awake.md` — pulse ini mereset backlight idle timer
  SpringBoard tanpa mengubah Auto-Lock dan tanpa input palsu.
- Pulse berhenti otomatis saat `SyncAwake` kedaluwarsa; tidak dipakai di luar
  sync. Auto-Lock iPhone tidak pernah diubah; idle timer stream tetap berjalan.
  Sejak §18, stop prosedur juga mengirim Lock dan membersihkan `SyncAwake`.
- Live: log pulse muncul selama transfer dan berhenti setelahnya.

### 5. Clipboard: wrapper cap, arah, dan batas
- Akar masalah file besar Device -> PC: `receive_reply` di
  `reference/CopiaGo/crates/copiago-device/src/pasteboard/file_transfer.rs`
  mengizinkan body wrapper sebesar `expected.unwrap_or(MAX) + metadata`, bukan
  hanya ukuran file, karena iOS dapat menginline seluruh file plus metadata
  dalam satu wrapper. `file_wrapper_cap(expected)` di `src/pasteboard.rs`
  mencerminkan hal itu (`expected.unwrap_or(MAX_FILE_SIZE) +
  MAX_METADATA_BODY`); payload tetap dicek terhadap batas 1 GiB. Test
  `file_wrapper_cap_tracks_offer_with_metadata_and_one_gib_ceiling`.
- Live sebelumnya: transfer 261.248.400 B `nascar_rumble.bin` PC -> iPhone lalu
  kembali iPhone -> PC, SHA-256 cocok; clipboard teks dua arah, PDF, PNG;
  keep-awake pulse; idle timeout dan resume. Teks/file/PDF/PNG PC -> iPhone
  kini lewat jalur inline 32 MiB.
- Batas platform yang terbukti:
  - True 1 GB iPhone -> PC tidak bisa diuji sekarang karena file terbesar di
    perangkat adalah `nascar_rumble.bin` (261.248.400 B). Kode menerima hingga
    `MAX_FILE_SIZE` = 1 GiB; log uji 1 GB lama berasal dari jalur yang sudah
    dihapus dan tidak mencatat SHA-256, jadi tidak diklaim sebagai bukti.
  - PC -> iPhone di atas 32 MiB tidak mungkin lewat pasteboard manual: iOS
    membatasi inline paste di `MAX_OUTBOUND_BYTES` (32 MiB) dan FileService
    CoreDevice hanya Temporary, yang tidak bisa di-paste Files. Aplikasi
    menolak dengan notice, bukan fitur palsu.
- Tidak ada daftar ekstensi yang di-hardcode untuk menerima file device -> PC;
  UTI PC -> iPhone dipetakan lewat `uti_for_extension` dan UTI tak dikenal
  ditolak eksplisit.

### 6. Idle timeout / layar tidak dibuat always-on
- `IDLE_OPTIONS_SECONDS = [0, 60, 120, 300, 600, 900, 1800, 3600]`, default 60
  (`DEFAULT_IDLE_SECONDS`). Nilai `0` berarti "always on" untuk sesi stream:
  stream tidak auto-stop karena idle. Nilai > 0 menghentikan stream + HID
  setelah tidak ada input host selama durasi itu; `resume` memulai lagi. Tidak
  ada perubahan Auto-Lock atau keep-awake di luar sync.
- Live: preset idle timeout dan auto-stop/resume terverifikasi; `0` tidak
  menghentikan stream.

### 7. Wizard, auto-scan, Developer Mode, Tailscale
- Wizard langkah 1 memindai USB otomatis tiap 1500 ms; langkah 3 memindai
  Tailscale otomatis tiap 6000 ms. Maksimal satu permintaan per daftar yang
  in-flight (`usb_scan_pending`/`ts_scan_pending`); tidak ada tombol/link scan
  manual. Timer shell tetap hidup selama wizard di langkah 1 atau 3
  (`needs_scan_timer`).
- `developer_mode: Option<bool>` diisi dari `pair_done.developerMode` (dibaca
  lewat lockdown sebelum pairing); `wizard_ready` juga memaksa `Some(true)`.
  `developer_guide_visible()` menyembunyikan instruksi Developer Mode bila
  `wizard_ready || developer_mode == Some(true)`.
- `tailscale::list_devices` mengembalikan **semua** peer (tanpa filter OS),
  memilih IPv4 lalu fallback IPv6, melewati peer tanpa IP valid, urut online
  dulu lalu hostname. Test: `lists_every_peer_and_prefers_ipv4_online_first`,
  `reports_when_tailnet_has_no_peers`, `tolerates_missing_ipv4_peer`.
- Test UI: `wizard_polls_usb_and_tailscale_on_its_own`,
  `developer_guide_hides_once_mode_is_active`.
- Live pada salinan bersih `target/fresh-check` (PID 3408, tanpa `data/` lama):
  pengguna menyelesaikan wizard penuh. iPhone muncul otomatis di langkah 1,
  petunjuk Developer Mode tidak tampil saat aktif, semua perangkat Tailscale
  tampil; `settings.json` menyimpan `wizard_done: true`, `Widew`,
  `iPhone15,5`, `widi-iphone.parore-bushi.ts.net` / `100.83.41.24`; log
  `media stream up` 07:46:22Z. Log selama auto-scan pra-pairing mencatat
  `DeveloperModeStatus tidak terbaca: this request was prohibited` (sesi
  lockdown belum ada sebelum pairing); wizard tetap selesai.

### 8. UI transparan dan kontrol window
- Backdrop transparan: hanya layar iPhone dan tombol floating yang digambar;
  tidak ada panel latar tambahan. Drag handle atas paling atas (`DragWindow`),
  window dapat digeser/di-resize/minimize/close lewat kontrol sendiri. Tidak
  ada shadow di sekitar elemen floating. Test
  `transparent_backdrop_and_top_drag_handle`.

### 9. Pairing, cancel, dan error state (live)
- Pairing USB, `pair_progress`, `wizard_prepare` progress, DDI prepare,
  `wizard_ready`, `wizard_error` per field (pin/password/tailscaleIp/field
  pairing), dan `pair_error` terverifikasi live pada sesi iPhone sebelumnya.
- `Re-pair` di modal kabel memanggil `wipe_and_restart_wizard` (§17); audit race
  pairing/re-pair ada di §19.

### 10. Stage device dinamis, radius sesuai model, dan render 720p
- `src/specs.rs`: tabel 171 product type (`iPhone10,1` sampai seri 18/Pro/Pro
  Max/Plus/mini/Air/16e/17e dan iPad, termasuk `iPhone19,x` yang belum punya
  radius baku; fallback iPhone 6.1" 1179x2556 radius 55/393, iPad 11" 1640x2360
  radius 18/820). `DeviceSpec { name, inches, width_px, height_px, radius_pt,
  point_width, tablet }`, `aspect()`, `corner_ratio() = radius_pt / point_width`.
  Sumber angka: `aryansbtloe/apple-device-screen-specs`, cross-check
  `CopiaGo/device_info.rs`, ios-resolution.com, DeviceKit.
- `src/ui/render.rs::geometry(vw, vh, spec, frame_aspect)`: diagonal fisik
  (`spec.inches * DESIGN_PX_PER_INCH = 272`) menentukan tinggi/lebar stage di
  dalam `AREA_PORTRAIT (192,108,786,1704)` atau `AREA_LANDSCAPE (80,140,2160,1640)`,
  di-clamp `fit = min(aw/w, ah/h, 1.0)` lalu dipusatkan; radius stage =
  `spec.corner_ratio() * min(w, h)`. Mode landscape mengikuti aspect frame
  stream. Test `geometry_scales_with_attached_device_inches_and_radius`,
  `specs::lookup`/`corner_ratio` untuk iPhone/iPad/SE/Pro Max/unknown.
- Rail tombol samping mulai dari `geo.stage_y` (top-aligned), x tetap 1020
  portrait / 2292 landscape.
- Render 720p: `swdecode::MAX_OUTPUT_SIDE = 1280` membatasi sisi terpanjang
  frame hasil decode/rotate (`scaled_dims`, round-half-up) sebelum diserahkan ke
  UI; perangkat tetap meng-encode resolusi native. Test `scaled_dims` dan
  geometry 720p. Validasi beban GPU/CPU nyata menunggu iPhone.

### 11. Drag-in file Windows -> iPhone (domain Temporary iFluent)
- Win32 `DragAcceptFiles` + `WM_DROPFILES` di `src/ui/mod.rs` membaca path
  file dan mengirim `Command::UploadFiles { paths }`.
- `src/app.rs::start_upload` menjalankan upload per file lewat `src/files.rs`
  dan mengirim event `"upload"` (state/progress/bytes/error) ke UI; UI memetakan
  ke kartu clipboard + toast.
- `src/files.rs` mengikuti wire `pymobiledevice3/remote/core_device/file_service.py`
  dan `go-ios/ios/fileservice`: RemoteXPC `com.apple.coredevice.fileservice.control`
  + TCP `com.apple.coredevice.fileservice.data`, satu `CreateSession` untuk
  domain `Temporary`, `ProposeFile` (file <= 500 B sebagai `FileData` inline,
  0 B lewat `ProposeEmptyFile`, selain itu header 40 byte `rwb!FILE` + stream
  256 KiB), konfirmasi 32 byte, cap 1 GiB dicek sebelum dialokasikan/ditulis,
  cancel flag dicek tiap chunk, progress per 200 ms. Path remote `iFluent/<nama>`.
- **Batas**: domain `Temporary` adalah satu-satunya yang bisa dibuka CoreDevice
  FileService dari PC tanpa app khusus. iOS tidak menampilkan domain ini di
  aplikasi Files "On My iPhone"; folder `iFluent` di Files lokal butuh container
  app/FileProvider yang tidak diekspos. Referensi `iDock` menulis ke
  `/Documents` app lewat House Arrest (XF/Apple File Conduit) dan membaca
  `/DCIM` lewat AFC; `CopiaGo` menegaskan Files tidak bisa menempelkan
  `public.file-url` ke file staged Temporary. Jadi file benar-benar tersimpan di
  perangkat dan bisa diambil lewat FileService/clipboard, tetapi tidak muncul
  sebagai folder `iFluent` milik user di Files. Ini dicatat sebagai batas
  platform, bukan fitur palsu. Upload ke `iFluent` di Files tetap butuh app
  pendamping iOS yang mendaftarkan FileProvider (belum ada).
- Test offline: `files.rs` (header/inline/empty/chunk/cap/cancel) dan validasi
  path UI; upload nyata ke iPhone belum dijalankan.

### 12. Auto-install dependensi saat launch
- `src/deps.rs`: `Prereq { AppleUsbmux, Tailscale }`. `usbmux_ready()` mengecek
  layanan `Apple Mobile Device Service` atau port TCP `127.0.0.1:27015` (300 ms);
  `tailscale_ready()` mengecek layanan `Tailscale`. Jika belum siap,
  `spawn_auto_install()` (thread `ifluent-deps`, dipanggil dari `bootstrap()`
  setelah log tracing siap) memasang lewat winget elevated:
  `ShellExecuteExW` verb `runas`, `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC`,
  `SW_HIDE`, `WaitForSingleObject` 600 s, `GetExitCodeProcess`.
- Jika UAC ditolak (`ERROR_CANCELLED` 1223), `InstallError::UacDeclined`
  ditangani dengan menunggu 2 s lalu menanyakan UAC lagi terus-menerus sampai
  disetujui, dependensi terdeteksi aktif, atau aplikasi ditutup; log dibatasi
  tiap 15 percobaan. Exit 0 -> poll readiness 10x1 s; exit non-zero, timeout,
  atau error lain -> log dan lanjut ke prereq berikutnya.
- Test offline (6): argumen winget, quoting Windows, `build_parameters`,
  klasifikasi `ERROR_CANCELLED`, exit code, konstanta retry. Prompt UAC nyata
  tidak dijalankan di mesin ini (driver sudah terpasang).

### 13. Shortcut chord keyboard (Ctrl/Cmd+A, C, V, ...)
- `Command::RemoteKey` membawa `modifiers: Vec<String>`; UI mengirim modifier
  dari state tombol Ctrl/Win/Alt/Shift host. `HidJob::KeyCombo` menjalankan
  `Hid::press_combo`: menahan modifier (Ctrl/Win host -> iOS `cmd`, Alt ->
  `alt`, Shift -> `shift`), tap key, lepas modifier urutan terbalik, dengan
  cleanup best-effort bila ada error supaya modifier tidak nyangkut.
- Test `input::tests::shortcut_keys_and_modifiers_map_to_hid_usages`; validasi
  di iPhone (Cmd+A/C/V di text field) menunggu perangkat.

### 14. Prioritas koneksi: USB -> Wi-Fi lokal -> Tailscale
- `connect_plan(usb_attached, tailscale_configured)`: bila device terpasang
  lewat kabel, hanya `[Usb]` yang dicoba (tidak jatuh ke Wi-Fi saat kabel ada);
  tanpa kabel -> `[Wifi]` lalu `[Tailscale]` hanya jika IP Tailscale
  dikonfigurasi. `aggregate_connect_failures` menggabungkan pesan per transport.
- `poll_cable` tidak memunculkan modal saat state `Connecting`, menutup modal
  dan mengirim `cable_gone` bila kabel hilang, dan tidak meminta ulang selagi
  modal terbuka. Test: `connect_plan_prefers_usb_then_wifi_then_tailscale`,
  `connect_plan_uses_usb_only_when_cable_attached`,
  `aggregate_connect_failures_*`.

### 15. Audio forwarding ke PC (AAC-ELD + WASAPI)
- Sumber protokol: `pymobiledevice3/remote/core_device/{aac_eld.py,audio_player.py,
  screen_stream.py,media_stream_offer.py}` dan `idevice` display stream.
- `src/display.rs` membuka UDP audio sender (port 50000), mengirim
  `build_screen_audio_offer` lalu `build_start_audio_parameters` pada call ID
  yang sama dengan video; RTP audio dipisah dari video.
- `src/audio.rs`: `AudioDecoder` AAC-ELD (`AUDIO_ASC = [0xF8, 0xE6, 0x50,
  0x00]`, 48 kHz stereo, 480 samples/frame) dengan `rusty_aac = "=2.3.1"`, queue
  terbatas 24 frame (drop terlama), `AudioPlayer` WASAPI shared polling
  (`wasapi = "=0.29.0"`, `Win32_System_Com`, MTA COM guard) menulis sample ke
  default render device. Tidak ada output device -> log sekali dan video jalan
  terus.
- Audio mengikuti transport aktif yang sama dengan video (tunnel USB/CDTunnel,
  Wi-Fi lokal, atau Tailscale); tidak ada jalur Bluetooth.
- Test offline: decode/queue/ASC dan RTP payload; playback nyata, kompatibilitas
  AU AAC-ELD iPhone, dan WASAPI init belum diuji di perangkat.

### 16. Startup automation dan stop prosedur (lock + unkeep-awake)
- `HidJob::Startup { secret }`: setelah `start_active` untuk device berpasangan,
  `queue_startup_setup()` mengirim job yang menjalankan `unlock(secret)` lalu
  16x `brightness_down` + 16x `volume_down` (tombol Consumer HID, 80 ms per
  tekan) untuk menurunkan terang dan volume ke level terendah lewat jalur resmi;
  dilewati jika tidak ada PIN/password.
- Stop prosedur: `HidJob::Lock { ack: Option<oneshot::Sender<bool>> }`.
  `stop_hid` membersihkan `SyncAwake`, mengirim Lock, menunggu ack
  `HID_STOP_TIMEOUT` (2 s), join/abort worker dalam `HID_STOP_JOIN_TIMEOUT`
  (3 s). Worker menjalankan `lock_before_stop`/`press_lock` (hold 250 ms) lebih
  dulu, lalu membersihkan awake. `teardown(active)` berurutan: `clear_awake`,
  `clip.stop()`, `stop_hid`, `media.stop()`; `stop_media` memanggil `stop_hid`
  sebelum `media.stop()`.
- Live sebelumnya: unlock dari PC; lock manual lewat rail. Validasi startup
  automation dan lock otomatis saat close/disconnect/force-close menunggu
  iPhone.

### 17. Re-pair menghapus `data/` dan mengulang wizard
- Modal kabel saat device sudah terpasang menawarkan `"Lanjut via kabel"`
  (`CableUsb`) dan `"Re-pair"` (`CableRepair` -> `"repair"`).
- `Engine::wipe_and_restart_wizard()`: membatalkan pairing, menaikkan
  `pair_epoch` + `prepare_epoch`, teardown sesi hidup, emit `disconnected` +
  `media_state`, `logging::detach()`, `paths.wipe_data()` (hapus entri di bawah
  `<exe>/data/`, buat ulang struktur), `config.reset()`, `vault.reset()`, emit
  status idle + `init_state`. `UiState::reset_wizard_session()` pada `init_state`
  membuka wizard di langkah 1.
- Test `wipe_and_restart_wizard_bumps_epochs_and_rejects_stale_pair_done`
  memverifikasi pairing lama, config, secret, file scratch terhapus, host ID
  baru, dan hasil pairing basi ditolak.
- Validasi fisik tombol Re-pair belum dijalankan (Lanjut via kabel sudah).

### 18. Wizard iOS 27-style glass header dan in-screen alerts
- `src/ui/wizard.rs` (commit `ff4ca6e`): tiap langkah punya `step_header`
  (tile ikon gradien, eyebrow, judul, lead, segmen progres); `Op::Hero`, ikon
  `cable`/`globe`, kartu frosted gradient, `shade` tint dua arah; kartu
  diposisikan stage-local, di-clip ke layar, dengan halo tint dan scrollbar.
  Modal/wizard ditaruh di tengah layar iPhone (bukan tengah window) lewat
  `geometry`. Test `step_headers_cover_all_onboarding_steps`,
  `hero_layout_stacks_tile_eyebrow_title_and_lead`,
  `shade_blends_tint_both_directions`.
- `src/ui/render.rs` (commit `dd39b6a`): `AlertEntry { message, kind, created,
  lifetime, fade }`; `alert_entries()` menggabungkan notice + toast, dedupe
  pesan sama, terbaru dulu, maksimal 3; `draw_alerts` stage-local di atas (y 28),
  lebar `(stage_w - 48).clamp(200, 720)`, radius 42, kartu frosted, tile 80x80
  radius 20, judul "iFluent Remote" + "sekarang", pesan wrap 25 px, animasi
  slide/fade di-clip mask stage; dipanggil di `draw_main`, `draw_wizard`,
  `draw_cable` sebelum mask. Test `alerts_dedupe_notice_and_toast_with_same_message`,
  `alerts_are_newest_first_and_capped`, `alert_kinds_follow_notice_severity`,
  `render::tests::notifications_render_inside_the_phone_stage`.
- Preview render offline disimpan di `%TEMP%\ifluent-alert-main.png` dan
  `%TEMP%\ifluent-alert-wizard.png`. Tampilan di perangkat nyata belum dicek.

### 19. Audit pairing, re-pair, dan modal kabel
- `Internal::PairDone { epoch, result }`; `pair_epoch: u64`. `start_pair` selalu
  menaikkan `pair_epoch`, membuat `Arc<AtomicBool>` cancel baru, menaikkan
  `prepare_epoch`, membersihkan `wizard_ready`/`prepare_running`, menandai
  `wizard_paired = true`. `PairDone` dengan epoch lama dibuang tanpa menyimpan
  record; `PairDone` yang dibatalkan mengirim `pair_error` "Pemasangan
  dibatalkan." tanpa menyimpan.
- `finish_wizard` menghitung `was_done`/`freshly_paired`/`active` dan memakai
  `finish_keeps_active(was_done, freshly_paired, active)`: shortcut settings
  mempertahankan sesi hidup, onboarding/pairing baru menyambung ulang.
- `poll_cable` tidak menyela state `Connecting`, menutup modal dan mengirim
  `cable_gone` saat perangkat aktif via USB, dan tidak meminta ulang selagi
  modal terbuka. Modal kabel kini hanya hero + dua tombol (tanpa field
  purpose/repair lama; `PairPurpose`, `Purpose`, `RepairCancel`,
  `reset_repair_ui` dihapus).
- UI: `finish_pending` + `begin_finish()` mencegah double submit; event
  `wizard_error`/`wizard_done`/`open_wizard_at`/`close_wizard`/
  `reset_wizard_session` membersihkan `finish_pending`; event prepare/pair
  progress diabaikan saat wizard tertutup; `on_pair_done` selalu memperbarui
  field device/`has_pairing` tetapi tidak melanjutkan wizard bila dibatalkan
  atau wizard tertutup.
- Test baru di `app.rs`: `finish_keeps_active_only_for_settings_shortcuts_on_a_live_session`,
  `stale_pair_done_is_dropped_without_saving_records`,
  `cancelled_pair_done_reports_error_without_saving_records`,
  `stale_wizard_prepare_done_is_ignored`,
  `start_pair_invalidates_prepare_state_and_uses_a_fresh_cancel_flag`,
  `wipe_and_restart_wizard_bumps_epochs_and_rejects_stale_pair_done`; di
  `ui/state.rs`: `begin_finish_blocks_double_submit_until_a_result_arrives`,
  `pair_done_with_closed_wizard_keeps_it_closed_and_idle`,
  `cancelled_pair_done_does_not_advance_an_open_wizard`,
  `prepare_events_are_ignored_while_the_wizard_is_closed`,
  `pair_progress_only_lands_while_the_wizard_is_open`,
  `cable_gone_closes_the_cable_modal`.
- Race modal kabel vs wizard (commit setelah v1.1.0): `SettingsRowKind::Repair`
  mengirim `Command::Repair`, engine menjalankan `wipe_and_restart_wizard`
  (wipe `data/` + `init_state` otoritatif). Engine melacak `wizard_active` lewat
  `Command::WizardOpen` / `WizardClose`; `poll_cable` tidak memunculkan modal
  saat wizard aktif dan menutup modal kabel yang telanjur terbuka dengan
  `cable_gone`. UI mengabaikan `cable_detected` selama `wizard_open` dan
  `open_wizard_at` menutup modal kabel. Test baru:
  `repair_command_wipes_data_and_marks_wizard_active`,
  `wizard_open_suppresses_cable_poll_and_wizard_close_rearms`,
  `wizard_open_suppresses_cable_modal_and_closes_any_open_prompt`,
  `wizard_close_returns_wizard_close_command`.
- Trust prompt berulang setelah pairing (commit setelah v1.1.0): `usb::pair`
  memakai satu koneksi lockdown dan satu request `lockdown.pair()` yang
  di-resend idevice selama iOS melaporkan dialog Trust pending; tidak lagi
  membuka koneksi + sertifikat baru setiap 450 ms / timeout 12 s. `Command::PairUsb`
  menghentikan sesi aktif lebih dulu sehingga dialog Trust tidak muncul di atas
  mirror yang masih berjalan. Test: 183 passed; verifikasi fisik dengan iPhone
  USB belum dijalankan pada commit ini (perangkat tidak terlampir saat build).

### 20. Build, test, clippy, portabilitas, Process Monitor
- `cargo test --release` setelah perbaikan race + pairing trust: **183 passed, 0 failed**.
- `cargo clippy --all-targets -- -D warnings`: bersih.
- `cargo build --release`: sukses; `target/release/ifluent-remote.exe`
  69.929.984 byte; `tailscale.exe` dan DDI tertanam.
- Live Wi-Fi lokal v1.1.0 (release, data asli, tanpa USB): log
  `Wi-Fi lokal: mDNS multicast -> Widew-2.local ([fe80::be:431a:7a91:9104%13]:49152)`
  lalu `media stream up` 0,4 s kemudian; transport Wi-Fi lokal, bukan Tailscale.
  Jalur unicast IPv4 + lockdown diuji lewat probe live sebelumnya (iPhone
  `192.168.1.7` menjawab QU SRV port 49152; lockdown `ProductType` iPhone15,5)
  dan unit test fixture respons asli.
- Exe hanya mengimpor DLL sistem Windows/CRT.
- Uji portable/reset live sebelumnya: exe disalin ke folder kosong tanpa
  `data/`, dijalankan, state dibuat hanya di `data/` (`key.bin`,
  `settings.json`, folder kosong), `wizard_done: false`; menghapus `data/`
  mengembalikan ke wizard.
- **Process Monitor** (sesi 1.0.0, `target/procmon/capture.pml` 2.627.034.392 B,
  `capture.csv` 1.007.825.759 B; PID 21120 release, 3068 dan 13188
  fresh-check): operasi write-like sukses pada aplikasi fresh-check mendarat di
  bawah `target/fresh-check/data/`. Baris di luar `data/` hanya milik OS
  (metadata NTFS `C:\$Mft`/`C:\$LogFile`, paging I/O, riwayat eksekusi Windows
  BAM, `RegSetInfoKey` handle-tag). Analisis ini belum diulang untuk fitur baru
  (winget deps, FileService upload) dan untuk child `tailscale.exe`.

## Batas platform yang tersisa dan yang belum tervalidasi fisik

- **Drag-out file/foto/video langsung dari layar iPhone ke PC**: tidak ada API
  terdokumentasi yang mengekspos aset di bawah pointer layar stream atau sesi
  drag iOS. Stream layar hanya menghasilkan piksel (RTP video); HID hanya
  mengirim input; pasteboard CoreDevice hanya mengekspos clipboard
  (`com.apple.coredevice.pasteboardservice`), bukan drag interaction UIKit
  (`UIDragInteraction`/`NSItemProvider`) yang berjalan di dalam app iOS. Apple
  iPhone Mirroring melakukan drag-out lewat Continuity di macOS, bukan protokol
  Windows/CoreDevice. Alternatif nyata yang sudah ada: salin foto/file/video di
  iPhone (Copy / Cmd+C) lalu sync clipboard Device -> PC (§5, hingga 1 GiB
  streaming, SHA-256); atau export `/DCIM` via AFC ala `iDock` (butuh menambah
  layanan AFC/House Arrest ke `idevice` dan tidak ditambahkan di milestone ini).
  Item ini dilewati dengan batas platform tercatat.
- **Folder `iFluent` terlihat di Files "On My iPhone"**: upload drag-in mendarat
  di domain CoreDevice `Temporary/iFluent/` (§11). PC tidak bisa menulis ke
  container Files lokal tanpa app FileProvider pendamping; container App Group
  mengembalikan error CoreDevice 7 dan House Arrest `DocumentsApp` tidak
  mengekspos folder Files. Membutuhkan companion iOS app atau file sharing
  `UIFileSharingEnabled` app tertentu.
- **Clipboard PC -> iPhone di atas 32 MiB / multi-file**: ditolak dengan notice
  (batas inline iOS, lihat §5). File PC -> iPhone <= 32 MiB diterima dan iOS
  dapat mengganti nama file sesuai UTI.
- **Clipboard iPhone -> PC 1 GB penuh**: belum diuji dengan file 1 GiB nyata
  karena tidak ada file sebesar itu di iPhone saat pengujian; batas 261 MB
  terverifikasi SHA-256. Batas atas kode 1 GiB.
- **Wi-Fi lokal**: mDNS multicast bisa gagal bergantung kondisi jaringan;
  v1.1.0 menambahkan cached IP, unicast QU ke tiap kandidat, scan `/24`, dan
  fallback lockdown/CoreDeviceProxy. Live v1.1.0 tersambung lewat multicast
  IPv6 link-local `Widew-2.local`; `wifi_ip` IPv4 belum tersimpan pada sesi itu.
- **Audio forwarding**: decode AAC-ELD + WASAPI + RTP audio terverifikasi offline
  lewat unit test/clippy/build; playback nyata di speaker PC dan latency/drift
  vs video belum diuji di perangkat.
- **Startup automation (unlock, brightness/volume terendah)**: brightness/volume
  hanya lewat tombol Consumer HID berulang (16x), bukan set absolut; butuh
  iPhone untuk memastikan level terendah dan tidak mengganggu fokus/Siri.
- **Upload FileService**: wire mengikuti `pymobiledevice3`/`go-ios`; upload nyata
  ke iPhone, file >500 B streaming, dan cancel belum dijalankan di perangkat.
- **Re-pair di modal kabel**: jalur hapus `data/` + wizard ulang terverifikasi
  dengan test Engine; tombol fisiknya belum diuji ulang.
- **Dependensi sistem**: `winget` harus tersedia; instalasi driver Apple dan
  Tailscale bisa meminta UAC/administrator. Pesan kegagalan hanya di log, belum
  ada progress dialog di UI. `tailscale.exe` child tidak difilter di Process
  Monitor.
- **Validasi fisik item milestone baru**: mode kabel/USB setelah reconnect,
  shortcut chord, alert in-screen, geometri device per model nyata (17/18/duo/iPad),
  dan performa 720p belum dijalankan tanpa iPhone.
- **Figma**: URL Figma komunitas tidak dapat diakses langsung dari lingkungan
  build; desain wizard mengikuti aturan `ui-rules` + referensi iOS 27.
