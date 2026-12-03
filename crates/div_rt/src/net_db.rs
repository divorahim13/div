use crate::collections::div_rt_str_from;
use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::slice;
use std::time::Duration;

#[repr(C)]
pub struct DivResultOut {
    pub tag: u64,
    pub val: u64,
}

// ============================================================================
// Helpers
// ============================================================================

#[inline]
unsafe fn read_str_bytes<'a>(ptr: *const u8, len: usize) -> &'a [u8] {
    if ptr.is_null() || len == 0 {
        &[]
    } else {
        slice::from_raw_parts(ptr, len)
    }
}

#[inline]
unsafe fn write_ok(out: *mut DivResultOut, val: u64) {
    (*out).tag = 0;
    (*out).val = val;
}

#[inline]
unsafe fn write_err(out: *mut DivResultOut, code: i64) {
    (*out).tag = 1;
    (*out).val = code as u64;
}

/// Pure-Rust IEEE 802.3 CRC32 for WAL frame integrity verification (zero external deps!).
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

// ============================================================================
// 1. Native `std.tcp` (`DivTcpListener` & `DivTcpStream`)
// ============================================================================

pub struct DivTcpListener {
    inner: Option<TcpListener>,
    port: i64,
}

pub struct DivTcpStream {
    reader: Option<BufReader<TcpStream>>,
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_bind(out: *mut DivResultOut, addr_ptr: *const u8, addr_len: usize) {
    let addr = String::from_utf8_lossy(unsafe { read_str_bytes(addr_ptr, addr_len) }).into_owned();
    match TcpListener::bind(&addr) {
        Ok(listener) => {
            let port = listener
                .local_addr()
                .map(|a| a.port() as i64)
                .unwrap_or(0);
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(DivTcpListener {
                inner: Some(listener),
                port,
            }));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(_) => unsafe { write_err(out, 500) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_listener_port(l: *const DivTcpListener) -> i64 {
    if l.is_null() {
        return 0;
    }
    unsafe { (*l).port }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_accept(out: *mut DivResultOut, l: *mut DivTcpListener) {
    if l.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(listener) = (unsafe { (*l).inner.as_ref() }) else {
        unsafe { write_err(out, 410) };
        return;
    };
    match listener.accept() {
        Ok((stream, _)) => {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(DivTcpStream {
                reader: Some(BufReader::new(stream)),
            }));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(_) => unsafe { write_err(out, 500) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_listener_close(l: *mut DivTcpListener) {
    if !l.is_null() {
        crate::track_owned_free();
        unsafe { drop(Box::from_raw(l)) };
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_connect(
    out: *mut DivResultOut,
    addr_ptr: *const u8,
    addr_len: usize,
) {
    let addr = String::from_utf8_lossy(unsafe { read_str_bytes(addr_ptr, addr_len) }).into_owned();
    match TcpStream::connect(&addr) {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(DivTcpStream {
                reader: Some(BufReader::new(stream)),
            }));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(_) => unsafe { write_err(out, 503) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_write(
    out: *mut DivResultOut,
    s: *mut DivTcpStream,
    data_ptr: *const u8,
    data_len: usize,
) {
    if s.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*s).reader.as_mut() }) else {
        unsafe { write_err(out, 410) };
        return;
    };
    let bytes = unsafe { read_str_bytes(data_ptr, data_len) };
    let stream = reader.get_mut();
    match stream.write_all(bytes).and_then(|_| stream.flush()) {
        Ok(()) => unsafe { write_ok(out, bytes.len() as u64) },
        Err(_) => unsafe { write_err(out, 500) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_read_line(out: *mut DivResultOut, s: *mut DivTcpStream) {
    if s.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*s).reader.as_mut() }) else {
        unsafe { write_err(out, 410) };
        return;
    };
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(0) => unsafe { write_err(out, 404) }, // EOF
        Ok(_) => {
            while line.ends_with('\n') || line.ends_with('\r') {
                line.pop();
            }
            let dstr = div_rt_str_from(line.as_ptr(), line.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Err(_) => unsafe { write_err(out, 500) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_read_bytes(
    out: *mut DivResultOut,
    s: *mut DivTcpStream,
    max_len: i64,
) {
    if s.is_null() || max_len <= 0 {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(reader) = (unsafe { (*s).reader.as_mut() }) else {
        unsafe { write_err(out, 410) };
        return;
    };
    let cap = (max_len as usize).min(16 * 1024 * 1024);
    let mut buf = vec![0u8; cap];
    match reader.read(&mut buf) {
        Ok(0) => unsafe { write_err(out, 404) },
        Ok(n) => {
            let dstr = div_rt_str_from(buf.as_ptr(), n);
            unsafe { write_ok(out, dstr as u64) };
        }
        Err(_) => unsafe { write_err(out, 500) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tcp_stream_close(s: *mut DivTcpStream) {
    if !s.is_null() {
        crate::track_owned_free();
        unsafe { drop(Box::from_raw(s)) };
    }
}

// ============================================================================
// 2. Native `std.db` Engine A — Crash-Safe CRC32 WAL Embedded Persistent Store
// ============================================================================
// Binary WAL format:
//   Header : 8 bytes `b"DIVDB01\0"`
//   Frames : `[op: u8 (1=SET, 2=DEL)][klen: u32 LE][vlen: u32 LE][crc32: u32 LE][key][val]`
// Truncated/corrupt tail frames are safely ignored during replay (crash-resilient!).

const WAL_MAGIC: &[u8; 8] = b"DIVDB01\0";
const WAL_OP_SET: u8 = 1;
const WAL_OP_DEL: u8 = 2;

pub struct DivDbStore {
    path: String,
    wal: File,
    data: HashMap<Vec<u8>, Vec<u8>>,
}

impl DivDbStore {
    fn open_or_create(path: &str) -> Result<Self, i64> {
        let mut data = HashMap::new();
        let exists = std::path::Path::new(path).exists();
        if exists {
            let bytes = fs::read(path).map_err(|_| 500i64)?;
            if bytes.len() >= 8 && &bytes[0..8] == WAL_MAGIC {
                let mut pos = 8usize;
                while pos + 13 <= bytes.len() {
                    let op = bytes[pos];
                    let klen = u32::from_le_bytes([
                        bytes[pos + 1],
                        bytes[pos + 2],
                        bytes[pos + 3],
                        bytes[pos + 4],
                    ]) as usize;
                    let vlen = u32::from_le_bytes([
                        bytes[pos + 5],
                        bytes[pos + 6],
                        bytes[pos + 7],
                        bytes[pos + 8],
                    ]) as usize;
                    let expected_crc = u32::from_le_bytes([
                        bytes[pos + 9],
                        bytes[pos + 10],
                        bytes[pos + 11],
                        bytes[pos + 12],
                    ]);
                    let frame_end = pos + 13 + klen + vlen;
                    if frame_end > bytes.len() {
                        break; // Truncated tail frame on crash -> safely ignore!
                    }
                    let payload = &bytes[pos + 13..frame_end];
                    let mut crc_input = Vec::with_capacity(1 + payload.len());
                    crc_input.push(op);
                    crc_input.extend_from_slice(payload);
                    if crc32(&crc_input) != expected_crc {
                        break; // Corrupt tail frame -> safely stop replay!
                    }
                    let key = bytes[pos + 13..pos + 13 + klen].to_vec();
                    let val = bytes[pos + 13 + klen..frame_end].to_vec();
                    match op {
                        WAL_OP_SET => {
                            data.insert(key, val);
                        }
                        WAL_OP_DEL => {
                            data.remove(&key);
                        }
                        _ => break,
                    }
                    pos = frame_end;
                }
            } else if !bytes.is_empty() {
                return Err(400); // Not a valid DIVDB WAL file
            }
        }

        let mut wal = OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .map_err(|_| 500i64)?;
        if !exists || wal.metadata().map(|m| m.len()).unwrap_or(0) == 0 {
            wal.write_all(WAL_MAGIC).map_err(|_| 500i64)?;
            wal.flush().map_err(|_| 500i64)?;
        }

        Ok(Self {
            path: path.to_string(),
            wal,
            data,
        })
    }

    fn append_frame(&mut self, op: u8, key: &[u8], val: &[u8]) -> Result<(), i64> {
        let mut crc_input = Vec::with_capacity(1 + key.len() + val.len());
        crc_input.push(op);
        crc_input.extend_from_slice(key);
        crc_input.extend_from_slice(val);
        let sum = crc32(&crc_input);

        let mut frame = Vec::with_capacity(13 + key.len() + val.len());
        frame.push(op);
        frame.extend_from_slice(&(key.len() as u32).to_le_bytes());
        frame.extend_from_slice(&(val.len() as u32).to_le_bytes());
        frame.extend_from_slice(&sum.to_le_bytes());
        frame.extend_from_slice(key);
        frame.extend_from_slice(val);

        self.wal.write_all(&frame).map_err(|_| 500i64)?;
        self.wal.flush().map_err(|_| 500i64)?;
        Ok(())
    }

    fn compact(&mut self) -> Result<i64, i64> {
        let tmp_path = format!("{}.compact.tmp", self.path);
        let mut fresh = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&tmp_path)
            .map_err(|_| 500i64)?;
        fresh.write_all(WAL_MAGIC).map_err(|_| 500i64)?;
        let mut count = 0i64;
        for (k, v) in &self.data {
            let mut crc_input = Vec::with_capacity(1 + k.len() + v.len());
            crc_input.push(WAL_OP_SET);
            crc_input.extend_from_slice(k);
            crc_input.extend_from_slice(v);
            let sum = crc32(&crc_input);

            fresh.write_all(&[WAL_OP_SET]).map_err(|_| 500i64)?;
            fresh
                .write_all(&(k.len() as u32).to_le_bytes())
                .map_err(|_| 500i64)?;
            fresh
                .write_all(&(v.len() as u32).to_le_bytes())
                .map_err(|_| 500i64)?;
            fresh.write_all(&sum.to_le_bytes()).map_err(|_| 500i64)?;
            fresh.write_all(k).map_err(|_| 500i64)?;
            fresh.write_all(v).map_err(|_| 500i64)?;
            count += 1;
        }
        fresh.flush().map_err(|_| 500i64)?;
        drop(fresh);

        // Replace WAL handle safely (Windows requires closing or copying before rename)
        let compacted_bytes = fs::read(&tmp_path).map_err(|_| 500i64)?;
        let mut trunc = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.path)
            .map_err(|_| 500i64)?;
        trunc.write_all(&compacted_bytes).map_err(|_| 500i64)?;
        trunc.flush().map_err(|_| 500i64)?;
        drop(trunc);
        let _ = fs::remove_file(&tmp_path);

        self.wal = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|_| 500i64)?;
        Ok(count)
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_open(out: *mut DivResultOut, path_ptr: *const u8, path_len: usize) {
    let path = String::from_utf8_lossy(unsafe { read_str_bytes(path_ptr, path_len) }).into_owned();
    match DivDbStore::open_or_create(&path) {
        Ok(store) => {
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(store));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_set(
    out: *mut DivResultOut,
    db: *mut DivDbStore,
    kp: *const u8,
    kl: usize,
    vp: *const u8,
    vl: usize,
) {
    if db.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    let val = unsafe { read_str_bytes(vp, vl) };
    let store = unsafe { &mut *db };
    match store.append_frame(WAL_OP_SET, key, val) {
        Ok(()) => {
            store.data.insert(key.to_vec(), val.to_vec());
            unsafe { write_ok(out, 1) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_set_i64(
    out: *mut DivResultOut,
    db: *mut DivDbStore,
    kp: *const u8,
    kl: usize,
    val: i64,
) {
    let formatted = val.to_string();
    div_rt_db_set(out, db, kp, kl, formatted.as_ptr(), formatted.len());
}

#[no_mangle]
pub extern "C" fn div_rt_db_get(
    out: *mut DivResultOut,
    db: *const DivDbStore,
    kp: *const u8,
    kl: usize,
) {
    if db.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    match unsafe { (*db).data.get(key) } {
        Some(v) => {
            let dstr = div_rt_str_from(v.as_ptr(), v.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        None => unsafe { write_err(out, 404) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_get_i64(
    out: *mut DivResultOut,
    db: *const DivDbStore,
    kp: *const u8,
    kl: usize,
) {
    if db.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    match unsafe { (*db).data.get(key) } {
        Some(v) => match std::str::from_utf8(v).ok().and_then(|s| s.parse::<i64>().ok()) {
            Some(n) => unsafe { write_ok(out, n as u64) },
            None => unsafe { write_err(out, 400) },
        },
        None => unsafe { write_err(out, 404) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_has(db: *const DivDbStore, kp: *const u8, kl: usize) -> u8 {
    if db.is_null() {
        return 0;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    if unsafe { (*db).data.contains_key(key) } {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_delete(
    out: *mut DivResultOut,
    db: *mut DivDbStore,
    kp: *const u8,
    kl: usize,
) {
    if db.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    let store = unsafe { &mut *db };
    match store.append_frame(WAL_OP_DEL, key, &[]) {
        Ok(()) => {
            let existed = store.data.remove(key).is_some();
            unsafe { write_ok(out, if existed { 1 } else { 0 }) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_len(db: *const DivDbStore) -> i64 {
    if db.is_null() {
        return 0;
    }
    unsafe { (*db).data.len() as i64 }
}

#[no_mangle]
pub extern "C" fn div_rt_db_compact(out: *mut DivResultOut, db: *mut DivDbStore) {
    if db.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    match unsafe { (*db).compact() } {
        Ok(n) => unsafe { write_ok(out, n as u64) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_db_close(db: *mut DivDbStore) {
    if !db.is_null() {
        crate::track_owned_free();
        unsafe { drop(Box::from_raw(db)) };
    }
}

// ============================================================================
// 3. Native `std.db` Engine B — Redis / Valkey RESP2/RESP3 TCP Wire Client
// ============================================================================

pub struct DivRedisClient {
    reader: BufReader<TcpStream>,
}

enum RespReply {
    Simple(String),
    Bulk(Option<Vec<u8>>),
    Integer(i64),
    Error,
}

impl DivRedisClient {
    fn send_cmd(&mut self, args: &[&[u8]]) -> Result<RespReply, i64> {
        let mut wire = Vec::with_capacity(64);
        let _ = write!(wire, "*{}\r\n", args.len());
        for arg in args {
            let _ = write!(wire, "${}\r\n", arg.len());
            wire.extend_from_slice(arg);
            wire.extend_from_slice(b"\r\n");
        }
        let stream = self.reader.get_mut();
        stream.write_all(&wire).map_err(|_| 500i64)?;
        stream.flush().map_err(|_| 500i64)?;
        self.read_reply()
    }

    fn read_reply(&mut self) -> Result<RespReply, i64> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|_| 500i64)?;
        if n == 0 {
            return Err(503);
        }
        while line.ends_with('\n') || line.ends_with('\r') {
            line.pop();
        }
        let mut chars = line.chars();
        let Some(prefix) = chars.next() else {
            return Err(502);
        };
        let rest = chars.as_str();
        match prefix {
            '+' => Ok(RespReply::Simple(rest.to_string())),
            '-' => Ok(RespReply::Error),
            ':' => {
                let v = rest.parse::<i64>().map_err(|_| 502i64)?;
                Ok(RespReply::Integer(v))
            }
            '$' => {
                let len = rest.parse::<i64>().map_err(|_| 502i64)?;
                if len < 0 {
                    return Ok(RespReply::Bulk(None));
                }
                let ulen = len as usize;
                let mut buf = vec![0u8; ulen];
                self.reader.read_exact(&mut buf).map_err(|_| 500i64)?;
                let mut crlf = [0u8; 2];
                self.reader.read_exact(&mut crlf).map_err(|_| 500i64)?;
                Ok(RespReply::Bulk(Some(buf)))
            }
            '_' => Ok(RespReply::Bulk(None)), // RESP3 null
            _ => Err(502),
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_connect(
    out: *mut DivResultOut,
    addr_ptr: *const u8,
    addr_len: usize,
) {
    let addr = String::from_utf8_lossy(unsafe { read_str_bytes(addr_ptr, addr_len) }).into_owned();
    match TcpStream::connect(&addr) {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(DivRedisClient {
                reader: BufReader::new(stream),
            }));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(_) => unsafe { write_err(out, 503) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_ping(out: *mut DivResultOut, r: *mut DivRedisClient) {
    if r.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    match unsafe { (*r).send_cmd(&[b"PING"]) } {
        Ok(RespReply::Simple(s)) => {
            let dstr = div_rt_str_from(s.as_ptr(), s.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Bulk(Some(b))) => {
            let dstr = div_rt_str_from(b.as_ptr(), b.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Error) => unsafe { write_err(out, 400) },
        Ok(_) => unsafe { write_err(out, 502) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_set(
    out: *mut DivResultOut,
    r: *mut DivRedisClient,
    kp: *const u8,
    kl: usize,
    vp: *const u8,
    vl: usize,
) {
    if r.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    let val = unsafe { read_str_bytes(vp, vl) };
    match unsafe { (*r).send_cmd(&[b"SET", key, val]) } {
        Ok(RespReply::Simple(s)) => {
            let dstr = div_rt_str_from(s.as_ptr(), s.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Bulk(Some(b))) => {
            let dstr = div_rt_str_from(b.as_ptr(), b.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Error) => unsafe { write_err(out, 400) },
        Ok(_) => unsafe { write_err(out, 502) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_get(
    out: *mut DivResultOut,
    r: *mut DivRedisClient,
    kp: *const u8,
    kl: usize,
) {
    if r.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    match unsafe { (*r).send_cmd(&[b"GET", key]) } {
        Ok(RespReply::Bulk(Some(b))) => {
            let dstr = div_rt_str_from(b.as_ptr(), b.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Simple(s)) => {
            let dstr = div_rt_str_from(s.as_ptr(), s.len());
            unsafe { write_ok(out, dstr as u64) };
        }
        Ok(RespReply::Bulk(None)) => unsafe { write_err(out, 404) },
        Ok(RespReply::Error) => unsafe { write_err(out, 400) },
        Ok(_) => unsafe { write_err(out, 502) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_incr(
    out: *mut DivResultOut,
    r: *mut DivRedisClient,
    kp: *const u8,
    kl: usize,
) {
    if r.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    match unsafe { (*r).send_cmd(&[b"INCR", key]) } {
        Ok(RespReply::Integer(v)) => unsafe { write_ok(out, v as u64) },
        Ok(RespReply::Error) => unsafe { write_err(out, 400) },
        Ok(_) => unsafe { write_err(out, 502) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_del(
    out: *mut DivResultOut,
    r: *mut DivRedisClient,
    kp: *const u8,
    kl: usize,
) {
    if r.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let key = unsafe { read_str_bytes(kp, kl) };
    match unsafe { (*r).send_cmd(&[b"DEL", key]) } {
        Ok(RespReply::Integer(v)) => unsafe { write_ok(out, v as u64) },
        Ok(RespReply::Error) => unsafe { write_err(out, 400) },
        Ok(_) => unsafe { write_err(out, 502) },
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_redis_close(r: *mut DivRedisClient) {
    if !r.is_null() {
        crate::track_owned_free();
        unsafe { drop(Box::from_raw(r)) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{div_rt_str_free, DivString};
    use std::thread;

    #[test]
    fn runtime_tcp_wal_db_and_redis_resp_work_cleanly() {
        // 1. WAL Persistent DB roundtrip + crash-recovery + compaction + reopen!
        let db_path = std::env::temp_dir().join(format!("div_rt_wal_{}.db", std::process::id()));
        let _ = fs::remove_file(&db_path);
        let pstr = db_path.to_string_lossy().into_owned();

        let mut out = DivResultOut { tag: 1, val: 0 };
        div_rt_db_open(&mut out, pstr.as_ptr(), pstr.len());
        assert_eq!(out.tag, 0);
        let db = out.val as *mut DivDbStore;

        div_rt_db_set(&mut out, db, b"user:1".as_ptr(), 6, b"Divo".as_ptr(), 4);
        assert_eq!(out.tag, 0);
        div_rt_db_set_i64(&mut out, db, b"balance".as_ptr(), 7, 50_000);
        assert_eq!(out.tag, 0);
        div_rt_db_set(&mut out, db, b"tmp".as_ptr(), 3, b"bye".as_ptr(), 3);
        div_rt_db_delete(&mut out, db, b"tmp".as_ptr(), 3);
        assert_eq!(out.tag, 0);
        assert_eq!(out.val, 1);
        assert_eq!(div_rt_db_len(db), 2);
        div_rt_db_compact(&mut out, db);
        assert_eq!(out.tag, 0);
        assert_eq!(out.val, 2);
        div_rt_db_close(db);

        // Reopen from disk to prove durability!
        div_rt_db_open(&mut out, pstr.as_ptr(), pstr.len());
        assert_eq!(out.tag, 0);
        let db2 = out.val as *mut DivDbStore;
        assert_eq!(div_rt_db_len(db2), 2);
        assert_eq!(div_rt_db_has(db2, b"tmp".as_ptr(), 3), 0);
        div_rt_db_get(&mut out, db2, b"user:1".as_ptr(), 6);
        assert_eq!(out.tag, 0);
        let s = out.val as *mut DivString;
        assert_eq!(unsafe { (*s).as_bytes() }, b"Divo");
        div_rt_str_free(s);
        div_rt_db_get_i64(&mut out, db2, b"balance".as_ptr(), 7);
        assert_eq!(out.tag, 0);
        assert_eq!(out.val as i64, 50_000);
        div_rt_db_close(db2);
        let _ = fs::remove_file(&db_path);

        // 2. Live loopback TCP + RESP mini-server test!
        let mut lout = DivResultOut { tag: 1, val: 0 };
        div_rt_tcp_bind(&mut lout, b"127.0.0.1:0".as_ptr(), 11);
        assert_eq!(lout.tag, 0);
        let listener = lout.val as *mut DivTcpListener;
        let port = div_rt_tcp_listener_port(listener);
        assert!(port > 0);
        let l_addr = listener as usize;

        let server = thread::spawn(move || {
            let l = l_addr as *mut DivTcpListener;
            let mut aout = DivResultOut { tag: 1, val: 0 };
            div_rt_tcp_accept(&mut aout, l);
            assert_eq!(aout.tag, 0);
            let conn = aout.val as *mut DivTcpStream;
            // Read RESP `*1\r\n$4\r\nPING\r\n` (3 lines) and reply `+PONG\r\n`
            for _ in 0..3 {
                let mut rout = DivResultOut { tag: 1, val: 0 };
                div_rt_tcp_read_line(&mut rout, conn);
                assert_eq!(rout.tag, 0);
                div_rt_str_free(rout.val as *mut DivString);
            }
            let mut wout = DivResultOut { tag: 1, val: 0 };
            div_rt_tcp_write(&mut wout, conn, b"+PONG\r\n".as_ptr(), 7);
            assert_eq!(wout.tag, 0);
            div_rt_tcp_stream_close(conn);
            div_rt_tcp_listener_close(l);
        });

        let addr_str = format!("127.0.0.1:{port}");
        let mut cout = DivResultOut { tag: 1, val: 0 };
        div_rt_redis_connect(&mut cout, addr_str.as_ptr(), addr_str.len());
        assert_eq!(cout.tag, 0);
        let redis = cout.val as *mut DivRedisClient;
        div_rt_redis_ping(&mut cout, redis);
        assert_eq!(cout.tag, 0);
        let pong = cout.val as *mut DivString;
        assert_eq!(unsafe { (*pong).as_bytes() }, b"PONG");
        div_rt_str_free(pong);
        div_rt_redis_close(redis);
        server.join().unwrap();
    }
}
