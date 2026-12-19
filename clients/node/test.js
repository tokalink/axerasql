// Uji koneksi Node.js (pg) ke AxeraSQL
const { Pool } = require('pg');
(async () => {
  const pool = new Pool({ host: '127.0.0.1', port: 7432, user: process.env.AXERA_USER || 'app', password: process.env.AXERA_PASSWORD || '', database: 'app' });
  await pool.query('DROP TABLE IF EXISTS node_order');
  await pool.query('CREATE TABLE node_order (id BIGSERIAL PRIMARY KEY, pelanggan TEXT, total NUMERIC(12,2), lunas BOOLEAN)');
  for (const [p, t, l] of [['Sari', 150000.5, true], ['Dewi', 99000, false], ['Sari', 50000, true]]) {
    const r = await pool.query('INSERT INTO node_order (pelanggan, total, lunas) VALUES ($1, $2, $3) RETURNING id', [p, t, l]);
    console.log('insert id', r.rows[0].id);
  }
  const c = await pool.connect();
  try {
    await c.query('BEGIN');
    await c.query('UPDATE node_order SET lunas = $1 WHERE pelanggan = $2', [true, 'Dewi']);
    await c.query('COMMIT');
  } finally { c.release(); }
  const r = await pool.query('SELECT pelanggan, count(*) AS n, sum(total) AS total FROM node_order WHERE lunas = $1 GROUP BY pelanggan ORDER BY pelanggan', [true]);
  console.log(r.rows);
  await pool.end();
  console.log('Node.js OK');
})().catch(e => { console.error('GAGAL', e); process.exit(1); });
