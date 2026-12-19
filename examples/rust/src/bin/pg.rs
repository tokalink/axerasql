// Rust + tokio-postgres ke AxeraSQL (port 7432).
// Jalankan: AXERA_USER=axera AXERA_PASSWORD=pw cargo run --release --bin pg
use std::env;
use tokio_postgres::NoTls;

fn var(k: &str, d: &str) -> String {
    env::var(k).unwrap_or_else(|_| d.to_string())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let cfg = format!(
        "host={} port={} user={} password={} dbname=app",
        var("AXERA_HOST", "127.0.0.1"),
        var("AXERA_PG_PORT", "7432"),
        var("AXERA_USER", "axera"),
        var("AXERA_PASSWORD", ""),
    );
    let (mut client, conn) = tokio_postgres::connect(&cfg, NoTls).await?;
    tokio::spawn(async move {
        if let Err(e) = conn.await {
            eprintln!("koneksi putus: {e}");
        }
    });

    client.batch_execute("DROP TABLE IF EXISTS contoh_rust_pg").await?;
    client
        .batch_execute("CREATE TABLE contoh_rust_pg (id SERIAL PRIMARY KEY, nama TEXT NOT NULL, saldo DECIMAL(18,2) NOT NULL)")
        .await?;

    // Parameter DECIMAL dikirim sebagai teks lalu di-cast agar presisi tetap tepat.
    for (nama, saldo) in [("Kas", "1000000.50"), ("Bank", "5000000.00")] {
        let row = client
            .query_one(
                "INSERT INTO contoh_rust_pg (nama, saldo) VALUES ($1, $2::text::decimal) RETURNING id",
                &[&nama, &saldo],
            )
            .await?;
        println!("insert id = {}", row.get::<_, i64>(0));
    }

    let tx = client.transaction().await?;
    tx.execute("UPDATE contoh_rust_pg SET saldo = saldo - $1::text::decimal WHERE nama = $2", &[&"250000.25", &"Bank"]).await?;
    tx.execute("UPDATE contoh_rust_pg SET saldo = saldo + $1::text::decimal WHERE nama = $2", &[&"250000.25", &"Kas"]).await?;
    tx.commit().await?;

    for r in client.query("SELECT id, nama, saldo::text FROM contoh_rust_pg ORDER BY id", &[]).await? {
        println!("{} {} {}", r.get::<_, i64>(0), r.get::<_, String>(1), r.get::<_, String>(2));
    }
    let total: String = client.query_one("SELECT SUM(saldo)::text FROM contoh_rust_pg", &[]).await?.get(0);
    assert_eq!(total, "6000000.50", "total salah");
    client.batch_execute("DROP TABLE contoh_rust_pg").await?;
    println!("CONTOH RUST TOKIO-POSTGRES OK");
    Ok(())
}
