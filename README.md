# net-watchdog

[![CI](https://github.com/rendicahya/net-watchdog/actions/workflows/ci.yml/badge.svg)](https://github.com/rendicahya/net-watchdog/actions/workflows/ci.yml)

Windows Service kecil (Rust, satu file `.exe`, tanpa dependensi runtime) yang memantau koneksi internet dan memulihkannya otomatis — setara cabut-pasang kabel LAN atau matikan-nyalakan Wi-Fi, tapi **hanya saat masalahnya memang ada di PC Anda**.

Cocok untuk PC yang sering "nyangkut": ikon jaringan tersambung tapi internet mati sampai adapter di-restart manual.

## Fitur

- **Diagnosis dulu, baru bertindak.** Membedakan masalah lokal (adapter, DHCP, link ke router) dari gangguan modem/ISP. Kalau router masih merespons, adapter tidak diganggu — restart tidak akan menolong.
- **Pemulihan bertahap**: renew DHCP + flush DNS → restart adapter → reconnect Wi-Fi, dengan jeda yang makin panjang agar tidak restart terus-menerus.
- **Tahan jaringan yang memblokir ping**: cek cadangan via HTTP ([NCSI](https://learn.microsoft.com/windows-server/networking/ncsi/ncsi-overview) Microsoft). Captive portal (Wi-Fi hotel/kampus) dikenali dan tidak dianggap rusak.
- **Hanya adapter fisik** (Ethernet & Wi-Fi). Hyper-V, WSL, VPN, dan Bluetooth tidak disentuh; adapter yang Anda nonaktifkan sendiri dibiarkan.
- **Aman**: jika proses berhenti saat adapter sedang dimatikan (crash, listrik padam), adapter dinyalakan kembali saat service mulai lagi.
- **Reconnect Wi-Fi ke jaringan terakhir yang dipakai**, bukan sekadar profil pertama di daftar.
- **Sadar sleep/hibernate**: jeda karena PC tidur tidak dihitung sebagai gangguan.
- **Notifikasi Windows** saat internet putus dan saat pulih kembali (bisa dimatikan).
- **Config dibaca ulang otomatis**: ubah `config.toml`, tidak perlu restart service.
- Log dengan format waktu tetap (`2026-12-22 08:15:42`), rotasi otomatis 1 MB.
- Berjalan sebagai Windows Service (otomatis start saat boot, restart sendiri jika crash).

## Cara kerja

Setiap 20 detik (bisa diatur), dan juga **seketika** (±2 detik) setiap kali Windows melaporkan perubahan jaringan (kabel dicabut, Wi-Fi putus/tersambung, alamat IP berubah):

```
ping 1.1.1.1 / 8.8.8.8 / 2606:4700:4700::1111 / 2001:4860:4860::8888 (bersamaan)
        │ IPv4 OK ──▶ online
        │ hanya IPv6 OK ──▶ online (dicatat: IPv4 tidak terjangkau)
        │ semua gagal
        ▼
cek HTTP msftconnecttest.com ──OK──▶ online (ICMP diblokir)
        │ gagal                 └─ dialihkan ──▶ captive portal: hanya dicatat
        ▼
ada link & gateway? gateway (IPv4/IPv6) merespons ping atau ARP/NDP?
        ├─ ya  ──▶ masalah modem/ISP: hanya dicatat
        └─ tidak ──▶ masalah lokal: pemulihan
```

Pemulihan masalah lokal:

| Kapan | Tindakan |
|---|---|
| Segera, jika Wi-Fi terlepas | reconnect Wi-Fi ke jaringan terakhir (adapter yang masih tersambung tidak disentuh; bisa dimatikan dengan `wifi_quick_reconnect = false`) |
| 2 cek gagal berturut-turut | release/renew DHCP pada adapter fisik yang terhubung, flush DNS, reconnect Wi-Fi |
| 40 detik kemudian | restart semua adapter Ethernet & Wi-Fi fisik yang aktif, lalu reconnect Wi-Fi |
| Masih gagal | restart diulang dengan jeda 2½ → 5 → 10 → 15 menit (15 menit seterusnya) |

Selama putus, koneksi dicek ulang tiap 5 detik untuk mengonfirmasi gangguan dan mendeteksi pulihnya secepat mungkin; langkah pemulihan di atas tetap mengikuti interval. Begitu internet kembali, semua hitungan direset dan durasi gangguan dicatat di log.

Kabel LAN dicabut tapi Wi-Fi tersambung (atau sebaliknya) bukan gangguan: Windows langsung memindahkan rute, internet tetap jalan, jadi tidak ada notifikasi.

Jika koneksi putus-sambung (4 gangguan atau lebih dalam 10 menit), watchdog memberi satu notifikasi "Koneksi tidak stabil". Sampai koneksi stabil 5 menit:

- notifikasi putus/pulih ditahan, kecuali untuk gangguan yang bertahan ≥ 1 menit;
- koneksi hanya dicek berkala, tidak lagi setiap kali jaringan berubah.

Di luar kondisi itu, cek karena perubahan jaringan juga berjarak minimal 5 detik, jadi adapter yang terus naik-turun tidak memicu ping beruntun.

## Persyaratan

- Windows 10 atau 11 (x64)
- Hak Administrator untuk `install`, `uninstall`, dan `run`

## Instalasi

### Via Scoop

```powershell
scoop bucket add personal https://github.com/rendicahya/scoop-bucket
scoop install personal/net-watchdog
```

Lalu, dari **Terminal / PowerShell sebagai Administrator**, jalankan `net-watchdog install` (lihat di bawah). Setelah `scoop update net-watchdog`, jalankan `net-watchdog install` lagi agar service memakai versi baru. Service berjalan dari salinannya sendiri di `C:\Program Files\NetWatchdog\`, jadi `scoop uninstall` tidak menghapus service; pakai `net-watchdog uninstall` untuk itu.

### Manual

1. Unduh `net-watchdog.exe` dari halaman [Releases](https://github.com/rendicahya/net-watchdog/releases) (atau build dari source, lihat [Build](#build)). Exe belum ditandatangani, jadi Windows SmartScreen mungkin memberi peringatan; checksum SHA-256 disertakan di setiap release.
2. Buka **Terminal / PowerShell sebagai Administrator**, lalu:

   ```powershell
   .\net-watchdog.exe install
   ```

`install` akan:

- menyalin exe ke `C:\Program Files\NetWatchdog\` (exe hasil download boleh dihapus setelahnya);
- membuat config default; jika config sudah ada, opsi baru dari versi ini ditambahkan sebagai komentar (nilai Anda tidak diubah);
- mendaftarkan dan menjalankan service `NetWatchdog` (start otomatis, berjalan sebagai LocalSystem, restart otomatis jika crash);
- mematikan fitur hemat daya pada adapter jaringan (sering jadi penyebab adapter "tertidur");
- menyetel semua profil Wi-Fi ke auto-connect;
- membatasi folder `C:\ProgramData\NetWatchdog\` agar hanya bisa ditulis SYSTEM & Administrators (service membaca config dari sini);
- menghapus scheduled task `NetWatchdog` dari versi PowerShell lama, jika ada.

Menjalankan `install` lagi akan memperbarui exe dan service tanpa menghapus config.

### Uninstall

```powershell
net-watchdog uninstall
```

Service dan exe dihapus; config dan log di `C:\ProgramData\NetWatchdog\` dibiarkan (hapus manual jika tidak diperlukan).

## Pemakaian

```
net-watchdog status           status service, ringkasan gangguan 7 hari, dan 20 baris log terakhir
net-watchdog check            cek koneksi sekali dan tampilkan diagnosis
net-watchdog install          pasang & jalankan sebagai Windows Service  (Administrator)
net-watchdog uninstall        hentikan & hapus service                   (Administrator)
net-watchdog run [--dry-run]  jalankan di konsol (debug); --dry-run = hanya log, tanpa tindakan
net-watchdog version          tampilkan versi
```

Setelah terpasang, `net-watchdog` bisa dipanggil dari folder program, misalnya `& "C:\Program Files\NetWatchdog\net-watchdog.exe" status`. `status` dan `check` tidak butuh Administrator.

`status` juga merangkum gangguan 7 hari terakhir dari log, berguna untuk melihat apakah masalahnya lebih sering di PC atau di ISP:

```
Ringkasan 7 hari terakhir:
  Gangguan: 3 kali, total 22 mnt 34 dtk, terlama 20 mnt 0 dtk
  Penyebab: 2 di PC/LAN/Wi-Fi/router, 1 di modem/ISP
  Restart : 1 gangguan perlu restart adapter
  Terakhir: pulih 2026-12-21 11:20:00, setelah putus 20 mnt 0 dtk
```

`check` aman dijalankan kapan saja (tidak mengubah apa pun) dan berguna untuk melihat apa yang "dilihat" watchdog:

```
Adapter fisik:
  Ethernet (#10, Ethernet, terhubung)
  Wi-Fi 2 (#3, Wifi, tidak terhubung)
Default gateway: 192.168.1.1, fe80::1%10
Gateway 192.168.1.1: ping OK, ARP OK
Gateway fe80::1%10: ping OK, NDP OK
Wi-Fi Intel(R) Wi-Fi 6 AX201 160MHz: tidak tersambung
Ping 1.1.1.1: OK
Ping 8.8.8.8: OK
Ping 2606:4700:4700::1111: OK
Ping 2001:4860:4860::8888: OK
HTTP www.msftconnecttest.com/connecttest.txt: Ok
Diagnosis: Online
```

Contoh log saat terjadi gangguan:

```
2026-12-22 13:02:57  Internet putus: gateway 192.168.1.1 tidak merespons
2026-12-22 13:03:17  Pemulihan: release/renew DHCP, flush DNS, reconnect Wi-Fi
2026-12-22 13:03:21    renew DHCP Ethernet: gagal (release=true, renew=false)
2026-12-22 13:03:57  Pemulihan: restart adapter #1
2026-12-22 13:04:01    restart Ethernet: OK
2026-12-22 13:04:01    restart Wi-Fi: OK
2026-12-22 13:04:11    reconnect Wi-Fi ke "RumahKu": diminta
2026-12-22 13:04:11    restart berikutnya paling cepat dalam 2 mnt 30 dtk jika masih putus
2026-12-22 13:04:31  Internet kembali setelah 1 mnt 34 dtk (5 cek gagal, 1 restart adapter)
```

### Lokasi file

| | Lokasi |
|---|---|
| Program | `C:\Program Files\NetWatchdog\net-watchdog.exe` |
| Config | `C:\ProgramData\NetWatchdog\config.toml` |
| Log | `C:\ProgramData\NetWatchdog\net-watchdog.log` (rotasi ke `.log.old` setiap 1 MB) |

## Konfigurasi

Semua field di `config.toml` opsional. Field yang tidak diisi memakai nilai default; salah ketik nama field membuat config ditolak (dicatat di log) dan semua nilai default dipakai.

| Field | Default | Keterangan |
|---|---|---|
| `interval_secs` | `20` | Jeda antar pengecekan (minimal 5) |
| `ping_targets` | `["1.1.1.1", "8.8.8.8", "2606:4700:4700::1111", "2001:4860:4860::8888"]` | Host IPv4/IPv6 yang di-ping bersamaan; internet dianggap OK jika salah satu merespons. Jika ada target IPv4 tapi hanya IPv6 yang menjawab, kondisi itu dicatat di log. Tanpa IPv6 di jaringan, target IPv6 gagal begitu saja |
| `ping_timeout_ms` | `2000` | Timeout per ping |
| `http_check` | `true` | Cek cadangan via HTTP jika semua ping gagal |
| `http_host` | `"www.msftconnecttest.com"` | |
| `http_path` | `"/connecttest.txt"` | |
| `http_expect` | `"Microsoft Connect Test"` | Isi respons yang diharapkan; selain itu dianggap captive portal |
| `http_timeout_ms` | `5000` | |
| `renew_after_fails` | `2` | Cek gagal berturut-turut sebelum renew DHCP |
| `first_restart_after_secs` | `40` | Jeda setelah renew sebelum restart adapter pertama |
| `restart_backoff_secs` | `[150, 300, 600, 900]` | Jeda antar restart berikutnya; nilai terakhir dipakai terus |
| `restart_adapters` | `true` | `false` = hanya renew DHCP & reconnect Wi-Fi, tanpa restart adapter |
| `wifi_quick_reconnect` | `true` | Sambung ulang Wi-Fi segera (±5 detik) saat terlepas. Matikan jika Anda sering klik *Disconnect* dengan sengaja dan ingin tetap terputus |
| `notify` | `true` | Notifikasi Windows saat internet putus (setelah 2 cek gagal berturut-turut, ±5–10 detik) dan saat pulih |

Contoh — cek lebih jarang dan jangan pernah restart adapter:

```toml
interval_secs = 30
restart_adapters = false
```

Perubahan config dibaca otomatis pada pengecekan berikutnya (paling lama satu interval), tanpa restart service; log mencatat `Config dimuat ulang`. Jika config baru tidak valid, kesalahannya dicatat di log dan config yang sedang berjalan tetap dipakai. Progres pemulihan yang sedang berjalan tidak direset.

## Build

Butuh [Rust](https://rustup.rs) dengan toolchain MSVC dan [Visual Studio Build Tools](https://visualstudio.microsoft.com/visual-cpp-build-tools/) (workload *Desktop development with C++*):

```powershell
winget install Microsoft.VisualStudio.2022.BuildTools --override "--passive --wait --add Microsoft.VisualStudio.Workload.VCTools --includeRecommended"
```

Lalu:

```powershell
cargo test
cargo build --release   # hasil: target\release\net-watchdog.exe
```

### Struktur kode

| File | Isi |
|---|---|
| `src/main.rs` | CLI |
| `src/status.rs` | Perintah `status` |
| `src/summary.rs` | Ringkasan gangguan dari log |
| `src/watchdog.rs` | Loop utama, diagnosis, dan state machine pemulihan (`Monitor`, tanpa I/O sehingga bisa dites) |
| `src/net.rs` | Daftar adapter, gateway, ping ICMP, cek HTTP (Win32 IP Helper) |
| `src/wifi.rs` | Native Wi-Fi API (profil, status, connect) |
| `src/recover.rs` | Renew DHCP, restart adapter, reconnect Wi-Fi |
| `src/netwatch.rs` | Langganan notifikasi perubahan adapter/alamat IP dari Windows |
| `src/notify.rs` | Notifikasi Windows (dimunculkan di session pengguna yang login) |
| `src/service.rs` | Integrasi Windows Service |
| `src/install.rs` | Install/uninstall service |
| `src/config.rs` | Config dan lokasi file |
| `src/log.rs` | Logging dengan rotasi |

## Migrasi dari versi PowerShell

Versi awal (`net-watchdog.ps1`, scheduled task `NetWatchdog`) sudah digantikan sepenuhnya. `net-watchdog install` otomatis menghentikan dan menghapus scheduled task lama; skripnya masih bisa dilihat di riwayat git (commit `3dddd10`).

## Lisensi

[MIT](LICENSE)
