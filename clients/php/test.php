<?php
// Uji koneksi PHP (PDO pgsql) ke AxeraSQL
$pdo = new PDO("pgsql:host=127.0.0.1;port=5433;dbname=app", getenv("AXERA_USER") ?: "app", getenv("AXERA_PASSWORD") ?: "");
$pdo->setAttribute(PDO::ATTR_ERRMODE, PDO::ERRMODE_EXCEPTION);
$pdo->exec("DROP TABLE IF EXISTS php_akun");
$pdo->exec("CREATE TABLE php_akun (id SERIAL PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo BIGINT, aktif BOOLEAN)");
$ins = $pdo->prepare("INSERT INTO php_akun (nama, saldo, aktif) VALUES (?, ?, ?) RETURNING id");
foreach ([["Andi", 1000, true], ["Budi", 500, false], ["O'Neil", 250, true]] as $r) {
    $ins->bindValue(1, $r[0]); $ins->bindValue(2, $r[1], PDO::PARAM_INT); $ins->bindValue(3, $r[2], PDO::PARAM_BOOL);
    $ins->execute();
    echo "insert id=" . $ins->fetchColumn() . "\n";
}
$pdo->beginTransaction();
$pdo->prepare("UPDATE php_akun SET saldo = saldo - :n WHERE nama = :a")->execute([":n" => 100, ":a" => "Andi"]);
$pdo->prepare("UPDATE php_akun SET saldo = saldo + :n WHERE nama = :a")->execute([":n" => 100, ":a" => "Budi"]);
$pdo->commit();
$pdo->beginTransaction();
$pdo->exec("DELETE FROM php_akun");
$pdo->rollBack();
$st = $pdo->prepare("SELECT id, nama, saldo, aktif FROM php_akun WHERE saldo >= :min ORDER BY id");
$st->execute([":min" => 0]);
foreach ($st->fetchAll(PDO::FETCH_ASSOC) as $row) { echo json_encode($row) . "\n"; }
echo "total saldo: " . $pdo->query("SELECT sum(saldo) FROM php_akun")->fetchColumn() . "\n";
echo "PHP OK\n";
