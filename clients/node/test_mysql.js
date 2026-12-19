// Uji AxeraSQL lewat protokol MySQL memakai driver mysql2 (query teks & execute biner).
const mysql = require('mysql2/promise');

function cek(kondisi, pesan) {
  if (!kondisi) { console.error('GAGAL: ' + pesan); process.exit(1); }
  console.log('ok  ' + pesan);
}

(async () => {
  const conn = await mysql.createConnection({
    host: process.env.AXERA_HOST || '127.0.0.1',
    port: Number(process.env.AXERA_MYSQL_PORT || 7306),
    user: process.env.AXERA_USER || 'axera',
    password: process.env.AXERA_PASSWORD || '',
    database: 'app',
    decimalNumbers: false,
  });
  await conn.query('DROP TABLE IF EXISTS node_kas');
  await conn.query('CREATE TABLE node_kas (id BIGINT AUTO_INCREMENT PRIMARY KEY, ket VARCHAR(200), jumlah DECIMAL(20,4), waktu DATETIME)');
  const [ins] = await conn.execute('INSERT INTO node_kas (ket, jumlah, waktu) VALUES (?, ?, ?)', ['setoran', '1234.5678', new Date(Date.UTC(2024, 0, 2, 3, 4, 5))]);
  cek(ins.insertId === 1 && ins.affectedRows === 1, 'execute INSERT, insertId=' + ins.insertId);
  await conn.query('INSERT INTO node_kas (ket, jumlah) VALUES (?, ?), (?, ?)', ['a', 10, "b'c", 20.5]);
  const [rows] = await conn.execute('SELECT id, ket, jumlah FROM node_kas WHERE jumlah > ? ORDER BY id', [5]);
  cek(rows.length === 3 && rows[0].jumlah === '1234.5678' && rows[2].ket === "b'c", 'execute SELECT biner: ' + JSON.stringify(rows));
  const [[agg]] = await conn.query('SELECT COUNT(*) AS n, SUM(jumlah) AS total FROM node_kas');
  cek(Number(agg.n) === 3 && agg.total === '1265.0678', 'agregat DECIMAL tepat: ' + agg.total);
  await conn.beginTransaction();
  await conn.query("DELETE FROM node_kas");
  await conn.rollback();
  const [[c]] = await conn.query('SELECT COUNT(*) AS n FROM node_kas');
  cek(Number(c.n) === 3, 'rollback transaksi');
  try { await conn.query('SELECT * FROM tidak_ada'); cek(false, 'harus error'); }
  catch (e) { cek(e.errno === 1146, 'tabel tidak ada -> errno 1146 (' + e.code + ')'); }
  await conn.end();
  console.log('SEMUA UJI NODE MYSQL LULUS');
})().catch(e => { console.error(e); process.exit(1); });
