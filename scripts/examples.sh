#!/usr/bin/env bash
# Uji integrasi contoh driver di examples/: PHP (PDO pgsql, PDO mysql, mysqli),
# Node.js (pg, mysql2), Go (pgx, go-sql-driver/mysql), Rust (tokio-postgres, mysql).
# Bagian yang toolchain-nya tidak terpasang dilewati; yang terpasang harus lulus.
set -euo pipefail
cd "$(dirname "$0")/.."
export AXERA_PG_PORT=${AXERA_PG_PORT:-55434} AXERA_MYSQL_PORT=${AXERA_MYSQL_PORT:-53307}
export AXERA_USER=contoh AXERA_PASSWORD=rahasia-contoh-123
DATA=$(mktemp -d)
BIN=target/release/axerasql
[ -x "$BIN" ] || cargo build --release

"$BIN" --data "$DATA" --port "$AXERA_PG_PORT" --mysql-port "$AXERA_MYSQL_PORT" --user "$AXERA_USER" --password "$AXERA_PASSWORD" >"$DATA/server.log" 2>&1 &
PID=$!
trap 'kill $PID 2>/dev/null || true; wait $PID 2>/dev/null || true; rm -rf "$DATA"' EXIT
for _ in $(seq 50); do (echo > /dev/tcp/127.0.0.1/$AXERA_PG_PORT) 2>/dev/null && break; sleep 0.1; done

ran=0
run() { # nama, perintah...
  local nama=$1; shift
  echo "== $nama"
  "$@"
  ran=$((ran + 1))
}
have() { command -v "$1" >/dev/null 2>&1; }

if have php; then
  for f in pdo_pgsql pdo_mysql mysqli; do run "PHP $f" php "examples/php/$f.php"; done
else echo "-- php tidak ada, dilewati"; fi

if have node && have npm; then
  (cd examples/node && npm install --silent >/dev/null)
  run "Node pg"     node examples/node/pg.js
  run "Node mysql2" node examples/node/mysql2.js
else echo "-- node tidak ada, dilewati"; fi

if have go; then
  run "Go pgx"   bash -c 'cd examples/go/pgx && go run .'
  run "Go mysql" bash -c 'cd examples/go/mysql && go run .'
else echo "-- go tidak ada, dilewati"; fi

if have cargo; then
  run "Rust tokio-postgres" bash -c 'cd examples/rust && cargo run -q --release --bin pg'
  run "Rust mysql"          bash -c 'cd examples/rust && cargo run -q --release --bin mysql'
else echo "-- cargo tidak ada, dilewati"; fi

echo "SEMUA CONTOH LULUS ($ran contoh dijalankan)"
