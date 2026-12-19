// Rust + crate `mysql` ke AxeraSQL (port 7306).
// Jalankan: AXERA_USER=axera AXERA_PASSWORD=pw cargo run --release --bin mysql
use mysql::prelude::*;
use mysql::*;
use std::env;

fn var(k: &str, d: &str) -> String {
    env::var(k).unwrap_or_else(|_| d.to_string())
}

fn main() -> std::result::Result<(), Box<dyn std::error::Error>> {
    let url = format!(
        "mysql://{}:{}@{}:{}/app?prefer_socket=false",
        var("AXERA_USER", "axera"),
        var("AXERA_PASSWORD", ""),
        var("AXERA_HOST", "127.0.0.1"),
        var("AXERA_MYSQL_PORT", "7306"),
    );
    // prefer_socket=false: crate ini kalau tidak dimatikan menanyakan @@socket ke server.
    let pool = Pool::new(Opts::from_url(&url)?)?;
    let mut conn = pool.get_conn()?;

    conn.query_drop("DROP TABLE IF EXISTS contoh_rust_my")?;
    conn.query_drop("CREATE TABLE contoh_rust_my (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL)")?;

    for (nama, saldo) in [("Kas", "1000000.50"), ("Bank O'Neil", "5000000.00")] {
        conn.exec_drop("INSERT INTO contoh_rust_my (nama, saldo) VALUES (?, ?)", (nama, saldo))?;
        println!("insert id = {}", conn.last_insert_id());
    }

    let mut tx = conn.start_transaction(TxOpts::default())?;
    tx.exec_drop("UPDATE contoh_rust_my SET saldo = saldo - ? WHERE id = ?", ("250000.25", 2))?;
    tx.exec_drop("UPDATE contoh_rust_my SET saldo = saldo + ? WHERE id = ?", ("250000.25", 1))?;
    tx.commit()?;

    let rows: Vec<(i64, String, String)> =
        conn.exec("SELECT id, nama, saldo FROM contoh_rust_my WHERE id >= ? ORDER BY id", (1,))?;
    for (id, nama, saldo) in &rows {
        println!("{id} {nama} {saldo}");
    }
    let total: Option<String> = conn.query_first("SELECT SUM(saldo) FROM contoh_rust_my")?;
    assert_eq!(total.as_deref(), Some("6000000.50"), "total salah");
    conn.query_drop("DROP TABLE contoh_rust_my")?;
    println!("CONTOH RUST MYSQL OK");
    Ok(())
}
