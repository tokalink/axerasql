//! Engine: katalog tabel, penyimpanan baris, index, transaksi (MVCC ringan),
//! write-ahead log, dan eksekusi query.
//!
//! Model transaksi (mirip default PostgreSQL, READ COMMITTED):
//!  * Data diubah langsung di tempat, tetapi versi sebelum transaksi
//!    ("before image") disimpan di `Table::dirty`.
//!  * Transaksi lain tetap membaca versi sebelum (tidak ada dirty read).
//!  * Dua transaksi yang menulis baris yang sama: yang belakangan menunggu
//!    (row-level lock), lalu statement-nya diulang setelah yang pertama selesai.
//!  * Transaksi yang menyentuh baris berbeda berjalan paralel.

use crate::ast::*;
use crate::expr::*;
use crate::parser::parse_sql;
use crate::value::*;
use crate::wal::{decode_record, LogEntry, TxnEncoder, Wal};
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs;
use std::ops::Bound;
use std::path::Path;
use std::sync::Arc;

mod ddl;
mod fast;
mod query;
use query::{passes_ref, DmlExtra};
mod users;
pub use users::User;

pub type TxId = u64;

// ---------------------------------------------------------------------------
// Error & hasil
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DbError {
    /// Kode SQLSTATE (standar PostgreSQL), mis. 42P01 = tabel tidak ada.
    pub code: &'static str,
    pub message: String,
    /// Diisi bila statement harus menunggu transaksi lain selesai lalu diulang.
    pub wait_for: Option<TxId>,
}

impl DbError {
    pub fn new(code: &'static str, msg: impl Into<String>) -> DbError {
        DbError {
            code,
            message: msg.into(),
            wait_for: None,
        }
    }
    fn wait(tx: TxId) -> DbError {
        DbError {
            code: "40001",
            message: "baris sedang dikunci transaksi lain".into(),
            wait_for: Some(tx),
        }
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} ({})", self.message, self.code)
    }
}

fn syntax(msg: String) -> DbError {
    DbError::new("42601", msg)
}

fn no_table(name: &str) -> DbError {
    DbError::new("42P01", format!("tabel \"{}\" tidak ada", name))
}

#[derive(Debug, Clone)]
pub struct QueryResult {
    /// Some(..) jika query menghasilkan baris (SELECT / RETURNING).
    pub columns: Option<Vec<(String, DataType)>>,
    pub rows: Vec<Vec<Value>>,
    /// Command tag, mis. "SELECT 3" atau "INSERT 0 1".
    pub tag: String,
}

impl QueryResult {
    fn command(tag: impl Into<String>) -> QueryResult {
        QueryResult {
            columns: None,
            rows: vec![],
            tag: tag.into(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tabel & index
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct Column {
    pub name: String,
    pub dtype: DataType,
    pub not_null: bool,
    pub primary_key: bool,
    pub auto_increment: bool,
    /// Ekspresi DEFAULT (belum di-bind; dievaluasi tanpa kolom).
    pub default: Option<Expr>,
    /// FOREIGN KEY: (tabel induk, kolom induk).
    pub references: Option<(String, String)>,
    /// Aksi FOREIGN KEY [ON DELETE, ON UPDATE]
    pub fk_actions: FkActions,
}

impl Column {
    pub fn to_def(&self) -> ColumnDef {
        ColumnDef {
            name: self.name.clone(),
            dtype: self.dtype,
            not_null: self.not_null,
            primary_key: self.primary_key,
            auto_increment: self.auto_increment,
            unique: false,
            default: self.default.clone(),
            check: None,
            references: self.references.clone().map(|(t, c)| (t, Some(c))),
            fk_actions: self.fk_actions,
        }
    }
}

/// Index sekunder berbasis B-Tree: mendukung pencarian = dan rentang (<, >, BETWEEN).
#[derive(Clone)]
pub(crate) struct Index {
    name: String,
    /// kolom pertama (kolom satu-satunya untuk index biasa)
    col: usize,
    /// semua kolom index, berurutan
    cols: Vec<usize>,
    set: BTreeSet<(Key, usize)>,
    unique: bool,
    /// PRIMARY KEY gabungan (multi-kolom)
    primary: bool,
}

/// Cari nilai duplikat untuk index UNIQUE di seluruh baris (None = aman).
pub(crate) fn index_dup(rows: &[Option<Vec<Value>>], idx: &Index) -> Option<Value> {
    let mut seen = HashSet::new();
    for r in rows.iter().flatten() {
        if !idx.has_null(r) && !seen.insert(idx.key_of(r)) {
            return Some(idx.show(r));
        }
    }
    None
}

impl Index {
    pub(crate) fn new(name: String, cols: Vec<usize>, unique: bool, primary: bool) -> Index {
        Index { name, col: cols[0], cols, set: BTreeSet::new(), unique, primary }
    }

    /// Index satu kolom pada kolom `c`?
    #[inline]
    fn single(&self, c: usize) -> bool {
        self.cols.len() == 1 && self.col == c
    }

    #[inline]
    fn key_of(&self, row: &[Value]) -> Key {
        if self.cols.len() == 1 {
            row[self.col].key()
        } else {
            Key::Tuple(self.cols.iter().map(|c| row[*c].key()).collect())
        }
    }

    /// Ada NULL di salah satu kolom? (NULL tidak pernah bentrok pada UNIQUE)
    fn has_null(&self, row: &[Value]) -> bool {
        self.cols.iter().any(|c| row[*c].is_null())
    }

    /// Nilai kunci untuk pesan error.
    fn show(&self, row: &[Value]) -> Value {
        if self.cols.len() == 1 {
            row[self.col].clone()
        } else {
            let parts: Vec<String> = self.cols.iter().map(|c| row[*c].to_string()).collect();
            Value::Text(format!("({})", parts.join(", ")))
        }
    }
}

#[derive(Clone)]
pub struct Table {
    id: u64,
    pub name: String,
    pub columns: Vec<Column>,
    /// Versi terbaru tiap baris (None = slot kosong / terhapus).
    rows: Vec<Option<Vec<Value>>>,
    /// ID baris yang stabil (dipakai WAL), sejajar dengan `rows`.
    rowids: Vec<u64>,
    next_rowid: u64,
    live: usize,
    dead: usize,
    pk: Option<usize>,
    /// Index primary key berbasis hash: pencarian O(1).
    pk_index: HashMap<Key, usize>,
    indexes: Vec<Index>,
    next_serial: i64,
    /// Baris yang sedang diubah transaksi: slot -> (pemilik, versi sebelum transaksi).
    dirty: HashMap<usize, (TxId, Option<Vec<Value>>)>,
    /// CHECK constraint: (nama, ekspresi belum di-bind).
    checks: Vec<(String, Expr)>,
}

enum Access {
    FullScan,
    Slots(Vec<usize>),
}

impl Table {
    fn new(id: u64, name: String, columns: Vec<Column>) -> Table {
        let pk = columns.iter().position(|c| c.primary_key);
        Table {
            id,
            name,
            columns,
            rows: Vec::new(),
            rowids: Vec::new(),
            next_rowid: 1,
            live: 0,
            dead: 0,
            pk,
            pk_index: HashMap::new(),
            indexes: Vec::new(),
            next_serial: 1,
            dirty: HashMap::new(),
            checks: Vec::new(),
        }
    }

    pub fn row_count(&self) -> usize {
        self.live
    }

    pub fn table_id(&self) -> u64 {
        self.id
    }

    pub fn has_any_index(&self) -> bool {
        self.pk.is_some() || !self.indexes.is_empty()
    }

    /// Index sekunder: (nama, kolom-kolom, unik, primary gabungan).
    pub fn index_info(&self) -> Vec<(String, Vec<String>, bool, bool)> {
        self.indexes
            .iter()
            .map(|i| {
                let cols = i.cols.iter().map(|c| self.columns[*c].name.clone()).collect();
                (i.name.clone(), cols, i.unique, i.primary)
            })
            .collect()
    }

    /// Kolom PRIMARY KEY (satu kolom atau gabungan).
    pub fn primary_columns(&self) -> Vec<String> {
        if let Some(p) = self.pk {
            return vec![self.columns[p].name.clone()];
        }
        self.indexes
            .iter()
            .find(|i| i.primary)
            .map(|i| i.cols.iter().map(|c| self.columns[*c].name.clone()).collect())
            .unwrap_or_default()
    }

    /// Nilai AUTO_INCREMENT berikutnya.
    pub fn next_serial(&self) -> i64 {
        self.next_serial
    }

    /// CREATE TABLE lengkap (termasuk FOREIGN KEY dan CHECK) untuk SHOW CREATE TABLE.
    pub fn ddl(&self) -> String {
        Statement::CreateTable {
            name: self.name.clone(),
            columns: self.columns.iter().map(|c| c.to_def()).collect(),
            checks: self.checks.clone(),
            keys: self
                .indexes
                .iter()
                .map(|i| KeyDef {
                    name: Some(i.name.clone()),
                    columns: i.cols.iter().map(|c| self.columns[*c].name.clone()).collect(),
                    kind: if i.primary {
                        KeyKind::Primary
                    } else if i.unique {
                        KeyKind::Unique
                    } else {
                        KeyKind::Index
                    },
                })
                .collect(),
            if_not_exists: false,
        }
        .to_string()
    }

    fn col_index(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|c| c.name == name)
    }

    fn index_add(&mut self, slot: usize, row: &[Value]) {
        if let Some(pk) = self.pk {
            self.pk_index.insert(row[pk].key(), slot);
        }
        for idx in &mut self.indexes {
            idx.set.insert((idx.key_of(row), slot));
        }
    }

    /// Hapus entri index milik `row` kecuali yang kuncinya sama dengan `keep`.
    fn remove_keys_not_in(&mut self, slot: usize, row: &[Value], keep: Option<&[Value]>) {
        if let Some(pk) = self.pk {
            let k = row[pk].key();
            if keep.map_or(true, |kp| kp[pk].key() != k) && self.pk_index.get(&k) == Some(&slot) {
                self.pk_index.remove(&k);
            }
        }
        for idx in &mut self.indexes {
            let k = idx.key_of(row);
            if keep.map_or(true, |kp| idx.key_of(kp) != k) {
                idx.set.remove(&(k, slot));
            }
        }
    }

    /// Versi baris yang terlihat oleh transaksi `tx`.
    #[inline]
    fn visible(&self, slot: usize, tx: TxId) -> Option<&[Value]> {
        if !self.dirty.is_empty() {
            if let Some((owner, before)) = self.dirty.get(&slot) {
                if *owner != tx {
                    return before.as_deref();
                }
            }
        }
        self.rows[slot].as_deref()
    }

    /// Jika slot sedang dikunci transaksi lain, kembalikan ID-nya.
    #[inline]
    fn conflict(&self, slot: usize, tx: TxId) -> Option<TxId> {
        match self.dirty.get(&slot) {
            Some((owner, _)) if *owner != tx => Some(*owner),
            _ => None,
        }
    }

    fn other_owner(&self, tx: TxId) -> Option<TxId> {
        self.dirty.values().map(|(o, _)| *o).find(|o| *o != tx)
    }

    /// Tambah baris mentah (tanpa transaksi), dipakai insert & replay WAL.
    fn push_row(&mut self, row: Vec<Value>, rowid: u64) -> usize {
        let slot = self.rows.len();
        for (ci, c) in self.columns.iter().enumerate() {
            if let (true, Value::Int(v)) = (c.auto_increment, &row[ci]) {
                self.next_serial = self.next_serial.max(v.saturating_add(1));
            }
        }
        self.index_add(slot, &row);
        self.rows.push(Some(row));
        self.rowids.push(rowid);
        self.next_rowid = self.next_rowid.max(rowid + 1);
        self.live += 1;
        slot
    }

    fn raw_update(&mut self, slot: usize, new: Vec<Value>) {
        if let Some(old) = self.rows[slot].take() {
            self.remove_keys_not_in(slot, &old, None);
        }
        self.push_serial(&new);
        self.index_add(slot, &new);
        self.rows[slot] = Some(new);
    }

    fn raw_delete(&mut self, slot: usize) {
        if let Some(old) = self.rows[slot].take() {
            self.remove_keys_not_in(slot, &old, None);
            self.live -= 1;
            self.dead += 1;
        }
    }

    fn push_serial(&mut self, row: &[Value]) {
        for (ci, c) in self.columns.iter().enumerate() {
            if let (true, Value::Int(v)) = (c.auto_increment, &row[ci]) {
                self.next_serial = self.next_serial.max(v.saturating_add(1));
            }
        }
    }

    // --- operasi di dalam transaksi ---

    fn tx_insert(&mut self, tx: TxId, row: Vec<Value>) -> usize {
        let rowid = self.next_rowid;
        let slot = self.push_row(row, rowid);
        self.dirty.insert(slot, (tx, None));
        slot
    }

    /// Mengembalikan true bila slot baru pertama kali disentuh transaksi ini.
    fn tx_update(&mut self, tx: TxId, slot: usize, new: Vec<Value>) -> bool {
        let old = self.rows[slot]
            .take()
            .expect("baris yang di-update harus ada");
        let newly = if let Some((_, before)) = self.dirty.get(&slot) {
            // versi `old` hanya milik transaksi ini: buang index-nya bila berbeda dari versi awal
            let before = before.clone();
            self.remove_keys_not_in(slot, &old, before.as_deref());
            false
        } else {
            // simpan versi lama; index-nya dipertahankan agar pembaca lain tetap menemukannya
            self.dirty.insert(slot, (tx, Some(old)));
            true
        };
        self.push_serial(&new);
        self.index_add(slot, &new);
        self.rows[slot] = Some(new);
        newly
    }

    fn tx_delete(&mut self, tx: TxId, slot: usize) -> bool {
        let Some(old) = self.rows[slot].take() else {
            return false;
        };
        self.live -= 1;
        if let Some((_, before)) = self.dirty.get(&slot) {
            let before = before.clone();
            self.remove_keys_not_in(slot, &old, before.as_deref());
            false
        } else {
            self.dirty.insert(slot, (tx, Some(old)));
            true
        }
    }

    /// Selesaikan slot saat COMMIT: buang index versi lama yang sudah tidak berlaku.
    fn commit_slot(&mut self, slot: usize) {
        let Some((_, before)) = self.dirty.remove(&slot) else {
            return;
        };
        let cur = self.rows[slot].take();
        if let Some(b) = &before {
            self.remove_keys_not_in(slot, b, cur.as_deref());
        }
        if let Some(c) = &cur {
            self.index_add(slot, c);
        } else {
            self.dead += 1;
        }
        self.rows[slot] = cur;
    }

    /// Kembalikan slot ke versi sebelum transaksi (ROLLBACK).
    fn rollback_slot(&mut self, slot: usize) {
        let Some((_, before)) = self.dirty.remove(&slot) else {
            return;
        };
        let cur = self.rows[slot].take();
        if let Some(c) = &cur {
            self.remove_keys_not_in(slot, c, before.as_deref());
        }
        match (&cur, &before) {
            (Some(_), None) => {
                self.live -= 1;
                self.dead += 1;
            }
            (None, Some(_)) => self.live += 1,
            _ => {}
        }
        if let Some(b) = &before {
            self.index_add(slot, b);
        }
        self.rows[slot] = before;
    }

    /// Kembalikan isi slot milik transaksi ke versi `image` (ROLLBACK TO SAVEPOINT).
    /// Slot tetap tercatat dirty dengan versi awal transaksi yang sama.
    fn restore_image(&mut self, slot: usize, image: Option<Vec<Value>>) {
        let before = self.dirty.get(&slot).and_then(|(_, b)| b.clone());
        let cur = self.rows[slot].take();
        if let Some(c) = &cur {
            self.remove_keys_not_in(slot, c, before.as_deref());
        }
        match (&cur, &image) {
            (Some(_), None) => self.live -= 1,
            (None, Some(_)) => self.live += 1,
            _ => {}
        }
        if let Some(b) = &before {
            self.index_add(slot, b);
        }
        if let Some(im) = &image {
            self.index_add(slot, im);
        }
        self.rows[slot] = image;
    }

    /// Buang slot kosong bekas DELETE lalu bangun ulang index.
    fn maybe_compact(&mut self) {
        if !self.dirty.is_empty() || self.dead < 4096 || self.dead < self.live {
            return;
        }
        let rows = std::mem::take(&mut self.rows);
        let rowids = std::mem::take(&mut self.rowids);
        self.pk_index.clear();
        for idx in &mut self.indexes {
            idx.set.clear();
        }
        self.live = 0;
        self.dead = 0;
        for (r, id) in rows.into_iter().zip(rowids) {
            if let Some(r) = r {
                self.push_row(r, id);
            }
        }
    }

    /// Pilih cara akses: lewat index jika WHERE mengandung kolom ter-index.
    fn choose_access(&self, filter: Option<&Expr>) -> Access {
        let Some(filter) = filter else {
            return Access::FullScan;
        };
        let mut conjuncts = Vec::new();
        split_and(filter, &mut conjuncts);

        // 1) primary key: col = nilai  atau  col IN (...)
        if let Some(pk) = self.pk {
            let dtype = self.columns[pk].dtype;
            for c in &conjuncts {
                if let Some((col, BinOp::Eq, v)) = column_vs_literal(c) {
                    if col == pk {
                        return match coerce(v.clone(), dtype) {
                            Ok(v) => Access::Slots(
                                self.pk_index.get(&v.key()).copied().into_iter().collect(),
                            ),
                            Err(_) => Access::FullScan,
                        };
                    }
                }
                if let Expr::InList(e, list, false) = c {
                    if matches!(**e, Expr::ColumnIdx(i) if i == pk) {
                        let mut slots = Vec::new();
                        let mut ok = true;
                        for item in list {
                            match item {
                                Expr::Literal(v) => {
                                    if let Ok(v) = coerce(v.clone(), dtype) {
                                        if let Some(s) = self.pk_index.get(&v.key()) {
                                            slots.push(*s);
                                        }
                                    }
                                }
                                _ => ok = false,
                            }
                        }
                        if ok {
                            slots.sort_unstable();
                            slots.dedup();
                            return Access::Slots(slots);
                        }
                    }
                }
            }
        }

        // 2) index gabungan: kesetaraan pada semua kolom (atau awalannya)
        let mut best: Option<(&Index, Vec<Key>)> = None;
        for idx in self.indexes.iter().filter(|i| i.cols.len() > 1) {
            let mut pre = Vec::new();
            for &c in &idx.cols {
                let v = conjuncts.iter().find_map(|e| match column_vs_literal(e) {
                    Some((col, BinOp::Eq, v)) if col == c => Some(v),
                    _ => None,
                });
                let Some(v) = v else { break };
                if v.is_null() {
                    return Access::Slots(vec![]);
                }
                match coerce(v.clone(), self.columns[c].dtype) {
                    Ok(v) => pre.push(v.key()),
                    Err(_) => break,
                }
            }
            if !pre.is_empty() && best.as_ref().map_or(true, |(_, b)| pre.len() > b.len()) {
                best = Some((idx, pre));
            }
        }
        let prefix_scan = |idx: &Index, pre: Vec<Key>| -> Access {
            let n = pre.len();
            let start = Key::Tuple(pre);
            let Key::Tuple(p) = &start else { unreachable!() };
            let mut slots: Vec<usize> = idx
                .set
                .range((Bound::Included((start.clone(), 0)), Bound::Unbounded))
                .take_while(|(k, _)| matches!(k, Key::Tuple(t) if t.len() >= n && t[..n] == p[..]))
                .map(|(_, s)| *s)
                .collect();
            slots.sort_unstable();
            slots.dedup();
            Access::Slots(slots)
        };
        let mut best = match best {
            Some((idx, pre)) if pre.len() == idx.cols.len() => return prefix_scan(idx, pre),
            b => b,
        };

        // 3) index B-Tree satu kolom: = dulu, lalu awalan index gabungan, lalu rentang
        for pass in 0..2 {
            if pass == 1 {
                if let Some((idx, pre)) = best.take() {
                    return prefix_scan(idx, pre);
                }
            }
        for c in &conjuncts {
            let Some((col, op, v)) = column_vs_literal(c) else {
                continue;
            };
            if pass == 0 && op != BinOp::Eq {
                continue;
            }
            let Some(idx) = self.indexes.iter().find(|i| i.single(col)) else {
                continue;
            };
            if v.is_null() {
                return Access::Slots(vec![]);
            }
            let Ok(v) = coerce(v.clone(), self.columns[col].dtype) else {
                continue;
            };
            let k = v.key();
            let range: (Bound<(Key, usize)>, Bound<(Key, usize)>) = match op {
                BinOp::Eq => (
                    Bound::Included((k.clone(), 0)),
                    Bound::Included((k, usize::MAX)),
                ),
                BinOp::Gt => (Bound::Excluded((k, usize::MAX)), Bound::Unbounded),
                BinOp::Ge => (Bound::Included((k, 0)), Bound::Unbounded),
                BinOp::Lt => (Bound::Unbounded, Bound::Excluded((k, 0))),
                BinOp::Le => (Bound::Unbounded, Bound::Included((k, usize::MAX))),
                _ => continue,
            };
            let mut slots: Vec<usize> = idx.set.range(range).map(|(_, s)| *s).collect();
            slots.sort_unstable();
            slots.dedup();
            return Access::Slots(slots);
        }
        }
        Access::FullScan
    }

    /// Scan paralel multi-core. Tiap thread mengisi state-nya sendiri (`init`),
    /// hasil per thread dikembalikan untuk digabung pemanggil.
    fn par_scan<'a, P: Send>(
        &'a self,
        tx: TxId,
        filter: Option<&Expr>,
        init: impl Fn() -> P + Sync,
        feed: impl Fn(&mut P, usize, &'a [Value]) -> Result<(), DbError> + Sync,
    ) -> Result<Vec<P>, DbError> {
        let slots = match self.choose_access(filter) {
            Access::FullScan => None,
            Access::Slots(v) => Some(v),
        };
        let n = slots.as_ref().map_or(self.rows.len(), |v| v.len());
        let threads = if n >= PARALLEL_MIN_ROWS {
            std::thread::available_parallelism()
                .map(|x| x.get())
                .unwrap_or(1)
                .clamp(1, 16)
        } else {
            1
        };
        let chunk = n.div_ceil(threads).max(1);
        let slots_ref = slots.as_deref();
        let pred = filter.map(|f| fast::Pred::compile(f, &self.columns));
        let pred = pred.as_ref();
        let run = |start: usize, end: usize| -> Result<P, DbError> {
            let mut p = init();
            for i in start..end {
                let slot = match slots_ref {
                    Some(v) => v[i],
                    None => i,
                };
                let Some(row) = self.visible(slot, tx) else {
                    continue;
                };
                if let Some(f) = pred {
                    if !f.test(row)? {
                        continue;
                    }
                }
                feed(&mut p, slot, row)?;
            }
            Ok(p)
        };
        if threads == 1 {
            return Ok(vec![run(0, n)?]);
        }
        std::thread::scope(|sc| {
            let handles: Vec<_> = (0..n)
                .step_by(chunk)
                .map(|start| {
                    let run = &run;
                    sc.spawn(move || run(start, (start + chunk).min(n)))
                })
                .collect();
            handles
                .into_iter()
                .map(|h| h.join().expect("thread scan panik"))
                .collect()
        })
    }

    /// Panggil `f` untuk setiap baris (versi yang terlihat oleh `tx`) yang cocok dengan filter.
    /// `f` mengembalikan false untuk berhenti lebih awal (mis. karena LIMIT).
    fn for_each_match<'a>(
        &'a self,
        tx: TxId,
        filter: Option<&Expr>,
        mut f: impl FnMut(usize, &'a [Value]) -> Result<bool, DbError>,
    ) -> Result<(), DbError> {
        let pred = filter.map(|f| fast::Pred::compile(f, &self.columns));
        let check = |row: &[Value]| -> Result<bool, DbError> {
            match &pred {
                None => Ok(true),
                Some(p) => p.test(row),
            }
        };
        match self.choose_access(filter) {
            Access::Slots(slots) => {
                for s in slots {
                    if let Some(row) = self.visible(s, tx) {
                        if check(row)? && !f(s, row)? {
                            break;
                        }
                    }
                }
            }
            Access::FullScan if self.dirty.is_empty() => {
                for (s, row) in self.rows.iter().enumerate() {
                    if let Some(row) = row {
                        if check(row)? && !f(s, row)? {
                            break;
                        }
                    }
                }
            }
            Access::FullScan => {
                for s in 0..self.rows.len() {
                    if let Some(row) = self.visible(s, tx) {
                        if check(row)? && !f(s, row)? {
                            break;
                        }
                    }
                }
            }
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Database
// ---------------------------------------------------------------------------

struct SelectPlan<'a> {
    table: Option<&'a Table>,
    outputs: Vec<(String, Expr)>,
    types: Vec<DataType>,
    filter: Option<Expr>,
    having: Option<Expr>,
    aggregate: bool,
}

/// Ganti setiap pemanggilan agregat di `e` dengan kolom virtual #(ncols + j).
fn extract_aggregates(e: &Expr, ncols: usize, specs: &mut Vec<OutSpec>) -> Result<Expr, DbError> {
    let mut e = e.clone();
    let mut err = None;
    e.rewrite(&mut |x| {
        let is_agg = matches!(x, Expr::CountStar)
            || matches!(x, Expr::Function(n, _) if is_aggregate_name(n));
        if !is_agg || err.is_some() {
            return;
        }
        if let Expr::Function(_, args) = x {
            if args
                .iter()
                .any(|a| contains_aggregate(a) || has_virtual(a, ncols))
            {
                err = Some(DbError::new(
                    "42803",
                    "fungsi agregat tidak boleh bersarang",
                ));
                return;
            }
        }
        match agg_spec(x) {
            Ok(spec) => {
                specs.push(spec);
                *x = Expr::ColumnIdx(ncols + specs.len() - 1);
            }
            Err(e) => err = Some(e),
        }
    });
    match err {
        Some(e) => Err(e),
        None => Ok(e),
    }
}

fn has_virtual(e: &Expr, ncols: usize) -> bool {
    let mut f = false;
    e.visit(&mut |x| {
        if matches!(x, Expr::ColumnIdx(i) if *i >= ncols) {
            f = true;
        }
    });
    f
}

/// Catatan undo untuk DDL di dalam transaksi.
enum Undo {
    /// (nama view, definisi sebelumnya)
    View(String, Option<ViewDef>),
    CreateTable(u64, String),
    DropTable(Table),
    CreateIndex { table: String, name: String },
    DropIndex { table: String, index: Index },
    /// Kembalikan seluruh tabel ke salinan sebelum ALTER/TRUNCATE.
    RestoreTable { current: String, old: Box<Table> },
    Users(HashMap<String, User>),
}

#[derive(Default)]
struct Txn {
    /// (id tabel, slot) yang diubah transaksi ini.
    touched: Vec<(u64, usize)>,
    ddl_undo: Vec<Undo>,
    ddl_log: Vec<String>,
    failed: bool,
    /// SAVEPOINT aktif (urut dari yang terlama).
    savepoints: Vec<SavepointMark>,
    /// Isi baris sebelum diubah, dicatat hanya selama ada savepoint:
    /// (id tabel, slot, versi sebelum perubahan).
    sp_log: Vec<(u64, usize, Option<Vec<Value>>)>,
}

struct SavepointMark {
    name: String,
    touched: usize,
    ddl_undo: usize,
    ddl_log: usize,
    sp_log: usize,
}

pub struct Database {
    tables: HashMap<String, Table>,
    wal: Option<Arc<Wal>>,
    txns: HashMap<TxId, Txn>,
    next_table_id: u64,
    /// Nomor urut record WAL terakhir yang di-COMMIT.
    last_commit_seq: u64,
    /// true: COMMIT langsung menulis WAL ke file. Server mematikannya lalu
    /// menulis sendiri di luar lock (group commit).
    auto_flush: bool,
    users: HashMap<String, User>,
    auth_epoch: u64,
    views: HashMap<String, ViewDef>,
    view_seq: u64,
    repl: Option<Arc<crate::repl::ReplHub>>,
    last_repl_lsn: u64,
}

/// rowid -> slot per tabel selama replay.
#[derive(Default)]
pub struct RowidMaps(HashMap<String, HashMap<u64, usize>>);

#[derive(Clone)]
pub(crate) struct ViewDef {
    pub(crate) query: Select,
    seq: u64,
}

const NO_COLUMNS: &[Column] = &[];

fn no_txn() -> DbError {
    DbError::new("25P01", "SAVEPOINT hanya bisa dipakai di dalam transaksi (BEGIN)")
}

fn no_sp(name: &str) -> DbError {
    DbError::new("3B001", format!("savepoint \"{}\" tidak ada", name))
}

impl Default for Database {
    fn default() -> Self {
        Self::in_memory()
    }
}

impl Database {
    pub fn in_memory() -> Database {
        Database {
            tables: HashMap::new(),
            wal: None,
            txns: HashMap::new(),
            next_table_id: 1,
            users: HashMap::new(),
            auth_epoch: 1,
            views: HashMap::new(),
            view_seq: 0,
            last_commit_seq: 0,
            auto_flush: true,
            repl: None,
            last_repl_lsn: 0,
        }
    }

    /// Buka database dari folder data; WAL diputar ulang untuk memulihkan isi.
    pub fn open(dir: &Path, fsync: bool) -> Result<Database, String> {
        fs::create_dir_all(dir).map_err(|e| format!("gagal membuat folder data: {}", e))?;
        let (wal, records) = Wal::open(&dir.join("axerasql.wal"), fsync)
            .map_err(|e| format!("gagal membuka WAL: {}", e))?;
        let mut db = Database::from_records(&records)?;
        db.wal = Some(Arc::new(wal));
        Ok(db)
    }

    /// Bangun database dari daftar record WAL (replay / snapshot replikasi).
    pub fn from_records(records: &[Vec<u8>]) -> Result<Database, String> {
        let mut db = Database::in_memory();
        let mut maps = RowidMaps::default();
        for (i, rec) in records.iter().enumerate() {
            db.apply_record(rec, &mut maps).map_err(|e| format!("record {}: {}", i, e))?;
        }
        for t in db.tables.values_mut() {
            t.maybe_compact();
        }
        Ok(db)
    }

    /// Terapkan satu record WAL (satu transaksi yang sudah COMMIT).
    /// `maps` menyimpan rowid -> slot per tabel; dibersihkan saat ada DDL.
    pub fn apply_record(&mut self, rec: &[u8], maps: &mut RowidMaps) -> Result<(), String> {
        let maps = &mut maps.0;
        let entries = decode_record(rec).map_err(|e| format!("record rusak: {}", e))?;
        for entry in entries {
            let err = |e: String| format!("replay gagal: {}", e);
            match entry {
                LogEntry::Sql(sql) => {
                    maps.clear();
                    for stmt in parse_sql(&sql).map_err(err)? {
                        self.execute(&stmt, 0).map_err(|e| err(e.to_string()))?;
                    }
                }
                LogEntry::Insert { table, rowid, row } => {
                    let t = self.tables.get_mut(&table).ok_or_else(|| err(format!("tabel {} hilang", table)))?;
                    let map = maps.entry(table).or_insert_with(|| rowid_map(t));
                    let slot = t.push_row(row, rowid);
                    map.insert(rowid, slot);
                }
                LogEntry::Update { table, rowid, row } => {
                    let t = self.tables.get_mut(&table).ok_or_else(|| err(format!("tabel {} hilang", table)))?;
                    let map = maps.entry(table).or_insert_with(|| rowid_map(t));
                    let slot = *map.get(&rowid).ok_or_else(|| err(format!("rowid {} tidak ada", rowid)))?;
                    t.raw_update(slot, row);
                }
                LogEntry::Delete { table, rowid } => {
                    let t = self.tables.get_mut(&table).ok_or_else(|| err(format!("tabel {} hilang", table)))?;
                    let map = maps.entry(table).or_insert_with(|| rowid_map(t));
                    if let Some(slot) = map.remove(&rowid) {
                        t.raw_delete(slot);
                    }
                }
            }
        }
        Ok(())
    }

    /// Ganti seluruh isi database (resync replika) tanpa mengganti WAL & hub.
    pub fn replace_contents(&mut self, mut other: Database) {
        other.wal = self.wal.take();
        other.repl = self.repl.take();
        other.auto_flush = self.auto_flush;
        other.last_commit_seq = self.last_commit_seq;
        other.last_repl_lsn = self.last_repl_lsn;
        *self = other;
    }

    /// Pasang hub replikasi: setiap COMMIT dikirim juga ke replika.
    pub fn set_repl_hub(&mut self, hub: Option<Arc<crate::repl::ReplHub>>) {
        self.repl = hub;
    }

    /// Nomor urut replikasi (LSN) COMMIT terakhir.
    pub fn last_repl_lsn(&self) -> u64 {
        self.last_repl_lsn
    }

    /// WAL lokal (dipakai standby untuk menyimpan record dari primary).
    pub fn wal(&self) -> Option<Arc<Wal>> {
        self.wal.clone()
    }

    /// Handle WAL untuk group commit oleh server.
    pub fn wal_handle(&mut self) -> Option<Arc<Wal>> {
        self.auto_flush = false;
        self.wal.clone()
    }

    pub fn last_commit_seq(&self) -> u64 {
        self.last_commit_seq
    }

    fn table_name_by_id(&self, id: u64) -> Option<String> {
        self.tables
            .values()
            .find(|t| t.id == id)
            .map(|t| t.name.clone())
    }

    /// Semua tabel, urut nama (dipakai katalog).
    pub fn all_tables(&self) -> Vec<&Table> {
        let mut v: Vec<&Table> = self.tables.values().collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    pub fn table(&self, name: &str) -> Result<&Table, DbError> {
        self.tables.get(name).ok_or_else(|| no_table(name))
    }

    // ------------------------------ transaksi ------------------------------

    pub fn is_active(&self, tx: TxId) -> bool {
        self.txns.contains_key(&tx)
    }

    /// Apakah transaksi sudah mengubah data (dipakai saat demosi HA).
    pub fn txn_has_writes(&self, tx: TxId) -> bool {
        self.txns.get(&tx).map_or(false, |t| !t.touched.is_empty() || !t.ddl_log.is_empty())
    }

    pub fn transaction_failed(&self, tx: TxId) -> bool {
        self.txns.get(&tx).map_or(false, |t| t.failed)
    }

    pub fn mark_failed(&mut self, tx: TxId) {
        if let Some(t) = self.txns.get_mut(&tx) {
            t.failed = true;
        }
    }

    pub fn begin(&mut self, tx: TxId) -> QueryResult {
        self.txns.entry(tx).or_default();
        QueryResult::command("BEGIN")
    }

    /// COMMIT: semua perubahan ditulis ke WAL sebagai SATU record (atomik),
    /// baru setelah itu terlihat oleh transaksi lain.
    pub fn commit(&mut self, tx: TxId) -> Result<QueryResult, DbError> {
        let Some(t) = self.txns.get(&tx) else {
            return Ok(QueryResult::command("COMMIT"));
        };
        if t.failed {
            self.rollback(tx);
            return Ok(QueryResult::command("ROLLBACK"));
        }
        if let Some(wal) = &self.wal {
            let mut enc = TxnEncoder::default();
            for sql in &t.ddl_log {
                enc.sql(sql);
            }
            let mut cur: Option<&Table> = None;
            for (tid, slot) in &t.touched {
                if cur.map_or(true, |c| c.id != *tid) {
                    cur = self.tables.values().find(|tb| tb.id == *tid);
                }
                let Some(tb) = cur else { continue };
                let Some((_, before)) = tb.dirty.get(slot) else {
                    continue;
                };
                let rowid = tb.rowids[*slot];
                match (before, &tb.rows[*slot]) {
                    (None, Some(r)) => enc.insert(&tb.name, rowid, r),
                    (Some(_), Some(r)) => enc.update(&tb.name, rowid, r),
                    (Some(_), None) => enc.delete(&tb.name, rowid),
                    (None, None) => {}
                }
            }
            if enc.entries > 0 {
                let rec = enc.finish();
                let seq = wal.enqueue(&rec);
                self.last_commit_seq = seq;
                if let Some(h) = &self.repl {
                    self.last_repl_lsn = h.publish(rec);
                }
                if self.auto_flush {
                    if let Err(e) = wal.flush(seq) {
                        return Err(DbError::new("58030", format!("gagal menulis WAL: {}", e)));
                    }
                }
            }
        }
        let t = self.txns.remove(&tx).unwrap();
        let mut cur: Option<(u64, String)> = None;
        for (tid, slot) in &t.touched {
            if cur.as_ref().map_or(true, |c| c.0 != *tid) {
                cur = self.table_name_by_id(*tid).map(|n| (*tid, n));
            }
            if let Some(tb) = cur.as_ref().and_then(|(_, n)| self.tables.get_mut(n)) {
                tb.commit_slot(*slot);
            }
        }
        if self.txns.is_empty() {
            for tb in self.tables.values_mut() {
                tb.maybe_compact();
            }
        }
        Ok(QueryResult::command("COMMIT"))
    }

    pub fn rollback(&mut self, tx: TxId) -> QueryResult {
        let Some(t) = self.txns.remove(&tx) else {
            return QueryResult::command("ROLLBACK");
        };
        self.apply_undo(t.ddl_undo);
        let mut cur: Option<(u64, String)> = None;
        for (tid, slot) in t.touched.iter().rev() {
            if cur.as_ref().map_or(true, |c| c.0 != *tid) {
                cur = self.table_name_by_id(*tid).map(|n| (*tid, n));
            }
            if let Some(tb) = cur.as_ref().and_then(|(_, n)| self.tables.get_mut(n)) {
                tb.rollback_slot(*slot);
            }
        }
        QueryResult::command("ROLLBACK")
    }

    // ------------------------------ SAVEPOINT ------------------------------

    fn savepoint(&mut self, tx: TxId, name: &str) -> Result<QueryResult, DbError> {
        let t = self.txns.get_mut(&tx).ok_or_else(no_txn)?;
        let mark = SavepointMark {
            name: name.to_string(),
            touched: t.touched.len(),
            ddl_undo: t.ddl_undo.len(),
            ddl_log: t.ddl_log.len(),
            sp_log: t.sp_log.len(),
        };
        t.savepoints.push(mark);
        Ok(QueryResult::command("SAVEPOINT"))
    }

    fn release_savepoint(&mut self, tx: TxId, name: &str) -> Result<QueryResult, DbError> {
        let t = self.txns.get_mut(&tx).ok_or_else(no_txn)?;
        let i = t.savepoints.iter().rposition(|s| s.name == name).ok_or_else(|| no_sp(name))?;
        t.savepoints.truncate(i);
        if t.savepoints.is_empty() {
            t.sp_log.clear();
        }
        Ok(QueryResult::command("RELEASE"))
    }

    /// ROLLBACK TO SAVEPOINT: batalkan perubahan sesudah savepoint, transaksi tetap berjalan.
    fn rollback_to(&mut self, tx: TxId, name: &str) -> Result<QueryResult, DbError> {
        let t = self.txns.get_mut(&tx).ok_or_else(no_txn)?;
        let i = t.savepoints.iter().rposition(|s| s.name == name).ok_or_else(|| no_sp(name))?;
        t.savepoints.truncate(i + 1);
        let m = &t.savepoints[i];
        let new_touched = t.touched.split_off(m.touched);
        let log = t.sp_log.split_off(m.sp_log);
        let undo = t.ddl_undo.split_off(m.ddl_undo);
        t.ddl_log.truncate(m.ddl_log);
        t.failed = false;
        // DDL dibatalkan dulu agar tabel kembali ke bentuk saat savepoint
        self.apply_undo(undo);
        let fresh: HashSet<(u64, usize)> = new_touched.iter().copied().collect();
        for (tid, slot, image) in log.into_iter().rev() {
            if fresh.contains(&(tid, slot)) {
                continue;
            }
            if let Some(n) = self.table_name_by_id(tid) {
                if let Some(tb) = self.tables.get_mut(&n) {
                    tb.restore_image(slot, image);
                }
            }
        }
        for (tid, slot) in new_touched.into_iter().rev() {
            if let Some(n) = self.table_name_by_id(tid) {
                if let Some(tb) = self.tables.get_mut(&n) {
                    tb.rollback_slot(slot);
                }
            }
        }
        Ok(QueryResult::command("ROLLBACK"))
    }

    fn apply_undo(&mut self, undo: Vec<Undo>) {
        for u in undo.into_iter().rev() {
            match u {
                Undo::CreateTable(id, name) => {
                    if self.tables.get(&name).map(|x| x.id) == Some(id) {
                        self.tables.remove(&name);
                    }
                }
                Undo::DropTable(tb) => {
                    self.tables.insert(tb.name.clone(), tb);
                }
                Undo::CreateIndex { table, name } => {
                    if let Some(tb) = self.tables.get_mut(&table) {
                        tb.indexes.retain(|i| i.name != name);
                    }
                }
                Undo::DropIndex { table, index } => {
                    if let Some(tb) = self.tables.get_mut(&table) {
                        tb.indexes.push(index);
                    }
                }
                Undo::RestoreTable { current, old } => {
                    self.tables.remove(&current);
                    self.tables.insert(old.name.clone(), *old);
                }
                Undo::Users(u) => {
                    self.users = u;
                    self.auth_epoch += 1;
                }
                Undo::View(name, old) => match old {
                    Some(v) => {
                        self.views.insert(name, v);
                    }
                    None => {
                        self.views.remove(&name);
                    }
                },
            }
        }
    }

    fn log_ddl(&mut self, tx: TxId, stmt: &Statement, undo: Undo) {
        let has_wal = self.wal.is_some();
        if let Some(t) = self.txns.get_mut(&tx) {
            if has_wal {
                t.ddl_log.push(stmt.to_string());
            }
            t.ddl_undo.push(undo);
        }
    }

    // ------------------------------ eksekusi ------------------------------

    /// Jalankan SQL mentah (bisa berisi beberapa statement). Berguna untuk tes & embed.
    pub fn run_sql(&mut self, sql: &str) -> Result<Vec<QueryResult>, DbError> {
        let stmts = parse_sql(sql).map_err(syntax)?;
        stmts.iter().map(|s| self.execute(s, 0)).collect()
    }

    /// Jalankan statement apa pun atas nama transaksi/koneksi `tx`.
    /// Tanpa BEGIN, statement tulis dijalankan sebagai transaksi otomatis (autocommit).
    pub fn execute(&mut self, stmt: &Statement, tx: TxId) -> Result<QueryResult, DbError> {
        match stmt {
            Statement::Begin => return Ok(self.begin(tx)),
            Statement::Commit => return self.commit(tx),
            Statement::Rollback => return Ok(self.rollback(tx)),
            Statement::RollbackTo(n) => return self.rollback_to(tx, n),
            Statement::Savepoint(n) => {
                if self.transaction_failed(tx) {
                    return Err(DbError::new("25P02", "transaksi sudah gagal, perintah diabaikan sampai ROLLBACK"));
                }
                return self.savepoint(tx, n);
            }
            Statement::ReleaseSavepoint(n) => return self.release_savepoint(tx, n),
            Statement::Checkpoint => {
                if !self.txns.is_empty() {
                    return Err(DbError::new(
                        "55000",
                        "CHECKPOINT tidak bisa dijalankan saat ada transaksi aktif",
                    ));
                }
                self.checkpoint()?;
                return Ok(QueryResult::command("CHECKPOINT"));
            }
            _ => {}
        }
        if self.transaction_failed(tx) {
            return Err(DbError::new(
                "25P02",
                "transaksi sudah gagal, perintah diabaikan sampai ROLLBACK",
            ));
        }
        if stmt.is_read_only() {
            let r = self.execute_read(stmt, tx);
            if r.is_err() {
                self.mark_failed(tx);
            }
            return r;
        }
        let implicit = !self.txns.contains_key(&tx);
        if implicit {
            self.txns.insert(tx, Txn::default());
        }
        let r = self.execute_write(stmt, tx);
        if implicit {
            match &r {
                Ok(_) => {
                    self.commit(tx)?;
                }
                Err(_) => {
                    self.rollback(tx);
                }
            }
        } else if let Err(e) = &r {
            if e.wait_for.is_none() {
                self.mark_failed(tx);
            }
        }
        r
    }

    fn execute_write(&mut self, stmt: &Statement, tx: TxId) -> Result<QueryResult, DbError> {
        match stmt {
            Statement::CreateTable { .. } => self.create_table(tx, stmt),
            Statement::CreateUser { .. }
            | Statement::AlterUser { .. }
            | Statement::DropUser { .. }
            | Statement::Grant { .. } => self.exec_user_stmt(tx, stmt),
            Statement::Truncate(name) => self.truncate(tx, stmt, name),
            Statement::AlterTable { table, action } => self.alter_table(tx, stmt, table, action),
            Statement::CreateView { .. } => self.create_view(tx, stmt),
            Statement::DropView { name, if_exists } => self.drop_view(tx, stmt, name, *if_exists),
            Statement::DropTable { name, .. } if self.views.contains_key(name) => Err(DbError::new(
                "42809",
                format!("\"{}\" adalah VIEW; gunakan DROP VIEW", name),
            )),
            Statement::DropTable { name, if_exists } => {
                match self.tables.get(name) {
                    None if *if_exists => return Ok(QueryResult::command("DROP TABLE")),
                    None => return Err(no_table(name)),
                    Some(t) => {
                        if let Some(o) = t.other_owner(tx) {
                            return Err(DbError::wait(o));
                        }
                    }
                }
                if let Some(child) = self.referenced_by(name) {
                    return Err(DbError::new(
                        "2BP01",
                        format!("tabel \"{}\" dirujuk FOREIGN KEY dari tabel \"{}\"; hapus tabel itu dulu", name, child),
                    ));
                }
                let t = self.tables.remove(name).unwrap();
                self.log_ddl(tx, stmt, Undo::DropTable(t));
                Ok(QueryResult::command("DROP TABLE"))
            }
            Statement::CreateIndex {
                name,
                table,
                columns,
                if_not_exists,
                unique,
            } => {
                if self
                    .tables
                    .values()
                    .any(|t| t.indexes.iter().any(|i| i.name == *name))
                {
                    if *if_not_exists {
                        return Ok(QueryResult::command("CREATE INDEX"));
                    }
                    return Err(DbError::new(
                        "42P07",
                        format!("index \"{}\" sudah ada", name),
                    ));
                }
                let t = self.tables.get_mut(table).ok_or_else(|| no_table(table))?;
                if let Some(o) = t.other_owner(tx) {
                    return Err(DbError::wait(o));
                }
                let mut cols = Vec::with_capacity(columns.len());
                for column in columns {
                    cols.push(t.col_index(column).ok_or_else(|| {
                        DbError::new("42703", format!("kolom \"{}\" tidak ada", column))
                    })?);
                }
                let mut idx = Index::new(name.clone(), cols, *unique, false);
                if *unique {
                    if let Some(v) = index_dup(&t.rows, &idx) {
                        return Err(DbError::new(
                            "23505",
                            format!("tidak bisa membuat UNIQUE index \"{}\": nilai {} duplikat", name, v),
                        ));
                    }
                }
                for (s, r) in t.rows.iter().enumerate() {
                    if let Some(r) = r {
                        idx.set.insert((idx.key_of(r), s));
                    }
                }
                for (s, (_, before)) in &t.dirty {
                    if let Some(b) = before {
                        idx.set.insert((idx.key_of(b), *s));
                    }
                }
                t.indexes.push(idx);
                self.log_ddl(
                    tx,
                    stmt,
                    Undo::CreateIndex {
                        table: table.clone(),
                        name: name.clone(),
                    },
                );
                Ok(QueryResult::command("CREATE INDEX"))
            }
            Statement::DropIndex { name, if_exists } => {
                let found = self
                    .tables
                    .values()
                    .find(|t| t.indexes.iter().any(|i| i.name == *name))
                    .map(|t| t.name.clone());
                let Some(tname) = found else {
                    if *if_exists {
                        return Ok(QueryResult::command("DROP INDEX"));
                    }
                    return Err(DbError::new(
                        "42704",
                        format!("index \"{}\" tidak ada", name),
                    ));
                };
                let t = self.tables.get_mut(&tname).unwrap();
                if let Some(o) = t.other_owner(tx) {
                    return Err(DbError::wait(o));
                }
                let pos = t.indexes.iter().position(|i| i.name == *name).unwrap();
                let index = t.indexes.remove(pos);
                self.log_ddl(
                    tx,
                    stmt,
                    Undo::DropIndex {
                        table: tname,
                        index,
                    },
                );
                Ok(QueryResult::command("DROP INDEX"))
            }
            Statement::Insert {
                table,
                columns,
                rows,
                select,
                on_conflict,
                returning,
            } => {
                let mut rows: Cow<Vec<Vec<Expr>>> = Cow::Borrowed(rows);
                if let Some(q) = select {
                    let r = self.run_select(q, tx)?;
                    rows = Cow::Owned(
                        r.rows
                            .into_iter()
                            .map(|row| row.into_iter().map(Expr::Literal).collect())
                            .collect(),
                    );
                } else if rows.iter().flatten().any(|e| e.has_subquery()) {
                    let mut owned = rows.into_owned();
                    for e in owned.iter_mut().flatten() {
                        self.resolve_subqueries(e, tx, &Default::default(), false)?;
                    }
                    rows = Cow::Owned(owned);
                }
                self.with_table(table, |db, t| {
                    db.exec_insert(tx, t, columns, &rows, on_conflict.as_ref(), returning)
                })
            }
            Statement::Update {
                table,
                assignments,
                filter,
                returning,
            } => {
                let mut assignments: Cow<Vec<(String, Expr)>> = Cow::Borrowed(assignments);
                let mut filter: Cow<Option<Expr>> = Cow::Borrowed(filter);
                let mut extra = None;
                let has_sq = assignments.iter().any(|(_, e)| e.has_subquery())
                    || filter.as_ref().as_ref().map_or(false, |f| f.has_subquery());
                if has_sq {
                    let (a, f) = (assignments.to_mut(), filter.to_mut());
                    let mut exprs: Vec<&mut Expr> = a.iter_mut().map(|(_, e)| e).collect();
                    exprs.extend(f.iter_mut());
                    extra = self.prepare_dml_subqueries(tx, table, exprs)?;
                }
                self.with_table(table, |db, t| {
                    db.exec_update(tx, t, &assignments, filter.as_ref().as_ref(), returning, extra.as_ref())
                })
            }
            Statement::Delete { table, filter, returning } => {
                let mut filter: Cow<Option<Expr>> = Cow::Borrowed(filter);
                let mut extra = None;
                if filter.as_ref().as_ref().map_or(false, |f| f.has_subquery()) {
                    extra = self.prepare_dml_subqueries(tx, table, filter.to_mut().iter_mut().collect())?;
                }
                self.with_table(table, |db, t| {
                    db.exec_delete(tx, t, filter.as_ref().as_ref(), returning, extra.as_ref())
                })
            }
            other => Err(DbError::new(
                "0A000",
                format!("statement tidak didukung: {:?}", other),
            )),
        }
    }

    /// Jalankan statement yang hanya membaca (cukup read-lock, bisa paralel).
    pub fn execute_read(&self, stmt: &Statement, tx: TxId) -> Result<QueryResult, DbError> {
        match stmt {
            Statement::Select(s) => self.run_select(s, tx),
            Statement::Set => Ok(QueryResult::command("SET")),
            Statement::Deallocate(_) => Ok(QueryResult::command("DEALLOCATE")),
            Statement::Show(name) => Ok(QueryResult {
                columns: Some(vec![(show_column(name), DataType::Text)]),
                rows: vec![vec![Value::Text(if name == "ha_status" {
                    crate::repl::status_text()
                } else {
                    show_value(name).into()
                })]],
                tag: "SHOW".into(),
            }),
            Statement::Catalog { sql, columns } => Ok(crate::catalog::answer(self, sql, columns)),
            Statement::ShowTables => {
                let mut names: Vec<&String> = self.tables.keys().collect();
                names.sort();
                let rows: Vec<Vec<Value>> = names
                    .into_iter()
                    .map(|n| vec![Value::Text(n.clone())])
                    .collect();
                Ok(QueryResult {
                    columns: Some(vec![("table_name".into(), DataType::Text)]),
                    tag: format!("SELECT {}", rows.len()),
                    rows,
                })
            }
            _ => Err(DbError::new("25006", "statement ini butuh akses tulis")),
        }
    }

    // ------------------------------ describe ------------------------------

    /// Kolom hasil sebuah statement tanpa menjalankannya (untuk Describe di protokol).
    pub fn describe(&self, stmt: &Statement) -> Result<Option<Vec<(String, DataType)>>, DbError> {
        let stmt = stmt
            .bind_params(&vec![Value::Null; stmt.max_param()])
            .map_err(syntax)?;
        match &stmt {
            Statement::Select(s) => Ok(self.describe_select(s)?.columns),
            Statement::Insert { table, returning, .. }
            | Statement::Update { table, returning, .. }
            | Statement::Delete { table, returning, .. }
                if !returning.is_empty() =>
            {
                let t = self.table(table)?;
                let outs = expand_items(returning, &t.columns)?;
                Ok(Some(
                    outs.iter()
                        .map(|(n, e)| (n.clone(), expr_type(e, &t.columns)))
                        .collect(),
                ))
            }
            Statement::ShowTables => Ok(Some(vec![("table_name".into(), DataType::Text)])),
            Statement::Show(name) => Ok(Some(vec![(show_column(name), DataType::Text)])),
            Statement::Catalog { columns, .. } => Ok(Some(
                columns
                    .iter()
                    .map(|c| (c.clone(), DataType::Text))
                    .collect(),
            )),
            _ => Ok(None),
        }
    }

    /// Tebak tipe tiap parameter $n dari konteksnya (mis. `id = $1` -> tipe kolom id).
    pub fn infer_param_types(&self, stmt: &Statement, n: usize) -> Vec<DataType> {
        let mut types: Vec<Option<DataType>> = vec![None; n];
        let table_name = match stmt {
            Statement::Select(s) => s.from.as_deref(),
            Statement::Insert { table, .. }
            | Statement::Update { table, .. }
            | Statement::Delete { table, .. } => Some(table.as_str()),
            _ => None,
        };
        let cols: &[Column] = table_name
            .and_then(|t| self.tables.get(t))
            .map(|t| &t.columns[..])
            .unwrap_or(NO_COLUMNS);
        let col_type = |name: &str| cols.iter().find(|c| c.name == plain_name(name)).map(|c| c.dtype);
        let mut found: Vec<(usize, DataType)> = Vec::new();

        match stmt {
            Statement::Insert { columns, rows, .. } => {
                let targets: Vec<Option<DataType>> = match columns {
                    Some(cs) => cs.iter().map(|c| col_type(c)).collect(),
                    None => cols.iter().map(|c| Some(c.dtype)).collect(),
                };
                for r in rows {
                    for (i, e) in r.iter().enumerate() {
                        if let (Expr::Param(k), Some(Some(t))) = (e, targets.get(i)) {
                            found.push((*k, *t));
                        }
                    }
                }
            }
            Statement::Update { assignments, .. } => {
                for (c, e) in assignments {
                    if let (Expr::Param(k), Some(t)) = (e, col_type(c)) {
                        found.push((*k, t));
                    }
                }
            }
            Statement::Select(s) => {
                for e in s.limit.iter().chain(s.offset.iter()) {
                    if let Expr::Param(k) = e {
                        found.push((*k, DataType::Int));
                    }
                }
            }
            _ => {}
        }
        let mut c = stmt.clone();
        c.for_each_expr_mut(&mut |e| match e {
            Expr::Binary(l, op, r) if *op != BinOp::And && *op != BinOp::Or => match (&**l, &**r) {
                (Expr::Column(c), Expr::Param(k)) | (Expr::Param(k), Expr::Column(c)) => {
                    if let Some(t) = col_type(c) {
                        found.push((
                            *k,
                            if *op == BinOp::Concat {
                                DataType::Text
                            } else {
                                t
                            },
                        ));
                    }
                }
                _ => {}
            },
            Expr::InList(x, list, _) => {
                if let Expr::Column(c) = &**x {
                    if let Some(t) = col_type(c) {
                        for item in list {
                            if let Expr::Param(k) = item {
                                found.push((*k, t));
                            }
                        }
                    }
                }
            }
            Expr::Like(_, r, _) => {
                if let Expr::Param(k) = &**r {
                    found.push((*k, DataType::Text));
                }
            }
            Expr::Cast(x, t) => {
                if let Expr::Param(k) = &**x {
                    found.push((*k, *t));
                }
            }
            _ => {}
        });
        for (k, t) in found {
            if k >= 1 && k <= n && types[k - 1].is_none() {
                types[k - 1] = Some(t);
            }
        }
        types
            .into_iter()
            .map(|t| t.unwrap_or(DataType::Text))
            .collect()
    }

    // ------------------------------- INSERT -------------------------------

    /// Ambil tabel keluar dari katalog selama statement berjalan, agar tabel lain
    /// (untuk cek FOREIGN KEY) tetap bisa dibaca. Selalu dikembalikan.
    fn with_table<R>(
        &mut self,
        name: &str,
        f: impl FnOnce(&mut Database, &mut Table) -> Result<R, DbError>,
    ) -> Result<R, DbError> {
        let (key, mut t) = self.tables.remove_entry(name).ok_or_else(|| no_table(name))?;
        let r = f(self, &mut t);
        self.tables.insert(key, t);
        r
    }

    fn exec_delete(
        &mut self,
        tx: TxId,
        t: &mut Table,
        filter: Option<&Expr>,
        returning: &[SelectItem],
        extra: Option<&DmlExtra>,
    ) -> Result<QueryResult, DbError> {
        let mut slots = Vec::new();
        if let Some(ex) = extra {
            // subquery berkorelasi: nilai __sqN per slot sudah dihitung
            let cols = ex.columns(&t.columns);
            let filter = filter.map(|f| bind(f, &cols)).transpose()?;
            for (s, vals) in &ex.values {
                let Some(row) = t.visible(*s, tx) else { continue };
                let full: Vec<Value> = row.iter().cloned().chain(vals.iter().cloned()).collect();
                if passes_ref(filter.as_ref(), &full)? {
                    if let Some(o) = t.conflict(*s, tx) {
                        return Err(DbError::wait(o));
                    }
                    slots.push(*s);
                }
            }
            slots.sort_unstable();
            return self.apply_delete(tx, t, slots, returning);
        }
        let filter = filter.map(|f| bind(f, &t.columns)).transpose()?;
        t.for_each_match(tx, filter.as_ref(), |s, _| {
            if let Some(o) = t.conflict(s, tx) {
                return Err(DbError::wait(o));
            }
            slots.push(s);
            Ok(true)
        })?;
        self.apply_delete(tx, t, slots, returning)
    }

    /// Hapus slot-slot tertentu (dipakai DELETE dan ON DELETE CASCADE).
    fn apply_delete(
        &mut self,
        tx: TxId,
        t: &mut Table,
        mut slots: Vec<usize>,
        returning: &[SelectItem],
    ) -> Result<QueryResult, DbError> {
        // slot yang sudah tidak terlihat (mis. sudah terhapus lewat cascade lain) dilewati
        slots.retain(|s| t.visible(*s, tx).is_some());
        let referenced = self.is_referenced(t);
        if referenced {
            let skip: HashSet<usize> = slots.iter().copied().collect();
            let old: Vec<&[Value]> = slots.iter().filter_map(|s| t.rows[*s].as_deref()).collect();
            self.fk_check_parent(tx, t, &old, &skip, None, 0)?;
        }
        let mut result = QueryResult::command(format!("DELETE {}", slots.len()));
        if !returning.is_empty() {
            let old: Vec<&[Value]> = slots.iter().filter_map(|s| t.rows[*s].as_deref()).collect();
            returning_rows(&mut result, returning, &t.columns, &old)?;
        }
        let old_rows: Vec<(Vec<Value>, Option<Vec<Value>>)> = if referenced {
            slots.iter().filter_map(|s| t.rows[*s].clone()).map(|r| (r, None)).collect()
        } else {
            Vec::new()
        };
        let txn = self.txns.get_mut(&tx).expect("transaksi aktif");
        for &s in &slots {
            if !txn.savepoints.is_empty() {
                txn.sp_log.push((t.id, s, t.rows[s].clone()));
            }
            if t.tx_delete(tx, s) {
                txn.touched.push((t.id, s));
            }
        }
        if !old_rows.is_empty() {
            self.fk_cascade(tx, t, &old_rows, 0, None)?;
        }
        Ok(result)
    }

    fn exec_insert(
        &mut self,
        tx: TxId,
        t: &mut Table,
        columns: &Option<Vec<String>>,
        rows: &[Vec<Expr>],
        on_conflict: Option<&OnConflict>,
        returning: &[SelectItem],
    ) -> Result<QueryResult, DbError> {
        let ncols = t.columns.len();
        let targets: Vec<usize> = match columns {
            Some(cs) => {
                let mut v = Vec::new();
                for c in cs {
                    let i = t.col_index(c).ok_or_else(|| {
                        DbError::new("42703", format!("kolom \"{}\" tidak ada", c))
                    })?;
                    if v.contains(&i) {
                        return Err(DbError::new(
                            "42701",
                            format!("kolom \"{}\" ditulis dua kali", c),
                        ));
                    }
                    v.push(i);
                }
                v
            }
            None => (0..ncols).collect(),
        };
        let mut serial = t.next_serial;
        let mut batch_keys: HashSet<Key> = HashSet::new();
        let mut new_rows = Vec::with_capacity(rows.len());
        let mut upserts: Vec<(usize, Vec<Value>)> = Vec::new();
        // nilai DEFAULT untuk kolom yang tidak disebut (volatile seperti now() dihitung sekali per statement)
        let mut defaults = vec![Value::Null; ncols];
        for (ci, c) in t.columns.iter().enumerate() {
            if c.default.is_some() && !targets.contains(&ci) {
                defaults[ci] = ddl::default_value(c)?;
            }
        }
        let checks = t.bound_checks()?;
        for r in rows {
            if r.len() > targets.len() || (columns.is_some() && r.len() != targets.len()) {
                return Err(DbError::new(
                    "42601",
                    "jumlah nilai tidak sama dengan jumlah kolom",
                ));
            }
            let mut row = defaults.clone();
            for (e, &ci) in r.iter().zip(&targets) {
                let v = match e {
                    Expr::Literal(v) => v.clone(),
                    e if ddl::is_default_marker(e) => ddl::default_value(&t.columns[ci])?,
                    e => eval(&bind(e, NO_COLUMNS)?, &[])?,
                };
                row[ci] = coerce(v, t.columns[ci].dtype)
                    .map_err(|m| data_err(format!("{} (kolom \"{}\")", m, t.columns[ci].name)))?;
            }
            for (ci, c) in t.columns.iter().enumerate() {
                if c.auto_increment {
                    match row[ci] {
                        Value::Null => {
                            row[ci] = Value::Int(serial);
                            serial += 1;
                        }
                        Value::Int(v) => serial = serial.max(v.saturating_add(1)),
                        _ => {}
                    }
                }
                if c.not_null && row[ci].is_null() {
                    return Err(DbError::new(
                        "23502",
                        format!("kolom \"{}\" tidak boleh NULL", c.name),
                    ));
                }
            }
            if let Some(oc) = on_conflict {
                match t.find_conflict(tx, &row, oc.target.as_deref(), &new_rows)? {
                    Conflict::None => {}
                    Conflict::Batch => {
                        if matches!(oc.action, ConflictAction::Nothing) {
                            continue;
                        }
                        return Err(DbError::new(
                            "21000",
                            "ON CONFLICT DO UPDATE tidak bisa mengubah baris yang sama dua kali dalam satu perintah",
                        ));
                    }
                    Conflict::Existing(slot) => {
                        if let ConflictAction::Update(assigns, cond) = &oc.action {
                            if upserts.iter().any(|(s, _)| *s == slot) {
                                return Err(DbError::new(
                                    "21000",
                                    "ON CONFLICT DO UPDATE tidak bisa mengubah baris yang sama dua kali dalam satu perintah",
                                ));
                            }
                            let old = t.rows[slot].as_deref().unwrap();
                            if let Some(new) = upsert_row(t, old, &row, assigns, cond.as_ref())? {
                                Table::verify_checks(&checks, &new)?;
                                upserts.push((slot, new));
                            }
                        }
                        continue;
                    }
                }
            }
            if let Some(pk) = t.pk {
                let k = row[pk].key();
                if let Some(&s) = t.pk_index.get(&k) {
                    if let Some(o) = t.conflict(s, tx) {
                        return Err(DbError::wait(o));
                    }
                    if matches!(&t.rows[s], Some(r) if r[pk].key() == k) {
                        return Err(DbError::new(
                            "23505",
                            format!("duplikat primary key: {} = {}", t.columns[pk].name, row[pk]),
                        ));
                    }
                }
                if !batch_keys.insert(k) {
                    return Err(DbError::new(
                        "23505",
                        format!("duplikat primary key: {} = {}", t.columns[pk].name, row[pk]),
                    ));
                }
            }
            Table::verify_checks(&checks, &row)?;
            new_rows.push(row);
        }
        if t.has_unique() || t.has_fk() {
            let refs: Vec<&[Value]> = new_rows.iter().map(|r| &r[..]).collect();
            t.unique_check(tx, &refs, &HashSet::new(), None)?;
            if t.has_fk() {
                self.fk_check_child(tx, t, &refs, None)?;
            }
        }
        if !upserts.is_empty() {
            let skip: HashSet<usize> = upserts.iter().map(|(s, _)| *s).collect();
            let refs: Vec<&[Value]> = upserts.iter().map(|(_, r)| &r[..]).collect();
            if let Some(pk) = t.pk {
                let mut seen = HashSet::new();
                for (s, r) in &upserts {
                    let k = r[pk].key();
                    if t.rows[*s].as_ref().map(|o| o[pk].key()) != Some(k.clone()) && t.pk_index.contains_key(&k) || !seen.insert(k) {
                        return Err(DbError::new("23505", format!("duplikat primary key: {}", r[pk])));
                    }
                }
            }
            t.unique_check(tx, &refs, &skip, None)?;
            if t.has_fk() {
                self.fk_check_child(tx, t, &refs, None)?;
            }
        }
        // seperti sequence PostgreSQL: nilai SERIAL tidak dikembalikan saat ROLLBACK
        t.next_serial = serial;

        let mut result = QueryResult::command(format!("INSERT 0 {}", new_rows.len() + upserts.len()));
        if !returning.is_empty() {
            let all: Vec<&[Value]> = new_rows.iter().chain(upserts.iter().map(|(_, r)| r)).map(|r| &r[..]).collect();
            returning_rows(&mut result, returning, &t.columns, &all)?;
        }
        let txn = self.txns.get_mut(&tx).expect("transaksi aktif");
        for (slot, new) in upserts {
            if !txn.savepoints.is_empty() {
                txn.sp_log.push((t.id, slot, t.rows[slot].clone()));
            }
            if t.tx_update(tx, slot, new) {
                txn.touched.push((t.id, slot));
            }
        }
        txn.touched.reserve(new_rows.len());
        for r in new_rows {
            let slot = t.tx_insert(tx, r);
            txn.touched.push((t.id, slot));
        }
        Ok(result)
    }

    // ------------------------------- UPDATE -------------------------------

    fn exec_update(
        &mut self,
        tx: TxId,
        t: &mut Table,
        assignments: &[(String, Expr)],
        filter: Option<&Expr>,
        returning: &[SelectItem],
        extra: Option<&DmlExtra>,
    ) -> Result<QueryResult, DbError> {
        let ext_cols;
        let bcols: &[Column] = match extra {
            Some(ex) => {
                ext_cols = ex.columns(&t.columns);
                &ext_cols
            }
            None => &t.columns,
        };
        let ncols = t.columns.len();
        let mut assigns = Vec::new();
        for (c, e) in assignments {
            let ci = t
                .col_index(c)
                .ok_or_else(|| DbError::new("42703", format!("kolom \"{}\" tidak ada", c)))?;
            let e = if ddl::is_default_marker(e) {
                Expr::Literal(ddl::default_value(&t.columns[ci])?)
            } else {
                bind(e, bcols)?
            };
            assigns.push((ci, e));
        }
        let filter = filter.map(|f| bind(f, bcols)).transpose()?;
        let checks = t.bound_checks()?;
        let mut changes: Vec<(usize, Vec<Value>)> = Vec::new();
        {
            let tr: &Table = t;
            let cols = &tr.columns;
            let mut handle = |slot: usize, row: &[Value]| -> Result<bool, DbError> {
                if let Some(o) = tr.conflict(slot, tx) {
                    return Err(DbError::wait(o));
                }
                let mut new = row[..ncols].to_vec();
                for (ci, e) in &assigns {
                    let v = eval(e, row)?;
                    let v = coerce(v, cols[*ci].dtype)
                        .map_err(|m| data_err(format!("{} (kolom \"{}\")", m, cols[*ci].name)))?;
                    if cols[*ci].not_null && v.is_null() {
                        return Err(DbError::new(
                            "23502",
                            format!("kolom \"{}\" tidak boleh NULL", cols[*ci].name),
                        ));
                    }
                    new[*ci] = v;
                }
                Table::verify_checks(&checks, &new)?;
                changes.push((slot, new));
                Ok(true)
            };
            match extra {
                Some(ex) => {
                    for (s, vals) in &ex.values {
                        let Some(row) = tr.visible(*s, tx) else { continue };
                        let full: Vec<Value> = row.iter().cloned().chain(vals.iter().cloned()).collect();
                        if passes_ref(filter.as_ref(), &full)? {
                            handle(*s, &full)?;
                        }
                    }
                    changes.sort_unstable_by_key(|(s, _)| *s);
                }
                None => tr.for_each_match(tx, filter.as_ref(), handle)?,
            }
        }
        let changed: Vec<usize> = assigns.iter().map(|(c, _)| *c).collect();
        self.apply_update(tx, t, changes, &changed, returning, false)
    }

    /// Terapkan versi baru baris-baris tertentu (UPDATE dan ON UPDATE CASCADE / SET NULL).
    /// `cascade`: perubahan berasal dari aksi FOREIGN KEY (nilai induk sudah pasti valid).
    fn apply_update(
        &mut self,
        tx: TxId,
        t: &mut Table,
        changes: Vec<(usize, Vec<Value>)>,
        changed: &[usize],
        returning: &[SelectItem],
        cascade: bool,
    ) -> Result<QueryResult, DbError> {
        if let Some(pk) = t.pk {
            if changed.contains(&pk) {
                let updated: HashSet<usize> = changes.iter().map(|(s, _)| *s).collect();
                let mut seen = HashSet::new();
                for (_, new) in &changes {
                    let k = new[pk].key();
                    if let Some(&s) = t.pk_index.get(&k) {
                        if !updated.contains(&s) {
                            if let Some(o) = t.conflict(s, tx) {
                                return Err(DbError::wait(o));
                            }
                            if matches!(&t.rows[s], Some(r) if r[pk].key() == k) {
                                return Err(DbError::new(
                                    "23505",
                                    format!("duplikat primary key: {}", new[pk]),
                                ));
                            }
                        }
                    }
                    if !seen.insert(k) {
                        return Err(DbError::new(
                            "23505",
                            format!("duplikat primary key: {}", new[pk]),
                        ));
                    }
                }
            }
        }
        let referenced = self.is_referenced(t);
        if t.has_unique() || t.has_fk() || referenced {
            let skip: HashSet<usize> = changes.iter().map(|(s, _)| *s).collect();
            let refs: Vec<&[Value]> = changes.iter().map(|(_, r)| &r[..]).collect();
            t.unique_check(tx, &refs, &skip, Some(changed))?;
            if t.has_fk() && !cascade {
                self.fk_check_child(tx, t, &refs, Some(changed))?;
            }
            if referenced {
                // hanya baris yang nilai kolom rujukannya benar-benar berubah
                let old: Vec<&[Value]> = changes
                    .iter()
                    .filter_map(|(s, new)| {
                        let o = t.rows[*s].as_deref()?;
                        changed.iter().any(|c| o[*c].key() != new[*c].key()).then_some(o)
                    })
                    .collect();
                if !old.is_empty() {
                    self.fk_check_parent(tx, t, &old, &skip, Some(changed), 1)?;
                }
            }
        }
        let mut result = QueryResult::command(format!("UPDATE {}", changes.len()));
        if !returning.is_empty() {
            let rows: Vec<&[Value]> = changes.iter().map(|(_, r)| &r[..]).collect();
            returning_rows(&mut result, returning, &t.columns, &rows)?;
        }
        // pasangan (lama, baru) yang nilai kolom rujukannya berubah, untuk ON UPDATE CASCADE
        let pairs: Vec<(Vec<Value>, Option<Vec<Value>>)> = if referenced {
            changes
                .iter()
                .filter_map(|(s, new)| {
                    let o = t.rows[*s].as_deref()?;
                    changed
                        .iter()
                        .any(|c| o[*c].key() != new[*c].key())
                        .then(|| (o.to_vec(), Some(new.clone())))
                })
                .collect()
        } else {
            Vec::new()
        };
        let txn = self.txns.get_mut(&tx).expect("transaksi aktif");
        for (slot, new) in changes {
            if !txn.savepoints.is_empty() {
                txn.sp_log.push((t.id, slot, t.rows[slot].clone()));
            }
            if t.tx_update(tx, slot, new) {
                txn.touched.push((t.id, slot));
            }
        }
        if !pairs.is_empty() {
            self.fk_cascade(tx, t, &pairs, 1, Some(changed))?;
        }
        Ok(result)
    }

    // ------------------------------- SELECT -------------------------------

    fn plan_select<'a>(&self, s: &Select, table: Option<&'a Table>) -> Result<SelectPlan<'a>, DbError> {
        let cols = table.map(|t| &t.columns[..]).unwrap_or(NO_COLUMNS);
        let outputs = expand_items(&s.items, cols)?;
        let types = outputs.iter().map(|(_, e)| expr_type(e, cols)).collect();
        let filter = s.filter.as_ref().map(|f| bind(f, cols)).transpose()?;
        if let Some(f) = &filter {
            if contains_aggregate(f) {
                return Err(DbError::new(
                    "42803",
                    "fungsi agregat tidak boleh dipakai di WHERE",
                ));
            }
        }
        let having = s.having.as_ref().map(|h| bind(h, cols)).transpose()?;
        let aggregate = !s.group_by.is_empty()
            || having.is_some()
            || outputs.iter().any(|(_, e)| contains_aggregate(e));
        Ok(SelectPlan {
            table,
            outputs,
            types,
            filter,
            having,
            aggregate,
        })
    }

    fn run_select_on(&self, s: &Select, tx: TxId, table: Option<&Table>) -> Result<QueryResult, DbError> {
        let plan = self.plan_select(s, table)?;
        let cols = plan.table.map(|t| &t.columns[..]).unwrap_or(NO_COLUMNS);
        let limit = const_usize(s.limit.as_ref(), "LIMIT")?;
        let offset = const_usize(s.offset.as_ref(), "OFFSET")?.unwrap_or(0);

        // kunci ORDER BY: posisi output, alias output, atau ekspresi atas kolom tabel
        enum SortKey {
            Out(usize),
            Src(Expr),
        }
        let mut order = Vec::new();
        for o in &s.order_by {
            let key = match &o.expr {
                Expr::Literal(Value::Int(n)) => {
                    let n = *n as usize;
                    if n == 0 || n > plan.outputs.len() {
                        return Err(DbError::new(
                            "42P10",
                            format!("posisi ORDER BY {} di luar jangkauan", n),
                        ));
                    }
                    SortKey::Out(n - 1)
                }
                Expr::Column(name) if plan.outputs.iter().any(|(n, _)| n == name) => {
                    SortKey::Out(plan.outputs.iter().position(|(n, _)| n == name).unwrap())
                }
                e => {
                    let b = bind(e, cols)?;
                    match plan.outputs.iter().position(|(_, oe)| *oe == b) {
                        Some(i) => SortKey::Out(i),
                        None if plan.aggregate => {
                            return Err(DbError::new(
                                "42803",
                                "ORDER BY pada query agregat harus memakai kolom output",
                            ))
                        }
                        None => SortKey::Src(b),
                    }
                }
            };
            order.push((key, o.desc));
        }

        let project = |row: &[Value]| -> Result<Vec<Value>, DbError> {
            plan.outputs.iter().map(|(_, e)| eval(e, row)).collect()
        };

        let mut rows: Vec<Vec<Value>>;
        if plan.aggregate {
            rows = self.aggregate(s, &plan, cols, tx)?;
            if !order.is_empty() {
                rows.sort_by(|a, b| {
                    for (k, desc) in &order {
                        if let SortKey::Out(i) = k {
                            let c = order_cmp(&a[*i], &b[*i]);
                            if c != Ordering::Equal {
                                return if *desc { c.reverse() } else { c };
                            }
                        }
                    }
                    Ordering::Equal
                });
            }
        } else if order.is_empty() {
            let need = limit.map(|l| l.saturating_add(offset));
            rows = Vec::new();
            if need == Some(0) {
                // LIMIT 0
            } else if let Some(t) = plan.table {
                t.for_each_match(tx, plan.filter.as_ref(), |_, row| {
                    rows.push(project(row)?);
                    Ok(need.map_or(true, |n| rows.len() < n))
                })?;
            } else {
                let ok = match &plan.filter {
                    Some(f) => eval(f, &[])?.truthy() == Some(true),
                    None => true,
                };
                if ok {
                    rows.push(project(&[])?);
                }
            }
        } else {
            let key_exprs: Vec<&Expr> = order
                .iter()
                .map(|(k, _)| match k {
                    SortKey::Out(i) => &plan.outputs[*i].1,
                    SortKey::Src(e) => e,
                })
                .collect();
            let descs: Vec<bool> = order.iter().map(|(_, d)| *d).collect();
            let cmp_keys = |a: &[Value], b: &[Value]| -> Ordering {
                for i in 0..descs.len() {
                    let c = order_cmp(&a[i], &b[i]);
                    if c != Ordering::Equal {
                        return if descs[i] { c.reverse() } else { c };
                    }
                }
                Ordering::Equal
            };
            let need = limit.map(|l| l.saturating_add(offset));
            // Top-N: simpan hanya N kunci terbaik (kunci, slot); proyeksi kolom dilakukan di akhir
            let topn = |keyed: &mut Vec<(Vec<Value>, usize)>,
                        slot: usize,
                        row: &[Value],
                        n: usize|
             -> Result<(), DbError> {
                if keyed.len() == n {
                    // tolak cepat baris yang tidak masuk N teratas
                    let k0 = eval_cow(key_exprs[0], row)?;
                    let mut c = order_cmp(&k0, &keyed[n - 1].0[0]);
                    if descs[0] {
                        c = c.reverse();
                    }
                    if c == Ordering::Greater || (c == Ordering::Equal && key_exprs.len() == 1) {
                        return Ok(());
                    }
                }
                let mut keys = Vec::with_capacity(key_exprs.len());
                for e in &key_exprs {
                    keys.push(eval(e, row)?);
                }
                let pos = keyed.partition_point(|(k, _)| cmp_keys(k, &keys) != Ordering::Greater);
                if pos < n {
                    keyed.insert(pos, (keys, slot));
                    keyed.truncate(n);
                }
                Ok(())
            };
            let mut keyed: Vec<(Vec<Value>, usize)> = Vec::new();
            match (plan.table, need) {
                (_, Some(0)) => {}
                (Some(t), Some(n)) if n <= 10_000 => {
                    let parts =
                        t.par_scan(tx, plan.filter.as_ref(), Vec::new, |p, slot, row| {
                            topn(p, slot, row, n)
                        })?;
                    for p in parts {
                        keyed.extend(p);
                    }
                    keyed.sort_by(|a, b| cmp_keys(&a.0, &b.0).then(a.1.cmp(&b.1)));
                    keyed.truncate(n);
                }
                (Some(t), _) => {
                    t.for_each_match(tx, plan.filter.as_ref(), |slot, r| {
                        let mut keys = Vec::with_capacity(key_exprs.len());
                        for e in &key_exprs {
                            keys.push(eval(e, r)?);
                        }
                        keyed.push((keys, slot));
                        Ok(true)
                    })?;
                    keyed.sort_by(|a, b| cmp_keys(&a.0, &b.0));
                }
                (None, _) => {
                    let mut keys = Vec::new();
                    for e in &key_exprs {
                        keys.push(eval(e, &[])?);
                    }
                    keyed.push((keys, usize::MAX));
                }
            }
            rows = Vec::new();
            let empty: [Value; 0] = [];
            for (_, slot) in keyed.iter().skip(offset).take(limit.unwrap_or(usize::MAX)) {
                let row: &[Value] = match plan.table {
                    Some(t) if *slot != usize::MAX => t.visible(*slot, tx).unwrap_or(&empty),
                    _ => &empty,
                };
                rows.push(project(row)?);
            }
        }

        let sliced = !plan.aggregate && !order.is_empty();
        if !sliced {
            let start = offset.min(rows.len());
            rows.drain(..start);
            if let Some(l) = limit {
                rows.truncate(l);
            }
        }
        Ok(QueryResult {
            columns: Some(
                plan.outputs
                    .iter()
                    .map(|(n, _)| n.clone())
                    .zip(plan.types.iter().copied())
                    .collect(),
            ),
            tag: format!("SELECT {}", rows.len()),
            rows,
        })
    }

    fn aggregate(
        &self,
        s: &Select,
        plan: &SelectPlan,
        cols: &[Column],
        tx: TxId,
    ) -> Result<Vec<Vec<Value>>, DbError> {
        // Pisahkan fungsi agregat dari ekspresi output, mis. sum(debit) - sum(kredit):
        // tiap agregat dihitung sekali, hasilnya dibaca lewat kolom virtual #(ncols + j).
        let ncols = cols.len();
        let mut specs: Vec<OutSpec> = Vec::new();
        let mut outs: Vec<Expr> = Vec::with_capacity(plan.outputs.len());
        for (_, e) in &plan.outputs {
            outs.push(extract_aggregates(e, ncols, &mut specs)?);
        }
        let having = match &plan.having {
            Some(h) => Some(extract_aggregates(h, ncols, &mut specs)?),
            None => None,
        };
        let group_exprs: Vec<Expr> = s
            .group_by
            .iter()
            .map(|g| {
                // GROUP BY boleh memakai alias atau posisi output
                match g {
                    Expr::Literal(Value::Int(n))
                        if *n >= 1 && (*n as usize) <= plan.outputs.len() =>
                    {
                        Ok(plan.outputs[*n as usize - 1].1.clone())
                    }
                    Expr::Column(name) if resolve_column(cols, name).is_err() => plan
                        .outputs
                        .iter()
                        .find(|(n, _)| n == name)
                        .map(|(_, e)| e.clone())
                        .ok_or_else(|| {
                            DbError::new("42703", format!("kolom \"{}\" tidak ada", name))
                        }),
                    g => bind(g, cols),
                }
            })
            .collect::<Result<_, _>>()?;

        // Jalur kilat: SELECT count(*) FROM t  -> O(1), tidak perlu scan.
        if let (Some(t), true, None) = (plan.table, group_exprs.is_empty(), &plan.filter) {
            if !t.dirty.is_empty() {
                // ada transaksi berjalan: hitung manual agar sesuai visibilitas
            } else if having.is_none()
                && specs
                    .iter()
                    .all(|sp| matches!(sp, OutSpec::Agg(AggKind::CountStar, _)))
                && outs
                    .iter()
                    .all(|e| matches!(e, Expr::ColumnIdx(i) if *i >= ncols))
            {
                return Ok(vec![vec![Value::Int(t.live as i64); outs.len()]]);
            }
        }

        let ctx = AggCtx {
            specs: &specs,
            group_exprs: &group_exprs,
        };
        let mut total = Partial::new(&ctx);
        // Kernel agregasi cepat: agregat sederhana atas kolom, GROUP BY <= 1 kolom.
        let gcol = match group_exprs.as_slice() {
            [] => Some(None),
            [Expr::ColumnIdx(c)] if *c < ncols => Some(Some(*c)),
            _ => None,
        };
        let fspecs = fast::fast_specs(&specs, ncols);
        if let (Some(t), Some(g), Some(fs)) = (plan.table, gcol, &fspecs) {
            match fast::fast_aggregate(t, tx, plan.filter.as_ref(), fs, g, &ctx) {
                Ok(p) => return self.finish_aggregate(p, &specs, &outs, having.as_ref(), ncols),
                Err(e) if fast::is_fallback(&e) => {}
                Err(e) => return Err(e),
            }
        }
        match plan.table {
            Some(t) => {
                // Scan paralel: data dibagi per core, tiap thread agregasi sendiri lalu digabung.
                let parts = t.par_scan(
                    tx,
                    plan.filter.as_ref(),
                    || Partial::new(&ctx),
                    |p, _, r| p.feed(&ctx, r),
                )?;
                for p in parts {
                    total.merge(&ctx, p);
                }
            }
            None => {
                let ok = match &plan.filter {
                    Some(f) => eval(f, &[])?.truthy() == Some(true),
                    None => true,
                };
                if ok {
                    total.feed(&ctx, &[])?;
                }
            }
        }

        self.finish_aggregate(total, &specs, &outs, having.as_ref(), ncols)
    }

    fn finish_aggregate(
        &self,
        total: Partial,
        specs: &[OutSpec],
        outs: &[Expr],
        having: Option<&Expr>,
        ncols: usize,
    ) -> Result<Vec<Vec<Value>>, DbError> {
        let mut out = Vec::with_capacity(total.groups.len());
        let mut base: Vec<Value> = Vec::with_capacity(ncols + specs.len());
        for (first, accs) in &total.groups {
            base.clear();
            base.extend_from_slice(first);
            base.resize(ncols, Value::Null);
            for (i, spec) in specs.iter().enumerate() {
                base.push(match spec {
                    OutSpec::Agg(kind, _) => accs[i].finish(*kind),
                    OutSpec::Plain(_) => Value::Null,
                });
            }
            if let Some(h) = having {
                if eval_cow(h, &base)?.truthy() != Some(true) {
                    continue;
                }
            }
            let mut row = Vec::with_capacity(outs.len());
            for e in outs {
                row.push(eval(e, &base)?);
            }
            out.push(row);
        }
        Ok(out)
    }

    // ------------------------------ CHECKPOINT ------------------------------

    /// Padatkan WAL: tulis ulang sebagai snapshot (DDL + baris beserta rowid-nya).
    fn checkpoint(&mut self) -> Result<(), DbError> {
        let Some(wal) = self.wal.clone() else {
            return Ok(());
        };
        let records = self.snapshot_records();
        wal.rewrite(&records)
            .map_err(|e| DbError::new("58030", format!("checkpoint gagal: {}", e)))
    }

    /// Snapshot seluruh isi yang sudah COMMIT, dalam format record WAL
    /// (dipakai CHECKPOINT dan sinkronisasi awal replika).
    pub fn snapshot_records(&self) -> Vec<Vec<u8>> {
        let mut records = Vec::new();
        let mut fks: Vec<Statement> = Vec::new();
        let mut names: Vec<&String> = self.tables.keys().collect();
        names.sort();
        for name in names {
            let t = &self.tables[name];
            let mut enc = TxnEncoder::default();
            let create = Statement::CreateTable {
                name: t.name.clone(),
                columns: t
                    .columns
                    .iter()
                    .map(|c| {
                        let mut d = c.to_def();
                        if let Some((pt, pc)) = d.references.take() {
                            fks.push(Statement::AlterTable {
                                table: t.name.clone(),
                                action: AlterAction::AddForeignKey(c.name.clone(), pt, pc, c.fk_actions),
                            });
                        }
                        d
                    })
                    .collect(),
                checks: t.checks.clone(),
                keys: t
                    .indexes
                    .iter()
                    .filter(|i| i.primary)
                    .map(|i| KeyDef {
                        name: Some(i.name.clone()),
                        columns: i.cols.iter().map(|c| t.columns[*c].name.clone()).collect(),
                        kind: KeyKind::Primary,
                    })
                    .collect(),
                if_not_exists: false,
            };
            enc.sql(&create.to_string());
            for idx in t.indexes.iter().filter(|i| !i.primary) {
                let ci = Statement::CreateIndex {
                    name: idx.name.clone(),
                    table: t.name.clone(),
                    columns: idx.cols.iter().map(|c| t.columns[*c].name.clone()).collect(),
                    if_not_exists: true,
                    unique: idx.unique,
                };
                enc.sql(&ci.to_string());
            }
            records.push(enc.finish());
            let mut enc = TxnEncoder::default();
            for slot in 0..t.rows.len() {
                // versi yang sudah COMMIT (bukan perubahan transaksi yang masih berjalan)
                if let Some(row) = t.visible(slot, TxId::MAX) {
                    enc.insert(&t.name, t.rowids[slot], row);
                    if enc.entries >= 2000 {
                        records.push(std::mem::take(&mut enc).finish());
                    }
                }
            }
            if enc.entries > 0 {
                records.push(enc.finish());
            }
        }
        let users = self.user_snapshot();
        let mut views: Vec<(&String, &ViewDef)> = self.views.iter().collect();
        views.sort_by_key(|(_, v)| v.seq);
        let views: Vec<Statement> = views
            .into_iter()
            .map(|(n, v)| Statement::CreateView {
                name: n.clone(),
                columns: vec![],
                query: Box::new(v.query.clone()),
                or_replace: true,
            })
            .collect();
        if !fks.is_empty() || !users.is_empty() || !views.is_empty() {
            let mut enc = TxnEncoder::default();
            for f in fks.iter().chain(views.iter()).chain(users.iter()) {
                enc.sql(&f.to_string());
            }
            records.push(enc.finish());
        }
        records
    }
}

fn show_column(name: &str) -> String {
    match name {
        "transaction isolation level" => "transaction_isolation".into(),
        n => n.to_string(),
    }
}

/// Nilai parameter untuk SHOW (meniru PostgreSQL 16 agar driver & tool GUI cocok).
fn show_value(name: &str) -> &'static str {
    match name {
        "server_version" => "16.0",
        "server_version_num" => "160000",
        "search_path" => "\"$user\", public",
        "transaction isolation level"
        | "transaction_isolation"
        | "default_transaction_isolation" => "read committed",
        "standard_conforming_strings" | "integer_datetimes" | "is_superuser" => "on",
        "client_encoding" | "server_encoding" => "UTF8",
        "datestyle" => "ISO, MDY",
        "timezone" | "log_timezone" => "UTC",
        "intervalstyle" => "postgres",
        "max_identifier_length" => "63",
        "max_connections" => "1000",
        "lc_collate" | "lc_ctype" | "lc_messages" | "lc_monetary" | "lc_numeric" | "lc_time" => "C",
        "default_transaction_read_only" | "transaction_read_only" | "in_hot_standby" => {
            if crate::repl::is_standby() {
                "on"
            } else {
                "off"
            }
        }
        "ssl" => "off",
        "block_size" => "8192",
        "application_name" => "",
        _ => "",
    }
}

fn rowid_map(t: &Table) -> HashMap<u64, usize> {
    t.rows
        .iter()
        .enumerate()
        .filter(|(_, r)| r.is_some())
        .map(|(s, _)| (t.rowids[s], s))
        .collect()
}

fn expand_items(items: &[SelectItem], cols: &[Column]) -> Result<Vec<(String, Expr)>, DbError> {
    let mut outs = Vec::new();
    for item in items {
        match item {
            SelectItem::Wildcard => {
                if cols.is_empty() {
                    return Err(DbError::new("42601", "SELECT * butuh FROM"));
                }
                for (i, c) in cols.iter().enumerate() {
                    outs.push((plain_name(&c.name).to_string(), Expr::ColumnIdx(i)));
                }
            }
            SelectItem::QualifiedWildcard(q) => {
                let prefix = format!("{}.", q);
                let qualified = cols.iter().any(|c| c.name.contains('.'));
                let before = outs.len();
                for (i, c) in cols.iter().enumerate() {
                    if !qualified || c.name.starts_with(&prefix) {
                        outs.push((plain_name(&c.name).to_string(), Expr::ColumnIdx(i)));
                    }
                }
                if outs.len() == before {
                    return Err(DbError::new("42P01", format!("tabel \"{}\" tidak ada di FROM", q)));
                }
            }
            SelectItem::Expr(e, alias) => {
                let name = alias.clone().unwrap_or_else(|| default_name(e));
                outs.push((name, bind(e, cols)?));
            }
        }
    }
    Ok(outs)
}

fn returning_rows(
    result: &mut QueryResult,
    returning: &[SelectItem],
    cols: &[Column],
    rows: &[&[Value]],
) -> Result<(), DbError> {
    let outs = expand_items(returning, cols)?;
    let mut out_rows = Vec::with_capacity(rows.len());
    for r in rows {
        out_rows.push(outs.iter().map(|(_, e)| eval(e, r)).collect::<Result<Vec<_>, _>>()?);
    }
    result.columns = Some(outs.iter().map(|(n, e)| (n.clone(), expr_type(e, cols))).collect());
    result.rows = out_rows;
    Ok(())
}

pub(crate) enum Conflict {
    None,
    /// bentrok dengan baris lain di perintah yang sama
    Batch,
    Existing(usize),
}

/// Hitung baris hasil ON CONFLICT DO UPDATE. None = kondisi WHERE tidak terpenuhi.
fn upsert_row(
    t: &Table,
    old: &[Value],
    excluded: &[Value],
    assigns: &[(String, Expr)],
    cond: Option<&Expr>,
) -> Result<Option<Vec<Value>>, DbError> {
    if assigns.is_empty() {
        // REPLACE INTO: ganti seluruh kolom dengan baris baru
        return Ok(Some(excluded.to_vec()));
    }
    let mut cols = t.columns.clone();
    for c in &t.columns {
        let mut x = c.clone();
        x.name = format!("excluded.{}", c.name);
        cols.push(x);
    }
    let mut both = old.to_vec();
    both.extend_from_slice(excluded);
    if let Some(c) = cond {
        if eval(&bind(c, &cols)?, &both)?.truthy() != Some(true) {
            return Ok(None);
        }
    }
    let mut new = old.to_vec();
    for (name, e) in assigns {
        let ci = t.col_index(plain_name(name)).ok_or_else(|| ddl::col_err(name))?;
        let v = eval(&bind(e, &cols)?, &both)?;
        let v = coerce(v, t.columns[ci].dtype)
            .map_err(|m| data_err(format!("{} (kolom \"{}\")", m, t.columns[ci].name)))?;
        if t.columns[ci].not_null && v.is_null() {
            return Err(DbError::new("23502", format!("kolom \"{}\" tidak boleh NULL", t.columns[ci].name)));
        }
        new[ci] = v;
    }
    Ok(Some(new))
}

fn const_usize(e: Option<&Expr>, what: &str) -> Result<Option<usize>, DbError> {
    match e {
        None => Ok(None),
        Some(e) => match eval(&bind(e, NO_COLUMNS)?, &[])? {
            Value::Null => Ok(None),
            v => match coerce(v, DataType::Int) {
                Ok(Value::Int(i)) if i >= 0 => Ok(Some(i as usize)),
                _ => Err(DbError::new(
                    "2201W",
                    format!("{} harus bilangan bulat >= 0", what),
                )),
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn q(db: &mut Database, sql: &str) -> Vec<Vec<Value>> {
        db.run_sql(sql).unwrap().pop().unwrap().rows
    }

    /// Hasil query sebagai teks (seperti yang dilihat klien).
    fn qt(db: &mut Database, sql: &str) -> Vec<Vec<String>> {
        q(db, sql)
            .into_iter()
            .map(|r| r.iter().map(|v| v.to_text().unwrap_or("NULL".into())).collect())
            .collect()
    }

    #[test]
    fn decimal_money() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE akun (id INT PRIMARY KEY, saldo NUMERIC(18,2) NOT NULL)").unwrap();
        db.run_sql("INSERT INTO akun VALUES (1, 0.1), (2, 0.2), (3, '1000000000000.555')").unwrap();
        assert_eq!(qt(&mut db, "SELECT saldo FROM akun WHERE id = 3"), vec![vec!["1000000000000.56"]]);
        assert_eq!(qt(&mut db, "SELECT sum(saldo) FROM akun WHERE id < 3"), vec![vec!["0.30"]]);
        assert_eq!(qt(&mut db, "SELECT saldo FROM akun WHERE saldo = 0.3 - 0.1"), vec![vec!["0.20"]]);
        db.run_sql("UPDATE akun SET saldo = saldo * 1.1 WHERE id = 1").unwrap();
        assert_eq!(qt(&mut db, "SELECT saldo FROM akun WHERE id = 1"), vec![vec!["0.11"]]);
        assert_eq!(qt(&mut db, "SELECT round(10 / 3.0, 2), 7 / 2, 7.0 / 2"), vec![vec!["3.33", "3", "3.5000000000"]]);
        db.run_sql("CREATE INDEX ON akun (saldo)").unwrap();
        assert_eq!(qt(&mut db, "SELECT id FROM akun WHERE saldo = 0.20"), vec![vec!["2"]]);
        assert_eq!(qt(&mut db, "SELECT id FROM akun WHERE saldo > 0.15 ORDER BY saldo"), vec![vec!["2"], vec!["3"]]);
        assert_eq!(qt(&mut db, "SELECT floor(-1.5), ceil(-1.5), abs(-2.25), round(2.345, 2)"), vec![vec!["-2", "-1", "2.25", "2.35"]]);
    }

    #[test]
    fn constraints() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE nasabah (id SERIAL PRIMARY KEY, email TEXT UNIQUE NOT NULL, status TEXT DEFAULT 'aktif', dibuat TIMESTAMP DEFAULT now())").unwrap();
        db.run_sql("CREATE TABLE rekening (no TEXT PRIMARY KEY, nasabah_id INT NOT NULL REFERENCES nasabah(id), saldo NUMERIC(18,2) NOT NULL DEFAULT 0 CHECK (saldo >= 0))").unwrap();
        db.run_sql("INSERT INTO nasabah (email) VALUES ('a@x.id'), ('b@x.id')").unwrap();
        assert_eq!(qt(&mut db, "SELECT status, dibuat IS NOT NULL FROM nasabah WHERE id = 1"), vec![vec!["aktif", "t"]]);
        let e = db.run_sql("INSERT INTO nasabah (email) VALUES ('a@x.id')").unwrap_err();
        assert_eq!(e.code, "23505");
        db.run_sql("INSERT INTO rekening (no, nasabah_id) VALUES ('R1', 1)").unwrap();
        assert_eq!(qt(&mut db, "SELECT saldo FROM rekening"), vec![vec!["0.00"]]);
        assert_eq!(db.run_sql("INSERT INTO rekening VALUES ('R2', 99, 10)").unwrap_err().code, "23503");
        assert_eq!(db.run_sql("UPDATE rekening SET saldo = saldo - 1").unwrap_err().code, "23514");
        assert_eq!(db.run_sql("DELETE FROM nasabah WHERE id = 1").unwrap_err().code, "23503");
        db.run_sql("DELETE FROM nasabah WHERE id = 2").unwrap();
        assert_eq!(db.run_sql("UPDATE nasabah SET email = 'a@x.id' WHERE id = 1").unwrap().len(), 1);
        assert_eq!(db.run_sql("DROP TABLE nasabah").unwrap_err().code, "2BP01");
        // NULL boleh berulang di kolom UNIQUE
        db.run_sql("CREATE TABLE u (a INT UNIQUE)").unwrap();
        db.run_sql("INSERT INTO u VALUES (NULL), (NULL), (1)").unwrap();
        assert_eq!(db.run_sql("INSERT INTO u VALUES (1)").unwrap_err().code, "23505");
        db.run_sql("INSERT INTO u DEFAULT VALUES").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM u"), vec![vec!["4"]]);
    }

    #[test]
    fn alter_table() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE t (id INT PRIMARY KEY, nama TEXT)").unwrap();
        db.run_sql("INSERT INTO t VALUES (1, 'a'), (2, 'b')").unwrap();
        db.run_sql("ALTER TABLE t ADD COLUMN saldo NUMERIC(12,2) NOT NULL DEFAULT 5").unwrap();
        assert_eq!(qt(&mut db, "SELECT saldo FROM t WHERE id = 2"), vec![vec!["5.00"]]);
        db.run_sql("ALTER TABLE t RENAME COLUMN nama TO name").unwrap();
        db.run_sql("ALTER TABLE t ADD CONSTRAINT saldo_pos CHECK (saldo > 0)").unwrap();
        assert!(db.run_sql("UPDATE t SET saldo = 0").is_err());
        db.run_sql("ALTER TABLE t DROP CONSTRAINT saldo_pos").unwrap();
        db.run_sql("ALTER TABLE t ALTER COLUMN id TYPE TEXT").unwrap();
        assert_eq!(qt(&mut db, "SELECT name FROM t WHERE id = '2'"), vec![vec!["b"]]);
        db.run_sql("ALTER TABLE t DROP COLUMN name").unwrap();
        db.run_sql("ALTER TABLE t RENAME TO akun").unwrap();
        assert_eq!(qt(&mut db, "SELECT * FROM akun ORDER BY id"), vec![vec!["1", "5.00"], vec!["2", "5.00"]]);
        db.run_sql("ALTER TABLE akun ADD UNIQUE (saldo)").unwrap_err();
        // ALTER di dalam transaksi bisa di-ROLLBACK
        db.execute(&Statement::Begin, 7).unwrap();
        for s in parse_sql("ALTER TABLE akun ADD COLUMN x INT; TRUNCATE akun").unwrap() {
            db.execute(&s, 7).unwrap();
        }
        db.rollback(7);
        assert_eq!(qt(&mut db, "SELECT * FROM akun ORDER BY id"), vec![vec!["1", "5.00"], vec!["2", "5.00"]]);
    }

    #[test]
    fn joins_and_subqueries() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE nasabah (id INT PRIMARY KEY, nama TEXT, kota TEXT)").unwrap();
        db.run_sql("CREATE TABLE trx (id SERIAL PRIMARY KEY, nasabah_id INT, jumlah NUMERIC(12,2), jenis TEXT)").unwrap();
        db.run_sql("INSERT INTO nasabah VALUES (1, 'andi', 'jkt'), (2, 'budi', 'bdg'), (3, 'cici', 'jkt')").unwrap();
        db.run_sql("INSERT INTO trx (nasabah_id, jumlah, jenis) VALUES (1, 100, 'D'), (1, 50.5, 'K'), (2, 70, 'D'), (9, 1, 'D')").unwrap();
        // INNER JOIN + GROUP BY + agregat dalam ekspresi
        assert_eq!(
            qt(&mut db, "SELECT n.nama, sum(CASE WHEN t.jenis = 'D' THEN t.jumlah ELSE -t.jumlah END) AS saldo FROM nasabah n JOIN trx t ON t.nasabah_id = n.id GROUP BY n.nama ORDER BY n.nama"),
            vec![vec!["andi", "49.50"], vec!["budi", "70.00"]]
        );
        // LEFT JOIN: nasabah tanpa transaksi tetap muncul
        assert_eq!(
            qt(&mut db, "SELECT n.nama, count(t.id) FROM nasabah n LEFT JOIN trx t ON n.id = t.nasabah_id GROUP BY n.nama ORDER BY 1"),
            vec![vec!["andi", "2"], vec!["budi", "1"], vec!["cici", "0"]]
        );
        // RIGHT JOIN: transaksi tanpa nasabah tetap muncul
        assert_eq!(
            qt(&mut db, "SELECT t.id, n.nama FROM nasabah n RIGHT JOIN trx t ON n.id = t.nasabah_id WHERE n.id IS NULL"),
            vec![vec!["4", "NULL"]]
        );
        // FULL JOIN
        assert_eq!(qt(&mut db, "SELECT count(*) FROM nasabah n FULL JOIN trx t ON n.id = t.nasabah_id"), vec![vec!["5"]]);
        // join koma + WHERE
        assert_eq!(qt(&mut db, "SELECT count(*) FROM nasabah n, trx t WHERE n.id = t.nasabah_id AND n.kota = 'jkt'"), vec![vec!["2"]]);
        // USING + SELECT *
        db.run_sql("CREATE TABLE kota (kota TEXT PRIMARY KEY, prov TEXT)").unwrap();
        db.run_sql("INSERT INTO kota VALUES ('jkt', 'DKI'), ('bdg', 'Jabar')").unwrap();
        assert_eq!(qt(&mut db, "SELECT n.nama, k.prov FROM nasabah n JOIN kota k USING (kota) WHERE n.id = 2"), vec![vec!["budi", "Jabar"]]);
        // tiga tabel
        assert_eq!(qt(&mut db, "SELECT k.prov, sum(t.jumlah) FROM trx t JOIN nasabah n ON n.id = t.nasabah_id JOIN kota k ON k.kota = n.kota GROUP BY k.prov ORDER BY 1"),
            vec![vec!["DKI", "150.50"], vec!["Jabar", "70.00"]]);
        // nama ambigu
        assert_eq!(db.run_sql("SELECT id FROM nasabah n JOIN trx t ON n.id = t.nasabah_id").unwrap_err().code, "42702");
        // subquery IN / EXISTS / skalar
        assert_eq!(qt(&mut db, "SELECT nama FROM nasabah WHERE id IN (SELECT nasabah_id FROM trx WHERE jenis = 'D') ORDER BY nama"), vec![vec!["andi"], vec!["budi"]]);
        assert_eq!(qt(&mut db, "SELECT nama FROM nasabah WHERE id NOT IN (SELECT nasabah_id FROM trx) ORDER BY nama"), vec![vec!["cici"]]);
        assert_eq!(qt(&mut db, "SELECT (SELECT max(jumlah) FROM trx), EXISTS (SELECT 1 FROM trx WHERE jumlah > 1000)"), vec![vec!["100.00", "f"]]);
        assert_eq!(qt(&mut db, "SELECT nama FROM nasabah WHERE id = (SELECT nasabah_id FROM trx WHERE jumlah = 70)"), vec![vec!["budi"]]);
        // derived table + CTE
        assert_eq!(qt(&mut db, "SELECT x.n FROM (SELECT nasabah_id, count(*) AS n FROM trx GROUP BY nasabah_id) x WHERE x.nasabah_id = 1"), vec![vec!["2"]]);
        assert_eq!(qt(&mut db, "WITH tot AS (SELECT nasabah_id, sum(jumlah) AS s FROM trx GROUP BY nasabah_id) SELECT n.nama, tot.s FROM tot JOIN nasabah n ON n.id = tot.nasabah_id ORDER BY tot.s DESC LIMIT 1"), vec![vec!["andi", "150.50"]]);
        // UNION / DISTINCT
        assert_eq!(qt(&mut db, "SELECT kota FROM nasabah UNION SELECT kota FROM kota ORDER BY kota"), vec![vec!["bdg"], vec!["jkt"]]);
        assert_eq!(qt(&mut db, "SELECT kota FROM nasabah UNION ALL SELECT kota FROM kota").len(), 5);
        assert_eq!(qt(&mut db, "SELECT DISTINCT kota FROM nasabah ORDER BY kota"), vec![vec!["bdg"], vec!["jkt"]]);
        assert_eq!(qt(&mut db, "SELECT count(DISTINCT kota), string_agg(nama, ',') FROM nasabah"), vec![vec!["2", "andi,budi,cici"]]);
        // UPDATE/DELETE dengan subquery + RETURNING
        assert_eq!(qt(&mut db, "UPDATE trx SET jumlah = jumlah * 2 WHERE nasabah_id IN (SELECT id FROM nasabah WHERE kota = 'bdg') RETURNING jumlah"), vec![vec!["140.00"]]);
        assert_eq!(qt(&mut db, "DELETE FROM trx WHERE nasabah_id NOT IN (SELECT id FROM nasabah) RETURNING id"), vec![vec!["4"]]);
        // INSERT ... SELECT
        db.run_sql("CREATE TABLE arsip (id INT PRIMARY KEY, jumlah NUMERIC(12,2))").unwrap();
        assert_eq!(db.run_sql("INSERT INTO arsip SELECT id, jumlah FROM trx WHERE jenis = 'D'").unwrap()[0].tag, "INSERT 0 2");
    }

    #[test]
    fn upsert() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE stok (kode TEXT PRIMARY KEY, qty INT NOT NULL, nama TEXT UNIQUE)").unwrap();
        db.run_sql("INSERT INTO stok VALUES ('A', 1, 'apel')").unwrap();
        db.run_sql("INSERT INTO stok VALUES ('A', 5, 'apel') ON CONFLICT (kode) DO UPDATE SET qty = stok.qty + excluded.qty").unwrap();
        assert_eq!(qt(&mut db, "SELECT qty FROM stok"), vec![vec!["6"]]);
        db.run_sql("INSERT INTO stok VALUES ('A', 9, 'x') ON CONFLICT DO NOTHING").unwrap();
        db.run_sql("INSERT INTO stok VALUES ('B', 2, 'apel') ON CONFLICT DO NOTHING").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*), sum(qty) FROM stok"), vec![vec!["1", "6"]]);
        db.run_sql("INSERT INTO stok (kode, qty, nama) VALUES ('A', 3, 'apel') ON DUPLICATE KEY UPDATE qty = qty + VALUES(qty)").unwrap();
        assert_eq!(qt(&mut db, "SELECT qty FROM stok"), vec![vec!["9"]]);
        db.run_sql("REPLACE INTO stok VALUES ('A', 1, 'anggur')").unwrap();
        assert_eq!(qt(&mut db, "SELECT qty, nama FROM stok"), vec![vec!["1", "anggur"]]);
        db.run_sql("INSERT IGNORE INTO stok VALUES ('A', 7, 'z'), ('C', 7, 'ceri')").unwrap();
        assert_eq!(qt(&mut db, "SELECT kode FROM stok ORDER BY kode"), vec![vec!["A"], vec!["C"]]);
        assert_eq!(qt(&mut db, "INSERT INTO stok VALUES ('C', 1, 'ceri') ON CONFLICT (kode) DO UPDATE SET qty = excluded.qty RETURNING qty"), vec![vec!["1"]]);
    }

    #[test]
    fn views() {
        let dir = std::env::temp_dir().join(format!("axv{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut db = Database::open(&dir, false).unwrap();
            db.run_sql("CREATE TABLE akun (id INT PRIMARY KEY, nama TEXT)").unwrap();
            db.run_sql("CREATE TABLE mutasi (id INT PRIMARY KEY, akun_id INT, jml DECIMAL(18,2))").unwrap();
            db.run_sql("INSERT INTO akun VALUES (1,'kas'),(2,'bank')").unwrap();
            db.run_sql("INSERT INTO mutasi VALUES (1,1,100),(2,1,-25.5),(3,2,1000)").unwrap();
            db.run_sql("CREATE VIEW saldo AS SELECT a.id, a.nama, sum(m.jml) AS total FROM akun a JOIN mutasi m ON m.akun_id = a.id GROUP BY a.id, a.nama").unwrap();
            db.run_sql("CREATE VIEW besar (nm, tot) AS SELECT nama, total FROM saldo WHERE total > 100").unwrap();
            assert!(db.run_sql("CREATE OR REPLACE VIEW saldo AS SELECT * FROM besar").is_err());
        }
        let mut db = Database::open(&dir, false).unwrap();
        assert_eq!(qt(&mut db, "SELECT nama, total FROM saldo ORDER BY id"), vec![vec!["kas", "74.50"], vec!["bank", "1000.00"]]);
        assert_eq!(qt(&mut db, "SELECT b.nm, b.tot FROM besar b"), vec![vec!["bank", "1000.00"]]);
        assert_eq!(qt(&mut db, "SELECT s.nama FROM saldo s JOIN akun a ON a.id = s.id WHERE a.id = 1"), vec![vec!["kas"]]);
        assert!(db.run_sql("DROP TABLE saldo").is_err());
        db.run_sql("DROP VIEW besar").unwrap();
        assert!(db.run_sql("SELECT * FROM besar").is_err());
        db.run_sql("CHECKPOINT").unwrap();
        drop(db);
        let mut db = Database::open(&dir, false).unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM saldo"), vec![vec!["2"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn savepoints() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE a (id INT PRIMARY KEY, v INT UNIQUE)").unwrap();
        db.run_sql("INSERT INTO a VALUES (1, 10), (2, 20)").unwrap();
        let tx = 77;
        let ex = |db: &mut Database, sql: &str| {
            for s in parse_sql(sql).unwrap() {
                db.execute(&s, tx).unwrap();
            }
        };
        ex(&mut db, "BEGIN");
        ex(&mut db, "UPDATE a SET v = 11 WHERE id = 1");
        ex(&mut db, "SAVEPOINT s1");
        ex(&mut db, "UPDATE a SET v = 12 WHERE id = 1");
        ex(&mut db, "DELETE FROM a WHERE id = 2");
        ex(&mut db, "INSERT INTO a VALUES (3, 30)");
        ex(&mut db, "SAVEPOINT s2");
        ex(&mut db, "INSERT INTO a VALUES (4, 40)");
        ex(&mut db, "ROLLBACK TO SAVEPOINT s1");
        let r = db.execute(&parse_sql("SELECT id, v FROM a ORDER BY id").unwrap()[0], tx).unwrap();
        let got: Vec<String> = r.rows.iter().map(|r| format!("{}:{}", r[0], r[1])).collect();
        assert_eq!(got, vec!["1:11", "2:20"]);
        // index & UNIQUE tetap benar setelah rollback parsial
        ex(&mut db, "INSERT INTO a VALUES (5, 12)");
        assert!(db.execute(&parse_sql("INSERT INTO a VALUES (6, 20)").unwrap()[0], tx).is_err());
        ex(&mut db, "ROLLBACK TO s1");
        ex(&mut db, "RELEASE SAVEPOINT s1");
        ex(&mut db, "COMMIT");
        assert_eq!(qt(&mut db, "SELECT id, v FROM a ORDER BY id"), vec![vec!["1", "11"], vec!["2", "20"]]);
        assert_eq!(qt(&mut db, "SELECT id FROM a WHERE v = 12"), Vec::<Vec<&str>>::new());
        assert_eq!(qt(&mut db, "SELECT id FROM a WHERE v = 11"), vec![vec!["1"]]);
        assert!(db.run_sql("SAVEPOINT x").is_err());
    }

    #[test]
    fn window_functions() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE m (id INT PRIMARY KEY, akun TEXT, tgl DATE, jml DECIMAL(18,2))").unwrap();
        db.run_sql("INSERT INTO m VALUES (1,'A','2024-01-01',100),(2,'A','2024-01-02',-30.5),(3,'B','2024-01-01',500),(4,'A','2024-01-02',10),(5,'B','2024-01-05',-200.25)").unwrap();
        assert_eq!(
            qt(&mut db, "SELECT id, SUM(jml) OVER (PARTITION BY akun ORDER BY tgl, id) s FROM m ORDER BY akun, id"),
            vec![vec!["1", "100.00"], vec!["2", "69.50"], vec!["4", "79.50"], vec!["3", "500.00"], vec!["5", "299.75"]]
        );
        assert_eq!(
            qt(&mut db, "SELECT id, ROW_NUMBER() OVER (ORDER BY id DESC) rn, RANK() OVER (ORDER BY tgl) rk, LAG(id) OVER (ORDER BY id) p FROM m ORDER BY rn LIMIT 2"),
            vec![vec!["5", "1", "5", "4"], vec!["4", "2", "3", "3"]]
        );
        assert_eq!(
            qt(&mut db, "SELECT akun, SUM(jml), SUM(SUM(jml)) OVER () FROM m GROUP BY akun ORDER BY akun"),
            vec![vec!["A", "79.50", "379.25"], vec!["B", "299.75", "379.25"]]
        );
        assert!(db.run_sql("SELECT SUM(ROW_NUMBER() OVER ()) OVER () FROM m").is_err());
    }

    #[test]
    fn dates() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE trx (id INT PRIMARY KEY, tgl DATE, waktu TIMESTAMP)").unwrap();
        db.run_sql("INSERT INTO trx VALUES (1, '2024-01-31', '2024-01-31 23:59:59'), (2, '2024-02-29', '2024-03-01 08:00:00.25')").unwrap();
        assert_eq!(qt(&mut db, "SELECT tgl + 1, tgl + INTERVAL '1 month' FROM trx WHERE id = 1"),
            vec![vec!["2024-02-01", "2024-02-29 00:00:00"]]);
        assert_eq!(qt(&mut db, "SELECT id FROM trx WHERE tgl >= '2024-02-01'"), vec![vec!["2"]]);
        assert_eq!(qt(&mut db, "SELECT extract(month FROM waktu), date_trunc('day', waktu) FROM trx WHERE id = 2"),
            vec![vec!["3", "2024-03-01 00:00:00"]]);
        assert_eq!(qt(&mut db, "SELECT waktu - CAST('2024-03-01' AS TIMESTAMP) FROM trx WHERE id = 2"), vec![vec!["08:00:00.25"]]);
        assert_eq!(qt(&mut db, "SELECT DATE '2024-03-10' - DATE '2024-03-01'"), vec![vec!["9"]]);
        assert_eq!(qt(&mut db, "SELECT to_char(waktu, 'DD Mon YYYY HH24:MI') FROM trx WHERE id = 1"), vec![vec!["31 Jan 2024 23:59"]]);
        assert_eq!(qt(&mut db, "SELECT count(*) FROM trx GROUP BY date_trunc('month', tgl) ORDER BY 1"), vec![vec!["1"], vec!["1"]]);
        assert!(db.run_sql("INSERT INTO trx VALUES (3, '2023-02-29', NULL)").is_err());
    }

    #[test]
    fn crud() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE users (id SERIAL PRIMARY KEY, name TEXT NOT NULL, age INT)")
            .unwrap();
        db.run_sql(
            "INSERT INTO users (name, age) VALUES ('andi', 20), ('budi', 30), ('cici', NULL)",
        )
        .unwrap();
        assert_eq!(
            q(&mut db, "SELECT name FROM users WHERE id = 2"),
            vec![vec![Value::Text("budi".into())]]
        );
        assert_eq!(
            q(&mut db, "SELECT count(*), sum(age), avg(age) FROM users"),
            vec![vec![Value::Int(3), Value::Int(50), Value::Decimal(crate::decimal::Dec::from_i64(25))]]
        );
        db.run_sql("UPDATE users SET age = age + 1 WHERE name LIKE 'a%'")
            .unwrap();
        assert_eq!(
            q(&mut db, "SELECT age FROM users WHERE id = 1"),
            vec![vec![Value::Int(21)]]
        );
        db.run_sql("DELETE FROM users WHERE age IS NULL").unwrap();
        assert_eq!(
            q(&mut db, "SELECT count(*) FROM users"),
            vec![vec![Value::Int(2)]]
        );
        assert!(db
            .run_sql("INSERT INTO users (id, name) VALUES (1, 'x')")
            .is_err());
        let r = db
            .run_sql("INSERT INTO users (name) VALUES ('dedi') RETURNING id")
            .unwrap();
        assert_eq!(r[0].rows, vec![vec![Value::Int(4)]]);
    }

    #[test]
    fn order_group_index() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE t (id INT PRIMARY KEY, k TEXT, v INT)")
            .unwrap();
        for i in 0..100 {
            db.run_sql(&format!(
                "INSERT INTO t VALUES ({}, '{}', {})",
                i,
                ["a", "b", "c"][i % 3],
                i
            ))
            .unwrap();
        }
        db.run_sql("CREATE INDEX t_v ON t (v)").unwrap();
        assert_eq!(
            q(&mut db, "SELECT id FROM t WHERE v >= 97 ORDER BY id DESC"),
            vec![
                vec![Value::Int(99)],
                vec![Value::Int(98)],
                vec![Value::Int(97)]
            ]
        );
        let r = q(
            &mut db,
            "SELECT k, count(*) AS n FROM t GROUP BY k ORDER BY k",
        );
        assert_eq!(r[0], vec![Value::Text("a".into()), Value::Int(34)]);
        assert_eq!(
            q(&mut db, "SELECT id FROM t ORDER BY v DESC LIMIT 2 OFFSET 1"),
            vec![vec![Value::Int(98)], vec![Value::Int(97)]]
        );
        assert_eq!(
            q(&mut db, "SELECT count(*) FROM t WHERE id IN (1, 2, 500)"),
            vec![vec![Value::Int(2)]]
        );
    }

    #[test]
    fn transactions() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE akun (id INT PRIMARY KEY, saldo INT)")
            .unwrap();
        db.run_sql("INSERT INTO akun VALUES (1, 100), (2, 50)")
            .unwrap();
        db.run_sql("BEGIN; UPDATE akun SET saldo = saldo - 30 WHERE id = 1; UPDATE akun SET saldo = saldo + 30 WHERE id = 2; DELETE FROM akun WHERE id = 2; INSERT INTO akun VALUES (3, 1); ROLLBACK").unwrap();
        assert_eq!(
            q(&mut db, "SELECT id, saldo FROM akun ORDER BY id"),
            vec![
                vec![Value::Int(1), Value::Int(100)],
                vec![Value::Int(2), Value::Int(50)]
            ]
        );
        db.run_sql("BEGIN; UPDATE akun SET saldo = saldo - 30 WHERE id = 1; UPDATE akun SET saldo = saldo + 30 WHERE id = 2; COMMIT").unwrap();
        assert_eq!(
            q(&mut db, "SELECT sum(saldo) FROM akun WHERE id = 2"),
            vec![vec![Value::Int(80)]]
        );
        // error di tengah transaksi -> seluruh transaksi gagal
        db.execute(&Statement::Begin, 0).unwrap();
        db.run_sql("UPDATE akun SET saldo = 0 WHERE id = 1")
            .unwrap();
        assert!(db.run_sql("INSERT INTO akun VALUES (2, 0)").is_err());
        assert!(db.run_sql("SELECT 1").is_err());
        assert_eq!(db.run_sql("COMMIT").unwrap()[0].tag, "ROLLBACK");
        assert_eq!(
            q(&mut db, "SELECT saldo FROM akun WHERE id = 1"),
            vec![vec![Value::Int(70)]]
        );
    }

    #[test]
    fn isolation_between_transactions() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE a (id INT PRIMARY KEY, v INT)")
            .unwrap();
        db.run_sql("CREATE INDEX a_v ON a (v)").unwrap();
        db.run_sql("INSERT INTO a VALUES (1, 10), (2, 20)").unwrap();
        let sel = |db: &Database, tx: TxId, sql: &str| {
            let s = parse_sql(sql).unwrap().remove(0);
            db.execute_read(&s, tx).unwrap().rows
        };
        let ex = |db: &mut Database, tx: TxId, sql: &str| {
            let s = parse_sql(sql).unwrap().remove(0);
            db.execute(&s, tx)
        };
        ex(&mut db, 1, "BEGIN").unwrap();
        ex(&mut db, 1, "UPDATE a SET v = 99 WHERE id = 1").unwrap();
        ex(&mut db, 1, "DELETE FROM a WHERE id = 2").unwrap();
        ex(&mut db, 1, "INSERT INTO a VALUES (3, 30)").unwrap();
        // transaksi 2 belum melihat perubahan transaksi 1
        assert_eq!(
            sel(&db, 2, "SELECT id, v FROM a ORDER BY id"),
            vec![
                vec![Value::Int(1), Value::Int(10)],
                vec![Value::Int(2), Value::Int(20)]
            ]
        );
        assert_eq!(
            sel(&db, 2, "SELECT id FROM a WHERE v = 10"),
            vec![vec![Value::Int(1)]]
        );
        assert_eq!(
            sel(&db, 2, "SELECT count(*) FROM a"),
            vec![vec![Value::Int(2)]]
        );
        // transaksi 1 melihat perubahannya sendiri
        assert_eq!(
            sel(&db, 1, "SELECT count(*), sum(v) FROM a"),
            vec![vec![Value::Int(2), Value::Int(129)]]
        );
        // menulis baris yang dikunci -> harus menunggu transaksi 1
        let e = ex(&mut db, 2, "UPDATE a SET v = 0 WHERE id = 1").unwrap_err();
        assert_eq!(e.wait_for, Some(1));
        let e = ex(&mut db, 2, "INSERT INTO a VALUES (3, 0)").unwrap_err();
        assert_eq!(e.wait_for, Some(1));
        // baris lain bebas ditulis paralel
        ex(&mut db, 2, "INSERT INTO a VALUES (4, 40)").unwrap();
        ex(&mut db, 1, "COMMIT").unwrap();
        assert_eq!(
            sel(&db, 2, "SELECT id, v FROM a ORDER BY id"),
            vec![
                vec![Value::Int(1), Value::Int(99)],
                vec![Value::Int(3), Value::Int(30)],
                vec![Value::Int(4), Value::Int(40)]
            ]
        );
        assert_eq!(
            sel(&db, 2, "SELECT id FROM a WHERE v = 10"),
            Vec::<Vec<Value>>::new()
        );
    }

    #[test]
    fn wal_replay() {
        let dir = std::env::temp_dir().join(format!("axerasql_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        {
            let mut db = Database::open(&dir, false).unwrap();
            db.run_sql("CREATE TABLE t (id SERIAL PRIMARY KEY, s TEXT)")
                .unwrap();
            db.run_sql("INSERT INTO t (s) VALUES ('it''s'), ('baris\nbaru')")
                .unwrap();
            db.run_sql("UPDATE t SET s = 'ubah' WHERE id = 2").unwrap();
            db.run_sql("BEGIN; INSERT INTO t (s) VALUES ('batal'); ROLLBACK")
                .unwrap();
        }
        {
            let mut db = Database::open(&dir, false).unwrap();
            assert_eq!(
                q(&mut db, "SELECT s FROM t ORDER BY id"),
                vec![
                    vec![Value::Text("it's".into())],
                    vec![Value::Text("ubah".into())]
                ]
            );
            db.run_sql("CHECKPOINT").unwrap();
            db.run_sql("INSERT INTO t (s) VALUES ('tiga')").unwrap();
        }
        let mut db = Database::open(&dir, false).unwrap();
        assert_eq!(
            q(&mut db, "SELECT max(id), count(*) FROM t"),
            vec![vec![Value::Int(3), Value::Int(3)]]
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn wal_constraints_types() {
        let dir = std::env::temp_dir().join(format!("axerasql_test2_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let setup = "CREATE TABLE b (no TEXT PRIMARY KEY, a INT REFERENCES z(id), saldo NUMERIC(10,2) DEFAULT 1.5 CHECK (saldo >= 0), tgl DATE, ts TIMESTAMP, kode TEXT UNIQUE)";
        {
            let mut db = Database::open(&dir, false).unwrap();
            db.run_sql("CREATE TABLE z (id INT PRIMARY KEY)").unwrap();
            db.run_sql(setup).unwrap();
            db.run_sql("INSERT INTO z VALUES (1)").unwrap();
            db.run_sql("INSERT INTO b VALUES ('x', 1, 10.25, '2024-02-29', '2024-02-29 13:14:15.5', 'K1')").unwrap();
            db.run_sql("INSERT INTO b (no, a) VALUES ('y', NULL)").unwrap();
            db.run_sql("ALTER TABLE b ADD COLUMN ket TEXT DEFAULT 'baru'").unwrap();
        }
        for round in 0..2 {
            let mut db = Database::open(&dir, false).unwrap();
            assert_eq!(
                qt(&mut db, "SELECT no, saldo, tgl, ts, ket FROM b ORDER BY no"),
                vec![
                    vec!["x", "10.25", "2024-02-29", "2024-02-29 13:14:15.5", "baru"],
                    vec!["y", "1.50", "NULL", "NULL", "baru"]
                ],
                "putaran {}", round
            );
            assert_eq!(db.run_sql("INSERT INTO b (no, a) VALUES ('w', 5)").unwrap_err().code, "23503");
            assert_eq!(db.run_sql("INSERT INTO b (no, kode) VALUES ('w', 'K1')").unwrap_err().code, "23505");
            assert_eq!(db.run_sql("UPDATE b SET saldo = -1").unwrap_err().code, "23514");
            if round == 0 {
                db.run_sql("CHECKPOINT").unwrap();
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fast_paths_match_generic() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE f (id INT PRIMARY KEY, g INT, k TEXT, x DOUBLE PRECISION, d DECIMAL(12,2), i BIGINT, t DATE)").unwrap();
        let ks = ["a", "b", "c"];
        for s in (0..150_000).step_by(1000) {
            let v: Vec<String> = (s..s + 1000)
                .map(|n| {
                    let g = if n % 7 == 0 { "NULL".to_string() } else { (n % 50).to_string() };
                    let x = if n % 11 == 0 { "NULL".to_string() } else { format!("{}.5", n % 13) };
                    format!("({n},{g},'{}',{x},{}.{:02},{},'2024-01-{:02}')", ks[n % 3], n % 100, n % 100, n * 1_000_000_000_000, n % 28 + 1)
                })
                .collect();
            db.run_sql(&format!("INSERT INTO f VALUES {}", v.join(","))).unwrap();
        }
        let pairs = [
            ("SELECT sum(x), avg(x), count(x), count(*), min(x), max(x) FROM f",
             "SELECT sum(x*1), avg(x*1), count(x*1), count(1), min(x*1), max(x*1) FROM f"),
            ("SELECT sum(d), avg(d), min(d), max(d) FROM f", "SELECT sum(d*1), avg(d*1), min(d*1), max(d*1) FROM f"),
            ("SELECT sum(i), min(k), max(k), min(t), max(t) FROM f", "SELECT sum(i*1), min(k||''), max(k||''), min(t+0), max(t+0) FROM f"),
            ("SELECT g, count(*), sum(d), max(x) FROM f GROUP BY g ORDER BY g", "SELECT g, count(1), sum(d*1), max(x*1) FROM f GROUP BY g+0 ORDER BY g"),
            ("SELECT k, sum(x) FROM f WHERE t >= '2024-01-15' AND x > 3 GROUP BY k ORDER BY k",
             "SELECT k, sum(x*1) FROM f WHERE t+0 >= '2024-01-15' AND x*1 > 3 GROUP BY k||'' ORDER BY k"),
            ("SELECT count(*) FROM f WHERE g IS NULL OR d < 5", "SELECT count(1) FROM f WHERE (g+0) IS NULL OR d*1 < 5"),
            ("SELECT count(*) FROM f WHERE 10 > g", "SELECT count(1) FROM f WHERE 10 > g+0"),
            ("SELECT sum(x) FROM f WHERE id < 0", "SELECT sum(x*1) FROM f WHERE id+0 < 0"),
        ];
        for (a, b) in pairs {
            let (ra, rb) = (qt(&mut db, a), qt(&mut db, b));
            assert_eq!(ra, rb, "{a}");
            assert!(!ra.is_empty());
        }
    }

    #[test]
    fn composite_keys() {
        let dir = std::env::temp_dir().join(format!("axck{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut db = Database::open(&dir, false).unwrap();
            db.run_sql("CREATE TABLE saldo (cabang INT, akun INT, periode TEXT, nilai DECIMAL(18,2), PRIMARY KEY (cabang, akun, periode), KEY idx_ap (akun, periode))").unwrap();
            db.run_sql("CREATE TABLE u (a INT, b TEXT, c INT, CONSTRAINT u_ab UNIQUE (a, b))").unwrap();
            db.run_sql("INSERT INTO saldo VALUES (1,100,'2024-01',10),(1,100,'2024-02',20),(1,200,'2024-01',5),(2,100,'2024-01',7)").unwrap();
            // duplikat PK gabungan ditolak, NULL ditolak (NOT NULL)
            assert_eq!(db.run_sql("INSERT INTO saldo VALUES (1,100,'2024-01',1)").unwrap_err().code, "23505");
            assert!(db.run_sql("INSERT INTO saldo VALUES (1,NULL,'2024-01',1)").is_err());
            // UNIQUE gabungan: NULL boleh berulang
            db.run_sql("INSERT INTO u VALUES (1,'x',1),(1,'y',2),(1,NULL,3),(1,NULL,4)").unwrap();
            assert_eq!(db.run_sql("INSERT INTO u VALUES (1,'x',9)").unwrap_err().code, "23505");
            assert_eq!(db.run_sql("UPDATE u SET b = 'x' WHERE c = 2").unwrap_err().code, "23505");
            // ON CONFLICT dengan target gabungan
            db.run_sql("INSERT INTO saldo VALUES (1,100,'2024-01',99) ON CONFLICT (cabang, akun, periode) DO UPDATE SET nilai = saldo.nilai + excluded.nilai").unwrap();
            db.run_sql("INSERT INTO u VALUES (1,'x',50) ON CONFLICT DO NOTHING").unwrap();
            assert!(db.run_sql("INSERT INTO u VALUES (1,'x',50) ON CONFLICT (a) DO NOTHING").is_err());
            db.run_sql("CREATE INDEX saldo_per ON saldo (periode, cabang)").unwrap();
            db.run_sql("ALTER TABLE u ADD CONSTRAINT u_bc UNIQUE (b, c)").unwrap();
            assert!(db.run_sql("CREATE UNIQUE INDEX bad ON saldo (cabang)").is_err());
        }
        // replay WAL
        let mut db = Database::open(&dir, false).unwrap();
        let chk = |db: &mut Database| {
            assert_eq!(qt(db, "SELECT nilai FROM saldo WHERE cabang = 1 AND akun = 100 AND periode = '2024-01'"), vec![vec!["109.00"]]);
            assert_eq!(qt(db, "SELECT sum(nilai) FROM saldo WHERE cabang = 1 AND akun = 100"), vec![vec!["129.00"]]);
            assert_eq!(qt(db, "SELECT count(*) FROM saldo WHERE akun = 100 AND periode = '2024-01'"), vec![vec!["2"]]);
            assert_eq!(qt(db, "SELECT count(*) FROM saldo WHERE periode = '2024-01'"), vec![vec!["3"]]);
            assert_eq!(qt(db, "SELECT count(*) FROM saldo WHERE cabang = 1"), vec![vec!["3"]]);
            assert_eq!(qt(db, "SELECT c FROM u WHERE a = 1 AND b = 'x'"), vec![vec!["1"]]);
            assert_eq!(db.run_sql("INSERT INTO saldo VALUES (2,100,'2024-01',1)").unwrap_err().code, "23505");
            assert_eq!(db.run_sql("INSERT INTO u VALUES (5,'y',2)").unwrap_err().code, "23505");
        };
        chk(&mut db);
        let ddl = db.table("saldo").unwrap().ddl();
        assert!(ddl.contains("PRIMARY KEY (\"cabang\", \"akun\", \"periode\")") || ddl.contains("PRIMARY KEY (cabang, akun, periode)"), "{ddl}");
        db.run_sql("CHECKPOINT").unwrap();
        drop(db);
        let mut db = Database::open(&dir, false).unwrap();
        chk(&mut db);
        // DROP COLUMN membuang index gabungan yang memakainya
        db.run_sql("ALTER TABLE u DROP COLUMN c").unwrap();
        db.run_sql("INSERT INTO u VALUES (7,'q')").unwrap();
        assert_eq!(db.run_sql("INSERT INTO u VALUES (7,'q')").unwrap_err().code, "23505");
        // transaksi + rollback tetap menjaga index
        db.run_sql("BEGIN").unwrap();
        db.run_sql("DELETE FROM saldo WHERE cabang = 1 AND akun = 100").unwrap();
        db.run_sql("INSERT INTO saldo VALUES (1,100,'2024-01',1)").unwrap();
        db.run_sql("ROLLBACK").unwrap();
        assert_eq!(qt(&mut db, "SELECT sum(nilai) FROM saldo WHERE cabang = 1 AND akun = 100"), vec![vec!["129.00"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fk_actions() {
        let dir = std::env::temp_dir().join(format!("axfk{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        {
            let mut db = Database::open(&dir, false).unwrap();
            db.run_sql("CREATE TABLE nasabah (id INT PRIMARY KEY, kode TEXT UNIQUE)").unwrap();
            db.run_sql("CREATE TABLE rekening (no INT PRIMARY KEY, nasabah_id INT REFERENCES nasabah(id) ON DELETE CASCADE ON UPDATE CASCADE)").unwrap();
            db.run_sql("CREATE TABLE mutasi (id INT PRIMARY KEY, rek INT, catatan TEXT, FOREIGN KEY (rek) REFERENCES rekening(no) ON DELETE CASCADE)").unwrap();
            db.run_sql("CREATE TABLE kartu (id INT PRIMARY KEY, kode_nasabah TEXT REFERENCES nasabah(kode) ON DELETE SET NULL ON UPDATE SET NULL)").unwrap();
            db.run_sql("CREATE TABLE pinjaman (id INT PRIMARY KEY, nasabah_id INT REFERENCES nasabah(id))").unwrap();
            db.run_sql("INSERT INTO nasabah VALUES (1,'A'),(2,'B'),(3,'C')").unwrap();
            db.run_sql("INSERT INTO rekening VALUES (10,1),(11,1),(20,2)").unwrap();
            db.run_sql("INSERT INTO mutasi VALUES (100,10,'x'),(101,11,'y'),(102,20,'z')").unwrap();
            db.run_sql("INSERT INTO kartu VALUES (1,'A'),(2,'B')").unwrap();
            db.run_sql("INSERT INTO pinjaman VALUES (1,3)").unwrap();
            // NO ACTION tetap menolak
            assert_eq!(db.run_sql("DELETE FROM nasabah WHERE id = 3").unwrap_err().code, "23503");
            // CASCADE berantai: nasabah -> rekening -> mutasi; SET NULL di kartu
            db.run_sql("DELETE FROM nasabah WHERE id = 1").unwrap();
        }
        let mut db = Database::open(&dir, false).unwrap();
        assert_eq!(qt(&mut db, "SELECT no FROM rekening ORDER BY no"), vec![vec!["20"]]);
        assert_eq!(qt(&mut db, "SELECT id FROM mutasi ORDER BY id"), vec![vec!["102"]]);
        assert_eq!(qt(&mut db, "SELECT id, kode_nasabah FROM kartu ORDER BY id"), vec![vec!["1", "NULL"], vec!["2", "B"]]);
        // ON UPDATE CASCADE dan SET NULL
        db.run_sql("UPDATE nasabah SET id = 22, kode = 'BB' WHERE id = 2").unwrap();
        assert_eq!(qt(&mut db, "SELECT no, nasabah_id FROM rekening"), vec![vec!["20", "22"]]);
        assert_eq!(qt(&mut db, "SELECT kode_nasabah FROM kartu WHERE id = 2"), vec![vec!["NULL"]]);
        // rollback mengembalikan semua efek cascade
        db.run_sql("BEGIN").unwrap();
        db.run_sql("DELETE FROM nasabah WHERE id = 22").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM mutasi"), vec![vec!["0"]]);
        db.run_sql("ROLLBACK").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM mutasi"), vec![vec!["1"]]);
        assert_eq!(qt(&mut db, "SELECT count(*) FROM rekening"), vec![vec!["1"]]);
        // self-reference: pohon akun dihapus berantai
        db.run_sql("CREATE TABLE akun (id INT PRIMARY KEY, induk INT REFERENCES akun(id) ON DELETE CASCADE)").unwrap();
        db.run_sql("INSERT INTO akun VALUES (1,NULL),(2,1),(3,2),(4,3),(5,NULL)").unwrap();
        db.run_sql("DELETE FROM akun WHERE id = 1").unwrap();
        assert_eq!(qt(&mut db, "SELECT id FROM akun"), vec![vec!["5"]]);
        // SET NULL pada kolom NOT NULL ditolak saat DDL
        assert!(db.run_sql("CREATE TABLE z (a INT NOT NULL REFERENCES akun(id) ON DELETE SET NULL)").is_err());
        // DDL tersimpan lewat checkpoint
        db.run_sql("CHECKPOINT").unwrap();
        drop(db);
        let mut db = Database::open(&dir, false).unwrap();
        assert!(db.table("rekening").unwrap().ddl().contains("ON DELETE CASCADE ON UPDATE CASCADE"));
        db.run_sql("DELETE FROM nasabah WHERE id = 22").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM mutasi"), vec![vec!["0"]]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn correlated_subqueries() {
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE akun (id INT PRIMARY KEY, nama TEXT, cabang INT, saldo DECIMAL(18,2))").unwrap();
        db.run_sql("CREATE TABLE mutasi (id INT PRIMARY KEY, akun_id INT, jml DECIMAL(18,2))").unwrap();
        db.run_sql("INSERT INTO akun VALUES (1,'kas',1,0),(2,'bank',1,0),(3,'piutang',2,0),(4,'kosong',2,0)").unwrap();
        db.run_sql("INSERT INTO mutasi VALUES (1,1,100),(2,1,50),(3,2,1000),(4,3,-20),(5,NULL,7)").unwrap();
        let cases: &[(&str, Vec<Vec<&str>>)] = &[
            ("SELECT a.nama, (SELECT sum(m.jml) FROM mutasi m WHERE m.akun_id = a.id) FROM akun a ORDER BY a.id",
             vec![vec!["kas", "150.00"], vec!["bank", "1000.00"], vec!["piutang", "-20.00"], vec!["kosong", "NULL"]]),
            ("SELECT nama FROM akun a WHERE EXISTS (SELECT 1 FROM mutasi m WHERE m.akun_id = a.id) ORDER BY nama",
             vec![vec!["bank"], vec!["kas"], vec!["piutang"]]),
            ("SELECT nama FROM akun a WHERE NOT EXISTS (SELECT 1 FROM mutasi WHERE akun_id = a.id)", vec![vec!["kosong"]]),
            ("SELECT nama FROM akun WHERE id IN (SELECT akun_id FROM mutasi WHERE jml > 60 AND akun_id = akun.id) ORDER BY id",
             vec![vec!["kas"], vec!["bank"]]),
            ("SELECT m.id FROM mutasi m WHERE m.jml > (SELECT avg(m2.jml) FROM mutasi m2 WHERE m2.akun_id = m.akun_id)", vec![vec!["1"]]),
            ("SELECT a.cabang, count(*), sum((SELECT count(*) FROM mutasi WHERE akun_id = a.id)) FROM akun a GROUP BY a.cabang ORDER BY 1",
             vec![vec!["1", "2", "3"], vec!["2", "2", "1"]]),
            ("SELECT a.nama, k.nama FROM akun a JOIN akun k ON k.cabang = a.cabang AND k.id <> a.id WHERE EXISTS (SELECT 1 FROM mutasi WHERE akun_id = k.id) ORDER BY 1, 2",
             vec![vec!["bank", "kas"], vec!["kas", "bank"], vec!["kosong", "piutang"]]),
            // kualifikasi tabel luar tidak boleh terikat diam-diam ke tabel dalam
            ("SELECT count(*) FROM mutasi m WHERE m.id = 1", vec![vec!["1"]]),
        ];
        for (sql, want) in cases {
            assert_eq!(&qt(&mut db, sql), want, "{sql}");
        }
        assert_eq!(db.run_sql("SELECT nama FROM akun a WHERE EXISTS (SELECT 1 FROM mutasi m WHERE m.akun_id = a.idx)").unwrap_err().code, "42703");
        assert_eq!(db.run_sql("SELECT x.id FROM mutasi m").unwrap_err().code, "42703");
        // UPDATE / DELETE dengan subquery berkorelasi
        db.run_sql("UPDATE akun SET saldo = COALESCE((SELECT sum(jml) FROM mutasi WHERE mutasi.akun_id = akun.id), 0)").unwrap();
        assert_eq!(qt(&mut db, "SELECT saldo FROM akun ORDER BY id"), vec![vec!["150.00"], vec!["1000.00"], vec!["-20.00"], vec!["0.00"]]);
        db.run_sql("DELETE FROM akun WHERE NOT EXISTS (SELECT 1 FROM mutasi WHERE akun_id = akun.id)").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM akun"), vec![vec!["3"]]);
        db.run_sql("DELETE FROM mutasi WHERE jml < (SELECT avg(jml) FROM mutasi)").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM mutasi"), vec![vec!["1"]]);
    }

    #[test]
    fn correlated_decorrelated_matches() {
        // cukup banyak baris luar agar jalur dekorelasi (hash) yang dipakai
        let mut db = Database::in_memory();
        db.run_sql("CREATE TABLE a (id INT PRIMARY KEY, k INT, g INT)").unwrap();
        db.run_sql("CREATE TABLE b (id INT PRIMARY KEY, k DECIMAL(10,0), v DECIMAL(12,2), ok BOOLEAN)").unwrap();
        let va: Vec<String> = (0..5000).map(|i| format!("({i},{},{})", if i % 97 == 0 { "NULL".into() } else { (i % 1500).to_string() }, i % 7)).collect();
        db.run_sql(&format!("INSERT INTO a VALUES {}", va.join(","))).unwrap();
        let vb: Vec<String> = (0..4000).map(|i| format!("({i},{},{}.25,{})", if i % 50 == 0 { "NULL".into() } else { (i % 1200).to_string() }, i % 30, i % 3 != 0)).collect();
        db.run_sql(&format!("INSERT INTO b VALUES {}", vb.join(","))).unwrap();
        let pairs = [
            ("SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k AND b.ok)",
             "SELECT count(*) FROM a WHERE a.id IN (SELECT DISTINCT a2.id FROM a a2 JOIN b ON b.k = a2.k WHERE b.ok)"),
            ("SELECT count(*) FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)",
             "SELECT count(*) FROM a LEFT JOIN b ON b.k = a.k WHERE b.id IS NULL"),
            ("SELECT g, sum((SELECT sum(v) FROM b WHERE b.k = a.k)) FROM a GROUP BY g ORDER BY g",
             "SELECT a.g, sum(b.v) FROM a JOIN b ON b.k = a.k GROUP BY a.g ORDER BY a.g"),
            ("SELECT sum((SELECT count(*) FROM b WHERE b.k = a.k)) FROM a",
             "SELECT count(*) FROM a JOIN b ON b.k = a.k"),
        ];
        for (x, y) in pairs {
            assert_eq!(qt(&mut db, x), qt(&mut db, y), "{x}");
        }
        db.run_sql("DELETE FROM a WHERE NOT EXISTS (SELECT 1 FROM b WHERE b.k = a.k)").unwrap();
        assert_eq!(qt(&mut db, "SELECT count(*) FROM a LEFT JOIN b ON b.k = a.k WHERE b.id IS NULL"), vec![vec!["0"]]);
        // IN (subquery) besar memakai himpunan hash
        assert_eq!(
            qt(&mut db, "SELECT count(*) FROM a WHERE k IN (SELECT k FROM b)"),
            qt(&mut db, "SELECT count(*) FROM a WHERE EXISTS (SELECT 1 FROM b WHERE b.k = a.k)")
        );
        assert_eq!(qt(&mut db, "SELECT count(*) FROM a WHERE k NOT IN (SELECT k FROM b)"), vec![vec!["0"]]);
    }
}
