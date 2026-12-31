[ ] screen size inchnya seharusnya mengikuti device yang terpasang, inchnya, jadi dinamis, menyesuaikan iphone base model, pro, pro max, plus, mini, ipad, seri dll. iphone upto iphone duo, 18, 18 pro 18 promax, render ke 720p agar tidak lag
[ ] sesuaikan rounded device sesuai device, jangan berlebihan dan jangan kurang
[ ] button button disamping tolong align nya jangan bottom, top aja
[ ] modal seharusnya di dalam screen (tengah screen), bukan tengah apps
[ ] redesign modal, wizard seolah olah onboarding iOS 27, download dan pelajari figma ini https://www.figma.com/design/CwoIEZgHiWzDDqbXGvSOFd/100--Apple-iOS-27-Screens--Community-?node-id=0-1&p=f&t=ijsD3AS2hP0wFe1W-0

fitur
[ ] apps ini perlu depedency apa aja? buat download dan install otomatis di awal buka, jadi jika dipakai ke pc lain aman
[ ] drag file windows ke apps untuk copy file ke iphone, taruh ke folder iFluent di Files (buat folder jika belum ada)
[ ] drag file/photo/video dari screen iphone keluar untuk copy ke pc
[ ] audio forward ke pc (sesuai koneksi, jika tailscale ya via tailscale, jika wifi ya via wifi, jika usb via usb, no bt)
[ ] saat aplikasi dibuka jika sudah ada paired device maka auto start remote auto unlock iphone, set brightness to lowest, set volume to lowest, then audio forward ke pc, saat disconnect/exit/terputus, lakukan usaha untuk lock iphone dan unforward audio
[ ] priority file transaction usb, local wifi, baru tailscale
[ ] fitur re-pair saat usb tercolok seharusnya delete /data dan lakukan wizard ulang
[ ] selalu lakukan prosedur stop dengan benar, lock dan unkeep awake saat close/disconnect/forceclose dan sebagainya
[ ] button key ctrl+a, cmd+a, ctrl+c dan seterusnya belum bisa
[ ] buat alert alert seperti notifikasi ios, dalam screen

[ ] periksa logika sukses pairing dan re-pairing, ada banyak race, ada yang modal tiba tiba hilang, ada yg koneksinya pakai wifi padahal sudah di usb, dan beberapa logic yang tidak konsisten, cek penuh