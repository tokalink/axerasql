use axerasql::{pgwire, Database};
use std::path::PathBuf;
use std::time::Instant;

const HELP: &str = "AxeraSQL - database SQL dari nol (kompatibel protokol PostgreSQL)

Pemakaian:
  axerasql [opsi]            jalankan server
  axerasql bench [jumlah]    benchmark engine di dalam proses

Opsi server:
  --host <alamat>      default 127.0.0.1
  --port <port>        default 5433
  --data <folder>      folder data (default ./data)
  --memory             tanpa file (data hilang saat server mati)
  --fsync              fsync setiap commit (paling aman, lebih lambat)
  --password <pw>      wajibkan password (cleartext)
  --log-queries        tampilkan setiap query yang diterima (untuk debug)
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
    let mut data = PathBuf::from("./data");
    let mut memory = false;
    let mut fsync = false;
    let mut password = None;
    let mut log_queries = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--host" => host = it.next().unwrap_or(host),
            "--port" => port = it.next().unwrap_or(port),
            "--data" => data = it.next().map(PathBuf::from).unwrap_or(data),
            "--memory" => memory = true,
            "--fsync" => fsync = true,
            "--password" => password = it.next(),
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
    let shared = pgwire::Shared::new(db, password);
    shared
        .log_queries
        .store(log_queries, std::sync::atomic::Ordering::Relaxed);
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
