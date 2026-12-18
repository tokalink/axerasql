//! Tipe data dan nilai (Value) yang disimpan di database.

use std::cmp::Ordering;
use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DataType {
    Int,
    Float,
    Text,
    Bool,
}

impl DataType {
    /// OID tipe di protokol PostgreSQL.
    pub fn pg_oid(self) -> i32 {
        match self {
            DataType::Int => 20,    // int8
            DataType::Float => 701, // float8
            DataType::Text => 25,   // text
            DataType::Bool => 16,   // bool
        }
    }

    pub fn pg_len(self) -> i16 {
        match self {
            DataType::Int | DataType::Float => 8,
            DataType::Bool => 1,
            DataType::Text => -1,
        }
    }

    pub fn from_oid(oid: i32) -> Option<DataType> {
        match oid {
            20 | 21 | 23 | 26 => Some(DataType::Int),
            700 | 701 | 1700 => Some(DataType::Float),
            16 => Some(DataType::Bool),
            25 | 1043 | 1042 | 19 | 705 => Some(DataType::Text),
            _ => None,
        }
    }

    pub fn sql_name(self) -> &'static str {
        match self {
            DataType::Int => "BIGINT",
            DataType::Float => "DOUBLE PRECISION",
            DataType::Text => "TEXT",
            DataType::Bool => "BOOLEAN",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Int(i64),
    Float(f64),
    Text(String),
    Bool(bool),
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
        }
    }

    /// Nilai kebenaran (logika 3 nilai: None = NULL).
    pub fn truthy(&self) -> Option<bool> {
        match self {
            Value::Null => None,
            Value::Bool(b) => Some(*b),
            Value::Int(i) => Some(*i != 0),
            Value::Float(f) => Some(*f != 0.0),
            Value::Text(s) => parse_bool(s),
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
        }
    }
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
    Ok(match (v, t) {
        (Value::Null, _) => Value::Null,
        (Value::Int(i), DataType::Int) => Value::Int(i),
        (Value::Int(i), DataType::Float) => Value::Float(i as f64),
        (Value::Int(i), DataType::Text) => Value::Text(i.to_string()),
        (Value::Int(i), DataType::Bool) => Value::Bool(i != 0),
        (Value::Float(f), DataType::Float) => Value::Float(f),
        (Value::Float(f), DataType::Int) => {
            if !f.is_finite() || f.abs() > 9.2e18 {
                return Err("angka di luar jangkauan BIGINT".into());
            }
            Value::Int(f.round() as i64)
        }
        (Value::Float(f), DataType::Text) => Value::Text(float_to_text(f)),
        (v @ Value::Float(_), DataType::Bool) => return Err(bad(&v)),
        (Value::Text(s), DataType::Text) => Value::Text(s),
        (Value::Text(s), DataType::Int) => match s.trim().parse::<i64>() {
            Ok(i) => Value::Int(i),
            Err(_) => return Err(bad(&Value::Text(s))),
        },
        (Value::Text(s), DataType::Float) => match parse_float(&s) {
            Some(f) => Value::Float(f),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Text(s), DataType::Bool) => match parse_bool(&s) {
            Some(b) => Value::Bool(b),
            None => return Err(bad(&Value::Text(s))),
        },
        (Value::Bool(b), DataType::Bool) => Value::Bool(b),
        (Value::Bool(b), DataType::Int) => Value::Int(b as i64),
        (Value::Bool(b), DataType::Text) => {
            Value::Text(if b { "true".into() } else { "false".into() })
        }
        (v @ Value::Bool(_), DataType::Float) => return Err(bad(&v)),
    })
}

/// Bandingkan dua nilai. None jika salah satu NULL atau tidak bisa dibandingkan.
pub fn compare(a: &Value, b: &Value) -> Option<Ordering> {
    match (a, b) {
        (Value::Null, _) | (_, Value::Null) => None,
        (Value::Int(x), Value::Int(y)) => Some(x.cmp(y)),
        (Value::Float(x), Value::Float(y)) => x.partial_cmp(y),
        (Value::Int(x), Value::Float(y)) => (*x as f64).partial_cmp(y),
        (Value::Float(x), Value::Int(y)) => x.partial_cmp(&(*y as f64)),
        (Value::Text(x), Value::Text(y)) => Some(x.cmp(y)),
        (Value::Bool(x), Value::Bool(y)) => Some(x.cmp(y)),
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
        _ => None,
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
    Text(String),
}

impl Key {
    fn rank(&self) -> u8 {
        match self {
            Key::Null => 0,
            Key::Bool(_) => 1,
            Key::Int(_) => 2,
            Key::Float(_) => 3,
            Key::Text(_) => 4,
        }
    }
}

impl Ord for Key {
    fn cmp(&self, other: &Self) -> Ordering {
        match (self, other) {
            (Key::Bool(a), Key::Bool(b)) => a.cmp(b),
            (Key::Int(a), Key::Int(b)) => a.cmp(b),
            (Key::Float(a), Key::Float(b)) => f64::from_bits(*a).total_cmp(&f64::from_bits(*b)),
            (Key::Text(a), Key::Text(b)) => a.cmp(b),
            _ => self.rank().cmp(&other.rank()),
        }
    }
}

impl PartialOrd for Key {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
