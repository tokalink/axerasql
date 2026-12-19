# Contoh koneksi per bahasa

Semua contoh ada di folder [`examples/`](../examples) dan **diuji otomatis** (`scripts/examples.sh`, juga
di CI). Setiap contoh: membuat tabel, INSERT berparameter, transaksi (transfer saldo), SELECT, memeriksa
total DECIMAL tepat (`6000000.50`), lalu membersihkan tabelnya.

Jalankan server, lalu atur environment yang dibaca semua contoh:

```bash
axerasql --data ./data --user axera --password 'pw' &

export AXERA_USER=axera AXERA_PASSWORD=pw
# opsional: AXERA_HOST (default 127.0.0.1), AXERA_PG_PORT (7432), AXERA_MYSQL_PORT (7306)
```

| Bahasa | Protokol | Driver | Perintah |
|---|---|---|---|
| PHP | PostgreSQL | PDO pgsql | `php examples/php/pdo_pgsql.php` |
| PHP | MySQL | PDO mysql | `php examples/php/pdo_mysql.php` |
| PHP | MySQL | mysqli | `php examples/php/mysqli.php` |
| Node.js | PostgreSQL | `pg` | `cd examples/node && npm i && node pg.js` |
| Node.js | MySQL | `mysql2` | `node mysql2.js` |
| Go | PostgreSQL | `pgx/v5` | `cd examples/go/pgx && go run .` |
| Go | MySQL | `go-sql-driver/mysql` | `cd examples/go/mysql && go run .` |
| Rust | PostgreSQL | `tokio-postgres` | `cd examples/rust && cargo run --release --bin pg` |
| Rust | MySQL | crate `mysql` | `cargo run --release --bin mysql` |

Jalankan semuanya sekaligus (server sementara dibuat otomatis): `./scripts/examples.sh`.

## PHP

Butuh ekstensi `pdo_pgsql` / `pdo_mysql` / `mysqli` (Ubuntu: `apt install php-pgsql php-mysql`;
Windows: aktifkan di `php.ini`, mis. `extension=pdo_pgsql`).

```php
// PostgreSQL
$pdo = new PDO("pgsql:host=127.0.0.1;port=7432;dbname=app", "axera", "pw",
               [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION]);
// MySQL
$pdo = new PDO("mysql:host=127.0.0.1;port=7306;dbname=app;charset=utf8mb4", "axera", "pw",
               [PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_EMULATE_PREPARES => false]);
// mysqli
$db = new mysqli("127.0.0.1", "axera", "pw", "app", 7306);
```

Baca `DECIMAL` sebagai string (jangan `float`) untuk uang.

## Go

```go
pool, _ := pgxpool.New(ctx, "postgres://axera:pw@127.0.0.1:7432/app?sslmode=disable")
db, _   := sql.Open("mysql", "axera:pw@tcp(127.0.0.1:7306)/app?parseTime=true")
```

Jika password mengandung karakter khusus (`@ : / ?`), URL-escape untuk pgx (`url.QueryEscape`).

## Node.js

```js
const pool = new Pool({ host: '127.0.0.1', port: 7432, user: 'axera', password: 'pw', database: 'app' }); // pg
const conn = await mysql.createConnection({ host: '127.0.0.1', port: 7306, user: 'axera', password: 'pw',
                                            database: 'app', decimalNumbers: false });                   // mysql2
```

`pg` mengembalikan `DECIMAL` sebagai string dan `BIGINT` sebagai string; itu disengaja agar presisi aman.
Untuk transaksi, ambil **satu** koneksi (`pool.connect()` / `pool.getConnection()`) dan pakai untuk
BEGIN..COMMIT; `pool.query` bisa memakai koneksi berbeda tiap panggilan.

## Rust

```rust
// tokio-postgres
let (client, conn) = tokio_postgres::connect("host=127.0.0.1 port=7432 user=axera password=pw dbname=app", NoTls).await?;
tokio::spawn(async move { let _ = conn.await; });
// crate mysql
let pool = Pool::new(Opts::from_url("mysql://axera:pw@127.0.0.1:7306/app?prefer_socket=false")?)?;
```

Catatan untuk Rust:
- `tokio-postgres` memetakan `DECIMAL` ke tipe khusus; cara paling mudah tanpa dependency tambahan adalah
  mengirim `$1::text::decimal` dan membaca kolom dengan `col::text` (lihat contoh).
- Crate `mysql` bertanya `SELECT @@socket` saat koneksi ke localhost dan server ini mengembalikan NULL,
  sehingga crate panic. Tambahkan `?prefer_socket=false` pada URL (sudah ada di contoh).

## Tips umum

- Selalu pakai **prepared statement** (`$1` untuk PostgreSQL, `?` untuk MySQL); parameter diikat di
  level AST sehingga aman dari SQL injection.
- Simpan uang di `DECIMAL(18,2)` dan bawa sebagai string/decimal di aplikasi.
- Satu database per server: nama database pada connection string boleh apa saja.
- Belum ada TLS; gunakan jaringan privat/VPN/SSH tunnel.
