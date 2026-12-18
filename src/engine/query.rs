//! Query kompleks: WITH (CTE), UNION/INTERSECT/EXCEPT, subquery, DISTINCT, dan JOIN
//! (hash join, index nested-loop join, nested loop; INNER/LEFT/RIGHT/FULL/CROSS).
//!
//! Sumber data hasil JOIN/subquery dibentuk menjadi tabel sementara berkolom
//! "alias.kolom", lalu diproses pipeline SELECT biasa (WHERE, GROUP BY, ORDER BY,
//! LIMIT, agregasi paralel).

use super::*;
use std::borrow::Cow;

/// Tabel sementara yang terlihat oleh query (hasil CTE).
#[derive(Default)]
pub(super) struct Scope<'p> {
    tables: HashMap<String, Table>,
    parent: Option<&'p Scope<'p>>,
}

impl<'p> Scope<'p> {
    fn get(&self, name: &str) -> Option<&Table> {
        self.tables
            .get(name)
            .or_else(|| self.parent.and_then(|p| p.get(name)))
    }
}

/// Kunci untuk mencocokkan nilai antar tipe (1 = 1.0 = 1.00).
fn join_key(v: &Value) -> Key {
    match v {
        Value::Int(i) => Key::Dec(*i as i128, 0),
        Value::Decimal(d) => {
            let n = d.normalize();
            Key::Dec(n.m, n.s)
        }
        Value::Float(f) if f.fract() == 0.0 && f.abs() < 1e18 => Key::Dec(*f as i128, 0),
        Value::Date(d) => Key::Ts(*d as i64 * crate::datetime::MICROS_PER_DAY),
        v => v.key(),
    }
}

/// Ubah hasil query menjadi tabel sementara.
fn result_to_table(name: &str, r: QueryResult) -> Table {
    let cols: Vec<Column> = r
        .columns
        .unwrap_or_default()
        .into_iter()
        .map(|(n, t)| Column {
            name: n,
            dtype: t,
            not_null: false,
            primary_key: false,
            auto_increment: false,
            default: None,
            references: None,
                fk_actions: Default::default(),
        })
        .collect();
    let mut t = Table::new(0, name.to_string(), cols);
    for (i, row) in r.rows.into_iter().enumerate() {
        t.push_row(row, i as u64 + 1);
    }
    t
}

/// Sumber-sumber mana yang dirujuk ekspresi (berdasarkan rentang kolom).
fn sources_of(e: &Expr, offsets: &[usize]) -> Vec<usize> {
    let mut out = Vec::new();
    e.visit(&mut |x| {
        if let Expr::ColumnIdx(i) = x {
            let s = offsets.partition_point(|o| *o <= *i) - 1;
            if !out.contains(&s) {
                out.push(s);
            }
        }
    });
    out
}

fn shift(e: &Expr, by: usize) -> Expr {
    let mut e = e.clone();
    e.rewrite(&mut |x| {
        if let Expr::ColumnIdx(i) = x {
            *i -= by;
        }
    });
    e
}

fn and_all(es: Vec<Expr>) -> Option<Expr> {
    es.into_iter()
        .reduce(|a, b| Expr::Binary(Box::new(a), BinOp::And, Box::new(b)))
}

fn passes(filter: &Option<Expr>, row: &[Value]) -> Result<bool, DbError> {
    match filter {
        None => Ok(true),
        Some(f) => Ok(eval_cow(f, row)?.truthy() == Some(true)),
    }
}

impl Database {
    pub(super) fn run_select(&self, s: &Select, tx: TxId) -> Result<QueryResult, DbError> {
        self.run_query(s, tx, &Scope::default(), false)
    }

    pub(super) fn describe_select(&self, s: &Select) -> Result<QueryResult, DbError> {
        self.run_query(s, 0, &Scope::default(), true)
    }

    pub(super) fn run_query(
        &self,
        s: &Select,
        tx: TxId,
        scope: &Scope,
        describe: bool,
    ) -> Result<QueryResult, DbError> {
        if !s.ctes.is_empty() {
            let mut sc = Scope { tables: HashMap::new(), parent: Some(scope) };
            for (name, q) in &s.ctes {
                let r = self.run_query(q, tx, &sc, describe)?;
                sc.tables.insert(name.clone(), result_to_table(name, r));
            }
            let mut inner = s.clone();
            inner.ctes.clear();
            return self.run_query(&inner, tx, &sc, describe);
        }
        if !s.set_ops.is_empty() {
            return self.run_set_ops(s, tx, scope, describe);
        }
        self.run_core(s, tx, scope, describe)
    }

    fn run_set_ops(&self, s: &Select, tx: TxId, scope: &Scope, describe: bool) -> Result<QueryResult, DbError> {
        let mut first = s.clone();
        first.set_ops.clear();
        first.order_by.clear();
        first.limit = None;
        first.offset = None;
        let mut acc = self.run_query(&first, tx, scope, describe)?;
        let ncols = acc.columns.as_ref().map_or(0, |c| c.len());
        let row_key = |r: &[Value]| -> Vec<Key> { r.iter().map(join_key).collect() };
        for (op, all, q) in &s.set_ops {
            let r = self.run_query(q, tx, scope, describe)?;
            if r.columns.as_ref().map_or(0, |c| c.len()) != ncols {
                return Err(DbError::new(
                    "42601",
                    "setiap bagian UNION/INTERSECT/EXCEPT harus punya jumlah kolom yang sama",
                ));
            }
            // tipe kolom: bila berbeda, pakai yang lebih umum
            if let (Some(a), Some(b)) = (acc.columns.as_mut(), r.columns.as_ref()) {
                for (x, y) in a.iter_mut().zip(b) {
                    if x.1 != y.1 {
                        x.1 = match (x.1, y.1) {
                            (DataType::Int, DataType::Decimal(_)) | (DataType::Decimal(_), DataType::Int) => {
                                DataType::Decimal(crate::decimal::FREE)
                            }
                            (a, b) if a.is_numeric() && b.is_numeric() => DataType::Float,
                            (DataType::Date, DataType::Timestamp) => DataType::Timestamp,
                            _ => DataType::Text,
                        };
                    }
                }
            }
            match (op, all) {
                (SetOp::Union, true) => acc.rows.extend(r.rows),
                (SetOp::Union, false) => {
                    acc.rows.extend(r.rows);
                    let mut seen = HashSet::new();
                    acc.rows.retain(|row| seen.insert(row_key(row)));
                }
                (SetOp::Intersect, _) => {
                    let other: HashSet<Vec<Key>> = r.rows.iter().map(|x| row_key(x)).collect();
                    let mut seen = HashSet::new();
                    acc.rows.retain(|row| {
                        let k = row_key(row);
                        other.contains(&k) && (*all || seen.insert(k))
                    });
                }
                (SetOp::Except, _) => {
                    let other: HashSet<Vec<Key>> = r.rows.iter().map(|x| row_key(x)).collect();
                    let mut seen = HashSet::new();
                    acc.rows.retain(|row| {
                        let k = row_key(row);
                        !other.contains(&k) && (*all || seen.insert(k))
                    });
                }
            }
        }
        // ORDER BY / LIMIT berlaku untuk hasil gabungan (berdasarkan kolom output)
        let names: Vec<String> = acc.columns.as_ref().map(|c| c.iter().map(|x| x.0.clone()).collect()).unwrap_or_default();
        let mut keys = Vec::new();
        for o in &s.order_by {
            let i = match &o.expr {
                Expr::Literal(Value::Int(n)) if *n >= 1 && (*n as usize) <= ncols => *n as usize - 1,
                Expr::Column(c) => names
                    .iter()
                    .position(|n| n == plain_name(c))
                    .ok_or_else(|| DbError::new("42703", format!("kolom \"{}\" tidak ada di hasil UNION", c)))?,
                _ => {
                    return Err(DbError::new(
                        "0A000",
                        "ORDER BY pada UNION hanya boleh memakai nama/posisi kolom output",
                    ))
                }
            };
            keys.push((i, o.desc));
        }
        if !keys.is_empty() {
            acc.rows.sort_by(|a, b| {
                for (i, d) in &keys {
                    let c = order_cmp(&a[*i], &b[*i]);
                    if c != Ordering::Equal {
                        return if *d { c.reverse() } else { c };
                    }
                }
                Ordering::Equal
            });
        }
        let limit = const_usize(s.limit.as_ref(), "LIMIT")?;
        let offset = const_usize(s.offset.as_ref(), "OFFSET")?.unwrap_or(0);
        acc.rows.drain(..offset.min(acc.rows.len()));
        if let Some(l) = limit {
            acc.rows.truncate(l);
        }
        acc.tag = format!("SELECT {}", acc.rows.len());
        Ok(acc)
    }

    /// Ganti subquery (tidak berkorelasi) dengan hasilnya.
    pub(super) fn resolve_subqueries(
        &self,
        e: &mut Expr,
        tx: TxId,
        scope: &Scope,
        describe: bool,
    ) -> Result<(), DbError> {
        let mut err = None;
        e.rewrite(&mut |x| {
            if err.is_some() {
                return;
            }
            let run = |q: &Select| -> Result<QueryResult, DbError> {
                self.run_query(q, tx, scope, describe).map_err(|mut e| {
                    if e.code == "42703" {
                        e.message.push_str(" (subquery berkorelasi belum didukung; ubah menjadi JOIN)");
                    }
                    e
                })
            };
            let r: Result<Option<Expr>, DbError> = (|| {
                Ok(match x {
                    Expr::Subquery(q) => {
                        let r = run(q)?;
                        if r.columns.as_ref().map_or(0, |c| c.len()) != 1 {
                            return Err(DbError::new("42601", "subquery skalar harus menghasilkan tepat satu kolom"));
                        }
                        if r.rows.len() > 1 {
                            return Err(DbError::new("21000", "subquery skalar menghasilkan lebih dari satu baris"));
                        }
                        let v = r.rows.into_iter().next().map(|mut row| row.remove(0)).unwrap_or(Value::Null);
                        Some(Expr::Literal(v))
                    }
                    Expr::InSubquery(lhs, q, neg) => {
                        let r = run(q)?;
                        if r.columns.as_ref().map_or(0, |c| c.len()) != 1 {
                            return Err(DbError::new("42601", "subquery IN harus menghasilkan tepat satu kolom"));
                        }
                        let mut seen = HashSet::new();
                        let list: Vec<Expr> = r
                            .rows
                            .into_iter()
                            .filter_map(|mut row| {
                                let v = row.remove(0);
                                seen.insert(join_key(&v)).then_some(Expr::Literal(v))
                            })
                            .collect();
                        Some(Expr::InList(lhs.clone(), list, *neg))
                    }
                    Expr::Exists(q, neg) => {
                        let mut q2 = (**q).clone();
                        if q2.set_ops.is_empty() && q2.group_by.is_empty() && q2.having.is_none() {
                            q2.limit = Some(Expr::Literal(Value::Int(1)));
                        }
                        let r = run(&q2)?;
                        Some(Expr::Literal(Value::Bool(r.rows.is_empty() == *neg)))
                    }
                    _ => None,
                })
            })();
            match r {
                Ok(Some(n)) => *x = n,
                Ok(None) => {}
                Err(e) => err = Some(e),
            }
        });
        match err {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    pub(super) fn resolve_select_subqueries(
        &self,
        s: &mut Select,
        tx: TxId,
        scope: &Scope,
        describe: bool,
    ) -> Result<(), DbError> {
        let mut exprs: Vec<&mut Expr> = Vec::new();
        for it in &mut s.items {
            if let SelectItem::Expr(e, _) = it {
                exprs.push(e);
            }
        }
        exprs.extend(s.filter.iter_mut());
        exprs.extend(s.having.iter_mut());
        for j in &mut s.joins {
            exprs.extend(j.on.iter_mut());
        }
        for e in exprs {
            if e.has_subquery() {
                self.resolve_subqueries(e, tx, scope, describe)?;
            }
        }
        Ok(())
    }

    fn select_has_subquery(s: &Select) -> bool {
        s.items.iter().any(|i| matches!(i, SelectItem::Expr(e, _) if e.has_subquery()))
            || s.filter.as_ref().map_or(false, |e| e.has_subquery())
            || s.having.as_ref().map_or(false, |e| e.has_subquery())
            || s.joins.iter().any(|j| j.on.as_ref().map_or(false, |e| e.has_subquery()))
    }

    fn run_core(&self, s: &Select, tx: TxId, scope: &Scope, describe: bool) -> Result<QueryResult, DbError> {
        let mut s: Cow<Select> = Cow::Borrowed(s);
        if !self.views.is_empty() {
            self.expand_views(&mut s, scope);
        }
        if Self::select_has_subquery(&s) {
            self.resolve_select_subqueries(s.to_mut(), tx, scope, describe)?;
        }
        let simple = s.joins.is_empty() && s.from_ref.as_ref().map_or(true, |r| r.subquery.is_none());
        let temp;
        let table: Option<&Table> = if simple {
            match &s.from {
                Some(n) => Some(match scope.get(n) {
                    Some(t) => t,
                    None => self.table(n)?,
                }),
                None => None,
            }
        } else {
            temp = self.build_from(&s, tx, scope, describe)?;
            Some(&temp)
        };
        if select_has_window(&s) {
            return self.run_window(&s, tx, table, describe);
        }
        if describe {
            let p = self.plan_select(&s, table)?;
            return Ok(QueryResult {
                columns: Some(p.outputs.iter().map(|(n, _)| n.clone()).zip(p.types).collect()),
                rows: vec![],
                tag: "SELECT 0".into(),
            });
        }
        if !s.distinct {
            return self.run_select_on(&s, tx, table);
        }
        // DISTINCT: jalankan tanpa LIMIT/OFFSET, buang duplikat, lalu potong
        let (limit, offset) = (
            const_usize(s.limit.as_ref(), "LIMIT")?,
            const_usize(s.offset.as_ref(), "OFFSET")?.unwrap_or(0),
        );
        let s2 = s.to_mut();
        s2.limit = None;
        s2.offset = None;
        let mut r = self.run_select_on(s2, tx, table)?;
        let mut seen = HashSet::new();
        r.rows.retain(|row| seen.insert(row.iter().map(join_key).collect::<Vec<_>>()));
        r.rows.drain(..offset.min(r.rows.len()));
        if let Some(l) = limit {
            r.rows.truncate(l);
        }
        r.tag = format!("SELECT {}", r.rows.len());
        Ok(r)
    }

    /// Ganti rujukan VIEW di FROM/JOIN dengan subquery definisinya.
    fn expand_views(&self, s: &mut Cow<Select>, scope: &Scope) {
        let is_view = |n: &str| scope.get(n).is_none() && !self.tables.contains_key(n) && self.views.contains_key(n);
        let needs = s.from_ref.as_ref().map_or(s.from.as_deref().map_or(false, |n| is_view(n)), |r| r.subquery.is_none() && is_view(&r.name))
            || s.joins.iter().any(|j| j.table.subquery.is_none() && is_view(&j.table.name));
        if !needs {
            return;
        }
        let s = s.to_mut();
        if s.from_ref.is_none() {
            if let Some(n) = s.from.clone() {
                s.from_ref = Some(TableRef { name: n, alias: None, subquery: None });
            }
        }
        let fix = |r: &mut TableRef| {
            if r.subquery.is_none() && is_view(&r.name) {
                r.subquery = Some(Box::new(self.views[&r.name].query.clone()));
                if r.alias.is_none() {
                    r.alias = Some(r.name.clone());
                }
            }
        };
        if let Some(r) = s.from_ref.as_mut() {
            fix(r);
        }
        for j in &mut s.joins {
            fix(&mut j.table);
        }
    }

    /// Bentuk tabel sementara dari FROM + JOIN.
    fn build_from(&self, s: &Select, tx: TxId, scope: &Scope, describe: bool) -> Result<Table, DbError> {
        // 1) kumpulkan sumber
        let mut refs: Vec<&TableRef> = Vec::new();
        let base_ref;
        match &s.from_ref {
            Some(r) => refs.push(r),
            None => {
                base_ref = TableRef { name: s.from.clone().unwrap_or_default(), alias: None, subquery: None };
                refs.push(&base_ref);
            }
        }
        for j in &s.joins {
            refs.push(&j.table);
        }
        let mut srcs: Vec<(String, Cow<Table>)> = Vec::with_capacity(refs.len());
        for r in &refs {
            let alias = r.visible_name().to_string();
            if srcs.iter().any(|(a, _)| *a == alias) {
                return Err(DbError::new(
                    "42712",
                    format!("nama tabel \"{}\" dipakai lebih dari sekali; beri alias berbeda", alias),
                ));
            }
            let t: Cow<Table> = match &r.subquery {
                Some(q) => Cow::Owned(result_to_table(&alias, self.run_query(q, tx, scope, describe)?)),
                None => match scope.get(&r.name) {
                    Some(t) => Cow::Borrowed(t),
                    None => Cow::Borrowed(self.table(&r.name)?),
                },
            };
            srcs.push((alias, t));
        }
        // 2) kolom gabungan "alias.kolom"
        let mut offsets = Vec::with_capacity(srcs.len() + 1);
        let mut all_cols: Vec<Column> = Vec::new();
        let mut local_cols: Vec<Vec<Column>> = Vec::new();
        for (alias, t) in &srcs {
            offsets.push(all_cols.len());
            let mut lc = Vec::new();
            for c in &t.columns {
                let mut c2 = c.clone();
                c2.name = format!("{}.{}", alias, plain_name(&c.name));
                c2.primary_key = false;
                c2.auto_increment = false;
                c2.not_null = false;
                c2.references = None;
                c2.default = None;
                lc.push(c2.clone());
                all_cols.push(c2);
            }
            local_cols.push(lc);
        }
        offsets.push(all_cols.len());
        let width = all_cols.len();
        let mut out = Table::new(0, "join".into(), all_cols.clone());
        if describe {
            return Ok(out);
        }

        // 3) sumber yang bisa bernilai NULL karena outer join
        let n = srcs.len();
        let mut nullable = vec![false; n];
        for (j, join) in s.joins.iter().enumerate() {
            let k = j + 1;
            match join.kind {
                JoinKind::Left => nullable[k] = true,
                JoinKind::Right => (0..k).for_each(|i| nullable[i] = true),
                JoinKind::Full => (0..=k).for_each(|i| nullable[i] = true),
                _ => {}
            }
        }
        // 4) konjungsi WHERE yang bisa didorong ke satu sumber
        let mut where_conj: Vec<(Expr, Vec<usize>)> = Vec::new();
        if let Some(f) = &s.filter {
            let mut cs = Vec::new();
            split_and(f, &mut cs);
            for c in cs {
                if contains_aggregate(c) {
                    continue;
                }
                if let Ok(b) = bind(c, &all_cols) {
                    let srcs_used = sources_of(&b, &offsets);
                    where_conj.push((b, srcs_used));
                }
            }
        }
        let local_filter = |k: usize, extra: &[Expr]| -> Option<Expr> {
            let mut fs: Vec<Expr> = Vec::new();
            if !nullable[k] {
                for (b, used) in &where_conj {
                    if used.len() == 1 && used[0] == k {
                        fs.push(shift(b, offsets[k]));
                    }
                }
            }
            fs.extend(extra.iter().cloned());
            and_all(fs)
        };
        let scan = |k: usize, filter: Option<Expr>| -> Result<Vec<Vec<Value>>, DbError> {
            let t = &srcs[k].1;
            let mut rows = Vec::new();
            t.for_each_match(tx, filter.as_ref(), |_, r| {
                rows.push(r.to_vec());
                Ok(true)
            })?;
            Ok(rows)
        };

        // 5) sumber pertama
        let mut cur: Vec<Vec<Value>> = scan(0, local_filter(0, &[]))?;

        // 6) gabungkan sumber berikutnya satu per satu
        for (j, join) in s.joins.iter().enumerate() {
            let k = j + 1;
            let (off, nk) = (offsets[k], offsets[k + 1] - offsets[k]);
            let prefix = &all_cols[..offsets[k + 1]];
            let mut on_conj: Vec<Expr> = Vec::new();
            if let Some(on) = &join.on {
                let mut cs = Vec::new();
                split_and(on, &mut cs);
                for c in cs {
                    on_conj.push(bind(c, prefix)?);
                }
            }
            // pasangan equi-join: kiri (sumber < k) = kanan (sumber k)
            let mut keys_l: Vec<Expr> = Vec::new();
            let mut keys_r: Vec<Expr> = Vec::new();
            let mut residual: Vec<Expr> = Vec::new();
            let mut right_only: Vec<Expr> = Vec::new();
            let classify = |e: &Expr, keys_l: &mut Vec<Expr>, keys_r: &mut Vec<Expr>| -> bool {
                if let Expr::Binary(a, BinOp::Eq, b) = e {
                    let (sa, sb) = (sources_of(a, &offsets), sources_of(b, &offsets));
                    let left_side = |v: &Vec<usize>| !v.is_empty() && v.iter().all(|x| *x < k);
                    let right_side = |v: &Vec<usize>| v.len() == 1 && v[0] == k;
                    if left_side(&sa) && right_side(&sb) {
                        keys_l.push((**a).clone());
                        keys_r.push(shift(b, off));
                        return true;
                    }
                    if left_side(&sb) && right_side(&sa) {
                        keys_l.push((**b).clone());
                        keys_r.push(shift(a, off));
                        return true;
                    }
                }
                false
            };
            for c in on_conj {
                if classify(&c, &mut keys_l, &mut keys_r) {
                    continue;
                }
                let used = sources_of(&c, &offsets);
                if used.len() == 1 && used[0] == k && matches!(join.kind, JoinKind::Inner | JoinKind::Left) {
                    right_only.push(shift(&c, off));
                } else {
                    residual.push(c);
                }
            }
            if matches!(join.kind, JoinKind::Inner | JoinKind::Cross) && !nullable[k] {
                // WHERE a.x = b.y pada join koma / INNER juga dipakai sebagai kunci join
                for (b, used) in &where_conj {
                    if used.iter().all(|x| *x <= k) && used.contains(&k) && used.len() > 1 {
                        let mut kl = Vec::new();
                        let mut kr = Vec::new();
                        if classify(b, &mut kl, &mut kr) {
                            keys_l.extend(kl);
                            keys_r.extend(kr);
                        }
                    }
                }
            }
            let residual = and_all(residual);
            let right_filter = local_filter(k, &right_only);
            let right_t = &srcs[k].1;
            let keep_left = matches!(join.kind, JoinKind::Left | JoinKind::Full);
            let keep_right = matches!(join.kind, JoinKind::Right | JoinKind::Full);
            let mut next: Vec<Vec<Value>> = Vec::new();
            let combine = |l: &[Value], r: &[Value]| -> Vec<Value> {
                let mut row = Vec::with_capacity(offsets[k + 1]);
                row.extend_from_slice(l);
                row.extend_from_slice(r);
                row
            };

            // index nested-loop: sisi kiri kecil, kolom kanan ber-index
            let idx_col = match (keys_r.first(), keys_r.len()) {
                (Some(Expr::ColumnIdx(c)), 1) => Some(*c),
                _ => None,
            };
            let indexed = idx_col.map_or(false, |c| {
                right_t.pk == Some(c) || right_t.indexes.iter().any(|i| i.single(c))
            });
            if indexed && !keep_right && cur.len().saturating_mul(8) < right_t.live.max(64) {
                let c = idx_col.unwrap();
                let dt = right_t.columns[c].dtype;
                for l in &cur {
                    let v = eval(&keys_l[0], l)?;
                    let mut matched = false;
                    if !v.is_null() {
                        if let Ok(v) = coerce(v, dt) {
                            let k0 = v.key();
                            let slots: Vec<usize> = if right_t.pk == Some(c) {
                                right_t.pk_index.get(&k0).copied().into_iter().collect()
                            } else {
                                let idx = right_t.indexes.iter().find(|i| i.single(c)).unwrap();
                                idx.set
                                    .range((k0.clone(), 0)..=(k0.clone(), usize::MAX))
                                    .map(|(_, s)| *s)
                                    .collect()
                            };
                            for sl in slots {
                                let Some(r) = right_t.visible(sl, tx) else { continue };
                                if r[c].key() != k0 || !passes(&right_filter, r)? {
                                    continue;
                                }
                                let row = combine(l, r);
                                if passes(&residual, &row)? {
                                    matched = true;
                                    next.push(row);
                                }
                            }
                        }
                    }
                    if !matched && keep_left {
                        let mut row = l.clone();
                        row.resize(offsets[k + 1], Value::Null);
                        next.push(row);
                    }
                }
                cur = next;
                continue;
            }

            let right_rows = scan_with(right_t, tx, &right_filter)?;
            let mut right_matched = vec![false; if keep_right { right_rows.len() } else { 0 }];
            if !keys_l.is_empty() {
                // hash join: bangun tabel hash dari sisi yang lebih kecil? (selalu kanan, sederhana & stabil)
                let mut ht: HashMap<Vec<Key>, Vec<usize>> = HashMap::with_capacity(right_rows.len());
                'rows: for (i, r) in right_rows.iter().enumerate() {
                    let mut kv = Vec::with_capacity(keys_r.len());
                    for e in &keys_r {
                        let v = eval_cow(e, r)?;
                        if v.is_null() {
                            continue 'rows;
                        }
                        kv.push(join_key(&v));
                    }
                    ht.entry(kv).or_default().push(i);
                }
                'left: for l in &cur {
                    let mut kv = Vec::with_capacity(keys_l.len());
                    let mut null = false;
                    for e in &keys_l {
                        let v = eval_cow(e, l)?;
                        if v.is_null() {
                            null = true;
                            break;
                        }
                        kv.push(join_key(&v));
                    }
                    let mut matched = false;
                    if !null {
                        if let Some(list) = ht.get(&kv) {
                            for &i in list {
                                let row = combine(l, &right_rows[i]);
                                if passes(&residual, &row)? {
                                    matched = true;
                                    if keep_right {
                                        right_matched[i] = true;
                                    }
                                    next.push(row);
                                }
                            }
                        }
                    }
                    if !matched && keep_left {
                        let mut row = l.clone();
                        row.resize(offsets[k + 1], Value::Null);
                        next.push(row);
                    }
                    continue 'left;
                }
            } else {
                // nested loop
                let limit_rows = 50_000_000usize;
                if cur.len().saturating_mul(right_rows.len().max(1)) > limit_rows && residual.is_none() && join.kind == JoinKind::Cross {
                    return Err(DbError::new(
                        "54000",
                        "CROSS JOIN terlalu besar (lebih dari 50 juta baris); tambahkan kondisi JOIN",
                    ));
                }
                for l in &cur {
                    let mut matched = false;
                    for (i, r) in right_rows.iter().enumerate() {
                        let row = combine(l, r);
                        if passes(&residual, &row)? {
                            matched = true;
                            if keep_right {
                                right_matched[i] = true;
                            }
                            next.push(row);
                        }
                    }
                    if !matched && keep_left {
                        let mut row = l.clone();
                        row.resize(offsets[k + 1], Value::Null);
                        next.push(row);
                    }
                }
            }
            if keep_right {
                for (i, r) in right_rows.iter().enumerate() {
                    if !right_matched[i] {
                        let mut row = vec![Value::Null; off];
                        row.extend_from_slice(r);
                        next.push(row);
                    }
                }
            }
            let _ = nk;
            cur = next;
        }
        for (i, mut row) in cur.into_iter().enumerate() {
            row.resize(width, Value::Null);
            out.push_row(row, i as u64 + 1);
        }
        Ok(out)
    }
}

fn scan_with(t: &Table, tx: TxId, filter: &Option<Expr>) -> Result<Vec<Vec<Value>>, DbError> {
    let mut rows = Vec::new();
    t.for_each_match(tx, filter.as_ref(), |_, r| {
        rows.push(r.to_vec());
        Ok(true)
    })?;
    Ok(rows)
}

// ---------------------------------------------------------------------------
// Window function: f(..) OVER (PARTITION BY .. ORDER BY ..)
// ---------------------------------------------------------------------------

const WIN: &str = "__window";

fn is_window(e: &Expr) -> bool {
    matches!(e, Expr::Function(n, _) if n == WIN)
}

fn contains_window(e: &Expr) -> bool {
    let mut f = false;
    e.visit(&mut |x| {
        if is_window(x) {
            f = true
        }
    });
    f
}

pub(super) fn select_has_window(s: &Select) -> bool {
    s.items.iter().any(|it| matches!(it, SelectItem::Expr(e, _) if contains_window(e)))
        || s.order_by.iter().any(|o| contains_window(&o.expr))
}

struct WinSpec {
    name: String,
    frame: i64,
    args: Vec<usize>,
    parts: Vec<usize>,
    order: Vec<(usize, bool)>,
}

/// Pecah ekspresi: bagian tanpa window dihitung di query dalam (kolom "__iN"),
/// window menjadi kolom "__wN".
struct Lifter {
    inner: Vec<SelectItem>,
    wins: Vec<WinSpec>,
}

impl Lifter {
    fn push_inner(&mut self, e: &Expr) -> usize {
        let k = self.inner.len();
        self.inner.push(SelectItem::Expr(e.clone(), Some(format!("__i{}", k))));
        k
    }

    fn lift(&mut self, e: &Expr) -> Result<Expr, DbError> {
        if !contains_window(e) {
            if matches!(e, Expr::Literal(_) | Expr::Param(_)) {
                return Ok(e.clone());
            }
            let k = self.push_inner(e);
            return Ok(Expr::Column(format!("__i{}", k)));
        }
        if let Expr::Function(n, a) = e {
            if n == WIN {
                return self.window(a);
            }
        }
        let b = |x: &Expr, me: &mut Lifter| -> Result<Box<Expr>, DbError> { Ok(Box::new(me.lift(x)?)) };
        Ok(match e {
            Expr::Binary(l, op, r) => Expr::Binary(b(l, self)?, *op, b(r, self)?),
            Expr::Neg(x) => Expr::Neg(b(x, self)?),
            Expr::Not(x) => Expr::Not(b(x, self)?),
            Expr::IsNull(x, n) => Expr::IsNull(b(x, self)?, *n),
            Expr::Cast(x, t) => Expr::Cast(b(x, self)?, *t),
            Expr::Like(l, r, n) => Expr::Like(b(l, self)?, b(r, self)?, *n),
            Expr::InList(x, list, n) => Expr::InList(
                b(x, self)?,
                list.iter().map(|y| self.lift(y)).collect::<Result<_, _>>()?,
                *n,
            ),
            Expr::Function(n, args) => {
                Expr::Function(n.clone(), args.iter().map(|y| self.lift(y)).collect::<Result<_, _>>()?)
            }
            Expr::Case(op, whens, els) => Expr::Case(
                match op {
                    Some(o) => Some(b(o, self)?),
                    None => None,
                },
                whens
                    .iter()
                    .map(|(w, t)| Ok((self.lift(w)?, self.lift(t)?)))
                    .collect::<Result<_, DbError>>()?,
                match els {
                    Some(x) => Some(b(x, self)?),
                    None => None,
                },
            ),
            _ => return Err(DbError::new("0A000", "window function di posisi ini belum didukung")),
        })
    }

    fn window(&mut self, a: &[Expr]) -> Result<Expr, DbError> {
        let bad = || DbError::new("42601", "definisi window tidak valid");
        let lit_int = |e: Option<&Expr>| match e {
            Some(Expr::Literal(Value::Int(n))) => Ok(*n as usize),
            _ => Err(bad()),
        };
        let name = match a.first() {
            Some(Expr::Literal(Value::Text(n))) => n.clone(),
            _ => return Err(bad()),
        };
        let frame = lit_int(a.get(1))? as i64;
        let mut p = 2;
        let na = lit_int(a.get(p))?;
        p += 1;
        let mut args = Vec::new();
        for e in &a[p..p + na] {
            if contains_window(e) {
                return Err(DbError::new("42P20", "window function tidak boleh bersarang"));
            }
            args.push(self.push_inner(e));
        }
        p += na;
        let np = lit_int(a.get(p))?;
        p += 1;
        let mut parts = Vec::new();
        for e in &a[p..p + np] {
            parts.push(self.push_inner(e));
        }
        p += np;
        let no = lit_int(a.get(p))?;
        p += 1;
        let mut order = Vec::new();
        for k in 0..no {
            let e = a.get(p + 2 * k).ok_or_else(bad)?;
            let desc = matches!(a.get(p + 2 * k + 1), Some(Expr::Literal(Value::Bool(true))));
            order.push((self.push_inner(e), desc));
        }
        let j = self.wins.len();
        self.wins.push(WinSpec { name, frame, args, parts, order });
        Ok(Expr::Column(format!("__w{}", j)))
    }
}

/// Urutan nilai untuk window/ORDER BY: NULL di akhir (ASC).
fn cmp_nulls_last(a: &Value, b: &Value) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match (a.is_null(), b.is_null()) {
        (true, true) => Equal,
        (true, false) => Greater,
        (false, true) => Less,
        _ => crate::value::compare(a, b).unwrap_or(Equal),
    }
}

fn window_type(w: &WinSpec, types: &[DataType]) -> DataType {
    let arg = w.args.first().map(|i| types[*i]).unwrap_or(DataType::Int);
    match w.name.as_str() {
        "row_number" | "rank" | "dense_rank" | "ntile" | "count" | "count_star" => DataType::Int,
        "percent_rank" | "cume_dist" => DataType::Float,
        "avg" => match arg {
            DataType::Float => DataType::Float,
            _ => DataType::Decimal(crate::decimal::FREE),
        },
        _ => arg,
    }
}

fn compute_window(w: &WinSpec, rows: &[Vec<Value>]) -> Result<Vec<Value>, DbError> {
    use std::cmp::Ordering::*;
    let n = rows.len();
    let mut idx: Vec<usize> = (0..n).collect();
    let same_part = |a: usize, b: usize| w.parts.iter().all(|p| cmp_nulls_last(&rows[a][*p], &rows[b][*p]) == Equal);
    let peer = |a: usize, b: usize| w.order.iter().all(|(o, _)| cmp_nulls_last(&rows[a][*o], &rows[b][*o]) == Equal);
    idx.sort_by(|&a, &b| {
        for p in &w.parts {
            let c = cmp_nulls_last(&rows[a][*p], &rows[b][*p]);
            if c != Equal {
                return c;
            }
        }
        for (o, desc) in &w.order {
            let c = cmp_nulls_last(&rows[a][*o], &rows[b][*o]);
            let c = if *desc { c.reverse() } else { c };
            if c != Equal {
                return c;
            }
        }
        Equal
    });
    let arg = |r: usize, k: usize| -> Value { w.args.get(k).map(|i| rows[r][*i].clone()).unwrap_or(Value::Null) };
    let agg_kind = match w.name.as_str() {
        "sum" => Some(AggKind::Sum),
        "avg" => Some(AggKind::Avg),
        "count" => Some(AggKind::Count),
        "count_star" => Some(AggKind::CountStar),
        "min" => Some(AggKind::Min),
        "max" => Some(AggKind::Max),
        "bool_and" | "every" => Some(AggKind::BoolAnd),
        "bool_or" => Some(AggKind::BoolOr),
        _ => None,
    };
    let mut out = vec![Value::Null; n];
    let mut start = 0;
    while start < n {
        let mut end = start + 1;
        while end < n && same_part(idx[start], idx[end]) {
            end += 1;
        }
        let part = &idx[start..end];
        let m = part.len();
        // batas kelompok sebaya (peer) untuk setiap posisi
        let mut peer_start = vec![0usize; m];
        let mut peer_end = vec![0usize; m];
        let mut i = 0;
        while i < m {
            let mut j = i + 1;
            while j < m && (w.order.is_empty() || peer(part[i], part[j])) {
                j += 1;
            }
            for k in i..j {
                peer_start[k] = i;
                peer_end[k] = j;
            }
            i = j;
        }
        match (w.name.as_str(), agg_kind) {
            (_, Some(kind)) => {
                let feed = |acc: &mut Acc, r: usize| acc.update(kind, if kind == AggKind::CountStar { None } else { Some(&rows[r][w.args[0]]) });
                if kind != AggKind::CountStar && w.args.is_empty() {
                    return Err(DbError::new("42601", format!("{}() butuh argumen", w.name)));
                }
                if w.frame == 2 || w.order.is_empty() {
                    let mut acc = Acc::new();
                    for &r in part {
                        feed(&mut acc, r)?;
                    }
                    let v = acc.finish(kind);
                    for &r in part {
                        out[r] = v.clone();
                    }
                } else if w.frame == 1 {
                    let mut acc = Acc::new();
                    for &r in part {
                        feed(&mut acc, r)?;
                        out[r] = acc.finish(kind);
                    }
                } else {
                    let mut acc = Acc::new();
                    let mut k = 0;
                    while k < m {
                        let e = peer_end[k];
                        for &r in &part[k..e] {
                            feed(&mut acc, r)?;
                        }
                        let v = acc.finish(kind);
                        for &r in &part[k..e] {
                            out[r] = v.clone();
                        }
                        k = e;
                    }
                }
            }
            ("row_number", _) => {
                for (k, &r) in part.iter().enumerate() {
                    out[r] = Value::Int(k as i64 + 1);
                }
            }
            ("rank", _) => {
                for (k, &r) in part.iter().enumerate() {
                    out[r] = Value::Int(peer_start[k] as i64 + 1);
                }
            }
            ("dense_rank", _) => {
                let mut d = 0;
                for (k, &r) in part.iter().enumerate() {
                    if k == peer_start[k] {
                        d += 1;
                    }
                    out[r] = Value::Int(d);
                }
            }
            ("percent_rank", _) => {
                for (k, &r) in part.iter().enumerate() {
                    out[r] = Value::Float(if m > 1 { peer_start[k] as f64 / (m - 1) as f64 } else { 0.0 });
                }
            }
            ("cume_dist", _) => {
                for (k, &r) in part.iter().enumerate() {
                    out[r] = Value::Float(peer_end[k] as f64 / m as f64);
                }
            }
            ("ntile", _) => {
                let b = match arg(part[0], 0) {
                    Value::Int(b) if b > 0 => b as usize,
                    _ => return Err(DbError::new("22014", "argumen ntile harus bilangan bulat > 0")),
                };
                let (q, rem) = (m / b, m % b);
                let mut k = 0;
                for bucket in 0..b {
                    let size = q + usize::from(bucket < rem);
                    for _ in 0..size {
                        out[part[k]] = Value::Int(bucket as i64 + 1);
                        k += 1;
                    }
                }
            }
            ("lag" | "lead", _) => {
                if w.args.is_empty() {
                    return Err(DbError::new("42601", format!("{}() butuh argumen", w.name)));
                }
                for (k, &r) in part.iter().enumerate() {
                    let off = match arg(r, 1) {
                        Value::Null if w.args.len() < 2 => 1,
                        Value::Int(o) => o,
                        _ => return Err(DbError::new("22023", "offset lag/lead harus bilangan bulat")),
                    };
                    let target = if w.name == "lag" { k as i64 - off } else { k as i64 + off };
                    out[r] = if target >= 0 && (target as usize) < m {
                        arg(part[target as usize], 0)
                    } else {
                        arg(r, 2)
                    };
                }
            }
            ("first_value", _) => {
                let v = arg(part[0], 0);
                for &r in part {
                    out[r] = v.clone();
                }
            }
            ("last_value", _) => {
                for (k, &r) in part.iter().enumerate() {
                    let last = if w.frame == 2 || w.order.is_empty() {
                        m - 1
                    } else if w.frame == 1 {
                        k
                    } else {
                        peer_end[k] - 1
                    };
                    out[r] = arg(part[last], 0);
                }
            }
            (other, _) => {
                return Err(DbError::new("42883", format!("window function {}() belum didukung", other)))
            }
        }
        start = end;
    }
    Ok(out)
}

impl Database {
    /// SELECT yang memakai window function.
    pub(super) fn run_window(&self, s: &Select, tx: TxId, table: Option<&Table>, describe: bool) -> Result<QueryResult, DbError> {
        let cols = table.map(|t| &t.columns[..]).unwrap_or(NO_COLUMNS);
        // 1) daftar output (wildcard dijabarkan)
        let mut outputs: Vec<(String, Expr)> = Vec::new();
        for it in &s.items {
            match it {
                SelectItem::Expr(e, alias) => {
                    let name = alias.clone().unwrap_or_else(|| match e {
                        Expr::Function(n, a) if n == WIN => match a.first() {
                            Some(Expr::Literal(Value::Text(f))) if f == "count_star" => "count".into(),
                            Some(Expr::Literal(Value::Text(f))) => f.clone(),
                            _ => "?column?".into(),
                        },
                        e => default_name(e),
                    });
                    outputs.push((name, e.clone()));
                }
                w => {
                    for (name, e) in expand_items(std::slice::from_ref(w), cols)? {
                        let Expr::ColumnIdx(i) = e else { continue };
                        outputs.push((name, Expr::Column(cols[i].name.clone())));
                    }
                }
            }
        }
        // 2) pecah ekspresi
        let mut lf = Lifter { inner: Vec::new(), wins: Vec::new() };
        let out_exprs: Vec<Expr> = outputs.iter().map(|(_, e)| lf.lift(e)).collect::<Result<_, _>>()?;
        enum SortKey {
            Out(usize),
            Expr(Expr),
        }
        let mut sort_keys = Vec::new();
        for o in &s.order_by {
            let key = match &o.expr {
                Expr::Literal(Value::Int(k)) if *k >= 1 && (*k as usize) <= outputs.len() => SortKey::Out(*k as usize - 1),
                Expr::Column(c) if outputs.iter().any(|(n, _)| n == c) => {
                    SortKey::Out(outputs.iter().position(|(n, _)| n == c).unwrap())
                }
                e => SortKey::Expr(lf.lift(e)?),
            };
            sort_keys.push((key, o.desc));
        }
        // 3) query dalam: WHERE / GROUP BY / HAVING seperti biasa, tanpa ORDER/LIMIT
        let mut inner = s.clone();
        inner.items = std::mem::take(&mut lf.inner);
        if inner.items.is_empty() {
            inner.items.push(SelectItem::Expr(Expr::Literal(Value::Int(1)), Some("__i0".into())));
        }
        inner.order_by.clear();
        inner.distinct = false;
        inner.offset = None;
        inner.limit = if describe { Some(Expr::Literal(Value::Int(0))) } else { None };
        let r = self.run_select_on(&inner, tx, table)?;
        let in_cols = r.columns.unwrap_or_default();
        let in_types: Vec<DataType> = in_cols.iter().map(|c| c.1).collect();
        // 4) hitung setiap window
        let mut rows = r.rows;
        let mut combined: Vec<Column> = in_cols
            .iter()
            .map(|(n, t)| Column {
                name: n.clone(),
                dtype: *t,
                not_null: false,
                primary_key: false,
                auto_increment: false,
                default: None,
                references: None,
                fk_actions: Default::default(),
            })
            .collect();
        let wins = std::mem::take(&mut lf.wins);
        let mut wvals = Vec::with_capacity(wins.len());
        for (j, w) in wins.iter().enumerate() {
            wvals.push(compute_window(w, &rows)?);
            let mut c = combined[0].clone();
            c.name = format!("__w{}", j);
            c.dtype = window_type(w, &in_types);
            combined.push(c);
        }
        for (ri, row) in rows.iter_mut().enumerate() {
            for wv in &wvals {
                row.push(wv[ri].clone());
            }
        }
        // 5) ekspresi output & kunci urut
        let bound: Vec<Expr> = out_exprs.iter().map(|e| bind(e, &combined)).collect::<Result<_, _>>()?;
        let types: Vec<DataType> = bound.iter().map(|e| expr_type(e, &combined)).collect();
        let sort_bound: Vec<(Option<Expr>, usize, bool)> = sort_keys
            .into_iter()
            .map(|(k, d)| match k {
                SortKey::Out(i) => Ok((None, i, d)),
                SortKey::Expr(e) => Ok((Some(bind(&e, &combined)?), 0, d)),
            })
            .collect::<Result<_, DbError>>()?;
        let mut final_rows: Vec<(Vec<Value>, Vec<Value>)> = Vec::with_capacity(rows.len());
        for row in &rows {
            let out: Vec<Value> = bound.iter().map(|e| eval(e, row)).collect::<Result<_, _>>()?;
            let keys: Vec<Value> = sort_bound
                .iter()
                .map(|(e, i, _)| match e {
                    Some(e) => eval(e, row),
                    None => Ok(out[*i].clone()),
                })
                .collect::<Result<_, _>>()?;
            final_rows.push((out, keys));
        }
        if !sort_bound.is_empty() {
            final_rows.sort_by(|a, b| {
                for (k, (_, _, desc)) in sort_bound.iter().enumerate() {
                    let c = cmp_nulls_last(&a.1[k], &b.1[k]);
                    let c = if *desc { c.reverse() } else { c };
                    if c != std::cmp::Ordering::Equal {
                        return c;
                    }
                }
                std::cmp::Ordering::Equal
            });
        }
        let mut out_rows: Vec<Vec<Value>> = final_rows.into_iter().map(|r| r.0).collect();
        if s.distinct {
            let mut seen = HashSet::new();
            out_rows.retain(|row| seen.insert(row.iter().map(join_key).collect::<Vec<_>>()));
        }
        let offset = const_usize(s.offset.as_ref(), "OFFSET")?.unwrap_or(0);
        out_rows.drain(..offset.min(out_rows.len()));
        if let Some(l) = const_usize(s.limit.as_ref(), "LIMIT")? {
            out_rows.truncate(l);
        }
        Ok(QueryResult {
            columns: Some(outputs.into_iter().map(|(n, _)| n).zip(types).collect()),
            tag: format!("SELECT {}", out_rows.len()),
            rows: out_rows,
        })
    }
}
