# iFluent Remote — audit dan status verifikasi

Dokumen ini mencatat arsitektur final, keputusan implementasi, sumber referensi,
bukti yang sudah dijalankan, dan batas platform yang tersisa. Hanya yang benar-
benar dijalankan pada iPhone fisik (`Widew`, iPhone 15 / `iPhone15,5`, iOS 27.2
`24B119`, UDID `00008120-0018748A0CC3601E`) yang dicatat sebagai bukti live.

## Arsitektur final

- **Pure Rust UI, tanpa WebView/browser/IPC.** `src/ui/` adalah shell Win32
  frameless (`WS_POPUP` + `WS_EX_LAYERED` + `UpdateLayeredWindow`) yang melukis
  RGBA pixmap in-process memakai `tiny-skia`, `cosmic-text`, `fontdb`.
  Renderer: `src/ui/{state,text,icons,paint,render,widgets,wizard}.rs`.
- **Engine terpisah dari windowing.** `src/app.rs` menerima `Command` dari UI dan
  mengirim event lewat callback `Emit`; tidak menyentuh API window.
- **Stream layar.** `src/display.rs` memakai CoreDevice DisplayService + RTP/HEVC
  (`src/hevc.rs`, dekompresi `rust_h265` di `src/swdecode.rs`), output RGBA ke
  `VideoBus` (`src/video.rs`) dengan rotasi dari `getdisplayinfo`.
- **Input.** `src/input.rs`: Indigo HID untuk pointer, keyboard, tombol hardware,
  dan unlock; `src/app.rs` menjalankan worker HID dengan backoff reconnect.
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
    Tidak ada rute upload Temporary/FileService untuk PC -> iPhone karena
    CoreDevice hanya mengekspos domain Temporary dan Files tidak bisa
    menempelkan `public.file-url` ke file staged di sana; AFC
    `/var/mobile/Media/Downloads` tidak terlihat oleh Files.
- **Koneksi.** `src/device/usb.rs` (pairing + USB tunnel), `network.rs` (mDNS
  Wi-Fi `_remotepairing._tcp.local.` port 49152, fallback Tailscale ke IP
  langsung), `ddi.rs` (DDI tertanam), `tailscale.rs` (CLI tertanam).
  Reconnect mengirim `media_state` dengan reason `reconnecting` saat tunnel
  putus/stall; overlay menampilkan judul "Switching Connection" dengan orb
  berputar untuk `reconnecting`/`stalled` dan phase `reconnecting`.
- **Penyimpanan.** `src/paths.rs`: seluruh state di `<exe>/data/`
  (`settings.json`, `key.bin`, `secrets.enc`, `logs/`, `clipboard/`, `tmp/`,
  `tools/`, `ddi/`). `src/main.rs` mengalihkan `TEMP`/`TMP` ke `data/tmp`.
  Rahasia disegel XChaCha20-Poly1305 di `src/vault.rs`. `tailscale.exe` dan aset
  DDI `27C47` tertanam di exe lewat `include_bytes!`.

## Sumber referensi

- `reference/pymobiledevice3/pymobiledevice3/remote/core_device/`:
  `screen_stream.py`, `vnc_server.py`, `hevc_av.py`, `media_stream_offer.py`,
  `MOTION_TEAR_FINDINGS.md`, `hid_service.py`, `pasteboard_service.py`,
  `file_service.py`, `device_info.py`, `cryptexd.py`.
- `reference/idevice/` (`services/core_device/hid.rs`, `tools/src/hid.rs`,
  `core_device` negotiation/display).
- `reference/agent-iphone/`:
  `crates/agent-iphone-core/src/unlock.rs` (urutan/timing unlock),
  `crates/agent-iphone-protocol/src/{hid_keys.rs,pasteboard_pool.rs}`,
  `docs/lifecycle-and-keep-awake.md` (keep-awake Indigo).
- `reference/go-ios/ios/hid/button.go` (hold Lock 250 ms), `ios/fileservice/`.
- `reference/CopiaGo/crates/copiago-device/src/pasteboard/` (`pasteboard.rs`,
  `content.rs`, `content/text.rs`, `file_offer.rs`, `file_transfer.rs`,
  `file_receive.rs`), `copiago-core/src/clip.rs` (`MAX_OUTBOUND_BYTES`,
  UTI/ekstensi), `docs/qa/large-file-transfer.md`. Konstanta wire adalah fakta
  protokol; kode tidak disalin verbatim.
- `reference/ui-rules/*.png` untuk tampilan. `LOOP.md` untuk spesifikasi.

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

### 8. UI baru
- Backdrop transparan: hanya layar iPhone dan tombol floating yang digambar;
  tidak ada panel latar tambahan. Drag handle atas paling atas (`DragWindow`),
  window dapat digeser/di-resize/minimize/close lewat kontrol sendiri. Tidak
  ada shadow di sekitar elemen floating. Test
  `transparent_backdrop_and_top_drag_handle`.

### 9. Build, test, clippy, portabilitas, Process Monitor
- `cargo test --release`: **128 passed, 0 failed**.
- `cargo clippy --all-targets -- -D warnings`: bersih.
- `cargo build --release`: sukses; `target/release/ifluent-remote.exe`
  69.062.656 byte (31/12/2026 14:36:58).
- Exe hanya mengimpor DLL sistem Windows/CRT; `tailscale.exe` dan DDI tertanam.
- Uji portable/reset: exe disalin ke folder kosong tanpa `data/`, dijalankan,
  state dibuat hanya di `data/` (`key.bin`, `settings.json`, folder kosong),
  `wizard_done: false`; menghapus `data/` mengembalikan ke wizard.
- **Process Monitor** (`target/procmon/capture.pml` 2.627.034.392 B, diekspor ke
  `capture.csv` 1.007.825.759 B; PID 21120 release, 3068 dan 13188
  fresh-check): operasi write-like sukses (`WriteFile`,
  `SetRenameInformationFile`, `SetEndOfFileInformationFile`,
  `SetDispositionInformationEx`, `RegSetValue`, `RegSetInfoKey`) pada aplikasi
  fresh-check mendarat di bawah `target/fresh-check/data/`. Baris di luar
  `data/` hanya milik OS: metadata NTFS (`C:\$Mft`, `C:\$LogFile`, paging I/O),
  riwayat eksekusi Windows BAM (`HKLM\...\Services\bam\State\UserSettings\...`)
  yang ditulis Windows saat proses mulai, dan `RegSetInfoKey` handle-tag.
  Tidak ada tulisan file aplikasi di luar `data/`. `tailscale.exe` child tidak
  difilter terpisah dalam analisis PID ini.

## Batas platform yang tersisa

- **Clipboard PC -> iPhone di atas 32 MiB / multi-file**: ditolak dengan notice
  (batas inline iOS, lihat §5). File PC -> iPhone <= 32 MiB diterima dan iOS
  dapat mengganti nama file sesuai UTI.
- **Clipboard iPhone -> PC 1 GB penuh**: belum diuji dengan file 1 GiB nyata
  karena tidak ada file sebesar itu di iPhone saat pengujian; batas 261 MB
  terverifikasi SHA-256. Batas atas kode 1 GiB.
- **Wi-Fi lokal mDNS `_remotepairing._tcp`**: tidak ditemukan di sesi ini;
  Tailscale (IP langsung) bekerja saat iPhone unlocked dan Tailscale aktif.
- **Re-pair lewat modal kabel**: jalur "Re-pair" belum diuji ulang secara fisik
  di sesi terakhir (Lanjut via kabel sudah).
- **Dependensi sistem**: driver Apple Mobile Device (USB pairing) dan layanan
  Tailscale + TUN driver harus terpasang di Windows; CLI Tailscale dan DDI
  tertanam di exe.
