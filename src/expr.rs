//! Evaluasi ekspresi, fungsi SQL, dan agregasi.

use crate::ast::*;
use crate::engine::{Column, DbError};
use crate::value::*;
use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::HashMap;

pub(crate) fn data_err(msg: String) -> DbError {
    DbError::new("22P02", msg)
}

pub(crate) fn split_and<'a>(e: &'a Expr, out: &mut Vec<&'a Expr>) {
    if let Expr::Binary(l, BinOp::And, r) = e {
        split_and(l, out);
        split_and(r, out);
    } else {
        out.push(e);
    }
}

/// Kenali pola `kolom OP literal` (atau sebaliknya).
pub(crate) fn column_vs_literal(e: &Expr) -> Option<(usize, BinOp, &Value)> {
    if let Expr::Binary(l, op, r) = e {
        if !op.is_comparison() {
            return None;
        }
        match (&**l, &**r) {
            (Expr::ColumnIdx(c), Expr::Literal(v)) => return Some((*c, *op, v)),
            (Expr::Literal(v), Expr::ColumnIdx(c)) => return Some((*c, op.flip(), v)),
            _ => {}
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Evaluasi ekspresi
// ---------------------------------------------------------------------------

/// Ganti nama kolom dengan posisinya agar evaluasi per-baris cepat.
pub(crate) fn bind(e: &Expr, cols: &[Column]) -> Result<Expr, DbError> {
    let mut e = e.clone();
    let mut err = None;
    e.rewrite(&mut |x| match x {
        Expr::Column(name) => match cols.iter().position(|c| c.name == *name) {
            Some(i) => *x = Expr::ColumnIdx(i),
            None => {
                err = Some(DbError::new(
                    "42703",
                    format!("kolom \"{}\" tidak ada", name),
                ))
            }
        },
        Expr::Param(n) => {
            err = Some(DbError::new(
                "42P02",
                format!("parameter ${} belum diberi nilai", n),
            ))
        }
        _ => {}
    });
    match err {
        Some(e) => Err(e),
        None => Ok(e),
    }
}

pub(crate) fn to_number(v: Value) -> Result<Value, DbError> {
    match v {
        Value::Text(s) => {
            if let Ok(i) = s.trim().parse::<i64>() {
                Ok(Value::Int(i))
            } else if let Some(f) = parse_float(&s) {
                Ok(Value::Float(f))
            } else {
                Err(data_err(format!("'{}' bukan angka", s)))
            }
        }
        Value::Bool(_) => Err(DbError::new(
            "42883",
            "operator aritmatika tidak berlaku untuk boolean",
        )),
        v => Ok(v),
    }
}

pub(crate) fn arith(op: BinOp, a: Value, b: Value) -> Result<Value, DbError> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    let (a, b) = (to_number(a)?, to_number(b)?);
    let overflow = || DbError::new("22003", "angka di luar jangkauan (overflow)");
    let div0 = || DbError::new("22012", "pembagian dengan nol");
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Ok(Value::Int(match op {
            BinOp::Add => x.checked_add(y).ok_or_else(overflow)?,
            BinOp::Sub => x.checked_sub(y).ok_or_else(overflow)?,
            BinOp::Mul => x.checked_mul(y).ok_or_else(overflow)?,
            BinOp::Div => {
                if y == 0 {
                    return Err(div0());
                }
                x.checked_div(y).ok_or_else(overflow)?
            }
            BinOp::Mod => {
                if y == 0 {
                    return Err(div0());
                }
                x.checked_rem(y).ok_or_else(overflow)?
            }
            _ => unreachable!(),
        })),
        (a, b) => {
            let x = if let Value::Int(i) = a {
                i as f64
            } else if let Value::Float(f) = a {
                f
            } else {
                0.0
            };
            let y = if let Value::Int(i) = b {
                i as f64
            } else if let Value::Float(f) = b {
                f
            } else {
                0.0
            };
            Ok(Value::Float(match op {
                BinOp::Add => x + y,
                BinOp::Sub => x - y,
                BinOp::Mul => x * y,
                BinOp::Div => {
                    if y == 0.0 {
                        return Err(div0());
                    }
                    x / y
                }
                BinOp::Mod => {
                    if y == 0.0 {
                        return Err(div0());
                    }
                    x % y
                }
                _ => unreachable!(),
            }))
        }
    }
}

pub(crate) fn like_match(s: &str, p: &str) -> bool {
    if s.is_ascii() && p.is_ascii() {
        like_generic(s.as_bytes(), p.as_bytes(), b'%', b'_')
    } else {
        let s: Vec<char> = s.chars().collect();
        let p: Vec<char> = p.chars().collect();
        like_generic(&s, &p, '%', '_')
    }
}

pub(crate) fn like_generic<T: PartialEq + Copy>(s: &[T], p: &[T], any: T, one: T) -> bool {
    let (mut i, mut j) = (0usize, 0usize);
    let mut star: Option<usize> = None;
    let mut mark = 0usize;
    while i < s.len() {
        if j < p.len() && p[j] != any && (p[j] == one || p[j] == s[i]) {
            i += 1;
            j += 1;
        } else if j < p.len() && p[j] == any {
            star = Some(j);
            mark = i;
            j += 1;
        } else if let Some(sj) = star {
            j = sj + 1;
            mark += 1;
            i = mark;
        } else {
            return false;
        }
    }
    while j < p.len() && p[j] == any {
        j += 1;
    }
    j == p.len()
}

pub(crate) static NULL: Value = Value::Null;

pub fn eval(e: &Expr, row: &[Value]) -> Result<Value, DbError> {
    eval_cow(e, row).map(Cow::into_owned)
}

/// Evaluasi tanpa menyalin nilai kolom/literal (hemat alokasi di hot path).
pub fn eval_cow<'a>(e: &'a Expr, row: &'a [Value]) -> Result<Cow<'a, Value>, DbError> {
    match e {
        Expr::Literal(v) => return Ok(Cow::Borrowed(v)),
        Expr::ColumnIdx(i) => return Ok(Cow::Borrowed(row.get(*i).unwrap_or(&NULL))),
        _ => {}
    }
    Ok(Cow::Owned(match e {
        Expr::Literal(_) | Expr::ColumnIdx(_) => unreachable!(),
        Expr::Column(c) => return Err(DbError::new("42703", format!("kolom \"{}\" tidak ada", c))),
        Expr::Param(n) => {
            return Err(DbError::new(
                "42P02",
                format!("parameter ${} belum diberi nilai", n),
            ))
        }
        Expr::Binary(l, op, r) => match op {
            BinOp::And => {
                let a = eval_cow(l, row)?.truthy();
                if a == Some(false) {
                    return Ok(Cow::Owned(Value::Bool(false)));
                }
                match (a, eval_cow(r, row)?.truthy()) {
                    (_, Some(false)) => Value::Bool(false),
                    (Some(true), Some(true)) => Value::Bool(true),
                    _ => Value::Null,
                }
            }
            BinOp::Or => {
                let a = eval_cow(l, row)?.truthy();
                if a == Some(true) {
                    return Ok(Cow::Owned(Value::Bool(true)));
                }
                match (a, eval_cow(r, row)?.truthy()) {
                    (_, Some(true)) => Value::Bool(true),
                    (Some(false), Some(false)) => Value::Bool(false),
                    _ => Value::Null,
                }
            }
            BinOp::Concat => {
                let (a, b) = (eval(l, row)?, eval(r, row)?);
                match (a.to_text(), b.to_text()) {
                    (Some(x), Some(y)) => Value::Text(x + &y),
                    _ => Value::Null,
                }
            }
            op if op.is_comparison() => {
                let (a, b) = (eval_cow(l, row)?, eval_cow(r, row)?);
                match compare(&a, &b) {
                    None => Value::Null,
                    Some(o) => Value::Bool(match op {
                        BinOp::Eq => o == Ordering::Equal,
                        BinOp::Neq => o != Ordering::Equal,
                        BinOp::Lt => o == Ordering::Less,
                        BinOp::Le => o != Ordering::Greater,
                        BinOp::Gt => o == Ordering::Greater,
                        BinOp::Ge => o != Ordering::Less,
                        _ => unreachable!(),
                    }),
                }
            }
            op => arith(*op, eval(l, row)?, eval(r, row)?)?,
        },
        Expr::Neg(x) => match to_number(eval(x, row)?)? {
            Value::Int(i) => Value::Int(
                i.checked_neg()
                    .ok_or_else(|| DbError::new("22003", "overflow"))?,
            ),
            Value::Float(f) => Value::Float(-f),
            v => v,
        },
        Expr::Not(x) => match eval(x, row)?.truthy() {
            Some(b) => Value::Bool(!b),
            None => Value::Null,
        },
        Expr::IsNull(x, neg) => Value::Bool(eval(x, row)?.is_null() != *neg),
        Expr::InList(x, list, neg) => {
            let v = eval_cow(x, row)?;
            if v.is_null() {
                return Ok(Cow::Owned(Value::Null));
            }
            let mut saw_null = false;
            for item in list {
                let w = eval_cow(item, row)?;
                if w.is_null() {
                    saw_null = true;
                } else if compare(&v, &w) == Some(Ordering::Equal) {
                    return Ok(Cow::Owned(Value::Bool(!neg)));
                }
            }
            if saw_null {
                Value::Null
            } else {
                Value::Bool(*neg)
            }
        }
        Expr::Like(l, r, neg) => {
            let (a, b) = (eval_cow(l, row)?, eval_cow(r, row)?);
            match (&*a, &*b) {
                (Value::Text(s), Value::Text(p)) => Value::Bool(like_match(s, p) != *neg),
                _ => match (a.to_text(), b.to_text()) {
                    (Some(s), Some(p)) => Value::Bool(like_match(&s, &p) != *neg),
                    _ => Value::Null,
                },
            }
        }
        Expr::Function(name, args) => call_function(name, args, row)?,
        Expr::CountStar => {
            return Err(DbError::new(
                "42803",
                "fungsi agregat tidak boleh dipakai di sini",
            ))
        }
        Expr::Cast(x, t) => coerce(eval(x, row)?, *t).map_err(data_err)?,
    }))
}

pub(crate) fn call_function(name: &str, args: &[Expr], row: &[Value]) -> Result<Value, DbError> {
    if is_aggregate_name(name) {
        return Err(DbError::new(
            "42803",
            format!("fungsi agregat {}() tidak boleh dipakai di sini", name),
        ));
    }
    let mut vals = Vec::with_capacity(args.len());
    for a in args {
        vals.push(eval(a, row)?);
    }
    let arity = |n: usize| -> Result<(), DbError> {
        if vals.len() != n {
            Err(DbError::new(
                "42883",
                format!("{}() butuh {} argumen", name, n),
            ))
        } else {
            Ok(())
        }
    };
    Ok(match name {
        "lower" | "upper" => {
            arity(1)?;
            match vals[0].to_text() {
                Some(s) => Value::Text(if name == "lower" {
                    s.to_lowercase()
                } else {
                    s.to_uppercase()
                }),
                None => Value::Null,
            }
        }
        "length" | "char_length" => {
            arity(1)?;
            match vals[0].to_text() {
                Some(s) => Value::Int(s.chars().count() as i64),
                None => Value::Null,
            }
        }
        "abs" => {
            arity(1)?;
            match to_number(vals[0].clone())? {
                Value::Int(i) => Value::Int(i.abs()),
                Value::Float(f) => Value::Float(f.abs()),
                v => v,
            }
        }
        "round" => {
            let digits = match vals.get(1) {
                Some(Value::Int(d)) => *d as i32,
                _ => 0,
            };
            match to_number(vals.first().cloned().unwrap_or(Value::Null))? {
                Value::Float(f) => {
                    let m = 10f64.powi(digits);
                    Value::Float((f * m).round() / m)
                }
                v => v,
            }
        }
        "coalesce" => vals
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(Value::Null),
        "concat" => Value::Text(vals.iter().filter_map(|v| v.to_text()).collect()),
        "current_user" | "session_user" | "user" | "current_role" => Value::Text("postgres".into()),
        "current_database" | "current_catalog" => Value::Text("axerasql".into()),
        "current_schema" => Value::Text("public".into()),
        "pg_backend_pid" => Value::Int(std::process::id() as i64),
        "version" => Value::Text(format!(
            "PostgreSQL 16.0 (AxeraSQL {})",
            env!("CARGO_PKG_VERSION")
        )),
        _ => {
            return Err(DbError::new(
                "42883",
                format!("fungsi {}() tidak dikenal", name),
            ))
        }
    })
}

/// Tebak tipe hasil ekspresi (dibutuhkan untuk RowDescription sebelum data ada).
pub(crate) fn expr_type(e: &Expr, cols: &[Column]) -> DataType {
    match e {
        Expr::Literal(v) => v.dtype().unwrap_or(DataType::Text),
        Expr::ColumnIdx(i) => cols.get(*i).map(|c| c.dtype).unwrap_or(DataType::Text),
        Expr::Column(_) | Expr::Param(_) => DataType::Text,
        Expr::Binary(l, op, r) => match op {
            BinOp::Concat => DataType::Text,
            BinOp::And | BinOp::Or => DataType::Bool,
            op if op.is_comparison() => DataType::Bool,
            _ => {
                if expr_type(l, cols) == DataType::Float || expr_type(r, cols) == DataType::Float {
                    DataType::Float
                } else {
                    DataType::Int
                }
            }
        },
        Expr::Neg(x) => expr_type(x, cols),
        Expr::Not(_) | Expr::IsNull(..) | Expr::InList(..) | Expr::Like(..) => DataType::Bool,
        Expr::CountStar => DataType::Int,
        Expr::Cast(_, t) => *t,
        Expr::Function(name, args) => match name.as_str() {
            "count" | "length" | "char_length" => DataType::Int,
            "avg" => DataType::Float,
            "sum" | "min" | "max" | "abs" | "round" | "coalesce" => args
                .first()
                .map(|a| expr_type(a, cols))
                .unwrap_or(DataType::Text),
            _ => DataType::Text,
        },
    }
}

pub(crate) fn default_name(e: &Expr) -> String {
    match e {
        Expr::Column(c) => c.clone(),
        Expr::Function(n, _) => n.clone(),
        Expr::CountStar => "count".into(),
        Expr::Cast(inner, _) => match &**inner {
            Expr::Column(c) => c.clone(),
            _ => "?column?".into(),
        },
        _ => "?column?".into(),
    }
}

// ---------------------------------------------------------------------------
// Agregasi
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum AggKind {
    CountStar,
    Count,
    Sum,
    Avg,
    Min,
    Max,
}

#[allow(dead_code)]
pub(crate) enum OutSpec {
    Agg(AggKind, Option<Expr>),
    Plain(Expr),
}

#[derive(Clone)]
pub(crate) struct Acc {
    count: i64,
    sum: Value,
    best: Value,
}

impl Acc {
    pub(crate) fn new() -> Acc {
        Acc {
            count: 0,
            sum: Value::Null,
            best: Value::Null,
        }
    }

    pub(crate) fn update(&mut self, kind: AggKind, v: Option<&Value>) -> Result<(), DbError> {
        let v = match (kind, v) {
            (AggKind::CountStar, _) => {
                self.count += 1;
                return Ok(());
            }
            (_, Some(v)) if !v.is_null() => v,
            _ => return Ok(()),
        };
        match kind {
            AggKind::Count => self.count += 1,
            AggKind::Sum | AggKind::Avg => {
                self.count += 1;
                self.add_sum(v)?;
            }
            AggKind::Min | AggKind::Max => {
                let better = self.best.is_null()
                    || match compare(v, &self.best) {
                        Some(Ordering::Less) => kind == AggKind::Min,
                        Some(Ordering::Greater) => kind == AggKind::Max,
                        _ => false,
                    };
                if better {
                    self.best = v.clone();
                }
            }
            AggKind::CountStar => unreachable!(),
        }
        Ok(())
    }

    pub(crate) fn add_sum(&mut self, v: &Value) -> Result<(), DbError> {
        self.sum = match (&self.sum, v) {
            (Value::Int(a), Value::Int(b)) => match a.checked_add(*b) {
                Some(s) => Value::Int(s),
                None => Value::Float(*a as f64 + *b as f64),
            },
            (Value::Float(a), Value::Float(b)) => Value::Float(a + b),
            (Value::Null, Value::Int(_) | Value::Float(_)) => v.clone(),
            (Value::Null, v) => to_number(v.clone())?,
            (a, b) => arith(BinOp::Add, a.clone(), to_number(b.clone())?)?,
        };
        Ok(())
    }

    pub(crate) fn merge(&mut self, kind: AggKind, o: &Acc) {
        match kind {
            AggKind::CountStar | AggKind::Count => self.count += o.count,
            AggKind::Sum | AggKind::Avg => {
                self.count += o.count;
                if !o.sum.is_null() {
                    let _ = self.add_sum(&o.sum);
                }
            }
            AggKind::Min | AggKind::Max => {
                if !o.best.is_null() {
                    let _ = self.update(kind, Some(&o.best));
                }
            }
        }
    }

    pub(crate) fn finish(&self, kind: AggKind) -> Value {
        match kind {
            AggKind::CountStar | AggKind::Count => Value::Int(self.count),
            AggKind::Sum => self.sum.clone(),
            AggKind::Avg => match &self.sum {
                Value::Int(s) => Value::Float(*s as f64 / self.count as f64),
                Value::Float(s) => Value::Float(s / self.count as f64),
                _ => Value::Null,
            },
            AggKind::Min | AggKind::Max => self.best.clone(),
        }
    }
}

pub(crate) fn agg_spec(e: &Expr) -> Result<OutSpec, DbError> {
    let kind = match e {
        Expr::CountStar => return Ok(OutSpec::Agg(AggKind::CountStar, None)),
        Expr::Function(n, args) if is_aggregate_name(n) => {
            if args.len() != 1 {
                return Err(DbError::new("42883", format!("{}() butuh 1 argumen", n)));
            }
            let k = match n.as_str() {
                "count" => AggKind::Count,
                "sum" => AggKind::Sum,
                "avg" => AggKind::Avg,
                "min" => AggKind::Min,
                _ => AggKind::Max,
            };
            return Ok(OutSpec::Agg(k, Some(args[0].clone())));
        }
        _ => None::<AggKind>,
    };
    debug_assert!(kind.is_none());
    if contains_aggregate(e) {
        return Err(DbError::new(
            "0A000",
            "agregat di dalam ekspresi belum didukung, contoh: pakai count(*) saja",
        ));
    }
    Ok(OutSpec::Plain(e.clone()))
}

pub(crate) fn contains_aggregate(e: &Expr) -> bool {
    let mut found = false;
    e.visit(&mut |x| match x {
        Expr::CountStar => found = true,
        Expr::Function(n, _) if is_aggregate_name(n) => found = true,
        _ => {}
    });
    found
}

pub(crate) const PARALLEL_MIN_ROWS: usize = 100_000;

pub(crate) struct AggCtx<'a> {
    pub(crate) specs: &'a [OutSpec],
    pub(crate) group_exprs: &'a [Expr],
}

/// Hasil agregasi sebagian (per thread), nanti digabung.
pub(crate) struct Partial {
    index: HashMap<Key, usize>,
    multi_index: HashMap<Vec<Key>, usize>,
    pub(crate) groups: Vec<(Vec<Value>, Vec<Acc>)>,
}

impl Partial {
    pub(crate) fn new(ctx: &AggCtx) -> Partial {
        let mut p = Partial {
            index: HashMap::new(),
            multi_index: HashMap::new(),
            groups: Vec::new(),
        };
        if ctx.group_exprs.is_empty() {
            p.groups
                .push((Vec::new(), vec![Acc::new(); ctx.specs.len()]));
        }
        p
    }

    pub(crate) fn group_for(&mut self, ctx: &AggCtx, row: &[Value]) -> Result<usize, DbError> {
        let n = ctx.specs.len();
        match ctx.group_exprs.len() {
            0 => {
                if self.groups[0].0.is_empty() && !row.is_empty() {
                    self.groups[0].0 = row.to_vec();
                }
                Ok(0)
            }
            1 => {
                let k = eval_cow(&ctx.group_exprs[0], row)?.key();
                if let Some(i) = self.index.get(&k) {
                    return Ok(*i);
                }
                self.groups.push((row.to_vec(), vec![Acc::new(); n]));
                self.index.insert(k, self.groups.len() - 1);
                Ok(self.groups.len() - 1)
            }
            _ => {
                let mut k = Vec::with_capacity(ctx.group_exprs.len());
                for g in ctx.group_exprs {
                    k.push(eval_cow(g, row)?.key());
                }
                if let Some(i) = self.multi_index.get(&k) {
                    return Ok(*i);
                }
                self.groups.push((row.to_vec(), vec![Acc::new(); n]));
                self.multi_index.insert(k, self.groups.len() - 1);
                Ok(self.groups.len() - 1)
            }
        }
    }

    pub(crate) fn feed(&mut self, ctx: &AggCtx, row: &[Value]) -> Result<(), DbError> {
        let gi = self.group_for(ctx, row)?;
        let accs = &mut self.groups[gi].1;
        for (i, spec) in ctx.specs.iter().enumerate() {
            if let OutSpec::Agg(kind, arg) = spec {
                match arg {
                    Some(a) => accs[i].update(*kind, Some(&*eval_cow(a, row)?))?,
                    None => accs[i].update(*kind, None)?,
                }
            }
        }
        Ok(())
    }

    pub(crate) fn merge(&mut self, ctx: &AggCtx, other: Partial) {
        for (first, accs) in other.groups {
            let gi = if ctx.group_exprs.is_empty() {
                if self.groups[0].0.is_empty() {
                    self.groups[0].0 = first;
                }
                0
            } else {
                // hitung ulang kunci dari baris pertama grup
                let keys: Vec<Key> = ctx
                    .group_exprs
                    .iter()
                    .map(|g| eval(g, &first).map(|v| v.key()).unwrap_or(Key::Null))
                    .collect();
                let found = if keys.len() == 1 {
                    self.index.get(&keys[0]).copied()
                } else {
                    self.multi_index.get(&keys).copied()
                };
                match found {
                    Some(i) => i,
                    None => {
                        self.groups.push((first, vec![Acc::new(); ctx.specs.len()]));
                        let i = self.groups.len() - 1;
                        if keys.len() == 1 {
                            self.index.insert(keys.into_iter().next().unwrap(), i);
                        } else {
                            self.multi_index.insert(keys, i);
                        }
                        i
                    }
                }
            };
            for (i, spec) in ctx.specs.iter().enumerate() {
                if let OutSpec::Agg(kind, _) = spec {
                    self.groups[gi].1[i].merge(*kind, &accs[i]);
                }
            }
        }
    }
}
