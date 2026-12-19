// Go + go-sql-driver/mysql (protokol MySQL, port 7306).
// Jalankan: AXERA_USER=axera AXERA_PASSWORD=pw go run .
package main

import (
	"database/sql"
	"fmt"
	"log"
	"os"

	_ "github.com/go-sql-driver/mysql"
)

func env(k, d string) string {
	if v := os.Getenv(k); v != "" {
		return v
	}
	return d
}

func main() {
	dsn := fmt.Sprintf("%s:%s@tcp(%s:%s)/app?parseTime=true",
		env("AXERA_USER", "axera"), env("AXERA_PASSWORD", ""),
		env("AXERA_HOST", "127.0.0.1"), env("AXERA_MYSQL_PORT", "7306"))
	db, err := sql.Open("mysql", dsn)
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()
	db.SetMaxOpenConns(4)

	must := func(_ sql.Result, err error) {
		if err != nil {
			log.Fatal(err)
		}
	}
	must(db.Exec("DROP TABLE IF EXISTS contoh_go_my"))
	must(db.Exec("CREATE TABLE contoh_go_my (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL)"))

	for _, r := range [][2]string{{"Kas", "1000000.50"}, {"Bank O'Neil", "5000000.00"}} {
		res, err := db.Exec("INSERT INTO contoh_go_my (nama, saldo) VALUES (?, ?)", r[0], r[1])
		if err != nil {
			log.Fatal(err)
		}
		id, _ := res.LastInsertId()
		fmt.Println("insert id =", id)
	}

	tx, err := db.Begin()
	if err != nil {
		log.Fatal(err)
	}
	defer tx.Rollback()
	must(tx.Exec("UPDATE contoh_go_my SET saldo = saldo - ? WHERE id = ?", "250000.25", 2))
	must(tx.Exec("UPDATE contoh_go_my SET saldo = saldo + ? WHERE id = ?", "250000.25", 1))
	if err := tx.Commit(); err != nil {
		log.Fatal(err)
	}

	rows, err := db.Query("SELECT id, nama, saldo FROM contoh_go_my WHERE id >= ? ORDER BY id", 1)
	if err != nil {
		log.Fatal(err)
	}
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
	if err := db.QueryRow("SELECT SUM(saldo) FROM contoh_go_my").Scan(&total); err != nil {
		log.Fatal(err)
	}
	if total != "6000000.50" {
		log.Fatalf("total salah: %s", total)
	}
	must(db.Exec("DROP TABLE contoh_go_my"))
	fmt.Println("CONTOH GO MYSQL OK")
}
