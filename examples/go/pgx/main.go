// Go + pgx (protokol PostgreSQL, port 5433).
// Jalankan: AXERA_USER=admin AXERA_PASSWORD=pw go run .
package main

import (
	"context"
	"fmt"
	"log"
	"net/url"
	"os"

	"github.com/jackc/pgx/v5"
	"github.com/jackc/pgx/v5/pgxpool"
)

func env(k, d string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return d
}

func main() {
	ctx := context.Background()
	dsn := fmt.Sprintf("postgres://%s:%s@%s:%s/app?sslmode=disable",
		url.QueryEscape(env("AXERA_USER", "admin")), url.QueryEscape(env("AXERA_PASSWORD", "")),
		env("AXERA_HOST", "127.0.0.1"), env("AXERA_PG_PORT", "5433"))
	pool, err := pgxpool.New(ctx, dsn)
	if err != nil {
		log.Fatal(err)
	}
	defer pool.Close()

	must := func(_ any, err error) {
		if err != nil {
			log.Fatal(err)
		}
	}
	must(pool.Exec(ctx, "DROP TABLE IF EXISTS contoh_go_pg"))
	must(pool.Exec(ctx, "CREATE TABLE contoh_go_pg (id SERIAL PRIMARY KEY, nama TEXT NOT NULL, saldo DECIMAL(18,2) NOT NULL)"))

	for _, r := range [][2]string{{"Kas", "1000000.50"}, {"Bank", "5000000.00"}} {
		var id int64
		if err := pool.QueryRow(ctx, "INSERT INTO contoh_go_pg (nama, saldo) VALUES ($1, $2) RETURNING id", r[0], r[1]).Scan(&id); err != nil {
			log.Fatal(err)
		}
		fmt.Println("insert id =", id)
	}

	// Transaksi: transfer saldo
	tx, err := pool.Begin(ctx)
	if err != nil {
		log.Fatal(err)
	}
	defer tx.Rollback(ctx) // tidak berefek setelah Commit
	must(tx.Exec(ctx, "UPDATE contoh_go_pg SET saldo = saldo - $1 WHERE nama = $2", "250000.25", "Bank"))
	must(tx.Exec(ctx, "UPDATE contoh_go_pg SET saldo = saldo + $1 WHERE nama = $2", "250000.25", "Kas"))
	if err := tx.Commit(ctx); err != nil {
		log.Fatal(err)
	}

	rows, err := pool.Query(ctx, "SELECT id, nama, saldo::text FROM contoh_go_pg ORDER BY id")
	if err != nil {
		log.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var id int64
		var nama, saldo string
		if err := rows.Scan(&id, &nama, &saldo); err != nil {
			log.Fatal(err)
		}
		fmt.Println(id, nama, saldo)
	}
	rows.Close()

	var total string
	if err := pool.QueryRow(ctx, "SELECT SUM(saldo)::text FROM contoh_go_pg").Scan(&total); err != nil {
		log.Fatal(err)
	}
	if total != "6000000.50" {
		log.Fatalf("total salah: %s", total)
	}
	must(pool.Exec(ctx, "DROP TABLE contoh_go_pg"))
	fmt.Println("CONTOH GO PGX OK")
	_ = pgx.ErrNoRows
}
