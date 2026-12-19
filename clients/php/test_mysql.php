<?php
// Uji AxeraSQL lewat protokol MySQL: mysqli (prepared biner) dan PDO MySQL.
$host = getenv('AXERA_HOST') ?: '127.0.0.1';
$port = (int)(getenv('AXERA_MYSQL_PORT') ?: 7306);
$user = getenv('AXERA_USER') ?: 'axera';
$pass = getenv('AXERA_PASSWORD') ?: '';
mysqli_report(MYSQLI_REPORT_ERROR | MYSQLI_REPORT_STRICT);
function cek($kondisi, $pesan) { if (!$kondisi) { fwrite(STDERR, "GAGAL: $pesan\n"); exit(1); } echo "ok  $pesan\n"; }

$m = new mysqli($host, $user, $pass, 'app', $port);
cek(str_contains($m->server_info, 'AxeraSQL'), "mysqli terhubung ({$m->server_info})");
$m->query("DROP TABLE IF EXISTS my_rekening");
$m->query("CREATE TABLE my_rekening (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL DEFAULT 0, aktif TINYINT(1) DEFAULT 1, dibuka DATE, update_at DATETIME) ENGINE=InnoDB");
$st = $m->prepare("INSERT INTO my_rekening (nama, saldo, dibuka, update_at) VALUES (?, ?, ?, ?)");
$nama = "Budi O'Neil"; $saldo = "1500000.25"; $tgl = "2024-01-31"; $ts = "2024-02-01 08:30:00";
$st->bind_param("ssss", $nama, $saldo, $tgl, $ts);
$st->execute();
cek($m->insert_id == 1 && $st->affected_rows == 1, "INSERT prepared, insert_id={$m->insert_id}");
$nama = "Sari"; $saldo = "250.75"; $st->execute();
cek($m->insert_id == 2, "eksekusi ulang statement yang sama");

$q = $m->prepare("SELECT id, nama, saldo, aktif, dibuka, update_at FROM my_rekening WHERE id = ?");
$id = 1; $q->bind_param("i", $id); $q->execute();
$row = $q->get_result()->fetch_assoc();
cek($row['nama'] === "Budi O'Neil" && $row['saldo'] === "1500000.25", "SELECT prepared biner: " . json_encode($row));
cek($row['dibuka'] === '2024-01-31', "tanggal biner benar");

// transaksi
$m->begin_transaction();
$m->query("UPDATE my_rekening SET saldo = saldo - 100 WHERE id = 1");
$m->query("UPDATE my_rekening SET saldo = saldo + 100 WHERE id = 2");
$m->rollback();
$r = $m->query("SELECT SUM(saldo) AS total FROM my_rekening")->fetch_assoc();
cek($r['total'] === "1500251.00", "ROLLBACK membatalkan transfer (total {$r['total']})");
$m->autocommit(false);
$m->query("UPDATE my_rekening SET saldo = saldo - 100 WHERE id = 1");
$m->query("UPDATE my_rekening SET saldo = saldo + 100 WHERE id = 2");
$m->commit();
$m->autocommit(true);
$r = $m->query("SELECT saldo FROM my_rekening WHERE id = 2")->fetch_assoc();
cek($r['saldo'] === "350.75", "autocommit(false) + COMMIT");

// multi query
$m->multi_query("SELECT 1 AS a; SELECT 2 AS b");
$n = 0; do { if ($res = $m->store_result()) { $n++; $res->free(); } } while ($m->more_results() && $m->next_result());
cek($n == 2, "multi_query 2 hasil");

// error duplikat
try { $m->query("INSERT INTO my_rekening (id, nama) VALUES (1, 'x')"); cek(false, "duplikat harus gagal"); }
catch (mysqli_sql_exception $e) { cek($e->getCode() == 1062, "duplikat PRIMARY KEY -> error 1062"); }

// PDO (prepare emulasi default) dan PDO native prepare
foreach ([true, false] as $emu) {
    $pdo = new PDO("mysql:host=$host;port=$port;dbname=app;charset=utf8mb4", $user, $pass, [
        PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION, PDO::ATTR_EMULATE_PREPARES => $emu]);
    $s = $pdo->prepare("SELECT nama, saldo FROM my_rekening WHERE saldo > ? AND nama LIKE ? ORDER BY id");
    $s->execute([100, '%']);
    $rows = $s->fetchAll(PDO::FETCH_ASSOC);
    cek(count($rows) == 2 && $rows[0]['nama'] === "Budi O'Neil", "PDO " . ($emu ? "emulasi" : "native") . " prepare: " . count($rows) . " baris");
    $pdo->beginTransaction();
    $pdo->prepare("INSERT INTO my_rekening (nama, saldo) VALUES (:n, :s)")->execute([':n' => "Tes\\Back\"slash", ':s' => '1.10']);
    $last = $pdo->lastInsertId();
    $pdo->commit();
    $v = $pdo->query("SELECT nama FROM my_rekening WHERE id = $last")->fetchColumn();
    cek($v === "Tes\\Back\"slash", "PDO lastInsertId=$last dan escape string aman");
}
$t = $pdo->query("SELECT COUNT(*) FROM information_schema.tables WHERE table_schema = DATABASE() AND table_name = 'my_rekening'")->fetchColumn();
cek($t == 1, "information_schema.tables");
$cols = $pdo->query("SHOW COLUMNS FROM my_rekening")->fetchAll(PDO::FETCH_COLUMN);
cek($cols[0] === 'id' && count($cols) == 6, "SHOW COLUMNS");
echo "SEMUA UJI PHP MYSQL LULUS\n";
