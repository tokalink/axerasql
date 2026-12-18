<?php
// PHP + PDO PostgreSQL ke AxeraSQL (port 5433). Butuh ekstensi pdo_pgsql.
// Jalankan: AXERA_USER=admin AXERA_PASSWORD=pw php pdo_pgsql.php
$host = getenv('AXERA_HOST') ?: '127.0.0.1';
$port = getenv('AXERA_PG_PORT') ?: '5433';
$user = getenv('AXERA_USER') ?: 'admin';
$pass = getenv('AXERA_PASSWORD') ?: '';

$pdo = new PDO("pgsql:host=$host;port=$port;dbname=app", $user, $pass, [
    PDO::ATTR_ERRMODE => PDO::ERRMODE_EXCEPTION,
    PDO::ATTR_EMULATE_PREPARES => false,
]);

$pdo->exec("DROP TABLE IF EXISTS contoh_php_pg");
$pdo->exec("CREATE TABLE contoh_php_pg (id SERIAL PRIMARY KEY, nama TEXT NOT NULL, saldo DECIMAL(18,2) NOT NULL)");

$ins = $pdo->prepare("INSERT INTO contoh_php_pg (nama, saldo) VALUES (?, ?) RETURNING id");
foreach ([['Kas', '1000000.50'], ['Bank', '5000000.00']] as [$nama, $saldo]) {
    $ins->execute([$nama, $saldo]);
    echo "insert id=" . $ins->fetchColumn() . "\n";
}

// Transaksi: transfer saldo
$pdo->beginTransaction();
try {
    $pdo->prepare("UPDATE contoh_php_pg SET saldo = saldo - ? WHERE nama = ?")->execute(['250000.25', 'Bank']);
    $pdo->prepare("UPDATE contoh_php_pg SET saldo = saldo + ? WHERE nama = ?")->execute(['250000.25', 'Kas']);
    $pdo->commit();
} catch (Throwable $e) {
    $pdo->rollBack();
    throw $e;
}

$total = $pdo->query("SELECT SUM(saldo) FROM contoh_php_pg")->fetchColumn();
foreach ($pdo->query("SELECT id, nama, saldo FROM contoh_php_pg ORDER BY id") as $r) {
    echo "{$r['id']}  {$r['nama']}  {$r['saldo']}\n";
}
if ($total !== '6000000.50') { fwrite(STDERR, "total salah: $total\n"); exit(1); }
$pdo->exec("DROP TABLE contoh_php_pg");
echo "CONTOH PHP PDO PGSQL OK\n";
