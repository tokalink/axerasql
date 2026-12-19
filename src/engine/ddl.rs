//! Constraint (UNIQUE, CHECK, FOREIGN KEY, DEFAULT), CREATE TABLE, ALTER TABLE, TRUNCATE.

use super::*;

pub(super) fn col_err(name: &str) -> DbError {
    DbError::new("42703", format!("kolom \"{}\" tidak ada", name))
}

fn dup_err(idx: &str, v: &Value) -> DbError {
    DbError::new(
        "23505",
        format!("nilai duplikat melanggar UNIQUE \"{}\": {}", idx, v),
    )
}

/// Nilai DEFAULT sebuah kolom (NULL bila tidak ada).
pub(super) fn default_value(c: &Column) -> Result<Value, DbError> {
    match &c.default {
        None => Ok(Value::Null),
        Some(e) => {
            let v = eval(&bind(e, NO_COLUMNS)?, &[])?;
            coerce(v, c.dtype).map_err(|m| data_err(format!("{} (DEFAULT kolom \"{}\")", m, c.name)))
        }
    }
}

/// `DEFAULT` di dalam VALUES (...) di-parse sebagai fungsi tanpa argumen bernama "default".
pub(super) fn is_default_marker(e: &Expr) -> bool {
    matches!(e, Expr::Function(n, a) if n == "default" && a.is_empty())
}

fn expr_mentions(e: &Expr, col: &str) -> bool {
    let mut found = false;
    e.visit(&mut |x| {
        if matches!(x, Expr::Column(c) if c == col) {
            found = true;
        }
    });
    found
}

fn rename_in_expr(e: &mut Expr, from: &str, to: &str) {
    e.rewrite(&mut |x| {
        if let Expr::Column(c) = x {
            if c == from {
                *c = to.to_string();
            }
        }
    });
}

impl Table {
    /// Ekspresi CHECK yang sudah di-bind ke kolom tabel.
    pub(super) fn bound_checks(&self) -> Result<Vec<(String, Expr)>, DbError> {
        self.checks
            .iter()
            .map(|(n, e)| Ok((n.clone(), bind(e, &self.columns)?)))
            .collect()
    }

    pub(super) fn verify_checks(checks: &[(String, Expr)], row: &[Value]) -> Result<(), DbError> {
        for (name, e) in checks {
            if eval(e, row)?.truthy() == Some(false) {
                return Err(DbError::new(
                    "23514",
                    format!("baris melanggar CHECK constraint \"{}\"", name),
                ));
            }
        }
        Ok(())
    }

    pub(super) fn has_unique(&self) -> bool {
        self.indexes.iter().any(|i| i.unique)
    }

    /// Pastikan baris baru tidak menduplikasi nilai pada index UNIQUE.
    /// `skip`: slot yang sedang di-update di statement yang sama (nilai barunya ada di `rows`).
    /// `changed`: hanya periksa kolom ini (None = semua).
    pub(super) fn unique_check(
        &self,
        tx: TxId,
        rows: &[&[Value]],
        skip: &HashSet<usize>,
        changed: Option<&[usize]>,
    ) -> Result<(), DbError> {
        for idx in self.indexes.iter().filter(|i| i.unique) {
            if let Some(ch) = changed {
                if !idx.cols.iter().any(|c| ch.contains(c)) {
                    continue;
                }
            }
            let mut batch: HashSet<Key> = HashSet::new();
            for row in rows {
                if idx.has_null(row) {
                    continue; // NULL tidak dianggap sama (standar SQL)
                }
                let k = idx.key_of(row);
                if !batch.insert(k.clone()) {
                    return Err(dup_err(&idx.name, &idx.show(row)));
                }
                for (_, s) in idx.set.range((k.clone(), 0)..=(k.clone(), usize::MAX)) {
                    if skip.contains(s) {
                        continue;
                    }
                    if let Some(o) = self.conflict(*s, tx) {
                        return Err(DbError::wait(o));
                    }
                    if matches!(&self.rows[*s], Some(r) if idx.key_of(r) == k) {
                        return Err(dup_err(&idx.name, &idx.show(row)));
                    }
                }
            }
        }
        Ok(())
    }

    /// Apakah ada baris (terlihat oleh `tx`) dengan nilai `k` di kolom `col`?
    /// Bila baris sedang berubah di transaksi lain dan hasilnya bergantung padanya: tunggu.
    pub(super) fn key_exists(&self, tx: TxId, col: usize, v: &Value) -> Result<bool, DbError> {
        let k = v.key();
        let slots: Vec<usize> = if self.pk == Some(col) {
            self.pk_index.get(&k).copied().into_iter().collect()
        } else if let Some(idx) = self.indexes.iter().find(|i| i.single(col)) {
            idx.set
                .range((k.clone(), 0)..=(k.clone(), usize::MAX))
                .map(|(_, s)| *s)
                .collect()
        } else {
            (0..self.rows.len()).collect()
        };
        let has = |r: Option<&[Value]>| matches!(r, Some(r) if r[col].key() == k);
        let mut found = false;
        for s in slots {
            let vis = has(self.visible(s, tx));
            let cur = has(self.rows[s].as_deref());
            if vis && cur {
                return Ok(true);
            }
            if vis != cur {
                if let Some(o) = self.conflict(s, tx) {
                    return Err(DbError::wait(o));
                }
                found |= vis;
            }
        }
        Ok(found)
    }

    /// Slot yang terlihat oleh `tx` dengan nilai `v` di kolom `col` (pakai index bila ada).
    pub(super) fn eq_slots(&self, tx: TxId, col: usize, v: &Value) -> Result<Vec<usize>, DbError> {
        let k = v.key();
        let cand: Vec<usize> = if self.pk == Some(col) {
            self.pk_index.get(&k).copied().into_iter().collect()
        } else if let Some(idx) = self.indexes.iter().find(|i| i.single(col)) {
            idx.set.range((k.clone(), 0)..=(k.clone(), usize::MAX)).map(|(_, s)| *s).collect()
        } else {
            (0..self.rows.len()).collect()
        };
        let has = |r: Option<&[Value]>| matches!(r, Some(r) if r[col].key() == k);
        let mut out = Vec::new();
        for s in cand {
            let vis = has(self.visible(s, tx));
            if vis || has(self.rows[s].as_deref()) {
                if let Some(o) = self.conflict(s, tx) {
                    return Err(DbError::wait(o));
                }
            }
            if vis {
                out.push(s);
            }
        }
        out.sort_unstable();
        out.dedup();
        Ok(out)
    }

    /// Cari baris yang bentrok (PRIMARY KEY / UNIQUE) untuk ON CONFLICT.
    pub(super) fn find_conflict(
        &self,
        tx: TxId,
        row: &[Value],
        target: Option<&[String]>,
        batch: &[Vec<Value>],
    ) -> Result<Conflict, DbError> {
        // kunci yang diperiksa: PRIMARY KEY satu kolom dan/atau index UNIQUE (bisa gabungan)
        let mut use_pk = false;
        let mut idxs: Vec<&Index> = Vec::new();
        match target {
            Some(cs) => {
                let mut cis = Vec::with_capacity(cs.len());
                for c in cs {
                    cis.push(self.col_index(plain_name(c)).ok_or_else(|| col_err(c))?);
                }
                let same = |i: &Index| {
                    i.unique && i.cols.len() == cis.len() && cis.iter().all(|c| i.cols.contains(c))
                };
                if cis.len() == 1 && self.pk == Some(cis[0]) {
                    use_pk = true;
                } else if let Some(i) = self.indexes.iter().find(|i| same(i)) {
                    idxs.push(i);
                } else {
                    return Err(DbError::new(
                        "42P10",
                        format!("kolom ({}) bukan PRIMARY KEY/UNIQUE untuk ON CONFLICT", cs.join(", ")),
                    ));
                }
            }
            None => {
                use_pk = self.pk.is_some();
                idxs.extend(self.indexes.iter().filter(|i| i.unique));
            }
        }
        if use_pk {
            let ci = self.pk.unwrap();
            let v = &row[ci];
            if !v.is_null() {
                let k = v.key();
                if batch.iter().any(|b| b[ci].key() == k) {
                    return Ok(Conflict::Batch);
                }
                if let Some(&s) = self.pk_index.get(&k) {
                    if let Some(o) = self.conflict(s, tx) {
                        return Err(DbError::wait(o));
                    }
                    if matches!(&self.rows[s], Some(r) if r[ci].key() == k) {
                        return Ok(Conflict::Existing(s));
                    }
                }
            }
        }
        for idx in idxs {
            if idx.has_null(row) {
                continue;
            }
            let k = idx.key_of(row);
            if batch.iter().any(|b| idx.key_of(b) == k) {
                return Ok(Conflict::Batch);
            }
            let slots: Vec<usize> = idx.set.range((k.clone(), 0)..=(k.clone(), usize::MAX)).map(|(_, s)| *s).collect();
            for s in slots {
                if let Some(o) = self.conflict(s, tx) {
                    return Err(DbError::wait(o));
                }
                if matches!(&self.rows[s], Some(r) if idx.key_of(r) == k) {
                    return Ok(Conflict::Existing(s));
                }
            }
        }
        Ok(Conflict::None)
    }

    fn fk_columns(&self) -> impl Iterator<Item = (usize, &String, &String)> {
        self.columns
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.references.as_ref().map(|(t, pc)| (i, t, pc)))
    }

    pub(super) fn has_fk(&self) -> bool {
        self.columns.iter().any(|c| c.references.is_some())
    }

    fn clear_rows(&mut self) {
        self.rows.clear();
        self.rowids.clear();
        self.live = 0;
        self.dead = 0;
        self.pk_index.clear();
        for i in &mut self.indexes {
            i.set.clear();
        }
        self.dirty.clear();
    }

    fn rebuild_indexes(&mut self) {
        self.pk_index.clear();
        for i in &mut self.indexes {
            i.set.clear();
        }
        for s in 0..self.rows.len() {
            if let Some(r) = self.rows[s].take() {
                self.index_add(s, &r);
                self.rows[s] = Some(r);
            }
        }
        let dirty: Vec<(usize, Vec<Value>)> = self
            .dirty
            .iter()
            .filter_map(|(s, (_, b))| b.clone().map(|b| (*s, b)))
            .collect();
        for (s, b) in dirty {
            self.index_add(s, &b);
        }
    }

    /// Terapkan perubahan ke setiap baris, termasuk versi-sebelum milik transaksi.
    fn map_all_rows(
        &mut self,
        mut f: impl FnMut(&mut Vec<Value>) -> Result<(), DbError>,
    ) -> Result<(), DbError> {
        for r in self.rows.iter_mut().flatten() {
            f(r)?;
        }
        for (_, b) in self.dirty.values_mut() {
            if let Some(b) = b {
                f(b)?;
            }
        }
        Ok(())
    }
}

impl Database {
    fn table_or<'a>(&'a self, this: &'a Table, name: &str) -> Option<&'a Table> {
        if this.name == name {
            Some(this)
        } else {
            self.tables.get(name)
        }
    }

    /// FOREIGN KEY sisi anak: nilai baru harus ada di tabel induk.
    pub(super) fn fk_check_child(
        &self,
        tx: TxId,
        t: &Table,
        rows: &[&[Value]],
        changed: Option<&[usize]>,
    ) -> Result<(), DbError> {
        for (ci, pt, pc) in t.fk_columns() {
            if let Some(ch) = changed {
                if !ch.contains(&ci) {
                    continue;
                }
            }
            let parent = self.table_or(t, pt).ok_or_else(|| no_table(pt))?;
            let pci = parent.col_index(pc).ok_or_else(|| col_err(pc))?;
            for row in rows {
                let v = &row[ci];
                if v.is_null() {
                    continue;
                }
                // baris dari statement yang sama (self-reference) juga dihitung
                if parent.name == t.name && rows.iter().any(|r| r[pci].key() == v.key()) {
                    continue;
                }
                let v2 = coerce(v.clone(), parent.columns[pci].dtype).unwrap_or_else(|_| v.clone());
                if !parent.key_exists(tx, pci, &v2)? {
                    return Err(DbError::new(
                        "23503",
                        format!(
                            "FOREIGN KEY dilanggar: {}.{} = {} tidak ada di {}.{}",
                            t.name, t.columns[ci].name, v, pt, pc
                        ),
                    ));
                }
            }
        }
        Ok(())
    }

    /// FOREIGN KEY sisi induk: nilai yang dihapus/diubah tidak boleh masih dirujuk.
    /// `skip`: slot `t` yang sedang dihapus/diubah di statement ini.
    pub(super) fn fk_check_parent(
        &self,
        tx: TxId,
        t: &Table,
        old_rows: &[&[Value]],
        skip: &HashSet<usize>,
        changed: Option<&[usize]>,
        which: usize,
    ) -> Result<(), DbError> {
        let others = self.tables.values().filter(|c| c.name != t.name);
        for child in others.chain(std::iter::once(t)) {
            let self_ref = std::ptr::eq(child, t);
            for (ci, pt, pc) in child.fk_columns() {
                if *pt != t.name {
                    continue;
                }
                // CASCADE / SET NULL / SET DEFAULT ditangani fk_cascade setelah perubahan
                if !matches!(child.columns[ci].fk_actions[which], FkAction::NoAction | FkAction::Restrict) {
                    continue;
                }
                let Some(pci) = t.col_index(pc) else { continue };
                if !changed.map_or(true, |ch| ch.contains(&pci)) {
                    continue;
                }
                for row in old_rows {
                    let v = &row[pci];
                    if v.is_null() {
                        continue;
                    }
                    let v2 = coerce(v.clone(), child.columns[ci].dtype).unwrap_or_else(|_| v.clone());
                    let referenced = if self_ref {
                        let k = v2.key();
                        (0..t.rows.len()).any(|s| {
                            !skip.contains(&s) && matches!(t.visible(s, tx), Some(r) if r[ci].key() == k)
                        })
                    } else {
                        child.key_exists(tx, ci, &v2)?
                    };
                    if referenced {
                        return Err(fk_parent_err(child, ci, v));
                    }
                }
            }
        }
        Ok(())
    }

    /// Jalankan aksi FOREIGN KEY (CASCADE / SET NULL / SET DEFAULT) pada tabel anak
    /// setelah baris induk di `t` dihapus (`which` = 0) atau diubah (`which` = 1).
    /// `pairs`: (baris lama, baris baru; None untuk DELETE).
    pub(super) fn fk_cascade(
        &mut self,
        tx: TxId,
        t: &mut Table,
        pairs: &[(Vec<Value>, Option<Vec<Value>>)],
        which: usize,
        changed: Option<&[usize]>,
    ) -> Result<(), DbError> {
        // rencana: (tabel anak, kolom anak, kolom induk, aksi)
        let mut plan: Vec<(String, usize, usize, FkAction)> = Vec::new();
        for child in self.tables.values().chain(std::iter::once(&*t)) {
            for (ci, pt, pc) in child.fk_columns() {
                if *pt != t.name {
                    continue;
                }
                let act = child.columns[ci].fk_actions[which];
                if matches!(act, FkAction::NoAction | FkAction::Restrict) {
                    continue;
                }
                let Some(pci) = t.col_index(pc) else { continue };
                if !changed.map_or(true, |ch| ch.contains(&pci)) {
                    continue;
                }
                plan.push((child.name.clone(), ci, pci, act));
            }
        }
        for (cname, ci, pci, act) in plan {
            let self_ref = cname == t.name;
            let child: &Table = if self_ref { t } else { &self.tables[&cname] };
            let cdt = child.columns[ci].dtype;
            let default = if act == FkAction::SetDefault {
                Some(default_value(&child.columns[ci])?)
            } else {
                None
            };
            let mut del: Vec<usize> = Vec::new();
            let mut upd: Vec<(usize, Vec<Value>)> = Vec::new();
            let mut seen: HashSet<usize> = HashSet::new();
            for (old, new) in pairs {
                let ov = &old[pci];
                if ov.is_null() {
                    continue;
                }
                if let Some(n) = new {
                    if n[pci].key() == ov.key() {
                        continue;
                    }
                }
                let v = coerce(ov.clone(), cdt).unwrap_or_else(|_| ov.clone());
                for s in child.eq_slots(tx, ci, &v)? {
                    if !seen.insert(s) {
                        continue;
                    }
                    let Some(row) = child.visible(s, tx) else { continue };
                    let nv = match (act, new) {
                        (FkAction::Cascade, None) => {
                            del.push(s);
                            continue;
                        }
                        (FkAction::Cascade, Some(n)) => coerce(n[pci].clone(), cdt).map_err(data_err)?,
                        (FkAction::SetNull, _) => Value::Null,
                        _ => default.clone().unwrap_or(Value::Null),
                    };
                    let mut r = row.to_vec();
                    r[ci] = nv;
                    upd.push((s, r));
                }
            }
            // SET DEFAULT: nilai default harus ada di induk
            if let Some(d) = &default {
                if !d.is_null() && !upd.is_empty() {
                    let dv = coerce(d.clone(), t.columns[pci].dtype).unwrap_or_else(|_| d.clone());
                    if !t.key_exists(tx, pci, &dv)? {
                        return Err(DbError::new(
                            "23503",
                            format!("FOREIGN KEY dilanggar: nilai default {} tidak ada di {}", d, t.name),
                        ));
                    }
                }
            }
            if !del.is_empty() {
                if self_ref {
                    self.apply_delete(tx, t, del, &[])?;
                } else {
                    self.with_table(&cname, |db, ct| db.apply_delete(tx, ct, del, &[]))?;
                }
            }
            if !upd.is_empty() {
                if self_ref {
                    self.apply_update(tx, t, upd, &[ci], &[], true)?;
                } else {
                    self.with_table(&cname, |db, ct| db.apply_update(tx, ct, upd, &[ci], &[], true))?;
                }
            }
        }
        Ok(())
    }

    pub(super) fn is_referenced(&self, t: &Table) -> bool {
        self.tables
            .values()
            .chain(std::iter::once(t))
            .any(|c| c.columns.iter().any(|col| matches!(&col.references, Some((p, _)) if *p == t.name)))
    }

    // ----------------------------- CREATE TABLE -----------------------------

    pub(super) fn create_table(
        &mut self,
        tx: TxId,
        stmt: &Statement,
    ) -> Result<QueryResult, DbError> {
        let Statement::CreateTable { name, columns, checks, keys, if_not_exists } = stmt else {
            unreachable!()
        };
        if self.tables.contains_key(name) {
            if *if_not_exists {
                return Ok(QueryResult::command("CREATE TABLE"));
            }
            return Err(DbError::new("42P07", format!("tabel \"{}\" sudah ada", name)));
        }
        let mut seen = HashSet::new();
        for c in columns {
            if !seen.insert(&c.name) {
                return Err(DbError::new(
                    "42701",
                    format!("kolom \"{}\" ditulis dua kali", c.name),
                ));
            }
        }
        let mut cols: Vec<Column> = Vec::with_capacity(columns.len());
        for c in columns {
            cols.push(Column {
                name: c.name.clone(),
                dtype: c.dtype,
                not_null: c.not_null || c.primary_key,
                primary_key: c.primary_key,
                auto_increment: c.auto_increment,
                default: c.default.clone(),
                references: None,
                fk_actions: Default::default(),
            });
        }
        let id = self.next_table_id;
        let mut t = Table::new(id, name.clone(), cols);
        for c in &t.columns {
            default_value(c)?; // validasi DEFAULT
        }
        for c in columns {
            if let Some(e) = &c.check {
                t.checks.push((format!("{}_{}_check", name, c.name), e.clone()));
            }
        }
        t.checks.extend(checks.iter().cloned());
        t.bound_checks()?;
        for c in columns.iter().filter(|c| c.unique && !c.primary_key) {
            let col = t.col_index(&c.name).unwrap();
            t.indexes.push(Index::new(format!("{}_{}_key", name, c.name), vec![col], true, false));
        }
        // PRIMARY KEY / UNIQUE / INDEX tingkat tabel (bisa multi-kolom)
        for k in keys {
            let mut cols = Vec::with_capacity(k.columns.len());
            for c in &k.columns {
                let ci = t.col_index(c).ok_or_else(|| col_err(c))?;
                if k.kind == KeyKind::Primary {
                    t.columns[ci].not_null = true;
                }
                cols.push(ci);
            }
            let (suffix, unique, primary) = match k.kind {
                KeyKind::Primary => ("pkey", true, true),
                KeyKind::Unique => ("key", true, false),
                KeyKind::Index => ("idx", false, false),
            };
            let mut iname = match (&k.name, k.kind) {
                (Some(n), _) => n.clone(),
                (None, KeyKind::Primary) => format!("{}_pkey", name),
                (None, _) => format!("{}_{}_{}", name, k.columns.join("_"), suffix),
            };
            // nama index MySQL hanya unik per tabel; di sini global -> beri awalan tabel bila bentrok
            if self.tables.values().any(|x| x.indexes.iter().any(|i| i.name == iname)) {
                iname = format!("{}_{}", name, iname);
            }
            if t.indexes.iter().any(|i| i.name == iname) {
                return Err(DbError::new("42P07", format!("index \"{}\" sudah ada", iname)));
            }
            t.indexes.push(Index::new(iname, cols, unique, primary));
        }
        for c in columns {
            if let Some((pt, pc)) = &c.references {
                let ci = t.col_index(&c.name).unwrap();
                self.add_foreign_key(&mut t, ci, pt, pc.as_deref(), c.fk_actions)?;
            }
        }
        self.next_table_id += 1;
        self.tables.insert(name.clone(), t);
        self.log_ddl(tx, stmt, Undo::CreateTable(id, name.clone()));
        Ok(QueryResult::command("CREATE TABLE"))
    }

    /// Pasang FOREIGN KEY di kolom `ci` dan buat index untuknya (agar cek induk cepat).
    fn add_foreign_key(
        &self,
        t: &mut Table,
        ci: usize,
        pt: &str,
        pc: Option<&str>,
        acts: FkActions,
    ) -> Result<(), DbError> {
        if acts.contains(&FkAction::SetNull) && t.columns[ci].not_null {
            return Err(DbError::new(
                "42P16",
                format!("ON DELETE/UPDATE SET NULL tidak bisa untuk kolom NOT NULL \"{}\"", t.columns[ci].name),
            ));
        }
        let parent = if pt == t.name { &*t } else { self.tables.get(pt).ok_or_else(|| no_table(pt))? };
        let pci = match pc {
            Some(pc) => parent.col_index(pc).ok_or_else(|| col_err(pc))?,
            None => parent.pk.ok_or_else(|| {
                DbError::new("42830", format!("tabel \"{}\" tidak punya PRIMARY KEY untuk dirujuk", pt))
            })?,
        };
        let ok = parent.pk == Some(pci) || parent.indexes.iter().any(|i| i.unique && i.single(pci));
        if !ok {
            return Err(DbError::new(
                "42830",
                format!(
                    "kolom {}.{} yang dirujuk harus PRIMARY KEY atau UNIQUE",
                    pt, parent.columns[pci].name
                ),
            ));
        }
        let (pdt, pname) = (parent.columns[pci].dtype, parent.columns[pci].name.clone());
        let cdt = t.columns[ci].dtype;
        let compatible = pdt == cdt
            || (pdt.is_numeric() && cdt.is_numeric())
            || matches!((pdt, cdt), (DataType::Decimal(_), DataType::Decimal(_)));
        if !compatible {
            return Err(DbError::new(
                "42804",
                format!("tipe kolom FOREIGN KEY \"{}\" tidak cocok dengan induknya", t.columns[ci].name),
            ));
        }
        t.columns[ci].references = Some((pt.to_string(), pname));
        t.columns[ci].fk_actions = acts;
        if t.pk != Some(ci) && !t.indexes.iter().any(|i| i.single(ci)) {
            let mut idx = Index::new(format!("{}_{}_fkey_idx", t.name, t.columns[ci].name), vec![ci], false, false);
            for (s, r) in t.rows.iter().enumerate() {
                if let Some(r) = r {
                    idx.set.insert((r[ci].key(), s));
                }
            }
            for (s, (_, b)) in &t.dirty {
                if let Some(b) = b {
                    idx.set.insert((b[ci].key(), *s));
                }
            }
            t.indexes.push(idx);
        }
        Ok(())
    }

    /// Validasi seluruh baris yang ada terhadap FOREIGN KEY kolom `ci`.
    fn validate_fk_rows(&self, tx: TxId, t: &Table, ci: usize) -> Result<(), DbError> {
        let rows: Vec<&[Value]> = (0..t.rows.len()).filter_map(|s| t.visible(s, tx)).collect();
        self.fk_check_child(tx, t, &rows, Some(&[ci]))
    }

    pub(super) fn referenced_by(&self, table: &str) -> Option<String> {
        self.tables
            .values()
            .filter(|c| c.name != table)
            .find(|c| c.columns.iter().any(|col| matches!(&col.references, Some((t, _)) if t == table)))
            .map(|c| c.name.clone())
    }

    // ------------------------------- TRUNCATE -------------------------------

    pub(super) fn truncate(&mut self, tx: TxId, stmt: &Statement, name: &str) -> Result<QueryResult, DbError> {
        let t = self.tables.get(name).ok_or_else(|| no_table(name))?;
        if let Some(o) = t.other_owner(tx) {
            return Err(DbError::wait(o));
        }
        if let Some(child) = self.referenced_by(name) {
            if self.tables[&child].live > 0 {
                return Err(DbError::new(
                    "0A000",
                    format!("tabel \"{}\" dirujuk FOREIGN KEY dari \"{}\"; kosongkan tabel anak dulu", name, child),
                ));
            }
        }
        let t = self.tables.get_mut(name).unwrap();
        let old = Box::new(t.clone());
        t.clear_rows();
        // baris milik transaksi ini yang tercatat di touched tidak lagi relevan
        self.log_ddl(tx, stmt, Undo::RestoreTable { current: name.to_string(), old });
        Ok(QueryResult::command("TRUNCATE TABLE"))
    }

    // ------------------------------ ALTER TABLE ------------------------------

    pub(super) fn alter_table(
        &mut self,
        tx: TxId,
        stmt: &Statement,
        table: &str,
        action: &AlterAction,
    ) -> Result<QueryResult, DbError> {
        {
            let t = self.tables.get(table).ok_or_else(|| no_table(table))?;
            if let Some(o) = t.other_owner(tx) {
                return Err(DbError::wait(o));
            }
        }
        let mut t = self.tables.remove(table).unwrap();
        let old = Box::new(t.clone());
        match self.apply_alter(tx, &mut t, action) {
            Ok(()) => {
                let current = t.name.clone();
                self.tables.insert(current.clone(), t);
                self.log_ddl(tx, stmt, Undo::RestoreTable { current, old });
                Ok(QueryResult::command("ALTER TABLE"))
            }
            Err(e) => {
                self.tables.insert(old.name.clone(), *old);
                Err(e)
            }
        }
    }

    fn apply_alter(&mut self, tx: TxId, t: &mut Table, action: &AlterAction) -> Result<(), DbError> {
        match action {
            AlterAction::AddColumn(def, if_not_exists) => {
                if t.col_index(&def.name).is_some() {
                    if *if_not_exists {
                        return Ok(());
                    }
                    return Err(DbError::new("42701", format!("kolom \"{}\" sudah ada", def.name)));
                }
                if def.primary_key && t.pk.is_some() {
                    return Err(DbError::new("42P16", "tabel sudah punya PRIMARY KEY"));
                }
                let col = Column {
                    name: def.name.clone(),
                    dtype: def.dtype,
                    not_null: def.not_null || def.primary_key,
                    primary_key: def.primary_key,
                    auto_increment: def.auto_increment,
                    default: def.default.clone(),
                    references: None,
                fk_actions: Default::default(),
                };
                let dv = default_value(&col)?;
                if col.not_null && dv.is_null() && !col.auto_increment && t.live > 0 {
                    return Err(DbError::new(
                        "23502",
                        format!("kolom \"{}\" NOT NULL butuh DEFAULT karena tabel sudah berisi", col.name),
                    ));
                }
                let auto = col.auto_increment;
                let mut serial = 1i64;
                t.map_all_rows(|r| {
                    if auto {
                        r.push(Value::Int(serial));
                        serial += 1;
                    } else {
                        r.push(dv.clone());
                    }
                    Ok(())
                })?;
                if auto {
                    t.next_serial = serial;
                }
                let ci = t.columns.len();
                t.columns.push(col);
                if def.primary_key {
                    t.pk = Some(ci);
                    t.columns[ci].primary_key = true;
                    t.rebuild_indexes();
                    let rows: Vec<&[Value]> = t.rows.iter().flatten().map(|r| &r[..]).collect();
                    let mut seen = HashSet::new();
                    for r in rows {
                        if !seen.insert(r[ci].key()) {
                            return Err(dup_err("primary key", &r[ci]));
                        }
                    }
                }
                if let Some(e) = &def.check {
                    t.checks.push((format!("{}_{}_check", t.name, def.name), e.clone()));
                    self.validate_checks(tx, t)?;
                }
                if def.unique {
                    self.add_unique_index(tx, t, None, std::slice::from_ref(&def.name))?;
                }
                if let Some((pt, pc)) = &def.references {
                    self.add_foreign_key(t, ci, pt, pc.as_deref(), def.fk_actions)?;
                    self.validate_fk_rows(tx, t, ci)?;
                }
            }
            AlterAction::DropColumn(name, if_exists) => {
                let Some(ci) = t.col_index(name) else {
                    if *if_exists {
                        return Ok(());
                    }
                    return Err(col_err(name));
                };
                if t.columns.len() == 1 {
                    return Err(DbError::new("0A000", "tidak bisa menghapus satu-satunya kolom"));
                }
                if let Some(child) = self.tables.values().find(|c| {
                    c.columns.iter().any(|col| col.references.as_ref() == Some(&(t.name.clone(), name.clone())))
                }) {
                    return Err(DbError::new(
                        "2BP01",
                        format!("kolom \"{}\" dirujuk FOREIGN KEY dari tabel \"{}\"", name, child.name),
                    ));
                }
                t.map_all_rows(|r| {
                    r.remove(ci);
                    Ok(())
                })?;
                t.columns.remove(ci);
                t.indexes.retain(|i| !i.cols.contains(&ci));
                for i in &mut t.indexes {
                    for c in &mut i.cols {
                        if *c > ci {
                            *c -= 1;
                        }
                    }
                    i.col = i.cols[0];
                }
                t.pk = match t.pk {
                    Some(p) if p == ci => None,
                    Some(p) if p > ci => Some(p - 1),
                    p => p,
                };
                t.checks.retain(|(_, e)| !expr_mentions(e, name));
                t.rebuild_indexes();
            }
            AlterAction::RenameColumn(from, to) => {
                let ci = t.col_index(from).ok_or_else(|| col_err(from))?;
                if t.col_index(to).is_some() {
                    return Err(DbError::new("42701", format!("kolom \"{}\" sudah ada", to)));
                }
                t.columns[ci].name = to.clone();
                for (_, e) in &mut t.checks {
                    rename_in_expr(e, from, to);
                }
                let tname = t.name.clone();
                for c in self.tables.values_mut() {
                    for col in &mut c.columns {
                        if let Some((pt, pc)) = &mut col.references {
                            if *pt == tname && pc == from {
                                *pc = to.clone();
                            }
                        }
                    }
                }
                for col in &mut t.columns {
                    if let Some((pt, pc)) = &mut col.references {
                        if *pt == tname && pc == from {
                            *pc = to.clone();
                        }
                    }
                }
            }
            AlterAction::RenameTable(new) => {
                if self.tables.contains_key(new) {
                    return Err(DbError::new("42P07", format!("tabel \"{}\" sudah ada", new)));
                }
                let oldname = std::mem::replace(&mut t.name, new.clone());
                for c in self.tables.values_mut().map(|c| &mut c.columns).chain(std::iter::once(&mut t.columns)) {
                    for col in c.iter_mut() {
                        if let Some((pt, _)) = &mut col.references {
                            if *pt == oldname {
                                *pt = new.clone();
                            }
                        }
                    }
                }
            }
            AlterAction::SetDefault(c, e) => {
                let ci = t.col_index(c).ok_or_else(|| col_err(c))?;
                t.columns[ci].default = e.clone();
                default_value(&t.columns[ci])?;
            }
            AlterAction::SetNotNull(c, nn) => {
                let ci = t.col_index(c).ok_or_else(|| col_err(c))?;
                if *nn {
                    if t.rows.iter().flatten().any(|r| r[ci].is_null()) {
                        return Err(DbError::new(
                            "23502",
                            format!("kolom \"{}\" masih berisi NULL", c),
                        ));
                    }
                } else if t.columns[ci].primary_key {
                    return Err(DbError::new("42P16", "kolom PRIMARY KEY harus NOT NULL"));
                }
                t.columns[ci].not_null = *nn;
            }
            AlterAction::AlterType(c, dt) => {
                let ci = t.col_index(c).ok_or_else(|| col_err(c))?;
                let dt = *dt;
                let cname = c.clone();
                t.map_all_rows(|r| {
                    let v = std::mem::replace(&mut r[ci], Value::Null);
                    r[ci] = coerce(v, dt).map_err(|m| data_err(format!("{} (kolom \"{}\")", m, cname)))?;
                    Ok(())
                })?;
                t.columns[ci].dtype = dt;
                if t.columns[ci].auto_increment && dt != DataType::Int {
                    t.columns[ci].auto_increment = false;
                }
                t.rebuild_indexes();
                // UNIQUE/PK bisa jadi bentrok setelah konversi (mis. 1.4 dan 1.2 -> 1)
                if t.pk == Some(ci) {
                    let mut seen = HashSet::new();
                    for r in t.rows.iter().flatten() {
                        if !r[ci].is_null() && !seen.insert(r[ci].key()) {
                            return Err(dup_err(&cname, &r[ci]));
                        }
                    }
                }
                for idx in t.indexes.iter().filter(|i| i.unique && i.cols.contains(&ci)) {
                    if let Some(v) = index_dup(&t.rows, idx) {
                        return Err(dup_err(&idx.name, &v));
                    }
                }
            }
            AlterAction::AddCheck(name, e) => {
                let n = name.clone().unwrap_or_else(|| format!("{}_check{}", t.name, t.checks.len() + 1));
                if t.checks.iter().any(|(x, _)| *x == n) {
                    return Err(DbError::new("42710", format!("constraint \"{}\" sudah ada", n)));
                }
                t.checks.push((n, e.clone()));
                self.validate_checks(tx, t)?;
            }
            AlterAction::AddUnique(name, c) => {
                self.add_unique_index(tx, t, name.clone(), c)?;
            }
            AlterAction::AddForeignKey(c, pt, pc, acts) => {
                let ci = t.col_index(c).ok_or_else(|| col_err(c))?;
                self.add_foreign_key(t, ci, pt, pc.as_deref(), *acts)?;
                self.validate_fk_rows(tx, t, ci)?;
            }
            AlterAction::DropConstraint(name, if_exists) => {
                let before = (t.checks.len(), t.indexes.len());
                t.checks.retain(|(n, _)| n != name);
                if let Some(p) = t.indexes.iter().position(|i| i.unique && i.name == *name) {
                    t.indexes.remove(p);
                }
                let mut fk_dropped = false;
                for col in &mut t.columns {
                    if col.references.is_some() && format!("{}_{}_fkey", t.name, col.name) == *name {
                        col.references = None;
                        fk_dropped = true;
                    }
                }
                if before == (t.checks.len(), t.indexes.len()) && !fk_dropped && !*if_exists {
                    return Err(DbError::new("42704", format!("constraint \"{}\" tidak ada", name)));
                }
            }
        }
        Ok(())
    }

    fn validate_checks(&self, tx: TxId, t: &Table) -> Result<(), DbError> {
        let checks = t.bound_checks()?;
        for s in 0..t.rows.len() {
            if let Some(r) = t.visible(s, tx) {
                Table::verify_checks(&checks, r)?;
            }
        }
        Ok(())
    }

    pub(super) fn add_unique_index(
        &self,
        _tx: TxId,
        t: &mut Table,
        name: Option<String>,
        cols: &[String],
    ) -> Result<(), DbError> {
        let mut cis = Vec::with_capacity(cols.len());
        for c in cols {
            cis.push(t.col_index(c).ok_or_else(|| col_err(c))?);
        }
        let name = name.unwrap_or_else(|| format!("{}_{}_key", t.name, cols.join("_")));
        if self.tables.values().chain(std::iter::once(&*t)).any(|x| x.indexes.iter().any(|i| i.name == name)) {
            return Err(DbError::new("42P07", format!("index \"{}\" sudah ada", name)));
        }
        let idx = Index::new(name, cis, true, false);
        if let Some(v) = index_dup(&t.rows, &idx) {
            return Err(dup_err(&idx.name, &v));
        }
        t.indexes.push(idx);
        t.rebuild_indexes();
        Ok(())
    }
}

fn fk_parent_err(child: &Table, ci: usize, v: &Value) -> DbError {
    DbError::new(
        "23503",
        format!(
            "FOREIGN KEY dilanggar: nilai {} masih dirujuk oleh {}.{}",
            v, child.name, child.columns[ci].name
        ),
    )
}

// ---------------------------------------------------------------------------
// VIEW
// ---------------------------------------------------------------------------

/// Nama tabel/view yang dirujuk sebuah SELECT (termasuk subquery & CTE).
fn referenced_names(s: &Select, out: &mut Vec<String>) {
    if let Some(f) = &s.from {
        out.push(f.clone());
    }
    let mut refs: Vec<&TableRef> = s.from_ref.iter().collect();
    refs.extend(s.joins.iter().map(|j| &j.table));
    for r in refs {
        match &r.subquery {
            Some(q) => referenced_names(q, out),
            None => out.push(r.name.clone()),
        }
    }
    for (_, q) in &s.ctes {
        referenced_names(q, out);
    }
    for (_, _, q) in &s.set_ops {
        referenced_names(q, out);
    }
    let mut c = s.clone();
    let mut subs = Vec::new();
    c.for_each_expr_mut(&mut |e| match e {
        Expr::Subquery(q) | Expr::Exists(q, _) | Expr::InSubquery(_, q, _) => subs.push((**q).clone()),
        _ => {}
    });
    for q in &subs {
        referenced_names(q, out);
    }
}

impl Database {
    pub fn view_names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.views.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn view_sql(&self, name: &str) -> Option<String> {
        self.views.get(name).map(|v| v.query.to_string())
    }

    pub(super) fn create_view(&mut self, tx: TxId, stmt: &Statement) -> Result<QueryResult, DbError> {
        let Statement::CreateView { name, columns, query, or_replace } = stmt else { unreachable!() };
        if self.tables.contains_key(name) {
            return Err(DbError::new("42P07", format!("sudah ada tabel bernama \"{}\"", name)));
        }
        if self.views.contains_key(name) && !or_replace {
            return Err(DbError::new("42P07", format!("view \"{}\" sudah ada", name)));
        }
        // tolak rujukan melingkar (v1 -> v2 -> v1)
        let mut seen = vec![];
        let mut stack = vec![];
        referenced_names(query, &mut stack);
        while let Some(n) = stack.pop() {
            if n == *name {
                return Err(DbError::new("42P17", format!("view \"{}\" merujuk dirinya sendiri", name)));
            }
            if seen.contains(&n) {
                continue;
            }
            if let Some(v) = self.views.get(&n) {
                referenced_names(&v.query, &mut stack);
            }
            seen.push(n);
        }
        // validasi & ambil nama kolom
        let desc = self.describe_select(query)?;
        let out_cols: Vec<String> = desc.columns.unwrap_or_default().into_iter().map(|c| c.0).collect();
        let mut q = (**query).clone();
        if !columns.is_empty() {
            if columns.len() != out_cols.len() {
                return Err(DbError::new(
                    "42601",
                    format!("view punya {} nama kolom tetapi query menghasilkan {} kolom", columns.len(), out_cols.len()),
                ));
            }
            let simple = q.set_ops.is_empty()
                && q.items.len() == columns.len()
                && q.items.iter().all(|i| matches!(i, SelectItem::Expr(..)));
            if simple {
                for (it, c) in q.items.iter_mut().zip(columns) {
                    if let SelectItem::Expr(_, a) = it {
                        *a = Some(c.clone());
                    }
                }
            } else {
                let mut outer = crate::parser::empty_select();
                outer.from_ref = Some(TableRef { name: "__v".into(), alias: Some("__v".into()), subquery: Some(Box::new(q)) });
                outer.items = out_cols
                    .iter()
                    .zip(columns)
                    .map(|(o, c)| SelectItem::Expr(Expr::Column(format!("__v.{}", o)), Some(c.clone())))
                    .collect();
                q = outer;
            }
        }
        let logged = Statement::CreateView { name: name.clone(), columns: vec![], query: Box::new(q.clone()), or_replace: true };
        self.view_seq += 1;
        let old = self.views.insert(name.clone(), ViewDef { query: q, seq: self.view_seq });
        self.log_ddl(tx, &logged, Undo::View(name.clone(), old));
        Ok(QueryResult::command("CREATE VIEW"))
    }

    pub(super) fn drop_view(&mut self, tx: TxId, stmt: &Statement, name: &str, if_exists: bool) -> Result<QueryResult, DbError> {
        match self.views.remove(name) {
            None if if_exists => Ok(QueryResult::command("DROP VIEW")),
            None => Err(DbError::new("42P01", format!("view \"{}\" tidak ada", name))),
            Some(old) => {
                self.log_ddl(tx, stmt, Undo::View(name.to_string(), Some(old)));
                Ok(QueryResult::command("DROP VIEW"))
            }
        }
    }
}
