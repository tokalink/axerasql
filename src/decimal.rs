//! DECIMAL / NUMERIC presisi tepat (fixed-point 128-bit) untuk data keuangan.
//!
//! Nilai disimpan sebagai bilangan bulat `m` dengan `s` digit di belakang koma:
//! 1234.50 = Dec { m: 123450, s: 2 }. Tidak ada galat pembulatan biner seperti
//! pada float (0.1 + 0.2 = 0.3 persis). Presisi sampai 38 digit.

use std::cmp::Ordering;
use std::fmt;

/// Skala "bebas" untuk kolom NUMERIC tanpa (p,s): skala mengikuti nilai.
pub const FREE: u8 = 255;
/// Skala maksimum yang disimpan.
pub const MAX_SCALE: u8 = 30;

#[derive(Clone, Copy, Debug)]
// align 8 (bukan 16) agar `Value` tetap 32 byte: penting untuk kecepatan scan.
#[repr(C, packed(8))]
pub struct Dec {
    pub m: i128,
    pub s: u8,
}

const POW10: [i128; 39] = {
    let mut t = [1i128; 39];
    let mut i = 1;
    while i < 39 {
        t[i] = t[i - 1] * 10;
        i += 1;
    }
    t
};

pub fn pow10(n: u32) -> Option<i128> {
    POW10.get(n as usize).copied()
}

/// Bagi dengan pembulatan "half away from zero".
fn div_round(a: i128, b: i128) -> Option<i128> {
    if b == 0 {
        return None;
    }
    let q = a.checked_div(b)?;
    let r = a.checked_rem(b)?;
    if r.checked_mul(2)?.abs() >= b.abs() {
        Some(if (a < 0) != (b < 0) { q - 1 } else { q + 1 })
    } else {
        Some(q)
    }
}

impl Dec {
    pub fn new(m: i128, s: u8) -> Dec {
        Dec { m, s }
    }

    pub fn from_i64(i: i64) -> Dec {
        Dec { m: i as i128, s: 0 }
    }

    pub fn is_zero(&self) -> bool {
        self.m == 0
    }

    /// Parse teks seperti "-1234.5600", "1e3", "+.5".
    pub fn parse(text: &str) -> Option<Dec> {
        let t = text.trim();
        let (neg, body) = match t.as_bytes().first()? {
            b'-' => (true, &t[1..]),
            b'+' => (false, &t[1..]),
            _ => (false, t),
        };
        let (mant, exp) = match body.find(['e', 'E']) {
            Some(p) => (&body[..p], body[p + 1..].parse::<i32>().ok()?),
            None => (body, 0),
        };
        let (int_part, frac_part) = match mant.find('.') {
            Some(p) => (&mant[..p], &mant[p + 1..]),
            None => (mant, ""),
        };
        if int_part.is_empty() && frac_part.is_empty() {
            return None;
        }
        if !int_part.bytes().all(|c| c.is_ascii_digit()) || !frac_part.bytes().all(|c| c.is_ascii_digit()) {
            return None;
        }
        let mut m: i128 = 0;
        for c in int_part.bytes().chain(frac_part.bytes()) {
            m = m.checked_mul(10)?.checked_add((c - b'0') as i128)?;
        }
        let mut scale = frac_part.len() as i32 - exp;
        if scale < 0 {
            m = m.checked_mul(pow10((-scale) as u32)?)?;
            scale = 0;
        }
        let mut d = Dec { m: if neg { -m } else { m }, s: scale.min(255) as u8 };
        if d.s > MAX_SCALE {
            d = d.rescale(MAX_SCALE)?;
        }
        Some(d)
    }

    pub fn from_f64(f: f64) -> Option<Dec> {
        if !f.is_finite() {
            return None;
        }
        Dec::parse(&format!("{}", f))
    }

    pub fn to_f64(self) -> f64 {
        self.m as f64 / 10f64.powi(self.s as i32)
    }

    /// Ubah jumlah digit di belakang koma (dibulatkan bila dikurangi).
    pub fn rescale(self, s: u8) -> Option<Dec> {
        if s == FREE || s == self.s {
            return Some(self);
        }
        if s > self.s {
            Some(Dec { m: self.m.checked_mul(pow10((s - self.s) as u32)?)?, s })
        } else {
            Some(Dec { m: div_round(self.m, pow10((self.s - s) as u32)?)?, s })
        }
    }

    /// Bentuk kanonik (tanpa nol di belakang), dipakai sebagai kunci index/GROUP BY.
    pub fn normalize(self) -> Dec {
        let mut d = self;
        while d.s > 0 && d.m % 10 == 0 {
            d.m /= 10;
            d.s -= 1;
        }
        if d.m == 0 {
            d.s = 0;
        }
        d
    }

    fn align(a: Dec, b: Dec) -> Option<(i128, i128, u8)> {
        let s = a.s.max(b.s);
        Some((a.rescale(s)?.m, b.rescale(s)?.m, s))
    }

    pub fn add(self, b: Dec) -> Option<Dec> {
        let (x, y, s) = Dec::align(self, b)?;
        Some(Dec { m: x.checked_add(y)?, s })
    }

    pub fn sub(self, b: Dec) -> Option<Dec> {
        let (x, y, s) = Dec::align(self, b)?;
        Some(Dec { m: x.checked_sub(y)?, s })
    }

    pub fn mul(self, b: Dec) -> Option<Dec> {
        let d = Dec { m: self.m.checked_mul(b.m)?, s: self.s.checked_add(b.s)? };
        if d.s > MAX_SCALE {
            d.rescale(MAX_SCALE)
        } else {
            Some(d)
        }
    }

    /// Pembagian; skala hasil = max(skala a, skala b, 6) + 4 (maks. 20), dibulatkan.
    pub fn div(self, b: Dec) -> Option<Dec> {
        if b.m == 0 {
            return None;
        }
        let rs = (self.s.max(b.s).max(6) + 4).min(20);
        // a/b = (a.m / 10^a.s) / (b.m / 10^b.s) ; hasil * 10^rs
        let shift = rs as i32 + b.s as i32 - self.s as i32;
        let num = if shift >= 0 {
            self.m.checked_mul(pow10(shift as u32)?)?
        } else {
            div_round(self.m, pow10((-shift) as u32)?)?
        };
        Some(Dec { m: div_round(num, b.m)?, s: rs })
    }

    pub fn rem(self, b: Dec) -> Option<Dec> {
        let (x, y, s) = Dec::align(self, b)?;
        if y == 0 {
            return None;
        }
        Some(Dec { m: x.checked_rem(y)?, s })
    }

    pub fn neg(self) -> Option<Dec> {
        Some(Dec { m: self.m.checked_neg()?, s: self.s })
    }

    pub fn abs(self) -> Dec {
        Dec { m: self.m.abs(), s: self.s }
    }

    pub fn cmp_dec(&self, b: &Dec) -> Ordering {
        match Dec::align(*self, *b) {
            Some((x, y, _)) => x.cmp(&y),
            None => self.to_f64().total_cmp(&b.to_f64()),
        }
    }

    /// Ke i64 (dibulatkan); None bila di luar jangkauan.
    pub fn to_i64(self) -> Option<i64> {
        let r = self.rescale(0)?.m;
        i64::try_from(r).ok()
    }
}

impl PartialEq for Dec {
    fn eq(&self, other: &Self) -> bool {
        self.cmp_dec(other) == Ordering::Equal
    }
}

impl fmt::Display for Dec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let neg = self.m < 0;
        let digits = self.m.unsigned_abs().to_string();
        let s = self.s as usize;
        let (ip, fp) = if digits.len() > s {
            (digits[..digits.len() - s].to_string(), digits[digits.len() - s..].to_string())
        } else {
            ("0".to_string(), format!("{:0>width$}", digits, width = s))
        };
        if neg {
            write!(f, "-")?;
        }
        if s == 0 {
            write!(f, "{}", ip)
        } else {
            write!(f, "{}.{}", ip, fp)
        }
    }
}

/// Encoding biner NUMERIC protokol PostgreSQL (digit basis 10000).
pub fn to_pg_binary(d: Dec) -> Vec<u8> {
    let text = d.abs().to_string();
    let (ip, fp) = match text.find('.') {
        Some(p) => (&text[..p], &text[p + 1..]),
        None => (&text[..], ""),
    };
    let ip = ip.trim_start_matches('0');
    let pad_i = (4 - ip.len() % 4) % 4;
    let ip_p = format!("{}{}", "0".repeat(pad_i), ip);
    let pad_f = (4 - fp.len() % 4) % 4;
    let fp_p = format!("{}{}", fp, "0".repeat(pad_f));
    let mut groups: Vec<i16> = Vec::new();
    for ch in ip_p.as_bytes().chunks(4).chain(fp_p.as_bytes().chunks(4)) {
        groups.push(std::str::from_utf8(ch).unwrap().parse().unwrap_or(0));
    }
    let mut weight = (ip_p.len() / 4) as i16 - 1;
    while groups.first() == Some(&0) {
        groups.remove(0);
        weight -= 1;
    }
    while groups.last() == Some(&0) {
        groups.pop();
    }
    if groups.is_empty() {
        weight = 0;
    }
    let mut out = Vec::with_capacity(8 + groups.len() * 2);
    out.extend_from_slice(&(groups.len() as i16).to_be_bytes());
    out.extend_from_slice(&weight.to_be_bytes());
    out.extend_from_slice(&(if d.m < 0 { 0x4000u16 } else { 0 }).to_be_bytes());
    out.extend_from_slice(&(d.s as i16).to_be_bytes());
    for g in groups {
        out.extend_from_slice(&g.to_be_bytes());
    }
    out
}

pub fn from_pg_binary(b: &[u8]) -> Option<Dec> {
    if b.len() < 8 {
        return None;
    }
    let rd = |i: usize| i16::from_be_bytes([b[i], b[i + 1]]);
    let n = rd(0) as usize;
    let weight = rd(2) as i32;
    let sign = u16::from_be_bytes([b[4], b[5]]);
    let dscale = rd(6).clamp(0, MAX_SCALE as i16) as u8;
    if sign == 0xC000 || b.len() < 8 + n * 2 {
        return None; // NaN tidak didukung
    }
    let mut m: i128 = 0;
    for i in 0..n {
        m = m.checked_mul(10000)?.checked_add(rd(8 + i * 2) as i128)?;
    }
    // nilai = m * 10000^(weight - n + 1)
    let exp4 = weight - n as i32 + 1;
    let mut d = if exp4 >= 0 {
        Dec { m: m.checked_mul(pow10((exp4 * 4) as u32)?)?, s: 0 }
    } else {
        Dec { m, s: ((-exp4) * 4).min(255) as u8 }
    };
    if sign == 0x4000 {
        d.m = -d.m;
    }
    d.rescale(dscale)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_money() {
        let a = Dec::parse("0.1").unwrap();
        let b = Dec::parse("0.2").unwrap();
        assert_eq!(a.add(b).unwrap().to_string(), "0.3");
        assert_eq!(Dec::parse("1234.567").unwrap().rescale(2).unwrap().to_string(), "1234.57");
        assert_eq!(Dec::parse("-1234.565").unwrap().rescale(2).unwrap().to_string(), "-1234.57");
        assert_eq!(Dec::parse("10").unwrap().div(Dec::parse("3").unwrap()).unwrap().to_string(), "3.3333333333");
        assert_eq!(Dec::parse("19.99").unwrap().mul(Dec::parse("3").unwrap()).unwrap().to_string(), "59.97");
        assert_eq!(Dec::parse("1.5e3").unwrap().to_string(), "1500");
        assert_eq!(Dec::parse("0.05").unwrap().to_string(), "0.05");
        assert!(Dec::parse("1.0") == Dec::parse("1.000"));
    }

    #[test]
    fn pg_binary_roundtrip() {
        for s in ["0", "1", "-1", "12345.6789", "0.0001", "100000000", "-98765432109876.54", "0.50"] {
            let d = Dec::parse(s).unwrap();
            let back = from_pg_binary(&to_pg_binary(d)).unwrap();
            assert_eq!(back.to_string(), d.to_string(), "{}", s);
        }
    }
}
