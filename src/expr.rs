//! Evaluasi ekspresi, fungsi SQL, dan agregasi.

use crate::ast::*;
use crate::engine::{Column, DbError};
use crate::decimal::Dec;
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

/// Cari posisi kolom. Mendukung nama berkualifikasi ("t.kolom") untuk hasil JOIN
/// (kolom bernama "alias.kolom") maupun tabel tunggal (kualifikasi diabaikan).
pub(crate) fn resolve_column(cols: &[Column], name: &str) -> Result<usize, DbError> {
    if let Some(i) = cols.iter().position(|c| c.name == name) {
        return Ok(i);
    }
    let missing = || DbError::new("42703", format!("kolom \"{}\" tidak ada", name));
    match name.rsplit_once('.') {
        Some((q, plain)) => {
            // sumber "q" ada tetapi kolomnya tidak
            let prefix = format!("{}.", q);
            if cols.iter().any(|c| c.name.starts_with(&prefix)) {
                return Err(missing());
            }
            // tabel tunggal: kualifikasi nama tabel/alias diabaikan
            cols.iter()
                .position(|c| c.name == plain && !c.name.contains('.'))
                .ok_or_else(missing)
        }
        None => {
            let suffix = format!(".{}", name);
            let mut found = cols.iter().enumerate().filter(|(_, c)| c.name.ends_with(&suffix));
            match (found.next(), found.next()) {
                (Some((i, _)), None) => Ok(i),
                (Some(_), Some(_)) => Err(DbError::new(
                    "42702",
                    format!("nama kolom \"{}\" ambigu; tulis dengan nama tabel, mis. t.{}", name, name),
                )),
                _ => Err(missing()),
            }
        }
    }
}

/// Kunci untuk mencocokkan nilai antar tipe (1 = 1.0 = 1.00).
pub(crate) fn join_key(v: &Value) -> Key {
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

/// Nama tampilan kolom (tanpa kualifikasi tabel).
pub(crate) fn plain_name(n: &str) -> &str {
    n.rsplit_once('.').map(|(_, c)| c).unwrap_or(n)
}

/// Ganti nama kolom dengan posisinya agar evaluasi per-baris cepat.
pub(crate) fn bind(e: &Expr, cols: &[Column]) -> Result<Expr, DbError> {
    let mut e = e.clone();
    let mut err = None;
    e.rewrite(&mut |x| match x {
        Expr::Column(name) => match resolve_column(cols, name) {
            Ok(i) => *x = Expr::ColumnIdx(i),
            Err(e) => err = Some(e),
        },
        Expr::Subquery(_) | Expr::InSubquery(..) | Expr::Exists(..) => {
            err = Some(DbError::new(
                "0A000",
                "subquery tidak didukung di posisi ini (subquery berkorelasi belum didukung; pakai JOIN)",
            ))
        }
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
            let t = s.trim();
            if let Ok(i) = t.parse::<i64>() {
                Ok(Value::Int(i))
            } else if let Some(d) = (!t.contains(['e', 'E'])).then(|| Dec::parse(t)).flatten() {
                Ok(Value::Decimal(d))
            } else if let Some(f) = parse_float(t) {
                Ok(Value::Float(f))
            } else {
                Err(data_err(format!("'{}' bukan angka", s)))
            }
        }
        Value::Bool(_) => Err(DbError::new(
            "42883",
            "operator aritmatika tidak berlaku untuk boolean",
        )),
        Value::Date(_) | Value::Timestamp(_) | Value::Interval(_) => Err(DbError::new(
            "42883",
            "operator ini tidak berlaku untuk tanggal/waktu",
        )),
        v => Ok(v),
    }
}

fn overflow() -> DbError {
    DbError::new("22003", "angka di luar jangkauan (overflow)")
}

fn div0() -> DbError {
    DbError::new("22012", "pembagian dengan nol")
}

/// Aritmatika tanggal/waktu. None = bukan kombinasi tanggal/waktu.
fn date_arith(op: BinOp, a: &Value, b: &Value) -> Option<Result<Value, DbError>> {
    use crate::datetime::{add_interval_ts, Interval, MICROS_PER_DAY};
    let sign = match op {
        BinOp::Add => 1,
        BinOp::Sub => -1,
        _ => 0,
    };
    let text_iv = |v: &Value| match v {
        Value::Interval(iv) => Some(*iv),
        Value::Text(t) => crate::datetime::parse_interval(t),
        _ => None,
    };
    let r = match (a, b) {
        (Value::Date(d), Value::Int(n)) if sign != 0 => {
            Value::Date(d.checked_add((sign * n) as i32)?)
        }
        (Value::Int(n), Value::Date(d)) if sign == 1 => Value::Date(d.checked_add(*n as i32)?),
        (Value::Date(x), Value::Date(y)) if sign == -1 => Value::Int(*x as i64 - *y as i64),
        (Value::Timestamp(x), Value::Timestamp(y)) if sign == -1 => {
            let diff = x - y;
            Value::Interval(Interval {
                months: 0,
                days: diff / MICROS_PER_DAY,
                micros: diff % MICROS_PER_DAY,
            })
        }
        (Value::Timestamp(x), Value::Date(y)) if sign == -1 => {
            let diff = x - *y as i64 * MICROS_PER_DAY;
            Value::Interval(Interval { months: 0, days: diff / MICROS_PER_DAY, micros: diff % MICROS_PER_DAY })
        }
        (Value::Timestamp(t), iv) if sign != 0 && text_iv(iv).is_some() => {
            Value::Timestamp(add_interval_ts(*t, text_iv(iv)?, sign))
        }
        (Value::Date(d), iv) if sign != 0 && text_iv(iv).is_some() => Value::Timestamp(
            add_interval_ts(*d as i64 * MICROS_PER_DAY, text_iv(iv)?, sign),
        ),
        (Value::Interval(iv), Value::Timestamp(t)) if sign == 1 => {
            Value::Timestamp(add_interval_ts(*t, *iv, 1))
        }
        (Value::Interval(iv), Value::Date(d)) if sign == 1 => {
            Value::Timestamp(add_interval_ts(*d as i64 * MICROS_PER_DAY, *iv, 1))
        }
        (Value::Interval(x), Value::Interval(y)) if sign != 0 => Value::Interval(Interval {
            months: x.months + sign * y.months,
            days: x.days + sign * y.days,
            micros: x.micros + sign * y.micros,
        }),
        (Value::Interval(x), Value::Int(n)) | (Value::Int(n), Value::Interval(x))
            if op == BinOp::Mul =>
        {
            Value::Interval(Interval { months: x.months * n, days: x.days * n, micros: x.micros * n })
        }
        (Value::Date(_) | Value::Timestamp(_) | Value::Interval(_), _)
        | (_, Value::Date(_) | Value::Timestamp(_) | Value::Interval(_)) => {
            return Some(Err(DbError::new(
                "42883",
                format!("operator {} tidak berlaku untuk {} dan {}", op.sql(), type_label(a), type_label(b)),
            )))
        }
        _ => return None,
    };
    Some(Ok(r))
}

fn type_label(v: &Value) -> String {
    v.dtype().map(|t| t.sql_name().to_lowercase()).unwrap_or_else(|| "null".into())
}

fn dec_of(v: &Value) -> Option<Dec> {
    match v {
        Value::Int(i) => Some(Dec::from_i64(*i)),
        Value::Decimal(d) => Some(*d),
        _ => None,
    }
}

pub(crate) fn arith(op: BinOp, a: Value, b: Value) -> Result<Value, DbError> {
    if a.is_null() || b.is_null() {
        return Ok(Value::Null);
    }
    if let Some(r) = date_arith(op, &a, &b) {
        return r;
    }
    let (a, b) = (to_number(a)?, to_number(b)?);
    match (&a, &b) {
        (Value::Int(x), Value::Int(y)) => {
            let (x, y) = (*x, *y);
            Ok(Value::Int(match op {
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
            }))
        }
        (Value::Float(_), _) | (_, Value::Float(_)) => {
            let x = a.as_f64().unwrap_or(0.0);
            let y = b.as_f64().unwrap_or(0.0);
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
        _ => {
            let (x, y) = match (dec_of(&a), dec_of(&b)) {
                (Some(x), Some(y)) => (x, y),
                _ => return Err(DbError::new("42883", "operan aritmatika tidak valid")),
            };
            let r = match op {
                BinOp::Add => x.add(y),
                BinOp::Sub => x.sub(y),
                BinOp::Mul => x.mul(y),
                BinOp::Div => {
                    if y.is_zero() {
                        return Err(div0());
                    }
                    x.div(y)
                }
                BinOp::Mod => {
                    if y.is_zero() {
                        return Err(div0());
                    }
                    x.rem(y)
                }
                _ => unreachable!(),
            };
            Ok(Value::Decimal(r.ok_or_else(overflow)?))
        }
    }
}


/// Bulatkan (atau potong) DECIMAL ke n digit; n negatif membulatkan ke puluhan/ratusan.
fn dec_round(d: Dec, digits: i32, round: bool) -> Result<Dec, DbError> {
    let digits = digits.clamp(-30, crate::decimal::MAX_SCALE as i32);
    if digits >= d.s as i32 {
        return Ok(d);
    }
    let drop = (d.s as i32 - digits) as u32;
    let p = crate::decimal::pow10(drop).ok_or_else(overflow)?;
    let q = d.m / p;
    let r = d.m % p;
    let q = if round && r.abs() * 2 >= p { q + r.signum() } else { q };
    if digits >= 0 {
        Ok(Dec::new(q, digits as u8))
    } else {
        let back = crate::decimal::pow10((-digits) as u32).ok_or_else(overflow)?;
        Ok(Dec::new(q.checked_mul(back).ok_or_else(overflow)?, 0))
    }
}

/// Nilai tanggal/waktu (atau teks yang bisa diparse) ke mikrodetik sejak epoch.
fn to_micros(v: &Value) -> Result<Option<i64>, DbError> {
    Ok(match v {
        Value::Null => None,
        Value::Timestamp(t) => Some(*t),
        Value::Date(d) => Some(*d as i64 * crate::datetime::MICROS_PER_DAY),
        Value::Text(_) => match coerce(v.clone(), DataType::Timestamp) {
            Ok(Value::Timestamp(t)) => Some(t),
            _ => return Err(data_err(format!("'{}' bukan tanggal/waktu yang valid", v))),
        },
        Value::Interval(iv) => Some(interval_approx_micros(iv)),
        _ => return Err(DbError::new("42883", format!("'{}' bukan tanggal/waktu", v))),
    })
}

/// Format tanggal gaya PostgreSQL to_char (YYYY, MM, DD, HH24, MI, SS, MS, Mon, Month, Dy)
/// atau gaya MySQL DATE_FORMAT (%Y, %m, %d, %H, %i, %s).
fn format_datetime(us: i64, fmt: &str, mysql: bool) -> String {
    use crate::datetime::*;
    let days = us.div_euclid(MICROS_PER_DAY);
    let rem = us.rem_euclid(MICROS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let secs = rem / 1_000_000;
    let (hh, mi, ss) = (secs / 3600, (secs / 60) % 60, secs % 60);
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
    const DAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    let dow = (days + 4).rem_euclid(7) as usize;
    let mname = MONTHS[(m - 1) as usize];
    let mut out = String::new();
    if mysql {
        let mut it = fmt.chars().peekable();
        while let Some(c) = it.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match it.next() {
                Some('Y') => out.push_str(&format!("{:04}", y)),
                Some('y') => out.push_str(&format!("{:02}", y % 100)),
                Some('m') => out.push_str(&format!("{:02}", m)),
                Some('c') => out.push_str(&m.to_string()),
                Some('d') => out.push_str(&format!("{:02}", d)),
                Some('e') => out.push_str(&d.to_string()),
                Some('H') => out.push_str(&format!("{:02}", hh)),
                Some('i') => out.push_str(&format!("{:02}", mi)),
                Some('s') | Some('S') => out.push_str(&format!("{:02}", ss)),
                Some('M') => out.push_str(mname),
                Some('b') => out.push_str(&mname[..3]),
                Some('W') => out.push_str(DAYS[dow]),
                Some('a') => out.push_str(&DAYS[dow][..3]),
                Some(o) => out.push(o),
                None => out.push('%'),
            }
        }
        return out;
    }
    let pats: [(&str, String); 16] = [
        ("YYYY", format!("{:04}", y)),
        ("HH24", format!("{:02}", hh)),
        ("HH12", format!("{:02}", if hh % 12 == 0 { 12 } else { hh % 12 })),
        ("Month", format!("{:<9}", mname)),
        ("MONTH", format!("{:<9}", mname.to_uppercase())),
        ("Mon", mname[..3].to_string()),
        ("MON", mname[..3].to_uppercase()),
        ("Day", format!("{:<9}", DAYS[dow])),
        ("Dy", DAYS[dow][..3].to_string()),
        ("YY", format!("{:02}", y % 100)),
        ("MM", format!("{:02}", m)),
        ("DD", format!("{:02}", d)),
        ("HH", format!("{:02}", if hh % 12 == 0 { 12 } else { hh % 12 })),
        ("MI", format!("{:02}", mi)),
        ("SS", format!("{:02}", ss)),
        ("MS", format!("{:03}", (rem % 1_000_000) / 1000)),
    ];
    let mut i = 0;
    let b = fmt.as_bytes();
    'outer: while i < fmt.len() {
        for (p, v) in pats.iter() {
            if fmt[i..].starts_with(p) {
                out.push_str(v);
                i += p.len();
                continue 'outer;
            }
        }
        let ch = fmt[i..].chars().next().unwrap();
        let _ = b;
        out.push(ch);
        i += ch.len_utf8();
    }
    out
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
            Value::Decimal(d) => Value::Decimal(d.neg().ok_or_else(overflow)?),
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
        Expr::InSet(x, set, neg) => {
            let v = eval_cow(x, row)?;
            if v.is_null() {
                return Ok(Cow::Owned(if set.exists { Value::Bool(*neg) } else { Value::Null }));
            }
            if set.keys.contains(&join_key(&v)) {
                Value::Bool(!neg)
            } else if set.has_null && !set.exists {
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
        Expr::Case(op, whens, els) => {
            let base = match op {
                Some(o) => Some(eval(o, row)?),
                None => None,
            };
            for (w, t) in whens {
                let hit = match &base {
                    Some(b) => compare(b, &*eval_cow(w, row)?) == Some(Ordering::Equal),
                    None => eval_cow(w, row)?.truthy() == Some(true),
                };
                if hit {
                    return eval_cow(t, row);
                }
            }
            match els {
                Some(e) => return eval_cow(e, row),
                None => Value::Null,
            }
        }
        Expr::Subquery(_) | Expr::InSubquery(..) | Expr::Exists(..) => {
            return Err(DbError::new("0A000", "subquery belum dievaluasi"))
        }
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
                Value::Int(i) => Value::Int(i.checked_abs().ok_or_else(overflow)?),
                Value::Float(f) => Value::Float(f.abs()),
                Value::Decimal(d) => Value::Decimal(d.abs()),
                v => v,
            }
        }
        "round" | "trunc" | "truncate" => {
            let digits = match vals.get(1) {
                Some(v) if !v.is_null() => match to_number(v.clone())? {
                    Value::Int(d) => d.clamp(-30, 30) as i32,
                    _ => 0,
                },
                _ => 0,
            };
            let first = vals.first().cloned().unwrap_or(Value::Null);
            if matches!(first, Value::Timestamp(_) | Value::Date(_)) {
                return Ok(first);
            }
            match to_number(first)? {
                Value::Float(f) => {
                    let m = 10f64.powi(digits);
                    Value::Float(if name == "round" { (f * m).round() / m } else { (f * m).trunc() / m })
                }
                Value::Decimal(d) => Value::Decimal(dec_round(d, digits, name == "round")?),
                Value::Int(i) if digits < 0 => {
                    match dec_round(Dec::from_i64(i), digits, name == "round")?.to_i64() {
                        Some(v) => Value::Int(v),
                        None => return Err(overflow()),
                    }
                }
                v => v,
            }
        }
        "floor" | "ceil" | "ceiling" => {
            arity(1)?;
            match to_number(vals[0].clone())? {
                Value::Float(f) => Value::Float(if name == "floor" { f.floor() } else { f.ceil() }),
                Value::Decimal(d) => {
                    let p = crate::decimal::pow10(d.s as u32).ok_or_else(overflow)?;
                    let r = if name == "floor" { d.m.div_euclid(p) } else { -(-d.m).div_euclid(p) };
                    Value::Decimal(Dec::new(r, 0))
                }
                v => v,
            }
        }
        "sign" => {
            arity(1)?;
            match to_number(vals[0].clone())? {
                Value::Int(i) => Value::Int(i.signum()),
                Value::Float(f) => Value::Float(if f == 0.0 { 0.0 } else { f.signum() }),
                Value::Decimal(d) => Value::Decimal(Dec::new(d.m.signum(), 0)),
                v => v,
            }
        }
        "power" | "pow" => {
            arity(2)?;
            match (vals[0].as_f64().or_else(|| to_number(vals[0].clone()).ok()?.as_f64()), vals[1].as_f64().or_else(|| to_number(vals[1].clone()).ok()?.as_f64())) {
                (Some(x), Some(y)) => Value::Float(x.powf(y)),
                _ => Value::Null,
            }
        }
        "sqrt" | "ln" | "log" | "log10" | "exp" => {
            arity(1)?;
            match to_number(vals[0].clone())?.as_f64() {
                Some(x) => {
                    if (name == "sqrt" && x < 0.0) || (name != "sqrt" && name != "exp" && x <= 0.0) {
                        return Err(DbError::new("2201F", format!("argumen {}() tidak valid", name)));
                    }
                    Value::Float(match name {
                        "sqrt" => x.sqrt(),
                        "ln" => x.ln(),
                        "exp" => x.exp(),
                        _ => x.log10(),
                    })
                }
                None => Value::Null,
            }
        }
        "mod" => {
            arity(2)?;
            arith(BinOp::Mod, vals[0].clone(), vals[1].clone())?
        }
        "greatest" | "least" => {
            let mut best = Value::Null;
            for v in vals.iter().filter(|v| !v.is_null()) {
                let better = best.is_null()
                    || match compare(v, &best) {
                        Some(Ordering::Greater) => name == "greatest",
                        Some(Ordering::Less) => name == "least",
                        _ => false,
                    };
                if better {
                    best = v.clone();
                }
            }
            best
        }
        "nullif" => {
            arity(2)?;
            if compare(&vals[0], &vals[1]) == Some(Ordering::Equal) {
                Value::Null
            } else {
                vals[0].clone()
            }
        }
        "ifnull" | "nvl" => {
            arity(2)?;
            if vals[0].is_null() {
                vals[1].clone()
            } else {
                vals[0].clone()
            }
        }
        "if" => {
            arity(3)?;
            if vals[0].truthy() == Some(true) {
                vals[1].clone()
            } else {
                vals[2].clone()
            }
        }
        "trim" | "btrim" | "ltrim" | "rtrim" => {
            let Some(s) = vals.first().and_then(|v| v.to_text()) else { return Ok(Value::Null) };
            let chars: Vec<char> = match vals.get(1).and_then(|v| v.to_text()) {
                Some(c) => c.chars().collect(),
                None => vec![' '],
            };
            Value::Text(match name {
                "ltrim" => s.trim_start_matches(&chars[..]).to_string(),
                "rtrim" => s.trim_end_matches(&chars[..]).to_string(),
                _ => s.trim_matches(&chars[..]).to_string(),
            })
        }
        "substring" | "substr" => {
            let Some(s) = vals.first().and_then(|v| v.to_text()) else { return Ok(Value::Null) };
            let start = match vals.get(1).map(|v| coerce(v.clone(), DataType::Int)) {
                Some(Ok(Value::Int(i))) => i,
                _ => 1,
            };
            let len = match vals.get(2).map(|v| coerce(v.clone(), DataType::Int)) {
                Some(Ok(Value::Int(i))) => Some(i),
                _ => None,
            };
            if let Some(l) = len {
                if l < 0 {
                    return Err(DbError::new("22011", "panjang substring negatif"));
                }
            }
            let chars: Vec<char> = s.chars().collect();
            let (from, to) = match len {
                Some(l) => (start - 1, start - 1 + l),
                None => (start - 1, chars.len() as i64),
            };
            let from = from.clamp(0, chars.len() as i64) as usize;
            let to = to.clamp(0, chars.len() as i64) as usize;
            Value::Text(if from < to { chars[from..to].iter().collect() } else { String::new() })
        }
        "left" | "right" => {
            arity(2)?;
            let Some(s) = vals[0].to_text() else { return Ok(Value::Null) };
            let n = match coerce(vals[1].clone(), DataType::Int) {
                Ok(Value::Int(i)) => i,
                _ => return Ok(Value::Null),
            };
            let chars: Vec<char> = s.chars().collect();
            let len = chars.len() as i64;
            let take = if n >= 0 { n.min(len) } else { (len + n).max(0) } as usize;
            Value::Text(if name == "left" {
                chars[..take].iter().collect()
            } else {
                chars[chars.len() - take..].iter().collect()
            })
        }
        "replace" => {
            arity(3)?;
            match (vals[0].to_text(), vals[1].to_text(), vals[2].to_text()) {
                (Some(s), Some(f), Some(t)) if !f.is_empty() => Value::Text(s.replace(&f, &t)),
                (Some(s), Some(_), Some(_)) => Value::Text(s),
                _ => Value::Null,
            }
        }
        "position" | "strpos" | "instr" | "locate" => {
            arity(2)?;
            let (hay, needle) = if name == "locate" { (1, 0) } else { (0, 1) };
            match (vals[hay].to_text(), vals[needle].to_text()) {
                (Some(h), Some(n)) => Value::Int(match h.find(&n) {
                    Some(b) => h[..b].chars().count() as i64 + 1,
                    None => 0,
                }),
                _ => Value::Null,
            }
        }
        "repeat" => {
            arity(2)?;
            match (vals[0].to_text(), coerce(vals[1].clone(), DataType::Int)) {
                (Some(s), Ok(Value::Int(n))) => {
                    let n = n.max(0) as usize;
                    if s.len().saturating_mul(n) > 10 << 20 {
                        return Err(DbError::new("54000", "hasil repeat() terlalu besar"));
                    }
                    Value::Text(s.repeat(n))
                }
                _ => Value::Null,
            }
        }
        "reverse" => {
            arity(1)?;
            match vals[0].to_text() {
                Some(s) => Value::Text(s.chars().rev().collect()),
                None => Value::Null,
            }
        }
        "lpad" | "rpad" => {
            let Some(s) = vals.first().and_then(|v| v.to_text()) else { return Ok(Value::Null) };
            let n = match vals.get(1).map(|v| coerce(v.clone(), DataType::Int)) {
                Some(Ok(Value::Int(i))) => i.clamp(0, 10_000_000) as usize,
                _ => return Ok(Value::Null),
            };
            let fill: Vec<char> = vals.get(2).and_then(|v| v.to_text()).unwrap_or(" ".into()).chars().collect();
            let chars: Vec<char> = s.chars().collect();
            if chars.len() >= n || fill.is_empty() {
                Value::Text(chars[..n.min(chars.len())].iter().collect())
            } else {
                let pad: String = fill.iter().cycle().take(n - chars.len()).collect();
                Value::Text(if name == "lpad" { pad + &s } else { s + &pad })
            }
        }
        "concat_ws" => {
            let Some(sep) = vals.first().and_then(|v| v.to_text()) else { return Ok(Value::Null) };
            Value::Text(vals[1..].iter().filter_map(|v| v.to_text()).collect::<Vec<_>>().join(&sep))
        }
        "md5" => {
            arity(1)?;
            match vals[0].to_text() {
                Some(s) => Value::Text(crate::auth::md5_hex(s.as_bytes())),
                None => Value::Null,
            }
        }
        "now" | "current_timestamp" | "localtimestamp" | "transaction_timestamp"
        | "statement_timestamp" | "clock_timestamp" | "sysdate" | "getdate" => {
            Value::Timestamp(crate::datetime::now_micros())
        }
        "current_date" | "curdate" => {
            let now = crate::datetime::now_micros();
            Value::Date(now.div_euclid(crate::datetime::MICROS_PER_DAY) as i32)
        }
        "current_time" | "localtime" | "curtime" => {
            let now = crate::datetime::now_micros();
            let ts = crate::datetime::format_timestamp(now - now.rem_euclid(1_000_000));
            Value::Text(ts[11..].to_string())
        }
        "date_part" | "extract" => {
            arity(2)?;
            let Some(field) = vals[0].to_text() else { return Ok(Value::Null) };
            let Some(us) = to_micros(&vals[1])? else { return Ok(Value::Null) };
            match crate::datetime::extract(&field.to_ascii_lowercase(), us) {
                Some(f) if f.fract() == 0.0 && f.abs() < 9e15 => Value::Decimal(Dec::from_i64(f as i64)),
                Some(f) => Value::Decimal(Dec::from_f64(f).unwrap_or(Dec::new(0, 0))),
                None => return Err(DbError::new("22023", format!("field \"{}\" tidak dikenal", field))),
            }
        }
        "year" | "month" | "day" | "hour" | "minute" | "second" | "quarter" | "dayofmonth"
        | "dayofweek" | "dayofyear" | "week" => {
            arity(1)?;
            let Some(us) = to_micros(&vals[0])? else { return Ok(Value::Null) };
            let field = match name {
                "dayofmonth" => "day",
                "dayofyear" => "doy",
                "dayofweek" => "dow",
                f => f,
            };
            let f = crate::datetime::extract(field, us).unwrap_or(0.0);
            Value::Int(if name == "dayofweek" { f as i64 + 1 } else { f as i64 })
        }
        "date_trunc" => {
            arity(2)?;
            let Some(field) = vals[0].to_text() else { return Ok(Value::Null) };
            let Some(us) = to_micros(&vals[1])? else { return Ok(Value::Null) };
            match crate::datetime::trunc(&field.to_ascii_lowercase(), us) {
                Some(t) => Value::Timestamp(t),
                None => return Err(DbError::new("22023", format!("unit \"{}\" tidak dikenal", field))),
            }
        }
        "date" | "to_date" => {
            let Some(us) = to_micros(vals.first().unwrap_or(&Value::Null))? else { return Ok(Value::Null) };
            Value::Date(us.div_euclid(crate::datetime::MICROS_PER_DAY) as i32)
        }
        "to_timestamp" => {
            arity(1)?;
            match &vals[0] {
                Value::Null => Value::Null,
                v @ (Value::Int(_) | Value::Float(_) | Value::Decimal(_)) => {
                    Value::Timestamp((v.as_f64().unwrap_or(0.0) * 1e6).round() as i64)
                }
                v => match to_micros(v)? {
                    Some(us) => Value::Timestamp(us),
                    None => Value::Null,
                },
            }
        }
        "age" => {
            let a = to_micros(vals.first().unwrap_or(&Value::Null))?;
            let b = match vals.get(1) {
                Some(v) => to_micros(v)?,
                None => {
                    let now = crate::datetime::now_micros();
                    Some(now - now.rem_euclid(crate::datetime::MICROS_PER_DAY))
                }
            };
            match (a, b) {
                (Some(a), Some(b)) => arith(BinOp::Sub, Value::Timestamp(a), Value::Timestamp(b))?,
                _ => Value::Null,
            }
        }
        "datediff" => {
            arity(2)?;
            match (to_micros(&vals[0])?, to_micros(&vals[1])?) {
                (Some(a), Some(b)) => Value::Int(
                    a.div_euclid(crate::datetime::MICROS_PER_DAY) - b.div_euclid(crate::datetime::MICROS_PER_DAY),
                ),
                _ => Value::Null,
            }
        }
        "to_char" | "date_format" => {
            arity(2)?;
            let Some(fmt) = vals[1].to_text() else { return Ok(Value::Null) };
            match &vals[0] {
                Value::Null => Value::Null,
                v @ (Value::Int(_) | Value::Float(_) | Value::Decimal(_)) => Value::Text(v.to_text().unwrap_or_default()),
                v => match to_micros(v)? {
                    Some(us) => Value::Text(format_datetime(us, &fmt, name == "date_format")),
                    None => Value::Null,
                },
            }
        }
        "__distinct_from" => {
            arity(2)?;
            Value::Bool(match (vals[0].is_null(), vals[1].is_null()) {
                (true, true) => false,
                (true, false) | (false, true) => true,
                _ => compare(&vals[0], &vals[1]) != Some(Ordering::Equal),
            })
        }
        "coalesce" => vals
            .into_iter()
            .find(|v| !v.is_null())
            .unwrap_or(Value::Null),
        "concat" => Value::Text(vals.iter().filter_map(|v| v.to_text()).collect()),
        "current_user" | "session_user" | "user" | "current_role" => Value::Text(crate::catalog::session_user()),
        "current_database" | "current_catalog" => Value::Text("axerasql".into()),
        "current_schema" => Value::Text("public".into()),
        "pg_backend_pid" => Value::Int(std::process::id() as i64),
        "version" => Value::Text(format!(
            "AxeraSQL {} (kompatibel PostgreSQL 16.0 & MySQL 8.0)",
            env!("CARGO_PKG_VERSION")
        )),
        // Fungsi gaya MySQL; nilai per-sesi diganti oleh lapisan protokol MySQL.
        "database" | "schema" => Value::Text(crate::catalog::DB_NAME.into()),
        "__sysvar" => match vals.first() {
            Some(Value::Text(n)) => crate::mysqlwire::sysvar(n).unwrap_or(Value::Null),
            _ => Value::Null,
        },
        "__uservar" => Value::Null,
        "connection_id" | "last_insert_id" | "found_rows" | "row_count" => Value::Int(0),
        "axera_is_standby" | "pg_is_in_recovery" => Value::Bool(crate::repl::is_standby()),
        "axera_role" => Value::Text(crate::repl::role_name().into()),
        "axera_ha_status" => Value::Text(crate::repl::status_text()),
        "uuid" | "gen_random_uuid" => {
            let mut b = crate::auth::random_bytes(16);
            b[6] = (b[6] & 0x0f) | 0x40;
            b[8] = (b[8] & 0x3f) | 0x80;
            let h = crate::auth::hex(&b);
            Value::Text(format!("{}-{}-{}-{}-{}", &h[0..8], &h[8..12], &h[12..16], &h[16..20], &h[20..32]))
        }
        "unix_timestamp" if vals.is_empty() => Value::Int(crate::datetime::now_micros() / 1_000_000),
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
    use crate::decimal::FREE;
    match e {
        Expr::Literal(v) => v.dtype().unwrap_or(DataType::Text),
        Expr::ColumnIdx(i) => cols.get(*i).map(|c| c.dtype).unwrap_or(DataType::Text),
        Expr::Column(_) | Expr::Param(_) => DataType::Text,
        Expr::Binary(l, op, r) => match op {
            BinOp::Concat => DataType::Text,
            BinOp::And | BinOp::Or => DataType::Bool,
            op if op.is_comparison() => DataType::Bool,
            op => {
                let (a, b) = (expr_type(l, cols), expr_type(r, cols));
                use DataType::*;
                match (a, b) {
                    (Date, Date) => Int,
                    (Timestamp, Timestamp) | (Timestamp, Date) => Interval,
                    (Date, Int) | (Int, Date) => Date,
                    (Date | Timestamp, _) | (Interval, Date | Timestamp) => Timestamp,
                    (Interval, _) | (_, Interval) => Interval,
                    (Float, _) | (_, Float) => Float,
                    (Decimal(_), _) | (_, Decimal(_)) => Decimal(FREE),
                    (Int, Int) => Int,
                    // teks (mis. parameter) di aritmatika: tipe ditentukan saat eksekusi
                    _ if *op == BinOp::Div => Decimal(FREE),
                    _ => Decimal(FREE),
                }
            }
        },
        Expr::Neg(x) => expr_type(x, cols),
        Expr::Not(_) | Expr::IsNull(..) | Expr::InList(..) | Expr::InSet(..) | Expr::Like(..) => DataType::Bool,
        Expr::CountStar => DataType::Int,
        Expr::Cast(_, t) => *t,
        Expr::Case(_, whens, els) => {
            for (_, t) in whens {
                if !matches!(t, Expr::Literal(Value::Null)) {
                    return expr_type(t, cols);
                }
            }
            els.as_ref().map(|e| expr_type(e, cols)).unwrap_or(DataType::Text)
        }
        Expr::Subquery(_) => DataType::Text,
        Expr::InSubquery(..) | Expr::Exists(..) => DataType::Bool,
        Expr::Function(name, args) => {
            let first = || args.first().map(|a| expr_type(a, cols)).unwrap_or(DataType::Text);
            match name.as_str() {
                "count" | "count_distinct" | "length" | "char_length" | "position" | "strpos" | "instr" | "locate"
                | "year" | "month" | "day" | "hour" | "minute" | "second" | "quarter"
                | "dayofmonth" | "dayofweek" | "dayofyear" | "week" | "datediff"
                | "pg_backend_pid" | "connection_id" | "last_insert_id" | "found_rows" | "row_count"
                | "unix_timestamp" => DataType::Int,
                "axera_is_standby" | "pg_is_in_recovery" => DataType::Bool,
                "__sysvar" => match args.first() {
                    Some(Expr::Literal(Value::Text(n))) if matches!(crate::mysqlwire::sysvar(n), Some(Value::Int(_))) => DataType::Int,
                    _ => DataType::Text,
                },
                "string_agg" | "group_concat" => DataType::Text,
                "bool_and" | "bool_or" | "every" | "__distinct_from" => DataType::Bool,
                "avg" | "avg_distinct" => match first() {
                    DataType::Float => DataType::Float,
                    _ => DataType::Decimal(FREE),
                },
                "sum" | "sum_distinct" => match first() {
                    DataType::Decimal(_) => DataType::Decimal(FREE),
                    t => t,
                },
                "round" | "trunc" | "truncate" => match first() {
                    DataType::Decimal(_) => DataType::Decimal(FREE),
                    t => t,
                },
                "date_part" | "extract" => DataType::Decimal(FREE),
                "floor" | "ceil" | "ceiling" | "sign" => match first() {
                    DataType::Decimal(_) => DataType::Decimal(FREE),
                    t => t,
                },
                "power" | "pow" | "sqrt" | "ln" | "log" | "log10" | "exp" => DataType::Float,
                "now" | "current_timestamp" | "localtimestamp" | "transaction_timestamp"
                | "statement_timestamp" | "clock_timestamp" | "sysdate" | "getdate"
                | "date_trunc" | "to_timestamp" => DataType::Timestamp,
                "current_date" | "curdate" | "date" | "to_date" => DataType::Date,
                "age" => DataType::Interval,
                "min" | "max" | "min_distinct" | "max_distinct" | "abs" | "coalesce" | "greatest" | "least" | "nullif" | "ifnull"
                | "nvl" | "mod" => first(),
                "if" => args.get(1).map(|a| expr_type(a, cols)).unwrap_or(DataType::Text),
                _ => DataType::Text,
            }
        }
    }
}

pub(crate) fn default_name(e: &Expr) -> String {
    match e {
        Expr::Column(c) => plain_name(c).to_string(),
        Expr::Function(n, _) => match n.strip_suffix("_distinct") {
            Some(b) => b.to_string(),
            None if n.starts_with("__") => "?column?".into(),
            None => n.clone(),
        },
        Expr::CountStar => "count".into(),
        Expr::Case(..) => "case".into(),
        Expr::Exists(..) => "exists".into(),
        Expr::Cast(inner, t) => match &**inner {
            Expr::Column(c) => plain_name(c).to_string(),
            Expr::Literal(_) => t.pg_name().0.to_string(),
            other => default_name(other),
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
    CountDistinct,
    SumDistinct,
    AvgDistinct,
    StringAgg,
    BoolAnd,
    BoolOr,
}

#[allow(dead_code)]
pub(crate) enum OutSpec {
    Agg(AggKind, Option<Expr>),
    Plain(Expr),
}

#[derive(Clone)]
pub(crate) struct Acc {
    pub(crate) count: i64,
    pub(crate) sum: Value,
    pub(crate) best: Value,
    /// nilai unik (COUNT/SUM/AVG DISTINCT)
    set: Option<Box<HashMap<Key, Value>>>,
    /// potongan teks untuk string_agg / group_concat
    strs: Option<Box<(Vec<String>, String)>>,
}

impl Acc {
    pub(crate) fn new() -> Acc {
        Acc {
            count: 0,
            sum: Value::Null,
            best: Value::Null,
            set: None,
            strs: None,
        }
    }

    pub(crate) fn update_str(&mut self, v: &Value, sep: &Value) {
        if let Some(t) = v.to_text() {
            let st = self
                .strs
                .get_or_insert_with(|| Box::new((Vec::new(), sep.to_text().unwrap_or_default())));
            st.0.push(t);
        }
    }

    #[inline]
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
            AggKind::CountDistinct | AggKind::SumDistinct | AggKind::AvgDistinct => {
                self.set.get_or_insert_with(Default::default).insert(v.key(), v.clone());
            }
            AggKind::BoolAnd | AggKind::BoolOr => {
                let b = v.truthy().unwrap_or(false);
                self.best = Value::Bool(match &self.best {
                    Value::Bool(x) if kind == AggKind::BoolAnd => *x && b,
                    Value::Bool(x) => *x || b,
                    _ => b,
                });
            }
            AggKind::StringAgg => self.update_str(v, &Value::Text(",".into())),
            AggKind::CountStar => unreachable!(),
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn add_sum(&mut self, v: &Value) -> Result<(), DbError> {
        // jalur cepat tanpa membuang/alokasi ulang Value
        match (&mut self.sum, v) {
            (Value::Float(a), Value::Float(b)) => {
                *a += *b;
                return Ok(());
            }
            (Value::Int(a), Value::Int(b)) => {
                if let Some(s) = a.checked_add(*b) {
                    *a = s;
                    return Ok(());
                }
            }
            _ => {}
        }
        self.sum = match (&self.sum, v) {
            (Value::Int(a), Value::Int(b)) => match a.checked_add(*b) {
                Some(s) => Value::Int(s),
                // lewati batas BIGINT: lanjut dengan DECIMAL agar tetap tepat
                None => Value::Decimal(
                    Dec::from_i64(*a).add(Dec::from_i64(*b)).ok_or_else(overflow)?,
                ),
            },
            (Value::Float(a), Value::Float(b)) => Value::Float(a + b),
            (Value::Decimal(a), Value::Decimal(b)) => {
                Value::Decimal(a.add(*b).ok_or_else(overflow)?)
            }
            (Value::Null, Value::Int(_) | Value::Float(_) | Value::Decimal(_)) => v.clone(),
            (Value::Null, Value::Interval(_)) => v.clone(),
            (Value::Null, v) => to_number(v.clone())?,
            (a, b @ Value::Interval(_)) => arith(BinOp::Add, a.clone(), b.clone())?,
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
            AggKind::Min | AggKind::Max | AggKind::BoolAnd | AggKind::BoolOr => {
                if !o.best.is_null() {
                    let _ = self.update(kind, Some(&o.best));
                }
            }
            AggKind::CountDistinct | AggKind::SumDistinct | AggKind::AvgDistinct => {
                if let Some(os) = &o.set {
                    let set = self.set.get_or_insert_with(Default::default);
                    for (k, v) in os.iter() {
                        set.insert(k.clone(), v.clone());
                    }
                }
            }
            AggKind::StringAgg => {
                if let Some(os) = &o.strs {
                    match &mut self.strs {
                        Some(st) => st.0.extend(os.0.iter().cloned()),
                        None => self.strs = Some(os.clone()),
                    }
                }
            }
        }
    }

    pub(crate) fn finish(&self, kind: AggKind) -> Value {
        match kind {
            AggKind::CountStar | AggKind::Count => Value::Int(self.count),
            AggKind::Sum => self.sum.clone(),
            AggKind::Avg => {
                if self.count == 0 {
                    return Value::Null;
                }
                match &self.sum {
                    Value::Int(s) => Dec::from_i64(*s)
                        .div(Dec::from_i64(self.count))
                        .map(|d| Value::Decimal(d.rescale(d.s.min(16)).unwrap_or(d)))
                        .unwrap_or(Value::Null),
                    Value::Decimal(s) => s
                        .div(Dec::from_i64(self.count))
                        .map(Value::Decimal)
                        .unwrap_or(Value::Null),
                    Value::Float(s) => Value::Float(s / self.count as f64),
                    Value::Interval(iv) => Value::Interval(crate::datetime::Interval {
                        months: iv.months / self.count,
                        days: iv.days / self.count,
                        micros: iv.micros / self.count,
                    }),
                    _ => Value::Null,
                }
            }
            AggKind::Min | AggKind::Max | AggKind::BoolAnd | AggKind::BoolOr => self.best.clone(),
            AggKind::CountDistinct => Value::Int(self.set.as_ref().map_or(0, |s| s.len() as i64)),
            AggKind::SumDistinct | AggKind::AvgDistinct => {
                let mut tmp = Acc::new();
                if let Some(set) = &self.set {
                    for v in set.values() {
                        tmp.count += 1;
                        if tmp.add_sum(v).is_err() {
                            return Value::Null;
                        }
                    }
                }
                tmp.finish(if kind == AggKind::SumDistinct { AggKind::Sum } else { AggKind::Avg })
            }
            AggKind::StringAgg => match &self.strs {
                Some(st) => Value::Text(st.0.join(&st.1)),
                None => Value::Null,
            },
        }
    }
}

pub(crate) fn agg_spec(e: &Expr) -> Result<OutSpec, DbError> {
    let kind = match e {
        Expr::CountStar => return Ok(OutSpec::Agg(AggKind::CountStar, None)),
        Expr::Function(n, args) if is_aggregate_name(n) => {
            let k = match n.as_str() {
                "count" => AggKind::Count,
                "sum" => AggKind::Sum,
                "avg" => AggKind::Avg,
                "min" | "min_distinct" => AggKind::Min,
                "max" | "max_distinct" => AggKind::Max,
                "count_distinct" => AggKind::CountDistinct,
                "sum_distinct" => AggKind::SumDistinct,
                "avg_distinct" => AggKind::AvgDistinct,
                "bool_and" | "every" => AggKind::BoolAnd,
                "bool_or" => AggKind::BoolOr,
                _ => AggKind::StringAgg,
            };
            if k == AggKind::StringAgg {
                let sep = match (n.as_str(), args.len()) {
                    ("string_agg", 2) => args[1].clone(),
                    ("group_concat", 1) => Expr::Literal(Value::Text(",".into())),
                    _ => return Err(DbError::new("42883", format!("{}() butuh argumen (nilai, pemisah)", n))),
                };
                let a = args[0].clone();
                return Ok(OutSpec::Agg(k, Some(Expr::Function("__string_agg".into(), vec![a, sep]))));
            }
            if args.len() != 1 {
                return Err(DbError::new("42883", format!("{}() butuh 1 argumen", n)));
            }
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
    pub(crate) index: HashMap<Key, usize>,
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
                    Some(Expr::Function(n, a)) if *kind == AggKind::StringAgg && n == "__string_agg" => {
                        let v = eval_cow(&a[0], row)?;
                        let sep = eval_cow(&a[1], row)?;
                        accs[i].update_str(&v, &sep);
                    }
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
