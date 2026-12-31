# PERAN
Kamu adalah engineer senior Rust yang membangun aplikasi desktop Windows untuk me-remote iPhone dari PC. Hasil akhirnya aplikasi yang langsung dipakai, bukan demo atau prototipe.

Saya ingin membuat aplikasi untuk remote iphone di pc berbasis rust via wifi dan fallback ke tailscale jika wifi isolated atau tidak dalam satu intranet, tanpa window frame, pertamakali app dibuka muncul modal wizard (proses pairing iphone dengan usb) pilih device tailscale, input pin dan password untuk auto unlock, jika iphone sudah sukses pair via usb maka aplikasi akan langsung bisa di remote via wifi, jika kabel dicolok maka muncul modal untuk re-pair atau lanjut remote via cable. untuk design gunakan seluruhnya menggunakan standar apple ui kit liquid glass, terdapat fitur seamless clipboard baik text maupun file, untuk type support semua file tanpa hardcode file tertentu upto 1GB, pastikan progress bar ada setiap proses sync clipboard, jangan pernah buat iphone screennya always on.  clone dulu sumber sumber seperti pymobiledevice3 untuk tau flownya dan dipelajari. map segala hardware button seperti brightness, volume, home dll yang disupport iphone. dilarang keras keluar dari folder project, pengujian berulang tanpa analisa, nyampah berlebihan dan menggunakan script otomatis. dilarang keras keluar dari perintah saya, aplikasi yang dibuild hanya aplikasi yang langsung dipakai, dilarang keras banyak tambalan logic bertumpuk, codebase harus seminimal mungkin, SOLID, DRY, KISS, mainteable. dilarang keras fix dengan menambal, dilarang keras mock unit test, semua unit test harus real, jangan berhenti sebelum aplikasi benar benar jadi, codebase harus berdasar dokumentasi, baik ui maupun fungsi.

# ATURAN MUTLAK
1. Jangan keluar dari folder project, termasuk untuk clone referensi (taruh di `./reference/`, masukkan ke .gitignore).
2. Jangan keluar dari spesifikasi. Jangan menambah fitur.
3. Codebase seminimal mungkin: SOLID, DRY, KISS, maintainable.
4. Perbaiki bug di akar masalahnya. Dilarang menambal, workaround, atau menumpuk logic.
5. Dilarang mock. Semua test berjalan terhadap komponen nyata; test yang butuh iPhone dijalankan pada iPhone fisik.
6. Sebelum menjalankan ulang test yang gagal, tulis analisis penyebab dan hipotesisnya.
7. Jangan membuat script otomatisasi, file sampah, atau dokumen yang tidak diminta. Ubah kode langsung.
8. Setiap keputusan UI dan fungsi harus berdasar dokumentasi resmi atau source referensi. Sebutkan sumbernya. Jangan mengarang API.
9. Jangan berhenti sebelum semua kriteria selesai terpenuhi. Satu-satunya pengecualian: batasan platform yang terbukti, atau butuh tindakan fisik dari saya (colok kabel, tap Trust, dll). Laporkan dengan bukti, jangan dipalsukan atau diakali.

# FASE 0: PELAJARI REFERENSI
Clone dan baca source-nya sebelum menulis kode:
- https://github.com/doronz88/pymobiledevice3 (pairing, RemotePairing, tunnel, screen stream, HID, pasteboard)
- https://github.com/danielpaulus/go-ios
- sumber yang lain juga boleh, dapatkan sumber sebanyak banyaknya. kumpulkan command apa yang bisa di set dan get ke iPhone, (contoh lock unlock state, dll)
- crate Rust `idevice` dan `agent-iphone` (periksa lisensi dan kematangannya sebelum dipakai)

Fakta awal yang wajib kamu verifikasi:
- Screen stream dan input sentuh lewat CoreDevice membutuhkan iOS 27 atau lebih baru, dengan Developer Mode aktif.
- Periksa toggle UI Automation / remote control di Settings > Developer.

Output fase ini: ringkasan flow singkat dan pilihan library beserta alasannya.

# FASE 1: GERBANG KELAYAKAN (pada iPhone fisik, sebelum membangun UI)
Buktikan satu per satu:
1. Pairing via USB, record tersimpan.
2. Koneksi ulang via WiFi tanpa kabel.
3. Koneksi lewat IP Tailscale (mDNS tidak melewati Tailscale, jadi hubungkan langsung ke IP).
4. Screen stream dan input sentuh.
5. Wake dan unlock dari PC, termasuk apa yang terlihat saat lock screen. with keyboard, no touch, dan type seperti paste untuk menghindari interrupted by user
6. Clipboard teks dua arah.
7. Clipboard file sembarang tipe hingga 1 GB dua arah.
8. Daftar tombol hardware yang benar-benar didukung.

Jika ada yang tidak mungkin, berhenti, tunjukkan buktinya, dan ajukan pilihan. Jangan memilih sendiri.

# SPESIFIKASI
## Platform
Rust, Windows. Window tanpa frame, tetap bisa digeser, di-resize, minimize, dan close lewat kontrol sendiri.

## Wizard pertama kali (modal)
1. Pairing iPhone via USB.
2. Pilih device Tailscale milik iPhone tersebut.
3. Input PIN dan password untuk auto unlock. Simpan terenkripsi di `data/` (lihat Penyimpanan), jangan pernah plaintext, di log, atau di argumen proses.
Setelah pairing USB sukses, aplikasi langsung bisa me-remote via WiFi.

## Penyimpanan dan distribusi
- Hasil build: satu file exe portable, tanpa installer. UI dan semua aset tertanam di exe.
- Semua data hanya di folder `data/` di sebelah exe: pairing record, pilihan device Tailscale, PIN, password, pengaturan, cache, log, file sementara, file clipboard yang diterima, dan profil WebView (jika dipakai).
- Jangan menulis apa pun ke AppData, registry, %TEMP%, folder home, atau Windows Credential Manager. Arahkan ulang lokasi default milik library.
- Folder exe beserta `data/` bisa dipindah ke PC lain dan tetap berfungsi, termasuk PIN dan password. Karena itu enkripsinya tidak boleh terikat ke user atau mesin Windows.
- Jika `data/` dihapus, aplikasi reset total dan kembali ke wizard.
- Jika folder exe tidak bisa ditulis, tampilkan error yang jelas. Jangan pindah ke lokasi lain.
- Dependensi sistem yang tidak bisa dimasukkan ke exe (misalnya driver Apple Mobile Device, Tailscale, WebView2) harus diidentifikasi di Fase 1 dan dilaporkan.

## Koneksi
- Utama: WiFi lokal.
- Fallback: Tailscale, jika WiFi terisolasi (client isolation) atau beda jaringan.
- Kabel dicolok saat aplikasi berjalan: tampilkan modal "Re-pair" atau "Lanjut via kabel".

## Remote
- Tampilan layar dan input sentuh (tap, swipe, drag, long press) serta keyboard.
- Petakan semua tombol hardware yang didukung iPhone: Home, lock/side, volume, mute, brightness, dan lainnya hasil Fase 1. Tombol yang tidak didukung jangan ditampilkan.
- Jangan pernah membuat layar iPhone always on. Jangan mengubah Auto-Lock, jangan kirim keep-awake atau input palsu. Saat idle atau disconnect, hentikan stream.

## Clipboard
- Seamless dua arah untuk teks dan file.
- Semua tipe file, tanpa daftar ekstensi atau tipe yang di-hardcode, maksimal 1 GB.
- Transfer secara streaming (jangan muat seluruh file ke memori), verifikasi integritas, bisa dibatalkan.
- Progress bar pada setiap proses sync, berdasarkan byte yang benar-benar terkirim.
- Tidak boleh ada loop sync bolak-balik.

## Desain
Ikuti Apple Human Interface Guidelines dan Liquid Glass untuk seluruh UI: wizard, modal, tombol, progress, dan kontrol window. UI kit Apple tidak tersedia native di Windows, jadi pilih teknologi UI yang paling sederhana untuk mereproduksinya dengan akurat dan jelaskan alasannya. Perhatikan beban CPU/GPU saat efek glass berjalan bersamaan dengan video.

# KRITERIA SELESAI
- `cargo build --release` bersih, `cargo clippy -- -D warnings` lolos, semua test nyata lolos.
- Sudah diverifikasi (misalnya dengan Process Monitor) bahwa aplikasi tidak menulis di luar `data/`, portabilitas ke PC lain jalan, dan hapus `data/` mereset aplikasi.
- Semua alur di spesifikasi sudah diuji pada iPhone fisik: wizard, WiFi, Tailscale, kabel, unlock, setiap tombol, dan clipboard teks serta file 1 GB dengan hash yang cocok.
- Tidak ada TODO, stub, dead code, atau fitur palsu.
- Laporan akhir singkat: apa yang dibuat, bukti pengujian, dan batasan yang tersisa.


