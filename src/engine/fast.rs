//! Jalur cepat eksekusi:
//! - `Pred`: WHERE dikompilasi sekali menjadi perbandingan kolom-vs-konstanta
//!   yang dievaluasi langsung (tanpa alokasi, tanpa interpretasi pohon ekspresi).
//! - Kernel agregasi: COUNT/SUM/AVG/MIN/MAX atas kolom, dengan atau tanpa
//!   GROUP BY satu kolom, memakai akumulator native (f64 / i128) dan hash map
//!   berkunci pinjaman (&str / i64) sehingga tidak ada alokasi per baris.

use super::*;
use std::hash::{BuildHasherDefault, Hash, Hasher};

/// Hasher cepat (gaya FxHash) untuk tabel hash sementara di dalam satu query.
#[derive(Default)]
pub(crate) struct Fx(u64);

impl Fx {
    #[inline]
    fn add(&mut self, w: u64) {
        self.0 = (self.0.rotate_left(5) ^ w).wrapping_mul(0x517c_c1b7_2722_0a95);
    }
}

impl Hasher for Fx {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }
    #[inline]
    fn write(&mut self, bytes: &[u8]) {
        let mut it = bytes.chunks_exact(8);
        for c in &mut it {
            self.add(u64::from_le_bytes(c.try_into().unwrap()));
        }
        let r = it.remainder();
        if !r.is_empty() {
            let mut a = [0u8; 8];
            a[..r.len()].copy_from_slice(r);
            self.add(u64::from_le_bytes(a));
        }
    }
    #[inline]
    fn write_u8(&mut self, i: u8) {
        self.add(i as u64)
    }
    #[inline]
    fn write_u64(&mut self, i: u64) {
        self.add(i)
    }
    #[inline]
    fn write_i64(&mut self, i: i64) {
        self.add(i as u64)
    }
    #[inline]
    fn write_usize(&mut self, i: usize) {
        self.add(i as u64)
    }
}

pub(crate) type FxMap<K, V> = HashMap<K, V, BuildHasherDefault<Fx>>;

// ---------------------------------------------------------------------------
// Predikat WHERE terkompilasi
// ---------------------------------------------------------------------------

pub(crate) enum Pred {
    Cmp(usize, BinOp, Value),
    IsNull(usize, bool),
    /// kolom [NOT] IN (daftar konstanta panjang): pencarian hash
    InSet(usize, HashSet<Key>, bool, bool),
    And(Vec<Pred>),
    Or(Vec<Pred>),
    Gen(Expr),
}

/// Bandingkan dengan jalur cepat untuk pasangan tipe yang umum.
#[inline(always)]
pub(crate) fn cmp_fast(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Float(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Int(x), Value::Float(y)) => (*x as f64).partial_cmp(y),
        (Value::Text(x), Value::Text(y)) => Some(x.as_str().cmp(y.as_str())),
        (Value::Decimal(x), Value::Decimal(y)) if x.s == y.s => {
            let (a, b) = (x.m, y.m);
            Some(a.cmp(&b))
        }
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Timestamp(y)) => Some(x.cmp(y)),
        _ => compare(a, b),
    }
}

#[inline(always)]
fn op_holds(op: BinOp, o: Ordering) -> bool {
    match op {
        BinOp::Eq => o == Ordering::Equal,
        BinOp::Neq => o != Ordering::Equal,
        BinOp::Lt => o == Ordering::Less,
        BinOp::Le => o != Ordering::Greater,
        BinOp::Gt => o == Ordering::Greater,
        BinOp::Ge => o != Ordering::Less,
        _ => false,
    }
}

/// Sesuaikan konstanta dengan tipe kolom sekali saja (mis. '2024-01-01' -> DATE).
fn prepare_literal(v: &Value, col: Option<&Column>) -> Value {
    let Some(c) = col else { return v.clone() };
    match (v, c.dtype) {
        (Value::Text(_), t) if t != DataType::Text => coerce(v.clone(), t).unwrap_or_else(|_| v.clone()),
        (Value::Int(i), DataType::Decimal(s)) if s != crate::decimal::FREE => crate::decimal::Dec::from_i64(*i)
            .rescale(s)
            .map(Value::Decimal)
            .unwrap_or_else(|| v.clone()),
        (Value::Decimal(d), DataType::Decimal(s)) if s != crate::decimal::FREE && d.s <= s => {
            d.rescale(s).map(Value::Decimal).unwrap_or_else(|| v.clone())
        }
        (Value::Date(_), DataType::Timestamp) => coerce(v.clone(), DataType::Timestamp).unwrap_or_else(|_| v.clone()),
        _ => v.clone(),
    }
}

impl Pred {
    pub(crate) fn compile(e: &Expr, cols: &[Column]) -> Pred {
        match e {
            Expr::Binary(l, BinOp::And, r) => {
                let mut v = Vec::new();
                for x in [l, r] {
                    match Pred::compile(x, cols) {
                        Pred::And(inner) => v.extend(inner),
                        p => v.push(p),
                    }
                }
                Pred::And(v)
            }
            Expr::Binary(l, BinOp::Or, r) => {
                let mut v = Vec::new();
                for x in [l, r] {
                    match Pred::compile(x, cols) {
                        Pred::Or(inner) => v.extend(inner),
                        p => v.push(p),
                    }
                }
                Pred::Or(v)
            }
            Expr::Binary(l, op, r) if op.is_comparison() => match (&**l, &**r) {
                (Expr::ColumnIdx(c), Expr::Literal(v)) if !v.is_null() => {
                    Pred::Cmp(*c, *op, prepare_literal(v, cols.get(*c)))
                }
                (Expr::Literal(v), Expr::ColumnIdx(c)) if !v.is_null() => {
                    Pred::Cmp(*c, op.flip(), prepare_literal(v, cols.get(*c)))
                }
                _ => Pred::Gen(e.clone()),
            },
            Expr::InList(x, list, neg) if list.len() > 8 && list.iter().all(|l| matches!(l, Expr::Literal(_))) => {
                match &**x {
                    Expr::ColumnIdx(c) => {
                        let mut keys = HashSet::with_capacity(list.len());
                        let mut has_null = false;
                        for l in list {
                            if let Expr::Literal(v) = l {
                                if v.is_null() {
                                    has_null = true;
                                } else {
                                    keys.insert(join_key(&prepare_literal(v, cols.get(*c))));
                                }
                            }
                        }
                        Pred::InSet(*c, keys, has_null, *neg)
                    }
                    _ => Pred::Gen(e.clone()),
                }
            }
            Expr::IsNull(x, neg) => match &**x {
                Expr::ColumnIdx(c) => Pred::IsNull(*c, *neg),
                _ => Pred::Gen(e.clone()),
            },
            _ => Pred::Gen(e.clone()),
        }
    }

    /// true hanya bila predikat bernilai TRUE (NULL/FALSE = baris dibuang).
    #[inline]
    pub(crate) fn test(&self, row: &[Value]) -> Result<bool, DbError> {
        Ok(match self {
            Pred::Cmp(c, op, lit) => match row.get(*c) {
                Some(v) if !v.is_null() => cmp_fast(v, lit).map_or(false, |o| op_holds(*op, o)),
                _ => false,
            },
            Pred::IsNull(c, neg) => row.get(*c).map_or(true, |v| v.is_null()) != *neg,
            // NULL di kiri atau (tidak ketemu & ada NULL di daftar) = NULL -> baris dibuang
            Pred::InSet(c, keys, has_null, neg) => match row.get(*c) {
                Some(v) if !v.is_null() => {
                    if keys.contains(&join_key(v)) {
                        !*neg
                    } else {
                        !*has_null && *neg
                    }
                }
                _ => false,
            },
            Pred::And(ps) => {
                for p in ps {
                    if !p.test(row)? {
                        return Ok(false);
                    }
                }
                true
            }
            Pred::Or(ps) => {
                for p in ps {
                    if p.test(row)? {
                        return Ok(true);
                    }
                }
                false
            }
            Pred::Gen(e) => eval_cow(e, row)?.truthy() == Some(true),
        })
    }
}

// ---------------------------------------------------------------------------
// Kernel agregasi
// ---------------------------------------------------------------------------

pub(crate) enum FSpec {
    CountStar,
    Count(usize),
    Sum(usize),
    Avg(usize),
    Min(usize),
    Max(usize),
}

/// Bisa dipakai bila semua agregat sederhana atas kolom langsung.
pub(crate) fn fast_specs(specs: &[OutSpec], ncols: usize) -> Option<Vec<FSpec>> {
    specs
        .iter()
        .map(|s| match s {
            OutSpec::Agg(AggKind::CountStar, _) => Some(FSpec::CountStar),
            OutSpec::Agg(k, Some(Expr::ColumnIdx(c))) if *c < ncols => Some(match k {
                AggKind::Count => FSpec::Count(*c),
                AggKind::Sum => FSpec::Sum(*c),
                AggKind::Avg => FSpec::Avg(*c),
                AggKind::Min => FSpec::Min(*c),
                AggKind::Max => FSpec::Max(*c),
                _ => return None,
            }),
            _ => None,
        })
        .collect()
}

const SF: u8 = 1;
const SI: u8 = 2;
const SD: u8 = 4;

#[derive(Clone)]
struct FAcc<'a> {
    count: i64,
    f: f64,
    i: i128,
    d: i128,
    ds: u8,
    seen: u8,
    best: Option<&'a Value>,
}

impl FAcc<'_> {
    fn new() -> Self {
        FAcc { count: 0, f: 0.0, i: 0, d: 0, ds: 0, seen: 0, best: None }
    }
}

#[derive(Hash, PartialEq, Eq)]
enum GK<'a> {
    Null,
    I(i64),
    T(&'a str),
    B(bool),
    K(Key),
}

pub(crate) struct FState<'a> {
    map: FxMap<GK<'a>, usize>,
    /// baris pertama tiap grup
    firsts: Vec<&'a [Value]>,
    /// akumulator datar: grup g, agregat j  ->  accs[g * n + j]
    accs: Vec<FAcc<'a>>,
}

#[inline(always)]
fn gkey(v: &Value) -> GK<'_> {
    match v {
        Value::Null => GK::Null,
        Value::Int(i) => GK::I(*i),
        Value::Text(s) => GK::T(s.as_str()),
        Value::Bool(b) => GK::B(*b),
        v => GK::K(v.key()),
    }
}

#[inline(always)]
fn better(sp: &FSpec, v: &Value, best: Option<&Value>) -> bool {
    match best {
        None => true,
        Some(b) => match cmp_fast(v, b) {
            Some(Ordering::Less) => matches!(sp, FSpec::Min(_)),
            Some(Ordering::Greater) => matches!(sp, FSpec::Max(_)),
            _ => false,
        },
    }
}

fn fallback() -> DbError {
    DbError::new("XXFST", "jalur cepat tidak berlaku")
}

pub(crate) fn is_fallback(e: &DbError) -> bool {
    e.code == "XXFST"
}

/// Jalankan agregasi dengan kernel cepat. Err(fallback) = pakai jalur umum.
pub(crate) fn fast_aggregate<'a>(
    t: &'a Table,
    tx: TxId,
    filter: Option<&Expr>,
    specs: &[FSpec],
    gcol: Option<usize>,
    ctx: &AggCtx,
) -> Result<Partial, DbError> {
    let n = specs.len();
    let init = || {
        let mut st = FState { map: FxMap::default(), firsts: Vec::new(), accs: Vec::new() };
        if gcol.is_none() {
            st.firsts.push(&[][..]);
            st.accs.resize(n, FAcc::new());
        }
        st
    };
    let parts = t.par_scan(tx, filter, init, |st: &mut FState<'a>, _, row: &'a [Value]| {
        let gi = match gcol {
            None => {
                if st.firsts[0].is_empty() {
                    st.firsts[0] = row;
                }
                0
            }
            Some(c) => {
                let k = gkey(&row[c]);
                match st.map.get(&k) {
                    Some(i) => *i,
                    None => {
                        let g = st.firsts.len();
                        st.firsts.push(row);
                        st.accs.resize((g + 1) * n, FAcc::new());
                        st.map.insert(k, g);
                        g
                    }
                }
            }
        };
        let accs = &mut st.accs[gi * n..gi * n + n];
        for (a, sp) in accs.iter_mut().zip(specs) {
            match sp {
                FSpec::CountStar => a.count += 1,
                FSpec::Count(c) => {
                    if !row[*c].is_null() {
                        a.count += 1
                    }
                }
                FSpec::Sum(c) | FSpec::Avg(c) => match &row[*c] {
                    Value::Null => {}
                    Value::Float(x) => {
                        a.f += x;
                        a.seen |= SF;
                        a.count += 1;
                    }
                    Value::Int(x) => {
                        a.i += *x as i128;
                        a.seen |= SI;
                        a.count += 1;
                    }
                    Value::Decimal(d) => {
                        let (m, s) = (d.m, d.s);
                        if a.seen & SD == 0 {
                            a.ds = s;
                        } else if a.ds != s {
                            return Err(fallback());
                        }
                        a.d = a.d.checked_add(m).ok_or_else(fallback)?;
                        a.seen |= SD;
                        a.count += 1;
                    }
                    _ => return Err(fallback()),
                },
                FSpec::Min(c) | FSpec::Max(c) => {
                    let v = &row[*c];
                    if !v.is_null() && better(sp, v, a.best) {
                        a.best = Some(v);
                    }
                }
            }
        }
        Ok(())
    })?;

    // gabungkan hasil per thread dalam bentuk native (tanpa evaluasi ulang kunci)
    let mut it = parts.into_iter();
    let mut tot = it.next().unwrap_or_else(init);
    for st in it {
        for (g, first) in st.firsts.iter().enumerate() {
            let tg = match gcol {
                None => {
                    if tot.firsts[0].is_empty() {
                        tot.firsts[0] = first;
                    }
                    0
                }
                Some(c) => {
                    let k = gkey(&first[c]);
                    match tot.map.get(&k) {
                        Some(i) => *i,
                        None => {
                            let ng = tot.firsts.len();
                            tot.firsts.push(first);
                            tot.accs.resize((ng + 1) * n, FAcc::new());
                            tot.map.insert(k, ng);
                            ng
                        }
                    }
                }
            };
            for (j, sp) in specs.iter().enumerate() {
                let b = &st.accs[g * n + j];
                let a = &mut tot.accs[tg * n + j];
                a.count += b.count;
                a.f += b.f;
                a.i += b.i;
                if b.seen & SD != 0 {
                    if a.seen & SD == 0 {
                        a.ds = b.ds;
                    } else if a.ds != b.ds {
                        return Err(fallback());
                    }
                    a.d = a.d.checked_add(b.d).ok_or_else(fallback)?;
                }
                a.seen |= b.seen;
                if let Some(v) = b.best {
                    if better(sp, v, a.best) {
                        a.best = Some(v);
                    }
                }
            }
        }
    }

    // ubah ke Partial biasa agar finalisasi tetap satu jalur
    let mut p = Partial::new(ctx);
    p.groups.clear();
    for (g, first) in tot.firsts.iter().enumerate() {
        let mut v = Vec::with_capacity(n);
        for (a, sp) in tot.accs[g * n..g * n + n].iter().zip(specs) {
            let mut acc = Acc::new();
            acc.count = a.count;
            match sp {
                FSpec::Sum(_) | FSpec::Avg(_) => {
                    acc.sum = match a.seen {
                        0 => Value::Null,
                        SF => Value::Float(a.f),
                        SI => match i64::try_from(a.i) {
                            Ok(x) => Value::Int(x),
                            Err(_) => Value::Decimal(crate::decimal::Dec::new(a.i, 0)),
                        },
                        SD => Value::Decimal(crate::decimal::Dec::new(a.d, a.ds)),
                        _ => return Err(fallback()),
                    }
                }
                FSpec::Min(_) | FSpec::Max(_) => acc.best = a.best.cloned().unwrap_or(Value::Null),
                _ => {}
            }
            v.push(acc);
        }
        p.groups.push((first.to_vec(), v));
    }
    Ok(p)
}
