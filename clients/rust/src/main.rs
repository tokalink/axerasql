// Uji koneksi Rust (tokio-postgres) ke AxeraSQL
use tokio_postgres::NoTls;

#[tokio::main]
async fn main() -> Result<(), tokio_postgres::Error> {
    let (mut client, conn) = tokio_postgres::connect(
        &format!(
            "host=127.0.0.1 port=7432 user={} password='{}' dbname=app",
            std::env::var("AXERA_USER").unwrap_or("app".into()),
            std::env::var("AXERA_PASSWORD").unwrap_or_default()
        ),
        NoTls,
    ).await?;
    tokio::spawn(conn);
    client.batch_execute("DROP TABLE IF EXISTS rs_jurnal; CREATE TABLE rs_jurnal (id BIGINT PRIMARY KEY, akun TEXT NOT NULL, debit DOUBLE PRECISION, kredit DOUBLE PRECISION)").await?;
    let ins = client.prepare("INSERT INTO rs_jurnal VALUES ($1, $2, $3, $4)").await?;
    let tx = client.transaction().await?;
    for i in 0..1000i64 {
        tx.execute(&ins, &[&i, &format!("akun-{}", i % 7), &(i as f64), &0.0f64]).await?;
    }
    tx.commit().await?;
    let rows = client.query("SELECT akun, sum(debit) AS d, count(*) AS n FROM rs_jurnal WHERE id >= $1 GROUP BY akun ORDER BY akun LIMIT 3", &[&10i64]).await?;
    for r in rows {
        let akun: &str = r.get(0);
        let d: f64 = r.get(1);
        let n: i64 = r.get(2);
        println!("{} debit={} n={}", akun, d, n);
    }
    let one = client.query_one("SELECT akun FROM rs_jurnal WHERE id = $1", &[&500i64]).await?;
    println!("id 500 -> {}", one.get::<_, &str>(0));
    println!("Rust OK");
    Ok(())
}
