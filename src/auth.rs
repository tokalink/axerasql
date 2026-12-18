//! Kriptografi kecil tanpa dependensi untuk autentikasi:
//! SHA-1 (mysql_native_password), SHA-256 + HMAC + PBKDF2 (SCRAM-SHA-256),
//! MD5 (fungsi md5()), Base64, dan sumber angka acak dari OS.

// ---------------------------------------------------------------------------
// SHA-256
// ---------------------------------------------------------------------------

const K256: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

fn pad_message(data: &[u8], big_endian_len: bool) -> Vec<u8> {
    let mut m = data.to_vec();
    let bitlen = (data.len() as u64).wrapping_mul(8);
    m.push(0x80);
    while m.len() % 64 != 56 {
        m.push(0);
    }
    if big_endian_len {
        m.extend_from_slice(&bitlen.to_be_bytes());
    } else {
        m.extend_from_slice(&bitlen.to_le_bytes());
    }
    m
}

pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    for chunk in pad_message(data, true).chunks(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh.wrapping_add(s1).wrapping_add(ch).wrapping_add(K256[i]).wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e, f, g, hh]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 32];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// SHA-1
// ---------------------------------------------------------------------------

pub fn sha1(data: &[u8]) -> [u8; 20] {
    let mut h: [u32; 5] = [0x67452301, 0xEFCDAB89, 0x98BADCFE, 0x10325476, 0xC3D2E1F0];
    for chunk in pad_message(data, true).chunks(64) {
        let mut w = [0u32; 80];
        for i in 0..16 {
            w[i] = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap());
        }
        for i in 16..80 {
            w[i] = (w[i - 3] ^ w[i - 8] ^ w[i - 14] ^ w[i - 16]).rotate_left(1);
        }
        let [mut a, mut b, mut c, mut d, mut e] = h;
        for (i, wi) in w.iter().enumerate() {
            let (f, k) = match i {
                0..=19 => ((b & c) | (!b & d), 0x5A827999),
                20..=39 => (b ^ c ^ d, 0x6ED9EBA1),
                40..=59 => ((b & c) | (b & d) | (c & d), 0x8F1BBCDC),
                _ => (b ^ c ^ d, 0xCA62C1D6),
            };
            let t = a.rotate_left(5).wrapping_add(f).wrapping_add(e).wrapping_add(k).wrapping_add(*wi);
            e = d;
            d = c;
            c = b.rotate_left(30);
            b = a;
            a = t;
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d, e]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 20];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_be_bytes());
    }
    out
}

// ---------------------------------------------------------------------------
// MD5
// ---------------------------------------------------------------------------

pub fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 5, 9, 14, 20, 5, 9, 14, 20, 5,
        9, 14, 20, 5, 9, 14, 20, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 6, 10,
        15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    let k: Vec<u32> = (0..64)
        .map(|i| ((i as f64 + 1.0).sin().abs() * 4294967296.0) as u32)
        .collect();
    let mut h: [u32; 4] = [0x67452301, 0xefcdab89, 0x98badcfe, 0x10325476];
    for chunk in pad_message(data, false).chunks(64) {
        let m: Vec<u32> = (0..16)
            .map(|i| u32::from_le_bytes(chunk[i * 4..i * 4 + 4].try_into().unwrap()))
            .collect();
        let [mut a, mut b, mut c, mut d] = h;
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | (!b & d), i),
                16..=31 => ((d & b) | (!d & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | !d), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(k[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        for (x, y) in h.iter_mut().zip([a, b, c, d]) {
            *x = x.wrapping_add(y);
        }
    }
    let mut out = [0u8; 16];
    for (i, v) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&v.to_le_bytes());
    }
    out
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{:02x}", x)).collect()
}

pub fn md5_hex(data: &[u8]) -> String {
    hex(&md5(data))
}

// ---------------------------------------------------------------------------
// HMAC-SHA-256 dan PBKDF2
// ---------------------------------------------------------------------------

pub fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&sha256(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend(k.iter().map(|b| b ^ 0x36));
    inner.extend_from_slice(msg);
    let ih = sha256(&inner);
    let mut outer = Vec::with_capacity(96);
    outer.extend(k.iter().map(|b| b ^ 0x5c));
    outer.extend_from_slice(&ih);
    sha256(&outer)
}

pub fn pbkdf2_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut s = salt.to_vec();
    s.extend_from_slice(&1u32.to_be_bytes());
    let mut u = hmac_sha256(password, &s);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for (o, x) in out.iter_mut().zip(u.iter()) {
            *o ^= x;
        }
    }
    out
}

/// Perbandingan waktu-konstan (mencegah timing attack).
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

// ---------------------------------------------------------------------------
// Base64
// ---------------------------------------------------------------------------

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn b64_encode(data: &[u8]) -> String {
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        out.push(B64[(n >> 18) as usize & 63] as char);
        out.push(B64[(n >> 12) as usize & 63] as char);
        out.push(if c.len() > 1 { B64[(n >> 6) as usize & 63] as char } else { '=' });
        out.push(if c.len() > 2 { B64[n as usize & 63] as char } else { '=' });
    }
    out
}

pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let s = s.trim_end_matches('=');
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = B64.iter().position(|&x| x == c)? as u32;
        buf = buf << 6 | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    Some(out)
}

// ---------------------------------------------------------------------------
// Angka acak dari OS
// ---------------------------------------------------------------------------

pub fn random_bytes(n: usize) -> Vec<u8> {
    use std::io::Read;
    let mut out = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        if f.read_exact(&mut out).is_ok() {
            return out;
        }
    }
    // Cadangan (mis. Windows): campurkan waktu, alamat, dan RandomState lewat SHA-256.
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    let mut seed = Vec::new();
    let mut i = 0u64;
    while seed.len() < n {
        let mut h = RandomState::new().build_hasher();
        h.write_u64(i);
        let t = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let mut block = Vec::new();
        block.extend_from_slice(&h.finish().to_le_bytes());
        block.extend_from_slice(&t.to_le_bytes());
        block.extend_from_slice(&(&block as *const _ as usize).to_le_bytes());
        seed.extend_from_slice(&sha256(&block));
        i += 1;
    }
    seed.truncate(n);
    seed
}

// ---------------------------------------------------------------------------
// Verifier password
// ---------------------------------------------------------------------------

/// Data yang disimpan untuk satu user: verifier SCRAM-SHA-256 (format PostgreSQL)
/// dan hash mysql_native_password (SHA1(SHA1(pw))). Password asli tidak disimpan.
#[derive(Clone, Debug, PartialEq)]
pub struct Credentials {
    pub iterations: u32,
    pub salt: Vec<u8>,
    pub stored_key: [u8; 32],
    pub server_key: [u8; 32],
    pub mysql_hash: [u8; 20],
    /// SHA256(SHA256(pw)) untuk caching_sha2_password (MySQL 8+).
    pub sha2_hash: Option<[u8; 32]>,
}

pub const SCRAM_ITERATIONS: u32 = 4096;

impl Credentials {
    pub fn from_password(password: &str) -> Credentials {
        let salt = random_bytes(16);
        Credentials::with_salt(password, salt, SCRAM_ITERATIONS)
    }

    pub fn with_salt(password: &str, salt: Vec<u8>, iterations: u32) -> Credentials {
        let salted = pbkdf2_sha256(password.as_bytes(), &salt, iterations);
        let client_key = hmac_sha256(&salted, b"Client Key");
        let stored_key = sha256(&client_key);
        let server_key = hmac_sha256(&salted, b"Server Key");
        Credentials {
            iterations,
            salt,
            stored_key,
            server_key,
            mysql_hash: sha1(&sha1(password.as_bytes())),
            sha2_hash: Some(sha256(&sha256(password.as_bytes()))),
        }
    }

    /// Verifikasi password teks biasa (dipakai oleh mode cleartext).
    pub fn check_plain(&self, password: &str) -> bool {
        let c = Credentials::with_salt(password, self.salt.clone(), self.iterations);
        ct_eq(&c.stored_key, &self.stored_key)
    }

    /// Serialisasi: "SCRAM-SHA-256$iter:salt$stored:server$mysqlhex"
    pub fn encode(&self) -> String {
        let mut s = format!(
            "SCRAM-SHA-256${}:{}${}:{}${}",
            self.iterations,
            b64_encode(&self.salt),
            b64_encode(&self.stored_key),
            b64_encode(&self.server_key),
            hex(&self.mysql_hash)
        );
        if let Some(h) = &self.sha2_hash {
            s.push('$');
            s.push_str(&hex(h));
        }
        s
    }

    pub fn decode(s: &str) -> Option<Credentials> {
        let mut parts = s.split('$');
        if parts.next()? != "SCRAM-SHA-256" {
            return None;
        }
        let (it, salt) = parts.next()?.split_once(':')?;
        let (sk, svk) = parts.next()?.split_once(':')?;
        let mh = parts.next()?;
        let mut mysql_hash = [0u8; 20];
        if mh.len() != 40 {
            return None;
        }
        for i in 0..20 {
            mysql_hash[i] = u8::from_str_radix(&mh[i * 2..i * 2 + 2], 16).ok()?;
        }
        let sha2_hash = match parts.next() {
            Some(h) if h.len() == 64 => {
                let mut out = [0u8; 32];
                for i in 0..32 {
                    out[i] = u8::from_str_radix(&h[i * 2..i * 2 + 2], 16).ok()?;
                }
                Some(out)
            }
            Some(_) => return None,
            None => None,
        };
        Some(Credentials {
            iterations: it.parse().ok()?,
            salt: b64_decode(salt)?,
            stored_key: b64_decode(sk)?.try_into().ok()?,
            server_key: b64_decode(svk)?.try_into().ok()?,
            mysql_hash,
            sha2_hash,
        })
    }

    /// Verifikasi jawaban mysql_native_password:
    /// token = SHA1(pw) XOR SHA1(scramble + SHA1(SHA1(pw))).
    pub fn check_mysql(&self, scramble: &[u8], token: &[u8]) -> bool {
        if token.len() != 20 {
            return false;
        }
        let mut buf = scramble.to_vec();
        buf.extend_from_slice(&self.mysql_hash);
        let mask = sha1(&buf);
        let stage1: Vec<u8> = token.iter().zip(mask.iter()).map(|(a, b)| a ^ b).collect();
        ct_eq(&sha1(&stage1), &self.mysql_hash)
    }

    /// Verifikasi "fast auth" caching_sha2_password:
    /// token = SHA256(pw) XOR SHA256(SHA256(SHA256(pw)) + nonce).
    pub fn check_caching_sha2(&self, nonce: &[u8], token: &[u8]) -> bool {
        let Some(h2) = &self.sha2_hash else { return false };
        if token.len() != 32 {
            return false;
        }
        let mut buf = h2.to_vec();
        buf.extend_from_slice(nonce);
        let mask = sha256(&buf);
        let stage1: Vec<u8> = token.iter().zip(mask.iter()).map(|(a, b)| a ^ b).collect();
        ct_eq(&sha256(&stage1), h2)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn digests() {
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(md5_hex(b"abc"), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(md5_hex(b""), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(
            hex(&hmac_sha256(b"key", b"The quick brown fox jumps over the lazy dog")),
            "f7bc83f430538424b13298e6aa6fb143ef4d59a14946175997479dbc2d1a3cd8"
        );
        // RFC 7914 contoh PBKDF2-HMAC-SHA256 (1 iterasi)
        assert_eq!(
            hex(&pbkdf2_sha256(b"passwd", b"salt", 1)),
            "55ac046e56e3089fec1691c22544b605f94185216dde0465e68b9d57c20dacbc"
        );
        assert_eq!(b64_encode(b"hello!?"), "aGVsbG8hPw==");
        assert_eq!(b64_decode("aGVsbG8hPw==").unwrap(), b"hello!?");
    }

    #[test]
    fn credentials() {
        let c = Credentials::from_password("rahasia");
        assert!(c.check_plain("rahasia"));
        assert!(!c.check_plain("salah"));
        let back = Credentials::decode(&c.encode()).unwrap();
        assert_eq!(back, c);
        // simulasi klien mysql_native_password
        let scramble = b"12345678901234567890";
        let s1 = sha1(b"rahasia");
        let mut buf = scramble.to_vec();
        buf.extend_from_slice(&sha1(&s1));
        let mask = sha1(&buf);
        let token: Vec<u8> = s1.iter().zip(mask.iter()).map(|(a, b)| a ^ b).collect();
        assert!(c.check_mysql(scramble, &token));
        assert!(!c.check_mysql(scramble, &[0u8; 20]));
        // simulasi klien caching_sha2_password
        let d1 = sha256(b"rahasia");
        let mut buf = sha256(&d1).to_vec();
        buf.extend_from_slice(scramble);
        let m = sha256(&buf);
        let tok: Vec<u8> = d1.iter().zip(m.iter()).map(|(a, b)| a ^ b).collect();
        assert!(c.check_caching_sha2(scramble, &tok));
        assert!(!c.check_caching_sha2(scramble, &[1u8; 32]));
    }
}
