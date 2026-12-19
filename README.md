# AxeraSQL

Database SQL yang dibangun dari nol dengan Rust, **tanpa satu pun dependency**.
AxeraSQL berbicara dengan **dua protokol sekaligus**:

- **PostgreSQL** (port 7432): psql, pgAdmin, DBeaver, Navicat, PDO pgsql, pgx, node-pg, tokio-postgres, dll.
- **MySQL / MariaDB** (port 7306): mysql/mariadb CLI, Navicat, PHP mysqli & PDO mysql, Go go-sql-driver, Node mysql2, dll.

Kedua protokol memakai engine, data, user, dan transaksi yang sama, jadi aplikasi
PHP lama (MySQL) dan layanan Go baru (PostgreSQL) bisa membaca data yang sama.

> Status: **Tahap 3 (SQL lengkap untuk aplikasi keuangan)**. Lihat
> [Keterbatasan](#keterbatasan-saat-ini) dan [Roadmap](#roadmap).

## Menjalankan

```bash
cargo build --release
./target/release/axerasql --data ./data --user axera --password 'GantiPasswordIni!'
```

| Opsi | Arti |
|---|---|
| `--host 0.0.0.0` | alamat listen (default `127.0.0.1`); selain localhost **wajib** `--password` |
| `--port 7432` | port protokol PostgreSQL |
| `--mysql-port 7306` | port protokol MySQL/MariaDB; `--no-mysql` untuk mematikan |
| `--data ./data` | folder data (WAL + snapshot) |
| `--memory` | tanpa file, data hilang saat server mati |
| `--fsync` | fsync setiap commit (paling aman; commit bersamaan digabung lewat group commit) |
| `--user axera --password pw` | user axera (superuser); password disimpan sebagai hash |
| `--auth scram\|password` | metode login PostgreSQL (default SCRAM-SHA-256) |
| `--max-connections 500` | batas koneksi bersamaan (kedua protokol) |
| `--max-message 64` | ukuran maksimum satu query/paket (MB) |
| `--log-queries` | tampilkan setiap query (password disamarkan) |

Coba:

```bash
psql  -h 127.0.0.1 -p 7432 -U axera -d app
mysql -h 127.0.0.1 -P 7306 -u axera -p app
```

## Koneksi dari bahasa lain

**PHP (PDO MySQL / mysqli)**
```php
$pdo = new PDO("mysql:host=127.0.0.1;port=7306;dbname=app;charset=utf8mb4", "axera", "pw");
$st = $pdo->prepare("SELECT * FROM akun WHERE id = ?");
$st->execute([1]);
```

**PHP (PDO PostgreSQL)**
```php
$pdo = new PDO("pgsql:host=127.0.0.1;port=7432;dbname=app", "axera", "pw");
```

**Go (pgx atau go-sql-driver/mysql)**
```go
pool, _ := pgxpool.New(ctx, "postgres://axera:pw@127.0.0.1:7432/app?sslmode=disable")
db, _ := sql.Open("mysql", "axera:pw@tcp(127.0.0.1:7306)/app")
```

**Node.js (pg atau mysql2)**
```js
const pool = new Pool({ host: '127.0.0.1', port: 7432, user: 'axera', password: 'pw', database: 'app' });
const conn = await mysql.createConnection({ host: '127.0.0.1', port: 7306, user: 'axera', password: 'pw', database: 'app' });
```

**Rust (tokio-postgres)**
```rust
let (client, conn) = tokio_postgres::connect("host=127.0.0.1 port=7432 user=axera password=pw", NoTls).await?;
```

**Navicat / DBeaver / HeidiSQL / pgAdmin** (langkah rinci di [docs/GUI.md](docs/GUI.md)): pilih koneksi PostgreSQL (port 7432) atau MySQL (port 7306).
Tab tabel, kolom, index, DDL, dan data sudah bisa dibuka.

Contoh lengkap (CRUD, transaksi, DECIMAL) untuk PHP, Go, Node.js, dan Rust ada di
[`examples/`](examples) dan dijelaskan di [docs/DRIVERS.md](docs/DRIVERS.md); jalankan semuanya dengan
`./scripts/examples.sh`. Uji kompatibilitas yang lebih rinci ada di folder `clients/`.

## Dokumentasi

- [Instalasi Windows & Linux](docs/INSTALL.md) (binary, build dari source, service systemd, pemecahan masalah)
- [Navicat, DBeaver, HeidiSQL, pgAdmin](docs/GUI.md)
- [Contoh koneksi per bahasa](docs/DRIVERS.md)

## SQL yang didukung

**Tipe data**: BIGINT/INT/SMALLINT/TINYINT, SERIAL/BIGSERIAL/AUTO_INCREMENT/IDENTITY,
**DECIMAL/NUMERIC(p,s) presisi tepat** (fixed-point 128-bit, cocok untuk uang),
DOUBLE/FLOAT/REAL, TEXT/VARCHAR/CHAR, BOOLEAN, DATE, TIMESTAMP/DATETIME, INTERVAL.

**DDL**: CREATE/DROP TABLE, constraint PRIMARY KEY, UNIQUE, NOT NULL, DEFAULT, CHECK,
FOREIGN KEY (RESTRICT), CREATE [UNIQUE] INDEX / DROP INDEX, ALTER TABLE (ADD/DROP/RENAME
COLUMN, ALTER TYPE, SET/DROP DEFAULT, SET/DROP NOT NULL, ADD/DROP CONSTRAINT, RENAME), TRUNCATE.

**Query**:
- SELECT dengan WHERE, GROUP BY, HAVING, ORDER BY, LIMIT/OFFSET (juga `LIMIT a,b`), DISTINCT
- JOIN: INNER, LEFT, RIGHT, FULL, CROSS, `USING`; hash join dan index nested-loop otomatis
- Subquery skalar, `IN (SELECT ..)`, `EXISTS`, tabel turunan `FROM (SELECT ..) x`
- CTE `WITH`, UNION / INTERSECT / EXCEPT [ALL], CASE, COALESCE/NULLIF/IF/IFNULL
- Agregat: count, sum, avg, min, max, `count(DISTINCT ..)`, string_agg/group_concat, bool_and/bool_or
- **Window function**: `SUM(..) OVER (PARTITION BY .. ORDER BY ..)` (saldo berjalan), ROW_NUMBER,
  RANK, DENSE_RANK, LAG, LEAD, FIRST_VALUE, LAST_VALUE, NTILE, PERCENT_RANK, CUME_DIST
- ~60 fungsi: string (substring, trim, replace, lpad, concat_ws, ...), matematika (round,
  trunc, floor, power, ...), tanggal (now, date_trunc, date_part/EXTRACT, age, datediff,
  to_char/date_format, `tanggal + INTERVAL '1 month'`), md5, uuid

**DML**: INSERT (multi-baris, INSERT..SELECT, DEFAULT VALUES), `ON CONFLICT DO NOTHING/UPDATE`,
`ON DUPLICATE KEY UPDATE`, REPLACE, INSERT IGNORE, UPDATE, DELETE, RETURNING.

**Transaksi**: BEGIN/START TRANSACTION, COMMIT, ROLLBACK, `SET autocommit=0` (MySQL).

**Prepared statement**: `$1` (PostgreSQL) dan `?` (MySQL, protokol biner), aman dari SQL injection
karena parameter diikat di level AST.

**Dialek MySQL**: backtick, `"string"`, escape backslash, `#` komentar, SHOW DATABASES/TABLES/
[FULL] COLUMNS/INDEX/CREATE TABLE/TABLE STATUS/VARIABLES/GRANTS/..., DESCRIBE, USE, SET NAMES,
`@@variabel`, `@variabel` user, DATABASE(), LAST_INSERT_ID(), information_schema
(TABLES, COLUMNS, STATISTICS, KEY_COLUMN_USAGE, ...).

**User & hak akses**: CREATE/ALTER/DROP USER (juga `'u'@'%' IDENTIFIED BY`), GRANT/REVOKE
SELECT/INSERT/UPDATE/DELETE per tabel atau semua tabel.

## Keamanan

- Login **SCRAM-SHA-256** (PostgreSQL) dan **mysql_native_password / caching_sha2_password**
  (MySQL). Password tidak pernah disimpan polos: WAL hanya berisi verifier/hash (file WAL
  dibuat dengan izin 0600).
- Server menolak start di alamat non-localhost tanpa password.
- Hak akses per tabel; perintah DDL dan manajemen user hanya untuk superuser.
- Blokir brute force: 5 kali gagal login dari satu IP diblokir 60 detik; jeda 300 ms per gagal;
  user tidak dikenal diperlakukan sama dengan password salah (tidak bocor nama user).
- Batas koneksi, batas ukuran pesan, timeout autentikasi 15 detik.
- Panic saat eksekusi ditangkap: statement dibatalkan, server tetap hidup.
- Uji fuzz: 3.000 koneksi PostgreSQL dan 1.500 koneksi MySQL berisi paket acak/rusak, server
  tetap melayani query sesudahnya.
- Log query menyamarkan password.

## Arsitektur

```
src/
  lexer.rs       SQL -> token (dialek PostgreSQL & MySQL)
  parser.rs      token -> AST (recursive descent)
  ast.rs         struktur AST + konversi balik ke SQL (untuk WAL)
  value.rs       tipe data, konversi, perbandingan
  decimal.rs     DECIMAL fixed-point 128-bit (pembulatan half-up seperti PostgreSQL)
  datetime.rs    DATE / TIMESTAMP / INTERVAL
  expr.rs        evaluasi ekspresi, ~60 fungsi, agregasi
  engine.rs      tabel, index, transaksi (MVCC), eksekusi, scan paralel
  engine/ddl.rs  constraint (UNIQUE, CHECK, FOREIGN KEY), ALTER TABLE
  engine/query.rs JOIN, subquery, CTE, UNION, window function
  engine/users.rs user, GRANT/REVOKE
  auth.rs        SHA-1/SHA-256/HMAC/PBKDF2/MD5, SCRAM, verifier password
  wal.rs         write-ahead log + group commit
  pgwire.rs      protokol PostgreSQL v3 (simple + extended query, SCRAM)
  mysqlwire.rs   protokol MySQL/MariaDB (teks + prepared statement biner)
  catalog.rs     pg_catalog/information_schema tiruan untuk tool GUI
```

Kenapa cepat:

- **Data di RAM**, index primary key berbasis hash (O(1)) dan index sekunder B-Tree.
- **Scan & agregasi paralel** ke semua core CPU (gaya ClickHouse untuk agregasi).
- **Top-N**: `ORDER BY ... LIMIT n` tidak mengurutkan seluruh tabel.
- `COUNT(*)` tanpa filter dijawab O(1).
- **Hash join** dan index nested-loop join dipilih otomatis.
- **MVCC ringan + row-level lock**: pembaca tidak menunggu transaksi lain selesai, transaksi
  yang menyentuh baris berbeda berjalan paralel, deadlock dideteksi otomatis.
- **Group commit**: banyak commit digabung dalam satu tulis ke disk.
- **WAL per-baris**: setiap COMMIT ditulis atomik; crash di tengah tulis dibuang saat
  replay. `CHECKPOINT` memadatkan WAL menjadi snapshot.

Isolasi transaksi: **READ COMMITTED** (sama dengan default PostgreSQL).

## Benchmark

Driver dan query yang **sama persis**, 1 juta baris, mesin yang sama (4 vCPU, 15 GB RAM).
Latensi = median 15 kali jalan. Kolom AxeraSQL diukur ulang setelah semua fitur Tahap 2-3
dan keamanan ditambahkan.

Pengaturan durabilitas disamakan: PostgreSQL `synchronous_commit=off`,
MariaDB `innodb_flush_log_at_trx_commit=2`, AxeraSQL tanpa `--fsync`
(semua commit masuk ke OS, fsync tidak di setiap commit). Buffer pool/shared_buffers 2 GB.

**Lewat protokol PostgreSQL (Go pgx)**

| Uji | AxeraSQL | PostgreSQL 16 |
|---|---|---|
| Load 1 juta baris (batch 1000, 4 koneksi) | **0,96 dtk** | 1,49 dtk |
| CREATE INDEX pada 1 juta baris | **227 ms** | 226 ms |
| Point lookup PK (`WHERE id = $1`) | **49 µs** | 60 µs |
| `COUNT(*)` seluruh tabel | **0,05 ms** | 15,8 ms |
| `SUM` + `AVG` seluruh tabel | **19,8 ms** | 24,3 ms |
| `GROUP BY` kategori (count, sum, min, max) | **25,0 ms** | 43,6 ms |
| Filter ber-index (`akun = $1`) | **99 µs** | 103 µs |
| Filter tanpa index (`nominal > 1400`) | **16,7 ms** | 22,1 ms |
| Range + GROUP BY (`akun < 1000`) | **5,5 ms** | 8,9 ms |
| `ORDER BY nominal DESC LIMIT 10` | **12,2 ms** | 33,1 ms |
| Point SELECT, 16 klien paralel | **142 rb/dtk** | 120 rb/dtk |
| INSERT 1 baris autocommit, 16 klien | **98 rb/dtk** | 84 rb/dtk |
| Transfer saldo (BEGIN, 2× UPDATE, COMMIT), 16 klien | **35,4 rb/dtk** | 34,2 rb/dtk |
| Total saldo tetap konsisten setelah transfer | OK | OK |

**Lewat protokol MySQL (Go go-sql-driver/mysql)**

| Uji | AxeraSQL | MariaDB 10.11 |
|---|---|---|
| Load 1 juta baris | **1,00 dtk** | 1,99 dtk |
| CREATE INDEX | **223 ms** | 532 ms |
| Point lookup PK | **86 µs** | 102 µs |
| `COUNT(*)` | **0,04 ms** | 69 ms |
| `SUM` + `AVG` | **15,5 ms** | 86 ms |
| `GROUP BY` kategori | **22,6 ms** | 1.187 ms |
| Filter ber-index | **99 µs** | 333 µs |
| Filter tanpa index | **14,6 ms** | 66,6 ms |
| Range + GROUP BY | **4,7 ms** | 277 ms |
| `ORDER BY ... LIMIT 10` | **9,9 ms** | 108 ms |
| Point SELECT, 16 klien | **63 rb/dtk** | 53 rb/dtk |
| INSERT autocommit, 16 klien | **51 rb/dtk** | 48 rb/dtk |
| Transfer saldo, 16 klien | **19,1 rb/dtk** | 17,1 rb/dtk |

Ulangi sendiri: `bench/postgres-axerasql` (AxeraSQL & PostgreSQL) dan `bench/mysql`
(AxeraSQL lewat port 7306 & MariaDB/MySQL).

Catatan jujur: keunggulan terbesar ada di agregasi dan scan paralel. Untuk transaksi
tulis yang banyak bolak-balik jaringan, hasilnya sedikit di atas PostgreSQL/MariaDB.
Driver Go MySQL melakukan prepare+execute+close per query berparameter, sehingga angka
throughput lewat port 7306 lebih rendah daripada lewat pgx untuk server yang sama.
Penambahan DECIMAL, constraint, dan keamanan membuat scan sekitar 10-30% lebih lambat
dibanding versi Tahap 1, tetapi masih lebih cepat dari PostgreSQL dan MariaDB di semua uji
di atas. Perbandingan ini adil untuk data yang muat di RAM.

## Uji & build otomatis

- `cargo test` : unit test parser, DECIMAL, tanggal, kriptografi, engine, constraint, JOIN,
  subquery, UPSERT, window function, transaksi, isolasi, replay WAL
- `scripts/integration.sh` : jalankan server lalu uji lewat psql, mysql CLI, PHP (PDO pgsql,
  PDO mysql, mysqli), Node.js (pg, mysql2), cek password salah ditolak, hak akses GRANT,
  password tidak tersimpan polos di WAL, restart server dan pastikan data tetap utuh
- `scripts/examples.sh` : jalankan semua contoh di `examples/` (PHP, Node.js, Go, Rust; PostgreSQL dan MySQL)
- `.github/workflows/ci.yml` : build + test di Linux, Windows, macOS; uji integrasi;
  benchmark singkat lewat Go pgx dan Go MySQL; uji driver Rust tokio-postgres

## Keterbatasan saat ini

- Semua data harus muat di RAM (disk untuk WAL/snapshot/pemulihan).
- Belum ada TLS: jalankan di jaringan privat/VPN, atau di belakang tunnel (stunnel, SSH, WireGuard).
- Isolasi READ COMMITTED + row lock (belum SERIALIZABLE); SAVEPOINT belum didukung (ditolak
  dengan pesan jelas, tidak diabaikan diam-diam).
- Index, PRIMARY KEY, UNIQUE, FOREIGN KEY satu kolom; FOREIGN KEY hanya RESTRICT (tanpa CASCADE).
- Belum ada VIEW, stored procedure, trigger, subquery berkorelasi.
- Window frame hanya default, `ROWS UNBOUNDED PRECEDING .. CURRENT ROW`, dan seluruh partisi.
- Satu database per server (nama database di koneksi boleh apa saja).

## Roadmap

1. **Tahap 1 – Fondasi (selesai)**: parser, engine, index, WAL, transaksi MVCC,
   protokol PostgreSQL, agregasi paralel, benchmark, CI.
2. **Tahap 2 – Siap keuangan (selesai)**: DECIMAL presisi tepat, DATE/TIMESTAMP/INTERVAL,
   UNIQUE, DEFAULT, CHECK, FOREIGN KEY, ALTER TABLE.
3. **Tahap 3 – SQL lengkap (selesai)**: JOIN, subquery, CTE, UNION, UPSERT, RETURNING,
   window function, protokol MySQL/MariaDB, user + SCRAM + GRANT.
4. **Tahap 4 – Skala besar ala ClickHouse**: penyimpanan kolumnar terkompresi,
   eksekusi vektor (SIMD), data lebih besar dari RAM, snapshot otomatis.
5. **Tahap 5 – Produksi**: TLS, SAVEPOINT, SERIALIZABLE, VIEW, replikasi, backup online, metrik.
