<?php
// PHP + PDO MySQL ke AxeraSQL (port 7306). Butuh ekstensi pdo_mysql.
// Jalankan: AXERA_USER=axera AXERA_PASSWORD=pw php pdo_mysql.php
$host = getenv('AXERA_HOST') ?: '127.0.0.1';
$port = getenv('AXERA_MYSQL_PORT') ?: '7306';
$user = getenv('AXERA_USER') ?: 'axera';
$pass = getenv('AXERA_PASSWORD') ?: '';

$pdo = new PDO("mysql:host=$host;port=$port;dbname=app;charset=utf8mb4", $user, $pass, [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
    PDO::ATTR_EMULATE_PREPARES => false,   // pakai prepared statement biner asli
]);

$pdo->exec("DROP TABLE IF EXISTS contoh_php_my");
$pdo->exec("CREATE TABLE contoh_php_my (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL)");

$ins = $pdo->prepare("INSERT INTO contoh_php_my (nama, saldo) VALUES (?, ?)");
$ins->execute(['Kas', '1000000.50']);
echo "insert id=" . $pdo->lastInsertId() . "\n";
$ins->execute(["Bank O'Neil", '5000000.00']);   // tanda kutip aman karena parameter

$pdo->beginTransaction();
$pdo->prepare("UPDATE contoh_php_my SET saldo = saldo - ? WHERE id = ?")->execute(['250000.25', 2]);
$pdo->prepare("UPDATE contoh_php_my SET saldo = saldo + ? WHERE id = ?")->execute(['250000.25', 1]);
$pdo->commit();

$st = $pdo->prepare("SELECT id, nama, saldo FROM contoh_php_my WHERE saldo > ? ORDER BY id");
$st->execute([0]);
foreach ($st->fetchAll(PDO::FETCH_ASSOC) as $r) {
    echo "{$r['id']}  {$r['nama']}  {$r['saldo']}\n";
}
$total = $pdo->query("SELECT SUM(saldo) FROM contoh_php_my")->fetchColumn();
if ($total !== '6000000.50') { fwrite(STDERR, "total salah: $total\n"); exit(1); }
$pdo->exec("DROP TABLE contoh_php_my");
echo "CONTOH PHP PDO MYSQL OK\n";
