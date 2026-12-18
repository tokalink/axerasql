// Node.js + pg (node-postgres) ke AxeraSQL (port 5433).
// Jalankan: npm install && AXERA_USER=admin AXERA_PASSWORD=pw node pg.js
const { Pool } = require('pg');
const assert = require('node:assert');

const pool = new Pool({
  host: process.env.AXERA_HOST || '127.0.0.1',
  port: Number(process.env.AXERA_PG_PORT || 5433),
  user: process.env.AXERA_USER || 'admin',
  password: process.env.AXERA_PASSWORD || '',
  database: 'app',
  max: 4,
});

(async () => {
  await pool.query('DROP TABLE IF EXISTS contoh_node_pg');
  await pool.query('CREATE TABLE contoh_node_pg (id SERIAL PRIMARY KEY, nama TEXT NOT NULL, saldo DECIMAL(18,2) NOT NULL)');

  for (const [nama, saldo] of [['Kas', '1000000.50'], ['Bank', '5000000.00']]) {
    const r = await pool.query('INSERT INTO contoh_node_pg (nama, saldo) VALUES ($1, $2) RETURNING id', [nama, saldo]);
    console.log('insert id=' + r.rows[0].id);
  }

  // Transaksi harus satu koneksi yang sama
  const client = await pool.connect();
  try {
    await client.query('BEGIN');
    await client.query('UPDATE contoh_node_pg SET saldo = saldo - $1 WHERE nama = $2', ['250000.25', 'Bank']);
    await client.query('UPDATE contoh_node_pg SET saldo = saldo + $1 WHERE nama = $2', ['250000.25', 'Kas']);
    await client.query('COMMIT');
  } catch (e) {
    await client.query('ROLLBACK');
    throw e;
  } finally {
    client.release();
  }

  const { rows } = await pool.query('SELECT id, nama, saldo FROM contoh_node_pg ORDER BY id');
  rows.forEach(r => console.log(r.id, r.nama, r.saldo));
  const total = (await pool.query('SELECT SUM(saldo) AS t FROM contoh_node_pg')).rows[0].t;
  assert.strictEqual(total, '6000000.50');
  await pool.query('DROP TABLE contoh_node_pg');
  await pool.end();
  console.log('CONTOH NODE PG OK');
})().catch(e => { console.error(e); process.exit(1); });
