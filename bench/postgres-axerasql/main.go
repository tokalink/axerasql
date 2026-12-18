// Benchmark yang sama persis dijalankan ke AxeraSQL dan PostgreSQL
// memakai driver Go pgx (sekaligus uji kompatibilitas driver).
package main

import (
	"context"
	"flag"
	"fmt"
	"math/rand"
	"os"
	"sort"
	"strings"
	"sync"
	"sync/atomic"
	"time"

	"github.com/jackc/pgx/v5/pgxpool"
)

var ctx = context.Background()

func must(err error) {
	if err != nil {
		fmt.Fprintln(os.Stderr, "ERROR:", err)
		os.Exit(1)
	}
}

func median(d []time.Duration) time.Duration {
	sort.Slice(d, func(i, j int) bool { return d[i] < d[j] })
	return d[len(d)/2]
}

func main() {
	url := flag.String("url", "", "connection string")
	name := flag.String("name", "db", "label")
	rows := flag.Int("rows", 1000000, "jumlah baris")
	dur := flag.Duration("dur", 5*time.Second, "durasi uji throughput")
	flag.Parse()

	cfg, err := pgxpool.ParseConfig(*url)
	must(err)
	cfg.MaxConns = 32
	pool, err := pgxpool.NewWithConfig(ctx, cfg)
	must(err)
	defer pool.Close()

	ex := func(sql string, args ...any) {
		_, err := pool.Exec(ctx, sql, args...)
		must(err)
	}
	ex("DROP TABLE IF EXISTS trx")
	ex("DROP TABLE IF EXISTS saldo")
	ex("DROP TABLE IF EXISTS log_insert")
	ex("CREATE TABLE trx (id BIGINT PRIMARY KEY, akun BIGINT, kategori TEXT, nominal DOUBLE PRECISION)")
	ex("CREATE TABLE saldo (id BIGINT PRIMARY KEY, nilai BIGINT NOT NULL)")
	ex("CREATE TABLE log_insert (id BIGINT PRIMARY KEY, isi TEXT)")

	// ---------------- load ----------------
	kat := []string{"gaji", "belanja", "transfer", "tagihan", "investasi"}
	t0 := time.Now()
	var wg sync.WaitGroup
	batches := make(chan int, 64)
	for w := 0; w < 4; w++ {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for start := range batches {
				var sb strings.Builder
				sb.WriteString("INSERT INTO trx VALUES ")
				end := start + 1000
				if end > *rows {
					end = *rows
				}
				for k := start; k < end; k++ {
					if k > start {
						sb.WriteByte(',')
					}
					fmt.Fprintf(&sb, "(%d,%d,'%s',%g)", k, k%10000, kat[k%5], float64(k%997)*1.5)
				}
				ex(sb.String())
			}
		}()
	}
	for s := 0; s < *rows; s += 1000 {
		batches <- s
	}
	close(batches)
	wg.Wait()
	load := time.Since(t0)
	t0 = time.Now()
	ex("CREATE INDEX trx_akun ON trx (akun)")
	idx := time.Since(t0)
	var sb strings.Builder
	sb.WriteString("INSERT INTO saldo VALUES ")
	for i := 0; i < 1000; i++ {
		if i > 0 {
			sb.WriteByte(',')
		}
		fmt.Fprintf(&sb, "(%d, 1000000)", i)
	}
	ex(sb.String())
	if strings.Contains(*name, "Postgre") {
		ex("VACUUM ANALYZE trx")
		ex("VACUUM ANALYZE saldo")
	}
	fmt.Printf("RESULT|%s|Load %d baris (batch 1000, 4 koneksi)|%v\n", *name, *rows, load.Round(time.Millisecond))
	fmt.Printf("RESULT|%s|CREATE INDEX pada %d baris|%v\n", *name, *rows, idx.Round(time.Millisecond))

	// ---------------- latensi query ----------------
	queries := []struct {
		label string
		sql   string
		args  []any
	}{
		{"Point lookup PK (WHERE id = $1)", "SELECT id, akun, kategori, nominal FROM trx WHERE id = $1", []any{int64(777777 % *rows)}},
		{"COUNT(*) seluruh tabel", "SELECT count(*) FROM trx", nil},
		{"SUM + AVG seluruh tabel", "SELECT sum(nominal), avg(nominal) FROM trx", nil},
		{"GROUP BY kategori (count, sum, min, max)", "SELECT kategori, count(*), sum(nominal), min(nominal), max(nominal) FROM trx GROUP BY kategori", nil},
		{"Filter ber-index (akun = $1)", "SELECT count(*), sum(nominal) FROM trx WHERE akun = $1", []any{int64(42)}},
		{"Filter tanpa index (nominal > 1400)", "SELECT count(*) FROM trx WHERE nominal > 1400", nil},
		{"Range + GROUP BY (akun < 1000)", "SELECT kategori, sum(nominal) FROM trx WHERE akun < 1000 GROUP BY kategori", nil},
		{"ORDER BY nominal DESC LIMIT 10", "SELECT id, nominal FROM trx ORDER BY nominal DESC, id LIMIT 10", nil},
	}
	for _, q := range queries {
		var ds []time.Duration
		var first string
		for i := 0; i < 15; i++ {
			t := time.Now()
			rs, err := pool.Query(ctx, q.sql, q.args...)
			must(err)
			n := 0
			for rs.Next() {
				vals, err := rs.Values()
				must(err)
				if i == 0 && n == 0 {
					first = fmt.Sprint(vals)
				}
				n++
			}
			must(rs.Err())
			ds = append(ds, time.Since(t))
		}
		fmt.Printf("RESULT|%s|%s|%v|%s\n", *name, q.label, median(ds).Round(time.Microsecond), first)
	}

	// ---------------- throughput ----------------
	throughput := func(label string, workers int, fn func(r *rand.Rand, seq int64) error) {
		var count int64
		var seq int64
		deadline := time.Now().Add(*dur)
		var wg sync.WaitGroup
		for w := 0; w < workers; w++ {
			wg.Add(1)
			go func(w int) {
				defer wg.Done()
				r := rand.New(rand.NewSource(int64(w)))
				for time.Now().Before(deadline) {
					must(fn(r, atomic.AddInt64(&seq, 1)))
					atomic.AddInt64(&count, 1)
				}
			}(w)
		}
		wg.Wait()
		fmt.Printf("RESULT|%s|%s|%.0f/detik\n", *name, label, float64(count)/dur.Seconds())
	}
	throughput("Point SELECT, 16 klien paralel", 16, func(r *rand.Rand, _ int64) error {
		var akun int64
		return pool.QueryRow(ctx, "SELECT akun FROM trx WHERE id = $1", r.Int63n(int64(*rows))).Scan(&akun)
	})
	throughput("INSERT 1 baris autocommit, 16 klien", 16, func(r *rand.Rand, seq int64) error {
		_, err := pool.Exec(ctx, "INSERT INTO log_insert (id, isi) VALUES ($1, $2)", seq, "catatan transaksi")
		return err
	})
	throughput("Transfer saldo (BEGIN, 2x UPDATE, COMMIT), 16 klien", 16, func(r *rand.Rand, _ int64) error {
		a, b := r.Int63n(1000), r.Int63n(1000)
		if a == b {
			b = (a + 1) % 1000
		}
		if a > b { // urutan kunci konsisten agar PostgreSQL tidak deadlock
			a, b = b, a
		}
		tx, err := pool.Begin(ctx)
		if err != nil {
			return err
		}
		if _, err = tx.Exec(ctx, "UPDATE saldo SET nilai = nilai - $1 WHERE id = $2", int64(10), a); err != nil {
			tx.Rollback(ctx)
			return err
		}
		if _, err = tx.Exec(ctx, "UPDATE saldo SET nilai = nilai + $1 WHERE id = $2", int64(10), b); err != nil {
			tx.Rollback(ctx)
			return err
		}
		return tx.Commit(ctx)
	})
	var total int64
	must(pool.QueryRow(ctx, "SELECT sum(nilai) FROM saldo").Scan(&total))
	ok := "OK"
	if total != 1000*1000000 {
		ok = "SALAH!"
	}
	fmt.Printf("RESULT|%s|Cek konsistensi total saldo setelah transfer|%d (%s)\n", *name, total, ok)
}
