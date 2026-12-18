//! Write-Ahead Log: setiap perubahan data ditulis ke file sebelum dianggap
//! berhasil, lalu diputar ulang (replay) saat server dinyalakan.
//!
//! Format file : [u32 little-endian panjang][isi record] berulang.
//! Isi record  : satu transaksi yang sudah COMMIT, berupa daftar entri:
//!   'Q' + SQL (DDL seperti CREATE TABLE)
//!   'I' / 'U' + tabel + rowid + isi baris   (insert / update)
//!   'D' + tabel + rowid                      (delete)
//! Perubahan dicatat per-baris (bukan per-statement) sehingga hasil replay
//! selalu identik walaupun banyak transaksi berjalan bersamaan.

use crate::value::Value;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

/// WAL dengan "group commit": transaksi yang COMMIT bersamaan digabung dalam
/// satu kali tulis (dan satu kali fsync), jadi throughput naik drastis.
pub struct Wal {
    path: PathBuf,
    fsync: bool,
    /// Record yang sudah COMMIT tapi belum ditulis ke file.
    queue: Mutex<Queue>,
    file: Mutex<File>,
    written: AtomicU64,
}

#[derive(Default)]
struct Queue {
    buf: Vec<u8>,
    assigned: u64,
}

impl Wal {
    /// Buka (atau buat) file WAL dan kembalikan semua record yang valid.
    pub fn open(path: &Path, fsync: bool) -> io::Result<(Wal, Vec<Vec<u8>>)> {
        let mut records = Vec::new();
        let mut good_len: u64 = 0;
        if path.exists() {
            let mut data = Vec::new();
            File::open(path)?.read_to_end(&mut data)?;
            let mut pos = 0usize;
            while pos + 4 <= data.len() {
                let len = u32::from_le_bytes(data[pos..pos + 4].try_into().unwrap()) as usize;
                if pos + 4 + len > data.len() {
                    break; // record terpotong (crash saat menulis) -> buang
                }
                records.push(data[pos + 4..pos + 4 + len].to_vec());
                pos += 4 + len;
            }
            good_len = pos as u64;
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        restrict_permissions(path);
        if file.metadata()?.len() != good_len {
            file.set_len(good_len)?;
        }
        let wal = Wal {
            path: path.to_path_buf(),
            fsync,
            queue: Mutex::new(Queue::default()),
            file: Mutex::new(file),
            written: AtomicU64::new(0),
        };
        Ok((wal, records))
    }

    /// Masukkan record ke antrean (cepat, dipanggil saat COMMIT). Mengembalikan nomor urut.
    pub fn enqueue(&self, rec: &[u8]) -> u64 {
        let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        q.buf.extend_from_slice(&(rec.len() as u32).to_le_bytes());
        q.buf.extend_from_slice(rec);
        q.assigned += 1;
        q.assigned
    }

    /// Pastikan semua record sampai nomor `upto` sudah ada di file (dan di-fsync bila diminta).
    pub fn flush(&self, upto: u64) -> io::Result<()> {
        if self.written.load(Ordering::Acquire) >= upto {
            return Ok(());
        }
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        if self.written.load(Ordering::Acquire) >= upto {
            return Ok(()); // sudah ditulis oleh thread lain (group commit)
        }
        let (buf, seq) = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            (std::mem::take(&mut q.buf), q.assigned)
        };
        f.write_all(&buf)?;
        if self.fsync {
            f.sync_data()?;
        }
        self.written.store(seq, Ordering::Release);
        Ok(())
    }

    /// Tulis ulang WAL berisi snapshot (dipakai oleh CHECKPOINT).
    pub fn rewrite(&self, records: &[Vec<u8>]) -> io::Result<()> {
        let mut f = self.file.lock().unwrap_or_else(|e| e.into_inner());
        let seq = {
            let mut q = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.buf.clear(); // isi antrean sudah tercakup di snapshot
            q.assigned
        };
        let tmp = self.path.with_extension("tmp");
        {
            let mut w = io::BufWriter::new(File::create(&tmp)?);
            restrict_permissions(&tmp);
            for r in records {
                w.write_all(&(r.len() as u32).to_le_bytes())?;
                w.write_all(r)?;
            }
            w.flush()?;
            w.get_ref().sync_all()?;
        }
        fs::rename(&tmp, &self.path)?;
        *f = OpenOptions::new().append(true).open(&self.path)?;
        self.written.store(seq, Ordering::Release);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Encoding record transaksi
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub enum LogEntry {
    Sql(String),
    Insert {
        table: String,
        rowid: u64,
        row: Vec<Value>,
    },
    Update {
        table: String,
        rowid: u64,
        row: Vec<Value>,
    },
    Delete {
        table: String,
        rowid: u64,
    },
}

#[derive(Default)]
pub struct TxnEncoder {
    buf: Vec<u8>,
    pub entries: usize,
}

impl TxnEncoder {
    fn put_str(&mut self, s: &str) {
        self.buf.extend_from_slice(&(s.len() as u32).to_le_bytes());
        self.buf.extend_from_slice(s.as_bytes());
    }
    pub fn sql(&mut self, sql: &str) {
        self.entries += 1;
        self.buf.push(b'Q');
        self.put_str(sql);
    }
    fn row_op(&mut self, tag: u8, table: &str, rowid: u64, row: Option<&[Value]>) {
        self.entries += 1;
        self.buf.push(tag);
        self.put_str(table);
        self.buf.extend_from_slice(&rowid.to_le_bytes());
        if let Some(row) = row {
            self.buf
                .extend_from_slice(&(row.len() as u16).to_le_bytes());
            for v in row {
                match v {
                    Value::Null => self.buf.push(0),
                    Value::Int(i) => {
                        self.buf.push(1);
                        self.buf.extend_from_slice(&i.to_le_bytes());
                    }
                    Value::Float(f) => {
                        self.buf.push(2);
                        self.buf.extend_from_slice(&f.to_le_bytes());
                    }
                    Value::Text(s) => {
                        self.buf.push(3);
                        self.put_str(s);
                    }
                    Value::Bool(b) => {
                        self.buf.push(4);
                        self.buf.push(*b as u8);
                    }
                    Value::Decimal(d) => {
                        self.buf.push(5);
                        self.buf.extend_from_slice(&d.m.to_le_bytes());
                        self.buf.push(d.s);
                    }
                    Value::Date(d) => {
                        self.buf.push(6);
                        self.buf.extend_from_slice(&d.to_le_bytes());
                    }
                    Value::Timestamp(t) => {
                        self.buf.push(7);
                        self.buf.extend_from_slice(&t.to_le_bytes());
                    }
                    Value::Interval(iv) => {
                        self.buf.push(8);
                        self.buf.extend_from_slice(&iv.months.to_le_bytes());
                        self.buf.extend_from_slice(&iv.days.to_le_bytes());
                        self.buf.extend_from_slice(&iv.micros.to_le_bytes());
                    }
                }
            }
        }
    }
    pub fn insert(&mut self, table: &str, rowid: u64, row: &[Value]) {
        self.row_op(b'I', table, rowid, Some(row));
    }
    pub fn update(&mut self, table: &str, rowid: u64, row: &[Value]) {
        self.row_op(b'U', table, rowid, Some(row));
    }
    pub fn delete(&mut self, table: &str, rowid: u64) {
        self.row_op(b'D', table, rowid, None);
    }
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }
}

struct Dec<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Dec<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let s = self
            .b
            .get(self.pos..self.pos + n)
            .ok_or("record WAL terpotong")?;
        self.pos += n;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, String> {
        Ok(self.take(1)?[0])
    }
    fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().unwrap()))
    }
    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }
    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }
    fn string(&mut self) -> Result<String, String> {
        let n = self.u32()? as usize;
        String::from_utf8(self.take(n)?.to_vec())
            .map_err(|_| "UTF-8 tidak valid di WAL".to_string())
    }
    fn row(&mut self) -> Result<Vec<Value>, String> {
        let n = self.u16()? as usize;
        let mut row = Vec::with_capacity(n);
        for _ in 0..n {
            row.push(match self.u8()? {
                0 => Value::Null,
                1 => Value::Int(self.u64()? as i64),
                2 => Value::Float(f64::from_bits(self.u64()?)),
                3 => Value::Text(self.string()?),
                4 => Value::Bool(self.u8()? != 0),
                5 => {
                    let m = i128::from_le_bytes(self.take(16)?.try_into().unwrap());
                    Value::Decimal(crate::decimal::Dec::new(m, self.u8()?))
                }
                6 => Value::Date(self.u32()? as i32),
                7 => Value::Timestamp(self.u64()? as i64),
                8 => Value::Interval(crate::datetime::Interval {
                    months: self.u64()? as i64,
                    days: self.u64()? as i64,
                    micros: self.u64()? as i64,
                }),
                t => return Err(format!("tag nilai WAL tidak dikenal: {}", t)),
            });
        }
        Ok(row)
    }
}

pub fn decode_record(b: &[u8]) -> Result<Vec<LogEntry>, String> {
    let mut d = Dec { b, pos: 0 };
    let mut out = Vec::new();
    while d.pos < b.len() {
        out.push(match d.u8()? {
            b'Q' => LogEntry::Sql(d.string()?),
            b'I' => LogEntry::Insert {
                table: d.string()?,
                rowid: d.u64()?,
                row: d.row()?,
            },
            b'U' => LogEntry::Update {
                table: d.string()?,
                rowid: d.u64()?,
                row: d.row()?,
            },
            b'D' => LogEntry::Delete {
                table: d.string()?,
                rowid: d.u64()?,
            },
            t => return Err(format!("tag entri WAL tidak dikenal: {}", t)),
        });
    }
    Ok(out)
}

/// File data hanya boleh dibaca pemiliknya (chmod 600) di Unix.
fn restrict_permissions(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        let _ = path;
    }
}
