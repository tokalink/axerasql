# Menyambungkan tool GUI (Navicat, DBeaver, HeidiSQL, dll.)

Jalankan server dulu:

```bash
axerasql --data ./data --user admin --password 'GantiPasswordIni!'
```

AxeraSQL bisa dihubungi lewat **dua jalur**. Pilih sesuai tool/driver yang Anda punya:

| Jalur | Port | Pilih jenis koneksi |
|---|---|---|
| PostgreSQL | **5433** | PostgreSQL |
| MySQL / MariaDB | **3306** | MySQL atau MariaDB |

Isian umum di semua tool: **Host** `127.0.0.1`, **Username/Password** sesuai `--user/--password`,
**Database** isi `app` (nama bebas, hanya ada satu database per server). **Jangan** aktifkan SSL/TLS
(belum didukung); jika ada pilihan, set *SSL mode = disable*.

## Navicat

**Jalur PostgreSQL**
1. *Connection* → **PostgreSQL**.
2. Connection Name: `AxeraSQL`; Host: `127.0.0.1`; Port: `5433`; Initial Database: `app`;
   User Name/Password: sesuai server.
3. Tab *SSL*, *SSH*, *HTTP* biarkan mati. **Test Connection** → OK.

**Jalur MySQL**
1. *Connection* → **MySQL** (atau **MariaDB**).
2. Host `127.0.0.1`, Port `3306`, user/password sesuai server. Test Connection.

Tabel, kolom, index, DDL, dan data bisa dibuka dan diedit dari tab objek. Jika Navicat
menampilkan peringatan versi, abaikan: server memperkenalkan diri sebagai AxeraSQL yang
kompatibel dengan MySQL 8 / PostgreSQL 16.

## DBeaver

1. *Database → New Database Connection*.
2. Pilih **PostgreSQL** (port 5433) atau **MySQL**/**MariaDB** (port 3306), *Next*.
3. Isi Host, Port, Database `app`, Username, Password. Driver diunduh otomatis saat pertama kali.
4. Untuk jalur MySQL, tab *Driver properties* → set `allowPublicKeyRetrieval=true` dan `useSSL=false`
   bila muncul error "Public Key Retrieval is not allowed" atau "SSL".
5. *Test Connection* lalu *Finish*. Navigator database memperlihatkan tabel dan struktur.

## HeidiSQL (Windows)

1. *Session Manager → New → Session in root folder*.
2. *Network type*: **MariaDB or MySQL (TCP/IP)** (jalur MySQL, port 3306) atau
   **PostgreSQL (TCP/IP)** (port 5433).
3. Hostname `127.0.0.1`, User, Password, Port. Untuk PostgreSQL isi *Database* `app`.
4. Tab *Advanced*: tidak perlu mengubah apa pun. Klik **Open**.

> HeidiSQL paling nyaman lewat jalur MySQL.

## pgAdmin / psql / mysql CLI

```bash
psql  -h 127.0.0.1 -p 5433 -U admin -d app
mysql -h 127.0.0.1 -P 3306 -u admin -p app
```

pgAdmin: *Register → Server*, tab *Connection*: host, port 5433, Maintenance database `app`,
username/password; tab *SSL* set `Disable`.

## Pemecahan masalah

- **Connection refused**: server belum jalan, atau port salah. Dari komputer lain pastikan server
  memakai `--host 0.0.0.0` dan firewall mengizinkan portnya.
- **Access denied / authentication failed**: user/password salah. 5 kali gagal berturut-turut dari satu
  IP diblokir 60 detik.
- **Tabel tidak muncul di tree**: klik kanan *Refresh*; pastikan user punya hak (`GRANT SELECT ON tabel TO user`).
- **Error SSL**: matikan SSL di tool; AxeraSQL belum memiliki TLS. Untuk akses jarak jauh pakai
  *SSH tunnel* bawaan Navicat/DBeaver/HeidiSQL (tab SSH).
