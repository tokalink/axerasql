// Node.js + mysql2 ke AxeraSQL (port 7306).
// Jalankan: npm install && AXERA_USER=axera AXERA_PASSWORD=pw node mysql2.js
const mysql = require('mysql2/promise');
const assert = require('node:assert');

(async () => {
  const pool = mysql.createPool({
    host: process.env.AXERA_HOST || '127.0.0.1',
    port: Number(process.env.AXERA_MYSQL_PORT || 7306),
    user: process.env.AXERA_USER || 'axera',
    password: process.env.AXERA_PASSWORD || '',
    database: 'app',
    connectionLimit: 4,
    decimalNumbers: false,   // DECIMAL tetap string agar tidak kehilangan presisi
  });

  await pool.query('DROP TABLE IF EXISTS contoh_node_my');
  await pool.query('CREATE TABLE contoh_node_my (id INT AUTO_INCREMENT PRIMARY KEY, nama VARCHAR(100) NOT NULL, saldo DECIMAL(18,2) NOT NULL)');

  for (const [nama, saldo] of [['Kas', '1000000.50'], ["Bank O'Neil", '5000000.00']]) {
    const [r] = await pool.execute('INSERT INTO contoh_node_my (nama, saldo) VALUES (?, ?)', [nama, saldo]);
    console.log('insert id=' + r.insertId);
  }

  const conn = await pool.getConnection();
  try {
    await conn.beginTransaction();
    await conn.execute('UPDATE contoh_node_my SET saldo = saldo - ? WHERE id = ?', ['250000.25', 2]);
    await conn.execute('UPDATE contoh_node_my SET saldo = saldo + ? WHERE id = ?', ['250000.25', 1]);
    await conn.commit();
  } catch (e) {
    await conn.rollback();
    throw e;
  } finally {
    conn.release();
  }

  const [rows] = await pool.execute('SELECT id, nama, saldo FROM contoh_node_my WHERE id >= ? ORDER BY id', [1]);
  rows.forEach(r => console.log(r.id, r.nama, r.saldo));
  const [[{ t }]] = await pool.query('SELECT SUM(saldo) AS t FROM contoh_node_my');
  assert.strictEqual(t, '6000000.50');
  await pool.query('DROP TABLE contoh_node_my');
  await pool.end();
  console.log('CONTOH NODE MYSQL2 OK');
})().catch(e => { console.error(e); process.exit(1); });
