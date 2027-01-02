# iFluent Remote — audit dan status verifikasi

Dokumen ini mencatat arsitektur final, keputusan implementasi, sumber referensi,
bukti yang sudah dijalankan, dan batas platform yang tersisa. Hanya yang benar-
benar dijalankan pada iPhone fisik (`Widew`, iPhone 15 / `iPhone15,5`, iOS 27.2
`24B119`, UDID `00008120-0018748A0CC3601E`) yang dicatat sebagai bukti live.
Item milestone sesudah v1.1.0 (satu field kredensial, clipboard always-on,
startup automation, audio, drag-in upload, timeout frame-still, modal konfirmasi,
rail gating, geometri stage integer, window aspect-lock, audit race, dan
hardening input/pemulihan file rusak) sebagian sudah diverifikasi di iPhone
fisik 2027-01-02 (lihat bukti di tiap bagian), sisanya lewat unit test,
`cargo clippy`, dan `cargo build --release`.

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
  (`src/audio.rs`, `rusty_aac`), output WASAPI shared polling lewat `AudioGate`
  lazy yang baru dibuat/diaktifkan setelah startup/resume automation sukses
  (§15).
- **Input.** `src/input.rs`: Indigo HID untuk pointer, keyboard (termasuk modifier
  chord, §13), tombol hardware, unlock, dan startup automation (§16) dengan
  pembatalan aman (`watch`, `HID_CANCELLED`); `src/app.rs` menjalankan worker
  HID dengan backoff reconnect, channel Lock prioritas, retry otomatis
  startup/resume, dan timeout keep-awake.
- **Clipboard.** `src/clipboard.rs` + `src/pasteboard.rs`: teks dua arah dan file
  lewat `com.apple.coredevice.pasteboardservice`. Sync selalu aktif selama sesi
  hidup; tidak ada tombol/command toggle clipboard.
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
  `Temporary` di `iFluent/`. Dipicu drag file Windows ke window (§11). Tiap
  batch punya `upload_id` dan cancel flag sendiri; event/notice batch lama
  dibuang setelah batch baru dimulai (§19).
- **Koneksi.** `src/device/usb.rs` (pairing + USB tunnel/CDTunnel + wake Wi-Fi
  lewat USB), `network.rs` (cached IP Wi-Fi, mDNS multicast, unicast QU
  `_remotepairing._tcp.local.`, scan `/24` port 62078, RPPairing lalu fallback
  lockdown `RemotePairingLockdownService`/`CoreDeviceProxy`, fallback Tailscale
  ke IP langsung), `ddi.rs` (DDI tertanam), `tailscale.rs` (CLI tertanam).
  Urutan transport mengikuti `connect_plan` (§14). Reconnect mengirim
  `media_state` dengan reason `reconnecting` saat tunnel putus/stall; overlay
  menampilkan judul "Switching Connection" dengan orb berputar untuk
  `reconnecting`/`stalled` dan phase `reconnecting`.
- **Dependensi sistem.** `src/deps.rs` memasang Apple Mobile Device Support dan
  Tailscale lewat winget saat launch bila belum siap; dipicu dari `ui::run`
  setelah window siap/`Command::Ready`, kegagalan dilaporkan sebagai notice
  warning (§12).
- **Penyimpanan.** `src/paths.rs`: seluruh state di `<exe>/data/`
  (`settings.json`, `key.bin`, `secrets.enc`, `logs/`, `clipboard/`, `tmp/`,
  `tools/`, `ddi/`). `src/main.rs` mengalihkan `TEMP`/`TMP` ke `data/tmp`.
  Rahasia disegel XChaCha20-Poly1305 di `src/vault.rs`; satu field `secret`
  (fallback baca `password`/`pin` lama, lalu dibersihkan saat disimpan ulang).
  `tailscale.exe` dan aset DDI `27C47` tertanam di exe lewat `include_bytes!`.
  `AppPaths::wipe_data()` menghapus seluruh isi `data/` untuk re-pair (§17).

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
- `aryansbtloe/apple-device-screen-specs` (`data/devices.json`, generated
  `2026-10-27`) untuk inci/resolusi/radius tiap product type, cross-check dengan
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
- Test `hardware_buttons_follow_model_capabilities`, `buttons_are_unique_and_have_hold_times`.

### 3. Unlock dari PC dan satu field kredensial
- Urutan `src/input.rs` mengikuti `reference/agent-iphone/crates/agent-iphone-core/src/unlock.rs`:
  Home 300 ms (wake) -> settle 1200 ms -> Home 150 ms (klik yang memunculkan
  authentication sheet) -> settle 800 ms -> ketik kredensial -> Return.
- Live sebelumnya: wake/unlock dari PC berhasil pada iPhone fisik; rahasia
  tersimpan terenkripsi di `data/secrets.enc`, tidak pernah di log atau argumen
  proses.
- **Satu field kredensial** (wizard langkah akhir dan settings):
  `Secrets.secret` kanonik; `Secrets::unlock_secret()` fallback ke `password`
  lalu `pin` untuk data lama, dan `set_unlock_secret()` menulis `secret` sambil
  membersihkan field lama. Validasi `validate_unlock_secret`: trim spasi,
  kosong = tanpa password; menolak karakter kontrol dan non-ASCII (HID hanya
  memetakan ASCII sehingga rahasia non-ASCII tidak bisa diketik); isi yang
  seluruhnya angka harus 4-8 digit; password penuh (non-numerik) diterima.
  `FinishWizard` dan `Command::SetUnlockSecret` memakai validasi yang sama.
  Field fokus menerima Ctrl+V (strip karakter kontrol, batas 4096 karakter;
  `TsIp` trim spasi luar, password mempertahankan spasi) dan mengetik/paste
  berbagi batas `MAX_FIELD_CHARS = 4096`. `settings_json`
  menyertakan `unlockSecret`; `SetUnlockSecret` sukses mengirim
  `settings_updated { ok:true, hasUnlock, unlockSecret }` dan UI menutup sheet;
  error validasi/vault/save mengirim `settings_updated { ok:false, error,
  attempted }` (plus notice) dengan nilai mentah yang dicoba. UI membuang
  pending hanya bila `attempted` cocok dengan save yang sedang ditunggu, jadi
  kegagalan lama tidak membatalkan save baru; sheet tetap terbuka tanpa menimpa
  isian. Test:
  `unlock_secret_validation_accepts_empty_pin_and_password`,
  `set_unlock_secret_saves_single_credential_and_clears_legacy_fields`,
  `settings_updated_closes_sheet_and_clears_dirty_flag`,
  `stale_failed_settings_reply_preserves_a_newer_pending_save`,
  `closing_settings_saves_a_dirty_credential_and_otherwise_closes_locally`.
- Bukti fisik 2027-01-02: wizard re-pair memakai satu field `PIN / Password`;
  pengguna mengisi PIN/password langsung di field aplikasi (Settings pasca-
  repair menampilkan 6 titik) lalu menekan `Selesai`. Di Settings, mengubah
  field mengubah CTA `Selesai` menjadi `Simpan` (dirty), dan `VK_BACK`
  mengembalikannya ke 6 titik + `Selesai` (§8, §17). Validasi PIN 4/6 digit,
  password penuh, dan kosong = tanpa password dicakup unit test.
- **Notifikasi unlock dihapus**: `input::unlock` me-return string kosong;
  `HidJob::Unlock`/`Startup` tidak mengirim notice sukses; unlock tanpa
  kredensial/terputus tidak lagi mengisi notice. `unlock()` saat stream pause
  memanggil `resume()` yang otomatis unlock (§16). Bukti fisik 2027-01-02:
  resume auto-unlock setelah lock (`ifluent-idle-resumed-unlocked-20270102.png`)
  dan auto-unlock sesi berikutnya tidak memunculkan alert/notice aplikasi.

### 4. Clipboard keep-awake (deviasi tercatat)
- `LOOP.md` baris 70 melarang keep-awake/input palsu secara umum. Untuk
  transfer clipboard yang sedang aktif saja, `src/app.rs` (`SyncAwake`) memakai
  pulse Indigo HID `0x0C:0x00` (Consumer usage 0x00) setiap 12 s selama
  maksimal 30 s sejak aktivitas sync terakhir, dengan retry 5 s bila gagal.
  Sumber: `agent-iphone` `hid_keys.rs` `INDIGO_KEEP_AWAKE_USAGE_*` dan
  `docs/lifecycle-and-keep-awake.md` — pulse ini mereset backlight idle timer
  SpringBoard tanpa mengubah Auto-Lock dan tanpa input palsu.
- Pulse berhenti otomatis saat `SyncAwake` kedaluwarsa; tidak dipakai di luar
  sync. Auto-Lock iPhone tidak pernah diubah. Sejak §16, stop prosedur juga
  mengirim Lock dan membersihkan `SyncAwake`. Sejak §6, window `SyncAwake` yang
  aktif ikut memperpanjang layar tetap menyala.
- Test `sync_awake_extends_only_while_a_transfer_runs_and_expires_on_its_own`,
  `stop_hid_clears_keep_awake_even_without_a_worker`.
- Live: log pulse muncul selama transfer dan berhenti setelahnya.

### 5. Clipboard: always active, wrapper cap, arah, dan batas
- **Selalu aktif, tanpa toggle.** `clipboard_sync` dihapus dari config dan UI;
  `start_active` selalu menjalankan `clipboard::start(...)`; tombol rail
  clipboard dan command/event toggle dihapus. `cancel_clipboard` membatalkan
  transfer clipboard dan upload aktif sekaligus.
- Akar masalah file besar Device -> PC: `receive_reply` di
  `reference/CopiaGo/crates/copiago-device/src/pasteboard/file_transfer.rs`
  mengizinkan body wrapper sebesar `expected.unwrap_or(MAX) + metadata`, bukan
  hanya ukuran file, karena iOS dapat menginline seluruh file plus metadata
  dalam satu wrapper. `file_wrapper_cap(expected)` di `src/pasteboard.rs`
  mencerminkan hal itu (`expected.unwrap_or(MAX_FILE_SIZE) +
  MAX_METADATA_BODY`); payload tetap dicek terhadap batas 1 GiB. Test
  `file_wrapper_cap_tracks_offer_with_metadata_and_one_gib_ceiling`.
- Event clipboard diberi tag `generation`; `forward_clipboard_event` memakai
  `clipboard_event_is_current` sehingga event dari sesi lama dibuang. Signal
  `SessionLost { generation }` juga divalidasi terhadap generasi sesi.
- Live sebelumnya: transfer 261.248.400 B `nascar_rumble.bin` PC -> iPhone lalu
  kembali iPhone -> PC, SHA-256 cocok; clipboard teks dua arah, PDF, PNG;
  keep-awake pulse; idle timeout dan resume. Teks/file/PDF/PNG PC -> iPhone
  kini lewat jalur inline 32 MiB.
- **Bukti fisik Device -> PC teks 2027-01-02** (`target/acceptance-20270102`,
  binary SHA-256 `B49C0CE6...7B098852C`, stream aktif sejak `04:14:37Z`):
  pengguna menyalin `IFLUENT-DEV2PC-20270102-42` di iPhone; clipboard PC
  berubah tepat menjadi teks itu (26 byte, SHA-256
  `62CA3FC6153B850CF2B91A48EEFE50231564CFAF49B1E5D52D82900DCC816F2D`),
  lalu snapshot clipboard PC dipulihkan ke format asli `1,7,13,16` dan teks
  `abcdefghijklmnopqrstuvwxyz0123456789` (36 byte, SHA-256
  `011FC2994E39D251141540F87A69092B3F22A86767F7283DE7EEEDB3897BEDF6`).
  Sync selalu aktif: tidak ada tombol/toggle clipboard.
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

### 6. Idle timeout / layar tidak dibuat always-on (frame-still)
- `IDLE_OPTIONS_SECONDS = [0, 60, 120, 300, 600, 900, 1800, 3600]`, default 60
  (`DEFAULT_IDLE_SECONDS`). Nilai `0` berarti "always on": stream tidak
  auto-stop karena idle. Nilai > 0 menghentikan stream + HID ketika layar
  **tidak menghasilkan frame baru** selama durasi itu; `resume` memulai lagi
  dan otomatis unlock.
- **Timeout mengikuti frame, bukan input PC.** `VideoBus` di `src/video.rs`
  sekarang menghitung `FrameActivity`: grid RGB kasar 32x64 dengan 4x4 sampel
  per sel dan ambang delta kanal 12, tanpa 5 baris teratas (status bar /
  Dynamic Island). `activity_generation()` hanya naik saat frame pertama
  stream atau saat rata-rata sel di luar band status bar berubah; frame
  duplikat, noise codec, dan tick jam/baterai status bar tidak dihitung.
  Display/rotation/clear hanya menaikkan `generation` untuk cache tekstur.
  `Active` menyimpan `last_frame_gen` + `last_activity`; `tick()` memakai
  `note_stream_activity` (activity baru atau window `SyncAwake` aktif
  memperpanjang `last_activity`; klik/tombol PC tidak mereset) dan
  `idle_timeout_expired` (hanya saat `media_running && idle_seconds > 0`).
  Mengubah timeout mereset `last_activity` ke sekarang. Tidak ada perubahan
  Auto-Lock atau keep-awake di luar sync. Stop idle mencatat log info
  `stream dihentikan: layar iPhone tidak berubah (idle timeout)`.
- Test `frame_still_timeout_ignores_same_frame_and_pc_input`,
  `idle_timeout_cycles_minutes_and_zero_stays_always_on`,
  `idle_timeout_zero_is_always_on_and_short_values_normalize`,
  `activity_generation_ignores_duplicates_and_status_bar_ticks`,
  `snapshot_roundtrips_frame_and_rotation_bumps_generation`.
- **Bukti fisik 2027-01-02** (`target/acceptance-20270102`, binary SHA-256
  `B49C0CE6...7B098852C`, commit `ffa1f29`, `idle_seconds: 60`): stream mulai
  `02:54:36Z`, tick jam `02:55:00Z` diabaikan, stream berhenti otomatis
  `02:55:47Z` dengan overlay `Stream dihentikan` + tombol `Lanjutkan Stream`
  (`ifluent-idle-stopped-20270102.png`). Resume `02:56:27Z` membuka stream
  lagi tanpa unlock (layar sudah terbuka). Setelah tombol Lock rail ditekan
  `02:57:06Z` (layar mati), stream berhenti lagi `02:58:09Z`; resume
  `02:58:31Z` mengirim auto-unlock dan iPhone terbuka ke home screen
  (`ifluent-idle-resumed-unlocked-20270102.png`). Sesi berhenti lagi
  `02:59:43Z` saat layar diam. Semua bukti screenshot di
  `%LOCALAPPDATA%\Temp\opencode\ifluent-idle-*.png`.

### 7. Wizard, auto-scan, Developer Mode, Tailscale
- Wizard langkah 1 memindai USB otomatis tiap 1500 ms; langkah 3 memindai
  Tailscale otomatis tiap 6000 ms. Maksimal satu permintaan per daftar yang
  in-flight (`usb_scan_pending`/`ts_scan_pending`); tidak ada tombol/link scan
  manual. Timer shell tetap hidup selama wizard di langkah 1 atau 3
  (`needs_scan_timer`). Mengganti `init_state` membersihkan daftar cache
  `usb_devices`/`ts_devices` dan pilihan (`selected_usb`/`selected_ts`).
- `usb_scan_epoch` dan `ts_scan_epoch` terpisah supaya hasil scan satu daftar
  tidak membuang hasil daftar lain dan membuat `*_scan_pending` macet.
- `developer_mode: Option<bool>` diisi dari `pair_done.developerMode` (dibaca
  lewat lockdown sebelum pairing); `wizard_ready` juga memaksa `Some(true)`.
  `developer_guide_visible()` menyembunyikan instruksi Developer Mode bila
  `wizard_ready || developer_mode == Some(true)`.
- `tailscale::list_devices` mengembalikan **semua** peer (tanpa filter OS),
  memilih IPv4 lalu fallback IPv6, melewati peer tanpa IP valid, urut online
  dulu lalu hostname. Test: `lists_every_peer_and_prefers_ipv4_online_first`,
  `reports_when_tailnet_has_no_peers`, `tolerates_missing_ipv4_peer`.
- **Status Tailscale belum login / berhenti.** `StatusJson.Peer` menerima
  `null` (bentuk saat logout/kosong) dan `BackendState` opsional. Semua
  `BackendState` selain `Running` ditolak **sebelum** membaca peer walau
  dokumen masih membawa peer lama, dengan pesan spesifik untuk `NeedsLogin`,
  `NeedsMachineAuth`, `Stopped`, `Starting`, `NoState`, kosong, dan nilai tak
  dikenal. Jika CLI keluar non-zero tetapi mengeluarkan JSON status valid,
  alasan backend tetap dipakai. `AuthURL` tidak pernah ditampilkan/dicatat.
  `list_devices` dan `ensure_ready` berbagi jalur status ini. Test:
  `accepts_null_peer_map_when_logged_out`,
  `null_peer_map_while_running_reports_no_peers`,
  `stale_peers_cannot_pass_a_logged_out_or_stopped_backend`,
  `backend_errors_are_specific_and_actionable`,
  `running_backend_is_ready_with_or_without_peers`,
  `reports_non_running_backend`, `cancelled_ensure_ready_does_not_extract_or_spawn`.
  `deps::tailscale_ready` hanya memeriksa service Windows `Tailscale` berjalan;
  status login selalu dicek oleh `list_devices`/`ensure_ready`.
- **Preflight connect Tailscale.** Sebelum membuka transport Tailscale, task
  connect menjalankan `tailscale::ensure_ready` dengan status
  `"Memeriksa Tailscale di PC ini..."` sehingga PC belum login/berhenti gagal
  cepat dengan alasan nyata, bukan timeout TCP generik. Watch cancel mematikan
  dan me-reap child CLI; `teardown_state` memberi grace `400 ms`
  (`CONNECT_CLI_STOP_GRACE`) hanya bila preflight CLI sedang berjalan lalu
  meng-abort task, sehingga wipe re-pair aman menghapus `data/tools/`. Test:
  `teardown_state_waits_for_tailscale_cli_cancel_to_reap_before_wiping`,
  `teardown_state_aborts_a_tailscale_cli_task_that_ignores_cancel_after_grace`,
  `teardown_state_aborts_connect_task_when_no_tailscale_cli_is_running`.
- **Wizard langkah 3 saat Tailscale belum login.** Langkah 3 selalu menampilkan
  hint (`ts_hint`) dan input `IP manual`; `tailscale_error` menaruh alasan
  spesifik + `"Boleh dilewati atau isi IP manual."` di hint, mengosongkan
  daftar/pilihan basi tetapi mempertahankan IP manual yang diketik, dan wizard
  tetap bisa dilewati. Polling otomatis 6 detik tetap aktif dan pulih saat
  Tailscale login; IP manual yang tidak cocok tidak ditimpa peer hasil scan.
  Test: `tailscale_error_allows_skip_manual_ip_and_recovers_on_next_scan`,
  `tailscale_error_clears_selection_but_keeps_manual_ip`,
  `tailscale_step_always_exposes_hint_and_manual_ip_even_when_logged_out`.
- **Flag simulasi `--no-tail`.** Menerima `--no-tail` dan alias typo
  `---no-tail`; bentuk lain (`--no-tail=1`, `no-tail`, `--no-tailx`)
  diabaikan. Saat aktif, `tailscale::list_devices` dan `ensure_ready` langsung
  mengembalikan `NO_TAIL_SIMULATION_ERROR` (memuat `NeedsLogin` dan
  `--no-tail`) tanpa mengekstrak/menjalankan CLI tertanam, preflight connect
  gagal cepat dengan pesan yang sama, dan `deps::ensure_dependencies` melewati
  prerequisite Tailscale (tidak memicu winget/UAC) sementara Apple usbmux tetap
  dicek. Transport USB/Wi-Fi lokal tidak terpengaruh sehingga koneksi tetap
  dapat berjalan seperti kondisi logout nyata. Test:
  `no_tail_flag_is_parsed_only_as_an_exact_flag`,
  `no_tail_simulates_logged_out_without_extracting_cli`,
  `no_tail_skips_tailscale_install_prerequisite`,
  `no_tail_scan_reports_simulated_logged_out_without_extracting_cli`.
  Status PC pengembang saat audit: Tailscale `1.104.5-t788384763-gd9218e278`,
  `BackendState: Running`, 3 peer. Logout fisik belum dilakukan karena
  memerlukan izin pengguna (berisiko memutus koneksi Tailscale aktif); perilaku
  belum-login terverifikasi unit test dan uji fisik dengan binary final
  `641FA194...E44FEA` pada salinan terisolasi `target/acceptance-20270102/no-tail-wizard`
  dengan `--no-tail`: log mencatat `simulasi Tailscale belum login aktif
  (--no-tail)` dan `Tailscale dilewati (--no-tail)`, preflight connect gagal
  cepat dengan `Tailscale di PC ini belum login (NeedsLogin, simulasi --no-tail)`,
  dan Settings -> baris Tailscale membuka langkah Tailscale wizard yang
  menampilkan alert kegagalan, hint alasan `NeedsLogin` + `Boleh dilewati atau
  isi IP manual.`, serta field `IP manual`. Screenshot inspeksi dan folder uji
  sudah dihapus setelah verifikasi; logout Tailscale nyata tetap tidak dilakukan.
- Test UI: `wizard_polls_usb_and_tailscale_on_its_own`,
  `developer_guide_hides_once_mode_is_active`,
  `init_state_clears_cached_scan_lists_and_wizard_transients`.
- Pairing memakai **satu koneksi lockdown dan satu request `lockdown.pair()`**
  yang di-resend selama iOS melaporkan dialog Trust pending (commit `23ddd89`),
  bukan koneksi + sertifikat baru tiap 450 ms/12 s. `Command::PairUsb`
  menghentikan sesi aktif/connecting lebih dulu supaya dialog Trust tidak
  muncul di atas mirror yang masih jalan. Test
  `single_lockdown_pair_request_reuses_connection` (lihat `src/device/usb.rs`).
  Live 2027-01-02: dua siklus cabut/colok kabel USB saat aplikasi berjalan
  tidak memunculkan dialog Trust lagi di iPhone (pengguna mengonfirmasi tidak
  ada dialog Trust saat replug, `04:23Z` dan sesudahnya). Re-pair penuh lewat
  Settings `Ya, Re-pair` pada `05:45:05Z` memang memunculkan Trust lagi karena
  pairing lama dihapus bersama `data/`; pengguna menekan Trust + passcode,
  wizard 3 langkah selesai, dan stream USB kembali aktif (§17).
- Live pada salinan bersih `target/fresh-check` (PID 3408, tanpa `data/` lama):
  pengguna menyelesaikan wizard penuh. iPhone muncul otomatis di langkah 1,
  petunjuk Developer Mode tidak tampil saat aktif, semua perangkat Tailscale
  tampil; `settings.json` menyimpan `wizard_done: true`, `Widew`,
  `iPhone15,5`, `widi-iphone.parore-bushi.ts.net` / `100.83.41.24`; log
  `media stream up` 07:46:22Z. Log selama auto-scan pra-pairing mencatat
  `DeveloperModeStatus tidak terbaca: this request was prohibited` (sesi
  lockdown belum ada sebelum pairing); wizard tetap selesai. Wizard single-
  field baru juga terverifikasi fisik saat re-pair penuh 2027-01-02 (§17).

### 8. UI transparan, kontrol window, rail gating, dan modal
- **Backdrop transparan & kontrol window.** Hanya layar iPhone dan tombol
  floating yang digambar; tidak ada panel latar tambahan. Drag handle atas
  paling atas (`DragWindow`); window dapat digeser/di-resize/minimize/close
  lewat kontrol sendiri. Urutan tombol **close sebelum minimize** (rail utama
  maupun wizard). Tidak ada shadow di sekitar elemen floating. Test
  `transparent_backdrop_and_top_drag_handle`.
- **Window aspect-lock & ukuran awal.** `fit_work_aspect(work, 2/3)` dipakai
  saat start: tinggi penuh work area (taskbar/dock tidak tertutup), lebar
  mengikuti rasio, mengecil hanya jika lebar melebihi work area, lalu
  dipusatkan. Resize dari semua sisi/sudut mempertahankan rasio
  (`resize_aspect`), minimize `MIN_W=480`/`MIN_H=720` tanpa distorsi; maximize
  mem-fit tinggi work area dengan rasio tetap dan restore mengembalikan rect
  sebelumnya; hit resize disembunyikan saat maximized/di modal. Test
  `initial_rect_uses_full_work_height_and_keeps_aspect`,
  `resize_aspect_anchors_opposite_edges_and_corners`,
  `maximize_fits_work_area_without_covering_taskbar`.
- **Perubahan monitor/DPI/work area.** `WM_DPICHANGED`, `WM_DISPLAYCHANGE`,
  dan `WM_SETTINGCHANGE(SPI_SETWORKAREA)` memanggil
  `refit_for_display`/`constrain_aspect_rect`: jendela maximized di-fit ke work
  area monitor aktif dengan rasio tetap, jendela normal diperkecil sewajarnya
  lalu digeser penuh ke dalam work area (minimum 480x720 bila muat), restore
  maximized juga dikonstrain ke monitor baru, dan state minimized tidak
  disentuh. Test `display_changes_keep_window_inside_work_area_and_aspect_ratio`.
- **Rail top-aligned, gap setengah, gating.** `draw_rail` menaruh rail di
  `rail_x = stage_x + stage_w + gap` dan `y = stage_y` (bukan bottom); gap
  landscape 26 / portrait 21 (separuh nilai lama 52/42). Tombol kontrol
  (unlock, hardware buttons, brightness/extra) `enabled` hanya jika
  `connected && media_running && !settings_open && !cable_modal_open &&
  !wizard_open && !confirm_open`; settings hanya jika
  `!cable_modal_open && !wizard_open && !confirm_open`. Item disabled
  memakai `HitAction::Block` dan dirender redup. Drag handle tetap aktif;
  close/minimize tetap aktif. Urutan grup: window controls, unlock+home/lock,
  audio, brightness, hardware ekstra, settings. Test rail/render di
  `ui::widgets::tests` dan `ui::render::tests`.
- **Modal di tengah stage, bukan window.** Wizard, modal kabel, settings sheet,
  dan confirm modal diposisikan relatif terhadap stage (`draw_wizard`,
  `draw_cable`, `draw_confirm`, settings) dan di-clip ke mask stage; overlay
  status (connecting/error) dan alert juga stage-local.
- **Settings sheet 5 baris:** Re-pair, Tailscale ("Ganti"), field inline
  "PIN / Password" (masked dots + caret, placeholder "Kosong = tanpa"), "Hentikan
  layar", dan CTA yang berubah `"Simpan"` saat field kredensial dirty atau
  `"Selesai"` saat tidak. Menutup sheet lewat tombol close, Escape, atau toggle
  rail saat dirty mengirim `Command::SetUnlockSecret` dan membiarkan sheet
  terbuka sampai `settings_updated`/error; saat tidak dirty sheet menutup lokal
  (`settings_close_action`). Test
  `settings_sheet_exposes_idle_timeout_row_inside_stage`,
  `closing_settings_saves_a_dirty_credential_and_otherwise_closes_locally`.
- **Confirm modal yes/no.** Re-pair dari Settings atau modal kabel membuka
  modal konfirmasi di dalam stage (`ConfirmKind::{SettingsRepair, CableRepair}`);
  Yes menjalankan wipe/repair, No/Escape menutup. Modal kabel ditaruh setelah
  confirm sehingga confirm selalu tampil; `cable_gone`/`disconnected` hanya
  membersihkan `CableRepair` (tidak menyentuh `SettingsRepair`). Confirm
  di-clip ke stage dan memblokir hit di bawahnya. Test
  `confirm_modal_open_and_close_roundtrip`,
  `cable_disconnect_and_gone_clear_only_cable_confirmation`.
- **Cable modal menutup settings.** Event `cable_detected` menutup settings
  sheet, confirm, dan focus field lebih dulu; selama wizard terbuka event
  kabel diabaikan sepenuhnya. Test
  `cable_detected_closes_settings_and_confirm_and_ignores_open_wizard`.
- **Bukti visual fisik 2027-01-02** (`target/acceptance-20270102`, binary
  SHA-256 `B49C0CE6...7B098852C`, stream iPhone 15 aktif): screenshot
  `ifluent-current-3-20270102.png` menunjukkan stage dan rail sama-sama mulai
  di y=76–79 (top-aligned, bukan bottom), tombol close (x) di atas minimize (-),
  tidak ada tombol toggle clipboard di rail, dan celah stage ke glass rail
  ~13 px (21 design px × skala 0,577; setengah nilai lama 42). Sudut
  kanan-bawah stage rounded halus tanpa blackbar/tepi patah
  (`ifluent-corner-check-20270102.png`). Klik Settings rail `04:21:01Z`
  membuka sheet di tengah stage berisi Re-pair, Tailscale, field tunggal
  `PIN / Password`, `Hentikan layar` (1 menit), `Koneksi` (Kabel), dan CTA
  `Selesai`; kontrol unlock sampai brightness/extra tampak redup (disabled)
  sementara settings tetap aktif; klik `04:21:21Z` menutup sheet kembali ke
  stage (diverifikasi sampling piksel live; screenshot sheet tidak disimpan
  karena latar iPhone menampilkan foto pribadi).
- **Bukti fisik confirm Re-pair dan Settings ditutup prompt USB 2027-01-02**
  (`target/acceptance-20270102`, window `739x1108`): dari Settings yang terbuka,
  klik baris Re-pair `04:28:11Z` memunculkan kartu konfirmasi di dalam stage
  (`KONFIRMASI`, `Re-pair iPhone?`, `Ya, Re-pair`, `Batal`); klik `Batal`
  `04:28:21Z` menutup konfirmasi dan sheet Settings tetap terbuka. Sebelumnya
  dari modal kabel, klik `Re-pair` `04:26:24Z` memunculkan konfirmasi
  `Re-pair lewat kabel?` dengan `Ya, Re-pair`/`Batal`; `Batal` `04:26:39Z`
  kembali ke modal kabel. Tombol `Ya, Re-pair` dari modal kabel belum ditekan
  fisik; jalur modal kabel memakai command wipe/repair yang sama dengan
  Settings yang sudah terbukti fisik (§17) dan dicakup unit test. Lalu dengan Settings terbuka,
  kabel USB dicabut `04:29:13Z` (`video udp recv berhenti: adapter closed`) dan
  sesi fallback ke Wi-Fi lokal (`media stream up 04:29:14.771Z`); setelah kabel
  dicolok kembali, Settings otomatis tertutup dan modal kabel
  (`iPhone terhubung lewat kabel`, `Lanjut via kabel`/`Re-pair`) tampil di
  tengah stage dengan seluruh tombol rail termasuk Settings redup. Klik
  `Lanjut via kabel` `04:33:02Z` menutup modal dan menyambung USB
  (`media stream up 04:33:02.917Z`, `Wi-Fi lockdown & Remote Pairing siap lewat
  USB ... 04:33:03.193Z`). Pengguna juga mengonfirmasi tidak ada dialog Trust
  baru saat kabel dicolok ulang (`23ddd89`). Screenshot latar berisi konten
  pribadi dihapus setelah inspeksi.
- **Bukti fisik CTA Settings dan refit monitor/work area 2027-01-02**
  (`target/acceptance-20270102`, binary SHA-256 `DEBFDE3B...935F61`, data
  acceptance terpisah): sheet Settings awalnya menampilkan 6 titik dan CTA
  `Selesai`. Klik field `PIN / Password` + `WM_CHAR 'x'` mengubahnya menjadi
  7 titik dan CTA `Simpan` (dirty); setelah window kehilangan fokus,
  klik field kembali + `VK_BACK` mengembalikan 6 titik dan CTA `Selesai`,
  lalu klik `Selesai` menutup sheet tanpa menyimpan perubahan. Uji
  `SetWindowPos` ke 1800,-50 900x1350 lalu `WM_DISPLAYCHANGE` mengembalikan
  window ke 1181,32 739x1108 di dalam work area 0,32..1920,1140 dengan rasio
  tetap; window mini 10,10 100x150 lalu `WM_SETTINGCHANGE(SPI_SETWORKAREA)`
  menjadi 10,32 480x720; rect awal 590,32 739x1108 dipulihkan. Refit
  `WM_DPICHANGED` dan drag resize interaktif tetap diverifikasi unit test;
  screenshot sementara berisi konten pribadi dihapus setelah inspeksi.

### 9. Pairing, cancel, dan error state (live + audit)
- Pairing USB, `pair_progress`, `wizard_prepare` progress, DDI prepare,
  `wizard_ready`, `wizard_error` per field (`secret`/`tailscaleIp`/`pairing`/
  `readiness`), dan `pair_error` terverifikasi live pada sesi iPhone sebelumnya.
- `Re-pair` di modal kabel dan Settings memanggil `wipe_and_restart_wizard`
  (§17); audit race pairing/re-pair lengkap di §19.
- `wizard_paired` hanya di-set pada `PairDone Ok` (lewat `record_pair_done`);
  `start_pair` selalu clear dulu; `on_wizard_close` membatalkan prepare/pair
  yang sedang berjalan dengan menaikkan epoch masing-masing.
- **Identifier RPPairing per folder `data/`.** Sebelumnya
  `RpPairingFile::generate(sending_host)` menurunkan identifier (accountID di
  iPhone) dari `COMPUTERNAME`; dua folder `data/` di PC yang sama (misalnya
  live `target/release` dan acceptance `target/acceptance-20270102`) memakai
  identifier sama sehingga pairing ulang satu folder menimpa record RPPairing
  folder lain. Teramati 2027-01-02 09:15/09:18/09:21 UTC dengan binary
  `641FA194...E44FEA`: salinan acceptance ditolak
  `RPPairing validate_pairing ditolak iPhone: Pair verify failed` baik lewat
  Wi-Fi lokal maupun Tailscale. `usb::fresh_pairing_file` sekarang memakai
  `Settings.host_id` (UUID acak per `data/`, berganti saat re-pair) sebagai
  identifier dan tetap memakai `sending_host` untuk `sendingHost`/nama
  perangkat; record lama di `secrets.enc` tetap dipakai apa adanya untuk
  reconnect. Test `pairing_identifier_is_scoped_to_data_host_id`. Re-pair
  fisik dengan identifier baru belum dijalankan (butuh Trust + passcode
  pengguna).

### 10. Stage device dinamis, radius sesuai model, dan render 720p
- `src/specs.rs`: tabel product type iPhone/iPad termasuk seri 18:
  `iPhone19,4` = iPhone Duo (inner 7.6" 1878x2670, radius 79.27 pt /
  lebar 626 pt dari cover 59/466 karena radius inner belum dipublikasi),
  `iPhone19,2` = iPhone 18 Pro (6.3" 1206x2622, 62 pt / 402),
  `iPhone19,3`/`iPhone19,7` = iPhone 18 Pro Max (6.9" 1320x2868, 62 pt / 440),
  plus 18/17/16/Air/e, mini, Plus, SE, dan iPad. **Tidak ada identifier
  iPhone 18 base** di Apple/lineup/dataset saat ini; model tak dikenal jatuh ke
  fallback iPhone 6.1" 1179x2556 radius 55/393, iPad 11" 1640x2360 radius
  18/820. `DeviceSpec { name, inches, width_px, height_px, radius_pt,
  point_width, tablet }`, `aspect()`, `corner_ratio() = radius_pt / point_width`.
  Sumber angka: `aryansbtloe/apple-device-screen-specs` (`data/devices.json`,
  generated `2026-10-27`), cross-check `CopiaGo/device_info.rs`,
  ios-resolution.com, DeviceKit. Test `iphone_duo_and_18_pro_resolve`,
  `known_models_resolve_from_product_type`, `sizes_span_families_and_unknown_falls_back`.
- `src/ui/render.rs::geometry(vw, vh, spec, frame_aspect)`: diagonal fisik
  (`spec.inches * DESIGN_PX_PER_INCH = 272`) dan aspect frame live (fallback
  aspect native device) menentukan lebar/tinggi stage di dalam
  `AREA_PORTRAIT (192,108,786,1704)` atau `AREA_LANDSCAPE (80,140,2160,1640)`;
  di-clamp `fit = min(aw/w, ah/h, 1.0)` lalu dipusatkan; radius semula
  `spec.corner_ratio() * min(w, h)`. Mode landscape mengikuti aspect frame
  stream. Test `geometry_scales_with_attached_device_inches_and_radius`,
  `geometry_handles_ipad_and_live_frame_aspect`.
- **Stage integer `StagePx` dan tepi rounded bersih.** `Geo::stage_px()`
  membulatkan rect stage ke piksel integer (`x,y,w,h`); `stage_radius(px)`
  menskalakan rasio radius device terhadap ukuran stage aktual dan di-clamp ke
  `min(px.w, px.h)`. Semua layer stage (video, wizard, cable modal, settings,
  confirm, mask, stroke, hit rect) memakai `StagePx` yang sama; video stage
  di-mask rounded sebelum di-blit ke window, sehingga tidak ada edge pecahan /
  black bar di sudut bawah-kanan. Klip konten ke stage memakai mask yang sama.
- **Render 720p.** `swdecode::MAX_OUTPUT_SIDE = 1280` membatasi sisi terpanjang
  frame hasil decode/rotate (`scaled_dims`, round-half-up) sebelum diserahkan ke
  UI; perangkat tetap meng-encode resolusi native. Test `scaled_dims_cap_longest_side_at_720p`,
  `no_downscale_keeps_native_size_for_small_frames`,
  `downscale_fits_max_side_and_packs_rgba`. Pengukuran beban GPU/CPU
  kuantitatif dan validasi model selain iPhone 15 belum dijalankan.

### 11. Drag-in file Windows -> iPhone (domain Temporary iFluent)
- Win32 `DragAcceptFiles` + `WM_DROPFILES` di `src/ui/mod.rs` membaca path
  file dan mengirim `Command::UploadFiles { paths }`.
- `src/app.rs::start_upload` menjalankan upload per file lewat `src/files.rs`
  dan mengirim event `"upload"` lewat `Internal::Upload` bertanda
  `generation` + `upload_id`; UI memetakan ke kartu clipboard + toast.
  - Satu batch aktif per sesi: `ActiveUpload { id, cancel, done, total }`,
    `next_upload_id` monoton. Batch baru ditolak dengan notice info
    `"Unggahan sebelumnya masih berjalan..."` selama batch lama belum
    terminal (`upload_busy`).
  - `UploadMessage::Finished` dikirim lewat drop guard `UploadFinished` saat
    task selesai/exit dini. Event terminal (`done`/`cancelled`/`error`)
    menandai `cancel=true` namun id tetap dimiliki sampai `Finished` supaya
    notice terminal yang menyusul masih lolos; batch baru boleh langsung mulai
    dan event batch lama dibuang karena id tidak cocok (`apply_upload_message`).
  - `ClipboardCancel` / `cancel_clipboard` memanggil `cancel_active_upload`:
    id dihapus lebih dulu, cancel flag diset, dan event `"upload"` berphase
    `"cancelled"` dikirim dari progres terakhir. `teardown` meng-cancel upload
    aktif. `Internal::Upload` memvalidasi generasi sesi + generasi Active +
    id batch (`upload_event_is_current`) dan dropped bila tidak cocok.
  - `upload_payload` menghitung `pct` clamp 0..100 (done = 100 saat total 0)
    dan menyertakan `error` hanya bila ada.
  - Nama file dalam satu batch di-dedupe case-insensitive lewat
    `unique_upload_name` (`photo.jpg` -> `photo (2).jpg`, ekstensi terakhir
    dipertahankan, dotfile tanpa ekstensi) supaya file senama dari folder
    berbeda tidak bertabrakan di `iFluent/`. Drop > 4096 path hanya memproses
    4096 pertama dan menampilkan toast peringatan; drop saat window sedang
    closing diabaikan.
  - Test: `upload_batch_keeps_terminal_notice_and_drops_stale_ids`,
    `cancel_active_upload_clears_id_and_marks_cancel`,
    `upload_event_requires_matching_session_and_active_generation`,
    `upload_payload_computes_percentage_and_error`,
    `upload_names_are_deduped_case_insensitively_without_losing_extensions`,
    `upload_confirmation_requires_rwb_magic`.
- `src/files.rs` mengikuti wire `pymobiledevice3/remote/core_device/file_service.py`
  dan `go-ios/ios/fileservice`: RemoteXPC `com.apple.coredevice.fileservice.control`
  + TCP `com.apple.coredevice.fileservice.data`, satu `CreateSession` untuk
  domain `Temporary`, `ProposeFile` (file <= 500 B sebagai `FileData` inline,
  0 B lewat `ProposeEmptyFile`, selain itu header 40 byte `rwb!FILE` + stream
  256 KiB), konfirmasi 32 byte, cap 1 GiB dicek sebelum dialokasikan/ditulis
  (`MAX_FILE_SIZE = 1_073_741_824`), cancel flag dicek tiap chunk, progress per
  200 ms. Path remote `iFluent/<nama>`.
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
- **Root cause upload gagal (live 2027-01-02):** `CreateDirectory` tanpa
  `Mode` membuat `dtfileserviced` membuat folder `0o000` milik root sehingga
  `ProposeFile` ditolak (`Failed to create directory at path: iFluent`);
  `GetAttributes` mengembalikan JSON di field `Attributes` berupa XPC `Data`,
  sedangkan parser lama hanya membaca `String`, sehingga deteksi folder yang
  sudah ada dan `file_size` ikut gagal. Perbaikan di `src/files.rs` mengikuti
  `reference/agent-iphone/crates/agent-iphone-protocol/src/session.rs`
  (~7591-7615): `CreateDirectory` memakai `Mode: UInt64(0o755)`,
  `SetAttributes` menerapkan `permissions: 0o755, uid: 501, gid: 501` untuk
  folder baru maupun folder lama yang rusak, dan `reply_attributes` menerima
  `Data` maupun `String`. Toast error ganda dihapus (`on_upload_event` tidak
  lagi menambah toast saat notice error sudah tampil) dan log unggah
  ditambahkan. Test: `attributes_reply_accepts_device_data_bytes_and_strings`,
  `directory_requests_set_mode_and_mobile_attributes`,
  `directory_repair_detects_missing_mode_and_root_ownership`,
  `upload_error_event_and_notice_show_one_banner`.
- **Bukti fisik upload 2027-01-02**: sesi acceptance sebelumnya (binary
  SHA-256 `A9276AFD...3545A3E`, log `data/logs/ifluent-remote.log`) mencatat
  upload 86 B inline (`unggah dimulai/selesai: 1 file, 86 B`) dan 65.536 B
  streaming (`unggah selesai: 1 file, 65536 B`) berhasil ke
  `Temporary/iFluent`; kartu `Terkirim ke iFluent 86 B · selesai` dan satu
  banner sukses iOS-style terlihat saat inspeksi. Sesi acceptance final
  (`target/acceptance-20270102`, binary SHA-256
  `DEBFDE3B...935F61`) mencatat
  `unggah dimulai/selesai: 1 file, 65536 B ke Temporary/iFluent` pada
  `05:43:10Z`, yang dikonfirmasi pengguna sebagai drag sengaja. Sesi
  acceptance lama ditutup benar lewat `WM_CLOSE` (`engine requested exit` ->
  `UI loop ended`); screenshot sementara dihapus setelah inspeksi. Catatan:
  domain `Temporary` CoreDevice tetap tidak tampil di Files "On My iPhone"
  (root `/private/var/tmp/com.apple.CoreDevice`).

### 12. Auto-install dependensi saat launch
- `src/deps.rs`: `Prereq { AppleUsbmux, Tailscale }`. `usbmux_ready()` mengecek
  layanan `Apple Mobile Device Service` atau port TCP `127.0.0.1:27015` (300 ms);
  `tailscale_ready()` mengecek layanan `Tailscale`. Jika belum siap,
  `spawn_auto_install(on_failed)` (thread `ifluent-deps`, dipanggil dari
  `ui::run` setelah window siap dan `Command::Ready`, bukan dari `bootstrap()`)
  memasang lewat winget elevated: `ShellExecuteExW` verb `runas`,
  `SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC`, `SW_HIDE`,
  `WaitForSingleObject` 600 s, `GetExitCodeProcess`.
- Jika UAC ditolak (`ERROR_CANCELLED` 1223), `InstallError::UacDeclined`
  ditangani dengan menunggu 2 s lalu menanyakan UAC lagi terus-menerus sampai
  disetujui, dependensi terdeteksi aktif, atau aplikasi ditutup; log dibatasi
  tiap 15 percobaan. Exit 0 -> poll readiness 10x1 s; exit non-zero, timeout,
  layanan yang tetap belum aktif setelah poll, atau error lain -> `failed.push`
  dan lanjut ke prereq berikutnya.
- `ensure_dependencies()` mengembalikan label prereq yang gagal.
  `spawn_auto_install` memanggil callback `on_failed` sekali di thread worker
  (atau saat thread gagal dibuat) dan `failure_notice(failed)` menyusun pesan
  `Dependensi belum siap: ... Pasang manual lalu buka ulang aplikasi.`; UI
  `ui::run` meneruskannya sebagai event `notice {kind:"warning"}` sesudah
  `emit`/engine siap sehingga tidak hilang tertimpa `init_state` dan tidak lagi
  hanya tercatat di log.
- Test offline: argumen winget, quoting Windows, `build_parameters`,
  klasifikasi `ERROR_CANCELLED`, exit code, konstanta retry, urutan prereq
  (`missing_list_keeps_apple_before_tailscale`), dan
  `failure_notice_is_silent_when_ready_and_names_every_failed_prereq` (pesan
  senyap saat siap dan menyebut semua prereq gagal). Prompt UAC nyata tidak
  dijalankan di mesin ini (driver sudah terpasang).

### 13. Shortcut chord keyboard (Ctrl/Cmd+A, C, V, ...)
- `Command::RemoteKey` membawa `modifiers: Vec<String>`; UI mengirim modifier
  dari state tombol Ctrl/Win/Alt/Shift host. `HidJob::KeyCombo` menjalankan
  `Hid::press_combo`: menahan modifier (Ctrl/Win host -> iOS `cmd`, Alt ->
  `alt`, Shift -> `shift`), tap key, lepas modifier urutan terbalik, dengan
  cleanup best-effort bila ada error supaya modifier tidak nyangkut.
- `shortcut_key(vk)` memetakan tombol OEM punctuation (`0xBA..0xDE`, `0xE2`)
  dan numpad (`0x60..0x6F` digit/operator) ke nama karakter yang diterima
  `input::parse_key`, sehingga chord seperti Win+`;`, Win+Shift+`=`, atau
  numpad `-` dikirim sebagai HID usage nyata, bukan diabaikan/dianggap hex.
- Test `input::tests::shortcut_keys_and_modifiers_map_to_hid_usages` dan
  `ui::tests::shortcut_punctuation_and_numpad_map_to_real_hid_usages`.
- Bukti fisik 2027-01-02 (Notes iPhone terbuka, acceptance
  `target/acceptance-20270102`, binary SHA-256 `DEBFDE3B...935F61`): teks
  `alpha` diketik lewat HID; `Enter` membuat baris kedua; `Ctrl+V` menempel
  `alpha` di baris kedua; `Ctrl+Z` undo paste; `Ctrl+A` memilih teks;
  `Ctrl+C` menyalinnya ke clipboard PC (`clipboard_matches_alpha=True`,
  panjang 5). Modifier live disuntikkan sementara lewat `AttachThreadInput` +
  `SetKeyboardState` (Ctrl + high-bit `0xA2`), event tombol dikirim lewat
  `PostMessageW`, lalu keyboard state dipulihkan dan thread di-detach di
  `finally`. Mapping punctuation/numpad tetap dicakup unit test; chord utama
  Ctrl+A/C/V/Z dan Enter/End/teks terbukti di perangkat.

### 14. Prioritas koneksi: USB -> Wi-Fi lokal -> Tailscale
- `connect_plan(usb_attached, tailscale_configured)`: bila device terpasang
  lewat kabel, hanya `[Usb]` yang dicoba (tidak jatuh ke Wi-Fi saat kabel ada);
  tanpa kabel -> `[Wifi]` lalu `[Tailscale]` hanya jika IP Tailscale
  dikonfigurasi. `aggregate_connect_failures` menggabungkan pesan per transport.
  Test `connect_plan_prefers_usb_then_wifi_then_tailscale`,
  `connect_plan_uses_usb_only_when_cable_attached`,
  `aggregate_connect_failures_*`.
- **Probe kabel asinkron.** `poll_cable` tidak meng-`await usb::usb_present`
  di loop engine; ia men-spawn task dengan `cable_probe_id` baru dan epoch +
  generasi sesi. `Internal::CableProbe` hanya membersihkan
  `cable_probe_running` bila id cocok (probe basi tidak membuka kunci probe
  baru), lalu `apply_cable_probe` memakai `cable_probe_action` untuk
  memvalidasi epoch, generasi, `wizard_active`, kecocokan UDID +
  `wizard_done`, state `Connecting`, dan transport saat ini:
  `Ignore` / `UsbActive` (tandai hadir + tutup modal) / `Present` (tampilkan
  `cable_detected` sekali) / `Absent` (hapus presence + `cable_gone`).
- `poll_cable` menutup modal tanpa membuka yang baru saat wizard aktif, config
  kosong/`wizard_done` false (sekaligus membersihkan `cable_present`), state
  `Connecting`, atau transport sudah USB. `disconnect` menutup modal + emit
  `cable_gone` tetapi **mempertahankan** `cable_present` (komentar di kode)
  supaya disconnect manual saat kabel tetap tercolok tidak langsung memunculkan
  prompt lagi; `WizardOpen`/`WizardClose` me-re-arm dan probe `Absent`
  membersihkan. `Command::CableChoice` hanya diterima bila `cable_modal_open &&
  !wizard_active` (klik terlambat tidak men-teardown sesi hidup). Pilihan
  `"usb"` men-teardown sesi, bump `session_generation` + `connect_epoch`,
  drain event basi, lalu connect USB-only; `"repair"` memanggil
  `wipe_and_restart_wizard`.
- Test: `cable_probe_action_rejects_stale_and_connecting_states`,
  `poll_cable_closes_modal_without_valid_config_or_while_connecting`,
  `cable_probe_applies_only_current_context_and_suppresses_duplicates`,
  `stale_cable_probe_reply_does_not_clear_running_flag_early`,
  `disconnect_emits_cable_gone_and_retains_presence`,
  `cable_choice_requires_an_open_modal_and_closed_wizard`,
  `wizard_open_suppresses_cable_poll_and_wizard_close_rearms`.
- Bukti fisik 2027-01-02: setelah re-pair dengan kabel USB tercolok, Settings
  menunjukkan `Koneksi: Kabel` dan log mencatat
  `Wi-Fi lockdown & Remote Pairing siap lewat USB`; saat kabel dicabut sesi
  fallback ke Wi-Fi lokal (`media stream up` 04:29:14Z, §8). Bukti fisik
  2027-01-02 09:34-09:35 UTC dengan binary final
  `A4099C41...15309E782` dijalankan langsung dari
  `target\release\ifluent-remote.exe` (data live): sesi tersambung Wi-Fi
  lokal (`Wi-Fi lokal: 6 kandidat port 62078 di LAN` -> `media stream up`
  tanpa kabel), lalu drop 65.536 B via `WM_DROPFILES` ke window live mencatat
  `unggah dimulai/selesai: 1 file, 65536 B ke Temporary/iFluent` dalam 0,49 s.
  Transfer file lewat Wi-Fi lokal kini terbukti fisik; upload USB tetap bukti
  §11; transfer file lewat Tailscale belum diuji fisik.

### 15. Audio forwarding ke PC (AAC-ELD + WASAPI)
- Sumber protokol: `pymobiledevice3/remote/core_device/{aac_eld.py,audio_player.py,
  screen_stream.py,media_stream_offer.py}` dan `idevice` display stream.
- `src/display.rs` membuka UDP audio sender (port 50000), mengirim
  `build_screen_audio_offer` lalu `build_start_audio_parameters` pada call ID
  yang sama dengan video; RTP audio dipisah dari video, dan watchdog/stream
  start-stop memakai tag generasi sesi yang sama. `MediaHandle.audio` adalah
  `Arc<AudioGate>`; `MediaHandle::enable_audio()` membuka gate secara
  idempoten.
- `src/audio.rs`: `AudioDecoder` AAC-ELD (`AUDIO_ASC = [0xF8, 0xE6, 0x50,
  0x00]`, 48 kHz stereo, 480 samples/frame) dengan `rusty_aac = "=2.3.1"`, queue
  terbatas 24 frame (drop terlama), `AudioPlayer` WASAPI shared polling
  (`wasapi = "=0.29.0"`, `Win32_System_Com`, MTA COM guard) menulis sample ke
  default render device. `AudioGate` membuat thread/player WASAPI secara lazy
  pada `enable()` pertama dan membuang semua sample (`push`) sebelum enabled;
  `stop()` idempoten dan dipanggil dari `Drop`. Tidak ada output device -> log
  sekali dan video jalan terus.
- **Gating setelah automation.** `Active.audio_epoch` naik untuk tiap job
  `HidJob::Startup`/`ResumeUnlock`; HID worker hanya mengirim
  `Internal::AudioReady {generation, audio_epoch}` setelah job sukses dan tidak
  dibatalkan. Engine memvalidasi `audio_ready_is_current` (epoch bukan 0,
  `generation` cocok dengan `Active.generation` dan `session_generation`) lalu
  memanggil `media.enable_audio()`. Event dari pause/resume/reconnect/sesi lama
  diabaikan sehingga audio tidak terbuka untuk stream yang sudah basi.
- Audio mengikuti transport aktif yang sama dengan video (tunnel USB/CDTunnel,
  Wi-Fi lokal, atau Tailscale); tidak ada jalur Bluetooth.
- Test offline: decode/queue/ASC dan RTP payload,
  `audio_gate_is_lazy_drops_until_enabled_and_stops_cleanly`,
  `app::tests::audio_ready_matches_generation_and_epoch_only`, dan
  `app::tests::audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not`.
- Bukti fisik 2027-01-02: audio iPhone terdengar di PC setelah startup/resume
  automation (pengguna mengonfirmasi `Semua terkonfirmasi` untuk audio,
  brightness, dan volume), dan berhenti saat iPhone terkunci setelah close
  `WM_CLOSE` maupun force-close terkontrol `WM_ENDSESSION` (pengguna
  mengonfirmasi `Terkunci, audio berhenti`). Live acceptance memakai USB;
  audio lewat Wi-Fi lokal/Tailscale dan pengukuran latency/drift belum diuji
  terpisah secara fisik.

### 16. Startup automation dan stop prosedur (lock + unkeep-awake)
- **Auto start saat aplikasi dibuka.** `on_ready()` (setelah `init_state`)
  memanggil `begin_connect()` bila `wizard_done && has_pairing`; `start_active`
  lalu menjalankan startup setup. Audio forwarding tetap tertutup sampai
  automation sukses (§15).
- `HidJob::Startup { secret, audio_epoch }`: `queue_startup_setup()` menaikkan
  `Active.audio_epoch` lalu mengirim job setelah `start_active` untuk device
  berpasangan; `input::startup_setup` menerima `cancel` dan menjalankan
  `unlock(secret, cancel)` lalu 16x `brightness_down` + 16x `volume_down`
  (`STARTUP_LEVEL_DECREMENTS = 16`, urutan `startup_press_sequence`: brightness
  dulu, volume kemudian) lewat tombol Consumer HID 80 ms per tekan.
  `queue_startup_setup()` selalu mengirim job dengan `startup_secret(&Vault)`
  (`unwrap_or_default` -> string kosong bila tidak ada kredensial); `unlock("")`
  tetap wake + klik lalu 16 brightness + 16 volume decrement berjalan. Bila
  antrean HID sudah tertutup, kegagalan pengiriman dicatat warning.
- **Resume auto-unlock.** `resume()` membuka display dengan generasi yang sama,
  mereset baseline frame/idle, men-spawn worker HID baru, menaikkan
  `Active.audio_epoch`, dan mengirim `HidJob::ResumeUnlock { secret, audio_epoch }`
  (kredensial kosong tetap wake + klik). `unlock()` saat stream pause memanggil
  `resume()` alih-alih mengirim unlock ke worker yang tidak ada.
- **Pembatalan aman HID.** `HidHandle` membawa `tx` input, `lock_tx` prioritas,
  `cancel: watch::Sender<bool>`, dan task. `input::pause` memakai loop
  `sleep_until(deadline)` + `cancel.changed()` sehingga pembatalan membangunkan
  tunggu settle segera, dan channel cancel yang tertutup mengembalikan
  `HID_CANCELLED` (bukan dianggap selesai normal). `unlock`, `type_text`, dan
  `startup_setup` memeriksa `cancel` di antara complete HID report/tombol
  sehingga stop tidak meninggalkan key/button tertahan. `execute_hid_job`
  membuang hasil dan tidak mengirim `AudioReady`/notice sukses bila cancel
  sudah aktif.
- **Stop prosedur.** Tidak ada lagi job `HidJob::Lock` di antrean input.
  `stop_hid` membersihkan `SyncAwake`, mengirim `cancel = true`, mengirim ack
  Lock lewat `lock_tx`, menunggu ack `HID_STOP_TIMEOUT` (2 s), drop `tx`/
  `lock_tx`, lalu join/abort worker dalam `HID_STOP_JOIN_TIMEOUT` (3 s). Worker
  `hid_worker` membuang job input yang belum dieksekusi saat cancel dan
  melayani Lock lewat `fulfill_lock`/`lock_before_stop`/`press_lock` (hold
  250 ms, retry sekali dengan Indigo baru bila cooldown) di
  `connect_or_serve_lock` atau loop utama; `connect_or_serve_lock` memilih
  `lock_rx` secara biased terhadap `Hid::connect` sehingga connect Indigo yang
  menggantung tidak menahan Lock. `HidConnectOutcome::Connected(Box<Hid>)`
  dipakai agar enum tidak memicu clippy `large_enum_variant`.
- **Retry automation dan keep-awake.** Kegagalan connect Indigo sementara untuk
  `HidJob::Startup`/`ResumeUnlock` tidak membuang job: job disimpan sebagai
  `pending_auto` dan dicoba ulang tiap `HID_RECONNECT_BACKOFF` (1 s); setelah 3
  kegagalan berturut-turut dikirim satu `HidNotice {kind:"warning"}` bahwa
  otomasi masih dicoba ulang. Keep-awake clipboard memakai
  `connect_or_serve_lock` (bukan `Hid::connect` langsung), memeriksa cancel
  sebelum pulse, dan membungkus `keep_awake_pulse` dengan timeout
  `KEEP_AWAKE_PULSE_TIMEOUT` (1 s); error/timeout membuang koneksi Indigo dan
  retry setelah `HID_KEEP_AWAKE_RETRY` (5 s), sehingga pulse yang menggantung
  tidak menahan input maupun Lock saat stop.
- `teardown(active)` berurutan: cancel upload aktif, abort wake task, clear
  awake, `clipboard.stop().await`, `stop_hid`, lalu `media.stop().await`;
  `stop_media` memanggil `stop_hid` sebelum `media.stop()` dan drain event
  media. Shell close memberi `CLOSE_GRACE` 15 s (komentar di `src/ui/mod.rs`:
  budget clipboard 2 s + Lock ack 2 s + HID join 3 s + media 2 s + join) agar
  proses tidak keluar sebelum Lock sampai ke iPhone. `WM_QUERYENDSESSION`
  mengembalikan TRUE; `WM_ENDSESSION` (`wparam != 0`) memanggil
  `request_close()` lalu menunggu event `exit` engine tanpa nested message
  loop sampai `CLOSE_GRACE`, lalu `quit()`, sehingga shutdown/logoff Windows
  menjalankan prosedur stop yang sama.
- Live 2027-01-02: unlock dari PC; lock manual lewat rail; resume setelah
  idle timeout berhasil auto-unlock dari layar mati ke home screen
  (`ifluent-idle-resumed-unlocked-20270102.png`, log `media stream up`
  02:58:31Z setelah Lock 02:57:06Z). Relaunch acceptance tanpa interaksi
  otomatis connect, auto-unlock ke home screen, dan menjalankan startup setup
  (brightness/volume floor + audio forward); pengguna mengonfirmasi
  `Semua terkonfirmasi`. `WM_CLOSE` ke PID 27012/hwnd 13962384 pada
  `05:42:02Z` selesai 0,47 s dengan log `window close requested` ->
  `engine requested exit` -> `UI loop ended, exiting`; pengguna mengonfirmasi
  iPhone terkunci dan audio berhenti. Force-close terkontrol: relaunch
  PID 11408/hwnd 29428788 auto-connect/unlock (`media stream up`
  `05:42:46Z`), `WM_QUERYENDSESSION` mengembalikan 1, `WM_ENDSESSION` wparam=1
  pada `05:43:13Z` selesai 0,37 s dengan urutan stop yang sama; pengguna
  mengonfirmasi iPhone terkunci dan audio berhenti. Jalur
  `Command::Disconnect` berbagi teardown yang sama dan diuji unit test;
  disconnect manual murni tanpa exit belum diuji fisik terpisah.

### 17. Re-pair menghapus `data/` dan mengulang wizard
- Modal kabel saat device terpasang menawarkan `"Lanjut via kabel"`
  (`CableUsb`) dan `"Re-pair"` (`CableRepair` -> confirm Yes -> `"repair"`).
  Settings juga memakai confirm yes/no sebelum `Command::Repair`.
- `Engine::wipe_and_restart_wizard()`: men-cancel + bump `pair_epoch`/
  `prepare_epoch`/`connect_epoch`/`usb_scan_epoch`/`ts_scan_epoch`, cancel flag
  prepare baru, teardown sesi hidup (termasuk upload aktif), bump
  `session_generation`, invalidasi probe, tutup modal kabel + emit `cable_gone`
  bila terbuka, set `wizard_active = true`, emit `disconnected` +
  `media_state`, `logging::detach()`, `paths.wipe_data()` (hapus entri di bawah
  `<exe>/data/`, buat ulang struktur), `config.reset()`, `vault.reset()`, emit
  status idle + `init_state`. `init_state` otoritatif membuat UI
  `reset_wizard_session()` membuka wizard di langkah 1 dan mengosongkan cache
  scan/pilihan.
- Test `wipe_and_restart_wizard_bumps_epochs_and_rejects_stale_pair_done`
  memverifikasi pairing lama, config, secret, file scratch terhapus, host ID
  baru, dan hasil pairing basi ditolak; `repair_command_wipes_data_and_marks_wizard_active`,
  `wipe_data_removes_files_and_recreates_the_tree`.
- Bukti fisik 2027-01-02: modal kabel `Re-pair` membuka konfirmasi
  `Re-pair lewat kabel?` (`Ya, Re-pair`/`Batal`), `Batal` kembali ke modal
  kabel; Settings `Re-pair` membuka konfirmasi `Re-pair iPhone?`
  (`Ya, Re-pair`/`Batal`), `Batal` mempertahankan sheet Settings. `Lanjut via
  kabel` menyambung ulang USB (`media stream up` + Wi-Fi lockdown siap lewat
  USB). Lalu dari Settings, `Ya, Re-pair` ditekan pada `05:45:05Z`: log
  mencatat `data pairing dihapus; wizard dimulai ulang`, `secrets.enc` lama
  hilang, `key.bin`/`settings.json` dibuat ulang dengan `host_id` baru
  `4F3C12BC-E955-4F0C-BCC5-8D793330CD7D`, dan `data/tools/tailscale.exe`
  terekstrak ulang otomatis. Wizard 3 langkah dijalankan fisik: `Pair iPhone`
  -> `Menunggu Trust` -> pengguna menekan Trust + passcode (`lockdown pair
  diterima` `05:45:57Z`) -> Developer Mode/DDI siap -> pilih Tailscale
  `widi-iphone` -> isi PIN/password langsung di field aplikasi + `Selesai` ->
  `media stream up` `05:47:14Z` dan `Wi-Fi lockdown & Remote Pairing siap
  lewat USB` `05:47:15Z` dengan home screen unlocked. Settings pasca-repair
  menunjukkan `Koneksi: Kabel` dan `PIN / Password` 6 titik. Screenshot
  sementara dihapus setelah inspeksi. `Ya, Re-pair` dari modal kabel belum
  ditekan fisik, tetapi memakai command wipe/repair yang sama dan dicakup
  test Engine/UI.

### 18. Wizard iOS 27-style glass header dan in-screen alerts
- `src/ui/wizard.rs` (commit `ff4ca6e`): tiap langkah punya `step_header`
  (tile ikon gradien, eyebrow, judul, lead, segmen progres); `Op::Hero`, ikon
  `cable`/`globe`, kartu frosted gradient, `shade` tint dua arah; kartu
  diposisikan stage-local memakai `StagePx`, di-clip ke layar, dengan halo tint
  dan scrollbar. Wizard kini memakai satu field kredensial (bukan PIN +
  password terpisah) dan modal kabel/confirm memakai stage yang sama.
- `src/ui/render.rs` (commit `dd39b6a`): `AlertEntry { message, kind, created,
  lifetime, fade }`; `alert_entries()` menggabungkan notice + toast, dedupe
  pesan sama, terbaru dulu, maksimal 3; `draw_alerts` stage-local di atas (y 28),
  lebar `(stage_w - 48).clamp(200, 720)`, radius 42, kartu frosted, tile 80x80
  radius 20, judul "iFluent Remote" + "sekarang", pesan wrap 25 px, animasi
  slide/fade di-clip mask stage; dipanggil di `draw_main`, `draw_wizard`,
  `draw_cable` sebelum mask. Test
  `alerts_dedupe_notice_and_toast_with_same_message`,
  `alerts_are_newest_first_and_capped`, `alert_kinds_follow_notice_severity`,
  `render::tests::notifications_render_inside_the_phone_stage`.
- Bukti fisik 2027-01-02: setelah wipe re-pair, banner iOS-style in-screen
  `iFluent Remote / Data pairing dihapus. Jalankan wizard ulang lewat USB.`
  tampil di atas wizard; banner sukses upload `Terkirim ke iFluent
  86 B · selesai` juga tampil di sesi acceptance sebelumnya. Screenshot
  sementara dihapus setelah inspeksi; dedupe/limit/severity tetap dicakup
  unit test.

### 19. Audit race: pairing, re-pair, koneksi, upload, clipboard, HID, cable, UI
Prinsip: engine loop tetap single-task, tetapi semua task spawned (connect,
scan, prepare/pair, probe kabel, USB wake, upload, clipboard, HID worker, media
watchdog, DDI helper) dapat mengirim event basi. Setiap event membawa identitas
(epoch/generation/id) dan engine memvalidasinya sebelum menyentuh state; channel
di-drain saat teardown/start komponen baru supaya event lama tidak terbaca
sebagai event baru.

- **Pairing / prepare.** `pair_epoch` + `pair_cancel` baru tiap `start_pair`;
  `PairDone` epoch basi atau saat `pair_running` false dibuang tanpa menyimpan;
  cancel mengirim `pair_error` "Pemasangan dibatalkan." tanpa menyimpan.
  `WizardPrepareDone` epoch basi, cancel, atau saat `prepare_running` false
  dibuang. `start_pair` selalu clear `wizard_paired`/`wizard_ready`/
  `prepare_running` dan bump `prepare_epoch` sehingga hasil prepare lama tidak
  meng-arm readiness; `wizard_paired` hanya di-set pada sukses. Progress
  pairing/prepare sekarang lewat `Internal::PairProgress`/
  `Internal::WizardPrepareProgress` (epoch + `wizard_id` + running/cancel dicek
  di engine loop), bukan closure yang menulis event langsung; UI memvalidasi
  `wizard_event_is_current` + state `pair_running`/`prepare_running` masing-
  masing, dan `wizard_ready`/`wizard_prepare_error` diabaikan selama
  `pair_running`. `FinishWizard` diabaikan saat pairing atau prepare berjalan.
- **Urutan intent setelah await (deferred).** Engine loop memakai
  `tokio::select! { biased; ... }` dengan branch command lebih dulu sehingga
  `WizardClose` yang sudah antre menang atas `PairDone` yang antre bersamaan
  (test `queued_wizard_close_wins_over_queued_pair_done`). Handler async
  (`PairUsb`, `FinishWizard`, `CableChoice("usb")`) tidak melanjutkan aksi
  setelah `disconnect(...).await` bila command baru masuk selama await: command
  di-drain ke `backlog` lebih dulu, lalu lanjutan disimpan sebagai `Deferred`
  (`StartPair`, `FinishConnect`, `CableUsbConnect`) dan divalidasi ulang
  terhadap epoch/state (`pair_intent_epoch`/`connect_intent_epoch`, wizard id,
  `pair_running`, `Idle`, `wizard_active`). `WizardClose`/`CancelPair` membuang
  `StartPair` tertunda (cancel mengirim `pair_error` "Pemasangan dibatalkan."
  agar spinner UI bersih), `FinishConnect` sengaja tidak mensyaratkan
  `!wizard_active` agar auto-connect setelah `FinishWizard` bertahan saat
  `WizardClose` antre, sedangkan `Disconnect`/`WizardOpen`/
  `wipe_and_restart_wizard` membatalkannya. Test:
  `deferred_pair_start_is_dropped_when_wizard_close_queued_during_teardown`,
  `deferred_pair_start_is_cancelled_by_queued_cancel_pair`,
  `finish_wizard_auto_connect_survives_queued_wizard_close`,
  `finish_wizard_auto_connect_is_dropped_after_queued_disconnect`,
  `cable_usb_deferred_connect_is_dropped_when_wizard_opens`.
- **Wizard close/open.** `Command::WizardOpen`/`WizardClose` disinkronkan ke
  `wizard_active` engine; `on_wizard_open` invalidasi probe + tutup modal kabel
  dan, bila `id` baru berbeda dari `wizard_id`, memanggil `cancel_wizard_tasks()`
  (cancel flag baru, bump `prepare_epoch`/`pair_epoch`, abort handle task, clear
  `wizard_paired`/`wizard_ready` bila prepare in-flight) sebelum memasang id
  baru; `on_wizard_close` memanggil helper yang sama sehingga task basi tidak
  menjadi ready atau menyimpan record setelah wizard ditutup. `wizard_ready`
  yang sudah selesai tanpa prepare berjalan dipertahankan. UI `close_wizard()`
  mengirim **hanya** `Command::WizardClose` (tanpa `CancelPair` terpisah) dan
  mencerminkan pembersihan state yang sama. Engine menandai semua event
  wizard-scoped (`pair_progress`, `wizard_prepare_progress`, `wizard_ready`,
  `wizard_prepare_error`, `pair_error`, `wizard_done`, `wizard_error`) dengan
  `wizardId`; UI `wizard_event_is_current` menyaring event dari id lama untuk
  seluruh event itu termasuk `wizard_done` (settings/buttons/flag global tetap
  di-merge, tetapi wizard yang baru dibuka tidak ditutup dan `prepare_*`/
  `finish_pending` tidak disentuh). `on_wizard_open`/`on_wizard_close` memanggil
  `invalidate_scan_epochs()` sehingga hasil `usb_list`/`tailscale_list` yang
  in-flight tidak mengisi cache atau spinner wizard baru; `close_wizard()` UI
  membersihkan `usb_scan_pending`/`next_usb_scan`/`ts_scan_pending`/`next_ts_scan`.
  `init_state`/reset wizard menutup settings sheet dan membuang pending save.
  `Command::PairUsb` diabaikan bila
  `wizard_active` false; `start_wizard_prepare` butuh `wizard_active` dan
  menolak saat `pair_running`; `poll_cable`/`cable_probe_action`/`cable_choice`
  ("usb") menolak saat `pair_running` (`"repair"` tetap boleh membatalkan
  pairing); `manual_connect` menolak saat `wizard_active`/`pair_running`;
  timer reconnect di `tick()` tetap armed selama wizard terbuka dan hanya
  menembak setelah wizard tutup saat Idle dan tidak pairing.
- **Koneksi.** `connect_epoch` + `connect_cancel` baru tiap `begin_connect`;
  `ConnectDone` epoch basi/ketika state bukan `Connecting` dibuang. Progress
  koneksi lewat `Internal::ConnectStatus { epoch, .. }` dan hanya diteruskan
  saat epoch cocok dan state masih `Connecting`, sehingga task DDI/connect yang
  selesai setelah disconnect tidak melukis status lama. `begin_connect`
  meng-invalidasi probe kabel yang in-flight sebelum spawn task. `disconnect`,
  wipe, `start_active`, `resume` gagal, `handle_clipboard_signal` menaikkan
  `session_generation`, meng-invalidasi probe kabel, dan drain stale events.
- **Sesi aktif.** `Active.generation` + `session_generation` memvalidasi
  `HidNotice`, `ClipboardEvent`, `ClipboardSignal::SessionLost`, `MediaEvent`
  (stall/error), `Internal::Upload` (`upload_event_is_current`). Drain
  `drain_stale_events()`/`drain_media_events()` sebelum start komponen baru.
  `MediaEvent::Stalled` generasi lama diabaikan (`stale_media_stall_is_ignored`).
- **Audio gating & HID worker.** `Internal::AudioReady` memvalidasi
  `generation` + `audio_epoch` (`audio_ready_is_current`); epoch naik untuk
  tiap `Startup`/`ResumeUnlock`, hasil job cancel tidak dikirim, dan `cancel`
  channel tertutup menolak pause lebih awal. `stop_hid` memakai `lock_tx`
  prioritas + `cancel` watch; `connect_or_serve_lock` dan loop worker melayani
  Lock tanpa menunggu antrean input/automation, dan keep-awake dibatasi timeout.
  Test: `audio_ready_matches_generation_and_epoch_only`,
  `audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not`,
  `stop_hid_cancels_then_serves_priority_lock_ahead_of_queued_input`,
  `input::tests::cancellation_wakes_long_pauses_without_sending_anything`,
  `input::tests::closed_cancel_channel_aborts_pause_instead_of_returning_early`,
  `audio::tests::audio_gate_is_lazy_drops_until_enabled_and_stops_cleanly`.
- **Media / decoder.** `VideoBus` memberi token `stream` per `start_stream`;
  `publish_frame`/`set_rotation`/`clear_stream` menolak token lama, dan
  `MediaHandle::stop` memakai `clear_stream(token)` sehingga worker decoder,
  rotation loop, atau clear terlambat tidak bisa menimpa stream baru.
  `SoftwareDecoder` memeriksa flag alive dengan Acquire/Release dan membawa
  token yang sama; `MediaHandle::start` menunda `start_stream` sampai semua
  handshake fallible sukses. Jika video offer/start gagal setelah audio stream
  dimulai, `stop_started_stream` melepas sesi device dengan timeout sebelum
  error dikembalikan.
- **Clipboard.** Event dan signal bertanda generasi; `SyncAwake` hanya
  diperpanjang event Progress non-terminal dari generasi aktif.
- **Upload.** Id batch + cancel flag + `Finished` drop guard; batch baru boleh
  mulai segera setelah event terminal; trailing notice batch lama lolos hanya
  bila id masih pemilik; event/notice/Finished dari id lama dibuang; teardown
  dan `ClipboardCancel` membersihkan id lebih dulu lalu mengirim `"cancelled"`.
- **Cable.** `cable_epoch`, `cable_probe_id`, `session_generation`,
  `cable_probe_action` (8 argumen, termasuk `pairing`; §14). Probe basi tidak
  membersihkan flag probe baru, tidak mengubah modal, dan diabaikan saat
  wizard terbuka atau pairing berjalan. Probe kini tetap berjalan saat sesi USB
  aktif: `UsbActivePresent` mempertahankan presence dan menutup prompt,
  sedangkan `UsbActiveAbsent` membersihkan presence, menutup prompt, lalu
  menjalankan `fallback_from_usb_unplug` (teardown sesi USB dan reconnect
  `NetworkOnly` ke Wi-Fi lalu Tailscale, tanpa kembali ke USB).
  `network_only_reconnect` dipertahankan setelah fallback sehingga retry
  otomatis berikutnya tetap `NetworkOnly`; flag dibersihkan saat pengguna
  memilih USB dari prompt (`CableChoice("usb")`), manual connect, wizard
  open/pair, wipe/re-pair, dan saat transport USB benar-benar aktif. Timer
  reconnect di `tick()` tetap armed dan tidak menembak selama wizard atau modal
  kabel terbuka (termasuk prompt replug), jadi prompt tidak hilang sendiri dan
  tidak ada koneksi USB diam-diam di belakangnya. `set_usb_presence`
  menerbitkan `usb_presence {present}` hanya saat berubah dan `init_state`
  membawa `usbPresent`; UI menyimpan `usb_present`, baris Re-pair Settings
  hanya bisa di-hit/dirender aktif saat presence true, konfirmasi Re-pair
  ditutup saat kabel dicabut, dan `Command::Repair` divalidasi ulang di engine
  (tanpa `cable_present` hanya notice, tidak wipe). `disconnect` manual tetap
  mempertahankan `cable_present` dengan alasan terdokumentasi, sedangkan wizard
  open/close (hanya bila wizard benar-benar aktif), wipe, finish, dan config
  tidak valid membersihkannya; `WizardClose` tanpa wizard terbuka (mis. lintasan
  `init_state` saat start pada device berpasangan) tidak menghapus presence USB
  sesi hidup. `cable_choice`
  divalidasi terhadap modal terbuka + wizard tertutup; opsi `"usb"` ditolak saat
  `pair_running`, opsi `"repair"` tetap boleh membatalkan pairing lalu wipe.
  `Command::PairUsb` hanya diproses saat wizard aktif, menghentikan sesi hidup
  dulu, dan menolak saat `pair_running`; `frame` tombol Re-pair dari Settings
  tidak lagi membuka wizard di UI sebelum `init_state` otoritatif.
- **Scan.** `usb_scan_epoch` dan `ts_scan_epoch` terpisah; hasil basi dibuang
  (`stale_scan_results_are_dropped_by_epoch`); `init_state` mengosongkan cache
  daftar/pilihan di UI. `Command::ListUsb`/`Command::ListTailscale` diabaikan
  saat `wizard_active` false sehingga perintah scan yang terlambat tidak
  menjalankan CLI/ekstraksi setelah wizard ditutup atau di tengah wipe
  (`scan_commands_are_ignored_while_the_wizard_is_closed`).
- **Pairing vs reconnect/config.** `PairUsb` membersihkan `reconnect_at` dan
  `backoff_attempt` (saat sudah wizard aktif dan tidak sedang pairing) sebelum
  disconnect/`start_pair`; `start_pair` juga membersihkannya; `begin_connect`,
  `schedule_reconnect`, `manual_connect` menolak selama `pair_running`;
  `ConfigStore::update_if` memeriksa predicate di bawah lock settings sebelum
  persist sehingga `ReconnectCtx::remember_wifi_ip` yang selesai setelah
  re-pair wipe tidak bisa menulis `wifi_ip` lama ke `data/` baru (test
  `update_if_rejects_stale_host_after_reset`,
  `remember_wifi_ip_ignores_a_stale_host_after_repair`).
- **Settings credential reply.** `open_settings`/`close_settings` membuang
  `settings_secret_pending`; `settings_close_action` mencatatnya sebelum
  mengirim `SetUnlockSecret`. Pada `settings_updated`, `has_unlock` selalu
  diterapkan; reply yang cocok dengan pending menutup sheet hanya jika field
  tidak diedit lagi selama menunggu, reply lama atau dari editor yang sudah
  ditutup/dibuka ulang hanya memperbarui `settings_secret_original` (dan
  menyinkronkan editor hanya bila tidak dirty), membiarkan edit serta sheet
  terbuka. `SetUnlockSecret` yang ditolak validasi/vault/save selalu mengirim
  `settings_updated {ok:false, error, attempted}` berisi nilai mentah yang
  dicoba; UI membuang `settings_secret_pending` hanya bila `attempted` cocok
  (fallback membuang bila field lama tidak ada) sehingga kegagalan save lama
  tidak membatalkan save baru yang masih in-flight, tanpa menutup sheet atau
  menimpa edit yang belum tersimpan. Test
  `stale_settings_updated_does_not_clobber_a_newer_credential_edit`,
  `stale_settings_reply_after_cable_close_and_reopen_does_not_close_or_clobber`,
  `stale_failed_settings_reply_preserves_a_newer_pending_save`,
  `failed_settings_reply_clears_pending_without_closing_the_sheet`.
- **Disk / wipe vs helper latar.** `paths::lock_data_disk()` (mutex global)
  menyerialisasi `wipe_data` terhadap penulis `data/`: ekstraksi DDI
  (`ddi::unpack_embedded` mengambil lock lalu cek ulang cancel; cancel sebelum/
  saat menulis menghapus staging `tmp-27C47`, cancel setelah rename menghapus
  cache; `load_assets` memeriksa cancel sebelum/sesudah verifikasi cache),
  ekstraksi `tailscale.exe` (`ensure_embedded`), dan logger
  (`SharedFile::write`/`flush` reopen malas, `detach`). `wipe_data` menahan
  lock selama `logging::detach_for_wipe()` lalu hapus/rebuild `data/`; urutan
  lock selalu disk lalu sink log (tidak ada `tracing` di dalam lock disk) agar
  tidak deadlock rekursif. `AppPaths::write_atomic` juga mengambil
  `lock_data_disk()` dan memakai suffix temp unik (`TEMP_COUNTER`) sehingga
  penulisan settings/key/secrets tidak bisa mendarat saat wipe dan dua
  penulisan bersamaan tidak bertabrakan. `ConfigStore::update`/`update_if`/
  `reset`/`open` menahan lock `inner` selama `persist_locked(&Settings)`
  sehingga update engine dan task latar tidak bisa menulis urutan terbalik
  (state lama menimpa state baru); `Vault::save`/`load`/`reset` menahan lock
  `key` selama I/O file sehingga reset tidak meninggalkan kunci baru dengan
  ciphertext lama atau menerima tulisan kunci lama yang terlambat. Urutan lock:
  config/vault lalu disk; disk tidak pernah mengambil config/vault. Scan
  Tailscale (`tailscale::list_devices`) berjalan lewat `run_cli` yang membawa
  receiver cancel, membunuh dan me-reap child (`start_kill` + `wait`) saat
  cancel/timeout; engine menyimpan `ts_scan_cancel`/`ts_scan_task`,
  `invalidate_scan_epochs` mengirim cancel, `stop_tailscale_scan` menunggu task
  selesai sebelum `wipe_data`, dan `spawn_tailscale_list` menghentikan scan
  lama lalu merantai `JoinHandle`-nya sebelum memulai scan baru. Test
  `device::ddi::tests::cancelled_extraction_leaves_no_cache_or_staging`,
  `device::tailscale::tests::cancelled_list_devices_does_not_extract_or_spawn`,
  `app::tests::rescan_tailscale_cancels_previous_and_chains_handle`,
  `stop_tailscale_scan_signals_cancel_and_reaps_task`.
- **Klasifikasi penolakan pairing.** `validate_pairing` hanya menganggap
  `RemotePairingError::PairVerifyFailed`/`PairingRejected` (atau string
  setara) sebagai penolakan permanen; timeout, socket, dan error protokol
  dianggap transien sehingga tidak memicu status "pasangkan ulang lewat USB"
  palsu saat Wi-Fi/Tailscale sedang naik. Test
  `validate_pairing_only_marks_explicit_rejections_permanent`,
  `rejected_connect_error_is_permanent_and_transient_is_not`.
- **Modal/UI.** `cable_detected` menutup settings + confirm + focus dan
  diabaikan saat wizard terbuka; `cable_gone`/`disconnected` hanya membersihkan
  confirm `CableRepair`; `pair_done` pada wizard tertutup tidak membuka/
  memajukan wizard; event prepare/pair progress diabaikan saat wizard tertutup;
  `pair_progress` setelah cancel diabaikan sampai `pair_done` membersihkan
  flag; clip-card dibersihkan pada `disconnected` dan `media_state` non-running
  `stalled`/`error`/`reconnecting`/`disconnected`, tetapi dipertahankan saat
  `paused`/`idle`; `init_state` membersihkan seluruh state transient + cache
  scan; dirty credential disimpan saat sheet ditutup lewat jalur apa pun.
- **Frame-still idle.** Timeout tidak lagi dipicu input PC; helper
  `note_stream_activity`/`idle_timeout_expired` diuji untuk frame sama, frame
  baru, awake, media pause, `0` always-on.
- **Test race utama.** `app.rs`: `stale_connect_done_is_dropped_by_epoch`,
  `stale_connect_status_is_dropped_by_epoch_and_state`,
  `begin_connect_invalidates_an_inflight_cable_probe`,
  `stale_scan_results_are_dropped_by_epoch`,
  `wizard_close_and_open_invalidate_inflight_scan_epochs`,
  `stale_session_notices_and_clipboard_events_are_dropped`,
  `stale_media_stall_is_ignored`,
  `finish_keeps_active_only_for_settings_shortcuts_on_a_live_session`,
  `finish_wizard_is_ignored_while_pair_or_prepare_runs`,
  `stale_pair_done_is_dropped_without_saving_records`,
  `pair_and_prepare_done_require_their_running_state`,
  `cancelled_pair_done_reports_error_without_saving_records`,
  `stale_wizard_prepare_done_is_ignored`,
  `stale_pair_and_prepare_progress_are_dropped_by_epoch_and_state`,
  `start_pair_invalidates_prepare_state_and_uses_a_fresh_cancel_flag`,
  `wipe_and_restart_wizard_bumps_epochs_and_rejects_stale_pair_done`,
  `wizard_open_suppresses_cable_poll_and_wizard_close_rearms`,
  `upload_batch_keeps_terminal_notice_and_drops_stale_ids`,
  `cancel_active_upload_clears_id_and_marks_cancel`,
  `upload_event_requires_matching_session_and_active_generation`,
  `upload_payload_computes_percentage_and_error`,
  `pair_progress_is_suppressed_once_cancelled`,
  `frame_still_timeout_ignores_same_frame_and_pc_input`,
  `cable_probe_action_rejects_stale_and_connecting_states`,
  `poll_cable_closes_modal_without_valid_config_or_while_connecting`,
  `cable_probe_applies_only_current_context_and_suppresses_duplicates`,
  `stale_cable_probe_reply_does_not_clear_running_flag_early`,
  `disconnect_emits_cable_gone_and_retains_presence`,
  `connect_plan_for_mode_honors_usb_and_network_only`,
  `repair_command_requires_usb_presence_before_wiping_data`,
  `usb_presence_is_published_on_change_and_in_init_state`,
  `usb_unplug_fallback_starts_network_only_connect`,
  `usb_unplug_fallback_retries_network_only_and_preserves_replug_prompt`,
  `cable_choice_usb_clears_network_only_reconnect_mode`,
  `reconnect_timer_waits_while_cable_prompt_is_open`,
  `spurious_wizard_close_does_not_clear_usb_presence`,
  `ready_emits_fresh_or_paired_init_and_only_paired_starts_connect`,
  `cable_choice_requires_an_open_modal_and_closed_wizard`,
  `successful_pair_done_records_pairing_once`,
  `unlock_secret_validation_accepts_empty_pin_and_password`,
  `set_unlock_secret_saves_single_credential_and_clears_legacy_fields`,
  `startup_secret_is_empty_without_credential_and_reads_stored_secret`,
  `wizard_close_preserves_ready_when_no_prepare_is_running`,
  `wizard_scoped_events_carry_wizard_id_and_finish_noops_when_closed`,
  `pair_clears_reconnect_timer_and_connect_refuses_while_pairing`,
  `remember_wifi_ip_ignores_a_stale_host_after_repair`,
  `reconnect_timer_holds_while_the_wizard_is_open`,
  `prepare_and_pairing_guards_block_stale_wizard_work`,
  `stop_tailscale_scan_signals_cancel_and_reaps_task`,
  `rescan_tailscale_cancels_previous_and_chains_handle`,
  `scan_commands_are_ignored_while_the_wizard_is_closed`,
  `audio_ready_matches_generation_and_epoch_only`,
  `audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not`,
  `stop_hid_cancels_then_serves_priority_lock_ahead_of_queued_input`.
  `device/ddi.rs`: `cancelled_extraction_leaves_no_cache_or_staging`.
  `device/tailscale.rs`: `cancelled_list_devices_does_not_extract_or_spawn`.
  `config.rs`: `update_if_rejects_stale_host_after_reset`.
  `ui/state.rs`: `begin_finish_blocks_double_submit_until_a_result_arrives`,
  `pair_done_with_closed_wizard_keeps_it_closed_and_idle`,
  `prepare_events_are_ignored_while_the_wizard_is_closed`,
  `pair_progress_only_lands_while_the_wizard_is_open`,
  `cable_gone_closes_the_cable_modal`,
  `wizard_open_suppresses_cable_modal_and_closes_any_open_prompt`,
  `wizard_close_returns_wizard_close_command`,
  `pair_progress_after_cancel_is_ignored_until_pair_done_clears_it`,
  `forced_close_saves_dirty_credential_once_for_wizard_and_cable`,
  `failed_settings_reply_clears_pending_without_closing_the_sheet`,
  `stale_failed_settings_reply_preserves_a_newer_pending_save`,
  `settings_updated_closes_sheet_and_clears_dirty_flag`,
  `cable_detected_closes_settings_and_confirm_and_ignores_open_wizard`,
  `usb_presence_tracks_init_state_and_closes_settings_confirm_on_unplug`,
  `settings_repair_row_is_only_hittable_with_usb_presence`,
  `cable_disconnect_and_gone_clear_only_cable_confirmation`,
  `confirm_modal_open_and_close_roundtrip`,
  `clip_card_hides_on_teardown_reasons_but_survives_pause`,
  `init_state_clears_cached_scan_lists_and_wizard_transients`,
  `init_state_closes_an_open_settings_sheet_and_pending_save`,
  `close_wizard_clears_inflight_prepare_and_pair_state_only_when_running`,
  `wizard_id_filters_stale_events_after_close_and_reopen`,
  `prepare_completion_is_dropped_while_pairing_owns_the_wizard`,
  `pair_and_prepare_progress_require_their_own_running_state`,
  `stale_wizard_done_does_not_close_a_reopened_wizard`,
  `stale_scan_results_after_close_or_reopen_are_dropped`,
  `stale_settings_updated_does_not_clobber_a_newer_credential_edit`,
  `stale_settings_reply_after_cable_close_and_reopen_does_not_close_or_clobber`,
  `pair_done_after_cancel_click_advances_because_engine_committed`.
  `device/network.rs`: `validate_pairing_only_marks_explicit_rejections_permanent`,
  `rejected_connect_error_is_permanent_and_transient_is_not`.
  `video.rs`: `stale_decoder_publish_after_stop_or_restart_is_dropped`.
  `ui/mod.rs`: `initial_rect_uses_full_work_height_and_keeps_aspect`,
  `resize_aspect_anchors_opposite_edges_and_corners`,
  `maximize_fits_work_area_without_covering_taskbar`,
  `display_changes_keep_window_inside_work_area_and_aspect_ratio`,
  `shortcut_punctuation_and_numpad_map_to_real_hid_usages`,
  `closing_settings_saves_a_dirty_credential_and_otherwise_closes_locally`;
  `input.rs`: `cancellation_wakes_long_pauses_without_sending_anything`,
  `closed_cancel_channel_aborts_pause_instead_of_returning_early`;
  `audio.rs`: `audio_gate_is_lazy_drops_until_enabled_and_stops_cleanly`;
  `deps.rs`: `failure_notice_is_silent_when_ready_and_names_every_failed_prereq`.
- **Cakupan bukti.** Semua race di atas ditutup di batas event/state engine dan
  diuji offline; bukti fisik 2027-01-02 pada `target/acceptance-20270102`
  mencakup modal kabel/confirm, Trust saat re-pair setelah wipe, reconnect
  tanpa Trust ulang saat replug biasa, wizard penuh, upload USB + Wi-Fi lokal,
  shortcut chord, alert in-screen, dan stop/lock (§8, §11, §13-§18).
  Pengukuran beban, varian model, jalur Tailscale yang belum diuji fisik tetap
  tercantum di bagian batas platform.

### 20. Build, test, clippy, portabilitas, Process Monitor
- `cargo test --release` pada tree ini: **336 passed, 0 failed** (336 test
  terdaftar; termasuk seluruh test race, deferred intent, upload, cable,
  presence USB/Re-pair, frame-still, kredensial, media/decoder token, DDI
  cancel, Tailscale scan cancel, status backend Tailscale belum login/`Peer:
  null`/pesan spesifik, preflight `ensure_ready`, teardown grace/abort CLI
  Tailscale, flag simulasi `--no-tail` (parser, status tanpa ekstrak CLI,
  skip prerequisite dependensi, scan engine), hint + IP manual wizard saat
  logout dan pemulihan auto-scan, identifier RPPairing per `host_id`,
  config/vault lock, pemulihan file rusak,
  single-instance guard, seleksi field, chord Shift, blur klik, modal drop,
  tabrakan nama file clipboard case-insensitive, snapshot ukuran file upload,
  batas baca clipboard, teks host 64 MB, pembersihan folder staging clipboard
  saat task dibatalkan, penulisan clipboard yang mempertahankan isi lama saat
  alokasi/gagal, AltGr bukan shortcut field/remote, notice teks host terlalu
  besar sebagai warning sidebar, masking field wizard maksimal 18 titik, audio
  gate lazy, validasi epoch/generasi AudioReady, prioritas Lock/cancellation
  HID, timeout keep-awake, closed cancel channel, notice kegagalan dependensi,
  shortcut punctuation/numpad, refit DPI/display/work-area, serta UI baru).
- `cargo clippy --all-targets -- -D warnings`: **exit 0, tanpa warning**
  (dijalankan ulang setelah edit terakhir; `HidConnectOutcome` memakai
  `Connected(Box<Hid>)` agar tidak memicu `large_enum_variant`).
- `cargo build --release`: portable exe x64 dengan `tailscale.exe` dan DDI
  tertanam; **exit 0**, `target\release\ifluent-remote.exe` =
  **70.200.320 byte**, SHA-256
  `A4099C41261EB64ECA50FD2A12F27B622F2A60DA8C8F919286D9D6E15309E782`
  (2027-01-02, setelah identifier RPPairing per folder `data/`). Path resmi
  binary: `target\release\ifluent-remote.exe` (dipakai langsung untuk uji
  live; tidak ada salinan exe lain yang dipakai).
  Bukti fisik di §8-§19 diambil dengan binary acceptance sebelumnya
  (`DEBFDE3B...935F61`), dan simulasi `--no-tail` (§7) dengan binary
  `641FA194...E44FEA`; binary final ini sudah menjalani uji fisik live Wi-Fi
  lokal + upload 65.536 B dari `target\release\ifluent-remote.exe` (§14).
  Re-pair fisik dengan identifier RPPairing baru belum dijalankan; logout
  Tailscale nyata tetap menunggu izin pengguna.
- Exe hanya mengimpor DLL sistem Windows/CRT.
- Live Wi-Fi lokal v1.1.0 (release, data asli, tanpa USB): log
  `Wi-Fi lokal: mDNS multicast -> Widew-2.local ([fe80::be:431a:7a91:9104%13]:49152)`
  lalu `media stream up` 0,4 s kemudian; transport Wi-Fi lokal, bukan Tailscale.
  Jalur unicast IPv4 + lockdown diuji lewat probe live sebelumnya (iPhone
  `192.168.1.7` menjawab QU SRV port 49152; lockdown `ProductType` iPhone15,5)
  dan unit test fixture respons asli.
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
- **Uji interaktif build release sebelumnya (2027-01-01, data terpisah).** Exe
  dengan SHA-256 `91B48C4EA631A254686BF93FDCECCBCA995D41EF29A2403FEC2602905FDDA81F`
  disalin ke `target/interactive-test` dan dijalankan dari folder itu; data
  live `target/release/data/` tidak disentuh. Log sesi 04:50:38Z-04:53:57Z
  mencatat pairing USB dengan iPhone fisik `Widew` (`iPhone15,5`, UDID
  `00008120-0018748A0CC3601E`): `lockdown pair dimulai` -> `lockdown pair
  diterima` -> `Wi-Fi lockdown & Remote Pairing diaktifkan lewat USB` ->
  `media stream up` (1290x2796, audio RTCP) lalu `Wi-Fi lockdown & Remote
  Pairing siap lewat USB`. Setelah adapter USB tertutup (`video udp recv
  berhenti: adapter closed`, 04:52:15Z), engine reconnect otomatis lewat Wi-Fi
  lokal mDNS `Widew-2.local ([2404:c0:ba05:248e:1443:58ae:18db:8f35]:49152)`
  dan `media stream up` pada 04:52:32Z; 04:53:01Z stream kembali `up` dan
  `... siap lewat USB`. Pada 04:53:44Z tercatat `data pairing dihapus; wizard
  dimulai ulang` (jalur wipe re-pair live, data folder uji), lalu window
  ditutup 04:53:57Z dengan log bersih `window close requested` -> `engine
  requested exit` -> `UI loop ended, exiting`. Screenshot bukti:
  `%TEMP%\ifluent-interactive.png`, `ifluent-interactive2.png`,
  `ifluent-interactive3.png`. Setelah sesi, `target/interactive-test/data`
  berada di state wizard segar (key/settings baru), proses uji sudah keluar;
  `target/release/data/` tetap data live. Bukti ini terbatas pada pairing USB,
  reconnect Wi-Fi, wipe re-pair, dan close bersih.
- **Sesi acceptance final 2027-01-02** (`target/acceptance-20270102`, binary
  SHA-256 `DEBFDE3B...935F61`, data acceptance terpisah; data live
  `target/release/data/` tidak disentuh): startup automation + audio forward,
  `WM_CLOSE` lock, `WM_ENDSESSION` force-close lock, upload drag 65.536 B,
  shortcut chord di Notes, re-pair penuh lewat Settings + wizard fisik,
  alert in-screen, dan Settings pasca-repair (`Koneksi: Kabel`, kredensial
  6 titik) tercatat di log `data/logs/ifluent-remote.log` dan dikonfirmasi
  pengguna (§11, §13, §15-§18).

### 21. Hardening kondisi salah pakai dan pemulihan file rusak
- **Pemulihan data rusak (PC).** Kerusakan file state tidak lagi membuat
  aplikasi gagal start permanen:
  - `Vault::open`: `key.bin` yang terpotong/panjangnya salah dipindah ke
    `key.bin.corrupt` lalu kunci 32 byte baru dibuat sehingga aplikasi tetap
    bisa start dan wizard/re-pair memulihkan data. Kegagalan baca I/O nyata
    tetap dilaporkan.
  - `Vault::load_for_repair` (dipakai `save_pairing`): `secrets.enc` yang rusak
    atau tidak cocok dengan kunci (`Corrupt`/`Crypto`) dipindah ke
    `secrets.enc.corrupt` lalu pairing baru disimpan dari record kosong; error
    I/O tetap dilempar. Dengan begitu pairing USB baru tidak terkunci selamanya
    oleh ciphertext lama.
  - `ConfigStore::open`: `settings.json` yang bukan JSON valid dipindah ke
    `settings.json.corrupt` lalu default segar (`host_id` baru, wizard reset)
    ditulis; file hasil pemulihan valid pada launch berikutnya.
  - Jalur non-destruktif (`on_ready`, `emit_init`, snapshot settings, startup/
    resume/unlock/wake, manual connect) memakai `vault_secrets_logged` agar
    error vault masuk log, bukan diam-diam dianggap kosong; prepare, connect,
    dan pilihan modal kabel menampilkan pesan `data/secrets.enc` rusak beserta
    arahan re-pair.
- **Wizard Finish tidak macet.** `FinishWizard` yang ditolak karena wizard
  tertutup atau pairing/prepare masih berjalan selalu membalas
  `wizard_error { field: "busy", message, wizardId }`; UI menghapus
  `finish_pending`, tetap di langkah sekarang, dan menampilkan pesan di area
  kredensial sehingga tombol Selesai bisa dicoba lagi.
- **Input field aman.** Ctrl+V memakai `win::clipboard_read_text_bounded` yang
  membatasi pembacaan ke `MAX_FIELD_CHARS * 16` unit UTF-16 sebelum menyalin
  clipboard besar ke memori; karakter kontrol dibuang, input dipotong ke
  `MAX_FIELD_CHARS = 4096`, `TsIp` melakukan trim spasi luar, password
  mempertahankan spasi. Mengetik dan paste berbagi batas 4096 sehingga key
  nyangkut/clipboard raksasa tidak membekukan paint.
  Ctrl+A memilih seluruh field (`field_selected`) dengan highlight di wizard
  dan Settings; ketikan/paste berikutnya mengganti seleksi, Backspace/Delete
  mengosongkannya, dan Escape/klik di luar field menghapus fokus. Validasi
  unlock menolak karakter non-ASCII selain kontrol dan aturan PIN.
- **Chord keyboard dan klik.** `remote_key_chord` mempertahankan Shift untuk
  named key (Shift+Tab, Shift+panah, Shift+Home/End, Shift+Delete) selain
  shortcut Ctrl/Win -> Command; AltGr tetap lewat WM_CHAR. Klik pada field
  mempertahankan fokus/seleksi, sedangkan klik tombol/stage/title bar/backdrop
  mem-blur field (`click_keeps_field_focus`).
- **AltGr di field teks bukan Ctrl+A/Ctrl+V.** Windows mengirim AltGr sebagai
  Ctrl+Alt tanpa Win; keydown field yang sebelumnya mengintersepsi Ctrl+A/Ctrl+V
  menelan karakter layout AltGr dan bahkan menempel clipboard ke field
  kredensial/IP. `is_altgr`/`field_ctrl_shortcut` mengecualikan AltGr dari
  shortcut field sehingga karakter layout dikirim lewat WM_CHAR, konsisten
  dengan `remote_key_chord` yang berbagi `is_altgr`. Test:
  `ui::tests::altgr_is_not_a_field_or_remote_shortcut` dan perluasan
  `ui::tests::remote_key_chord_preserves_shift_and_maps_shortcuts`.
- **Field wizard panjang tidak meluber dari kartu.** Field `IP manual` dan
  `PIN / Password` di wizard dibatasi `MAX_FIELD_CHARS = 4096`; sebelumnya teks
  field dirender penuh lalu rata kanan sehingga nilai sangat panjang keluar dari
  baris/kartu dan field password membuat/men-shape satu titik per karakter.
  Sekarang nilai/password di wizard difit dengan `fit_single_line` ke lebar
  baris yang tersisa (`rr.width() - 124 * s`, menyisakan padding dan ruang label)
  dan masking memakai `masked_input` maksimal 18 titik seperti panel Settings.
  Test: `ui::wizard::tests::masked_input_caps_bullets_for_long_secrets`.
- **Notice teks clipboard PC terlalu besar tampil sebagai warning sidebar.**
  `CLIP_NOTICE_KINDS` di `UiState::on_clipboard_event` sebelumnya tidak memuat
  `host_text_too_large`, sehingga `Teks di clipboard PC melebihi batas 64 MB.
  Salin teks yang lebih pendek.` muncul sebagai toast info alih-alih notice
  peringatan seperti `host_file_too_large`; kini dipetakan ke
  `sidebar_notice(..., "warning", ..)` dan dicakup
  `ui::state::tests::host_file_rejections_are_sidebar_warnings`.
- **Drop dan shutdown.** `WM_DROPFILES` diabaikan saat `closing` dan saat modal
  wizard/settings/cable/confirm terbuka (`drop_is_ignored`); drop yang melebihi
  `MAX_DROP_PATHS = 4096` hanya memproses 4096 path pertama dan memunculkan
  toast peringatan (helper `drop_overflow_warning`). Nama file senama dalam satu
  batch di-dedupe case-insensitive oleh `unique_upload_name`.
  `WM_QUERYENDSESSION`/`WM_ENDSESSION` menjalankan teardown berurutan yang sama
  dengan close biasa, dibatasi `CLOSE_GRACE`.
- **File upload yang berubah saat dipilih.** `open_upload_source` membuka file
  lalu memeriksa ukuran handle terhadap ukuran preflight; file yang tumbuh,
  menyusut, atau diganti saat antrean berjalan ditolak dengan pesan jelas
  (`Ukuran file berubah sejak dipilih ...; tarik ulang file.`) sebelum koneksi
  jaringan, sehingga total progress batch tetap akurat. Payload inline (<= 500
  B) dibaca lewat `read_inline` dengan `take(size)` sehingga file yang tumbuh
  tidak pernah dibaca melebihi snapshot ke memori; file yang menyusut ditolak.
  Test: `files::tests::upload_source_rejects_changed_size_and_bounds_inline_reads`.
- **Nama file clipboard Device -> PC tidak saling menimpa.** `unique_local_name`
  kini memakai `local_name_collides` yang melipat huruf (`to_lowercase`), karena
  direktori Windows case-insensitive: `Report.TXT` dan `report.txt` (atau nama
  yang bentrok setelah sanitasi `safe_name`) tidak lagi dianggap berbeda dan
  batch multi-file tidak menimpa file yang sudah diterima. Test:
  `clipboard::tests::unique_local_names_avoid_windows_case_and_sanitization_collisions`.
- **Snapshot file clipboard PC -> iPhone dibatasi.** `read_host_file_snapshot`
  membaca maksimal `expected + 1` byte (`take`), sehingga file clipboard yang
  tumbuh setelah cek metadata ditolak (`File ... berubah saat dibaca.`) tanpa
  memuat byte berlebih ke memori; file yang menyusut juga ditolak. Test:
  `clipboard::tests::host_file_snapshot_rejects_size_changes_without_reading_beyond_expected`,
  dan `win::tests::text_roundtrip` kini juga memeriksa
  `clipboard_read_text_bounded`.
- **Teks clipboard PC -> iPhone dibatasi 64 MB.** `clipboard_read_text_limited`
  memakai `decode_text_within` yang mendekode UTF-16 secara lossy sambil
  menghitung budget UTF-8 dan berhenti begitu melebihi `MAX_TEXT_BYTES`;
  clipboard raksasa ditolak dengan notice `Teks di clipboard PC melebihi batas
  64 MB. Salin teks yang lebih pendek.` tanpa menyalin seluruh teks ke memori,
  simetris dengan batas 64 MB arah iPhone -> PC. Test:
  `win::tests::write_then_read_roundtrip` (batas terbatas pada clipboard nyata)
  dan `win::tests::limited_text_decode_respects_utf8_budget_and_lossy_surrogates`
  (budget UTF-8, surrogate pair emoji, unpaired surrogate, dan stop di NUL).
- **Folder staging clipboard tidak bocor saat transfer dibatalkan paksa.**
  `Incoming` (folder `data/clipboard/incoming-<uuid>` dan file parsial di
  dalamnya) kini memiliki `Drop` yang menghapus folder kecuali sudah ditandai
  `keep()` tepat setelah `win::clipboard_write_files` berhasil dan clipboard
  Windows sudah menunjuk ke folder tersebut. Sebelumnya abort task saat
  download Device -> PC (shutdown/stop timeout) melewati cabang cleanup
  eksplisit dan meninggalkan folder/parsial yatim; sekarang stack unwind
  membersihkannya, termasuk saat file handle masih ditutup lebih dulu. Test:
  `clipboard::tests::incoming_staging_dir_is_removed_on_drop_unless_kept`.
- **HID worker tetap bisa dihentikan saat keep-awake/connect menggantung.**
  Branch keep-awake `hid_worker` sebelumnya memanggil `Hid::connect` dan
  `keep_awake_pulse` langsung tanpa memilih `lock_rx`/timeout. Sekarang pulse
  ditangani di luar `tokio::select!` setelah `turn` dikembalikan, connect
  memakai `connect_or_serve_lock`, pulse dibatasi timeout 1 s, cancel diperiksa
  sebelum job/pulse, dan `input::pause` mengembalikan `HID_CANCELLED` bila
  channel cancel tertutup (sebelumnya `changed()` Err dianggap pause selesai
  normal). Job `Startup`/`ResumeUnlock` yang gagal connect sementara di-retry
  dengan backoff dan memberi warning sekali setelah 3 kegagalan. Test:
  `app::tests::stop_hid_cancels_then_serves_priority_lock_ahead_of_queued_input`,
  `input::tests::cancellation_wakes_long_pauses_without_sending_anything`,
  `input::tests::closed_cancel_channel_aborts_pause_instead_of_returning_early`,
  `app::tests::audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not`.
- **Dependensi gagal tidak lagi senyap.** `spawn_auto_install` dipindah dari
  `bootstrap()` ke `ui::run` setelah window siap/`Command::Ready` dan menerima
  callback kegagalan; `failure_notice` mengirim notice warning satu kali
  berisi semua prereq yang gagal, mencakup ketiadaan winget, UAC/instal gagal,
  dan layanan yang belum aktif setelah poll. Test:
  `deps::tests::failure_notice_is_silent_when_ready_and_names_every_failed_prereq`.
- **Perubahan monitor/DPI dan shortcut punctuation.** Handler
  `WM_DPICHANGED`/`WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE` menjaga window tetap
  dalam work area dengan rasio terkunci dan minimum size; `shortcut_key`
  memetakan OEM punctuation/numpad ke usage HID nyata. Test:
  `ui::tests::display_changes_keep_window_inside_work_area_and_aspect_ratio`,
  `ui::tests::shortcut_punctuation_and_numpad_map_to_real_hid_usages`.
- **Tulis clipboard gagal tidak menghapus isi clipboard lama.**
  `set_clipboard_bytes` mengalokasikan dan mengisi blok HGLOBAL
  (`alloc_global_bytes`) sebelum `OpenClipboard`/`EmptyClipboard`; kegagalan
  alokasi, lock, atau membuka clipboard membebaskan blok tanpa menyentuh
  clipboard pengguna. Bila `SetClipboardData` gagal setelah clipboard
  dikosongkan, handle tetap dibebaskan tanpa leak (batas API Windows). Dipakai
  oleh `clipboard_write_text` dan `clipboard_write_files`. Test:
  `win::tests::allocation_helper_copies_exact_bytes_and_failed_write_preserves_clipboard`.
- **Satu instance per folder exe.** `bootstrap()` mengambil named mutex
  `Local\iFluentRemote-<hash folder exe>` lewat
  `win::acquire_single_instance(exe_dir)` sebelum `AppPaths::init()` menyentuh
  `data/` atau `ui::run` memanggil `deps::spawn_auto_install` yang meminta UAC.
  Dua instance dari
  folder yang sama tidak bisa berbagi `settings.json`/`key.bin`/`secrets.enc`/
  log, membuka sesi remote ganda, atau saling menghapus `data/` saat re-pair;
  instance kedua mendapat pesan jelas dan keluar. Instance portable di folder
  lain tetap bisa berjalan bersamaan karena nama memuat hash path canonical
  (case-insensitive). Handle dilepas otomatis saat proses keluar/crash. Test:
  `win::tests::instance_lock_rejects_second_holder_and_releases_on_drop`,
  `win::tests::instance_mutex_name_is_folder_scoped_and_case_insensitive`.
- **Test hardening:** `vault::tests::damaged_key_is_backed_up_and_replaced_instead_of_bricking_startup`,
  `vault::tests::load_for_repair_quarantines_unreadable_secrets_so_pairing_can_replace_them`,
  `config::tests::corrupt_settings_file_is_backed_up_and_replaced_with_defaults`,
  `app::tests::damaged_secrets_can_be_replaced_by_a_fresh_pairing`,
  `app::tests::upload_names_are_deduped_case_insensitively_without_losing_extensions`,
  `ui::state::tests::type_char_shares_field_cap_and_ignores_controls`,
  `ui::state::tests::paste_strips_controls_and_respects_focus_and_cap`,
  `ui::state::tests::select_all_replaces_or_clears_the_focused_field`,
  `ui::state::tests::busy_finish_rejection_clears_pending_without_changing_step`,
  `ui::tests::remote_key_chord_preserves_shift_and_maps_shortcuts`,
  `ui::tests::altgr_is_not_a_field_or_remote_shortcut`,
  `ui::state::tests::host_file_rejections_are_sidebar_warnings`,
  `ui::wizard::tests::masked_input_caps_bullets_for_long_secrets`,
  `ui::tests::clicks_outside_fields_blur_but_field_hits_keep_focus`,
  `ui::tests::drops_are_ignored_while_closing_or_modal`,
  `ui::tests::drop_overflow_warning_only_triggers_past_the_cap`,
  `win::tests::instance_lock_rejects_second_holder_and_releases_on_drop`,
  `win::tests::instance_mutex_name_is_folder_scoped_and_case_insensitive`,
  `win::tests::limited_text_decode_respects_utf8_budget_and_lossy_surrogates`,
  `win::tests::allocation_helper_copies_exact_bytes_and_failed_write_preserves_clipboard`,
  `clipboard::tests::unique_local_names_avoid_windows_case_and_sanitization_collisions`,
  `clipboard::tests::host_file_snapshot_rejects_size_changes_without_reading_beyond_expected`,
  `clipboard::tests::incoming_staging_dir_is_removed_on_drop_unless_kept`,
  `files::tests::upload_source_rejects_changed_size_and_bounds_inline_reads`,
  `audio::tests::audio_gate_is_lazy_drops_until_enabled_and_stops_cleanly`,
  `deps::tests::failure_notice_is_silent_when_ready_and_names_every_failed_prereq`,
  `input::tests::cancellation_wakes_long_pauses_without_sending_anything`,
  `input::tests::closed_cancel_channel_aborts_pause_instead_of_returning_early`,
  `app::tests::audio_ready_matches_generation_and_epoch_only`,
  `app::tests::audio_automation_jobs_carry_their_epoch_and_input_jobs_do_not`,
  `app::tests::stop_hid_cancels_then_serves_priority_lock_ahead_of_queued_input`,
  `ui::tests::display_changes_keep_window_inside_work_area_and_aspect_ratio`,
  `ui::tests::shortcut_punctuation_and_numpad_map_to_real_hid_usages`,
  serta pembaruan `finish_wizard_is_ignored_while_pair_or_prepare_runs`,
  `unlock_secret_validation_accepts_empty_pin_and_password`, dan
  `wizard_scoped_events_carry_wizard_id_and_finish_noops_when_closed`.
- Semua hardening di atas diverifikasi offline (unit test, clippy, build);
  bukti fisik 2027-01-02 mencakup upload drag-in, lock + audio stop saat
  `WM_CLOSE`/`WM_ENDSESSION`, re-pair `Ya` + wizard penuh, alert in-screen,
  dan shortcut chord (§11, §13, §15-§18). Sisa yang belum tervalidasi fisik
  tercantum di bagian batas platform di bawah.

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
- **iPhone 18 base**: tidak ada product type/identifier atau spesifikasi resmi
  untuk "iPhone 18" base di Apple, Wikipedia, maupun dataset
  `apple-device-screen-specs` (generated `2026-10-27`) saat audit; lineup 2026
  yang tersedia hanya iPhone 18 Pro, 18 Pro Max, dan iPhone Duo. Ketiganya
  sudah ada di `src/specs.rs`; model tak dikenal tetap fallback 6.1".
- **Wi-Fi lokal**: mDNS multicast bisa gagal bergantung kondisi jaringan;
  v1.1.0 menambahkan cached IP, unicast QU ke tiap kandidat, scan `/24`, dan
  fallback lockdown/CoreDeviceProxy. Live v1.1.0 tersambung lewat multicast
  IPv6 link-local `Widew-2.local`; `wifi_ip` IPv4 belum tersimpan pada sesi itu.
- **Audio forwarding**: decode AAC-ELD + WASAPI + RTP audio dan gating lazy
  `AudioGate` (baru aktif setelah `Startup`/`ResumeUnlock` sukses) terverifikasi
  offline lewat unit test/clippy/build. Bukti fisik 2027-01-02: audio iPhone
  terdengar di PC setelah startup/resume automation dan berhenti saat terkunci
  setelah close/force-close (§15). Audio live memakai USB; audio lewat Wi-Fi
  lokal/Tailscale dan pengukuran latency/drift vs video belum diuji fisik
  terpisah.
- **Startup automation (unlock, brightness/volume terendah)**: brightness/volume
  hanya lewat tombol Consumer HID berulang (16x), bukan set absolut. Resume
  auto-unlock, relaunch auto-connect + auto-unlock ke home screen, brightness/
  volume floor, dan audio forward sudah terverifikasi fisik 2027-01-02 (§15,
  §16). Retry automation saat Indigo sempat gagal belum diuji fisik.
- **Stop/lock saat close/force-close**: `CLOSE_GRACE` 15 s, prioritas Lock
  `lock_tx`, pembatalan `cancel`, dan timeout keep-awake diuji offline.
  Bukti fisik 2027-01-02: `WM_CLOSE` (keluar 0,47 s) dan `WM_ENDSESSION`
  force-close terkontrol (keluar 0,37 s) membuat iPhone terkunci dan audio
  berhenti (§16). Jalur `Command::Disconnect` berbagi teardown yang sama dan
  diuji unit test; disconnect manual murni tanpa exit belum diuji fisik
  terpisah.
- **Upload FileService**: upload inline 86 B dan streaming 65.536 B, kartu
  progres, dan satu banner sukses sudah terbukti di iPhone fisik (2027-01-02,
  `target/acceptance-20270102`); cancel dan file mendekati 1 GiB belum diuji
  di perangkat. Folder `iFluent` CoreDevice tetap di domain `Temporary` yang
  tidak terlihat di Files tanpa companion FileProvider.
- **Re-pair di modal kabel/Settings**: modal konfirmasi yes/no fisik di kedua
  entry point sudah diverifikasi (`Batal` kembali ke asal). `Ya, Re-pair` dari
  Settings sudah dijalankan penuh 2027-01-02: `data/` dihapus, `secrets.enc`
  lama hilang, `key.bin`/`settings.json` dan `host_id` baru dibuat, wizard
  3 langkah fisik selesai termasuk Trust ulang + passcode, lalu stream USB
  kembali `up` dengan `Koneksi: Kabel` (§17). Settings otomatis tertutup saat
  modal kabel muncul, unplug USB fallback ke Wi-Fi lokal, replug mendeteksi
  kabel dan `Lanjut via kabel` menyambung USB, serta tidak ada dialog Trust
  baru saat replug biasa (`23ddd89`). `Ya, Re-pair` dari modal kabel belum
  ditekan fisik, tetapi memakai command wipe/repair yang sama dan dicakup test
  Engine/UI.
- **Dependensi sistem**: `winget` harus tersedia; instalasi driver Apple dan
  Tailscale bisa meminta UAC/administrator. Kegagalan sekarang muncul sebagai
  notice warning satu kali di UI saat startup (plus log), tetapi belum ada
  progress dialog saat instalasi masih berjalan. `tailscale.exe` child tidak
  difilter di Process Monitor; prompt UAC nyata dan kegagalan dependensi belum
  diuji di mesin bersih.
- **Validasi fisik item milestone baru**: bukti fisik 2027-01-02 pada
  `target/acceptance-20270102` (data terpisah) mencakup timeout frame-still,
  resume/startup auto-unlock, brightness/volume floor, audio forward, upload
  drag-in 86 B + 65.536 B, clipboard always-active Device -> PC teks, rail
  top-align/gap setengah/urutan x sebelum -, stage corner tanpa blackbar,
  gating rail saat Settings terbuka/stream berhenti/modal kabel, modal
  konfirmasi Re-pair di Settings dan modal kabel (`Batal`), Settings tertutup
  otomatis saat prompt kabel tampil, fallback Wi-Fi saat unplug dan reconnect
  USB via `Lanjut via kabel`, tidak adanya dialog Trust ulang saat replug
  biasa, CTA `Selesai`->`Simpan`, refit
  `WM_DISPLAYCHANGE`/`WM_SETTINGCHANGE`, shortcut chord
  Ctrl+A/C/V/Z + Enter/End/teks di Notes, close/`WM_CLOSE` dan force-close
  `WM_ENDSESSION` lock + audio stop, re-pair `Ya` + wizard 3 langkah + Trust
  ulang + `Koneksi: Kabel`, alert in-screen, dan field kredensial tunggal
  6 titik pasca-repair (§5, §6, §8, §11, §13, §15-§18). Yang belum dijalankan
  fisik: drag resize/aspect-lock interaktif, `WM_DPICHANGED` live, shortcut
  punctuation/numpad selain chord utama, disconnect manual murni tanpa exit,
  audio/transfer file lewat Wi-Fi lokal atau Tailscale, cancel upload, file
  mendekati 1 GiB, retry automation saat Indigo gagal sementara, notice
  kegagalan dependensi/UAC di mesin bersih, geometri model selain iPhone15,5
  (17/18/duo/iPad), pengukuran latency/drift audio, dan performa 720p.
- **Figma**: URL Figma komunitas tidak dapat diakses langsung dari lingkungan
  build; desain wizard mengikuti aturan `ui-rules` + referensi iOS 27.
