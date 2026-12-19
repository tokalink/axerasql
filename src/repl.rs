//! High availability: replikasi primary -> standby, replikasi sinkron, dan failover.
//!
//! Ringkasan desain
//! - Setiap COMMIT di primary diberi nomor urut replikasi (LSN) dan dikirim ke
//!   semua standby sebagai record WAL yang sama persis (perubahan per baris).
//! - Standby baru (atau yang tertinggal jauh) menerima snapshot penuh lebih dulu,
//!   lalu streaming. Standby menulis record ke WAL-nya sendiri (tahan restart),
//!   menerapkannya, lalu mengirim ACK.
//! - Replikasi sinkron (`--sync-replicas N`): COMMIT baru dibalas ke klien setelah
//!   N standby menyimpan record-nya, jadi failover tidak kehilangan transaksi.
//! - Failover: `SELECT axera_promote()` di standby, atau otomatis
//!   (`--failover-after detik`). Setiap promosi menaikkan "term" (disimpan di
//!   file `axerasql.ha`); node yang term-nya lebih rendah otomatis turun menjadi
//!   standby (fencing, mencegah dua primary / split-brain).
//! - Kanal replikasi diautentikasi dua arah dengan kunci bersama (HMAC-SHA-256)
//!   dan dienkripsi ChaCha20 + MAC per frame, tanpa dependensi luar.

use crate::auth::{ct_eq, hmac_sha256, pbkdf2_sha256, random_bytes};
use crate::engine::{Database, RowidMaps};
use crate::pgwire::Shared;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

// ---------------------------------------------------------------------------
// Peran node (global, dibaca di banyak tempat: sesi, katalog, fungsi SQL)
// ---------------------------------------------------------------------------

const ROLE_PRIMARY: u8 = 0;
const ROLE_STANDBY: u8 = 1;

static ROLE: AtomicU8 = AtomicU8::new(ROLE_PRIMARY);
static TERM: AtomicU64 = AtomicU64::new(0);
static PROMOTE: AtomicBool = AtomicBool::new(false);
static HUB: OnceLock<Arc<ReplHub>> = OnceLock::new();

/// true bila node ini standby (read-only).
pub fn is_standby() -> bool {
    ROLE.load(Ordering::Acquire) == ROLE_STANDBY
}

pub fn term() -> u64 {
    TERM.load(Ordering::Acquire)
}

pub fn role_name() -> &'static str {
    if is_standby() {
        "standby"
    } else {
        "primary"
    }
}

/// Hub replikasi (None bila HA tidak diaktifkan).
pub fn hub() -> Option<&'static Arc<ReplHub>> {
    HUB.get()
}

/// Minta standby ini menjadi primary; tunggu sampai selesai (maks. `wait`).
pub fn promote(wait: Duration) -> Result<bool, String> {
    if hub().is_none() {
        return Err("HA tidak aktif (jalankan dengan --repl-port)".into());
    }
    if !is_standby() {
        return Ok(false);
    }
    PROMOTE.store(true, Ordering::Release);
    let t = Instant::now();
    while is_standby() && t.elapsed() < wait {
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(!is_standby())
}

// ---------------------------------------------------------------------------
// ChaCha20 (RFC 8439)
// ---------------------------------------------------------------------------

fn quarter(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

fn chacha_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut st = [0u32; 16];
    st[0] = 0x6170_7865;
    st[1] = 0x3320_646e;
    st[2] = 0x7962_2d32;
    st[3] = 0x6b20_6574;
    for i in 0..8 {
        st[4 + i] = u32::from_le_bytes(key[i * 4..i * 4 + 4].try_into().unwrap());
    }
    st[12] = counter;
    for i in 0..3 {
        st[13 + i] = u32::from_le_bytes(nonce[i * 4..i * 4 + 4].try_into().unwrap());
    }
    let mut w = st;
    for _ in 0..10 {
        quarter(&mut w, 0, 4, 8, 12);
        quarter(&mut w, 1, 5, 9, 13);
        quarter(&mut w, 2, 6, 10, 14);
        quarter(&mut w, 3, 7, 11, 15);
        quarter(&mut w, 0, 5, 10, 15);
        quarter(&mut w, 1, 6, 11, 12);
        quarter(&mut w, 2, 7, 8, 13);
        quarter(&mut w, 3, 4, 9, 14);
    }
    let mut out = [0u8; 64];
    for i in 0..16 {
        out[i * 4..i * 4 + 4].copy_from_slice(&w[i].wrapping_add(st[i]).to_le_bytes());
    }
    out
}

/// XOR `data` dengan keystream ChaCha20 (enkripsi = dekripsi).
pub fn chacha20_xor(key: &[u8; 32], nonce: &[u8; 12], counter: u32, data: &mut [u8]) {
    for (i, chunk) in data.chunks_mut(64).enumerate() {
        let ks = chacha_block(key, counter.wrapping_add(i as u32), nonce);
        for (b, k) in chunk.iter_mut().zip(ks.iter()) {
            *b ^= k;
        }
    }
}

// ---------------------------------------------------------------------------
// Kanal aman: autentikasi dua arah + enkripsi per frame
// ---------------------------------------------------------------------------

const MAGIC: &[u8; 5] = b"AXRP1";
const MAX_FRAME: usize = 512 << 20;

struct DirKeys {
    enc: [u8; 32],
    mac: [u8; 32],
    counter: u64,
}

impl DirKeys {
    fn new(base: &[u8; 32], dir: &str) -> DirKeys {
        DirKeys {
            enc: hmac_sha256(base, format!("{}-enc", dir).as_bytes()),
            mac: hmac_sha256(base, format!("{}-mac", dir).as_bytes()),
            counter: 0,
        }
    }
    fn nonce(&self) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[4..].copy_from_slice(&self.counter.to_le_bytes());
        n
    }
    fn tag(&self, ct: &[u8]) -> [u8; 32] {
        let mut m = Vec::with_capacity(ct.len() + 12);
        m.extend_from_slice(&self.counter.to_le_bytes());
        m.extend_from_slice(&(ct.len() as u32).to_le_bytes());
        m.extend_from_slice(ct);
        hmac_sha256(&self.mac, &m)
    }
}

pub struct SecureWriter {
    w: BufWriter<TcpStream>,
    k: DirKeys,
}

pub struct SecureReader {
    r: BufReader<TcpStream>,
    k: DirKeys,
}

impl SecureWriter {
    fn send(&mut self, kind: u8, payload: &[u8]) -> io::Result<()> {
        let mut buf = Vec::with_capacity(payload.len() + 1);
        buf.push(kind);
        buf.extend_from_slice(payload);
        self.k.counter += 1;
        chacha20_xor(&self.k.enc, &self.k.nonce(), 1, &mut buf);
        let tag = self.k.tag(&buf);
        self.w.write_all(&(buf.len() as u32).to_le_bytes())?;
        self.w.write_all(&buf)?;
        self.w.write_all(&tag[..16])?;
        Ok(())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.w.flush()
    }
}

impl SecureReader {
    fn recv(&mut self) -> io::Result<(u8, Vec<u8>)> {
        let mut lb = [0u8; 4];
        self.r.read_exact(&mut lb)?;
        let len = u32::from_le_bytes(lb) as usize;
        if len == 0 || len > MAX_FRAME {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "frame replikasi tidak valid"));
        }
        let mut buf = vec![0u8; len];
        self.r.read_exact(&mut buf)?;
        let mut tag = [0u8; 16];
        self.r.read_exact(&mut tag)?;
        self.k.counter += 1;
        if !ct_eq(&self.k.tag(&buf)[..16], &tag) {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "MAC frame replikasi salah (data diubah?)"));
        }
        chacha20_xor(&self.k.enc, &self.k.nonce(), 1, &mut buf);
        let kind = buf[0];
        buf.remove(0);
        Ok((kind, buf))
    }
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::PermissionDenied, msg.to_string())
}

/// Turunkan kunci 32 byte dari passphrase replikasi.
pub fn derive_key(pass: &str) -> [u8; 32] {
    pbkdf2_sha256(pass.as_bytes(), b"axerasql-replication-v1", 20_000)
}

fn session(key: &[u8; 32], nc: &[u8], nl: &[u8], s: TcpStream, i_am_client: bool) -> io::Result<(SecureReader, SecureWriter)> {
    let mut m = b"sess".to_vec();
    m.extend_from_slice(nc);
    m.extend_from_slice(nl);
    let base = hmac_sha256(key, &m);
    let (rd, wd) = if i_am_client { ("l2c", "c2l") } else { ("c2l", "l2c") };
    let r = SecureReader { r: BufReader::new(s.try_clone()?), k: DirKeys::new(&base, rd) };
    let w = SecureWriter { w: BufWriter::new(s), k: DirKeys::new(&base, wd) };
    Ok((r, w))
}

fn proof(key: &[u8; 32], who: &[u8], nc: &[u8], nl: &[u8]) -> [u8; 32] {
    let mut m = who.to_vec();
    m.extend_from_slice(nc);
    m.extend_from_slice(nl);
    hmac_sha256(key, &m)
}

/// Sisi yang menghubungi (standby / probe).
fn client_handshake(key: &[u8; 32], mut s: TcpStream) -> io::Result<(SecureReader, SecureWriter)> {
    let nc = random_bytes(32);
    let mut hello = MAGIC.to_vec();
    hello.extend_from_slice(&nc);
    s.write_all(&hello)?;
    let mut resp = [0u8; 64];
    s.read_exact(&mut resp)?;
    let (nl, p) = resp.split_at(32);
    if !ct_eq(&proof(key, b"L", &nc, nl), p) {
        return Err(bad("node lawan gagal membuktikan kunci replikasi (--repl-key berbeda?)"));
    }
    s.write_all(&proof(key, b"C", &nc, nl))?;
    session(key, &nc, nl, s, true)
}

/// Sisi yang menerima koneksi.
fn server_handshake(key: &[u8; 32], mut s: TcpStream) -> io::Result<(SecureReader, SecureWriter)> {
    let mut hello = [0u8; 37];
    s.read_exact(&mut hello)?;
    if &hello[..5] != MAGIC {
        return Err(bad("bukan koneksi replikasi AxeraSQL"));
    }
    let nc = &hello[5..];
    let nl = random_bytes(32);
    let mut resp = nl.clone();
    resp.extend_from_slice(&proof(key, b"L", nc, &nl));
    s.write_all(&resp)?;
    let mut p = [0u8; 32];
    s.read_exact(&mut p)?;
    if !ct_eq(&proof(key, b"C", nc, &nl), &p) {
        return Err(bad("kunci replikasi salah"));
    }
    session(key, nc, &nl, s, false)
}

// ---------------------------------------------------------------------------
// Pesan
// ---------------------------------------------------------------------------

const PURPOSE_PROBE: u8 = 0;
const PURPOSE_STREAM: u8 = 1;

/// Status sebuah node (jawaban probe / awal streaming).
#[derive(Clone, Debug)]
pub struct NodeStatus {
    pub standby: bool,
    pub term: u64,
    pub run_id: u64,
    pub lsn: u64,
}

fn enc_status(s: &NodeStatus) -> Vec<u8> {
    let mut b = vec![s.standby as u8];
    b.extend_from_slice(&s.term.to_le_bytes());
    b.extend_from_slice(&s.run_id.to_le_bytes());
    b.extend_from_slice(&s.lsn.to_le_bytes());
    b
}

fn u64_at(b: &[u8], i: usize) -> io::Result<u64> {
    b.get(i..i + 8)
        .map(|x| u64::from_le_bytes(x.try_into().unwrap()))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "pesan replikasi terpotong"))
}

fn dec_status(b: &[u8]) -> io::Result<NodeStatus> {
    Ok(NodeStatus {
        standby: *b.first().ok_or_else(|| bad("status kosong"))? == 1,
        term: u64_at(b, 1)?,
        run_id: u64_at(b, 9)?,
        lsn: u64_at(b, 17)?,
    })
}

// ---------------------------------------------------------------------------
// File status HA (term & peran terakhir), disimpan di folder data
// ---------------------------------------------------------------------------

fn state_path(dir: &std::path::Path) -> PathBuf {
    dir.join("axerasql.ha")
}

fn load_state(dir: &std::path::Path) -> Option<(u64, bool)> {
    let s = std::fs::read_to_string(state_path(dir)).ok()?;
    let mut term = None;
    let mut standby = false;
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("term=") {
            term = v.trim().parse().ok();
        }
        if let Some(v) = line.strip_prefix("role=") {
            standby = v.trim() == "standby";
        }
    }
    Some((term?, standby))
}

fn save_state(dir: &std::path::Path) {
    let body = format!("term={}\nrole={}\n", term(), role_name());
    let tmp = dir.join("axerasql.ha.tmp");
    if std::fs::write(&tmp, body).is_ok() {
        let _ = std::fs::rename(&tmp, state_path(dir));
    }
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Hub (sisi primary)
// ---------------------------------------------------------------------------

/// Konfigurasi HA dari baris perintah.
#[derive(Clone)]
pub struct HaConfig {
    pub listen: String,
    pub key: [u8; 32],
    pub peers: Vec<String>,
    pub start_standby: bool,
    pub sync_replicas: usize,
    /// 0 = tunggu selamanya (paling aman)
    pub sync_timeout: Duration,
    /// 0 = failover manual saja
    pub failover_after: Duration,
    pub data_dir: Option<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct ReplicaInfo {
    pub addr: String,
    pub sent: u64,
    pub acked: u64,
    pub since: u64,
    pub last_ack: Instant,
    pub catching_up: bool,
}

struct HubState {
    run_id: u64,
    lsn: u64,
    /// record terbaru (untuk replika yang tersambung ulang)
    log: VecDeque<(u64, Arc<Vec<u8>>)>,
    log_bytes: usize,
    replicas: BTreeMap<u64, ReplicaInfo>,
    next_conn: u64,
    sync_degraded: bool,
    /// LSN yang sudah diterapkan standby ini dari primary-nya (untuk status)
    upstream: Option<(String, u64)>,
}

pub struct ReplHub {
    pub cfg: HaConfig,
    st: Mutex<HubState>,
    cv: Condvar,
}

const LOG_KEEP_BYTES: usize = 256 << 20;

fn new_run_id() -> u64 {
    u64::from_le_bytes(random_bytes(8).try_into().unwrap()) | 1
}

impl ReplHub {
    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Dipanggil saat COMMIT (di bawah write-lock database). Mengembalikan LSN.
    pub fn publish(&self, rec: Vec<u8>) -> u64 {
        let mut st = self.lock();
        st.lsn += 1;
        let lsn = st.lsn;
        st.log_bytes += rec.len();
        st.log.push_back((lsn, Arc::new(rec)));
        while st.log_bytes > LOG_KEEP_BYTES && st.log.len() > 1 {
            if let Some((_, r)) = st.log.pop_front() {
                st.log_bytes -= r.len();
            }
        }
        drop(st);
        self.cv.notify_all();
        lsn
    }

    /// Mulai riwayat baru (setelah promosi / resync): replika harus sinkron ulang.
    fn reset_history(&self) {
        let mut st = self.lock();
        st.run_id = new_run_id();
        st.lsn = 0;
        st.log.clear();
        st.log_bytes = 0;
    }

    pub fn status(&self) -> NodeStatus {
        let st = self.lock();
        NodeStatus { standby: is_standby(), term: term(), run_id: st.run_id, lsn: st.lsn }
    }

    pub fn replicas(&self) -> Vec<ReplicaInfo> {
        self.lock().replicas.values().cloned().collect()
    }

    pub fn upstream(&self) -> Option<(String, u64)> {
        self.lock().upstream.clone()
    }

    pub fn current_lsn(&self) -> u64 {
        self.lock().lsn
    }

    /// Replikasi sinkron: tunggu sampai `sync_replicas` standby menyimpan `lsn`.
    pub fn wait_sync(&self, lsn: u64) {
        let n = self.cfg.sync_replicas;
        if n == 0 || lsn == 0 || is_standby() {
            return;
        }
        let start = Instant::now();
        let mut st = self.lock();
        loop {
            let ok = st.replicas.values().filter(|r| r.acked >= lsn).count() >= n;
            if ok {
                if st.sync_degraded {
                    st.sync_degraded = false;
                    eprintln!("[ha] replikasi sinkron pulih ({} standby mengonfirmasi)", n);
                }
                return;
            }
            if st.sync_degraded && !self.cfg.sync_timeout.is_zero() {
                return; // sudah mode darurat async; jangan menahan setiap commit
            }
            let left = if self.cfg.sync_timeout.is_zero() {
                Duration::from_millis(500)
            } else {
                match self.cfg.sync_timeout.checked_sub(start.elapsed()) {
                    Some(d) => d,
                    None => {
                        st.sync_degraded = true;
                        eprintln!(
                            "[ha] PERINGATAN: tidak ada {} standby yang mengonfirmasi dalam {:?}; \
                             sementara berjalan asinkron sampai standby kembali",
                            n, self.cfg.sync_timeout
                        );
                        return;
                    }
                }
            };
            st = self.cv.wait_timeout(st, left.min(Duration::from_millis(500))).unwrap_or_else(|e| e.into_inner()).0;
        }
    }
}

/// Aktifkan HA: siapkan hub, tentukan peran awal, jalankan listener & pemantau.
pub fn start(cfg: HaConfig, shared: Arc<Shared>) -> io::Result<()> {
    let listener = TcpListener::bind(&cfg.listen)?;
    let (t0, standby0) = match cfg.data_dir.as_deref().and_then(load_state) {
        Some((t, s)) => (t, s),
        None => (if cfg.start_standby { 0 } else { 1 }, cfg.start_standby),
    };
    TERM.store(t0, Ordering::Release);
    ROLE.store(if standby0 { ROLE_STANDBY } else { ROLE_PRIMARY }, Ordering::Release);
    let hub = Arc::new(ReplHub {
        cfg: cfg.clone(),
        st: Mutex::new(HubState {
            run_id: new_run_id(),
            lsn: 0,
            log: VecDeque::new(),
            log_bytes: 0,
            replicas: BTreeMap::new(),
            next_conn: 1,
            sync_degraded: false,
            upstream: None,
        }),
        cv: Condvar::new(),
    });
    if HUB.set(hub.clone()).is_err() {
        return Err(io::Error::other("HA sudah aktif"));
    }
    shared.write_db().set_repl_hub(Some(hub.clone()));
    if let Some(d) = &cfg.data_dir {
        save_state(d);
    }
    eprintln!(
        "[ha] replikasi di {} | peran awal: {} | term {} | peer: {} | sync: {}",
        cfg.listen,
        role_name(),
        term(),
        if cfg.peers.is_empty() { "-".to_string() } else { cfg.peers.join(", ") },
        if cfg.sync_replicas == 0 { "async".to_string() } else { format!("{} standby", cfg.sync_replicas) }
    );
    {
        let (hub, sh) = (hub.clone(), shared.clone());
        std::thread::spawn(move || {
            for s in listener.incoming().flatten() {
                let (hub, sh) = (hub.clone(), sh.clone());
                std::thread::spawn(move || {
                    let peer = s.peer_addr().map(|a| a.to_string()).unwrap_or_default();
                    if let Err(e) = serve_conn(&hub, &sh, s, &peer) {
                        if e.kind() == io::ErrorKind::PermissionDenied {
                            eprintln!("[ha] koneksi replikasi dari {} ditolak: {}", peer, e);
                        }
                    }
                });
            }
        });
    }
    // primary yang baru menyala: pastikan tidak ada primary lain yang lebih baru
    // SEBELUM menerima penulisan (mencegah split-brain saat node lama hidup lagi)
    if !is_standby() {
        for p in &cfg.peers {
            if let Ok(st) = probe(&hub, p) {
                if !st.standby && st.term > term() {
                    demote(&hub, &shared, &format!("peer {} sudah menjadi primary dengan term {}", p, st.term));
                    break;
                }
            }
        }
    }
    std::thread::spawn(move || supervisor(hub, shared));
    Ok(())
}

/// Layani satu koneksi masuk: probe status atau streaming ke standby.
fn serve_conn(hub: &Arc<ReplHub>, sh: &Arc<Shared>, s: TcpStream, peer: &str) -> io::Result<()> {
    s.set_nodelay(true)?;
    s.set_read_timeout(Some(Duration::from_secs(10)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let (mut r, mut w) = server_handshake(&hub.cfg.key, s)?;
    let (kind, hello) = r.recv()?;
    if kind != b'h' || hello.is_empty() {
        return Err(bad("hello replikasi tidak valid"));
    }
    let purpose = hello[0];
    let their = dec_status(&hello[1..])?;
    // fencing: ada node dengan term lebih tinggi -> primary ini sudah usang
    if !is_standby() && their.term > term() {
        demote(hub, sh, &format!("node {} punya term {} > {}", peer, their.term, term()));
    }
    w.send(b's', &enc_status(&hub.status()))?;
    w.flush()?;
    if purpose == PURPOSE_PROBE || is_standby() {
        return Ok(());
    }
    stream_to_replica(hub, sh, r, w, peer, &their)
}

fn stream_to_replica(
    hub: &Arc<ReplHub>,
    sh: &Arc<Shared>,
    mut r: SecureReader,
    mut w: SecureWriter,
    peer: &str,
    their: &NodeStatus,
) -> io::Result<()> {
    // Mulai dari mana? Lanjut (incremental) bila riwayatnya masih tersedia.
    let (mut next, run_id) = {
        let st = hub.lock();
        let first = st.log.front().map_or(st.lsn + 1, |(l, _)| *l);
        let can_resume = their.run_id == st.run_id && their.lsn <= st.lsn && their.lsn + 1 >= first;
        (if can_resume { Some(their.lsn + 1) } else { None }, st.run_id)
    };
    let conn_id = {
        let mut st = hub.lock();
        let id = st.next_conn;
        st.next_conn += 1;
        st.replicas.insert(
            id,
            ReplicaInfo { addr: peer.to_string(), sent: 0, acked: 0, since: now_secs(), last_ack: Instant::now(), catching_up: true },
        );
        id
    };
    struct Unreg<'a>(&'a ReplHub, u64);
    impl Drop for Unreg<'_> {
        fn drop(&mut self) {
            self.0.lock().replicas.remove(&self.1);
            self.0.cv.notify_all();
        }
    }
    let _unreg = Unreg(hub, conn_id);

    let mut pos = match next.take() {
        Some(n) => {
            let mut b = run_id.to_le_bytes().to_vec();
            b.extend_from_slice(&(n - 1).to_le_bytes());
            w.send(b'I', &b)?;
            eprintln!("[ha] standby {} tersambung ulang, lanjut dari LSN {}", peer, n - 1);
            n
        }
        None => {
            // snapshot konsisten: COMMIT butuh write-lock, jadi selama read-lock
            // dipegang LSN tidak berubah
            let (records, lsn) = {
                let db = sh.read_db();
                let lsn = hub.current_lsn();
                (db.snapshot_records(), lsn)
            };
            let mut b = run_id.to_le_bytes().to_vec();
            b.extend_from_slice(&term().to_le_bytes());
            w.send(b'F', &b)?;
            let t = Instant::now();
            let bytes: usize = records.iter().map(|r| r.len()).sum();
            for rec in &records {
                w.send(b'R', rec)?;
            }
            w.send(b'E', &lsn.to_le_bytes())?;
            w.flush()?;
            eprintln!(
                "[ha] snapshot penuh ke standby {}: {} record, {:.1} MB, {:?} (LSN {})",
                peer,
                records.len(),
                bytes as f64 / 1e6,
                t.elapsed(),
                lsn
            );
            lsn + 1
        }
    };

    // pembaca ACK di thread terpisah
    let done = Arc::new(AtomicBool::new(false));
    {
        let (hub, done) = (hub.clone(), done.clone());
        std::thread::spawn(move || {
            loop {
                match r.recv() {
                    Ok((b'A', p)) => {
                        if let Ok(l) = u64_at(&p, 0) {
                            let mut st = hub.lock();
                            if let Some(ri) = st.replicas.get_mut(&conn_id) {
                                ri.acked = ri.acked.max(l);
                                ri.last_ack = Instant::now();
                            }
                            drop(st);
                            hub.cv.notify_all();
                        }
                    }
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                        if done.load(Ordering::Acquire) {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            done.store(true, Ordering::Release);
            hub.cv.notify_all();
        });
    }

    let mut last_beat = Instant::now();
    loop {
        if done.load(Ordering::Acquire) || is_standby() {
            done.store(true, Ordering::Release);
            return Ok(());
        }
        let batch: Vec<(u64, Arc<Vec<u8>>)> = {
            let mut st = hub.lock();
            if st.lsn < pos {
                st = hub.cv.wait_timeout(st, Duration::from_millis(500)).unwrap_or_else(|e| e.into_inner()).0;
            }
            if st.run_id != run_id {
                return Ok(()); // riwayat direset (promosi/demosi): sambung ulang
            }
            let first = st.log.front().map_or(st.lsn + 1, |(l, _)| *l);
            if pos < first && pos <= st.lsn {
                eprintln!("[ha] standby {} tertinggal terlalu jauh; perlu snapshot ulang", peer);
                return Ok(());
            }
            let skip = (pos.saturating_sub(first)) as usize;
            let b: Vec<_> = st.log.iter().skip(skip).take(4096).cloned().collect();
            let behind = st.lsn.saturating_sub(pos) > 4096;
            if let Some(ri) = st.replicas.get_mut(&conn_id) {
                ri.catching_up = behind;
            }
            b
        };
        if batch.is_empty() {
            if last_beat.elapsed() >= Duration::from_millis(500) {
                w.send(b'B', &(pos - 1).to_le_bytes())?;
                w.flush()?;
                last_beat = Instant::now();
            }
            continue;
        }
        for (lsn, rec) in &batch {
            let mut b = lsn.to_le_bytes().to_vec();
            b.extend_from_slice(rec);
            w.send(b'W', &b)?;
            pos = lsn + 1;
        }
        w.flush()?;
        last_beat = Instant::now();
        if let Some(ri) = hub.lock().replicas.get_mut(&conn_id) {
            ri.sent = pos - 1;
        }
    }
}

// ---------------------------------------------------------------------------
// Probe & demosi
// ---------------------------------------------------------------------------

fn connect(addr: &str, timeout: Duration) -> io::Result<TcpStream> {
    let sa = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "alamat peer tidak ditemukan"))?;
    let s = TcpStream::connect_timeout(&sa, timeout)?;
    s.set_nodelay(true)?;
    Ok(s)
}

fn hello(purpose: u8, run_id: u64, lsn: u64) -> Vec<u8> {
    let mut b = vec![purpose];
    b.extend_from_slice(&enc_status(&NodeStatus { standby: is_standby(), term: term(), run_id, lsn }));
    b
}

/// Tanya status sebuah peer.
fn probe(hub: &ReplHub, addr: &str) -> io::Result<NodeStatus> {
    let s = connect(addr, Duration::from_secs(2))?;
    s.set_read_timeout(Some(Duration::from_secs(3)))?;
    let (mut r, mut w) = client_handshake(&hub.cfg.key, s)?;
    let my = hub.status();
    w.send(b'h', &hello(PURPOSE_PROBE, my.run_id, my.lsn))?;
    w.flush()?;
    let (k, p) = r.recv()?;
    if k != b's' {
        return Err(bad("jawaban probe tidak valid"));
    }
    dec_status(&p)
}

/// Turunkan primary ini menjadi standby (ada primary lain dengan term lebih tinggi).
fn demote(hub: &ReplHub, sh: &Shared, why: &str) {
    if is_standby() {
        return;
    }
    ROLE.store(ROLE_STANDBY, Ordering::Release);
    eprintln!("[ha] node ini TURUN menjadi standby: {}. Penulisan ditolak mulai sekarang.", why);
    // transaksi tulis yang sedang berjalan tidak boleh lagi COMMIT
    let _ = sh;
    hub.reset_history();
    if let Some(d) = &hub.cfg.data_dir {
        save_state(d);
    }
    hub.cv.notify_all();
}

/// Jadikan node ini primary.
fn become_primary(hub: &ReplHub, why: &str) {
    TERM.fetch_add(1, Ordering::AcqRel);
    hub.reset_history();
    hub.lock().upstream = None;
    ROLE.store(ROLE_PRIMARY, Ordering::Release);
    if let Some(d) = &hub.cfg.data_dir {
        save_state(d);
    }
    eprintln!("[ha] node ini sekarang PRIMARY (term {}): {}", term(), why);
}

// ---------------------------------------------------------------------------
// Supervisor: mengikuti primary saat standby, memantau peer saat primary
// ---------------------------------------------------------------------------

fn supervisor(hub: Arc<ReplHub>, sh: Arc<Shared>) {
    let mut maps = RowidMaps::default();
    let mut resume: Option<(u64, u64)> = None; // (run_id primary, lsn diterapkan)
    let mut last_contact = Instant::now();
    loop {
        if is_standby() {
            if PROMOTE.swap(false, Ordering::AcqRel) {
                become_primary(&hub, "axera_promote()");
                continue;
            }
            // cari primary dengan term tertinggi di antara peer
            let mut best: Option<(String, NodeStatus)> = None;
            let mut standbys: Vec<NodeStatus> = Vec::new();
            for p in &hub.cfg.peers {
                match probe(&hub, p) {
                    Ok(st) if !st.standby => {
                        if best.as_ref().map_or(true, |(_, b)| st.term > b.term) {
                            best = Some((p.clone(), st));
                        }
                    }
                    Ok(st) => standbys.push(st),
                    Err(_) => {}
                }
            }
            match best {
                Some((addr, st)) if st.term >= term() => {
                    last_contact = Instant::now();
                    match follow(&hub, &sh, &addr, &mut maps, &mut resume, &mut last_contact) {
                        Ok(()) => {}
                        Err(e) => eprintln!("[ha] replikasi dari {} terputus: {}", addr, e),
                    }
                }
                Some((addr, st)) => {
                    eprintln!("[ha] mengabaikan primary usang {} (term {} < {})", addr, st.term, term());
                }
                None => {}
            }
            // failover otomatis
            let fa = hub.cfg.failover_after;
            if is_standby() && !fa.is_zero() && last_contact.elapsed() >= fa {
                let my_lsn = resume.map_or(0, |r| r.1);
                // jangan promosi bila ada standby lain yang datanya lebih baru
                let behind = standbys.iter().any(|s| s.lsn > my_lsn);
                if behind {
                    eprintln!("[ha] primary hilang, tetapi ada standby lain yang lebih baru; menunggu");
                    last_contact = Instant::now();
                } else {
                    become_primary(&hub, &format!("primary tidak terjangkau selama {:?} (failover otomatis)", fa));
                    continue;
                }
            }
            std::thread::sleep(Duration::from_millis(500));
        } else {
            // primary: periksa apakah ada primary lain dengan term lebih tinggi
            for p in &hub.cfg.peers {
                if let Ok(st) = probe(&hub, p) {
                    if !st.standby && st.term > term() {
                        demote(&hub, &sh, &format!("peer {} adalah primary dengan term {}", p, st.term));
                        break;
                    }
                    if !st.standby && st.term == term() {
                        eprintln!("[ha] PERINGATAN: peer {} juga primary dengan term sama ({}); periksa konfigurasi", p, term());
                    }
                }
            }
            PROMOTE.store(false, Ordering::Release);
            for _ in 0..20 {
                if is_standby() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            resume = None;
            last_contact = Instant::now();
        }
    }
}

/// Streaming dari primary `addr` sampai terputus / dipromosikan.
fn follow(
    hub: &ReplHub,
    sh: &Shared,
    addr: &str,
    maps: &mut RowidMaps,
    resume: &mut Option<(u64, u64)>,
    last_contact: &mut Instant,
) -> io::Result<()> {
    let s = connect(addr, Duration::from_secs(3))?;
    s.set_read_timeout(Some(Duration::from_millis(500)))?;
    let (mut r, mut w) = client_handshake(&hub.cfg.key, s)?;
    let (rid, lsn) = resume.unwrap_or((0, 0));
    w.send(b'h', &hello(PURPOSE_STREAM, rid, lsn))?;
    w.flush()?;
    let recv = |r: &mut SecureReader| -> io::Result<(u8, Vec<u8>)> {
        let t = Instant::now();
        loop {
            match r.recv() {
                Err(e) if matches!(e.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut) => {
                    if t.elapsed() > Duration::from_secs(5) {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "primary tidak mengirim heartbeat"));
                    }
                    if PROMOTE.load(Ordering::Acquire) {
                        return Err(io::Error::new(io::ErrorKind::Interrupted, "dipromosikan"));
                    }
                }
                x => return x,
            }
        }
    };
    let (k, p) = recv(&mut r)?;
    if k != b's' {
        return Err(bad("jawaban primary tidak valid"));
    }
    let st = dec_status(&p)?;
    if st.standby {
        return Err(io::Error::other("node itu bukan primary lagi"));
    }
    if st.term > term() {
        TERM.store(st.term, Ordering::Release);
        if let Some(d) = &hub.cfg.data_dir {
            save_state(d);
        }
    }
    let wal = sh.read_db().wal();
    let (k, p) = recv(&mut r)?;
    let mut applied = match k {
        b'I' => {
            let l = u64_at(&p, 8)?;
            eprintln!("[ha] mengikuti primary {} (lanjut dari LSN {})", addr, l);
            l
        }
        b'F' => {
            let run_id = u64_at(&p, 0)?;
            let t = Instant::now();
            let mut records = Vec::new();
            let end = loop {
                let (k, p) = recv(&mut r)?;
                match k {
                    b'R' => records.push(p),
                    b'E' => break u64_at(&p, 0)?,
                    _ => return Err(bad("urutan snapshot tidak valid")),
                }
            };
            let fresh = Database::from_records(&records).map_err(io::Error::other)?;
            if let (Some(w), Some(d)) = (&wal, &hub.cfg.data_dir) {
                // simpan salinan data lama (bisa berisi transaksi yang belum sempat direplikasi)
                let cur = d.join("axerasql.wal");
                if std::fs::metadata(&cur).map_or(0, |m| m.len()) > 0 {
                    let bak = d.join(format!("axerasql.wal.sebelum-resync-{}", now_secs()));
                    let _ = std::fs::copy(&cur, &bak);
                    keep_newest_backups(d, 3);
                }
                w.rewrite(&records)?;
            }
            sh.write_db().replace_contents(fresh);
            *maps = RowidMaps::default();
            *resume = Some((run_id, end));
            eprintln!(
                "[ha] snapshot dari primary {} diterapkan: {} record dalam {:?} (LSN {})",
                addr,
                records.len(),
                t.elapsed(),
                end
            );
            end
        }
        _ => return Err(bad("awal streaming tidak valid")),
    };
    let run_id = match k {
        b'I' => u64_at(&p, 0)?,
        _ => resume.map_or(0, |r| r.0),
    };
    *resume = Some((run_id, applied));
    hub.lock().upstream = Some((addr.to_string(), applied));
    w.send(b'A', &applied.to_le_bytes())?;
    w.flush()?;
    *last_contact = Instant::now();
    let mut pending: u64 = 0;
    let mut unacked: u32 = 0;
    loop {
        let (k, p) = recv(&mut r)?;
        *last_contact = Instant::now();
        match k {
            b'W' => {
                let lsn = u64_at(&p, 0)?;
                if lsn != applied + 1 {
                    *resume = None;
                    return Err(bad("LSN melompat; sinkron ulang"));
                }
                let rec = &p[8..];
                // Group commit di standby: record hanya di-antre; fsync sekali
                // sebelum ACK (ACK = durable), bukan per record.
                if let Some(w) = &wal {
                    pending = w.enqueue(rec);
                }
                if let Err(e) = sh.write_db().apply_record(rec, maps) {
                    *resume = None;
                    return Err(io::Error::other(format!("gagal menerapkan record LSN {}: {}", lsn, e)));
                }
                applied = lsn;
                *resume = Some((run_id, applied));
                // ACK digabung bila banyak record datang sekaligus
                unacked += 1;
                if r.r.buffer().is_empty() || unacked >= 512 {
                    unacked = 0;
                    if let Some(lw) = &wal {
                        lw.flush(pending)?;
                    }
                    w.send(b'A', &applied.to_le_bytes())?;
                    w.flush()?;
                    hub.lock().upstream = Some((addr.to_string(), applied));
                }
            }
            b'B' => {
                if let Some(lw) = &wal {
                    lw.flush(pending)?;
                }
                w.send(b'A', &applied.to_le_bytes())?;
                w.flush()?;
                hub.lock().upstream = Some((addr.to_string(), applied));
            }
            _ => return Err(bad("pesan streaming tidak dikenal")),
        }
        if PROMOTE.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

fn keep_newest_backups(dir: &std::path::Path, keep: usize) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let mut v: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.file_name().and_then(|n| n.to_str()).map_or(false, |n| n.starts_with("axerasql.wal.sebelum-resync-")))
        .collect();
    v.sort();
    while v.len() > keep {
        let _ = std::fs::remove_file(v.remove(0));
    }
}

/// Ringkasan status HA untuk `SHOW ha_status`.
pub fn status_text() -> String {
    match hub() {
        None => "standalone (HA tidak aktif)".into(),
        Some(h) => {
            let st = h.status();
            let mut s = format!("role={} term={} lsn={}", role_name(), st.term, st.lsn);
            if let Some((a, l)) = h.upstream() {
                if is_standby() {
                    s.push_str(&format!(" upstream={} applied_lsn={}", a, l));
                }
            }
            let reps = h.replicas();
            if !reps.is_empty() {
                s.push_str(&format!(" replicas={}", reps.len()));
            }
            s
        }
    }
}

/// Format LSN gaya PostgreSQL (0/1A2B).
pub fn fmt_lsn(l: u64) -> String {
    format!("{:X}/{:X}", l >> 32, l & 0xffff_ffff)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chacha20_rfc8439() {
        // RFC 8439 2.4.2
        let key: [u8; 32] = core::array::from_fn(|i| i as u8);
        let nonce = [0, 0, 0, 0, 0, 0, 0, 0x4a, 0, 0, 0, 0];
        let mut msg = b"Ladies and Gentlemen of the class of '99: If I could offer you only one tip for the future, sunscreen would be it.".to_vec();
        chacha20_xor(&key, &nonce, 1, &mut msg);
        assert_eq!(crate::auth::hex(&msg[..16]), "6e2e359a2568f98041ba0728dd0d6981");
        assert_eq!(crate::auth::hex(&msg[msg.len() - 2..]), "874d");
    }
}
