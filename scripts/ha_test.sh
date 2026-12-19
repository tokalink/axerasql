#!/usr/bin/env bash
# Uji end-to-end HA: replikasi, read-only standby, catch-up, replikasi sinkron,
# failover manual (axera_promote), fencing node lama, dan failover otomatis.
set -euo pipefail
cd "$(dirname "$0")/.."
BIN=${BIN:-target/release/axerasql}
D=${D:-/tmp/axera-ha}
export PGPASSWORD=rahasia-uji-123 AXERA_REPL_KEY=kunci-replikasi-uji-1234567890
rm -rf "$D"; mkdir -p "$D"
declare -A PIDS
start() { # nama pgport replport args...
  local n=$1 pg=$2 rp=$3; shift 3
  "$BIN" --data "$D/$n" --port "$pg" --no-mysql --password "$PGPASSWORD" --repl-port "$rp" "$@" >>"$D/$n.log" 2>&1 &
  PIDS[$n]=$!
  for _ in $(seq 100); do (echo > /dev/tcp/127.0.0.1/$pg) 2>/dev/null && return; sleep 0.05; done
  cat "$D/$n.log"; exit 1
}
q() { psql -h 127.0.0.1 -p "$1" -U axera -At -v ON_ERROR_STOP=1 -c "$2"; }
qerr() { psql -h 127.0.0.1 -p "$1" -U axera -At -c "$2" 2>&1 || true; }
until_eq() { # port sql expected
  for _ in $(seq 100); do [ "$(q "$1" "$2" 2>/dev/null)" = "$3" ] && return 0; sleep 0.1; done
  echo "GAGAL: $2 di port $1 = '$(q "$1" "$2" 2>&1)', harap '$3'"; for f in "$D"/*.log; do echo "--- $f"; tail -n 20 "$f"; done; exit 1
}
cleanup() { for p in "${PIDS[@]}"; do kill -9 "$p" 2>/dev/null || true; done; }
trap cleanup EXIT
A=56001; B=56002; RA=56101; RB=56102

echo "== primary A + data awal"
start a $A $RA --peers 127.0.0.1:$RB
q $A "CREATE TABLE rek (id INT PRIMARY KEY, saldo DECIMAL(18,2))"
q $A "INSERT INTO rek SELECT 1, 100" >/dev/null 2>&1 || q $A "INSERT INTO rek VALUES (1, 100)"
for i in $(seq 2 200); do echo "INSERT INTO rek VALUES ($i, 100);"; done | psql -h 127.0.0.1 -p $A -U axera -q

echo "== standby B: snapshot penuh + streaming"
start b $B $RB --replica-of 127.0.0.1:$RA
until_eq $B "SELECT count(*) FROM rek" 200
q $A "UPDATE rek SET saldo = saldo + 1 WHERE id <= 10"
until_eq $B "SELECT sum(saldo) FROM rek" "20010.00"
[ "$(q $B "SELECT axera_is_standby()")" = "t" ] || { echo "B bukan standby"; exit 1; }
[ "$(q $B "SHOW transaction_read_only")" = "on" ] || { echo "transaction_read_only B salah"; exit 1; }
qerr $B "INSERT INTO rek VALUES (999, 1)" | grep -q "STANDBY" || { echo "standby menerima tulisan!"; exit 1; }
[ "$(q $A "SELECT state FROM axera_replication")" = "streaming" ] || { echo "axera_replication kosong"; exit 1; }
[ "$(q $A "SELECT mode FROM axera_replication")" = "async" ] || { echo "axera_replication.mode salah"; exit 1; }
q $A "SELECT * FROM axera_replication" | grep -q streaming || { echo "SELECT * axera_replication gagal"; exit 1; }
# nama kompatibilitas untuk tool pemantau gaya PostgreSQL tetap jalan
[ "$(q $A "SELECT state FROM pg_stat_replication")" = "streaming" ] || { echo "pg_stat_replication kompat"; exit 1; }
[ "$(q $B "SELECT pg_is_in_recovery()")" = "t" ] || { echo "pg_is_in_recovery kompat"; exit 1; }
[ "$(q $A "SELECT current_user")" = "axera" ] || { echo "current_user bukan axera"; exit 1; }
echo "ok  replikasi berjalan, standby read-only"

echo "== standby mati lalu hidup lagi: mengejar ketertinggalan"
kill -9 "${PIDS[b]}"; wait "${PIDS[b]}" 2>/dev/null || true
q $A "INSERT INTO rek VALUES (201, 5)"
start b $B $RB --replica-of 127.0.0.1:$RA
until_eq $B "SELECT count(*) FROM rek" 201
echo "ok  catch-up"

echo "== replikasi sinkron"
kill -9 "${PIDS[a]}"; wait "${PIDS[a]}" 2>/dev/null || true
start a $A $RA --peers 127.0.0.1:$RB --sync-replicas 1 --sync-timeout 1500
until_eq $B "SELECT count(*) FROM rek" 201
for i in $(seq 1 50); do q $A "UPDATE rek SET saldo = saldo - 1 WHERE id = 1" >/dev/null; done
# setiap COMMIT sinkron sudah ada di standby saat klien menerima balasan
[ "$(q $B "SELECT saldo FROM rek WHERE id = 1")" = "51.00" ] || { echo "sync: standby tertinggal"; exit 1; }
kill -STOP "${PIDS[b]}"
t0=$(date +%s%N); q $A "INSERT INTO rek VALUES (300, 1)" >/dev/null; t1=$(date +%s%N)
kill -CONT "${PIDS[b]}"
ms=$(( (t1 - t0) / 1000000 ))
[ $ms -ge 1000 ] || { echo "sync: commit tidak menunggu standby ($ms ms)"; exit 1; }
echo "ok  sync: commit menunggu standby; standby macet -> fallback setelah ${ms} ms"
until_eq $B "SELECT count(*) FROM rek" 202

echo "== failover manual: primary A mati, B dipromosikan"
kill -9 "${PIDS[a]}"; wait "${PIDS[a]}" 2>/dev/null || true
[ "$(q $B "SELECT axera_promote()")" = "t" ] || { echo "axera_promote gagal"; tail -n 20 "$D/b.log"; exit 1; }
[ "$(q $B "SELECT axera_is_standby()")" = "f" ] || { echo "B masih standby"; exit 1; }
q $B "INSERT INTO rek VALUES (400, 7)"
echo "ok  B primary, menerima tulisan"

echo "== A hidup lagi dengan konfigurasi lama: harus turun jadi standby (fencing)"
start a $A $RA --peers 127.0.0.1:$RB
until_eq $A "SELECT axera_is_standby()" t
until_eq $A "SELECT count(*) FROM rek WHERE id = 400" 1
qerr $A "INSERT INTO rek VALUES (401, 1)" | grep -q "STANDBY" || { echo "A lama masih menerima tulisan!"; exit 1; }
ls "$D/a" | grep -q "sebelum-resync" || { echo "salinan WAL lama tidak disimpan"; exit 1; }
echo "ok  A lama otomatis menjadi standby dari B (data lama disalin)"

echo "== failover otomatis"
kill -9 "${PIDS[a]}"; wait "${PIDS[a]}" 2>/dev/null || true
start a $A $RA --peers 127.0.0.1:$RB --failover-after 2
until_eq $A "SELECT count(*) FROM rek WHERE id = 400" 1
kill -9 "${PIDS[b]}"; wait "${PIDS[b]}" 2>/dev/null || true
until_eq $A "SELECT axera_is_standby()" f
q $A "INSERT INTO rek VALUES (500, 1)"
echo "ok  A otomatis menjadi primary setelah B mati"
[ "$(q $A "SELECT count(*) FROM rek")" = "204" ] || { echo "jumlah baris akhir salah: $(q $A "SELECT count(*) FROM rek")"; exit 1; }
echo "SEMUA UJI HA LULUS"
