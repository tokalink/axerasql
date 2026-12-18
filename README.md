# AxeraSQL

Database SQL yang dibangun dari nol dengan Rust, **tanpa satu pun dependency**.
AxeraSQL berbicara dengan **protokol PostgreSQL**, jadi bisa langsung dipakai dari
PHP, Go, Rust, Node.js, Python, dll. memakai driver PostgreSQL yang sudah ada,
tanpa driver khusus.

> Status: **Tahap 1 (fondasi)**. Sudah cepat dan transaksional, tetapi belum
> punya semua fitur PostgreSQL/MySQL. Lihat [Keterbatasan](#keterbatasan-saat-ini) dan
> [Roadmap](#roadmap).

## Menjalankan

```bash
cargo build --release
./target/release/axerasql --data ./data --port 5433
```

Opsi:

| Opsi | Arti |
|---|---|
| `--host 0.0.0.0` | alamat listen (default `127.0.0.1`) |
| `--port 5433` | port (default 5433 agar tidak bentrok dengan PostgreSQL) |
| `--data ./data` | folder data (WAL) |
| `--memory` | tanpa file, data hilang saat server mati |
| `--fsync` | fsync setiap commit (paling aman; commit bersamaan digabung lewat group commit) |
| `--password rahasia` | wajibkan password |

Coba dengan psql: `psql -h 127.0.0.1 -p 5433 -U app -d app`

## Koneksi dari bahasa lain

Pakai driver PostgreSQL biasa, arahkan ke port AxeraSQL.

**PHP (PDO)**
```php
$pdo = new PDO("pgsql:host=127.0.0.1;port=5433;dbname=app", "app", "");
$st = $pdo->prepare("SELECT * FROM akun WHERE id = ?");
$st->execute([1]);
```

**Go (pgx)**
```go
pool, _ := pgxpool.New(ctx, "postgres://app@127.0.0.1:5433/app?sslmode=disable")
pool.QueryRow(ctx, "SELECT saldo FROM akun WHERE id = $1", 1).Scan(&saldo)
```

**Node.js (pg)**
```js
const pool = new Pool({ host: '127.0.0.1', port: 5433, user: 'app', database: 'app' });
const r = await pool.query('SELECT * FROM akun WHERE id = $1', [1]);
```

**Rust (tokio-postgres)**
```rust
let (client, conn) = tokio_postgres::connect("host=127.0.0.1 port=5433 user=app", NoTls).await?;
let row = client.query_one("SELECT saldo FROM akun WHERE id = $1", &[&1i64]).await?;
```

Contoh lengkap yang diuji otomatis ada di folder `clients/`.

## SQL yang didukung

- `CREATE TABLE` (BIGINT/INT, SERIAL/BIGSERIAL/AUTO_INCREMENT, DOUBLE/FLOAT/NUMERIC, TEXT/VARCHAR, BOOLEAN, `PRIMARY KEY`, `NOT NULL`), `DROP TABLE`
- `CREATE INDEX` / `DROP INDEX` (B-Tree, satu kolom)
- `INSERT ... VALUES (...), (...) RETURNING ...`
- `SELECT` dengan `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY`, `LIMIT`, `OFFSET`
- Agregat `count`, `sum`, `avg`, `min`, `max`, termasuk di dalam ekspresi (`sum(debit) - sum(kredit)`)
- Operator `= <> < > <= >= AND OR NOT IN BETWEEN LIKE ILIKE IS NULL || + - * / %`, `CAST`, `::`
- Fungsi `lower upper length abs round coalesce concat version`
- `UPDATE`, `DELETE`
- `BEGIN` / `COMMIT` / `ROLLBACK`, `SHOW TABLES`, `CHECKPOINT`
- Prepared statement dengan parameter `$1, $2, ...` (aman dari SQL injection)

## Arsitektur

```
src/
  lexer.rs    SQL -> token
  parser.rs   token -> AST (recursive descent)
  ast.rs      struktur AST + konversi balik ke SQL
  value.rs    tipe data & perbandingan
  expr.rs     evaluasi ekspresi, fungsi, agregasi
  engine.rs   tabel, index, transaksi (MVCC), eksekusi, scan paralel
  wal.rs      write-ahead log + group commit
  pgwire.rs   server protokol PostgreSQL v3 (simple + extended query)
```

Kenapa cepat:

- **Data di RAM**, index primary key berbasis hash (O(1)) dan index sekunder B-Tree.
- **Scan & agregasi paralel** ke semua core CPU (gaya ClickHouse untuk agregasi).
- **Top-N**: `ORDER BY ... LIMIT n` tidak mengurutkan seluruh tabel.
- `COUNT(*)` tanpa filter dijawab O(1).
- **MVCC ringan + row-level lock**: pembaca tidak menunggu transaksi lain selesai, transaksi
  yang menyentuh baris berbeda berjalan paralel, deadlock dideteksi otomatis.
- **Group commit**: banyak commit digabung dalam satu tulis ke disk.
- **WAL per-baris**: setiap COMMIT ditulis atomik; crash di tengah tulis dibuang saat
  replay. `CHECKPOINT` memadatkan WAL menjadi snapshot.

Isolasi transaksi: **READ COMMITTED** (sama dengan default PostgreSQL).

## Benchmark

Driver dan query yang **sama persis** (Go pgx / go-sql-driver), 1 juta baris,
mesin yang sama (4 vCPU, 15 GB RAM). Latensi = median 15 kali jalan.

Pengaturan durabilitas disamakan: PostgreSQL `synchronous_commit=off`,
MariaDB `innodb_flush_log_at_trx_commit=2`, AxeraSQL tanpa `--fsync`
(semua commit masuk ke OS, fsync tidak di setiap commit). Buffer pool/shared_buffers 2 GB.

| Uji | AxeraSQL | PostgreSQL 16 | MariaDB 10.11 |
|---|---|---|---|
| Load 1 juta baris (batch 1000, 4 koneksi) | **0,89 dtk** | 1,49 dtk | 1,99 dtk |
| CREATE INDEX pada 1 juta baris | **196 ms** | 226 ms | 532 ms |
| Point lookup PK (`WHERE id = $1`) | 61 µs | 60 µs | 102 µs |
| `COUNT(*)` seluruh tabel | **0,06 ms** | 15,8 ms | 69 ms |
| `SUM` + `AVG` seluruh tabel | **14,7 ms** | 24,3 ms | 86 ms |
| `GROUP BY` kategori (count, sum, min, max) | **20,9 ms** | 43,6 ms | 1.187 ms |
| Filter ber-index (`akun = $1`) | **61 µs** | 103 µs | 333 µs |
| Filter tanpa index (`nominal > 1400`) | **11,4 ms** | 22,1 ms | 66,6 ms |
| Range + GROUP BY (`akun < 1000`) | **6,1 ms** | 8,9 ms | 277 ms |
| `ORDER BY nominal DESC LIMIT 10` | **9,7 ms** | 33,1 ms | 108 ms |
| Point SELECT, 16 klien paralel | **143 rb/dtk** | 120 rb/dtk | 53 rb/dtk |
| INSERT 1 baris autocommit, 16 klien | **94 rb/dtk** | 84 rb/dtk | 48 rb/dtk |
| Transfer saldo (BEGIN, 2× UPDATE, COMMIT), 16 klien | 34,6 rb/dtk | 34,2 rb/dtk | 17,1 rb/dtk |
| Total saldo tetap konsisten setelah transfer | OK | OK | OK |

Ulangi sendiri: `bench/postgres-axerasql` (AxeraSQL & PostgreSQL) dan `bench/mysql`.

Catatan jujur: keunggulan terbesar ada di agregasi dan baca paralel. Untuk
transaksi tulis yang banyak bolak-balik jaringan, hasilnya setara PostgreSQL.
Perbandingan ini adil untuk data yang muat di RAM; PostgreSQL/MySQL tetap
bisa menangani data yang jauh lebih besar dari RAM, AxeraSQL belum (lihat roadmap).

## Uji & build otomatis

- `cargo test` : unit test parser, engine, transaksi, isolasi, replay WAL
- `scripts/integration.sh` : jalankan server lalu uji lewat psql, PHP (PDO), Node.js (pg),
  restart server dan pastikan data tetap utuh
- `.github/workflows/ci.yml` : build + test di Linux, Windows, macOS; uji integrasi;
  benchmark singkat lewat Go pgx; uji driver Rust tokio-postgres

## Keterbatasan saat ini

- Semua data harus muat di RAM (disk hanya untuk WAL/pemulihan).
- **Belum ada tipe DECIMAL presisi tepat** (NUMERIC sementara disimpan sebagai
  DOUBLE). Untuk uang, simpan dalam satuan terkecil (sen/rupiah) sebagai BIGINT
  sampai Tahap 2 selesai.
- Belum ada tipe DATE/TIMESTAMP, JOIN, subquery, UNIQUE selain PRIMARY KEY,
  DEFAULT, FOREIGN KEY, ALTER TABLE.
- Index & primary key satu kolom.
- Autentikasi password cleartext, belum TLS. Jalankan di jaringan privat.

## Roadmap

1. **Tahap 1 – Fondasi (selesai)**: parser, engine, index, WAL, transaksi MVCC,
   protokol PostgreSQL, agregasi paralel, benchmark, CI.
2. **Tahap 2 – Siap keuangan**: DECIMAL presisi tepat (fixed-point 128-bit),
   DATE/TIMESTAMP, UNIQUE, DEFAULT, CHECK, FOREIGN KEY, ALTER TABLE, isolasi SERIALIZABLE opsional.
3. **Tahap 3 – SQL lengkap**: JOIN (hash join paralel), subquery, CTE (`WITH`), UNION, window function.
4. **Tahap 4 – Skala besar ala ClickHouse**: penyimpanan kolumnar terkompresi,
   eksekusi vektor (SIMD), data lebih besar dari RAM, snapshot otomatis.
5. **Tahap 5 – Produksi**: SCRAM-SHA-256 + TLS, replikasi, backup online, metrik.
