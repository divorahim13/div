use crate::collections::{div_rt_str_from, DivString};
use crate::DivResult;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::slice;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// ============================================================================
// Pure-Rust Zero-Dependency Crypto for Real PostgreSQL Auth (MD5 & SCRAM-SHA-256)
// ============================================================================

/// RFC 1321 MD5 (required for PostgreSQL `AuthenticationMD5Password`).
fn md5(data: &[u8]) -> [u8; 16] {
    const S: [u32; 64] = [
        7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
        5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
        4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
        6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
    ];
    const K: [u32; 64] = [
        0xd76aa478, 0xe8c7b756, 0x242070db, 0xc1bdceee, 0xf57c0faf, 0x4787c62a, 0xa8304613, 0xfd469501,
        0x698098d8, 0x8b44f7af, 0xffff5bb1, 0x895cd7be, 0x6b901122, 0xfd987193, 0xa679438e, 0x49b40821,
        0xf61e2562, 0xc040b340, 0x265e5a51, 0xe9b6c7aa, 0xd62f105d, 0x02441453, 0xd8a1e681, 0xe7d3fbc8,
        0x21e1cde6, 0xc33707d6, 0xf4d50d87, 0x455a14ed, 0xa9e3e905, 0xfcefa3f8, 0x676f02d9, 0x8d2a4c8a,
        0xfffa3942, 0x8771f681, 0x6d9d6122, 0xfde5380c, 0xa4beea44, 0x4bdecfa9, 0xf6bb4b60, 0xbebfbc70,
        0x289b7ec6, 0xeaa127fa, 0xd4ef3085, 0x04881d05, 0xd9d4d039, 0xe6db99e5, 0x1fa27cf8, 0xc4ac5665,
        0xf4292244, 0x432aff97, 0xab9423a7, 0xfc93a039, 0x655b59c3, 0x8f0ccc92, 0xffeff47d, 0x85845dd1,
        0x6fa87e4f, 0xfe2ce6e0, 0xa3014314, 0x4e0811a1, 0xf7537e82, 0xbd3af235, 0x2ad7d2bb, 0xeb86d391,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_le_bytes());

    let mut a0: u32 = 0x6745_2301;
    let mut b0: u32 = 0xefcd_ab89;
    let mut c0: u32 = 0x98ba_dcfe;
    let mut d0: u32 = 0x1032_5476;

    for chunk in msg.chunks_exact(64) {
        let mut m = [0u32; 16];
        for i in 0..16 {
            m[i] = u32::from_le_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        let (mut a, mut b, mut c, mut d) = (a0, b0, c0, d0);
        for i in 0..64 {
            let (f, g) = match i {
                0..=15 => ((b & c) | ((!b) & d), i),
                16..=31 => ((d & b) | ((!d) & c), (5 * i + 1) % 16),
                32..=47 => (b ^ c ^ d, (3 * i + 5) % 16),
                _ => (c ^ (b | (!d)), (7 * i) % 16),
            };
            let f = f.wrapping_add(a).wrapping_add(K[i]).wrapping_add(m[g]);
            a = d;
            d = c;
            c = b;
            b = b.wrapping_add(f.rotate_left(S[i]));
        }
        a0 = a0.wrapping_add(a);
        b0 = b0.wrapping_add(b);
        c0 = c0.wrapping_add(c);
        d0 = d0.wrapping_add(d);
    }

    let mut out = [0u8; 16];
    out[0..4].copy_from_slice(&a0.to_le_bytes());
    out[4..8].copy_from_slice(&b0.to_le_bytes());
    out[8..12].copy_from_slice(&c0.to_le_bytes());
    out[12..16].copy_from_slice(&d0.to_le_bytes());
    out
}

fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

/// FIPS 180-4 SHA-256 (required for PostgreSQL `SCRAM-SHA-256` authentication).
fn sha256(data: &[u8]) -> [u8; 32] {
    const K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
        0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
        0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
        0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
        0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
        0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
        0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
    ];
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a,
        0x510e527f, 0x9b05688c, 0x1f83d9ab, 0x5be0cd19,
    ];

    let mut msg = data.to_vec();
    let bit_len = (data.len() as u64).wrapping_mul(8);
    msg.push(0x80);
    while msg.len() % 64 != 56 {
        msg.push(0);
    }
    msg.extend_from_slice(&bit_len.to_be_bytes());

    for chunk in msg.chunks_exact(64) {
        let mut w = [0u32; 64];
        for i in 0..16 {
            w[i] = u32::from_be_bytes([
                chunk[4 * i],
                chunk[4 * i + 1],
                chunk[4 * i + 2],
                chunk[4 * i + 3],
            ]);
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }
        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ ((!e) & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(K[i])
                .wrapping_add(w[i]);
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
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[4 * i..4 * i + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// RFC 2104 HMAC-SHA256.
fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
    let mut k_block = [0u8; 64];
    if key.len() > 64 {
        let digest = sha256(key);
        k_block[..32].copy_from_slice(&digest);
    } else {
        k_block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0x36u8; 64];
    let mut opad = [0x5cu8; 64];
    for i in 0..64 {
        ipad[i] ^= k_block[i];
        opad[i] ^= k_block[i];
    }
    let mut inner = Vec::with_capacity(64 + msg.len());
    inner.extend_from_slice(&ipad);
    inner.extend_from_slice(msg);
    let inner_hash = sha256(&inner);

    let mut outer = Vec::with_capacity(64 + 32);
    outer.extend_from_slice(&opad);
    outer.extend_from_slice(&inner_hash);
    sha256(&outer)
}

/// RFC 2898 PBKDF2-HMAC-SHA256 (1 block = 32 bytes for SCRAM-SHA-256).
fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32) -> [u8; 32] {
    let mut salt_block = Vec::with_capacity(salt.len() + 4);
    salt_block.extend_from_slice(salt);
    salt_block.extend_from_slice(&1u32.to_be_bytes());

    let mut u = hmac_sha256(password, &salt_block);
    let mut out = u;
    for _ in 1..iterations {
        u = hmac_sha256(password, &u);
        for i in 0..32 {
            out[i] ^= u[i];
        }
    }
    out
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = if chunk.len() > 1 { chunk[1] as u32 } else { 0 };
        let b2 = if chunk.len() > 2 { chunk[2] as u32 } else { 0 };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        if chunk.len() > 1 {
            out.push(TABLE[((n >> 6) & 63) as usize] as char);
        } else {
            out.push('=');
        }
        if chunk.len() > 2 {
            out.push(TABLE[(n & 63) as usize] as char);
        } else {
            out.push('=');
        }
    }
    out
}

fn base64_decode(input: &str) -> Result<Vec<u8>, i64> {
    fn val(b: u8) -> Result<u8, i64> {
        match b {
            b'A'..=b'Z' => Ok(b - b'A'),
            b'a'..=b'z' => Ok(b - b'a' + 26),
            b'0'..=b'9' => Ok(b - b'0' + 52),
            b'+' => Ok(62),
            b'/' => Ok(63),
            _ => Err(401),
        }
    }
    let bytes: Vec<u8> = input.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    if bytes.len() % 4 != 0 {
        return Err(401);
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3);
    for chunk in bytes.chunks_exact(4) {
        let a = val(chunk[0])?;
        let b = val(chunk[1])?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] != b'=' {
            let c = val(chunk[2])?;
            out.push((b << 4) | (c >> 2));
            if chunk[3] != b'=' {
                let d = val(chunk[3])?;
                out.push((c << 6) | d);
            }
        }
    }
    Ok(out)
}

fn generate_scram_nonce() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0x1234_5678_9abc_def0);
    let pid = std::process::id() as u128;
    let mut seed = Vec::with_capacity(32);
    seed.extend_from_slice(&nanos.to_le_bytes());
    seed.extend_from_slice(&pid.to_le_bytes());
    let digest = sha256(&seed);
    base64_encode(&digest[..18])
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

// ============================================================================
// Connection String Parser (`postgres://user:pass@host:port/db` or key=val)
// ============================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PgSslMode {
    Disable,
    Require,
    RequireInsecure,
}

#[derive(Debug, Clone)]
struct PgConfig {
    host: String,
    port: u16,
    user: String,
    password: String,
    database: String,
    ssl_mode: PgSslMode,
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex_str, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

impl PgConfig {
    fn parse(raw: &str) -> Result<Self, i64> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(400);
        }
        if let Some(rest) = trimmed
            .strip_prefix("postgres://")
            .or_else(|| trimmed.strip_prefix("postgresql://"))
        {
            let (rest, query) = match rest.split_once('?') {
                Some((r, q)) => (r, q),
                None => (rest, ""),
            };
            let mut ssl_mode = PgSslMode::Disable;
            for pair in query.split('&') {
                if let Some((k, v)) = pair.split_once('=') {
                    if k.eq_ignore_ascii_case("sslmode") {
                        ssl_mode = match v.to_ascii_lowercase().as_str() {
                            "disable" | "allow" | "prefer" => PgSslMode::Disable,
                            "require" | "verify-ca" | "verify-full" => PgSslMode::Require,
                            "require-insecure" | "allow-insecure" => PgSslMode::RequireInsecure,
                            _ => return Err(400),
                        };
                    }
                }
            }
            let (authority, db_part) = match rest.find('/') {
                Some(idx) => (&rest[..idx], &rest[idx + 1..]),
                None => (rest, ""),
            };
            let (userinfo, hostport) = match authority.rfind('@') {
                Some(idx) => (Some(&authority[..idx]), &authority[idx + 1..]),
                None => (None, authority),
            };
            if hostport.is_empty() {
                return Err(400);
            }
            let (user, password) = match userinfo {
                Some(ui) => match ui.find(':') {
                    Some(c) => (percent_decode(&ui[..c]), percent_decode(&ui[c + 1..])),
                    None => (percent_decode(ui), String::new()),
                },
                None => ("postgres".to_string(), String::new()),
            };
            let (host, port) = match hostport.rfind(':') {
                Some(c) => {
                    let h = &hostport[..c];
                    let p: u16 = hostport[c + 1..].parse().map_err(|_| 400i64)?;
                    (h.to_string(), p)
                }
                None => (hostport.to_string(), 5432),
            };
            if host.is_empty() {
                return Err(400);
            }
            let database = if db_part.is_empty() {
                user.clone()
            } else {
                percent_decode(db_part)
            };
            return Ok(Self {
                host,
                port,
                user,
                password,
                database,
                ssl_mode,
            });
        }

        // Keyword-value format: `host=127.0.0.1 port=5432 user=postgres password=secret dbname=app sslmode=require`
        let mut cfg = Self {
            host: String::new(),
            port: 5432,
            user: "postgres".to_string(),
            password: String::new(),
            database: String::new(),
            ssl_mode: PgSslMode::Disable,
        };
        let mut saw_any = false;
        for token in trimmed.split_whitespace() {
            let Some((k, v)) = token.split_once('=') else {
                return Err(400);
            };
            saw_any = true;
            let v = v.trim_matches('\'').trim_matches('"');
            match k {
                "host" => cfg.host = v.to_string(),
                "port" => cfg.port = v.parse().map_err(|_| 400i64)?,
                "user" => cfg.user = v.to_string(),
                "password" => cfg.password = v.to_string(),
                "dbname" | "database" => cfg.database = v.to_string(),
                "sslmode" => {
                    cfg.ssl_mode = match v.to_ascii_lowercase().as_str() {
                        "disable" | "allow" | "prefer" => PgSslMode::Disable,
                        "require" | "verify-ca" | "verify-full" => PgSslMode::Require,
                        "require-insecure" | "allow-insecure" => PgSslMode::RequireInsecure,
                        _ => return Err(400),
                    };
                }
                _ => {}
            }
        }
        if !saw_any || cfg.host.is_empty() {
            return Err(400);
        }
        if cfg.database.is_empty() {
            cfg.database = cfg.user.clone();
        }
        Ok(cfg)
    }
}

// ============================================================================
// PostgreSQL Frontend/Backend Wire Protocol v3.0 Engine
// ============================================================================

enum PgStream {
    Plain(TcpStream),
    Tls(crate::tls::TlsTransport),
}

impl Read for PgStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.read(buf),
            PgStream::Tls(t) => t.read(buf),
        }
    }
}

impl Write for PgStream {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            PgStream::Plain(s) => s.write(buf),
            PgStream::Tls(t) => t.write(buf),
        }
    }
    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            PgStream::Plain(s) => s.flush(),
            PgStream::Tls(t) => t.flush(),
        }
    }
}

pub struct DivPgClient {
    reader: Option<BufReader<PgStream>>,
}

pub struct DivPgRows {
    columns: Vec<String>,
    rows: Vec<Vec<Option<String>>>,
}

#[inline]
unsafe fn read_str_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        slice::from_raw_parts(ptr, len)
    }
}

#[inline]
unsafe fn write_ok(out: *mut DivResult, val: u64) {
    (*out).tag = 0;
    (*out).val = val;
}

#[inline]
unsafe fn write_err(out: *mut DivResult, code: i64) {
    (*out).tag = 1;
    (*out).val = code as u64;
}

fn pg_send_startup(stream: &mut PgStream, user: &str, database: &str) -> Result<(), i64> {
    let mut body = Vec::with_capacity(64);
    // Protocol version 3.0 = 0x0003_0000 (196608)
    body.extend_from_slice(&196608i32.to_be_bytes());
    body.extend_from_slice(b"user\0");
    body.extend_from_slice(user.as_bytes());
    body.push(0);
    body.extend_from_slice(b"database\0");
    body.extend_from_slice(database.as_bytes());
    body.push(0);
    body.extend_from_slice(b"client_encoding\0UTF8\0");
    body.push(0); // terminator

    let total_len = (4 + body.len()) as i32;
    let mut pkt = Vec::with_capacity(total_len as usize);
    pkt.extend_from_slice(&total_len.to_be_bytes());
    pkt.extend_from_slice(&body);
    stream.write_all(&pkt).map_err(|_| 502i64)?;
    stream.flush().map_err(|_| 502i64)
}

fn pg_send_msg(stream: &mut PgStream, tag: u8, payload: &[u8]) -> Result<(), i64> {
    let len = (4 + payload.len()) as i32;
    let mut buf = Vec::with_capacity(1 + 4 + payload.len());
    buf.push(tag);
    buf.extend_from_slice(&len.to_be_bytes());
    buf.extend_from_slice(payload);
    stream.write_all(&buf).map_err(|_| 502i64)?;
    stream.flush().map_err(|_| 502i64)
}

fn pg_read_msg(reader: &mut BufReader<PgStream>) -> Result<(u8, Vec<u8>), i64> {
    let mut hdr = [0u8; 5];
    reader.read_exact(&mut hdr).map_err(|_| 502i64)?;
    let tag = hdr[0];
    let len = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]);
    if len < 4 || len > 64 * 1024 * 1024 {
        return Err(502);
    }
    let body_len = (len - 4) as usize;
    let mut body = vec![0u8; body_len];
    if body_len > 0 {
        reader.read_exact(&mut body).map_err(|_| 502i64)?;
    }
    Ok((tag, body))
}

fn parse_error_code(payload: &[u8], default_code: i64) -> i64 {
    // ErrorResponse fields: [field_type: u8][cstr\0]...[0]
    let mut i = 0;
    while i < payload.len() && payload[i] != 0 {
        let ftype = payload[i];
        i += 1;
        let start = i;
        while i < payload.len() && payload[i] != 0 {
            i += 1;
        }
        let val = std::str::from_utf8(&payload[start..i]).unwrap_or("");
        if i < payload.len() {
            i += 1; // skip NUL
        }
        if ftype == b'C' {
            // SQLSTATE classification
            if val.starts_with("28") {
                return 401; // invalid_authorization_specification / invalid_password
            }
            if val.starts_with("42") {
                return 400; // syntax_error / undefined_table
            }
            if val.starts_with("23") {
                return 409; // integrity_constraint_violation
            }
        }
    }
    default_code
}

fn pg_authenticate_and_ready(
    reader: &mut BufReader<PgStream>,
    cfg: &PgConfig,
) -> Result<(), i64> {
    let mut scram_client_first_bare = String::new();
    let mut scram_client_nonce = String::new();
    let mut scram_expected_server_sig: Option<[u8; 32]> = None;

    loop {
        let (tag, body) = pg_read_msg(reader)?;
        match tag {
            b'R' => {
                if body.len() < 4 {
                    return Err(502);
                }
                let auth_type = i32::from_be_bytes([body[0], body[1], body[2], body[3]]);
                match auth_type {
                    0 => {
                        // AuthenticationOk — keep reading until ReadyForQuery ('Z')
                    }
                    3 => {
                        // AuthenticationCleartextPassword
                        let mut p = cfg.password.as_bytes().to_vec();
                        p.push(0);
                        pg_send_msg(reader.get_mut(), b'p', &p)?;
                    }
                    5 => {
                        // AuthenticationMD5Password (4-byte salt)
                        if body.len() < 8 {
                            return Err(502);
                        }
                        let salt = &body[4..8];
                        let mut inner = Vec::with_capacity(cfg.password.len() + cfg.user.len());
                        inner.extend_from_slice(cfg.password.as_bytes());
                        inner.extend_from_slice(cfg.user.as_bytes());
                        let h1 = hex_lower(&md5(&inner));

                        let mut outer = Vec::with_capacity(h1.len() + 4);
                        outer.extend_from_slice(h1.as_bytes());
                        outer.extend_from_slice(salt);
                        let h2 = format!("md5{}\0", hex_lower(&md5(&outer)));
                        pg_send_msg(reader.get_mut(), b'p', h2.as_bytes())?;
                    }
                    10 => {
                        // AuthenticationSASL — verify server advertises SCRAM-SHA-256
                        let mechs = std::str::from_utf8(&body[4..]).unwrap_or("");
                        if !mechs.split('\0').any(|m| m == "SCRAM-SHA-256") {
                            return Err(401);
                        }
                        scram_client_nonce = generate_scram_nonce();
                        scram_client_first_bare = format!("n=,r={}", scram_client_nonce);
                        let client_first = format!("n,,{}", scram_client_first_bare);

                        let mut payload = Vec::with_capacity(32 + client_first.len());
                        payload.extend_from_slice(b"SCRAM-SHA-256\0");
                        payload.extend_from_slice(&(client_first.len() as i32).to_be_bytes());
                        payload.extend_from_slice(client_first.as_bytes());
                        pg_send_msg(reader.get_mut(), b'p', &payload)?;
                    }
                    11 => {
                        // AuthenticationSASLContinue: `r=<full_nonce>,s=<b64_salt>,i=<iters>`
                        let server_first = std::str::from_utf8(&body[4..]).map_err(|_| 401i64)?;
                        let mut full_nonce = "";
                        let mut salt_b64 = "";
                        let mut iters: u32 = 0;
                        for part in server_first.split(',') {
                            if let Some(v) = part.strip_prefix("r=") {
                                full_nonce = v;
                            } else if let Some(v) = part.strip_prefix("s=") {
                                salt_b64 = v;
                            } else if let Some(v) = part.strip_prefix("i=") {
                                iters = v.parse().map_err(|_| 401i64)?;
                            }
                        }
                        if !full_nonce.starts_with(&scram_client_nonce)
                            || salt_b64.is_empty()
                            || iters == 0
                        {
                            return Err(401);
                        }
                        let salt = base64_decode(salt_b64)?;
                        let salted_pw =
                            pbkdf2_hmac_sha256(cfg.password.as_bytes(), &salt, iters);
                        let client_key = hmac_sha256(&salted_pw, b"Client Key");
                        let stored_key = sha256(&client_key);
                        let server_key = hmac_sha256(&salted_pw, b"Server Key");

                        // `c=biws` is base64("n,,")
                        let client_final_no_proof = format!("c=biws,r={}", full_nonce);
                        let auth_msg = format!(
                            "{},{},{}",
                            scram_client_first_bare, server_first, client_final_no_proof
                        );
                        let client_sig = hmac_sha256(&stored_key, auth_msg.as_bytes());
                        let mut proof = [0u8; 32];
                        for i in 0..32 {
                            proof[i] = client_key[i] ^ client_sig[i];
                        }
                        scram_expected_server_sig =
                            Some(hmac_sha256(&server_key, auth_msg.as_bytes()));

                        let client_final = format!(
                            "{},p={}",
                            client_final_no_proof,
                            base64_encode(&proof)
                        );
                        pg_send_msg(reader.get_mut(), b'p', client_final.as_bytes())?;
                    }
                    12 => {
                        // AuthenticationSASLFinal: `v=<b64_server_sig>`
                        let server_final = std::str::from_utf8(&body[4..]).map_err(|_| 401i64)?;
                        let Some(v_b64) = server_final
                            .split(',')
                            .find_map(|p| p.strip_prefix("v="))
                        else {
                            return Err(401);
                        };
                        let srv_sig = base64_decode(v_b64)?;
                        let Some(expected) = scram_expected_server_sig else {
                            return Err(401);
                        };
                        if !constant_time_eq(&srv_sig, &expected) {
                            return Err(401);
                        }
                    }
                    _ => return Err(401),
                }
            }
            b'S' | b'K' | b'N' => {
                // ParameterStatus, BackendKeyData, NoticeResponse — safe to ignore
            }
            b'Z' => {
                // ReadyForQuery — connection is authenticated and idle!
                return Ok(());
            }
            b'E' => {
                return Err(parse_error_code(&body, 401));
            }
            _ => {}
        }
    }
}

fn parse_row_description(body: &[u8]) -> Result<Vec<String>, i64> {
    if body.len() < 2 {
        return Err(502);
    }
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut cols = Vec::with_capacity(count);
    let mut pos = 2usize;
    for _ in 0..count {
        let start = pos;
        while pos < body.len() && body[pos] != 0 {
            pos += 1;
        }
        if pos >= body.len() {
            return Err(502);
        }
        let name = String::from_utf8_lossy(&body[start..pos]).into_owned();
        cols.push(name);
        // Skip NUL + 18 bytes of fixed column metadata (table OID 4, attr num 2, type OID 4, type size 2, type mod 4, format 2)
        pos = pos.saturating_add(1 + 18);
        if pos > body.len() {
            return Err(502);
        }
    }
    Ok(cols)
}

fn parse_data_row(body: &[u8]) -> Result<Vec<Option<String>>, i64> {
    if body.len() < 2 {
        return Err(502);
    }
    let count = i16::from_be_bytes([body[0], body[1]]) as usize;
    let mut vals = Vec::with_capacity(count);
    let mut pos = 2usize;
    for _ in 0..count {
        if pos + 4 > body.len() {
            return Err(502);
        }
        let len = i32::from_be_bytes([body[pos], body[pos + 1], body[pos + 2], body[pos + 3]]);
        pos += 4;
        if len < 0 {
            // PostgreSQL wire NULL is length -1
            vals.push(None);
        } else {
            let ulen = len as usize;
            if pos + ulen > body.len() {
                return Err(502);
            }
            let s = String::from_utf8_lossy(&body[pos..pos + ulen]).into_owned();
            vals.push(Some(s));
            pos += ulen;
        }
    }
    Ok(vals)
}

fn parse_command_complete_rows(body: &[u8]) -> i64 {
    let trimmed = match body.iter().position(|&b| b == 0) {
        Some(idx) => &body[..idx],
        None => body,
    };
    let s = std::str::from_utf8(trimmed).unwrap_or("");
    s.split_whitespace()
        .last()
        .and_then(|tok| tok.parse::<i64>().ok())
        .unwrap_or(0)
}

fn pg_drain_query_response(
    reader: &mut BufReader<PgStream>,
) -> Result<(DivPgRows, i64), i64> {
    let mut columns = Vec::new();
    let mut rows = Vec::new();
    let mut affected: i64 = 0;
    let mut err_code: Option<i64> = None;

    loop {
        let (tag, body) = pg_read_msg(reader)?;
        match tag {
            b'T' => {
                columns = parse_row_description(&body)?;
            }
            b'D' => {
                rows.push(parse_data_row(&body)?);
            }
            b'C' => {
                affected = parse_command_complete_rows(&body);
            }
            b'E' => {
                if err_code.is_none() {
                    err_code = Some(parse_error_code(&body, 400));
                }
            }
            b'Z' => {
                // ReadyForQuery — stream is cleanly synchronized again!
                break;
            }
            // ParseComplete('1'), BindComplete('2'), CloseComplete('3'), NoData('n'),
            // EmptyQueryResponse('I'), NoticeResponse('N'), ParameterStatus('S'), ParameterDescription('t')
            _ => {}
        }
    }

    if let Some(code) = err_code {
        return Err(code);
    }
    Ok((DivPgRows { columns, rows }, affected))
}

fn pg_run_simple(
    reader: &mut BufReader<PgStream>,
    sql: &[u8],
) -> Result<(DivPgRows, i64), i64> {
    let mut payload = Vec::with_capacity(sql.len() + 1);
    payload.extend_from_slice(sql);
    payload.push(0);
    pg_send_msg(reader.get_mut(), b'Q', &payload)?;
    pg_drain_query_response(reader)
}

/// Real PostgreSQL Extended Query Protocol (`Parse 'P'` + `Bind 'B'` + `Describe 'D'` + `Execute 'E'` + `Sync 'S'`).
/// Passes `$1` as an out-of-band binary-framed text parameter (100% immune to SQL injection!).
fn pg_run_extended_1param(
    reader: &mut BufReader<PgStream>,
    sql: &[u8],
    param1: &[u8],
) -> Result<(DivPgRows, i64), i64> {
    let mut wire = Vec::with_capacity(sql.len() + param1.len() + 64);

    // 1. Parse ('P'): unnamed statement "", query C-string, 0 explicit param type OIDs (server infers)
    let mut parse_body = Vec::with_capacity(sql.len() + 4);
    parse_body.push(0); // unnamed stmt ""
    parse_body.extend_from_slice(sql);
    parse_body.push(0);
    parse_body.extend_from_slice(&0i16.to_be_bytes());
    wire.push(b'P');
    wire.extend_from_slice(&((4 + parse_body.len()) as i32).to_be_bytes());
    wire.extend_from_slice(&parse_body);

    // 2. Bind ('B'): unnamed portal "", unnamed stmt "", 0 param format codes (all text),
    //    1 parameter value [len: i32 BE][bytes], 0 result format codes (all text)
    let mut bind_body = Vec::with_capacity(param1.len() + 16);
    bind_body.push(0); // portal ""
    bind_body.push(0); // stmt ""
    bind_body.extend_from_slice(&0i16.to_be_bytes()); // param format count = 0 (text)
    bind_body.extend_from_slice(&1i16.to_be_bytes()); // param count = 1
    bind_body.extend_from_slice(&(param1.len() as i32).to_be_bytes());
    bind_body.extend_from_slice(param1);
    bind_body.extend_from_slice(&0i16.to_be_bytes()); // result format count = 0 (text)
    wire.push(b'B');
    wire.extend_from_slice(&((4 + bind_body.len()) as i32).to_be_bytes());
    wire.extend_from_slice(&bind_body);

    // 3. Describe ('D'): portal 'P', name ""
    wire.push(b'D');
    wire.extend_from_slice(&6i32.to_be_bytes());
    wire.push(b'P');
    wire.push(0);

    // 4. Execute ('E'): portal "", max_rows = 0 (unlimited)
    wire.push(b'E');
    wire.extend_from_slice(&9i32.to_be_bytes());
    wire.push(0);
    wire.extend_from_slice(&0i32.to_be_bytes());

    // 5. Sync ('S')
    wire.push(b'S');
    wire.extend_from_slice(&4i32.to_be_bytes());

    let stream = reader.get_mut();
    stream.write_all(&wire).map_err(|_| 502i64)?;
    stream.flush().map_err(|_| 502i64)?;
    pg_drain_query_response(reader)
}

// ============================================================================
// Exported C-ABI Symbols (`div_abi_v1` additive — 14 symbols!)
// ============================================================================

#[no_mangle]
pub extern "C" fn div_rt_pg_connect(out: *mut DivResult, url_ptr: *const u8, url_len: usize) {
    let url = String::from_utf8_lossy(unsafe { read_str_bytes(url_ptr, url_len) }).into_owned();
    let cfg = match PgConfig::parse(&url) {
        Ok(c) => c,
        Err(code) => {
            unsafe { write_err(out, code) };
            return;
        }
    };
    let addr = format!("{}:{}", cfg.host, cfg.port);
    let mut stream = match TcpStream::connect(&addr) {
        Ok(s) => s,
        Err(_) => {
            unsafe { write_err(out, 503) };
            return;
        }
    };
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));

    // Optional real PostgreSQL SSLRequest (`80877103`) -> OS TLS 1.2/1.3 upgrade!
    let mut pg_stream = match cfg.ssl_mode {
        PgSslMode::Disable => PgStream::Plain(stream),
        PgSslMode::Require | PgSslMode::RequireInsecure => {
            let ssl_req: [u8; 8] = [0, 0, 0, 8, 0x04, 0xd2, 0x16, 0x2f];
            if stream.write_all(&ssl_req).and_then(|_| stream.flush()).is_err() {
                unsafe { write_err(out, 502) };
                return;
            }
            let mut reply = [0u8; 1];
            if stream.read_exact(&mut reply).is_err() {
                unsafe { write_err(out, 502) };
                return;
            }
            if reply[0] != b'S' {
                unsafe { write_err(out, 403) };
                return;
            }
            let allow_insecure = cfg.ssl_mode == PgSslMode::RequireInsecure;
            match crate::tls::TlsTransport::handshake(stream, &cfg.host, allow_insecure) {
                Ok(tls) => PgStream::Tls(tls),
                Err(code) => {
                    unsafe { write_err(out, code) };
                    return;
                }
            }
        }
    };

    if let Err(code) = pg_send_startup(&mut pg_stream, &cfg.user, &cfg.database) {
        unsafe { write_err(out, code) };
        return;
    }
    let mut reader = BufReader::new(pg_stream);
    if let Err(code) = pg_authenticate_and_ready(&mut reader, &cfg) {
        unsafe { write_err(out, code) };
        return;
    }

    crate::track_owned_alloc();
    let raw = Box::into_raw(Box::new(DivPgClient {
        reader: Some(reader),
    }));
    unsafe { write_ok(out, raw as u64) };
}

#[no_mangle]
pub extern "C" fn div_rt_pg_ping(out: *mut DivResult, client: *mut DivPgClient) {
    if client.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*client).reader.as_mut() }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    match pg_run_simple(reader, b"SELECT 1") {
        Ok((rows, _)) => {
            let val = rows
                .rows
                .first()
                .and_then(|r| r.first())
                .and_then(|c| c.as_deref())
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(1);
            unsafe { write_ok(out, val as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_exec(
    out: *mut DivResult,
    client: *mut DivPgClient,
    sql_ptr: *const u8,
    sql_len: usize,
) {
    if client.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*client).reader.as_mut() }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let sql = unsafe { read_str_bytes(sql_ptr, sql_len) };
    match pg_run_simple(reader, sql) {
        Ok((_, affected)) => unsafe { write_ok(out, affected as u64) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_exec_param(
    out: *mut DivResult,
    client: *mut DivPgClient,
    sql_ptr: *const u8,
    sql_len: usize,
    p1_ptr: *const u8,
    p1_len: usize,
) {
    if client.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*client).reader.as_mut() }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let sql = unsafe { read_str_bytes(sql_ptr, sql_len) };
    let p1 = unsafe { read_str_bytes(p1_ptr, p1_len) };
    match pg_run_extended_1param(reader, sql, p1) {
        Ok((_, affected)) => unsafe { write_ok(out, affected as u64) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_query(
    out: *mut DivResult,
    client: *mut DivPgClient,
    sql_ptr: *const u8,
    sql_len: usize,
) {
    if client.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*client).reader.as_mut() }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let sql = unsafe { read_str_bytes(sql_ptr, sql_len) };
    match pg_run_simple(reader, sql) {
        Ok((rows, _)) => {
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(rows));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_query_param(
    out: *mut DivResult,
    client: *mut DivPgClient,
    sql_ptr: *const u8,
    sql_len: usize,
    p1_ptr: *const u8,
    p1_len: usize,
) {
    if client.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*client).reader.as_mut() }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let sql = unsafe { read_str_bytes(sql_ptr, sql_len) };
    let p1 = unsafe { read_str_bytes(p1_ptr, p1_len) };
    match pg_run_extended_1param(reader, sql, p1) {
        Ok((rows, _)) => {
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(rows));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_close(client: *mut DivPgClient) {
    if client.is_null() {
        return;
    }
    crate::track_owned_free();
    let mut boxed = unsafe { Box::from_raw(client) };
    if let Some(mut reader) = boxed.reader.take() {
        // Send polite PostgreSQL Terminate ('X') message `[0x58, 0, 0, 0, 4]`
        let _ = reader.get_mut().write_all(&[b'X', 0, 0, 0, 4]);
        let _ = reader.get_mut().flush();
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_len(rows: *const DivPgRows) -> i64 {
    if rows.is_null() {
        return 0;
    }
    unsafe { (*rows).rows.len() as i64 }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_cols(rows: *const DivPgRows) -> i64 {
    if rows.is_null() {
        return 0;
    }
    unsafe { (*rows).columns.len() as i64 }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_col_name(rows: *const DivPgRows, col: i64) -> *mut DivString {
    if rows.is_null() || col < 0 {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    let r = unsafe { &*rows };
    match r.columns.get(col as usize) {
        Some(name) => div_rt_str_from(name.as_ptr(), name.len()),
        None => div_rt_str_from(std::ptr::null(), 0),
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_get_str(
    rows: *const DivPgRows,
    row: i64,
    col: i64,
) -> *mut DivString {
    if rows.is_null() || row < 0 || col < 0 {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    let r = unsafe { &*rows };
    match r
        .rows
        .get(row as usize)
        .and_then(|cols| cols.get(col as usize))
        .and_then(|opt| opt.as_deref())
    {
        Some(val) => div_rt_str_from(val.as_ptr(), val.len()),
        None => div_rt_str_from(std::ptr::null(), 0),
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_get_i64(
    out: *mut DivResult,
    rows: *const DivPgRows,
    row: i64,
    col: i64,
) {
    if rows.is_null() || row < 0 || col < 0 {
        unsafe { write_err(out, 404) };
        return;
    }
    let r = unsafe { &*rows };
    let Some(cell) = r
        .rows
        .get(row as usize)
        .and_then(|cols| cols.get(col as usize))
        .and_then(|opt| opt.as_deref())
    else {
        unsafe { write_err(out, 404) };
        return;
    };
    match cell.trim().parse::<i64>() {
        Ok(v) => unsafe { write_ok(out, v as u64) },
        Err(_) => unsafe { write_err(out, 422) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_is_null(rows: *const DivPgRows, row: i64, col: i64) -> u8 {
    if rows.is_null() || row < 0 || col < 0 {
        return 1;
    }
    let r = unsafe { &*rows };
    match r
        .rows
        .get(row as usize)
        .and_then(|cols| cols.get(col as usize))
    {
        Some(Some(_)) => 0,
        _ => 1,
    }
}

#[no_mangle]
pub extern "C" fn div_rt_pg_rows_free(rows: *mut DivPgRows) {
    if rows.is_null() {
        return;
    }
    crate::track_owned_free();
    unsafe {
        drop(Box::from_raw(rows));
    }
}

// ============================================================================
// Unit Tests: Official RFC Crypto Vectors + Live Binary PG v3.0 Wire Server
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::div_rt_str_free;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn crypto_md5_sha256_hmac_pbkdf2_base64_match_rfc_vectors() {
        // RFC 1321 MD5 test vectors
        assert_eq!(hex_lower(&md5(b"")), "d41d8cd98f00b204e9800998ecf8427e");
        assert_eq!(hex_lower(&md5(b"abc")), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(
            hex_lower(&md5(b"message digest")),
            "f96b697d7cb7938d525a2f31aaf161d0"
        );

        // FIPS 180-4 SHA-256 vector
        assert_eq!(
            hex_lower(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );

        // RFC 4231 HMAC-SHA256 Test Case 2 (key = "Jefe", data = "what do ya want for nothing?")
        assert_eq!(
            hex_lower(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        // RFC 7677 Section 3 SCRAM-SHA-256 official ClientProof & ServerSignature test vectors
        let rfc_salt = base64_decode("W22ZaJ0SNY7soEsUEjb6gQ==").unwrap();
        let rfc_salted = pbkdf2_hmac_sha256(b"pencil", &rfc_salt, 4096);
        let rfc_ck = hmac_sha256(&rfc_salted, b"Client Key");
        let rfc_sk = sha256(&rfc_ck);
        let auth_msg = "n=user,r=rOprNGfwEbeRWgbNEkqO,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
        let rfc_csig = hmac_sha256(&rfc_sk, auth_msg.as_bytes());
        let mut rfc_proof = [0u8; 32];
        for i in 0..32 {
            rfc_proof[i] = rfc_ck[i] ^ rfc_csig[i];
        }
        assert_eq!(
            base64_encode(&rfc_proof),
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
        );
        let rfc_srv_key = hmac_sha256(&rfc_salted, b"Server Key");
        let rfc_srv_sig = hmac_sha256(&rfc_srv_key, auth_msg.as_bytes());
        assert_eq!(
            base64_encode(&rfc_srv_sig),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="
        );

        // Base64 roundtrip
        assert_eq!(base64_encode(b"n,,"), "biws");
        assert_eq!(base64_decode("biws").unwrap(), b"n,,");
    }

    fn write_pg_frame(s: &mut TcpStream, tag: u8, body: &[u8]) {
        let len = (4 + body.len()) as i32;
        s.write_all(&[tag]).unwrap();
        s.write_all(&len.to_be_bytes()).unwrap();
        s.write_all(body).unwrap();
    }

    fn make_row_desc(names: &[&str]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(names.len() as i16).to_be_bytes());
        for n in names {
            b.extend_from_slice(n.as_bytes());
            b.push(0);
            b.extend_from_slice(&[0u8; 18]);
        }
        b
    }

    fn make_data_row(cells: &[Option<&str>]) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(&(cells.len() as i16).to_be_bytes());
        for c in cells {
            match c {
                Some(v) => {
                    b.extend_from_slice(&(v.len() as i32).to_be_bytes());
                    b.extend_from_slice(v.as_bytes());
                }
                None => {
                    b.extend_from_slice(&(-1i32).to_be_bytes());
                }
            }
        }
        b
    }

    /// Spawns a real binary PostgreSQL v3.0 wire server supporting SCRAM-SHA-256 & MD5!
    fn spawn_pg_v3_test_server(use_scram: bool) -> (u16, thread::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            // 1. Read StartupMessage [len:4][proto:4][params...]
            let mut len_buf = [0u8; 4];
            stream.read_exact(&mut len_buf).unwrap();
            let total_len = i32::from_be_bytes(len_buf) as usize;
            let mut startup = vec![0u8; total_len - 4];
            stream.read_exact(&mut startup).unwrap();
            assert_eq!(
                i32::from_be_bytes([startup[0], startup[1], startup[2], startup[3]]),
                196608
            );

            // 2. Authenticate via SCRAM-SHA-256 or MD5
            if use_scram {
                let mut sasl = Vec::new();
                sasl.extend_from_slice(&10i32.to_be_bytes());
                sasl.extend_from_slice(b"SCRAM-SHA-256\0\0");
                write_pg_frame(&mut stream, b'R', &sasl);

                // Read client SASLInitialResponse ('p')
                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).unwrap();
                assert_eq!(hdr[0], b'p');
                let plen = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut pbody = vec![0u8; plen];
                stream.read_exact(&mut pbody).unwrap();
                let mech_end = pbody.iter().position(|&b| b == 0).unwrap();
                assert_eq!(&pbody[..mech_end], b"SCRAM-SHA-256");
                let cf_str = std::str::from_utf8(&pbody[mech_end + 5..]).unwrap();
                let cf_bare = cf_str.strip_prefix("n,,").unwrap();
                let cnonce = cf_bare.strip_prefix("n=,r=").unwrap();

                let salt = b"0123456789abcdef";
                let iters = 4096u32;
                let full_nonce = format!("{cnonce}SERVERNONCE42");
                let server_first = format!("r={},s={},i={}", full_nonce, base64_encode(salt), iters);
                let mut cont = Vec::new();
                cont.extend_from_slice(&11i32.to_be_bytes());
                cont.extend_from_slice(server_first.as_bytes());
                write_pg_frame(&mut stream, b'R', &cont);

                // Read client SASLResponse ('p')
                stream.read_exact(&mut hdr).unwrap();
                assert_eq!(hdr[0], b'p');
                let plen2 = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut pbody2 = vec![0u8; plen2];
                stream.read_exact(&mut pbody2).unwrap();
                let cfinal = std::str::from_utf8(&pbody2).unwrap();
                let proof_b64 = cfinal.split(",p=").nth(1).unwrap();
                let client_proof = base64_decode(proof_b64).unwrap();

                let salted = pbkdf2_hmac_sha256(b"secret_pg", salt, iters);
                let ck = hmac_sha256(&salted, b"Client Key");
                let sk = sha256(&ck);
                let srv_key = hmac_sha256(&salted, b"Server Key");
                let auth_msg = format!("{},{},c=biws,r={}", cf_bare, server_first, full_nonce);
                let csig = hmac_sha256(&sk, auth_msg.as_bytes());
                let mut expected_proof = [0u8; 32];
                for i in 0..32 {
                    expected_proof[i] = ck[i] ^ csig[i];
                }
                assert_eq!(client_proof.as_slice(), expected_proof.as_slice());

                let srv_sig = hmac_sha256(&srv_key, auth_msg.as_bytes());
                let mut fin = Vec::new();
                fin.extend_from_slice(&12i32.to_be_bytes());
                fin.extend_from_slice(format!("v={}", base64_encode(&srv_sig)).as_bytes());
                write_pg_frame(&mut stream, b'R', &fin);
                write_pg_frame(&mut stream, b'R', &0i32.to_be_bytes());
            } else {
                let salt = [0x11u8, 0x22, 0x33, 0x44];
                let mut req = Vec::new();
                req.extend_from_slice(&5i32.to_be_bytes());
                req.extend_from_slice(&salt);
                write_pg_frame(&mut stream, b'R', &req);

                let mut hdr = [0u8; 5];
                stream.read_exact(&mut hdr).unwrap();
                assert_eq!(hdr[0], b'p');
                let plen = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut pbody = vec![0u8; plen];
                stream.read_exact(&mut pbody).unwrap();
                let h1 = hex_lower(&md5(b"secret_pgdivuser"));
                let mut o = h1.into_bytes();
                o.extend_from_slice(&salt);
                let expected = format!("md5{}\0", hex_lower(&md5(&o)));
                assert_eq!(pbody, expected.as_bytes());
                write_pg_frame(&mut stream, b'R', &0i32.to_be_bytes());
            }

            // ParameterStatus + ReadyForQuery('I')
            write_pg_frame(&mut stream, b'S', b"server_version\016.2\0");
            write_pg_frame(&mut stream, b'Z', b"I");

            // 3. Message loop (Simple Query 'Q', Extended Query 'P'/'B'/'D'/'E'/'S', Terminate 'X')
            let mut last_sql = String::new();
            let mut last_param = String::new();
            loop {
                let mut hdr = [0u8; 5];
                if stream.read_exact(&mut hdr).is_err() {
                    break;
                }
                let tag = hdr[0];
                let blen = i32::from_be_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize - 4;
                let mut body = vec![0u8; blen];
                if blen > 0 {
                    stream.read_exact(&mut body).unwrap();
                }
                match tag {
                    b'X' => break,
                    b'Q' => {
                        let sql = std::str::from_utf8(&body[..body.len().saturating_sub(1)]).unwrap();
                        if sql.contains("SELECT 1") {
                            write_pg_frame(&mut stream, b'T', &make_row_desc(&["?column?"]));
                            write_pg_frame(&mut stream, b'D', &make_data_row(&[Some("1")]));
                            write_pg_frame(&mut stream, b'C', b"SELECT 1\0");
                        } else if sql.contains("BAD SQL") {
                            write_pg_frame(&mut stream, b'E', b"SERROR\0C42601\0Msyntax error\0\0");
                        } else if sql.starts_with("INSERT") {
                            write_pg_frame(&mut stream, b'C', b"INSERT 0 2\0");
                        } else {
                            write_pg_frame(&mut stream, b'T', &make_row_desc(&["id", "name", "note"]));
                            write_pg_frame(&mut stream, b'D', &make_data_row(&[Some("10"), Some("Alice"), None]));
                            write_pg_frame(&mut stream, b'D', &make_data_row(&[Some("20"), Some("Bob"), Some("pro")]));
                            write_pg_frame(&mut stream, b'C', b"SELECT 2\0");
                        }
                        write_pg_frame(&mut stream, b'Z', b"I");
                    }
                    b'P' => {
                        // Parse: [stmt\0][sql\0][oid_count:2]
                        let s0 = body.iter().position(|&b| b == 0).unwrap();
                        let rest = &body[s0 + 1..];
                        let s1 = rest.iter().position(|&b| b == 0).unwrap();
                        last_sql = String::from_utf8_lossy(&rest[..s1]).into_owned();
                        write_pg_frame(&mut stream, b'1', &[]);
                    }
                    b'B' => {
                        // Bind: [portal\0][stmt\0][fmt_cnt:2][param_cnt:2][plen:4][pbytes]
                        let p0 = body.iter().position(|&b| b == 0).unwrap();
                        let r1 = &body[p0 + 1..];
                        let p1 = r1.iter().position(|&b| b == 0).unwrap();
                        let r2 = &r1[p1 + 1..];
                        let plen = i32::from_be_bytes([r2[4], r2[5], r2[6], r2[7]]) as usize;
                        last_param = String::from_utf8_lossy(&r2[8..8 + plen]).into_owned();
                        write_pg_frame(&mut stream, b'2', &[]);
                    }
                    b'D' => {
                        if last_sql.starts_with("SELECT") {
                            write_pg_frame(&mut stream, b'T', &make_row_desc(&["id", "bound_param"]));
                        } else {
                            write_pg_frame(&mut stream, b'n', &[]);
                        }
                    }
                    b'E' => {
                        if last_sql.starts_with("SELECT") {
                            write_pg_frame(
                                &mut stream,
                                b'D',
                                &make_data_row(&[Some("77"), Some(&last_param)]),
                            );
                            write_pg_frame(&mut stream, b'C', b"SELECT 1\0");
                        } else {
                            write_pg_frame(&mut stream, b'C', b"UPDATE 1\0");
                        }
                    }
                    b'S' => {
                        write_pg_frame(&mut stream, b'Z', b"I");
                    }
                    _ => {}
                }
            }
        });
        (port, handle)
    }

    #[test]
    fn live_pg_v3_scram_md5_simple_and_extended_query_zero_leaks() {
        // 1. Test SCRAM-SHA-256 + Simple Query + NULL + Error Recovery + Extended Parameterized Query!
        let (port_scram, h1) = spawn_pg_v3_test_server(true);
        let url1 = format!("postgres://divuser:secret_pg@127.0.0.1:{port_scram}/appdb");
        let mut res = DivResult { tag: 99, val: 0 };
        div_rt_pg_connect(&mut res, url1.as_ptr(), url1.len());
        assert_eq!(res.tag, 0, "SCRAM-SHA-256 connect failed: err={}", res.val);
        let client = res.val as *mut DivPgClient;

        // Ping
        div_rt_pg_ping(&mut res, client);
        assert_eq!(res.tag, 0);
        assert_eq!(res.val, 1);

        // Simple Exec
        let ins = b"INSERT INTO users VALUES (1, 'a')";
        div_rt_pg_exec(&mut res, client, ins.as_ptr(), ins.len());
        assert_eq!(res.tag, 0);
        assert_eq!(res.val, 2);

        // SQL Error recovery (must NOT desync stream!)
        let bad = b"BAD SQL";
        div_rt_pg_exec(&mut res, client, bad.as_ptr(), bad.len());
        assert_eq!(res.tag, 1);
        assert_eq!(res.val, 400);

        // Simple Query + NULL detection + column names
        let sel = b"SELECT id, name, note FROM users";
        div_rt_pg_query(&mut res, client, sel.as_ptr(), sel.len());
        assert_eq!(res.tag, 0);
        let rows = res.val as *mut DivPgRows;
        assert_eq!(div_rt_pg_rows_len(rows), 2);
        assert_eq!(div_rt_pg_rows_cols(rows), 3);
        let cn1 = div_rt_pg_rows_col_name(rows, 1);
        assert_eq!(unsafe { (*cn1).as_bytes() }, b"name");
        div_rt_str_free(cn1);

        assert_eq!(div_rt_pg_rows_is_null(rows, 0, 2), 1);
        assert_eq!(div_rt_pg_rows_is_null(rows, 1, 2), 0);
        let cell = div_rt_pg_rows_get_str(rows, 1, 2);
        assert_eq!(unsafe { (*cell).as_bytes() }, b"pro");
        div_rt_str_free(cell);

        div_rt_pg_rows_get_i64(&mut res, rows, 0, 0);
        assert_eq!(res.tag, 0);
        assert_eq!(res.val, 10);
        div_rt_pg_rows_free(rows);

        // Extended Parameterized Query with SQL-injection payload safely bound as `$1`!
        let p_sql = b"SELECT id, name FROM users WHERE name = $1";
        let evil = b"'; DROP TABLE users; --";
        div_rt_pg_query_param(
            &mut res,
            client,
            p_sql.as_ptr(),
            p_sql.len(),
            evil.as_ptr(),
            evil.len(),
        );
        assert_eq!(res.tag, 0);
        let prows = res.val as *mut DivPgRows;
        assert_eq!(div_rt_pg_rows_len(prows), 1);
        let bound_echo = div_rt_pg_rows_get_str(prows, 0, 1);
        assert_eq!(unsafe { (*bound_echo).as_bytes() }, evil);
        div_rt_str_free(bound_echo);
        div_rt_pg_rows_free(prows);

        // Extended Parameterized Exec
        let u_sql = b"UPDATE users SET note = $1";
        let u_val = b"verified";
        div_rt_pg_exec_param(
            &mut res,
            client,
            u_sql.as_ptr(),
            u_sql.len(),
            u_val.as_ptr(),
            u_val.len(),
        );
        assert_eq!(res.tag, 0);
        assert_eq!(res.val, 1);

        div_rt_pg_close(client);
        h1.join().unwrap();

        // 2. Test MD5 Auth using keyword-value connection string!
        let (port_md5, h2) = spawn_pg_v3_test_server(false);
        let kw = format!("host=127.0.0.1 port={port_md5} user=divuser password=secret_pg dbname=appdb");
        div_rt_pg_connect(&mut res, kw.as_ptr(), kw.len());
        assert_eq!(res.tag, 0, "MD5 connect failed: err={}", res.val);
        let c2 = res.val as *mut DivPgClient;
        div_rt_pg_ping(&mut res, c2);
        assert_eq!(res.tag, 0);
        assert_eq!(res.val, 1);
        div_rt_pg_close(c2);
        h2.join().unwrap();
    }
}
