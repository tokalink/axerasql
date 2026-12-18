use axerasql::{pgwire, Database};
use std::path::PathBuf;
use std::time::Instant;

const HELP: &str = "AxeraSQL - database SQL dari nol (kompatibel protokol PostgreSQL & MySQL/MariaDB)

Pemakaian:
  axerasql [opsi]            jalankan server
  axerasql bench [jumlah]    benchmark engine di dalam proses

Opsi server:
  --host <alamat>      default 127.0.0.1
  --port <port>        port protokol PostgreSQL (default 5433)
  --mysql-port <port>  port protokol MySQL/MariaDB (default 3306)
  --no-mysql           matikan protokol MySQL/MariaDB
  --data <folder>      folder data (default ./data)
  --memory             tanpa file (data hilang saat server mati)
  --fsync              fsync setiap commit (paling aman, lebih lambat)

Keamanan:
  --user <nama>        nama user admin (default postgres)
  --password <pw>      password user admin; disimpan sebagai hash SCRAM-SHA-256
                       (wajib bila --host bukan localhost)
  --auth <mode>        scram (default) | password (cleartext, untuk klien lama)
  --max-connections N  batas koneksi bersamaan (default 500)
  --max-message MB     ukuran maksimum satu pesan/query (default 64)
  --log-queries        tampilkan setiap query (password disamarkan)

User lain dibuat lewat SQL:
  CREATE USER kasir WITH PASSWORD 'rahasia';
  GRANT SELECT, INSERT ON transaksi TO kasir;
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().map(|s| s.as_str()) == Some("bench") {
        let n = args
            .get(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(1_000_000);
        bench(n);
        return;
    }
    let mut host = "127.0.0.1".to_string();
    let mut port = "5433".to_string();
    let mut mysql_port: Option<String> = Some("3306".to_string());
    let mut data = PathBuf::from("./data");
    let mut memory = false;
    let mut fsync = false;
    let mut password: Option<String> = None;
    let mut user = "postgres".to_string();
    let mut auth = pgwire::AuthMode::Scram;
    let mut limits = pgwire::Limits::default();
    let mut log_queries = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--host" => host = it.next().unwrap_or(host),
            "--port" => port = it.next().unwrap_or(port),
            "--mysql-port" => mysql_port = it.next(),
            "--no-mysql" => mysql_port = None,
            "--data" => data = it.next().map(PathBuf::from).unwrap_or(data),
            "--memory" => memory = true,
            "--fsync" => fsync = true,
            "--password" => password = it.next(),
            "--user" => user = it.next().unwrap_or(user),
            "--auth" => {
                auth = match it.next().as_deref() {
                    Some("scram") | Some("scram-sha-256") => pgwire::AuthMode::Scram,
                    Some("password") | Some("cleartext") => pgwire::AuthMode::Password,
                    other => {
                        eprintln!("--auth tidak dikenal: {:?} (pakai scram atau password)", other);
                        std::process::exit(2);
                    }
                }
            }
            "--max-connections" => {
                limits.max_connections = it.next().and_then(|v| v.parse().ok()).unwrap_or(limits.max_connections)
            }
            "--max-message" => {
                limits.max_message = it
                    .next()
                    .and_then(|v| v.parse::<usize>().ok())
                    .map(|mb| mb.clamp(1, 1024) << 20)
                    .unwrap_or(limits.max_message)
            }
            "--log-queries" => log_queries = true,
            "-h" | "--help" => {
                print!("{}", HELP);
                return;
            }
            other => {
                eprintln!("opsi tidak dikenal: {}\n\n{}", other, HELP);
                std::process::exit(2);
            }
        }
    }
    let t = Instant::now();
    let db = if memory {
        Database::in_memory()
    } else {
        match Database::open(&data, fsync) {
            Ok(db) => db,
            Err(e) => {
                eprintln!("gagal membuka database: {}", e);
                std::process::exit(1);
            }
        }
    };
    if !memory {
        eprintln!(
            "data dimuat dari {} dalam {:?}",
            data.display(),
            t.elapsed()
        );
    }
    let mut db = db;
    if let Some(pw) = &password {
        if pw.len() < 8 {
            eprintln!("peringatan: password kurang dari 8 karakter; gunakan password yang lebih kuat");
        }
        if let Err(e) = db.ensure_admin(&user, pw) {
            eprintln!("gagal menyiapkan user admin: {}", e);
            std::process::exit(1);
        }
    }
    let loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1");
    if !db.has_users() {
        if !loopback {
            eprintln!(
                "DITOLAK: --host {} membuka server ke jaringan tanpa password.\n\
                 Jalankan dengan --password <pw> (dan opsional --user <nama>).",
                host
            );
            std::process::exit(2);
        }
        eprintln!("mode tanpa password (hanya localhost). Pakai --password untuk mengaktifkan login.");
    } else {
        let users = db.user_names();
        eprintln!(
            "login wajib ({:?}); user terdaftar: {}",
            auth,
            users.iter().map(|(n, su)| if *su { format!("{} (superuser)", n) } else { n.clone() }).collect::<Vec<_>>().join(", ")
        );
    }
    let shared = pgwire::Shared::new(db);
    *shared.auth_mode.lock().unwrap() = auth;
    *shared.limits.lock().unwrap() = limits;
    shared
        .log_queries
        .store(log_queries, std::sync::atomic::Ordering::Relaxed);
    if let Some(mp) = mysql_port {
        let addr = format!("{}:{}", host, mp);
        let sh = shared.clone();
        std::thread::spawn(move || {
            if let Err(e) = axerasql::mysqlwire::serve(&addr, sh) {
                eprintln!("protokol MySQL tidak aktif ({}): {}. Pakai --mysql-port lain atau --no-mysql.", addr, e);
            }
        });
    }
    if let Err(e) = pgwire::serve(&format!("{}:{}", host, port), shared) {
        eprintln!("server berhenti: {}", e);
        std::process::exit(1);
    }
}

fn bench(n: usize) {
    let mut db = Database::in_memory();
    db.run_sql("CREATE TABLE trx (id BIGINT PRIMARY KEY, akun INT, kategori TEXT, nominal DOUBLE PRECISION)").unwrap();
    let t = Instant::now();
    let kategori = ["gaji", "belanja", "transfer", "tagihan", "investasi"];
    let mut i = 0;
    while i < n {
        let end = (i + 1000).min(n);
        let vals: Vec<String> = (i..end)
            .map(|k| {
                format!(
                    "({}, {}, '{}', {})",
                    k,
                    k % 10_000,
                    kategori[k % 5],
                    (k % 997) as f64 * 1.5
                )
            })
            .collect();
        db.run_sql(&format!("INSERT INTO trx VALUES {}", vals.join(",")))
            .unwrap();
        i = end;
    }
    println!("insert {} baris: {:?}", n, t.elapsed());
    let run = |db: &mut Database, label: &str, sql: &str| {
        let t = Instant::now();
        let r = db.run_sql(sql).unwrap();
        println!(
            "{:<45} {:>10.2?}  ({} baris)",
            label,
            t.elapsed(),
            r[0].rows.len()
        );
    };
    run(
        &mut db,
        "point lookup PK",
        "SELECT * FROM trx WHERE id = 777777",
    );
    run(&mut db, "count(*)", "SELECT count(*) FROM trx");
    run(
        &mut db,
        "sum/avg seluruh tabel",
        "SELECT sum(nominal), avg(nominal) FROM trx",
    );
    run(
        &mut db,
        "GROUP BY kategori",
        "SELECT kategori, count(*), sum(nominal) FROM trx GROUP BY kategori",
    );
    run(
        &mut db,
        "filter tanpa index",
        "SELECT count(*) FROM trx WHERE akun = 42",
    );
    db.run_sql("CREATE INDEX trx_akun ON trx (akun)").unwrap();
    run(
        &mut db,
        "filter dengan index",
        "SELECT count(*) FROM trx WHERE akun = 42",
    );
    run(
        &mut db,
        "ORDER BY nominal DESC LIMIT 10",
        "SELECT id, nominal FROM trx ORDER BY nominal DESC LIMIT 10",
    );
}
