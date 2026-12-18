//! Tipe data dan nilai (Value) yang disimpan di database.

use crate::datetime::{self, Interval};
use crate::decimal::{self, Dec};
use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Float,
    Text,
    Bool,
    /// NUMERIC/DECIMAL presisi tepat; isinya skala (digit di belakang koma),
    /// `decimal::FREE` (255) = skala mengikuti nilai.
    Decimal(u8),
    Date,
    Timestamp,
    Interval,
}

impl DataType {
    /// OID tipe di protokol PostgreSQL.
    pub fn pg_oid(self) -> i32 {
        match self {
            DataType::Int => 20,    // int8
            DataType::Float => 701, // float8
            DataType::Text => 25,   // text
            DataType::Bool => 16,   // bool
            DataType::Decimal(_) => 1700,
            DataType::Date => 1082,
            DataType::Timestamp => 1114,
            DataType::Interval => 1186,
        }
    }

    pub fn pg_len(self) -> i16 {
        match self {
            DataType::Int | DataType::Float | DataType::Timestamp => 8,
            DataType::Bool => 1,
            DataType::Date => 4,
            DataType::Interval => 16,
            DataType::Text | DataType::Decimal(_) => -1,
        }
    }

    /// Typmod PostgreSQL (dipakai di RowDescription/katalog), -1 bila tidak ada.
    pub fn pg_typmod(self) -> i32 {
        match self {
            DataType::Decimal(s) if s != decimal::FREE => ((38 << 16) | s as i32) + 4,
            _ => -1,
        }
    }

    pub fn from_oid(oid: i32) -> Option<DataType> {
        match oid {
            20 | 21 | 23 | 26 => Some(DataType::Int),
            700 | 701 => Some(DataType::Float),
            1700 => Some(DataType::Decimal(decimal::FREE)),
            16 => Some(DataType::Bool),
            25 | 1043 | 1042 | 19 | 705 => Some(DataType::Text),
            1082 => Some(DataType::Date),
            1114 | 1184 => Some(DataType::Timestamp),
            1186 => Some(DataType::Interval),
            _ => None,
        }
    }

    pub fn sql_name(self) -> String {
        match self {
            DataType::Int => "BIGINT".into(),
            DataType::Float => "DOUBLE PRECISION".into(),
            DataType::Text => "TEXT".into(),
            DataType::Bool => "BOOLEAN".into(),
            DataType::Decimal(decimal::FREE) => "NUMERIC".into(),
            DataType::Decimal(s) => format!("NUMERIC(38,{})", s),
            DataType::Date => "DATE".into(),
            DataType::Timestamp => "TIMESTAMP".into(),
            DataType::Interval => "INTERVAL".into(),
        }
    }

    /// Nama tipe gaya PostgreSQL untuk katalog (format_type / information_schema).
    pub fn pg_name(self) -> (&'static str, String) {
        match self {
            DataType::Int => ("int8", "bigint".into()),
            DataType::Float => ("float8", "double precision".into()),
            DataType::Text => ("text", "text".into()),
            DataType::Bool => ("bool", "boolean".into()),
            DataType::Decimal(decimal::FREE) => ("numeric", "numeric".into()),
            DataType::Decimal(s) => ("numeric", format!("numeric(38,{})", s)),
            DataType::Date => ("date", "date".into()),
            DataType::Timestamp => ("timestamp", "timestamp without time zone".into()),
            DataType::Interval => ("interval", "interval".into()),
        }
    }

    pub fn is_numeric(self) -> bool {
        matches!(self, DataType::Int | DataType::Float | DataType::Decimal(_))
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
    Decimal(Dec),
    /// hari sejak 1970-01-01
    Date(i32),
    /// mikrodetik sejak 1970-01-01 00:00:00
    Timestamp(i64),
    Interval(Interval),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    pub fn dtype(&self) -> Option<DataType> {
        match self {
            Value::Null => None,
            Value::Int(_) => Some(DataType::Int),
            Value::Float(_) => Some(DataType::Float),
            Value::Text(_) => Some(DataType::Text),
            Value::Bool(_) => Some(DataType::Bool),
            Value::Decimal(_) => Some(DataType::Decimal(decimal::FREE)),
            Value::Date(_) => Some(DataType::Date),
            Value::Timestamp(_) => Some(DataType::Timestamp),
            Value::Interval(_) => Some(DataType::Interval),
        }
    }

    /// Representasi teks ala PostgreSQL (format "text" di protokol).
    pub fn to_text(&self) -> Option<String> {
        match self {
            Value::Null => None,
            Value::Int(i) => Some(i.to_string()),
            Value::Float(f) => Some(float_to_text(*f)),
            Value::Text(s) => Some(s.clone()),
            Value::Bool(b) => Some(if *b { "t".into() } else { "f".into() }),
            Value::Decimal(d) => Some(d.to_string()),
            Value::Date(d) => Some(datetime::format_date(*d)),
            Value::Timestamp(t) => Some(datetime::format_timestamp(*t)),
            Value::Interval(iv) => Some(interval_to_text(iv)),
        }
    }

    /// Nilai kebenaran (logika 3 nilai: None = NULL).
    pub fn truthy(&self) -> Option<bool> {
        match self {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            Value::Float(f) => Some(*f != 0.0),
            Value::Decimal(d) => Some(!d.is_zero()),
            Value::Text(s) => parse_bool(s),
            _ => Some(true),
        }
    }

    pub fn key(&self) -> Key {
        match self {
            Value::Null => Key::Null,
            Value::Int(i) => Key::Int(*i),
            Value::Float(f) => {
                let f = if *f == 0.0 { 0.0 } else { *f };
                Key::Float(f.to_bits())
            }
            Value::Text(s) => Key::Text(s.clone()),
            Value::Bool(b) => Key::Bool(*b),
            Value::Decimal(d) => {
                let n = d.normalize();
                Key::Dec(n.m, n.s)
            }
            Value::Date(d) => Key::Date(*d),
            Value::Timestamp(t) => Key::Ts(*t),
            Value::Interval(iv) => Key::Ts(interval_approx_micros(iv)),
        }
    }

    /// Nilai numerik sebagai f64 (untuk perbandingan campuran).
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Decimal(d) => Some(d.to_f64()),
            _ => None,
        }
    }
}

pub fn interval_approx_micros(iv: &Interval) -> i64 {
    iv.months * 30 * datetime::MICROS_PER_DAY + iv.days * datetime::MICROS_PER_DAY + iv.micros
}

pub fn interval_to_text(iv: &Interval) -> String {
    let mut parts = Vec::new();
    let (y, mo) = (iv.months / 12, iv.months % 12);
    let plural = |n: i64, s: &str, p: &str| format!("{} {}", n, if n.abs() == 1 { s } else { p });
    if y != 0 {
        parts.push(plural(y, "year", "years"));
    }
    if mo != 0 {
        parts.push(plural(mo, "mon", "mons"));
    }
    if iv.days != 0 {
        parts.push(plural(iv.days, "day", "days"));
    }
    if iv.micros != 0 || parts.is_empty() {
        let neg = iv.micros < 0;
        let us = iv.micros.unsigned_abs();
        let secs = us / 1_000_000;
        let mut t = format!(
            "{}{:02}:{:02}:{:02}",
            if neg { "-" } else { "" },
            secs / 3600,
            (secs / 60) % 60,
            secs % 60
        );
        let frac = us % 1_000_000;
        if frac != 0 {
            t.push_str(format!(".{:06}", frac).trim_end_matches('0'));
        }
        parts.push(t);
    }
    parts.join(" ")
}

impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_text() {
            Some(s) => write!(f, "{}", s),
            None => write!(f, "NULL"),
        }
    }
}

pub fn float_to_text(f: f64) -> String {
    if f.is_nan() {
        "NaN".into()
    } else if f.is_infinite() {
        if f > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else {
        format!("{}", f)
    }
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "t" | "true" | "yes" | "y" | "on" | "1" => Some(true),
        "f" | "false" | "no" | "n" | "off" | "0" => Some(false),
        _ => None,
    }
}

pub fn parse_float(s: &str) -> Option<f64> {
    let t = s.trim();
    match t.to_ascii_lowercase().as_str() {
        "infinity" | "inf" | "+infinity" => Some(f64::INFINITY),
        "-infinity" | "-inf" => Some(f64::NEG_INFINITY),
        "nan" => Some(f64::NAN),
        _ => t.parse::<f64>().ok(),
    }
}

/// Konversi nilai ke tipe kolom tujuan.
pub fn coerce(v: Value, t: DataType) -> Result<Value, String> {
    let bad = |v: &Value| format!("nilai '{}' tidak valid untuk tipe {}", v, t.sql_name());
    let overflow = || "angka di luar jangkauan NUMERIC".to_string();
    Ok(match (v, t) {
        (Value::Null, _) => Value::Null,
        // ke TEXT: semua tipe punya representasi teks
        (Value::Bool(b), DataType::Text) => {
            Value::Text(if b { "true".into() } else { "false".into() })
        }
        (Value::Text(s), DataType::Text) => Value::Text(s),
        (v, DataType::Text) => Value::Text(v.to_text().unwrap_or_default()),

        (Value::Int(i), DataType::Int) => Value::Int(i),
        (Value::Int(i), DataType::Float) => Value::Float(i as f64),
        (Value::Int(i), DataType::Bool) => Value::Bool(i != 0),
        (Value::Int(i), DataType::Decimal(s)) => {
            Value::Decimal(Dec::from_i64(i).rescale(s).ok_or_else(overflow)?)
        }
        (Value::Float(f), DataType::Float) => Value::Float(f),
        (Value::Float(f), DataType::Int) => {
            if !f.is_finite() || f.abs() > 9.2e18 {
                return Err("angka di luar jangkauan BIGINT".into());
            }
            Value::Int(f.round() as i64)
        }
        (Value::Float(f), DataType::Decimal(s)) => Value::Decimal(
            Dec::from_f64(f)
                .and_then(|d| d.rescale(s))
                .ok_or_else(overflow)?,
        ),
        (Value::Decimal(d), DataType::Decimal(s)) => {
            Value::Decimal(d.rescale(s).ok_or_else(overflow)?)
        }
        (Value::Decimal(d), DataType::Int) => {
            Value::Int(d.to_i64().ok_or("angka di luar jangkauan BIGINT")?)
        }
        (Value::Decimal(d), DataType::Float) => Value::Float(d.to_f64()),
        (Value::Text(s), DataType::Int) => match s.trim().parse::<i64>() {
            Ok(i) => Value::Int(i),
            Err(_) => match Dec::parse(&s) {
                // '12.0' -> 12 (seperti MySQL); selain itu error
                Some(d) if d.normalize().s == 0 => {
                    Value::Int(d.to_i64().ok_or("angka di luar jangkauan BIGINT")?)
                }
                _ => return Err(bad(&Value::Text(s))),
            },
        },
        (Value::Text(s), DataType::Float) => match parse_float(&s) {
            Some(f) => Value::Float(f),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Text(s), DataType::Decimal(sc)) => match Dec::parse(&s) {
            Some(d) => Value::Decimal(d.rescale(sc).ok_or_else(overflow)?),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Text(s), DataType::Bool) => match parse_bool(&s) {
            Some(b) => Value::Bool(b),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Text(s), DataType::Date) => match datetime::parse_date(&s) {
            Some(d) => Value::Date(d),
            None => match special_ts(&s) {
                Some(us) => Value::Date(us.div_euclid(datetime::MICROS_PER_DAY) as i32),
                None => return Err(bad(&Value::Text(s))),
            },
        },
        (Value::Text(s), DataType::Timestamp) => {
            match datetime::parse_timestamp(&s).or_else(|| special_ts(&s)) {
                Some(us) => Value::Timestamp(us),
                None => return Err(bad(&Value::Text(s))),
            }
        }
        (Value::Text(s), DataType::Interval) => match datetime::parse_interval(&s) {
            Some(iv) => Value::Interval(iv),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Bool(b), DataType::Bool) => Value::Bool(b),
        (Value::Bool(b), DataType::Int) => Value::Int(b as i64),
        (Value::Date(d), DataType::Date) => Value::Date(d),
        (Value::Date(d), DataType::Timestamp) => {
            Value::Timestamp(d as i64 * datetime::MICROS_PER_DAY)
        }
        (Value::Timestamp(t), DataType::Timestamp) => Value::Timestamp(t),
        (Value::Timestamp(t), DataType::Date) => {
            Value::Date(t.div_euclid(datetime::MICROS_PER_DAY) as i32)
        }
        (Value::Interval(iv), DataType::Interval) => Value::Interval(iv),
        (v, _) => return Err(bad(&v)),
    })
}

/// 'now', 'today', 'yesterday', 'tomorrow' seperti PostgreSQL.
fn special_ts(s: &str) -> Option<i64> {
    let now = datetime::now_micros();
    let today = now - now.rem_euclid(datetime::MICROS_PER_DAY);
    match s.trim().to_ascii_lowercase().as_str() {
        "now" => Some(now),
        "today" => Some(today),
        "yesterday" => Some(today - datetime::MICROS_PER_DAY),
        "tomorrow" => Some(today + datetime::MICROS_PER_DAY),
        "epoch" => Some(0),
        _ => None,
    }
}

/// Bandingkan dua nilai. None jika salah satu NULL atau tidak bisa dibandingkan.
/// Jalur cepat untuk tipe umum di-inline (dipanggil per baris saat scan).
#[inline(always)]
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Float(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Int(x), Value::Float(y)) => (*x as f64).partial_cmp(y),
        (Value::Text(x), Value::Text(y)) => Some(x.as_str().cmp(y.as_str())),
        _ => compare_slow(a, b),
    }
}

#[inline(never)]
fn compare_slow(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Decimal(x), Value::Decimal(y)) => Some(x.cmp_dec(y)),
        (Value::Decimal(x), Value::Int(y)) => Some(x.cmp_dec(&Dec::from_i64(*y))),
        (Value::Int(x), Value::Decimal(y)) => Some(Dec::from_i64(*x).cmp_dec(y)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Date(y)) => Some(x.cmp(y)),
        (Value::Timestamp(x), Value::Timestamp(y)) => Some(x.cmp(y)),
        (Value::Date(x), Value::Timestamp(y)) => {
            Some((*x as i64 * datetime::MICROS_PER_DAY).cmp(y))
        }
        (Value::Timestamp(x), Value::Date(y)) => {
            Some(x.cmp(&(*y as i64 * datetime::MICROS_PER_DAY)))
        }
        (Value::Interval(x), Value::Interval(y)) => {
            Some(interval_approx_micros(x).cmp(&interval_approx_micros(y)))
        }
        (Value::Text(s), other) => {
            let t = other.dtype()?;
            let c = coerce(Value::Text(s.clone()), t).ok()?;
            compare(&c, other)
        }
        (other, Value::Text(s)) => {
            let t = other.dtype()?;
            let c = coerce(Value::Text(s.clone()), t).ok()?;
            compare(other, &c)
        }
        (x, y) => x.as_f64()?.partial_cmp(&y.as_f64()?),
    }
}

/// Urutan total untuk ORDER BY (NULL di akhir).
pub fn order_cmp(a: &Value, b: &Value) -> Ordering {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => compare(a, b).unwrap_or(Ordering::Equal),
    }
}

/// Kunci yang bisa di-hash dan diurutkan, dipakai oleh index dan GROUP BY.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Null,
    Bool(bool),
    Int(i64),
    Float(u64),
    /// DECIMAL dalam bentuk kanonik (tanpa nol di belakang)
    Dec(i128, u8),
    Date(i32),
    Ts(i64),
    Text(String),
    /// Kunci gabungan untuk index multi-kolom (urutan leksikografis).
    Tuple(Vec<Key>),
}

impl Key {
    fn rank(&self) -> u8 {
        match self {
            Key::Null => 0,
            Key::Bool(_) => 1,
            Key::Int(_) => 2,
            Key::Float(_) => 3,
            Key::Dec(..) => 4,
            Key::Date(_) => 5,
            Key::Ts(_) => 6,
            Key::Text(_) => 7,
            Key::Tuple(_) => 8,
        }
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Key::Bool(a), Key::Bool(b)) => a.cmp(b),
            (Key::Int(a), Key::Int(b)) => a.cmp(b),
            (Key::Float(a), Key::Float(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            (Key::Dec(am, as_), Key::Dec(bm, bs)) => Dec::new(*am, *as_).cmp_dec(&Dec::new(*bm, *bs)),
            (Key::Date(a), Key::Date(b)) => a.cmp(b),
            (Key::Ts(a), Key::Ts(b)) => a.cmp(b),
            (Key::Text(a), Key::Text(b)) => a.cmp(b),
            (Key::Tuple(a), Key::Tuple(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
