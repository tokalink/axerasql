<?php
// PHP + mysqli ke AxeraSQL (port 3306). Butuh ekstensi mysqli.
// Jalankan: AXERA_USER=admin AXERA_PASSWORD=pw php mysqli.php
$host = getenv('AXERA_HOST') ?: '127.0.0.1';
$port = (int)(getenv('AXERA_MYSQL_PORT') ?: 3306);
$user = getenv('AXERA_USER') ?: 'admin';
$pass = getenv('AXERA_PASSWORD') ?: '';

mysqli_report(MYSQLI_REPORT_ERROR | MYSQLI_REPORT_STRICT);   // error jadi exception
$db = new mysqli($host, $user, $pass, 'app', $port);
$db->set_charset('utf8mb4');

$db->query("DROP TABLE IF EXISTS contoh_mysqli");
$db->query("CREATE TABLE contoh_mysqli (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL)");

$st = $db->prepare("INSERT INTO contoh_mysqli (nama, saldo) VALUES (?, ?)");
$nama = 'Kas'; $saldo = '1000000.50';
$st->bind_param('ss', $nama, $saldo);
$st->execute();
echo "insert id={$db->insert_id}\n";
$nama = 'Bank'; $saldo = '5000000.00';
$st->execute();

$db->begin_transaction();
$db->query("UPDATE contoh_mysqli SET saldo = saldo - 250000.25 WHERE nama = 'Bank'");
$db->query("UPDATE contoh_mysqli SET saldo = saldo + 250000.25 WHERE nama = 'Kas'");
$db->commit();

$q = $db->prepare("SELECT id, nama, saldo FROM contoh_mysqli WHERE id >= ? ORDER BY id");
$min = 1;
$q->bind_param('i', $min);
$q->execute();
foreach ($q->get_result() as $r) {
    echo "{$r['id']}  {$r['nama']}  {$r['saldo']}\n";
}
$total = $db->query("SELECT SUM(saldo) AS t FROM contoh_mysqli")->fetch_assoc()['t'];
if ($total !== '6000000.50') { fwrite(STDERR, "total salah: $total\n"); exit(1); }
$db->query("DROP TABLE contoh_mysqli");
echo "CONTOH PHP MYSQLI OK\n";
