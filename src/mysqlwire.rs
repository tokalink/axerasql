//! Protokol MySQL / MariaDB (client/server protocol 4.1).
//!
//! Lapisan ini hanya menerjemahkan protokol dan dialek: eksekusi tetap
//! memakai `Session` yang sama dengan protokol PostgreSQL, jadi transaksi,
//! hak akses, dan kinerja engine identik untuk kedua jenis klien.
//!
//! Yang didukung:
//! - Handshake v10, autentikasi `mysql_native_password` dan fast-auth
//!   `caching_sha2_password` (MySQL 8/9). Tanpa TLS.
//! - COM_QUERY (multi statement), COM_STMT_PREPARE/EXECUTE/CLOSE/RESET/
//!   SEND_LONG_DATA (protokol biner), COM_PING, COM_INIT_DB, COM_FIELD_LIST,
//!   COM_SET_OPTION, COM_RESET_CONNECTION, COM_STATISTICS, COM_QUIT.
//! - Dialek: SHOW DATABASES/TABLES/COLUMNS/INDEX/CREATE TABLE/TABLE STATUS/
//!   VARIABLES/..., DESCRIBE, USE, SET (autocommit, NAMES, @var),
//!   @@variabel sistem, DATABASE(), LAST_INSERT_ID(), information_schema.

use std::collections::HashMap;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use crate::ast::{Expr, SelectItem, Statement};
use crate::auth::{random_bytes, Credentials};
use crate::catalog::DB_NAME;
use crate::engine::{Database, DbError, QueryResult};
use crate::lexer::{tokenize_dialect, Token};
use crate::parser::parse_sql_mysql;
use crate::pgwire::{mask_secrets, select_list_names, Session, Shared};
use crate::value::{coerce, DataType, Value};

pub const SERVER_VERSION: &str = "8.0.36-AxeraSQL";

// Capability flags
const CLIENT_LONG_PASSWORD: u32 = 1;
const CLIENT_FOUND_ROWS: u32 = 2;
const CLIENT_LONG_FLAG: u32 = 4;
const CLIENT_CONNECT_WITH_DB: u32 = 8;
const CLIENT_PROTOCOL_41: u32 = 512;
const CLIENT_INTERACTIVE: u32 = 1024;
const CLIENT_TRANSACTIONS: u32 = 8192;
const CLIENT_SECURE_CONNECTION: u32 = 32768;
const CLIENT_MULTI_STATEMENTS: u32 = 1 << 16;
const CLIENT_MULTI_RESULTS: u32 = 1 << 17;
const CLIENT_PS_MULTI_RESULTS: u32 = 1 << 18;
const CLIENT_PLUGIN_AUTH: u32 = 1 << 19;
const CLIENT_CONNECT_ATTRS: u32 = 1 << 20;
const CLIENT_PLUGIN_AUTH_LENENC: u32 = 1 << 21;

const SERVER_CAPS: u32 = CLIENT_LONG_PASSWORD
    | CLIENT_FOUND_ROWS
    | CLIENT_LONG_FLAG
    | CLIENT_CONNECT_WITH_DB
    | CLIENT_PROTOCOL_41
    | CLIENT_INTERACTIVE
    | CLIENT_TRANSACTIONS
    | CLIENT_SECURE_CONNECTION
    | CLIENT_MULTI_STATEMENTS
    | CLIENT_MULTI_RESULTS
    | CLIENT_PS_MULTI_RESULTS
    | CLIENT_PLUGIN_AUTH
    | CLIENT_CONNECT_ATTRS
    | CLIENT_PLUGIN_AUTH_LENENC;

// Status flags
const SERVER_STATUS_IN_TRANS: u16 = 1;
const SERVER_STATUS_AUTOCOMMIT: u16 = 2;
const SERVER_MORE_RESULTS_EXISTS: u16 = 8;

// Tipe kolom
const T_DECIMAL: u8 = 0x00;
const T_TINY: u8 = 0x01;
const T_SHORT: u8 = 0x02;
const T_LONG: u8 = 0x03;
const T_FLOAT: u8 = 0x04;
const T_DOUBLE: u8 = 0x05;
const T_NULL: u8 = 0x06;
const T_TIMESTAMP: u8 = 0x07;
const T_LONGLONG: u8 = 0x08;
const T_INT24: u8 = 0x09;
const T_DATE: u8 = 0x0a;
const T_TIME: u8 = 0x0b;
const T_DATETIME: u8 = 0x0c;
const T_YEAR: u8 = 0x0d;
const T_NEWDECIMAL: u8 = 0xf6;
const T_VAR_STRING: u8 = 0xfd;

const CHARSET_UTF8MB4: u16 = 45; // utf8mb4_general_ci
const CHARSET_BINARY: u16 = 63;

const NATIVE: &str = "mysql_native_password";
const CACHING_SHA2: &str = "caching_sha2_password";

// ---------------------------------------------------------------------------
// Variabel sistem
// ---------------------------------------------------------------------------

fn sysvars() -> Vec<(&'static str, Value)> {
    let t = |s: &str| Value::Text(s.to_string());
    vec![
        ("auto_increment_increment", Value::Int(1)),
        ("auto_increment_offset", Value::Int(1)),
        ("autocommit", Value::Int(1)),
        ("character_set_client", t("utf8mb4")),
        ("character_set_connection", t("utf8mb4")),
        ("character_set_database", t("utf8mb4")),
        ("character_set_results", t("utf8mb4")),
        ("character_set_server", t("utf8mb4")),
        ("character_set_system", t("utf8mb3")),
        ("collation_connection", t("utf8mb4_general_ci")),
        ("collation_database", t("utf8mb4_general_ci")),
        ("collation_server", t("utf8mb4_general_ci")),
        ("default_storage_engine", t("InnoDB")),
        ("default_tmp_storage_engine", t("InnoDB")),
        ("div_precision_increment", Value::Int(4)),
        ("foreign_key_checks", Value::Int(1)),
        ("have_ssl", t("DISABLED")),
        ("init_connect", t("")),
        ("interactive_timeout", Value::Int(28800)),
        ("license", t("Proprietary")),
        ("lower_case_file_system", t("OFF")),
        ("lower_case_table_names", Value::Int(1)),
        ("max_allowed_packet", Value::Int(67108864)),
        ("max_connections", Value::Int(500)),
        ("net_buffer_length", Value::Int(16384)),
        ("net_read_timeout", Value::Int(30)),
        ("net_write_timeout", Value::Int(60)),
        ("performance_schema", t("OFF")),
        ("socket", t("")),
        ("port", Value::Int(3306)),
        ("protocol_version", Value::Int(10)),
        ("query_cache_size", Value::Int(0)),
        ("query_cache_type", t("OFF")),
        ("read_only", Value::Int(crate::repl::is_standby() as i64)),
        ("super_read_only", Value::Int(crate::repl::is_standby() as i64)),
        ("sql_auto_is_null", Value::Int(0)),
        ("sql_mode", t("ONLY_FULL_GROUP_BY,STRICT_TRANS_TABLES,NO_ZERO_IN_DATE,NO_ZERO_DATE,ERROR_FOR_DIVISION_BY_ZERO,NO_ENGINE_SUBSTITUTION")),
        ("sql_safe_updates", Value::Int(0)),
        ("sql_select_limit", t("18446744073709551615")),
        ("storage_engine", t("InnoDB")),
        ("system_time_zone", t("UTC")),
        ("time_zone", t("SYSTEM")),
        ("transaction_isolation", t("READ-COMMITTED")),
        ("transaction_read_only", Value::Int(crate::repl::is_standby() as i64)),
        ("tx_isolation", t("READ-COMMITTED")),
        ("tx_read_only", Value::Int(crate::repl::is_standby() as i64)),
        ("unique_checks", Value::Int(1)),
        ("version", t(SERVER_VERSION)),
        ("version_comment", t("AxeraSQL")),
        ("version_compile_machine", t("x86_64")),
        ("version_compile_os", t(std::env::consts::OS)),
        ("wait_timeout", Value::Int(28800)),
    ]
}

/// Nilai @@variabel (dipakai juga oleh evaluator ekspresi).
pub fn sysvar(name: &str) -> Option<Value> {
    let n = name.to_lowercase();
    sysvars().into_iter().find(|(k, _)| *k == n).map(|(_, v)| v)
}

// ---------------------------------------------------------------------------
// Server
// ---------------------------------------------------------------------------

pub fn serve(addr: &str, shared: Arc<Shared>) -> io::Result<()> {
    let listener = TcpListener::bind(addr)?;
    eprintln!("AxeraSQL siap di {} (protokol MySQL/MariaDB)", addr);
    for stream in listener.incoming() {
        let Ok(stream) = stream else { continue };
        let shared = shared.clone();
        std::thread::spawn(move || {
            let _ = stream.set_nodelay(true);
            let id = shared.new_tx();
            let Some(_guard) = shared.acquire_conn() else {
                let mut c = match MyConn::new(stream, shared, id) {
                    Ok(c) => c,
                    Err(_) => return,
                };
                let _ = c.send_err(1040, "08004", "terlalu banyak koneksi");
                let _ = c.writer.flush();
                return;
            };
            let mut conn = match MyConn::new(stream, shared, id) {
                Ok(c) => c,
                Err(_) => return,
            };
            let _ = conn.run();
            conn.sess.cleanup();
        });
    }
    Ok(())
}

struct Prepared {
    stmt: Statement,
    nparams: usize,
    param_hint: Vec<DataType>,
    /// Tipe parameter dari eksekusi sebelumnya (dipakai saat new_params_bound = 0).
    types: Vec<(u8, bool)>,
    long_data: HashMap<usize, Vec<u8>>,
    columns: Option<Vec<(String, DataType)>>,
}

struct MyConn {
    reader: BufReader<TcpStream>,
    writer: BufWriter<TcpStream>,
    seq: u8,
    sess: Session,
    peer: std::net::IpAddr,
    max_message: usize,
    caps: u32,
    db: String,
    autocommit: bool,
    last_insert_id: i64,
    found_rows: i64,
    affected: i64,
    user_vars: HashMap<String, Value>,
    stmts: HashMap<u32, Prepared>,
    next_stmt: u32,
    user_name: String,
}

/// Penanda hasil yang dikirim sebagai OK packet + info tambahan.
struct Outcome {
    result: QueryResult,
    /// Hasil baris dikirim dalam format biner (prepared statement).
    affected: i64,
    insert_id: i64,
}

impl MyConn {
    fn new(stream: TcpStream, shared: Arc<Shared>, id: u64) -> io::Result<MyConn> {
        let peer = stream.peer_addr()?.ip();
        let max_message = shared.limits().max_message;
        Ok(MyConn {
            reader: BufReader::with_capacity(64 * 1024, stream.try_clone()?),
            writer: BufWriter::with_capacity(64 * 1024, stream),
            seq: 0,
            sess: Session::new(shared, id),
            peer,
            max_message,
            caps: 0,
            db: DB_NAME.to_string(),
            autocommit: true,
            last_insert_id: 0,
            found_rows: 0,
            affected: 0,
            user_vars: HashMap::new(),
            stmts: HashMap::new(),
            next_stmt: 1,
            user_name: String::new(),
        })
    }

    // ------------------------------ paket ------------------------------

    fn read_packet(&mut self) -> io::Result<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let mut h = [0u8; 4];
            self.reader.read_exact(&mut h)?;
            let len = u32::from_le_bytes([h[0], h[1], h[2], 0]) as usize;
            self.seq = h[3].wrapping_add(1);
            if out.len() + len > self.max_message {
                let _ = self.send_err(1153, "08S01", &format!(
                    "paket terlalu besar (maks {} byte, atur dengan --max-message)",
                    self.max_message
                ));
                let _ = self.writer.flush();
                return Err(io::Error::new(io::ErrorKind::InvalidData, "paket terlalu besar"));
            }
            let start = out.len();
            out.resize(start + len, 0);
            self.reader.read_exact(&mut out[start..])?;
            if len < 0xff_ffff {
                return Ok(out);
            }
        }
    }

    fn write_packet(&mut self, mut payload: &[u8]) -> io::Result<()> {
        loop {
            let n = payload.len().min(0xff_ffff);
            let h = (n as u32).to_le_bytes();
            self.writer.write_all(&[h[0], h[1], h[2], self.seq])?;
            self.seq = self.seq.wrapping_add(1);
            self.writer.write_all(&payload[..n])?;
            payload = &payload[n..];
            if n < 0xff_ffff {
                return Ok(());
            }
        }
    }

    fn status(&self, more: bool) -> u16 {
        let mut s = 0;
        if self.sess.in_txn {
            s |= SERVER_STATUS_IN_TRANS;
        }
        if self.autocommit {
            s |= SERVER_STATUS_AUTOCOMMIT;
        }
        if more {
            s |= SERVER_MORE_RESULTS_EXISTS;
        }
        s
    }

    fn send_ok(&mut self, affected: i64, insert_id: i64, more: bool) -> io::Result<()> {
        let mut b = vec![0u8];
        put_lenenc(&mut b, affected.max(0) as u64);
        put_lenenc(&mut b, insert_id.max(0) as u64);
        b.extend_from_slice(&self.status(more).to_le_bytes());
        b.extend_from_slice(&0u16.to_le_bytes());
        self.write_packet(&b)
    }

    fn send_eof(&mut self, more: bool) -> io::Result<()> {
        let mut b = vec![0xfe, 0, 0];
        b.extend_from_slice(&self.status(more).to_le_bytes());
        self.write_packet(&b)
    }

    fn send_err(&mut self, code: u16, state: &str, msg: &str) -> io::Result<()> {
        let mut b = vec![0xff];
        b.extend_from_slice(&code.to_le_bytes());
        b.push(b'#');
        let st = if state.len() == 5 { state } else { "HY000" };
        b.extend_from_slice(st.as_bytes());
        b.extend_from_slice(msg.as_bytes());
        self.write_packet(&b)
    }

    fn send_db_error(&mut self, e: &DbError) -> io::Result<()> {
        let (code, state) = map_error(e);
        self.send_err(code, state, &e.message)
    }

    // ------------------------------ handshake ------------------------------

    fn handshake(&mut self) -> io::Result<bool> {
        let shared = self.sess.shared.clone();
        self.seq = 0;
        if shared.is_blocked(self.peer) {
            self.send_err(1129, "HY000", "terlalu banyak percobaan login gagal; coba lagi nanti")?;
            self.writer.flush()?;
            return Ok(false);
        }
        let limits = shared.limits();
        let _ = self.writer.get_ref().set_read_timeout(Some(limits.auth_timeout));
        // scramble 20 byte tanpa nol (sebagian klien memperlakukan sebagai C-string)
        let scramble: Vec<u8> = random_bytes(20).into_iter().map(|b| (b % 94) + 33).collect();
        let mut p = vec![10u8];
        p.extend_from_slice(SERVER_VERSION.as_bytes());
        p.push(0);
        p.extend_from_slice(&(self.sess.id as u32).to_le_bytes());
        p.extend_from_slice(&scramble[..8]);
        p.push(0);
        p.extend_from_slice(&(SERVER_CAPS as u16).to_le_bytes());
        p.push(CHARSET_UTF8MB4 as u8);
        p.extend_from_slice(&SERVER_STATUS_AUTOCOMMIT.to_le_bytes());
        p.extend_from_slice(&((SERVER_CAPS >> 16) as u16).to_le_bytes());
        p.push(21);
        p.extend_from_slice(&[0u8; 10]);
        p.extend_from_slice(&scramble[8..]);
        p.push(0);
        p.extend_from_slice(NATIVE.as_bytes());
        p.push(0);
        self.write_packet(&p)?;
        self.writer.flush()?;

        let resp = self.read_packet()?;
        let mut r = Reader::new(&resp);
        let caps = r.u32().ok_or_else(bad_packet)?;
        if caps & CLIENT_PROTOCOL_41 == 0 {
            self.send_err(1043, "08S01", "klien harus mendukung protokol 4.1")?;
            self.writer.flush()?;
            return Ok(false);
        }
        if caps & 2048 != 0 && resp.len() <= 32 {
            // permintaan SSL: tidak didukung
            self.send_err(1043, "08S01", "SSL/TLS belum didukung; gunakan ssl-mode=DISABLED")?;
            self.writer.flush()?;
            return Ok(false);
        }
        self.caps = caps & SERVER_CAPS;
        r.u32(); // max packet
        r.u8(); // charset
        r.skip(23);
        let user = r.cstr().ok_or_else(bad_packet)?;
        let token: Vec<u8> = if caps & CLIENT_PLUGIN_AUTH_LENENC != 0 {
            let n = r.lenenc().ok_or_else(bad_packet)? as usize;
            r.bytes(n).ok_or_else(bad_packet)?.to_vec()
        } else if caps & CLIENT_SECURE_CONNECTION != 0 {
            let n = r.u8().ok_or_else(bad_packet)? as usize;
            r.bytes(n).ok_or_else(bad_packet)?.to_vec()
        } else {
            r.cstr().ok_or_else(bad_packet)?.into_bytes()
        };
        if caps & CLIENT_CONNECT_WITH_DB != 0 {
            if let Some(db) = r.cstr() {
                if !db.is_empty() {
                    self.db = db;
                }
            }
        }
        let plugin = if caps & CLIENT_PLUGIN_AUTH != 0 {
            r.cstr().unwrap_or_default()
        } else {
            NATIVE.to_string()
        };
        let plugin = if plugin.is_empty() { NATIVE.to_string() } else { plugin };

        let has_users = shared.read().has_users();
        let user = if user.is_empty() { crate::catalog::DEFAULT_ADMIN.to_string() } else { user };
        if has_users {
            let creds = shared.read().user(&user).and_then(|u| u.creds.clone());
            let ok = self.authenticate(&scramble, &plugin, token, creds.as_ref())?;
            if !ok {
                shared.auth_failed(self.peer, &user);
                std::thread::sleep(std::time::Duration::from_millis(300));
                self.send_err(
                    1045,
                    "28000",
                    &format!("Access denied for user '{}' (password salah atau user tidak ada)", user),
                )?;
                self.writer.flush()?;
                return Ok(false);
            }
            shared.auth_ok(self.peer);
            self.sess.login(Some(user.clone()));
        }
        self.user_name = user;
        let _ = self.writer.get_ref().set_read_timeout(None);
        self.send_ok(0, 0, false)?;
        self.writer.flush()?;
        Ok(true)
    }

    /// Verifikasi token; bila plugin klien lain, minta ganti ke mysql_native_password.
    fn authenticate(
        &mut self,
        scramble: &[u8],
        plugin: &str,
        token: Vec<u8>,
        creds: Option<&Credentials>,
    ) -> io::Result<bool> {
        if plugin == CACHING_SHA2 {
            if let Some(c) = creds {
                if c.sha2_hash.is_some() {
                    let ok = c.check_caching_sha2(scramble, &token);
                    if ok {
                        // fast_auth_success
                        self.write_packet(&[0x01, 0x03])?;
                    }
                    return Ok(ok);
                }
            }
        }
        let token = if plugin == NATIVE {
            token
        } else {
            // AuthSwitchRequest
            let mut p = vec![0xfe];
            p.extend_from_slice(NATIVE.as_bytes());
            p.push(0);
            p.extend_from_slice(scramble);
            p.push(0);
            self.write_packet(&p)?;
            self.writer.flush()?;
            self.read_packet()?
        };
        Ok(creds.map_or(false, |c| c.check_mysql(scramble, &token)))
    }

    // ------------------------------ loop perintah ------------------------------

    fn run(&mut self) -> io::Result<()> {
        if !self.handshake()? {
            return Ok(());
        }
        loop {
            let pkt = match self.read_packet() {
                Ok(p) => p,
                Err(e) => return Err(e),
            };
            if pkt.is_empty() {
                continue;
            }
            let cmd = pkt[0];
            let body = &pkt[1..];
            match cmd {
                0x01 => return Ok(()), // COM_QUIT
                0x02 => {
                    // COM_INIT_DB
                    let db = String::from_utf8_lossy(body).to_string();
                    self.use_db(&db);
                    self.send_ok(0, 0, false)?;
                }
                0x03 => {
                    let sql = String::from_utf8_lossy(body).to_string();
                    self.com_query(&sql)?;
                }
                0x04 => self.field_list(body)?,
                0x09 => {
                    let s = format!(
                        "Uptime: 1  Threads: {}  Questions: 0  Slow queries: 0  Opens: 0  Open tables: {}",
                        1,
                        self.sess.shared.read().all_tables().len()
                    );
                    self.write_packet(s.as_bytes())?;
                }
                0x0e => self.send_ok(0, 0, false)?, // COM_PING
                0x16 => self.stmt_prepare(body)?,
                0x17 => self.stmt_execute(body)?,
                0x18 => self.stmt_long_data(body), // tanpa balasan
                0x19 => {
                    // COM_STMT_CLOSE: tanpa balasan
                    if body.len() >= 4 {
                        let id = u32::from_le_bytes(body[..4].try_into().unwrap());
                        self.stmts.remove(&id);
                    }
                    continue;
                }
                0x1a => {
                    // COM_STMT_RESET
                    if body.len() >= 4 {
                        let id = u32::from_le_bytes(body[..4].try_into().unwrap());
                        if let Some(p) = self.stmts.get_mut(&id) {
                            p.long_data.clear();
                        }
                    }
                    self.send_ok(0, 0, false)?;
                }
                0x1b => {
                    // COM_SET_OPTION
                    if body.len() >= 2 {
                        match u16::from_le_bytes([body[0], body[1]]) {
                            0 => self.caps |= CLIENT_MULTI_STATEMENTS,
                            _ => self.caps &= !CLIENT_MULTI_STATEMENTS,
                        }
                    }
                    self.send_eof(false)?;
                }
                0x1f => {
                    // COM_RESET_CONNECTION
                    self.sess.cleanup();
                    self.stmts.clear();
                    self.user_vars.clear();
                    self.autocommit = true;
                    self.send_ok(0, 0, false)?;
                }
                0x11 => self.send_err(1047, "08S01", "COM_CHANGE_USER belum didukung; buka koneksi baru")?,
                _ => self.send_err(1047, "08S01", &format!("perintah 0x{:02x} tidak didukung", cmd))?,
            }
            if cmd == 0x18 {
                continue;
            }
            self.writer.flush()?;
        }
    }

    fn log(&self, kind: &str, sql: &str) {
        if self.sess.shared.log_queries.load(Ordering::Relaxed) {
            eprintln!("[mysql {}] {}: {}", self.sess.id, kind, mask_secrets(sql.trim()));
        }
    }

    fn use_db(&mut self, db: &str) {
        let db = db.trim().trim_matches('`');
        if !db.is_empty() {
            self.db = db.to_string();
        }
    }

    // ------------------------------ COM_QUERY ------------------------------

    fn com_query(&mut self, sql: &str) -> io::Result<()> {
        self.log("query", sql);
        let pieces: Vec<String> = if self.caps & CLIENT_MULTI_STATEMENTS != 0 {
            split_statements(sql)
        } else {
            vec![sql.trim().trim_end_matches(';').to_string()]
        };
        let pieces: Vec<String> = pieces.into_iter().filter(|p| !p.trim().is_empty()).collect();
        if pieces.is_empty() {
            return self.send_ok(0, 0, false);
        }
        let n = pieces.len();
        for (i, p) in pieces.iter().enumerate() {
            let more = i + 1 < n;
            match self.exec_text(p) {
                Ok(outs) => {
                    let m = outs.len();
                    for (j, o) in outs.into_iter().enumerate() {
                        self.send_outcome(&o, more || j + 1 < m, false)?;
                    }
                }
                Err(e) => {
                    self.send_db_error(&e)?;
                    return Ok(());
                }
            }
        }
        Ok(())
    }

    fn send_outcome(&mut self, o: &Outcome, more: bool, binary: bool) -> io::Result<()> {
        match &o.result.columns {
            None => self.send_ok(o.affected, o.insert_id, more),
            Some(cols) => {
                let mut cnt = Vec::new();
                put_lenenc(&mut cnt, cols.len() as u64);
                self.write_packet(&cnt)?;
                for (name, t) in cols {
                    let def = column_def("", name, *t);
                    self.write_packet(&def)?;
                }
                self.send_eof(false)?;
                let mut row = Vec::with_capacity(256);
                for r in &o.result.rows {
                    row.clear();
                    if binary {
                        encode_binary_row(&mut row, r, cols);
                    } else {
                        for v in r {
                            match text_value(v) {
                                None => row.push(0xfb),
                                Some(s) => put_lenenc_bytes(&mut row, s.as_bytes()),
                            }
                        }
                    }
                    self.write_packet(&row)?;
                }
                self.send_eof(more)
            }
        }
    }

    /// Jalankan satu statement teks (sudah dipisah); bisa menghasilkan >1 result.
    fn exec_text(&mut self, sql: &str) -> Result<Vec<Outcome>, DbError> {
        if let Some(r) = self.dialect(sql)? {
            return Ok(vec![r]);
        }
        let stmts = self.parse(sql)?;
        let mut out = Vec::new();
        for s in stmts {
            if s.max_param() > 0 {
                return Err(DbError::new("42000", "placeholder ? hanya untuk prepared statement"));
            }
            out.push(self.exec_stmt(s)?);
        }
        if out.is_empty() {
            out.push(ok_outcome());
        }
        Ok(out)
    }

    fn parse(&self, sql: &str) -> Result<Vec<Statement>, DbError> {
        let lower = sql.to_lowercase();
        if lower.contains("information_schema") || lower.contains("performance_schema") || lower.contains("mysql.") {
            if lower.trim_start().starts_with("select") {
                return Ok(vec![Statement::Catalog {
                    sql: sql.to_string(),
                    columns: select_list_names(sql),
                }]);
            }
        }
        parse_sql_mysql(sql).map_err(|e| DbError::new("42601", e))
    }

    /// Ganti nilai per-sesi (DATABASE(), @var, LAST_INSERT_ID(), ...).
    fn substitute(&self, stmt: &mut Statement) {
        let db = self.db.clone();
        let user = format!("{}@{}", self.user_name, self.peer);
        let id = self.sess.id as i64;
        let lid = self.last_insert_id;
        let found = self.found_rows;
        let affected = self.affected;
        let autocommit = self.autocommit;
        let vars = &self.user_vars;
        stmt.for_each_expr_mut(&mut |e| {
            if let Expr::Function(name, args) = e {
                let v = match (name.as_str(), args.as_slice()) {
                    ("database" | "schema", []) => Some(Value::Text(db.clone())),
                    ("user" | "current_user" | "session_user" | "system_user", []) => {
                        Some(Value::Text(user.clone()))
                    }
                    ("connection_id", []) => Some(Value::Int(id)),
                    ("last_insert_id", []) => Some(Value::Int(lid)),
                    ("found_rows", []) => Some(Value::Int(found)),
                    ("row_count", []) => Some(Value::Int(affected)),
                    ("__uservar", [Expr::Literal(Value::Text(n))]) => {
                        Some(vars.get(n).cloned().unwrap_or(Value::Null))
                    }
                    ("__sysvar", [Expr::Literal(Value::Text(n))]) => match n.as_str() {
                        "autocommit" => Some(Value::Int(autocommit as i64)),
                        "identity" | "last_insert_id" => Some(Value::Int(lid)),
                        _ => None,
                    },
                    _ => None,
                };
                if let Some(v) = v {
                    *e = Expr::Literal(v);
                }
            }
        });
    }

    /// Jalankan statement ter-parse dengan aturan autocommit & LAST_INSERT_ID.
    fn exec_stmt(&mut self, mut stmt: Statement) -> Result<Outcome, DbError> {
        name_columns(&mut stmt);
        self.substitute(&mut stmt);
        if let Statement::Catalog { sql, columns } = &stmt {
            let r = self.info_schema(sql, columns);
            self.found_rows = r.rows.len() as i64;
            return Ok(Outcome { result: r, affected: 0, insert_id: 0 });
        }
        let txn_ctl = matches!(
            stmt,
            Statement::Begin | Statement::Commit | Statement::Rollback | Statement::RollbackTo(_) | Statement::ReleaseSavepoint(_)
        );
        if !txn_ctl && !self.autocommit && !self.sess.in_txn {
            self.sess.run_stmt(&Statement::Begin)?;
        }
        // INSERT ke tabel AUTO_INCREMENT: ambil id lewat RETURNING internal
        let mut serial_probe = false;
        if let Statement::Insert { table, returning, .. } = &mut stmt {
            if returning.is_empty() {
                let col = self
                    .sess
                    .shared
                    .read()
                    .table(table)
                    .ok()
                    .and_then(|t| t.columns.iter().find(|c| c.auto_increment).map(|c| c.name.clone()));
                if let Some(c) = col {
                    returning.push(SelectItem::Expr(Expr::Column(c.clone()), Some(c)));
                    serial_probe = true;
                }
            }
        }
        let r = self.sess.run_stmt(&stmt)?;
        let mut affected = tag_count(&r.tag);
        let mut insert_id = 0;
        let result = if serial_probe {
            if let Some(Value::Int(v)) = r.rows.first().and_then(|row| row.first()) {
                insert_id = *v;
                self.last_insert_id = *v;
            }
            affected = r.rows.len() as i64;
            QueryResult { columns: None, rows: vec![], tag: r.tag }
        } else {
            r
        };
        if result.columns.is_some() {
            self.found_rows = result.rows.len() as i64;
            self.affected = -1;
        } else {
            self.affected = affected;
        }
        Ok(Outcome { result, affected, insert_id })
    }

    // ------------------------------ dialek ------------------------------

    /// Perintah khas MySQL yang dijawab langsung (SHOW, SET, USE, ...).
    fn dialect(&mut self, sql: &str) -> Result<Option<Outcome>, DbError> {
        let toks = tokenize_dialect(sql, true).map_err(|e| DbError::new("42601", e))?;
        let kw = |i: usize| -> String {
            match toks.get(i) {
                Some(Token::Ident(s)) => s.clone(),
                _ => String::new(),
            }
        };
        let first = kw(0);
        match first.as_str() {
            "use" => {
                let db = match toks.get(1) {
                    Some(Token::Ident(s)) | Some(Token::QuotedIdent(s)) | Some(Token::Str(s)) => s.clone(),
                    _ => return Err(DbError::new("42000", "USE butuh nama database")),
                };
                self.use_db(&db);
                Ok(Some(ok_outcome()))
            }
            "set" => self.dialect_set(sql, &toks).map(Some),
            "show" => self.dialect_show(&toks).map(Some),
            "describe" | "desc" => {
                let t = ident_at(&toks, 1).ok_or_else(|| DbError::new("42000", "DESCRIBE butuh nama tabel"))?;
                let t = last_part(&toks, 1).unwrap_or(t);
                Ok(Some(self.show_columns(&t, false, None)?))
            }
            "explain" if matches!(toks.get(1), Some(Token::Ident(_)) | Some(Token::QuotedIdent(_)))
                && !matches!(kw(1).as_str(), "select" | "insert" | "update" | "delete" | "with" | "analyze" | "format" | "extended") =>
            {
                let t = last_part(&toks, 1).unwrap_or_default();
                Ok(Some(self.show_columns(&t, false, None)?))
            }
            "lock" | "unlock" | "flush" | "analyze" | "optimize" | "check" | "repair" | "do" | "handler" => {
                if first == "analyze" || first == "optimize" || first == "check" || first == "repair" {
                    let t = last_part(&toks, 2).unwrap_or_default();
                    let r = QueryResult {
                        columns: Some(vec![
                            ("Table".into(), DataType::Text),
                            ("Op".into(), DataType::Text),
                            ("Msg_type".into(), DataType::Text),
                            ("Msg_text".into(), DataType::Text),
                        ]),
                        rows: vec![vec![
                            Value::Text(format!("{}.{}", self.db, t)),
                            Value::Text(first.clone()),
                            Value::Text("status".into()),
                            Value::Text("OK".into()),
                        ]],
                        tag: "SELECT 1".into(),
                    };
                    return Ok(Some(rows_outcome(r)));
                }
                Ok(Some(ok_outcome()))
            }
            "create" | "drop" if matches!(kw(1).as_str(), "database" | "schema") => {
                if first == "drop" {
                    return Err(DbError::new("0A000", "DROP DATABASE tidak didukung (satu database per server)"));
                }
                Ok(Some(ok_outcome()))
            }
            "kill" => Err(DbError::new("0A000", "KILL belum didukung")),
            _ => Ok(None),
        }
    }

    fn dialect_set(&mut self, sql: &str, toks: &[Token]) -> Result<Outcome, DbError> {
        // SET @a = expr, @b := expr
        if matches!(toks.get(1), Some(Token::Ident(s)) if s.starts_with('@') && !s.starts_with("@@")) {
            let body = sql.trim_start()[3..].to_string();
            for part in split_top_level(&body, ',') {
                let (name, expr) = match part.split_once(":=").or_else(|| part.split_once('=')) {
                    Some((n, e)) => (n.trim().trim_start_matches('@').to_lowercase(), e.trim().to_string()),
                    None => return Err(DbError::new("42000", "SET @var butuh '='")),
                };
                let name = name.trim_matches('`').trim_matches('\'').trim_matches('"').to_string();
                let stmts = parse_sql_mysql(&format!("SELECT {}", expr)).map_err(|e| DbError::new("42601", e))?;
                let Some(s) = stmts.into_iter().next() else { continue };
                let o = self.exec_stmt(s)?;
                let v = o.result.rows.first().and_then(|r| r.first()).cloned().unwrap_or(Value::Null);
                self.user_vars.insert(name, v);
            }
            return Ok(ok_outcome());
        }
        // autocommit
        let compact: String = sql.to_lowercase().chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(p) = compact.find("autocommit=") {
            let v = &compact[p + 11..];
            let on = v.starts_with('1') || v.starts_with("on") || v.starts_with("true");
            let off = v.starts_with('0') || v.starts_with("off") || v.starts_with("false");
            if on && !self.autocommit {
                // MySQL: mengaktifkan autocommit meng-commit transaksi berjalan
                if self.sess.in_txn {
                    self.sess.run_stmt(&Statement::Commit)?;
                }
                self.autocommit = true;
            } else if off {
                self.autocommit = false;
            }
        }
        if compact.contains("isolationlevel") && compact.contains("serializable") {
            // Jujur: engine memakai READ COMMITTED.
            return Err(DbError::new(
                "0A000",
                "isolasi SERIALIZABLE belum didukung; AxeraSQL memakai READ COMMITTED + kunci baris",
            ));
        }
        Ok(ok_outcome())
    }

    fn dialect_show(&mut self, toks: &[Token]) -> Result<Outcome, DbError> {
        let words: Vec<String> = toks
            .iter()
            .map(|t| match t {
                Token::Ident(s) => s.clone(),
                _ => String::new(),
            })
            .collect();
        let mut i = 1;
        let mut full = false;
        while matches!(words.get(i).map(|s| s.as_str()), Some("full" | "global" | "session" | "local" | "extended")) {
            if words[i] == "full" {
                full = true;
            }
            i += 1;
        }
        let what = words.get(i).cloned().unwrap_or_default();
        let like = like_pattern(toks);
        let where_vals = where_strings(toks);
        let db = self.db.clone();
        let text = |s: &str| Value::Text(s.to_string());
        let tcols = |names: &[&str]| -> Vec<(String, DataType)> {
            names.iter().map(|n| (n.to_string(), DataType::Text)).collect()
        };
        let r = match what.as_str() {
            "databases" | "schemas" => {
                let mut names = vec!["information_schema".to_string(), DB_NAME.to_string()];
                if !names.contains(&db) {
                    names.push(db.clone());
                }
                let rows = names
                    .into_iter()
                    .filter(|n| like.as_ref().map_or(true, |p| like_ci(n, p)))
                    .map(|n| vec![Value::Text(n)])
                    .collect();
                result(tcols(&["Database"]), rows)
            }
            "tables" => {
                let col = format!("Tables_in_{}", db);
                let views_only = toks_compact(toks).contains("table_type='view'");
                let no_views = toks_compact(toks).contains("table_type!='view'") || toks_compact(toks).contains("table_type='base table'");
                let dbr = self.sess.shared.read();
                let mut names: Vec<(String, bool)> = dbr.all_tables().iter().map(|t| (t.name.clone(), false)).collect();
                names.extend(dbr.view_names().into_iter().map(|v| (v, true)));
                drop(dbr);
                names.sort();
                let rows = names
                    .into_iter()
                    .filter(|(_, v)| if views_only { *v } else { !(no_views && *v) })
                    .filter(|(n, _)| like.as_ref().map_or(true, |p| like_ci(n, p)))
                    .filter(|(n, _)| where_vals.is_empty() || where_vals.iter().any(|w| w.eq_ignore_ascii_case(n)) || toks_compact(toks).contains("table_type"))
                    .map(|(n, v)| {
                        if full {
                            vec![Value::Text(n), text(if v { "VIEW" } else { "BASE TABLE" })]
                        } else {
                            vec![Value::Text(n)]
                        }
                    })
                    .collect();
                let mut cols = vec![(col, DataType::Text)];
                if full {
                    cols.push(("Table_type".into(), DataType::Text));
                }
                result(cols, rows)
            }
            "columns" | "fields" => {
                let t = from_target(toks, i + 1).ok_or_else(|| DbError::new("42000", "SHOW COLUMNS butuh FROM tabel"))?;
                return self.show_columns(&t, full, like);
            }
            "index" | "indexes" | "keys" => {
                let t = from_target(toks, i + 1).ok_or_else(|| DbError::new("42000", "SHOW INDEX butuh FROM tabel"))?;
                self.show_index(&t)?
            }
            "create" => {
                let kind = words.get(i + 1).cloned().unwrap_or_default();
                match kind.as_str() {
                    "table" | "view" if self.sess.shared.read().view_sql(&last_part(toks, i + 2).unwrap_or_default()).is_some() => {
                        let t = last_part(toks, i + 2).unwrap_or_default();
                        let q = self.sess.shared.read().view_sql(&t).unwrap_or_default();
                        result(
                            tcols(&["View", "Create View", "character_set_client", "collation_connection"]),
                            vec![vec![
                                Value::Text(t.clone()),
                                Value::Text(format!("CREATE VIEW `{}` AS {}", t, backticks(&q))),
                                text("utf8mb4"),
                                text("utf8mb4_general_ci"),
                            ]],
                        )
                    }
                    "table" => {
                        let t = last_part(toks, i + 2).unwrap_or_default();
                        let dbr = self.sess.shared.read();
                        let tb = dbr.table(&t)?;
                        let ddl = mysql_ddl(tb);
                        result(tcols(&["Table", "Create Table"]), vec![vec![Value::Text(t), Value::Text(ddl)]])
                    }
                    "database" | "schema" => {
                        let d = last_part(toks, i + 2).unwrap_or(db.clone());
                        result(
                            tcols(&["Database", "Create Database"]),
                            vec![vec![
                                Value::Text(d.clone()),
                                Value::Text(format!("CREATE DATABASE `{}` /*!40100 DEFAULT CHARACTER SET utf8mb4 */", d)),
                            ]],
                        )
                    }
                    _ => return Err(DbError::new("0A000", format!("SHOW CREATE {} belum didukung", kind.to_uppercase()))),
                }
            }
            "table" if words.get(i + 1).map(|s| s.as_str()) == Some("status") => self.table_status(like, &where_vals),
            "variables" | "status" => {
                let rows: Vec<Vec<Value>> = if what == "status" {
                    let n = self.sess.shared.read().all_tables().len() as i64;
                    vec![
                        ("Threads_connected", Value::Int(1)),
                        ("Uptime", Value::Int(1)),
                        ("Open_tables", Value::Int(n)),
                    ]
                    .into_iter()
                    .map(|(k, v)| vec![text(k), Value::Text(v.to_text().unwrap_or_default())])
                    .collect()
                } else {
                    sysvars()
                        .into_iter()
                        .map(|(k, v)| {
                            let v = if k == "autocommit" {
                                text(if self.autocommit { "ON" } else { "OFF" })
                            } else {
                                Value::Text(v.to_text().unwrap_or_default())
                            };
                            vec![text(k), v]
                        })
                        .collect()
                };
                let rows = rows
                    .into_iter()
                    .filter(|r| {
                        let k = r[0].to_text().unwrap_or_default();
                        like.as_ref().map_or(true, |p| like_ci(&k, p))
                            && (where_vals.is_empty() || where_vals.iter().any(|w| like_ci(&k, w)))
                    })
                    .collect();
                result(tcols(&["Variable_name", "Value"]), rows)
            }
            "engines" => result(
                tcols(&["Engine", "Support", "Comment", "Transactions", "XA", "Savepoints"]),
                vec![
                    ["AxeraSQL", "DEFAULT", "Engine in-memory + WAL AxeraSQL", "YES", "NO", "NO"],
                    ["InnoDB", "YES", "Alias untuk AxeraSQL", "YES", "NO", "NO"],
                ]
                .iter()
                .map(|r| r.iter().map(|s| text(s)).collect())
                .collect(),
            ),
            "warnings" | "errors" => {
                if words.get(i - 1).map(|s| s.as_str()) == Some("count") || toks_compact(toks).contains("count(*)") {
                    result(tcols(&["@@session.warning_count"]), vec![vec![text("0")]])
                } else {
                    result(tcols(&["Level", "Code", "Message"]), vec![])
                }
            }
            "count" => result(tcols(&["@@session.warning_count"]), vec![vec![text("0")]]),
            "collation" => result(
                tcols(&["Collation", "Charset", "Id", "Default", "Compiled", "Sortlen", "Pad_attribute"]),
                vec![vec![text("utf8mb4_general_ci"), text("utf8mb4"), text("45"), text("Yes"), text("Yes"), text("1"), text("PAD SPACE")]],
            ),
            "character" | "charset" => result(
                tcols(&["Charset", "Description", "Default collation", "Maxlen"]),
                vec![vec![text("utf8mb4"), text("UTF-8 Unicode"), text("utf8mb4_general_ci"), text("4")]],
            ),
            "processlist" => result(
                tcols(&["Id", "User", "Host", "db", "Command", "Time", "State", "Info"]),
                vec![vec![
                    Value::Text(self.sess.id.to_string()),
                    Value::Text(self.user_name.clone()),
                    Value::Text(self.peer.to_string()),
                    Value::Text(db),
                    text("Query"),
                    text("0"),
                    text("executing"),
                    text("SHOW PROCESSLIST"),
                ]],
            ),
            "grants" => {
                let dbr = self.sess.shared.read();
                let u = dbr.user(&self.user_name);
                let host = "%";
                let mut rows = Vec::new();
                match u {
                    None => rows.push(vec![Value::Text(format!("GRANT ALL PRIVILEGES ON *.* TO `{}`@`{}`", self.user_name, host))]),
                    Some(u) if u.superuser => rows.push(vec![Value::Text(format!(
                        "GRANT ALL PRIVILEGES ON *.* TO `{}`@`{}` WITH GRANT OPTION",
                        u.name, host
                    ))]),
                    Some(u) => {
                        rows.push(vec![Value::Text(format!("GRANT USAGE ON *.* TO `{}`@`{}`", u.name, host))]);
                        let mut g: Vec<_> = u.grants.iter().collect();
                        g.sort();
                        for (t, p) in g {
                            let target = if t.is_empty() { format!("`{}`.*", db) } else { format!("`{}`.`{}`", db, t) };
                            rows.push(vec![Value::Text(format!(
                                "GRANT {} ON {} TO `{}`@`{}`",
                                crate::ast::priv_names(*p).to_uppercase(),
                                target,
                                u.name,
                                host
                            ))]);
                        }
                    }
                }
                result(vec![(format!("Grants for {}@{}", self.user_name, host), DataType::Text)], rows)
            }
            "procedure" | "function" => result(
                tcols(&["Db", "Name", "Type", "Definer", "Modified", "Created", "Security_type", "Comment", "character_set_client", "collation_connection", "Database Collation"]),
                vec![],
            ),
            "triggers" => result(
                tcols(&["Trigger", "Event", "Table", "Statement", "Timing", "Created", "sql_mode", "Definer", "character_set_client", "collation_connection", "Database Collation"]),
                vec![],
            ),
            "events" => result(
                tcols(&["Db", "Name", "Definer", "Time zone", "Type", "Execute at", "Interval value", "Interval field", "Starts", "Ends", "Status", "Originator", "character_set_client", "collation_connection", "Database Collation"]),
                vec![],
            ),
            "plugins" => result(tcols(&["Name", "Status", "Type", "Library", "License"]), vec![
                vec![text(NATIVE), text("ACTIVE"), text("AUTHENTICATION"), Value::Null, text("Proprietary")],
                vec![text(CACHING_SHA2), text("ACTIVE"), text("AUTHENTICATION"), Value::Null, text("Proprietary")],
            ]),
            "privileges" => result(tcols(&["Privilege", "Context", "Comment"]), vec![
                vec![text("Select"), text("Tables"), text("To retrieve rows from table")],
                vec![text("Insert"), text("Tables"), text("To insert data into tables")],
                vec![text("Update"), text("Tables"), text("To update existing rows")],
                vec![text("Delete"), text("Tables"), text("To delete existing rows")],
            ]),
            "open" => result(tcols(&["Database", "Table", "In_use", "Name_locked"]), vec![]),
            "master" | "slave" | "replica" | "binary" | "replicas" => result(tcols(&["File", "Position"]), vec![]),
            "profiles" => result(tcols(&["Query_ID", "Duration", "Query"]), vec![]),
            _ => return Err(DbError::new("0A000", format!("SHOW {} belum didukung", what.to_uppercase()))),
        };
        Ok(rows_outcome(r))
    }

    fn show_columns(&self, table: &str, full: bool, like: Option<String>) -> Result<Outcome, DbError> {
        let dbr = self.sess.shared.read();
        let t = dbr.table(table)?;
        let pkc = t.primary_columns();
        let info = t.index_info();
        let uniq: Vec<String> = info.iter().filter(|i| i.2 && i.1.len() == 1).map(|i| i.1[0].clone()).collect();
        let idx: Vec<String> = info.iter().map(|i| i.1[0].clone()).collect();
        let mut rows = Vec::new();
        for c in &t.columns {
            if let Some(p) = &like {
                if !like_ci(&c.name, p) {
                    continue;
                }
            }
            let key = if pkc.contains(&c.name) {
                "PRI"
            } else if uniq.contains(&c.name) {
                "UNI"
            } else if idx.contains(&c.name) {
                "MUL"
            } else {
                ""
            };
            let null = if c.not_null || c.primary_key { "NO" } else { "YES" };
            let default = c.default.as_ref().map(|d| Value::Text(default_text(d))).unwrap_or(Value::Null);
            let extra = if c.auto_increment { "auto_increment" } else { "" };
            let ty = Value::Text(mysql_type(c.dtype));
            let collation = if c.dtype == DataType::Text { Value::Text("utf8mb4_general_ci".into()) } else { Value::Null };
            let mut row = vec![Value::Text(c.name.clone()), ty];
            if full {
                row.push(collation);
            }
            row.extend([Value::Text(null.into()), Value::Text(key.into()), default, Value::Text(extra.into())]);
            if full {
                row.push(Value::Text("select,insert,update,references".into()));
                row.push(Value::Text(String::new()));
            }
            rows.push(row);
        }
        let names: &[&str] = if full {
            &["Field", "Type", "Collation", "Null", "Key", "Default", "Extra", "Privileges", "Comment"]
        } else {
            &["Field", "Type", "Null", "Key", "Default", "Extra"]
        };
        Ok(rows_outcome(result(
            names.iter().map(|n| (n.to_string(), DataType::Text)).collect(),
            rows,
        )))
    }

    fn show_index(&self, table: &str) -> Result<QueryResult, DbError> {
        let dbr = self.sess.shared.read();
        let t = dbr.table(table)?;
        let n = t.row_count() as i64;
        let mut rows = Vec::new();
        let mk = |key: &str, col: &str, seq: usize, unique: bool, nullable: bool, kind: &str| {
            vec![
                Value::Text(table.to_string()),
                Value::Int(if unique { 0 } else { 1 }),
                Value::Text(key.to_string()),
                Value::Int(seq as i64),
                Value::Text(col.to_string()),
                Value::Text("A".into()),
                Value::Int(n),
                Value::Null,
                Value::Null,
                Value::Text(if nullable { "YES" } else { "" }.into()),
                Value::Text(kind.into()),
                Value::Text(String::new()),
                Value::Text(String::new()),
                Value::Text("YES".into()),
                Value::Null,
            ]
        };
        if let Some(pk) = t.columns.iter().find(|c| c.primary_key) {
            rows.push(mk("PRIMARY", &pk.name, 1, true, false, "HASH"));
        }
        for (name, cols, unique, primary) in t.index_info() {
            let key = if primary { "PRIMARY".to_string() } else { name };
            for (i, col) in cols.iter().enumerate() {
                let nullable = t.columns.iter().find(|c| c.name == *col).map_or(true, |c| !c.not_null);
                rows.push(mk(&key, col, i + 1, unique, nullable, "BTREE"));
            }
        }
        let names = [
            "Table", "Non_unique", "Key_name", "Seq_in_index", "Column_name", "Collation", "Cardinality",
            "Sub_part", "Packed", "Null", "Index_type", "Comment", "Index_comment", "Visible", "Expression",
        ];
        let cols = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), if matches!(i, 1 | 3 | 6) { DataType::Int } else { DataType::Text }))
            .collect();
        Ok(result(cols, rows))
    }

    fn table_status(&self, like: Option<String>, where_vals: &[String]) -> QueryResult {
        let dbr = self.sess.shared.read();
        let mut tables: Vec<_> = dbr.all_tables();
        tables.sort_by(|a, b| a.name.cmp(&b.name));
        let rows = tables
            .iter()
            .filter(|t| like.as_ref().map_or(true, |p| like_ci(&t.name, p)))
            .filter(|t| where_vals.is_empty() || where_vals.iter().any(|w| w.eq_ignore_ascii_case(&t.name)))
            .map(|t| {
                let n = t.row_count() as i64;
                let ai = if t.columns.iter().any(|c| c.auto_increment) { Value::Int(t.next_serial()) } else { Value::Null };
                vec![
                    Value::Text(t.name.clone()),
                    Value::Text("InnoDB".into()),
                    Value::Int(10),
                    Value::Text("Dynamic".into()),
                    Value::Int(n),
                    Value::Int(if n > 0 { 64 } else { 0 }),
                    Value::Int(n * 64),
                    Value::Int(0),
                    Value::Int(0),
                    Value::Int(0),
                    ai,
                    Value::Null,
                    Value::Null,
                    Value::Null,
                    Value::Text("utf8mb4_general_ci".into()),
                    Value::Null,
                    Value::Text(String::new()),
                    Value::Text(String::new()),
                ]
            })
            .collect();
        let names = [
            "Name", "Engine", "Version", "Row_format", "Rows", "Avg_row_length", "Data_length", "Max_data_length",
            "Index_length", "Data_free", "Auto_increment", "Create_time", "Update_time", "Check_time", "Collation",
            "Checksum", "Create_options", "Comment",
        ];
        let cols = names
            .iter()
            .enumerate()
            .map(|(i, n)| (n.to_string(), if matches!(i, 2 | 4..=10) { DataType::Int } else { DataType::Text }))
            .collect();
        result(cols, rows)
    }

    /// information_schema: bangun tabel sementara lalu jalankan query apa adanya.
    fn info_schema(&self, sql: &str, columns: &[String]) -> QueryResult {
        let mut m = Database::in_memory();
        {
            let dbr = self.sess.shared.read();
            build_info_schema(&mut m, &dbr, &self.db);
        }
        let stripped = strip_schema_prefix(sql);
        let run = || -> Result<QueryResult, DbError> {
            let mut stmts = parse_sql_mysql(&stripped).map_err(|e| DbError::new("42601", e))?;
            let mut s = stmts.pop().ok_or_else(|| DbError::new("42601", "query kosong"))?;
            self.substitute(&mut s);
            // MySQL 8: kolom information_schema bernama huruf besar kecuali diberi alias
            let aliases: Vec<String> = match &s {
                Statement::Select(sel) => sel
                    .items
                    .iter()
                    .filter_map(|it| match it {
                        SelectItem::Expr(_, Some(a)) => Some(a.clone()),
                        _ => None,
                    })
                    .collect(),
                _ => vec![],
            };
            let mut r = m.execute_read(&s, 0)?;
            if let Some(cols) = &mut r.columns {
                for (n, _) in cols.iter_mut() {
                    if !aliases.contains(n) {
                        *n = n.to_uppercase();
                    }
                }
            }
            Ok(r)
        };
        match run() {
            Ok(r) => r,
            Err(_) => QueryResult {
                columns: Some(columns.iter().map(|c| (c.clone(), DataType::Text)).collect()),
                rows: vec![],
                tag: "SELECT 0".into(),
            },
        }
    }

    fn field_list(&mut self, body: &[u8]) -> io::Result<()> {
        let end = body.iter().position(|b| *b == 0).unwrap_or(body.len());
        let table = String::from_utf8_lossy(&body[..end]).to_lowercase();
        let cols: Option<Vec<(String, DataType)>> = self
            .sess
            .shared
            .read()
            .table(&table)
            .ok()
            .map(|t| t.columns.iter().map(|c| (c.name.clone(), c.dtype)).collect());
        match cols {
            None => self.send_err(1146, "42S02", &format!("tabel '{}' tidak ada", table)),
            Some(cols) => {
                for (n, t) in cols {
                    let mut d = column_def(&table, &n, t);
                    d.push(0xfb); // default value: NULL
                    self.write_packet(&d)?;
                }
                self.send_eof(false)
            }
        }
    }

    // ------------------------------ prepared statement ------------------------------

    fn stmt_prepare(&mut self, body: &[u8]) -> io::Result<()> {
        let sql = String::from_utf8_lossy(body).to_string();
        self.log("prepare", &sql);
        let stmt = match self.prepare_stmt(&sql) {
            Ok(s) => s,
            Err(e) => return self.send_db_error(&e),
        };
        let id = self.next_stmt;
        self.next_stmt = self.next_stmt.wrapping_add(1).max(1);
        let nparams = stmt.nparams;
        let ncols = stmt.columns.as_ref().map_or(0, |c| c.len());
        let cols = stmt.columns.clone();
        self.stmts.insert(id, stmt);
        let mut p = vec![0u8];
        p.extend_from_slice(&id.to_le_bytes());
        p.extend_from_slice(&(ncols as u16).to_le_bytes());
        p.extend_from_slice(&(nparams as u16).to_le_bytes());
        p.push(0);
        p.extend_from_slice(&0u16.to_le_bytes());
        self.write_packet(&p)?;
        if nparams > 0 {
            for _ in 0..nparams {
                let d = column_def("", "?", DataType::Text);
                self.write_packet(&d)?;
            }
            self.send_eof(false)?;
        }
        if let Some(cols) = cols {
            for (n, t) in cols {
                let d = column_def("", &n, t);
                self.write_packet(&d)?;
            }
            self.send_eof(false)?;
        }
        Ok(())
    }

    fn prepare_stmt(&mut self, sql: &str) -> Result<Prepared, DbError> {
        // Perintah dialek (SHOW, SET, ...) disimpan sebagai teks dan dijalankan saat EXECUTE.
        let toks = tokenize_dialect(sql, true).map_err(|e| DbError::new("42601", e))?;
        let first = match toks.first() {
            Some(Token::Ident(s)) => s.clone(),
            _ => String::new(),
        };
        let is_dialect = matches!(
            first.as_str(),
            "use" | "set" | "show" | "describe" | "desc" | "lock" | "unlock" | "flush" | "kill" | "do"
        ) || (first == "explain");
        if is_dialect {
            if toks.iter().any(|t| matches!(t, Token::Param(_))) {
                return Err(DbError::new("0A000", "placeholder ? tidak didukung pada perintah ini"));
            }
            // jalankan sekali untuk mengetahui kolom hasil
            let cols = self.dialect(sql)?.and_then(|o| o.result.columns);
            return Ok(Prepared {
                stmt: Statement::Catalog { sql: format!("\u{0}dialect:{}", sql), columns: vec![] },
                nparams: 0,
                param_hint: vec![],
                types: vec![],
                long_data: HashMap::new(),
                columns: cols,
            });
        }
        let mut stmts = self.parse(sql)?;
        if stmts.len() != 1 {
            return Err(DbError::new("42000", "prepared statement harus berisi tepat satu perintah"));
        }
        let mut stmt = stmts.pop().unwrap();
        let nparams = stmt.max_param();
        let (hint, columns) = {
            let dbr = self.sess.shared.read();
            let hint = dbr.infer_param_types(&stmt, nparams);
            let cols = match &stmt {
                Statement::Catalog { sql, columns } => {
                    let _ = sql;
                    Some(columns.iter().map(|c| (c.clone(), DataType::Text)).collect())
                }
                s => {
                    let mut s2 = s.clone();
                    self.substitute(&mut s2);
                    dbr.describe(&s2).unwrap_or(None)
                }
            };
            (hint, cols)
        };
        self.substitute_noop(&mut stmt);
        Ok(Prepared { stmt, nparams, param_hint: hint, types: vec![], long_data: HashMap::new(), columns })
    }

    fn substitute_noop(&self, _s: &mut Statement) {}

    fn stmt_long_data(&mut self, body: &[u8]) {
        if body.len() < 6 {
            return;
        }
        let id = u32::from_le_bytes(body[..4].try_into().unwrap());
        let param = u16::from_le_bytes([body[4], body[5]]) as usize;
        let max = self.max_message;
        if let Some(p) = self.stmts.get_mut(&id) {
            let e = p.long_data.entry(param).or_default();
            if e.len() + body.len() - 6 <= max {
                e.extend_from_slice(&body[6..]);
            }
        }
    }

    fn stmt_execute(&mut self, body: &[u8]) -> io::Result<()> {
        match self.stmt_execute_inner(body) {
            Ok(Some((o, binary))) => self.send_outcome(&o, false, binary),
            Ok(None) => Ok(()),
            Err(e) => self.send_db_error(&e),
        }
    }

    fn stmt_execute_inner(&mut self, body: &[u8]) -> Result<Option<(Outcome, bool)>, DbError> {
        let mut r = Reader::new(body);
        let bad = || DbError::new("08S01", "paket COM_STMT_EXECUTE tidak valid");
        let id = r.u32().ok_or_else(bad)?;
        let _flags = r.u8().ok_or_else(bad)?;
        let _iter = r.u32().ok_or_else(bad)?;
        let p = self
            .stmts
            .get_mut(&id)
            .ok_or_else(|| DbError::new("HY000", format!("prepared statement {} tidak ada", id)))?;
        if let Statement::Catalog { sql, .. } = &p.stmt {
            if let Some(text) = sql.strip_prefix("\u{0}dialect:") {
                let text = text.to_string();
                let outs = self.exec_text(&text)?;
                return Ok(outs.into_iter().next().map(|o| (o, true)));
            }
        }
        let n = p.nparams;
        let mut values = Vec::with_capacity(n);
        if n > 0 {
            let bitmap = r.bytes((n + 7) / 8).ok_or_else(bad)?.to_vec();
            let bound = r.u8().ok_or_else(bad)?;
            if bound == 1 {
                let mut types = Vec::with_capacity(n);
                for _ in 0..n {
                    let t = r.u8().ok_or_else(bad)?;
                    let f = r.u8().ok_or_else(bad)?;
                    types.push((t, f & 0x80 != 0));
                }
                p.types = types;
            }
            if p.types.len() != n {
                return Err(DbError::new("HY000", "tipe parameter belum dikirim"));
            }
            for i in 0..n {
                if bitmap[i / 8] & (1 << (i % 8)) != 0 {
                    values.push(Value::Null);
                    continue;
                }
                let v = if let Some(data) = p.long_data.remove(&i) {
                    Value::Text(String::from_utf8(data).map_err(|_| DbError::new("22021", "data bukan UTF-8 yang valid"))?)
                } else {
                    let (t, unsigned) = p.types[i];
                    decode_binary_param(&mut r, t, unsigned)?
                };
                // sesuaikan teks ke tipe kolom yang ditebak (mis. id = '5')
                let v = match (&v, p.param_hint.get(i)) {
                    (Value::Text(_), Some(h)) if *h != DataType::Text => coerce(v.clone(), *h).unwrap_or(v),
                    _ => v,
                };
                values.push(v);
            }
        }
        p.long_data.clear();
        let stmt = p.stmt.bind_params(&values).map_err(|e| DbError::new("HY000", e))?;
        let o = self.exec_stmt(stmt)?;
        Ok(Some((o, true)))
    }
}

// ---------------------------------------------------------------------------
// information_schema
// ---------------------------------------------------------------------------

fn build_info_schema(m: &mut Database, db: &Database, schema: &str) {
    let ddl = "
        CREATE TABLE schemata (catalog_name text, schema_name text, default_character_set_name text, default_collation_name text, sql_path text, default_encryption text);
        CREATE TABLE tables (table_catalog text, table_schema text, table_name text, table_type text, engine text, version bigint, row_format text, table_rows bigint, avg_row_length bigint, data_length bigint, max_data_length bigint, index_length bigint, data_free bigint, auto_increment bigint, create_time timestamp, update_time timestamp, check_time timestamp, table_collation text, checksum bigint, create_options text, table_comment text);
        CREATE TABLE columns (table_catalog text, table_schema text, table_name text, column_name text, ordinal_position bigint, column_default text, is_nullable text, data_type text, character_maximum_length bigint, character_octet_length bigint, numeric_precision bigint, numeric_scale bigint, datetime_precision bigint, character_set_name text, collation_name text, column_type text, column_key text, extra text, privileges text, column_comment text, generation_expression text, srs_id bigint);
        CREATE TABLE statistics (table_catalog text, table_schema text, table_name text, non_unique bigint, index_schema text, index_name text, seq_in_index bigint, column_name text, collation text, cardinality bigint, sub_part bigint, packed text, nullable text, index_type text, comment text, index_comment text, is_visible text, expression text);
        CREATE TABLE key_column_usage (constraint_catalog text, constraint_schema text, constraint_name text, table_catalog text, table_schema text, table_name text, column_name text, ordinal_position bigint, position_in_unique_constraint bigint, referenced_table_schema text, referenced_table_name text, referenced_column_name text);
        CREATE TABLE table_constraints (constraint_catalog text, constraint_schema text, constraint_name text, table_schema text, table_name text, constraint_type text, enforced text);
        CREATE TABLE referential_constraints (constraint_catalog text, constraint_schema text, constraint_name text, unique_constraint_catalog text, unique_constraint_schema text, unique_constraint_name text, match_option text, update_rule text, delete_rule text, table_name text, referenced_table_name text);
        CREATE TABLE views (table_catalog text, table_schema text, table_name text, view_definition text, check_option text, is_updatable text, definer text, security_type text, character_set_client text, collation_connection text);
        CREATE TABLE routines (specific_name text, routine_catalog text, routine_schema text, routine_name text, routine_type text, data_type text, routine_definition text, definer text, created timestamp, last_altered timestamp, routine_comment text);
        CREATE TABLE triggers (trigger_catalog text, trigger_schema text, trigger_name text, event_manipulation text, event_object_schema text, event_object_table text, action_statement text, action_timing text, definer text);
        CREATE TABLE events (event_catalog text, event_schema text, event_name text, definer text, status text);
        CREATE TABLE parameters (specific_catalog text, specific_schema text, specific_name text, ordinal_position bigint, parameter_mode text, parameter_name text, data_type text, dtd_identifier text, routine_type text);
        CREATE TABLE partitions (table_catalog text, table_schema text, table_name text, partition_name text, table_rows bigint);
        CREATE TABLE engines (engine text, support text, comment text, transactions text, xa text, savepoints text);
        CREATE TABLE character_sets (character_set_name text, default_collate_name text, description text, maxlen bigint);
        CREATE TABLE collations (collation_name text, character_set_name text, id bigint, is_default text, is_compiled text, sortlen bigint, pad_attribute text);
        CREATE TABLE user_privileges (grantee text, table_catalog text, privilege_type text, is_grantable text);
        CREATE TABLE processlist (id bigint, user text, host text, db text, command text, time bigint, state text, info text);
        CREATE TABLE global_variables (variable_name text, variable_value text);
        CREATE TABLE session_variables (variable_name text, variable_value text);
    ";
    let _ = m.run_sql(ddl);
    let t = |s: &str| Value::Text(s.to_string());
    let s = || Value::Text(schema.to_string());
    let put = |m: &mut Database, table: &str, rows: Vec<Vec<Value>>| {
        if rows.is_empty() {
            return;
        }
        let stmt = Statement::Insert {
            table: table.into(),
            columns: None,
            rows: rows.into_iter().map(|r| r.into_iter().map(Expr::Literal).collect()).collect(),
            select: None,
            on_conflict: None,
            returning: vec![],
        };
        let _ = m.execute(&stmt, 0);
    };
    put(m, "schemata", vec![
        vec![t("def"), t("information_schema"), t("utf8mb3"), t("utf8mb3_general_ci"), Value::Null, t("NO")],
        vec![t("def"), s(), t("utf8mb4"), t("utf8mb4_general_ci"), Value::Null, t("NO")],
    ]);
    put(m, "engines", vec![
        vec![t("InnoDB"), t("DEFAULT"), t("AxeraSQL engine"), t("YES"), t("NO"), t("NO")],
    ]);
    put(m, "character_sets", vec![vec![t("utf8mb4"), t("utf8mb4_general_ci"), t("UTF-8 Unicode"), Value::Int(4)]]);
    put(m, "collations", vec![vec![t("utf8mb4_general_ci"), t("utf8mb4"), Value::Int(45), t("Yes"), t("Yes"), Value::Int(1), t("PAD SPACE")]]);
    let vars: Vec<Vec<Value>> = sysvars().into_iter().map(|(k, v)| vec![t(k), Value::Text(v.to_text().unwrap_or_default())]).collect();
    put(m, "global_variables", vars.clone());
    put(m, "session_variables", vars);

    let mut tables = db.all_tables();
    tables.sort_by(|a, b| a.name.cmp(&b.name));
    let (mut trows, mut crows, mut srows, mut krows, mut tcrows, mut rcrows) = (vec![], vec![], vec![], vec![], vec![], vec![]);
    for tb in tables {
        let n = tb.row_count() as i64;
        let ai = if tb.columns.iter().any(|c| c.auto_increment) { Value::Int(tb.next_serial()) } else { Value::Null };
        trows.push(vec![
            t("def"), s(), t(&tb.name), t("BASE TABLE"), t("InnoDB"), Value::Int(10), t("Dynamic"), Value::Int(n),
            Value::Int(if n > 0 { 64 } else { 0 }), Value::Int(n * 64), Value::Int(0), Value::Int(0), Value::Int(0), ai,
            Value::Null, Value::Null, Value::Null, t("utf8mb4_general_ci"), Value::Null, t(""), t(""),
        ]);
        let idx = tb.index_info();
        let pkc = tb.primary_columns();
        for (pos, c) in tb.columns.iter().enumerate() {
            let key = if pkc.contains(&c.name) {
                "PRI"
            } else if idx.iter().any(|i| i.2 && i.1.len() == 1 && i.1[0] == c.name) {
                "UNI"
            } else if idx.iter().any(|i| i.1[0] == c.name) {
                "MUL"
            } else {
                ""
            };
            let (dt, clen, prec, scale, dtp) = mysql_type_parts(c.dtype);
            crows.push(vec![
                t("def"), s(), t(&tb.name), t(&c.name), Value::Int(pos as i64 + 1),
                c.default.as_ref().map(|d| Value::Text(default_text(d))).unwrap_or(Value::Null),
                t(if c.not_null || c.primary_key { "NO" } else { "YES" }),
                t(dt),
                clen.map(Value::Int).unwrap_or(Value::Null),
                clen.map(|l| Value::Int(l * 4)).unwrap_or(Value::Null),
                prec.map(Value::Int).unwrap_or(Value::Null),
                scale.map(Value::Int).unwrap_or(Value::Null),
                dtp.map(Value::Int).unwrap_or(Value::Null),
                if c.dtype == DataType::Text { t("utf8mb4") } else { Value::Null },
                if c.dtype == DataType::Text { t("utf8mb4_general_ci") } else { Value::Null },
                Value::Text(mysql_type(c.dtype)),
                t(key),
                t(if c.auto_increment { "auto_increment" } else { "" }),
                t("select,insert,update,references"),
                t(""),
                t(""),
                Value::Null,
            ]);
            if c.primary_key {
                srows.push(stat_row(schema, &tb.name, "PRIMARY", &c.name, false, false, n));
                krows.push(vec![t("def"), s(), t("PRIMARY"), t("def"), s(), t(&tb.name), t(&c.name), Value::Int(1), Value::Null, Value::Null, Value::Null, Value::Null]);
                tcrows.push(vec![t("def"), s(), t("PRIMARY"), s(), t(&tb.name), t("PRIMARY KEY"), t("YES")]);
            }
            if let Some((pt, pc)) = &c.references {
                let cname = format!("{}_{}_fkey", tb.name, c.name);
                krows.push(vec![t("def"), s(), t(&cname), t("def"), s(), t(&tb.name), t(&c.name), Value::Int(1), Value::Int(1), s(), t(pt), t(pc)]);
                tcrows.push(vec![t("def"), s(), t(&cname), s(), t(&tb.name), t("FOREIGN KEY"), t("YES")]);
                rcrows.push(vec![t("def"), s(), t(&cname), t("def"), s(), t("PRIMARY"), t("NONE"), t("RESTRICT"), t("RESTRICT"), t(&tb.name), t(pt)]);
                if let Some(r) = rcrows.last_mut() {
                    r[7] = t(c.fk_actions[1].sql());
                    r[8] = t(c.fk_actions[0].sql());
                }
            }
        }
        for (name, cols, unique, primary) in idx {
            let name = if primary { "PRIMARY".to_string() } else { name };
            for (i, col) in cols.iter().enumerate() {
                let nullable = tb.columns.iter().find(|c| c.name == *col).map_or(true, |c| !c.not_null);
                let mut r = stat_row(schema, &tb.name, &name, col, !unique, nullable, n);
                r[6] = Value::Int(i as i64 + 1);
                srows.push(r);
                if unique {
                    krows.push(vec![t("def"), s(), t(&name), t("def"), s(), t(&tb.name), t(col), Value::Int(i as i64 + 1), Value::Null, Value::Null, Value::Null, Value::Null]);
                }
            }
            if unique {
                tcrows.push(vec![t("def"), s(), t(&name), s(), t(&tb.name), t(if primary { "PRIMARY KEY" } else { "UNIQUE" }), t("YES")]);
            }
        }
    }
    let mut vrows = vec![];
    for v in db.view_names() {
        trows.push(vec![
            t("def"), s(), t(&v), t("VIEW"), Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null,
            Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null, Value::Null,
            Value::Null, t("VIEW"),
        ]);
        vrows.push(vec![
            t("def"), s(), t(&v), Value::Text(backticks(&db.view_sql(&v).unwrap_or_default())), t("NONE"), t("NO"), t("root@%"),
            t("DEFINER"), t("utf8mb4"), t("utf8mb4_general_ci"),
        ]);
    }
    put(m, "views", vrows);
    put(m, "tables", trows);
    put(m, "columns", crows);
    put(m, "statistics", srows);
    put(m, "key_column_usage", krows);
    put(m, "table_constraints", tcrows);
    put(m, "referential_constraints", rcrows);
}

fn stat_row(schema: &str, table: &str, index: &str, col: &str, non_unique: bool, nullable: bool, n: i64) -> Vec<Value> {
    let t = |s: &str| Value::Text(s.to_string());
    vec![
        t("def"), t(schema), t(table), Value::Int(non_unique as i64), t(schema), t(index), Value::Int(1), t(col), t("A"),
        Value::Int(n), Value::Null, Value::Null, t(if nullable { "YES" } else { "" }),
        t(if index == "PRIMARY" { "HASH" } else { "BTREE" }), t(""), t(""), t("YES"), Value::Null,
    ]
}

/// Hapus prefix `information_schema.` / `performance_schema.` / `mysql.` di luar string.
fn strip_schema_prefix(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let b: Vec<char> = sql.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < b.len() {
        let c = b[i];
        if let Some(q) = quote {
            out.push(c);
            if c == '\\' && q != '`' && i + 1 < b.len() {
                out.push(b[i + 1]);
                i += 2;
                continue;
            }
            if c == q {
                quote = None;
            }
            i += 1;
            continue;
        }
        if c == '\'' || c == '"' {
            quote = Some(c);
            out.push(c);
            i += 1;
            continue;
        }
        let rest: String = b[i..b.len().min(i + 22)].iter().collect::<String>().to_lowercase();
        let mut skipped = false;
        for p in ["information_schema", "`information_schema`", "performance_schema", "`performance_schema`", "mysql", "`mysql`"] {
            if rest.starts_with(p) {
                let after = i + p.chars().count();
                let boundary = i == 0 || !(b[i - 1].is_alphanumeric() || b[i - 1] == '_');
                if boundary && after < b.len() && b[after] == '.' {
                    i = after + 1;
                    skipped = true;
                    break;
                }
            }
        }
        if skipped {
            continue;
        }
        out.push(c);
        i += 1;
    }
    out
}

// ---------------------------------------------------------------------------
// Helper
// ---------------------------------------------------------------------------

fn bad_packet() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "paket handshake tidak valid")
}

fn ok_outcome() -> Outcome {
    Outcome { result: QueryResult { columns: None, rows: vec![], tag: "OK".into() }, affected: 0, insert_id: 0 }
}

fn rows_outcome(r: QueryResult) -> Outcome {
    Outcome { result: r, affected: 0, insert_id: 0 }
}

fn result(cols: Vec<(String, DataType)>, rows: Vec<Vec<Value>>) -> QueryResult {
    QueryResult { columns: Some(cols), tag: format!("SELECT {}", rows.len()), rows }
}

fn tag_count(tag: &str) -> i64 {
    let mut it = tag.split_whitespace();
    let kind = it.next().unwrap_or("");
    if matches!(kind, "INSERT" | "UPDATE" | "DELETE" | "MERGE" | "COPY") {
        tag.split_whitespace().last().and_then(|n| n.parse().ok()).unwrap_or(0)
    } else {
        0
    }
}

fn map_error(e: &DbError) -> (u16, &'static str) {
    match e.code {
        "23505" => (1062, "23000"),
        "23502" => (1048, "23000"),
        "23503" => {
            if e.message.contains("dirujuk") || e.message.contains("masih") {
                (1451, "23000")
            } else {
                (1452, "23000")
            }
        }
        "23514" => (3819, "HY000"),
        "42P01" => (1146, "42S02"),
        "42P07" => (1050, "42S01"),
        "42703" => (1054, "42S22"),
        "42702" => (1052, "23000"),
        "42601" => (1064, "42000"),
        "42501" => (1142, "42000"),
        "28000" | "28P01" => (1045, "28000"),
        "40P01" => (1213, "40001"),
        "22012" => (1365, "22012"),
        "22003" => (1264, "22003"),
        "22P02" | "22007" | "22008" => (1366, "HY000"),
        "25P02" => (1105, "25000"),
        "0A000" => (1235, "42000"),
        "53300" => (1040, "08004"),
        _ => (1105, "HY000"),
    }
}

struct Reader<'a> {
    b: &'a [u8],
    p: usize,
}

impl<'a> Reader<'a> {
    fn new(b: &'a [u8]) -> Self {
        Reader { b, p: 0 }
    }
    fn bytes(&mut self, n: usize) -> Option<&'a [u8]> {
        if self.p + n > self.b.len() {
            return None;
        }
        let s = &self.b[self.p..self.p + n];
        self.p += n;
        Some(s)
    }
    fn skip(&mut self, n: usize) {
        self.p = (self.p + n).min(self.b.len());
    }
    fn u8(&mut self) -> Option<u8> {
        self.bytes(1).map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.bytes(2).map(|b| u16::from_le_bytes([b[0], b[1]]))
    }
    fn u32(&mut self) -> Option<u32> {
        self.bytes(4).map(|b| u32::from_le_bytes(b.try_into().unwrap()))
    }
    fn u64(&mut self) -> Option<u64> {
        self.bytes(8).map(|b| u64::from_le_bytes(b.try_into().unwrap()))
    }
    fn cstr(&mut self) -> Option<String> {
        let rest = &self.b[self.p.min(self.b.len())..];
        let end = rest.iter().position(|c| *c == 0)?;
        let s = String::from_utf8_lossy(&rest[..end]).to_string();
        self.p += end + 1;
        Some(s)
    }
    fn lenenc(&mut self) -> Option<u64> {
        let f = self.u8()?;
        match f {
            0xfc => self.u16().map(|v| v as u64),
            0xfd => self.bytes(3).map(|b| u32::from_le_bytes([b[0], b[1], b[2], 0]) as u64),
            0xfe => self.u64(),
            0xfb | 0xff => None,
            n => Some(n as u64),
        }
    }
}

fn put_lenenc(b: &mut Vec<u8>, n: u64) {
    if n < 251 {
        b.push(n as u8);
    } else if n < 1 << 16 {
        b.push(0xfc);
        b.extend_from_slice(&(n as u16).to_le_bytes());
    } else if n < 1 << 24 {
        b.push(0xfd);
        b.extend_from_slice(&(n as u32).to_le_bytes()[..3]);
    } else {
        b.push(0xfe);
        b.extend_from_slice(&n.to_le_bytes());
    }
}

fn put_lenenc_bytes(b: &mut Vec<u8>, s: &[u8]) {
    put_lenenc(b, s.len() as u64);
    b.extend_from_slice(s);
}

fn mysql_type_code(t: DataType) -> (u8, u32, u16, u8, u16) {
    // (tipe, panjang tampilan, charset, decimals, flags)
    const NUM: u16 = 32768;
    const BIN: u16 = 128;
    match t {
        DataType::Int => (T_LONGLONG, 20, CHARSET_BINARY, 0, NUM | BIN),
        DataType::Float => (T_DOUBLE, 22, CHARSET_BINARY, 31, NUM | BIN),
        DataType::Bool => (T_TINY, 1, CHARSET_BINARY, 0, NUM | BIN),
        DataType::Decimal(s) => {
            let d = if s == crate::decimal::FREE { 30 } else { s.min(30) };
            (T_NEWDECIMAL, 65, CHARSET_BINARY, d, NUM | BIN)
        }
        DataType::Date => (T_DATE, 10, CHARSET_BINARY, 0, BIN),
        DataType::Timestamp => (T_DATETIME, 26, CHARSET_BINARY, 0, BIN),
        DataType::Text | DataType::Interval => (T_VAR_STRING, 262140, CHARSET_UTF8MB4, 0, 0),
    }
}

fn column_def(table: &str, name: &str, t: DataType) -> Vec<u8> {
    let (ty, len, cs, dec, flags) = mysql_type_code(t);
    let mut b = Vec::with_capacity(64);
    put_lenenc_bytes(&mut b, b"def");
    put_lenenc_bytes(&mut b, b""); // schema
    put_lenenc_bytes(&mut b, table.as_bytes());
    put_lenenc_bytes(&mut b, table.as_bytes());
    put_lenenc_bytes(&mut b, name.as_bytes());
    put_lenenc_bytes(&mut b, name.as_bytes());
    b.push(0x0c);
    b.extend_from_slice(&cs.to_le_bytes());
    b.extend_from_slice(&len.to_le_bytes());
    b.push(ty);
    b.extend_from_slice(&flags.to_le_bytes());
    b.push(dec);
    b.extend_from_slice(&[0, 0]);
    b
}

fn text_value(v: &Value) -> Option<String> {
    match v {
        Value::Bool(b) => Some(if *b { "1".into() } else { "0".into() }),
        v => v.to_text(),
    }
}

fn encode_binary_row(b: &mut Vec<u8>, row: &[Value], cols: &[(String, DataType)]) {
    b.push(0);
    let nb = (row.len() + 7 + 2) / 8;
    let bm_start = b.len();
    b.resize(bm_start + nb, 0);
    for (i, v) in row.iter().enumerate() {
        let t = cols.get(i).map(|c| c.1).unwrap_or(DataType::Text);
        let v = if v.is_null() {
            Value::Null
        } else {
            match (t, v) {
                (DataType::Text | DataType::Interval, _) => v.clone(),
                _ => coerce(v.clone(), t).unwrap_or(Value::Null),
            }
        };
        if v.is_null() {
            let bit = i + 2;
            b[bm_start + bit / 8] |= 1 << (bit % 8);
            continue;
        }
        match (t, &v) {
            (DataType::Int, Value::Int(n)) => b.extend_from_slice(&n.to_le_bytes()),
            (DataType::Float, Value::Float(f)) => b.extend_from_slice(&f.to_le_bytes()),
            (DataType::Bool, Value::Bool(x)) => b.push(*x as u8),
            (DataType::Date, Value::Date(d)) => {
                let (y, m, dd) = crate::datetime::civil_from_days(*d as i64);
                b.push(4);
                b.extend_from_slice(&(y.clamp(0, 9999) as u16).to_le_bytes());
                b.push(m as u8);
                b.push(dd as u8);
            }
            (DataType::Timestamp, Value::Timestamp(us)) => {
                let days = us.div_euclid(crate::datetime::MICROS_PER_DAY);
                let rem = us.rem_euclid(crate::datetime::MICROS_PER_DAY);
                let (y, m, d) = crate::datetime::civil_from_days(days);
                let secs = rem / 1_000_000;
                let micros = (rem % 1_000_000) as u32;
                b.push(11);
                b.extend_from_slice(&(y.clamp(0, 9999) as u16).to_le_bytes());
                b.push(m as u8);
                b.push(d as u8);
                b.push((secs / 3600) as u8);
                b.push(((secs / 60) % 60) as u8);
                b.push((secs % 60) as u8);
                b.extend_from_slice(&micros.to_le_bytes());
            }
            (_, v) => put_lenenc_bytes(b, text_value(v).unwrap_or_default().as_bytes()),
        }
    }
}

fn decode_binary_param(r: &mut Reader, t: u8, unsigned: bool) -> Result<Value, DbError> {
    let bad = || DbError::new("08S01", "nilai parameter tidak valid");
    Ok(match t {
        T_NULL => Value::Null,
        T_TINY => {
            let v = r.u8().ok_or_else(bad)?;
            Value::Int(if unsigned { v as i64 } else { v as i8 as i64 })
        }
        T_SHORT | T_YEAR => {
            let v = r.u16().ok_or_else(bad)?;
            Value::Int(if unsigned { v as i64 } else { v as i16 as i64 })
        }
        T_LONG | T_INT24 => {
            let v = r.u32().ok_or_else(bad)?;
            Value::Int(if unsigned { v as i64 } else { v as i32 as i64 })
        }
        T_LONGLONG => {
            let v = r.u64().ok_or_else(bad)?;
            if unsigned && v > i64::MAX as u64 {
                Value::Decimal(crate::decimal::Dec::parse(&v.to_string()).ok_or_else(bad)?)
            } else {
                Value::Int(v as i64)
            }
        }
        T_FLOAT => Value::Float(f32::from_le_bytes(r.bytes(4).ok_or_else(bad)?.try_into().unwrap()) as f64),
        T_DOUBLE => Value::Float(f64::from_le_bytes(r.bytes(8).ok_or_else(bad)?.try_into().unwrap())),
        T_DATE | T_DATETIME | T_TIMESTAMP => {
            let n = r.u8().ok_or_else(bad)? as usize;
            let d = r.bytes(n).ok_or_else(bad)?;
            if n == 0 {
                return Ok(Value::Null);
            }
            if n < 4 {
                return Err(bad());
            }
            let y = u16::from_le_bytes([d[0], d[1]]) as i64;
            let days = crate::datetime::days_from_civil(y, d[2] as u32, d[3] as u32);
            if t == T_DATE {
                Value::Date(days as i32)
            } else {
                let (h, mi, s) = if n >= 7 { (d[4] as i64, d[5] as i64, d[6] as i64) } else { (0, 0, 0) };
                let us = if n >= 11 { u32::from_le_bytes(d[7..11].try_into().unwrap()) as i64 } else { 0 };
                Value::Timestamp(days * crate::datetime::MICROS_PER_DAY + (h * 3600 + mi * 60 + s) * 1_000_000 + us)
            }
        }
        T_TIME => {
            let n = r.u8().ok_or_else(bad)? as usize;
            let d = r.bytes(n).ok_or_else(bad)?;
            if n == 0 {
                Value::Text("00:00:00".into())
            } else if n >= 8 {
                let neg = d[0] == 1;
                let days = u32::from_le_bytes(d[1..5].try_into().unwrap()) as i64;
                let h = days * 24 + d[5] as i64;
                Value::Text(format!("{}{:02}:{:02}:{:02}", if neg { "-" } else { "" }, h, d[6], d[7]))
            } else {
                return Err(bad());
            }
        }
        T_DECIMAL | T_NEWDECIMAL => {
            let n = r.lenenc().ok_or_else(bad)? as usize;
            let s = std::str::from_utf8(r.bytes(n).ok_or_else(bad)?).map_err(|_| bad())?;
            Value::Decimal(crate::decimal::Dec::parse(s.trim()).ok_or_else(|| DbError::new("22P02", "angka desimal tidak valid"))?)
        }
        _ => {
            // string, blob, json, enum, set, bit
            let n = r.lenenc().ok_or_else(bad)? as usize;
            let raw = r.bytes(n).ok_or_else(bad)?;
            Value::Text(String::from_utf8(raw.to_vec()).map_err(|_| DbError::new("22021", "data bukan UTF-8 yang valid"))?)
        }
    })
}

/// Tipe kolom bergaya MySQL untuk SHOW COLUMNS / information_schema.
fn mysql_type(t: DataType) -> String {
    match t {
        DataType::Int => "bigint".into(),
        DataType::Float => "double".into(),
        DataType::Text => "text".into(),
        DataType::Bool => "tinyint(1)".into(),
        DataType::Decimal(s) if s == crate::decimal::FREE => "decimal(65,30)".into(),
        DataType::Decimal(s) => format!("decimal(38,{})", s),
        DataType::Date => "date".into(),
        DataType::Timestamp => "datetime(6)".into(),
        DataType::Interval => "varchar(64)".into(),
    }
}

/// (data_type, char len, numeric precision, numeric scale, datetime precision)
fn mysql_type_parts(t: DataType) -> (&'static str, Option<i64>, Option<i64>, Option<i64>, Option<i64>) {
    match t {
        DataType::Int => ("bigint", None, Some(19), Some(0), None),
        DataType::Float => ("double", None, Some(22), None, None),
        DataType::Text => ("text", Some(65535), None, None, None),
        DataType::Bool => ("tinyint", None, Some(3), Some(0), None),
        DataType::Decimal(s) => ("decimal", None, Some(38), Some(if s == crate::decimal::FREE { 30 } else { s as i64 }), None),
        DataType::Date => ("date", None, None, None, None),
        DataType::Timestamp => ("datetime", None, None, None, Some(6)),
        DataType::Interval => ("varchar", Some(64), None, None, None),
    }
}

/// Nama kolom hasil gaya MySQL: teks ekspresinya (mis. `@@version`, `1+1`).
fn name_columns(stmt: &mut Statement) {
    if let Statement::Select(sel) = stmt {
        for it in &mut sel.items {
            if let SelectItem::Expr(e, alias @ None) = it {
                if !matches!(e, Expr::Column(_)) {
                    *alias = Some(mysql_name(e));
                }
            }
        }
    }
}

fn mysql_name(e: &Expr) -> String {
    match e {
        Expr::Function(n, a) if n == "__sysvar" => match a.first() {
            Some(Expr::Literal(Value::Text(v))) => format!("@@{}", v),
            _ => "@@".into(),
        },
        Expr::Function(n, a) if n == "__uservar" => match a.first() {
            Some(Expr::Literal(Value::Text(v))) => format!("@{}", v),
            _ => "@".into(),
        },
        Expr::Literal(v) => v.to_text().unwrap_or_else(|| "NULL".into()),
        Expr::CountStar => "COUNT(*)".into(),
        e => e.to_string(),
    }
}

fn default_text(e: &Expr) -> String {
    match e {
        Expr::Literal(v) => v.to_text().unwrap_or_else(|| "NULL".into()),
        e => e.to_string(),
    }
}

/// SHOW CREATE TABLE gaya MySQL.
fn mysql_ddl(t: &crate::engine::Table) -> String {
    let mut lines = Vec::new();
    for c in &t.columns {
        let mut l = format!("  `{}` {}", c.name, mysql_type(c.dtype));
        if c.not_null || c.primary_key {
            l.push_str(" NOT NULL");
        }
        if c.auto_increment {
            l.push_str(" AUTO_INCREMENT");
        }
        if let Some(d) = &c.default {
            match d {
                Expr::Literal(Value::Text(s)) => l.push_str(&format!(" DEFAULT '{}'", s.replace('\'', "''"))),
                Expr::Literal(v) => l.push_str(&format!(" DEFAULT {}", v.to_text().unwrap_or_else(|| "NULL".into()))),
                e => l.push_str(&format!(" DEFAULT ({})", e)),
            }
        }
        lines.push(l);
    }
    if let Some(pk) = t.columns.iter().find(|c| c.primary_key) {
        lines.push(format!("  PRIMARY KEY (`{}`)", pk.name));
    }
    for (name, cols, unique, primary) in t.index_info() {
        let cols = cols.iter().map(|c| format!("`{}`", c)).collect::<Vec<_>>().join(",");
        if primary {
            lines.push(format!("  PRIMARY KEY ({})", cols));
        } else {
            lines.push(format!("  {}KEY `{}` ({})", if unique { "UNIQUE " } else { "" }, name, cols));
        }
    }
    for c in &t.columns {
        if let Some((pt, pc)) = &c.references {
            lines.push(format!(
                "  CONSTRAINT `{}_{}_fkey` FOREIGN KEY (`{}`) REFERENCES `{}` (`{}`){}",
                t.name, c.name, c.name, pt, pc, crate::ast::fk_actions_sql(&c.fk_actions)
            ));
        }
    }
    // CHECK constraint diambil dari DDL internal
    let internal = t.ddl();
    for part in internal.split("CONSTRAINT ").skip(1) {
        if let Some(chk) = part.find(" CHECK ") {
            let name = part[..chk].trim().trim_matches('"');
            let body = part[chk + 7..].trim_end_matches(|c: char| c == ')' || c == ',' || c.is_whitespace());
            lines.push(format!("  CONSTRAINT `{}` CHECK {})", name, body));
        }
    }
    let ai = if t.columns.iter().any(|c| c.auto_increment) {
        format!(" AUTO_INCREMENT={}", t.next_serial())
    } else {
        String::new()
    };
    format!(
        "CREATE TABLE `{}` (\n{}\n) ENGINE=InnoDB{} DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_general_ci",
        t.name,
        lines.join(",\n"),
        ai
    )
}

/// Ganti "ident" gaya PostgreSQL menjadi `ident` gaya MySQL (di luar string '...').
fn backticks(sql: &str) -> String {
    let mut out = String::with_capacity(sql.len());
    let mut in_str = false;
    for c in sql.chars() {
        match c {
            '\'' => {
                in_str = !in_str;
                out.push(c);
            }
            '"' if !in_str => out.push('`'),
            c => out.push(c),
        }
    }
    out
}

fn like_ci(s: &str, pat: &str) -> bool {
    crate::expr::like_match(&s.to_lowercase(), &pat.to_lowercase())
}

/// Pola setelah LIKE (string pertama sesudahnya).
fn like_pattern(toks: &[Token]) -> Option<String> {
    let p = toks.iter().position(|t| matches!(t, Token::Ident(s) if s == "like"))?;
    match toks.get(p + 1) {
        Some(Token::Str(s)) => Some(s.clone()),
        _ => None,
    }
}

/// String literal di klausa WHERE (penyaring kasar untuk SHOW ... WHERE).
fn where_strings(toks: &[Token]) -> Vec<String> {
    let Some(p) = toks.iter().position(|t| matches!(t, Token::Ident(s) if s == "where")) else {
        return vec![];
    };
    toks[p..]
        .iter()
        .filter_map(|t| match t {
            Token::Str(s) => Some(s.clone()),
            _ => None,
        })
        .filter(|s| !s.eq_ignore_ascii_case("view") && !s.eq_ignore_ascii_case("base table"))
        .collect()
}

fn toks_compact(toks: &[Token]) -> String {
    let mut s = String::new();
    for t in toks {
        match t {
            Token::Ident(x) | Token::QuotedIdent(x) => s.push_str(x),
            Token::Str(x) => {
                s.push('\'');
                s.push_str(&x.to_lowercase());
                s.push('\'');
            }
            Token::Eq => s.push('='),
            Token::Neq => s.push_str("!="),
            Token::LParen => s.push('('),
            Token::RParen => s.push(')'),
            Token::Star => s.push('*'),
            _ => s.push(' '),
        }
    }
    s
}

fn ident_at(toks: &[Token], i: usize) -> Option<String> {
    match toks.get(i) {
        Some(Token::Ident(s)) | Some(Token::QuotedIdent(s)) => Some(s.to_lowercase()),
        Some(Token::Str(s)) => Some(s.to_lowercase()),
        _ => None,
    }
}

/// Nama di posisi i, mengikuti bentuk db.tabel (ambil bagian terakhir).
fn last_part(toks: &[Token], i: usize) -> Option<String> {
    let mut name = ident_at(toks, i)?;
    let mut j = i + 1;
    while matches!(toks.get(j), Some(Token::Dot)) {
        if let Some(n) = ident_at(toks, j + 1) {
            name = n;
        }
        j += 2;
    }
    Some(name)
}

/// Tabel sesudah FROM/IN pertama (SHOW COLUMNS FROM t [FROM db]).
fn from_target(toks: &[Token], start: usize) -> Option<String> {
    let p = (start..toks.len()).find(|&k| matches!(&toks[k], Token::Ident(s) if s == "from" || s == "in"))?;
    last_part(toks, p + 1)
}

/// Pisah teks SQL per `;` di luar string/komentar.
fn split_statements(sql: &str) -> Vec<String> {
    split_top_level(sql, ';')
}

fn split_top_level(sql: &str, sep: char) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let chars: Vec<char> = sql.chars().collect();
    let mut i = 0;
    let mut depth = 0i32;
    while i < chars.len() {
        let c = chars[i];
        match c {
            '\'' | '"' | '`' => {
                cur.push(c);
                i += 1;
                while i < chars.len() {
                    let d = chars[i];
                    cur.push(d);
                    i += 1;
                    if d == '\\' && c != '`' && i < chars.len() {
                        cur.push(chars[i]);
                        i += 1;
                        continue;
                    }
                    if d == c {
                        break;
                    }
                }
                continue;
            }
            '-' if chars.get(i + 1) == Some(&'-') => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '#' => {
                while i < chars.len() && chars[i] != '\n' {
                    i += 1;
                }
                continue;
            }
            '/' if chars.get(i + 1) == Some(&'*') => {
                // komentar versi MySQL /*!40101 ... */ dipertahankan isinya
                let versioned = chars.get(i + 2) == Some(&'!');
                let start = i + 2;
                let mut j = start;
                while j + 1 < chars.len() && !(chars[j] == '*' && chars[j + 1] == '/') {
                    j += 1;
                }
                if versioned {
                    let inner: String = chars[start + 1..j.min(chars.len())].iter().collect();
                    let inner = inner.trim_start_matches(|c: char| c.is_ascii_digit());
                    cur.push(' ');
                    cur.push_str(inner);
                    cur.push(' ');
                }
                i = j + 2;
                continue;
            }
            '(' => depth += 1,
            ')' => depth -= 1,
            _ => {}
        }
        if c == sep && depth <= 0 {
            out.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
        i += 1;
    }
    if !cur.trim().is_empty() {
        out.push(cur);
    }
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split() {
        let v = split_statements("SELECT 'a;b'; SELECT 2 -- x;\n; /*!40101 SET NAMES utf8 */;");
        assert_eq!(v, vec!["SELECT 'a;b'", "SELECT 2", "SET NAMES utf8"]);
        assert_eq!(strip_schema_prefix("select * from information_schema.TABLES where x='information_schema.y'"),
            "select * from TABLES where x='information_schema.y'");
        assert_eq!(tag_count("INSERT 0 5"), 5);
        assert_eq!(tag_count("UPDATE 3"), 3);
        assert_eq!(tag_count("SELECT 3"), 0);
    }
}
