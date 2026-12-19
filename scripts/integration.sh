#!/usr/bin/env bash
# Uji integrasi: build server, jalankan, uji lewat psql + PHP + Node.js,
# lalu restart server untuk memastikan data tetap ada (WAL).
set -euo pipefail
cd "$(dirname "$0")/.."
PORT=${PORT:-55433}
MYPORT=${MYPORT:-53306}
DATA=$(mktemp -d)
BIN=target/release/axerasql
cargo build --release

export AXERA_USER=app AXERA_PASSWORD=rahasia-uji-123 PGPASSWORD=rahasia-uji-123
start() { "$BIN" --data "$DATA" --port "$PORT" --mysql-port "$MYPORT" --user app --password "$AXERA_PASSWORD" > "$DATA/server.log" 2>&1 & PID=$!; for _ in $(seq 50); do (echo > /dev/tcp/127.0.0.1/$PORT) 2>/dev/null && return; sleep 0.1; done; cat "$DATA/server.log"; exit 1; }
stop() { kill "$PID" 2>/dev/null || true; wait "$PID" 2>/dev/null || true; }
trap 'stop; rm -rf "$DATA"' EXIT
PSQL="psql -h 127.0.0.1 -p $PORT -U app -d app -v ON_ERROR_STOP=1 -Atq"

start
echo "== psql"
$PSQL <<'SQL'
CREATE TABLE akun (id SERIAL PRIMARY KEY, nama TEXT NOT NULL, saldo BIGINT NOT NULL);
INSERT INTO akun (nama, saldo) VALUES ('kas', 1000), ('bank', 5000), ('piutang', 0);
BEGIN;
UPDATE akun SET saldo = saldo - 250 WHERE nama = 'bank';
UPDATE akun SET saldo = saldo + 250 WHERE nama = 'kas';
COMMIT;
BEGIN;
DELETE FROM akun;
ROLLBACK;
SQL
test "$($PSQL -c "SELECT sum(saldo) || '/' || count(*) FROM akun")" = "6000/3"
test "$($PSQL -c "SELECT saldo FROM akun WHERE nama = 'kas'")" = "1250"

echo "== keamanan: password salah ditolak, hak akses user biasa"
if PGPASSWORD=salah $PSQL -c "SELECT 1" 2>/dev/null; then echo "password salah DITERIMA"; exit 1; fi
$PSQL <<'SQL'
CREATE USER kasir WITH PASSWORD 'kasir-rahasia-1';
GRANT SELECT ON akun TO kasir;
SQL
KASIR="psql -h 127.0.0.1 -p $PORT -U kasir -d app -Atq"
test "$(PGPASSWORD=kasir-rahasia-1 $KASIR -c "SELECT count(*) FROM akun")" = "3"
if PGPASSWORD=kasir-rahasia-1 $KASIR -v ON_ERROR_STOP=1 -c "DELETE FROM akun" 2>/dev/null; then echo "DELETE tanpa hak DITERIMA"; exit 1; fi
if PGPASSWORD=kasir-rahasia-1 $KASIR -v ON_ERROR_STOP=1 -c "DROP TABLE akun" 2>/dev/null; then echo "DROP tanpa hak DITERIMA"; exit 1; fi
grep -aq "kasir-rahasia-1" "$DATA/axerasql.wal" && { echo "password tersimpan polos di WAL"; exit 1; }

echo "== PHP (PDO pgsql)"
sed "s/port=7432/port=$PORT/" clients/php/test.php > "$DATA/test.php"
php "$DATA/test.php" | tee "$DATA/php.out"
grep -q "PHP OK" "$DATA/php.out"

echo "== Node.js (pg)"
(cd clients/node && npm install --silent >/dev/null && sed "s/port: 7432/port: $PORT/" test.js > test_ci.js && node test_ci.js && rm test_ci.js)

echo "== MySQL/MariaDB: klien mysql, PHP mysqli/PDO, Node mysql2"
MYSQL="mysql --skip-ssl -h 127.0.0.1 -P $MYPORT -u app -p$AXERA_PASSWORD app -N -B"
test "$($MYSQL -e "SELECT sum(saldo) FROM akun")" = "6000"
test "$($MYSQL -e "SELECT @@version_comment")" = "AxeraSQL"
if mysql --skip-ssl -h 127.0.0.1 -P $MYPORT -u app -psalah -e "SELECT 1" 2>/dev/null; then echo "password salah DITERIMA (mysql)"; exit 1; fi
if mysql --skip-ssl -h 127.0.0.1 -P $MYPORT -u kasir -pkasir-rahasia-1 app -e "DELETE FROM akun" 2>/dev/null; then echo "DELETE tanpa hak DITERIMA (mysql)"; exit 1; fi
test "$(mysql --skip-ssl -h 127.0.0.1 -P $MYPORT -u kasir -pkasir-rahasia-1 app -N -B -e "SELECT count(*) FROM akun")" = "3"
AXERA_MYSQL_PORT=$MYPORT php clients/php/test_mysql.php | tee "$DATA/phpmy.out"
grep -q "SEMUA UJI PHP MYSQL LULUS" "$DATA/phpmy.out"
(cd clients/node && AXERA_MYSQL_PORT=$MYPORT node test_mysql.js)

echo "== restart: data harus tetap ada"
stop
start
test "$($PSQL -c "SELECT sum(saldo) || '/' || count(*) FROM akun")" = "6000/3"
test "$($PSQL -c "SELECT count(*) FROM php_akun")" = "3"
$PSQL -c "CHECKPOINT"
stop
start
test "$($PSQL -c "SELECT nama FROM akun WHERE id = 2")" = "bank"
test "$(PGPASSWORD=kasir-rahasia-1 $KASIR -c "SELECT count(*) FROM akun")" = "3"
echo "SEMUA UJI INTEGRASI LULUS"
