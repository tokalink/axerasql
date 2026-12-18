//! Tanggal dan waktu: DATE disimpan sebagai jumlah hari sejak 1970-01-01,
//! TIMESTAMP sebagai mikrodetik sejak 1970-01-01 00:00:00 (UTC, tanpa zona).

pub const MICROS_PER_DAY: i64 = 86_400_000_000;
/// Selisih hari antara epoch Unix (1970) dan epoch PostgreSQL (2000-01-01).
pub const PG_EPOCH_DAYS: i32 = 10_957;

/// Hari sejak 1970-01-01 dari tahun/bulan/tanggal (algoritma Howard Hinnant).
pub fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

fn num(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}

/// Parse "YYYY-MM-DD" menjadi hari sejak epoch.
pub fn parse_date(s: &str) -> Option<i32> {
    let s = s.trim();
    let (date_part, _) = split_dt(s);
    let mut it = date_part.split('-');
    let (neg, y) = match it.next()? {
        "" => (true, num(it.next()?)?),
        y => (false, num(y)?),
    };
    let y = if neg { -y } else { y };
    let m = num(it.next()?)? as u32;
    let d = num(it.next()?)? as u32;
    if it.next().is_some() || !(1..=12).contains(&m) || d == 0 || d > days_in_month(y, m) {
        return None;
    }
    i32::try_from(days_from_civil(y, m, d)).ok()
}

fn split_dt(s: &str) -> (&str, &str) {
    match s.find(['T', ' ']) {
        Some(p) => (&s[..p], s[p + 1..].trim()),
        None => (s, ""),
    }
}

/// Parse "YYYY-MM-DD[ HH:MM[:SS[.ffffff]]][Z|+07|+07:00]" menjadi mikrodetik sejak epoch (UTC).
pub fn parse_timestamp(s: &str) -> Option<i64> {
    let s = s.trim();
    let (date_part, time_part) = split_dt(s);
    let days = parse_date(date_part)? as i64;
    let mut micros = 0i64;
    if !time_part.is_empty() {
        // pisahkan zona waktu di akhir
        let (t, offset) = split_offset(time_part)?;
        let mut it = t.split(':');
        let h = num(it.next()?)?;
        let mi = num(it.next()?)?;
        let (sec, frac) = match it.next() {
            Some(sv) => match sv.find('.') {
                Some(p) => (num(&sv[..p])?, &sv[p + 1..]),
                None => (num(sv)?, ""),
            },
            None => (0, ""),
        };
        if it.next().is_some() || h > 24 || mi > 59 || sec > 60 {
            return None;
        }
        let mut f = 0i64;
        if !frac.is_empty() {
            if !frac.bytes().all(|c| c.is_ascii_digit()) {
                return None;
            }
            let digits: String = frac.chars().chain(std::iter::repeat('0')).take(6).collect();
            f = digits.parse().ok()?;
        }
        micros = ((h * 60 + mi) * 60 + sec) * 1_000_000 + f - offset * 1_000_000;
    }
    days.checked_mul(MICROS_PER_DAY)?.checked_add(micros)
}

/// Mengembalikan (bagian waktu, offset detik).
fn split_offset(t: &str) -> Option<(&str, i64)> {
    if let Some(stripped) = t.strip_suffix(['Z', 'z']) {
        return Some((stripped.trim(), 0));
    }
    if let Some(p) = t.rfind(['+', '-']) {
        let (body, off) = (&t[..p], &t[p..]);
        let sign = if off.starts_with('-') { -1 } else { 1 };
        let off = &off[1..];
        let (hh, mm) = match off.find(':') {
            Some(q) => (num(&off[..q])?, num(&off[q + 1..])?),
            None if off.len() == 4 => (num(&off[..2])?, num(&off[2..])?),
            None => (num(off)?, 0),
        };
        return Some((body.trim(), sign * (hh * 3600 + mm * 60)));
    }
    Some((t, 0))
}

pub fn format_date(days: i32) -> String {
    let (y, m, d) = civil_from_days(days as i64);
    if y < 0 {
        format!("{:04}-{:02}-{:02} BC", -y + 1, m, d)
    } else {
        format!("{:04}-{:02}-{:02}", y, m, d)
    }
}

pub fn format_timestamp(us: i64) -> String {
    let days = us.div_euclid(MICROS_PER_DAY);
    let rem = us.rem_euclid(MICROS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    let secs = rem / 1_000_000;
    let frac = rem % 1_000_000;
    let mut s = format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        y,
        m,
        d,
        secs / 3600,
        (secs / 60) % 60,
        secs % 60
    );
    if frac != 0 {
        let f = format!(".{:06}", frac);
        s.push_str(f.trim_end_matches('0'));
    }
    s
}

pub fn now_micros() -> i64 {
    match std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_micros() as i64,
        Err(_) => 0,
    }
}

/// Tambah bulan dengan penyesuaian akhir bulan (31 Jan + 1 bulan = 29/28 Feb).
pub fn add_months(days: i64, months: i64) -> i64 {
    let (y, m, d) = civil_from_days(days);
    let total = y * 12 + (m as i64 - 1) + months;
    let ny = total.div_euclid(12);
    let nm = (total.rem_euclid(12) + 1) as u32;
    let nd = d.min(days_in_month(ny, nm));
    days_from_civil(ny, nm, nd)
}

/// Interval sederhana: bulan + hari + mikrodetik.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Interval {
    pub months: i64,
    pub days: i64,
    pub micros: i64,
}

/// Parse "1 day", "3 months", "2 hours 30 minutes", "1 year 2 mons", "-5 days", "01:30:00".
pub fn parse_interval(s: &str) -> Option<Interval> {
    let mut iv = Interval::default();
    let toks: Vec<&str> = s.split_whitespace().collect();
    if toks.is_empty() {
        return None;
    }
    let mut i = 0;
    while i < toks.len() {
        let t = toks[i];
        if t.contains(':') {
            let neg = t.starts_with('-');
            let body = t.trim_start_matches(['-', '+']);
            let parts: Vec<&str> = body.split(':').collect();
            let h = num(parts.first()?)?;
            let m = parts.get(1).map(|x| num(x)).unwrap_or(Some(0))?;
            let sec = parts.get(2).map(|x| x.parse::<f64>().ok()).unwrap_or(Some(0.0))?;
            let us = (h * 3600 + m * 60) * 1_000_000 + (sec * 1e6).round() as i64;
            iv.micros += if neg { -us } else { us };
            i += 1;
            continue;
        }
        let n: f64 = t.parse().ok()?;
        let unit = toks.get(i + 1)?.to_ascii_lowercase();
        let unit = unit.trim_end_matches('s');
        match unit {
            "year" | "yr" | "y" => iv.months += (n * 12.0) as i64,
            "month" | "mon" => iv.months += n as i64,
            "week" | "w" => iv.days += (n * 7.0) as i64,
            "day" | "d" => iv.days += n as i64,
            "hour" | "hr" | "h" => iv.micros += (n * 3.6e9) as i64,
            "minute" | "min" | "m" => iv.micros += (n * 6e7) as i64,
            "second" | "sec" | "" => iv.micros += (n * 1e6) as i64,
            "millisecond" | "msec" => iv.micros += (n * 1e3) as i64,
            _ => return None,
        }
        i += 2;
    }
    Some(iv)
}

pub fn add_interval_ts(us: i64, iv: Interval, sign: i64) -> i64 {
    let days = us.div_euclid(MICROS_PER_DAY);
    let rem = us.rem_euclid(MICROS_PER_DAY);
    let days = add_months(days, sign * iv.months) + sign * iv.days;
    days * MICROS_PER_DAY + rem + sign * iv.micros
}

/// Bagian dari tanggal/waktu untuk EXTRACT / date_part.
pub fn extract(field: &str, us: i64) -> Option<f64> {
    let days = us.div_euclid(MICROS_PER_DAY);
    let rem = us.rem_euclid(MICROS_PER_DAY);
    let (y, m, d) = civil_from_days(days);
    Some(match field {
        "year" | "years" => y as f64,
        "month" | "months" => m as f64,
        "day" | "days" => d as f64,
        "hour" | "hours" => (rem / 3_600_000_000) as f64,
        "minute" | "minutes" => ((rem / 60_000_000) % 60) as f64,
        "second" | "seconds" => (rem % 60_000_000) as f64 / 1e6,
        "quarter" => ((m - 1) / 3 + 1) as f64,
        "dow" => (days + 4).rem_euclid(7) as f64, // 1970-01-01 = Kamis (4)
        "isodow" => {
            let w = (days + 4).rem_euclid(7);
            if w == 0 {
                7.0
            } else {
                w as f64
            }
        }
        "doy" => (days - days_from_civil(y, 1, 1) + 1) as f64,
        "week" => {
            // minggu ISO 8601
            let wd = (days + 3).rem_euclid(7); // Senin = 0
            let thursday = days - wd + 3;
            let (ty, _, _) = civil_from_days(thursday);
            ((thursday - days_from_civil(ty, 1, 1)) / 7 + 1) as f64
        }
        "epoch" => us as f64 / 1e6,
        "millisecond" | "milliseconds" => (rem % 60_000_000) as f64 / 1e3,
        "microsecond" | "microseconds" => (rem % 60_000_000) as f64,
        _ => return None,
    })
}

/// Potong timestamp ke presisi tertentu (date_trunc).
pub fn trunc(field: &str, us: i64) -> Option<i64> {
    let days = us.div_euclid(MICROS_PER_DAY);
    let rem = us.rem_euclid(MICROS_PER_DAY);
    let (y, m, _) = civil_from_days(days);
    let day_us = |d: i64| d * MICROS_PER_DAY;
    Some(match field {
        "microseconds" | "microsecond" => us,
        "milliseconds" | "millisecond" => us - us.rem_euclid(1000),
        "second" => us - us.rem_euclid(1_000_000),
        "minute" => us - us.rem_euclid(60_000_000),
        "hour" => us - us.rem_euclid(3_600_000_000),
        "day" => day_us(days),
        "week" => day_us(days - (days + 3).rem_euclid(7)),
        "month" => day_us(days_from_civil(y, m, 1)),
        "quarter" => day_us(days_from_civil(y, (m - 1) / 3 * 3 + 1, 1)),
        "year" => day_us(days_from_civil(y, 1, 1)),
        "decade" => day_us(days_from_civil(y - y.rem_euclid(10), 1, 1)),
        "century" => day_us(days_from_civil((y - 1) / 100 * 100 + 1, 1, 1)),
        _ => {
            let _ = rem;
            return None;
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        for s in ["1970-01-01", "2000-02-29", "2024-12-31", "1899-06-15", "2100-03-01"] {
            assert_eq!(format_date(parse_date(s).unwrap()), s);
        }
        assert!(parse_date("2023-02-29").is_none());
        assert_eq!(parse_date("2000-01-01").unwrap(), PG_EPOCH_DAYS);
        let ts = parse_timestamp("2024-03-15 10:20:30.5").unwrap();
        assert_eq!(format_timestamp(ts), "2024-03-15 10:20:30.5");
        assert_eq!(
            format_timestamp(parse_timestamp("2024-03-15T10:20:30+07:00").unwrap()),
            "2024-03-15 03:20:30"
        );
        assert_eq!(format_timestamp(parse_timestamp("2024-03-15").unwrap()), "2024-03-15 00:00:00");
    }

    #[test]
    fn arithmetic() {
        let d = parse_date("2024-01-31").unwrap() as i64;
        assert_eq!(format_date(add_months(d, 1) as i32), "2024-02-29");
        let iv = parse_interval("1 month 2 days").unwrap();
        let ts = parse_timestamp("2024-01-31 08:00:00").unwrap();
        assert_eq!(format_timestamp(add_interval_ts(ts, iv, 1)), "2024-03-02 08:00:00");
        assert_eq!(extract("dow", parse_timestamp("2024-03-17").unwrap()), Some(0.0)); // Minggu
        assert_eq!(extract("week", parse_timestamp("2024-01-01").unwrap()), Some(1.0));
        assert_eq!(
            format_timestamp(trunc("month", parse_timestamp("2024-03-17 13:00").unwrap()).unwrap()),
            "2024-03-01 00:00:00"
        );
    }
}
