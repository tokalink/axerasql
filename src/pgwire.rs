//! Server protokol PostgreSQL (wire protocol v3).
//!
//! Karena bicara "bahasa" PostgreSQL, AxeraSQL langsung bisa dipakai dari
//! driver yang sudah ada: PHP (PDO pgsql), Go (pgx / lib/pq), Rust
//! (tokio-postgres / sqlx), Node.js (pg), Python (psycopg), dll.

use crate::ast::Statement;
use crate::engine::{Database, DbError, QueryResult, TxId};
use crate::parser::parse_sql;
use crate::value::{coerce, DataType, Value};
use crate::wal::Wal;
use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::Duration;

// ---------------------------------------------------------------------------
// State bersama & penguncian
// ---------------------------------------------------------------------------
//
//  * SELECT jalan paralel lewat read-lock.
//  * Statement tulis memegang write-lock hanya selama statement itu (mikrodetik),
//    bukan selama transaksi, sehingga banyak transaksi bisa berjalan bersamaan.
//  * Bila baris yang mau ditulis sedang dikunci transaksi lain, koneksi menunggu
//    transaksi itu selesai lalu mengulang statement (seperti row lock PostgreSQL).
//  * Deadlock (A menunggu B, B menunggu A) dideteksi dan salah satu dibatalkan.

/// Cara klien PostgreSQL membuktikan password.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum AuthMode {
    /// SCRAM-SHA-256: password tidak pernah dikirim (default, paling aman)
    Scram,
    /// cleartext: untuk klien lama yang belum mendukung SCRAM
    Password,
}

/// Batasan & pengaturan keamanan server.
#[derive(Clone, Debug)]
pub struct Limits {
    pub max_connections: usize,
    pub max_message: usize,
    /// batas waktu menyelesaikan login (melawan slowloris)
    pub auth_timeout: Duration,
    /// jumlah gagal login sebelum IP diblokir sementara
    pub max_auth_failures: u32,
    pub block_time: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Limits {
            max_connections: 500,
            max_message: 64 << 20,
            auth_timeout: Duration::from_secs(15),
            max_auth_failures: 5,
            block_time: Duration::from_secs(60),
        }
    }
}

pub struct Shared {
    db: RwLock<Database>,
    wal: Option<Arc<Wal>>,
    /// Graf tunggu: transaksi -> transaksi yang ditunggu.
    waits: Mutex<HashMap<TxId, TxId>>,
    cv: Condvar,
    next_id: AtomicU64,
    /// Tulis setiap query ke stderr (opsi --log-queries).
    pub log_queries: AtomicBool,
    pub auth_mode: Mutex<AuthMode>,
    pub limits: Mutex<Limits>,
    connections: std::sync::atomic::AtomicUsize,
    /// IP -> (jumlah gagal, waktu gagal pertama / blokir)
    failures: Mutex<HashMap<std::net::IpAddr, (u32, std::time::Instant)>>,
}

impl Shared {
    pub fn new(mut db: Database) -> Arc<Shared> {
        let wal = db.wal_handle();
        Arc::new(Shared {
            db: RwLock::new(db),
            wal,
            waits: Mutex::new(HashMap::new()),
            cv: Condvar::new(),
            next_id: AtomicU64::new(1),
            log_queries: AtomicBool::new(false),
            auth_mode: Mutex::new(AuthMode::Scram),
            limits: Mutex::new(Limits::default()),
            connections: std::sync::atomic::AtomicUsize::new(0),
            failures: Mutex::new(HashMap::new()),
        })
    }

    pub fn limits(&self) -> Limits {
        self.limits.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Ambil jatah koneksi; None bila penuh.
    pub fn acquire_conn(self: &Arc<Self>) -> Option<ConnGuard> {
        let max = self.limits().max_connections;
        let n = self.connections.fetch_add(1, Ordering::SeqCst);
        if n >= max {
            self.connections.fetch_sub(1, Ordering::SeqCst);
            return None;
        }
        Some(ConnGuard(self.clone()))
    }

    /// true bila IP sedang diblokir karena terlalu sering gagal login.
    pub fn is_blocked(&self, ip: std::net::IpAddr) -> bool {
        let l = self.limits();
        let mut f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        match f.get(&ip) {
            Some((n, t)) if *n >= l.max_auth_failures => {
                if t.elapsed() < l.block_time {
                    true
                } else {
                    f.remove(&ip);
                    false
                }
            }
            _ => false,
        }
    }

    pub fn auth_failed(&self, ip: std::net::IpAddr, user: &str) {
        let l = self.limits();
        let mut f = self.failures.lock().unwrap_or_else(|e| e.into_inner());
        let e = f.entry(ip).or_insert((0, std::time::Instant::now()));
        if e.1.elapsed() > l.block_time {
            *e = (0, std::time::Instant::now());
        }
        e.0 += 1;
        if e.0 >= l.max_auth_failures {
            e.1 = std::time::Instant::now();
            eprintln!("[keamanan] IP {} diblokir {:?} setelah {} kali gagal login (user \"{}\")", ip, l.block_time, e.0, user);
        } else {
            eprintln!("[keamanan] login gagal dari {} (user \"{}\")", ip, user);
        }
        if f.len() > 100_000 {
            f.retain(|_, (_, t)| t.elapsed() < l.block_time);
        }
    }

    pub fn auth_ok(&self, ip: std::net::IpAddr) {
        self.failures.lock().unwrap_or_else(|e| e.into_inner()).remove(&ip);
    }

    /// Akses database untuk lapisan protokol lain (MySQL).
    pub fn db_read(&self) -> RwLockReadGuard<'_, Database> {
        self.read()
    }

    pub(crate) fn read_db(&self) -> RwLockReadGuard<'_, Database> {
        self.read()
    }

    pub(crate) fn write_db(&self) -> RwLockWriteGuard<'_, Database> {
        self.write()
    }

    fn write(&self) -> RwLockWriteGuard<'_, Database> {
        self.db.write().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn read(&self) -> RwLockReadGuard<'_, Database> {
        self.db.read().unwrap_or_else(|e| e.into_inner())
    }
    pub(crate) fn new_tx(&self) -> TxId {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    /// Tunggu sampai transaksi `other` selesai. Error 40P01 jika terjadi deadlock.
    fn wait_for(&self, me: TxId, other: TxId) -> Result<(), DbError> {
        let mut g = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        let mut cur = other;
        for _ in 0..100_000 {
            if cur == me {
                return Err(DbError::new(
                    "40P01",
                    "deadlock terdeteksi, transaksi dibatalkan",
                ));
            }
            match g.get(&cur) {
                Some(n) => cur = *n,
                None => break,
            }
        }
        g.insert(me, other);
        while self.read().is_active(other) {
            g = self
                .cv
                .wait_timeout(g, Duration::from_millis(50))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
        g.remove(&me);
        Ok(())
    }

    /// Jalankan statement tulis; WAL ditulis SETELAH lock dilepas (group commit).
    fn exec_write(&self, stmt: &Statement, tx: TxId) -> Result<QueryResult, DbError> {
        let (r, seq, lsn) = {
            let mut db = self.write();
            let before = db.last_repl_lsn();
            let r = db.execute(stmt, tx);
            let after = db.last_repl_lsn();
            (r, db.last_commit_seq(), if after != before { after } else { 0 })
        };
        if let Some(w) = &self.wal {
            w.flush(seq)
                .map_err(|e| DbError::new("58030", format!("gagal menulis WAL: {}", e)))?;
        }
        // replikasi sinkron: balas klien setelah standby menyimpan transaksi ini
        if lsn > 0 {
            if let Some(h) = crate::repl::hub() {
                h.wait_sync(lsn);
            }
        }
        r
    }

    fn notify(&self) {
        let _g = self.waits.lock().unwrap_or_else(|e| e.into_inner());
        self.cv.notify_all();
    }
}

/// Melepas jatah koneksi saat koneksi selesai.
pub struct ConnGuard(Arc<Shared>);

impl Drop for ConnGuard {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Sesi yang sudah login: dipakai bersama protokol PostgreSQL & MySQL.
pub struct Session {
    pub shared: Arc<Shared>,
    pub id: u64,
    pub tx: TxId,
    pub in_txn: bool,
    pub txn_failed: bool,
    /// None = mode tanpa autentikasi (localhost tanpa user terdaftar)
    pub user: Option<String>,
    superuser: bool,
    epoch: u64,
}

impl Session {
    pub fn new(shared: Arc<Shared>, id: u64) -> Session {
        Session { shared, id, tx: id, in_txn: false, txn_failed: false, user: None, superuser: true, epoch: 0 }
    }

    pub fn login(&mut self, user: Option<String>) {
        self.user = user;
        self.epoch = 0;
    }

    fn check_access(&mut self, db: &Database, stmt: &Statement) -> Result<(), DbError> {
        if self.user.is_none() {
            return Ok(());
        }
        if self.epoch != db.auth_epoch() {
            self.epoch = db.auth_epoch();
            self.superuser = self
                .user
                .as_deref()
                .and_then(|u| db.user(u))
                .map_or(false, |u| u.superuser);
        }
        if self.superuser {
            return Ok(());
        }
        db.check_access(self.user.as_deref(), stmt)
    }

    pub fn cleanup(&mut self) {
        if self.in_txn {
            self.shared.write().rollback(self.tx);
            self.in_txn = false;
            self.shared.notify();
        }
    }

    /// Jalankan satu statement dengan aturan hak akses, kunci, dan transaksi yang tepat.
    pub fn run_stmt(&mut self, stmt: &Statement) -> Result<QueryResult, DbError> {
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.run_stmt_inner(stmt)));
        match r {
            Ok(r) => r,
            Err(_) => {
                eprintln!("[koneksi {}] PANIC saat menjalankan statement; transaksi dibatalkan", self.id);
                if self.in_txn {
                    self.shared.write().mark_failed(self.tx);
                    self.txn_failed = true;
                }
                Err(DbError::new("XX000", "kesalahan internal server; statement dibatalkan"))
            }
        }
    }

    /// Standby hanya menerima pembacaan; transaksi tulis yang tersisa dari masa
    /// primary (sebelum demosi) dibatalkan saat COMMIT.
    fn standby_guard(&mut self, stmt: &Statement) -> Result<(), DbError> {
        let ro_err = || {
            DbError::new(
                "25006",
                "server ini STANDBY (read-only); kirim penulisan ke primary",
            )
        };
        match stmt {
            Statement::Commit => {
                if self.in_txn && self.shared.read().txn_has_writes(self.tx) {
                    self.shared.write().rollback(self.tx);
                    self.in_txn = false;
                    self.txn_failed = false;
                    self.tx = self.shared.new_tx();
                    self.shared.notify();
                    return Err(ro_err());
                }
                Ok(())
            }
            Statement::Begin
            | Statement::Rollback
            | Statement::Savepoint(_)
            | Statement::ReleaseSavepoint(_)
            | Statement::RollbackTo(_)
            | Statement::Checkpoint => Ok(()),
            s if s.is_read_only() => Ok(()),
            _ => Err(ro_err()),
        }
    }

    /// axera_promote() (alias kompatibilitas: pg_promote), khusus superuser.
    fn ha_function(&mut self, stmt: &Statement) -> Option<Result<QueryResult, DbError>> {
        let Statement::Select(s) = stmt else { return None };
        let [crate::ast::SelectItem::Expr(crate::ast::Expr::Function(name, _), alias)] = s.items.as_slice() else {
            return None;
        };
        if !matches!(name.as_str(), "axera_promote" | "pg_promote") || s.from.is_some() {
            return None;
        }
        if self.user.is_some() && !self.superuser {
            return Some(Err(DbError::new("42501", "axera_promote() hanya untuk superuser")));
        }
        let col = alias.clone().unwrap_or_else(|| name.clone());
        Some(match crate::repl::promote(Duration::from_secs(10)) {
            Ok(ok) => Ok(QueryResult {
                columns: Some(vec![(col, crate::value::DataType::Bool)]),
                rows: vec![vec![Value::Bool(ok)]],
                tag: "SELECT 1".into(),
            }),
            Err(e) => Err(DbError::new("55000", e)),
        })
    }

    fn run_stmt_inner(&mut self, stmt: &Statement) -> Result<QueryResult, DbError> {
        let sh = self.shared.clone();
        crate::catalog::set_session_user(self.user.as_deref());
        if self.user.is_some() && !matches!(stmt, Statement::Begin | Statement::Commit | Statement::Rollback) {
            let db = sh.read();
            self.check_access(&db, stmt)?;
        }
        if crate::repl::is_standby() {
            self.standby_guard(stmt)?;
        }
        if let Some(r) = self.ha_function(stmt) {
            return r;
        }
        match stmt {
            Statement::Begin => {
                if !self.in_txn {
                    self.tx = sh.new_tx();
                    self.in_txn = true;
                    self.txn_failed = false;
                }
                let r = sh.write().begin(self.tx);
                Ok(r)
            }
            Statement::Commit | Statement::Rollback => {
                let r = sh.exec_write(stmt, self.tx);
                if self.in_txn {
                    self.in_txn = false;
                    self.txn_failed = false;
                    self.tx = sh.new_tx();
                    sh.notify();
                }
                r
            }
            s if s.is_read_only() => {
                let r = {
                    let db = sh.read();
                    if self.in_txn && db.transaction_failed(self.tx) {
                        Err(DbError::new(
                            "25P02",
                            "transaksi sudah gagal, perintah diabaikan sampai ROLLBACK",
                        ))
                    } else {
                        db.execute_read(s, self.tx)
                    }
                };
                if r.is_err() && self.in_txn {
                    sh.write().mark_failed(self.tx);
                    self.txn_failed = true;
                }
                r
            }
            s => loop {
                let r = sh.exec_write(s, self.tx);
                match r {
                    Err(e) if e.wait_for.is_some() => {
                        if let Err(d) = sh.wait_for(self.tx, e.wait_for.unwrap()) {
                            if self.in_txn {
                                sh.write().mark_failed(self.tx);
                                self.txn_failed = true;
                            }
                            return Err(d);
                        }
                    }
                    r => {
                        if r.is_err() && self.in_txn {
                            self.txn_failed = true;
                        }
                        if r.is_ok() && matches!(s, Statement::RollbackTo(_)) {
                            self.txn_failed = false;
                        }
                        return r;
                    }
                }
            },
        }
    }
}

/// Sembunyikan password di log query.
pub fn mask_secrets(sql: &str) -> String {
    let lower = sql.to_lowercase();
    let mut out = String::with_capacity(sql.len());
    let mut i = 0;
    while let Some(p) = lower[i..].find("password").or_else(|| lower[i..].find("identified by")) {
        let start = i + p;
        out.push_str(&sql[i..start]);
        // salin kata kunci, lalu ganti string berikutnya dengan ***
        let rest = &sql[start..];
        match rest.find('\'') {
            Some(q1) => {
                out.push_str(&rest[..q1]);
                out.push_str("'***'");
                let after = &rest[q1 + 1..];
                let mut end = after.len();
                let b = after.as_bytes();
                let mut k = 0;
                while k < b.len() {
                    if b[k] == b'\'' {
                        if k + 1 < b.len() && b[k + 1] == b'\'' {
                            k += 2;
                            continue;
                        }
                        end = k + 1;
                        break;
                    }
                    k += 1;
                }
                i = start + q1 + 1 + end;
            }
            None => {
                out.push_str(rest);
                i = sql.len();
            }
        }
        if i >= sql.len() {
            break;
        }
    }
    if i < sql.len() {
        out.push_str(&sql[i..]);
    }
    out
}

pub fn serve(addr: &str, shared: Arc<Shared>) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    eprintln!("AxeraSQL siap di {} (protokol PostgreSQL)", addr);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        std::thread::spawn(move || {
            let _ = stream.set_nodelay(true);
            let Some(_guard) = shared.acquire_conn() else {
                reject_pg(stream, "53300", "terlalu banyak koneksi");
                return;
            };
            let id = shared.new_tx();
            let mut conn = match Conn::new(stream, shared, id) {
                Ok(c) => c,
                Err(_) => return,
            };
            let _ = conn.run();
            conn.sess.cleanup();
        });
    }
    Ok(())
}

/// Kirim ErrorResponse lalu tutup (sebelum startup selesai).
fn reject_pg(mut stream: TcpStream, code: &str, msg: &str) {
    let mut b = Vec::new();
    for (k, v) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', msg)] {
        b.push(k);
        put_cstr(&mut b, v);
    }
    b.push(0);
    let mut m = Vec::new();
    put_msg(&mut m, b'E', &b);
    let _ = stream.write_all(&m);
}

// ---------------------------------------------------------------------------
// Koneksi
// ---------------------------------------------------------------------------

struct Prepared {
    stmt: Option<Statement>,
    param_types: Vec<DataType>,
}

struct Portal {
    stmt: Option<Statement>,
    result_formats: Vec<i16>,
}

struct Conn {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    sess: Session,
    peer: std::net::IpAddr,
    max_message: usize,
    statements: HashMap<String, Prepared>,
    portals: HashMap<String, Portal>,
    skip_until_sync: bool,
}

/// Pembaca isi pesan.
struct Body<'a> {
    b: &'a [u8],
    pos: usize,
}

impl<'a> Body<'a> {
    fn new(b: &'a [u8]) -> Self {
        Body { b, pos: 0 }
    }
    fn bad() -> DbError {
        DbError::new("08P01", "pesan protokol tidak valid")
    }
    fn i16(&mut self) -> Result<i16, DbError> {
        let s = self.b.get(self.pos..self.pos + 2).ok_or_else(Self::bad)?;
        self.pos += 2;
        Ok(i16::from_be_bytes([s[0], s[1]]))
    }
    fn i32(&mut self) -> Result<i32, DbError> {
        let s = self.b.get(self.pos..self.pos + 4).ok_or_else(Self::bad)?;
        self.pos += 4;
        Ok(i32::from_be_bytes([s[0], s[1], s[2], s[3]]))
    }
    fn byte(&mut self) -> Result<u8, DbError> {
        let v = *self.b.get(self.pos).ok_or_else(Self::bad)?;
        self.pos += 1;
        Ok(v)
    }
    fn bytes(&mut self, n: usize) -> Result<&'a [u8], DbError> {
        let s = self.b.get(self.pos..self.pos + n).ok_or_else(Self::bad)?;
        self.pos += n;
        Ok(s)
    }
    fn cstr(&mut self) -> Result<String, DbError> {
        let rest = &self.b[self.pos.min(self.b.len())..];
        let end = rest.iter().position(|&c| c == 0).ok_or_else(Self::bad)?;
        let s = String::from_utf8_lossy(&rest[..end]).into_owned();
        self.pos += end + 1;
        Ok(s)
    }
}

fn put_msg(out: &mut Vec<u8>, tag: u8, body: &[u8]) {
    out.push(tag);
    out.extend_from_slice(&(body.len() as i32 + 4).to_be_bytes());
    out.extend_from_slice(body);
}

fn put_cstr(b: &mut Vec<u8>, s: &str) {
    b.extend_from_slice(s.as_bytes());
    b.push(0);
}

fn fmt_at(codes: &[i16], i: usize) -> i16 {
    match codes.len() {
        0 => 0,
        1 => codes[0],
        _ => codes.get(i).copied().unwrap_or(0),
    }
}

fn row_description(cols: &[(String, DataType)], formats: &[i16]) -> Vec<u8> {
    let mut b = Vec::with_capacity(cols.len() * 32);
    b.extend_from_slice(&(cols.len() as i16).to_be_bytes());
    for (i, (name, t)) in cols.iter().enumerate() {
        put_cstr(&mut b, name);
        b.extend_from_slice(&0i32.to_be_bytes()); // table oid
        b.extend_from_slice(&0i16.to_be_bytes()); // attr number
        b.extend_from_slice(&t.pg_oid().to_be_bytes());
        b.extend_from_slice(&t.pg_len().to_be_bytes());
        b.extend_from_slice(&t.pg_typmod().to_be_bytes()); // typmod
        b.extend_from_slice(&fmt_at(formats, i).to_be_bytes());
    }
    b
}

fn encode_value(b: &mut Vec<u8>, v: &Value, t: DataType, fmt: i16) {
    if v.is_null() {
        b.extend_from_slice(&(-1i32).to_be_bytes());
        return;
    }
    let v = if v.dtype() == Some(t) {
        std::borrow::Cow::Borrowed(v)
    } else {
        std::borrow::Cow::Owned(coerce(v.clone(), t).unwrap_or_else(|_| v.clone()))
    };
    let mut put = |bytes: &[u8]| {
        b.extend_from_slice(&(bytes.len() as i32).to_be_bytes());
        b.extend_from_slice(bytes);
    };
    if fmt == 1 {
        match &*v {
            Value::Int(i) => put(&i.to_be_bytes()),
            Value::Float(f) => put(&f.to_be_bytes()),
            Value::Bool(x) => put(&[*x as u8]),
            Value::Text(s) => put(s.as_bytes()),
            Value::Decimal(d) => put(&crate::decimal::to_pg_binary(*d)),
            Value::Date(d) => put(&(d - crate::datetime::PG_EPOCH_DAYS).to_be_bytes()),
            Value::Timestamp(t) => put(
                &(t - crate::datetime::PG_EPOCH_DAYS as i64 * crate::datetime::MICROS_PER_DAY)
                    .to_be_bytes(),
            ),
            Value::Interval(iv) => {
                let mut x = Vec::with_capacity(16);
                x.extend_from_slice(&iv.micros.to_be_bytes());
                x.extend_from_slice(&(iv.days as i32).to_be_bytes());
                x.extend_from_slice(&(iv.months as i32).to_be_bytes());
                put(&x)
            }
            Value::Null => unreachable!(),
        }
    } else {
        match &*v {
            Value::Int(i) => {
                let mut buf = [0u8; 20];
                let s = fmt_i64(*i, &mut buf);
                put(s)
            }
            Value::Text(s) => put(s.as_bytes()),
            other => put(other.to_text().unwrap_or_default().as_bytes()),
        }
    }
}

/// Format i64 ke desimal tanpa alokasi (hot path saat kirim jutaan baris).
fn fmt_i64(v: i64, buf: &mut [u8; 20]) -> &[u8] {
    let mut n = v.unsigned_abs();
    let mut i = buf.len();
    loop {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
        if n == 0 {
            break;
        }
    }
    if v < 0 {
        i -= 1;
        buf[i] = b'-';
    }
    &buf[i..]
}

fn decode_param(raw: Option<&[u8]>, fmt: i16, t: DataType) -> Result<Value, DbError> {
    let Some(raw) = raw else {
        return Ok(Value::Null);
    };
    let bad = || {
        DbError::new(
            "22P02",
            format!("parameter tidak valid untuk tipe {}", t.sql_name()),
        )
    };
    if fmt == 1 {
        return Ok(match t {
            DataType::Int => match raw.len() {
                2 => Value::Int(i16::from_be_bytes([raw[0], raw[1]]) as i64),
                4 => Value::Int(i32::from_be_bytes(raw.try_into().unwrap()) as i64),
                8 => Value::Int(i64::from_be_bytes(raw.try_into().unwrap())),
                _ => return Err(bad()),
            },
            DataType::Float => match raw.len() {
                4 => Value::Float(f32::from_be_bytes(raw.try_into().unwrap()) as f64),
                8 => Value::Float(f64::from_be_bytes(raw.try_into().unwrap())),
                _ => return Err(bad()),
            },
            DataType::Bool => Value::Bool(raw.first().copied().unwrap_or(0) != 0),
            DataType::Text => Value::Text(String::from_utf8(raw.to_vec()).map_err(|_| bad())?),
            DataType::Decimal(_) => Value::Decimal(crate::decimal::from_pg_binary(raw).ok_or_else(bad)?),
            DataType::Date => match raw.len() {
                4 => Value::Date(
                    i32::from_be_bytes(raw.try_into().unwrap())
                        .checked_add(crate::datetime::PG_EPOCH_DAYS)
                        .ok_or_else(bad)?,
                ),
                _ => return Err(bad()),
            },
            DataType::Timestamp => match raw.len() {
                8 => Value::Timestamp(
                    i64::from_be_bytes(raw.try_into().unwrap())
                        .checked_add(
                            crate::datetime::PG_EPOCH_DAYS as i64 * crate::datetime::MICROS_PER_DAY,
                        )
                        .ok_or_else(bad)?,
                ),
                _ => return Err(bad()),
            },
            DataType::Interval => match raw.len() {
                16 => Value::Interval(crate::datetime::Interval {
                    micros: i64::from_be_bytes(raw[0..8].try_into().unwrap()),
                    days: i32::from_be_bytes(raw[8..12].try_into().unwrap()) as i64,
                    months: i32::from_be_bytes(raw[12..16].try_into().unwrap()) as i64,
                }),
                _ => return Err(bad()),
            },
        });
    }
    let s = String::from_utf8(raw.to_vec()).map_err(|_| bad())?;
    if t == DataType::Text {
        return Ok(Value::Text(s));
    }
    if t == DataType::Bool && s.is_empty() {
        return Ok(Value::Bool(false)); // PHP mengirim false sebagai ""
    }
    coerce(Value::Text(s), t).map_err(|m| DbError::new("22P02", m))
}

impl Conn {
    fn new(stream: TcpStream, shared: Arc<Shared>, id: u64) -> io::Result<Conn> {
        let peer = stream.peer_addr()?.ip();
        let max_message = shared.limits().max_message;
        Ok(Conn {
            reader: BufReader::with_capacity(64 * 1024, stream.try_clone()?),
            writer: BufWriter::with_capacity(64 * 1024, stream),
            sess: Session::new(shared, id),
            peer,
            max_message,
            statements: HashMap::new(),
            portals: HashMap::new(),
            skip_until_sync: false,
        })
    }

    fn read_i32(&mut self) -> io::Result<i32> {
        let mut b = [0u8; 4];
        self.reader.read_exact(&mut b)?;
        Ok(i32::from_be_bytes(b))
    }

    fn read_msg(&mut self) -> io::Result<(u8, Vec<u8>)> {
        let mut tag = [0u8; 1];
        self.reader.read_exact(&mut tag)?;
        let len = self.read_i32()?;
        if len < 4 || len as usize - 4 > self.max_message {
            let _ = self.send_error(&DbError::new(
                "54000",
                format!("pesan terlalu besar (maks {} byte, atur dengan --max-message)", self.max_message),
            ));
            let _ = self.writer.flush();
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "panjang pesan tidak valid",
            ));
        }
        let mut body = vec![0u8; len as usize - 4];
        self.reader.read_exact(&mut body)?;
        Ok((tag[0], body))
    }

    fn send(&mut self, tag: u8, body: &[u8]) -> io::Result<()> {
        let mut m = Vec::with_capacity(body.len() + 5);
        put_msg(&mut m, tag, body);
        self.writer.write_all(&m)
    }

    fn send_error(&mut self, e: &DbError) -> io::Result<()> {
        let mut b = Vec::new();
        for (k, v) in [
            (b'S', "ERROR"),
            (b'V', "ERROR"),
            (b'C', e.code),
            (b'M', e.message.as_str()),
        ] {
            b.push(k);
            put_cstr(&mut b, v);
        }
        b.push(0);
        self.send(b'E', &b)
    }

    fn ready(&mut self) -> io::Result<()> {
        let status = if !self.sess.in_txn {
            b'I'
        } else if self.sess.txn_failed {
            b'E'
        } else {
            b'T'
        };
        self.send(b'Z', &[status])?;
        self.writer.flush()
    }

    fn startup(&mut self) -> io::Result<bool> {
        let shared = self.sess.shared.clone();
        if shared.is_blocked(self.peer) {
            self.send_fatal("28000", "terlalu banyak percobaan login gagal; coba lagi nanti")?;
            return Ok(false);
        }
        let limits = shared.limits();
        let stream = self.writer.get_ref();
        let _ = stream.set_read_timeout(Some(limits.auth_timeout));
        let mut params: HashMap<String, String> = HashMap::new();
        loop {
            let len = self.read_i32()?;
            if !(8..=10_000).contains(&len) {
                return Ok(false);
            }
            let mut body = vec![0u8; len as usize - 4];
            self.reader.read_exact(&mut body)?;
            let code = i32::from_be_bytes(body[0..4].try_into().unwrap());
            match code {
                80877103 | 80877104 => {
                    // SSLRequest / GSSENCRequest -> tolak, lanjut tanpa enkripsi
                    self.writer.write_all(b"N")?;
                    self.writer.flush()?;
                }
                80877102 => return Ok(false), // CancelRequest: belum didukung
                196608 => {
                    let mut b = Body::new(&body[4..]);
                    while let Ok(k) = b.cstr() {
                        if k.is_empty() {
                            break;
                        }
                        let v = b.cstr().unwrap_or_default();
                        params.insert(k, v);
                    }
                    break;
                }
                _ => return Ok(false),
            }
        }
        let user = params.get("user").cloned().unwrap_or_default();
        let has_users = shared.read().has_users();
        if has_users {
            let mode = *shared.auth_mode.lock().unwrap_or_else(|e| e.into_inner());
            let creds = shared.read().user(&user).and_then(|u| u.creds.clone());
            let ok = match mode {
                AuthMode::Scram => self.auth_scram(&user, creds)?,
                AuthMode::Password => {
                    self.send(b'R', &3i32.to_be_bytes())?;
                    self.writer.flush()?;
                    let (tag, body) = self.read_msg()?;
                    let given = Body::new(&body).cstr().unwrap_or_default();
                    tag == b'p' && creds.map_or(false, |c| c.check_plain(&given))
                }
            };
            if !ok {
                shared.auth_failed(self.peer, &user);
                std::thread::sleep(Duration::from_millis(300));
                self.send_fatal("28P01", &format!("autentikasi password gagal untuk user \"{}\"", user))?;
                return Ok(false);
            }
            shared.auth_ok(self.peer);
            self.sess.login(Some(user));
        }
        let _ = self.writer.get_ref().set_read_timeout(None);
        self.send(b'R', &0i32.to_be_bytes())?;
        let su = self.sess.user.as_deref().map_or(true, |u| shared.read().user(u).map_or(false, |x| x.superuser));
        for (k, v) in [
            ("server_version", "16.0"),
            ("server_encoding", "UTF8"),
            ("client_encoding", "UTF8"),
            ("DateStyle", "ISO, MDY"),
            ("TimeZone", "UTC"),
            ("integer_datetimes", "on"),
            ("standard_conforming_strings", "on"),
            ("IntervalStyle", "postgres"),
            ("is_superuser", if su { "on" } else { "off" }),
            // dipakai libpq/pgx untuk target_session_attrs=read-write|standby
            ("in_hot_standby", if crate::repl::is_standby() { "on" } else { "off" }),
            ("default_transaction_read_only", if crate::repl::is_standby() { "on" } else { "off" }),
            ("application_name", ""),
        ] {
            let mut b = Vec::new();
            put_cstr(&mut b, k);
            put_cstr(&mut b, v);
            self.send(b'S', &b)?;
        }
        let mut k = Vec::new();
        k.extend_from_slice(&(self.sess.id as i32).to_be_bytes());
        k.extend_from_slice(&0i32.to_be_bytes());
        self.send(b'K', &k)?;
        self.ready()?;
        Ok(true)
    }

    fn send_fatal(&mut self, code: &str, msg: &str) -> io::Result<()> {
        let mut b = Vec::new();
        for (k, v) in [(b'S', "FATAL"), (b'V', "FATAL"), (b'C', code), (b'M', msg)] {
            b.push(k);
            put_cstr(&mut b, v);
        }
        b.push(0);
        self.send(b'E', &b)?;
        self.writer.flush()
    }

    /// Autentikasi SCRAM-SHA-256 (RFC 5802 / RFC 7677), sama seperti PostgreSQL 10+.
    fn auth_scram(&mut self, _user: &str, creds: Option<crate::auth::Credentials>) -> io::Result<bool> {
        use crate::auth::*;
        // user tidak dikenal: tetap jalankan protokol dengan kredensial palsu
        // agar penyerang tidak bisa menebak user mana yang ada.
        let known = creds.is_some();
        let creds = creds.unwrap_or_else(|| Credentials::with_salt(&hex(&random_bytes(16)), random_bytes(16), SCRAM_ITERATIONS));
        let mut b = Vec::new();
        b.extend_from_slice(&10i32.to_be_bytes());
        put_cstr(&mut b, "SCRAM-SHA-256");
        b.push(0);
        self.send(b'R', &b)?;
        self.writer.flush()?;
        // SASLInitialResponse
        let (tag, body) = self.read_msg()?;
        if tag != b'p' {
            return Ok(false);
        }
        let mut bd = Body::new(&body);
        let mech = bd.cstr().unwrap_or_default();
        let n = bd.i32().unwrap_or(-1);
        if mech != "SCRAM-SHA-256" || n < 0 {
            return Ok(false);
        }
        let Ok(first) = bd.bytes(n as usize) else { return Ok(false) };
        let first = String::from_utf8_lossy(first).into_owned();
        // gs2-header: "n,," atau "y,," (tanpa channel binding)
        let Some(bare_start) = first.match_indices(',').nth(1).map(|(i, _)| i + 1) else { return Ok(false) };
        let gs2 = &first[..bare_start];
        if !(gs2.starts_with("n,") || gs2.starts_with("y,")) {
            return Ok(false);
        }
        let bare = &first[bare_start..];
        let Some(cnonce) = bare.split(',').find_map(|p| p.strip_prefix("r=")) else { return Ok(false) };
        if cnonce.is_empty() || cnonce.len() > 256 {
            return Ok(false);
        }
        let snonce = b64_encode(&random_bytes(18));
        let nonce = format!("{}{}", cnonce, snonce);
        let server_first = format!("r={},s={},i={}", nonce, b64_encode(&creds.salt), creds.iterations);
        let mut b = Vec::new();
        b.extend_from_slice(&11i32.to_be_bytes());
        b.extend_from_slice(server_first.as_bytes());
        self.send(b'R', &b)?;
        self.writer.flush()?;
        // SASLResponse (client-final-message)
        let (tag, body) = self.read_msg()?;
        if tag != b'p' {
            return Ok(false);
        }
        let fin = String::from_utf8_lossy(&body).into_owned();
        let Some(pidx) = fin.rfind(",p=") else { return Ok(false) };
        let without_proof = &fin[..pidx];
        let proof = b64_decode(&fin[pidx + 3..]).unwrap_or_default();
        let mut cb_ok = false;
        let mut nonce_ok = false;
        for part in without_proof.split(',') {
            if let Some(c) = part.strip_prefix("c=") {
                cb_ok = b64_decode(c).map_or(false, |v| v == gs2.as_bytes());
            } else if let Some(r) = part.strip_prefix("r=") {
                nonce_ok = r == nonce;
            }
        }
        if !cb_ok || !nonce_ok || proof.len() != 32 {
            return Ok(false);
        }
        let auth_message = format!("{},{},{}", bare, server_first, without_proof);
        let client_sig = hmac_sha256(&creds.stored_key, auth_message.as_bytes());
        let client_key: Vec<u8> = proof.iter().zip(client_sig.iter()).map(|(a, b)| a ^ b).collect();
        if !known || !ct_eq(&sha256(&client_key), &creds.stored_key) {
            return Ok(false);
        }
        let server_sig = hmac_sha256(&creds.server_key, auth_message.as_bytes());
        let mut b = Vec::new();
        b.extend_from_slice(&12i32.to_be_bytes());
        b.extend_from_slice(format!("v={}", b64_encode(&server_sig)).as_bytes());
        self.send(b'R', &b)?;
        Ok(true)
    }

    fn run(&mut self) -> io::Result<()> {
        if !self.startup()? {
            return Ok(());
        }
        loop {
            let (tag, body) = self.read_msg()?;
            if self.skip_until_sync && !matches!(tag, b'S' | b'X') {
                continue;
            }
            let res = match tag {
                b'Q' => {
                    self.simple_query(&body)?;
                    continue;
                }
                b'P' => self.parse(&body),
                b'B' => self.bind(&body),
                b'D' => self.describe(&body),
                b'E' => self.execute(&body),
                b'C' => self.close(&body),
                b'S' => {
                    self.skip_until_sync = false;
                    self.ready()?;
                    continue;
                }
                b'H' => {
                    self.writer.flush()?;
                    continue;
                }
                b'X' => return Ok(()),
                _ => Err(DbError::new(
                    "08P01",
                    format!("tipe pesan '{}' tidak didukung", tag as char),
                )),
            };
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => return Err(e),
                Err(e) => {
                    self.send_error(&e)?;
                    self.skip_until_sync = true;
                }
            }
        }
    }

    fn run_stmt(&mut self, stmt: &Statement) -> Result<QueryResult, DbError> {
        if let Statement::Deallocate(name) = stmt {
            match name {
                Some(n) => {
                    self.statements.remove(n);
                }
                None => self.statements.clear(),
            }
            return Ok(QueryResult { columns: None, rows: vec![], tag: "DEALLOCATE".into() });
        }
        self.sess.run_stmt(stmt)
    }

    fn send_rows(&mut self, r: &QueryResult, formats: &[i16]) -> io::Result<()> {
        let Some(cols) = &r.columns else {
            return Ok(());
        };
        let mut buf = Vec::with_capacity(64 * 1024);
        let mut row_body = Vec::with_capacity(256);
        for row in &r.rows {
            row_body.clear();
            row_body.extend_from_slice(&(row.len() as i16).to_be_bytes());
            for (i, v) in row.iter().enumerate() {
                encode_value(&mut row_body, v, cols[i].1, fmt_at(formats, i));
            }
            put_msg(&mut buf, b'D', &row_body);
            if buf.len() > 60 * 1024 {
                self.writer.write_all(&buf)?;
                buf.clear();
            }
        }
        self.writer.write_all(&buf)
    }

    fn log(&self, kind: &str, sql: &str) {
        if self.sess.shared.log_queries.load(Ordering::Relaxed) {
            eprintln!("[koneksi {}] {}: {}", self.sess.id, kind, mask_secrets(sql.trim()));
        }
    }

    fn simple_query(&mut self, body: &[u8]) -> io::Result<()> {
        let sql = Body::new(body).cstr().unwrap_or_default();
        self.log("query", &sql);
        match compat_parse(&sql) {
            Err(e) => self.send_error(&DbError::new("42601", e))?,
            Ok(stmts) if stmts.is_empty() => self.send(b'I', &[])?,
            Ok(stmts) => {
                for s in &stmts {
                    if s.max_param() > 0 {
                        self.send_error(&DbError::new(
                            "08P01",
                            "parameter $n hanya bisa dipakai lewat prepared statement",
                        ))?;
                        break;
                    }
                    match self.run_stmt(s) {
                        Ok(r) => {
                            if let Some(cols) = &r.columns {
                                let d = row_description(cols, &[]);
                                self.send(b'T', &d)?;
                                self.send_rows(&r, &[])?;
                            }
                            let mut t = Vec::new();
                            put_cstr(&mut t, &r.tag);
                            self.send(b'C', &t)?;
                        }
                        Err(e) => {
                            self.send_error(&e)?;
                            break;
                        }
                    }
                }
            }
        }
        self.ready()
    }

    // -- Extended query protocol (prepared statement) --
    // Hasil luar: Err(DbError) = kirim error ke klien; Ok(Err(io)) = koneksi putus.

    fn parse(&mut self, body: &[u8]) -> Result<io::Result<()>, DbError> {
        let mut b = Body::new(body);
        let name = b.cstr()?;
        let sql = b.cstr()?;
        let n = b.i16()?.max(0) as usize;
        let mut oids = Vec::with_capacity(n);
        for _ in 0..n {
            oids.push(b.i32()?);
        }
        self.log("prepare", &sql);
        let mut stmts = compat_parse(&sql).map_err(|e| DbError::new("42601", e))?;
        if stmts.len() > 1 {
            return Err(DbError::new(
                "42601",
                "prepared statement hanya boleh berisi satu perintah",
            ));
        }
        let stmt = stmts.pop();
        let count = stmt.as_ref().map_or(0, |s| s.max_param()).max(oids.len());
        let mut types = match &stmt {
            Some(s) => self.sess.shared.read().infer_param_types(s, count),
            None => vec![DataType::Text; count],
        };
        for (i, oid) in oids.iter().enumerate() {
            if let Some(t) = DataType::from_oid(*oid) {
                types[i] = t;
            }
        }
        self.statements.insert(
            name,
            Prepared {
                stmt,
                param_types: types,
            },
        );
        Ok(self.send(b'1', &[]))
    }

    fn bind(&mut self, body: &[u8]) -> Result<io::Result<()>, DbError> {
        let mut b = Body::new(body);
        let portal = b.cstr()?;
        let name = b.cstr()?;
        let nf = b.i16()?.max(0) as usize;
        let mut pfmt = Vec::with_capacity(nf);
        for _ in 0..nf {
            pfmt.push(b.i16()?);
        }
        let np = b.i16()?.max(0) as usize;
        let prep = self.statements.get(&name).ok_or_else(|| {
            DbError::new(
                "26000",
                format!("prepared statement \"{}\" tidak ada", name),
            )
        })?;
        let mut values = Vec::with_capacity(np);
        for i in 0..np {
            let len = b.i32()?;
            let raw = if len < 0 {
                None
            } else {
                Some(b.bytes(len as usize)?)
            };
            let t = prep.param_types.get(i).copied().unwrap_or(DataType::Text);
            values.push(decode_param(raw, fmt_at(&pfmt, i), t)?);
        }
        let nr = b.i16()?.max(0) as usize;
        let mut result_formats = Vec::with_capacity(nr);
        for _ in 0..nr {
            result_formats.push(b.i16()?);
        }
        let stmt = match &prep.stmt {
            Some(s) => Some(
                s.bind_params(&values)
                    .map_err(|e| DbError::new("08P01", e))?,
            ),
            None => None,
        };
        self.portals.insert(
            portal,
            Portal {
                stmt,
                result_formats,
            },
        );
        Ok(self.send(b'2', &[]))
    }

    fn describe(&mut self, body: &[u8]) -> Result<io::Result<()>, DbError> {
        let mut b = Body::new(body);
        let kind = b.byte()?;
        let name = b.cstr()?;
        let (stmt, formats) = if kind == b'S' {
            let p = self.statements.get(&name).ok_or_else(|| {
                DbError::new(
                    "26000",
                    format!("prepared statement \"{}\" tidak ada", name),
                )
            })?;
            let mut d = Vec::new();
            d.extend_from_slice(&(p.param_types.len() as i16).to_be_bytes());
            for t in &p.param_types {
                d.extend_from_slice(&t.pg_oid().to_be_bytes());
            }
            let stmt = p.stmt.clone();
            if let Err(e) = self.send(b't', &d) {
                return Ok(Err(e));
            }
            (stmt, vec![])
        } else {
            let p = self
                .portals
                .get(&name)
                .ok_or_else(|| DbError::new("34000", format!("portal \"{}\" tidak ada", name)))?;
            (p.stmt.clone(), p.result_formats.clone())
        };
        let cols = match &stmt {
            Some(s) => self.sess.shared.read().describe(s)?,
            None => None,
        };
        Ok(match cols {
            Some(c) => self.send(b'T', &row_description(&c, &formats)),
            None => self.send(b'n', &[]),
        })
    }

    fn execute(&mut self, body: &[u8]) -> Result<io::Result<()>, DbError> {
        let mut b = Body::new(body);
        let name = b.cstr()?;
        let p = self
            .portals
            .get(&name)
            .ok_or_else(|| DbError::new("34000", format!("portal \"{}\" tidak ada", name)))?;
        let Some(stmt) = p.stmt.clone() else {
            return Ok(self.send(b'I', &[]));
        };
        let formats = p.result_formats.clone();
        let r = self.run_stmt(&stmt)?;
        if let Err(e) = self.send_rows(&r, &formats) {
            return Ok(Err(e));
        }
        let mut t = Vec::new();
        put_cstr(&mut t, &r.tag);
        Ok(self.send(b'C', &t))
    }

    fn close(&mut self, body: &[u8]) -> Result<io::Result<()>, DbError> {
        let mut b = Body::new(body);
        let kind = b.byte()?;
        let name = b.cstr()?;
        if kind == b'S' {
            self.statements.remove(&name);
        } else {
            self.portals.remove(&name);
        }
        Ok(self.send(b'3', &[]))
    }
}

// ---------------------------------------------------------------------------
// Kompatibilitas tool GUI (Navicat, DBeaver, pgAdmin, dll)
// ---------------------------------------------------------------------------

const CATALOG_MARKERS: &[&str] = &[
    "pg_catalog",
    "information_schema",
    "pg_namespace",
    "pg_class",
    "pg_attribute",
    "pg_type",
    "pg_database",
    "pg_roles",
    "pg_user",
    "pg_authid",
    "pg_settings",
    "pg_proc",
    "pg_index",
    "pg_constraint",
    "pg_description",
    "pg_tablespace",
    "pg_stat",
    "pg_extension",
    "pg_am",
    "pg_inherits",
    "pg_trigger",
    "pg_tables",
    "pg_views",
    "pg_sequence",
    "pg_collation",
    "pg_language",
    "pg_encoding",
    "pg_get_",
    "pg_is_",
    "has_table_privilege",
    "has_schema_privilege",
    "has_database_privilege",
    "::regclass",
    "::regtype",
    "pg_postmaster",
    "pg_available_extension",
    "shobj_description",
    "obj_description",
    "col_description",
    "pg_encoding_to_char",
    "pg_stat_replication",
    "axera_replication",
];

/// Parse SQL; query katalog yang belum didukung dijawab hasil kosong (bukan error).
pub fn compat_parse(sql: &str) -> Result<Vec<Statement>, String> {
    let lower = sql.to_lowercase();
    if CATALOG_MARKERS.iter().any(|m| lower.contains(m)) && lower.trim_start().starts_with("select")
    {
        return Ok(vec![Statement::Catalog {
            sql: sql.to_string(),
            columns: select_list_names(sql),
        }]);
    }
    parse_sql(sql)
}

/// Ambil nama kolom output dari daftar SELECT secara longgar (alias atau nama terakhir).
pub(crate) fn select_list_names(sql: &str) -> Vec<String> {
    use crate::lexer::Token;
    let tokens = crate::catalog::lenient_tokens(sql);
    let start = match tokens
        .iter()
        .position(|t| *t == Token::Ident("select".into()))
    {
        Some(i) => i + 1,
        None => return vec!["?column?".into()],
    };
    let mut items: Vec<Vec<&Token>> = vec![vec![]];
    let mut depth = 0i32;
    for t in &tokens[start..] {
        match t {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            Token::Ident(s) if depth == 0 && s == "from" => break,
            Token::Comma if depth == 0 => {
                items.push(vec![]);
                continue;
            }
            _ => {}
        }
        items.last_mut().unwrap().push(t);
    }
    items
        .iter()
        .filter(|it| !it.is_empty())
        .map(|it| {
            let it: Vec<&Token> = it
                .iter()
                .copied()
                .filter(|t| **t != Token::Ident("distinct".into()))
                .collect();
            let n = it.len();
            // alias eksplisit atau nama kolom terakhir (a.attname -> attname)
            if let Some(Token::Ident(s)) | Some(Token::QuotedIdent(s)) = it.last() {
                let prev = if n >= 2 { Some(it[n - 2]) } else { None };
                if !matches!(prev, Some(Token::DoubleColon)) {
                    return s.clone();
                }
            }
            // pemanggilan fungsi tanpa alias: nama kolom = nama fungsi
            if let Some(p) = it.iter().position(|t| **t == Token::LParen) {
                if p > 0 {
                    if let Token::Ident(f) = it[p - 1] {
                        if f != "select" {
                            return f.clone();
                        }
                    }
                }
            }
            if let Some(Token::Ident(s)) = it.first() {
                if s == "case" {
                    return "case".into();
                }
            }
            "?column?".into()
        })
        .collect()
}
