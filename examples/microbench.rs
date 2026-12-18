//! Micro-benchmark engine di dalam proses (tanpa jaringan), untuk memantau performa.
//! Jalankan: cargo run --release --example microbench [jumlah_baris]
use axerasql::Database;
use std::time::Instant;

fn main() {
    let n: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(1_000_000);
    let mut db = Database::in_memory();
    db.run_sql("CREATE TABLE trx (id BIGINT PRIMARY KEY, akun BIGINT, kategori TEXT, nominal DOUBLE PRECISION, jumlah DECIMAL(18,2))").unwrap();
    let kat = ["gaji", "belanja", "transfer", "tagihan", "investasi"];
    let t = Instant::now();
    for s in (0..n).step_by(1000) {
        let v: Vec<String> = (s..(s + 1000).min(n))
            .map(|k| format!("({},{},'{}',{},{}.{:02})", k, k % 10000, kat[k % 5], (k % 997) as f64 * 1.5, k % 5000, k % 100))
            .collect();
        db.run_sql(&format!("INSERT INTO trx VALUES {}", v.join(","))).unwrap();
    }
    println!("{:>10.1?}  load {} baris", t.elapsed(), n);
    let t = Instant::now();
    db.run_sql("CREATE INDEX trx_akun ON trx (akun)").unwrap();
    println!("{:>10.1?}  CREATE INDEX", t.elapsed());
    db.run_sql("CREATE TABLE ref_akun (id BIGINT PRIMARY KEY, aktif BOOLEAN)").unwrap();
    let v: Vec<String> = (0..10000).map(|k| format!("({},{})", k, k % 2 == 0)).collect();
    db.run_sql(&format!("INSERT INTO ref_akun VALUES {}", v.join(","))).unwrap();
    let qs = [
        "SELECT id, akun, kategori, nominal FROM trx WHERE id = 777777",
        "SELECT count(*) FROM trx",
        "SELECT sum(nominal), avg(nominal) FROM trx",
        "SELECT sum(jumlah), avg(jumlah) FROM trx",
        "SELECT kategori, count(*), sum(nominal), min(nominal), max(nominal) FROM trx GROUP BY kategori",
        "SELECT akun, sum(jumlah) FROM trx GROUP BY akun ORDER BY akun LIMIT 5",
        "SELECT akun, sum(jumlah) FROM trx GROUP BY akun LIMIT 5",
        "SELECT akun, count(*) FROM trx GROUP BY akun LIMIT 5",
        "SELECT count(*) FROM trx WHERE nominal > 1400",
        "SELECT count(*) FROM trx WHERE kategori = 'gaji' AND nominal > 700",
        "SELECT count(*), sum(nominal) FROM trx WHERE akun = 42",
        "SELECT kategori, sum(nominal) FROM trx WHERE akun < 1000 GROUP BY kategori",
        "SELECT id, nominal FROM trx ORDER BY nominal DESC, id LIMIT 10",
        "SELECT id, SUM(jumlah) OVER (PARTITION BY akun ORDER BY id) FROM trx WHERE akun < 20",
        "SELECT count(*) FROM trx t WHERE EXISTS (SELECT 1 FROM ref_akun r WHERE r.id = t.akun AND r.aktif)",
        "SELECT r.id, (SELECT sum(jumlah) FROM trx WHERE akun = r.id) FROM ref_akun r WHERE r.id < 100",
    ];
    for q in qs {
        let mut ds = vec![];
        for _ in 0..5 {
            let t = Instant::now();
            db.run_sql(q).unwrap();
            ds.push(t.elapsed());
        }
        ds.sort();
        println!("{:>10.1?}  {}", ds[2], q);
    }
}
