# Instalasi AxeraSQL

AxeraSQL adalah satu file program (tanpa dependency runtime). Ada dua cara memakainya:
unduh binary siap pakai, atau build dari source.

## Windows

### Opsi A: binary siap pakai
1. Unduh `axerasql-windows-x64.exe` (dari artifact CI job *Build & unit test (windows-latest)*
   atau dari rilis, jika tersedia), taruh di folder mis. `C:\axerasql\`.
2. Buka **PowerShell** di folder itu dan jalankan:

```powershell
.\axerasql-windows-x64.exe --data .\data --user axera --password "GantiPasswordIni!"
```

3. Jika Windows Defender Firewall bertanya, izinkan hanya untuk **jaringan privat**
   (atau tidak usah diizinkan bila klien ada di komputer yang sama).

### Opsi B: build dari source
1. Pasang Rust: <https://rustup.rs> (pilih toolchain `stable`; di Windows butuh
   *Visual Studio Build Tools* dengan komponen "Desktop development with C++").
2. Lalu:

```powershell
git clone https://github.com/tokalink/axerasql
cd axerasql
cargo build --release
.\target\release\axerasql.exe --data .\data --user axera --password "GantiPasswordIni!"
```

### Menjalankan otomatis sebagai service (opsional)
Gunakan [NSSM](https://nssm.cc): `nssm install AxeraSQL C:\axerasql\axerasql.exe --data C:\axerasql\data --user axera --password ...`
lalu `nssm start AxeraSQL`.

## Linux

```bash
sudo apt-get install -y build-essential curl git      # Debian/Ubuntu
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
git clone https://github.com/tokalink/axerasql && cd axerasql
cargo build --release
./target/release/axerasql --data ./data --user axera --password 'GantiPasswordIni!'
```

Pasang ke sistem dan jalankan sebagai service systemd:

```bash
sudo install -m 755 target/release/axerasql /usr/local/bin/
sudo useradd --system --home /var/lib/axerasql --create-home axerasql
sudo tee /etc/axerasql.env >/dev/null <<'ENV'
AXERA_PASSWORD=GantiPasswordIni!
ENV
sudo chmod 600 /etc/axerasql.env

sudo tee /etc/systemd/system/axerasql.service >/dev/null <<'UNIT'
[Unit]
Description=AxeraSQL
After=network.target

[Service]
User=axerasql
EnvironmentFile=/etc/axerasql.env
ExecStart=/bin/sh -c 'exec /usr/local/bin/axerasql --data /var/lib/axerasql --user axera --password "$AXERA_PASSWORD" --fsync'
Restart=on-failure
LimitNOFILE=65536

[Install]
WantedBy=multi-user.target
UNIT
sudo systemctl daemon-reload && sudo systemctl enable --now axerasql
```

> Catatan: password lewat argumen terlihat di daftar proses (`ps`). Untuk produksi, batasi akses
> ke mesin itu atau buat user sendiri dengan `CREATE USER` lalu jangan memakai axera sehari-hari.

## Opsi penting

| Opsi | Keterangan |
|---|---|
| `--data DIR` | folder data (WAL + snapshot). Tanpa ini pakai `--memory`. |
| `--host 0.0.0.0` | terima koneksi dari jaringan. **Wajib** `--password`. Default hanya `127.0.0.1`. |
| `--port 7432` / `--mysql-port 7306` | port protokol PostgreSQL / MySQL. `--no-mysql` mematikan MySQL. |
| `--fsync` | fsync tiap commit (paling aman, sedikit lebih lambat) |

Daftar lengkap ada di [README](../README.md#menjalankan). Belum ada TLS: untuk akses lewat
internet, gunakan VPN/WireGuard atau tunnel SSH, jangan buka port langsung.

## Port yang dipakai

Port bawaan sengaja berbeda dari PostgreSQL (5432) dan MySQL/MariaDB (3306) agar bisa berjalan
berdampingan: **7432** untuk protokol PostgreSQL dan **7306** untuk protokol MySQL/MariaDB. User admin bawaan
bernama **axera**. Ganti dengan `--port`, `--mysql-port`, dan `--user`.
Cek yang memakai port: Windows `netstat -ano | findstr :7306`, Linux `ss -ltnp | grep 7306`.

## Verifikasi

```bash
psql  -h 127.0.0.1 -p 7432 -U axera -d app -c "SELECT version()"
mysql -h 127.0.0.1 -P 7306 -u axera -p app -e "SELECT @@version_comment"
```

Lanjut: [panduan Navicat/DBeaver/HeidiSQL](GUI.md) dan [contoh kode per bahasa](DRIVERS.md).

## Pemecahan masalah

| Gejala | Penyebab / solusi |
|---|---|
| `Address already in use` | port dipakai program lain; ganti `--port` / `--mysql-port` |
| Klien dari komputer lain tidak bisa konek | jalankan dengan `--host 0.0.0.0 --password ...` dan buka firewall untuk port itu |
| `password authentication failed` | 5 kali gagal diblokir 60 detik per IP; tunggu lalu coba lagi |
| Server menolak start di `--host 0.0.0.0` | wajib `--password` |
| Data hilang setelah restart | server dijalankan dengan `--memory` atau tanpa `--data` |
