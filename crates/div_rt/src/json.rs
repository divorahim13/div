use crate::collections::{div_rt_str_from, DivString};
use crate::{track_owned_alloc, track_owned_free};
use std::fmt::Write as _;
use std::slice;

/// Heap-owned JSON DOM node tracked by DIV's deterministic RAII allocation tracker.
#[derive(Clone, Debug, PartialEq)]
pub enum JsonNode {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<JsonNode>),
    /// Insertion-ordered object fields for deterministic serialization & snapshots.
    Object(Vec<(String, JsonNode)>),
}

pub struct DivJsonValue {
    pub(crate) node: JsonNode,
}

impl DivJsonValue {
    pub(crate) fn into_raw(node: JsonNode) -> *mut DivJsonValue {
        track_owned_alloc();
        Box::into_raw(Box::new(DivJsonValue { node }))
    }

    pub(crate) fn stringify_to_string(&self) -> String {
        let mut out = String::new();
        write_json(&self.node, &mut out);
        out
    }
}

unsafe fn bytes_to_str<'a>(ptr: *const u8, len: usize) -> &'a str {
    if ptr.is_null() || len == 0 {
        return "";
    }
    let bytes = slice::from_raw_parts(ptr, len);
    std::str::from_utf8(bytes).unwrap_or("")
}

unsafe fn write_result(out: *mut u64, tag: u64, payload: u64) {
    if !out.is_null() {
        *out = tag;
        *out.add(1) = payload;
    }
}

// ============================================================================
// RFC 8259 Zero-Dependency Recursive-Descent JSON Parser (Depth-Guarded)
// ============================================================================

const MAX_JSON_DEPTH: usize = 128;

struct Parser<'a> {
    src: &'a [u8],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            src: input.as_bytes(),
            pos: 0,
            depth: 0,
        }
    }

    fn skip_ws(&mut self) {
        while self.pos < self.src.len() {
            match self.src[self.pos] {
                b' ' | b'\t' | b'\r' | b'\n' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn peek(&self) -> Option<u8> {
        self.src.get(self.pos).copied()
    }

    fn parse_root(&mut self) -> Result<JsonNode, i64> {
        self.skip_ws();
        let val = self.parse_value()?;
        self.skip_ws();
        if self.pos != self.src.len() {
            return Err(400);
        }
        Ok(val)
    }

    fn parse_value(&mut self) -> Result<JsonNode, i64> {
        self.skip_ws();
        let Some(b) = self.peek() else {
            return Err(400);
        };
        match b {
            b'{' => self.parse_object(),
            b'[' => self.parse_array(),
            b'"' => self.parse_string().map(JsonNode::Str),
            b't' => self.parse_literal(b"true", JsonNode::Bool(true)),
            b'f' => self.parse_literal(b"false", JsonNode::Bool(false)),
            b'n' => self.parse_literal(b"null", JsonNode::Null),
            b'-' | b'0'..=b'9' => self.parse_number(),
            _ => Err(400),
        }
    }

    fn parse_literal(&mut self, expected: &[u8], node: JsonNode) -> Result<JsonNode, i64> {
        if self.src[self.pos..].starts_with(expected) {
            self.pos += expected.len();
            Ok(node)
        } else {
            Err(400)
        }
    }

    fn parse_object(&mut self) -> Result<JsonNode, i64> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(400);
        }
        self.depth += 1;
        self.pos += 1; // skip '{'
        self.skip_ws();
        let mut fields: Vec<(String, JsonNode)> = Vec::new();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonNode::Object(fields));
        }
        loop {
            self.skip_ws();
            if self.peek() != Some(b'"') {
                self.depth -= 1;
                return Err(400);
            }
            let key = self.parse_string()?;
            self.skip_ws();
            if self.peek() != Some(b':') {
                self.depth -= 1;
                return Err(400);
            }
            self.pos += 1;
            let val = self.parse_value()?;
            // Duplicate keys overwrite in-place to stay deterministic
            if let Some(existing) = fields.iter_mut().find(|(k, _)| *k == key) {
                existing.1 = val;
            } else {
                fields.push((key, val));
            }
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b'}') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonNode::Object(fields));
                }
                _ => {
                    self.depth -= 1;
                    return Err(400);
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<JsonNode, i64> {
        if self.depth >= MAX_JSON_DEPTH {
            return Err(400);
        }
        self.depth += 1;
        self.pos += 1; // skip '['
        self.skip_ws();
        let mut items = Vec::new();
        if self.peek() == Some(b']') {
            self.pos += 1;
            self.depth -= 1;
            return Ok(JsonNode::Array(items));
        }
        loop {
            let val = self.parse_value()?;
            items.push(val);
            self.skip_ws();
            match self.peek() {
                Some(b',') => {
                    self.pos += 1;
                }
                Some(b']') => {
                    self.pos += 1;
                    self.depth -= 1;
                    return Ok(JsonNode::Array(items));
                }
                _ => {
                    self.depth -= 1;
                    return Err(400);
                }
            }
        }
    }

    fn parse_string(&mut self) -> Result<String, i64> {
        self.pos += 1; // skip opening '"'
        let mut out = String::new();
        let mut chunk_start = self.pos;
        while self.pos < self.src.len() {
            let b = self.src[self.pos];
            if b == b'"' {
                let tail = std::str::from_utf8(&self.src[chunk_start..self.pos]).map_err(|_| 400)?;
                out.push_str(tail);
                self.pos += 1;
                return Ok(out);
            }
            if b < 0x20 {
                // Unescaped control character forbidden by RFC 8259
                return Err(400);
            }
            if b == b'\\' {
                let seg = std::str::from_utf8(&self.src[chunk_start..self.pos]).map_err(|_| 400)?;
                out.push_str(seg);
                self.pos += 1;
                if self.pos >= self.src.len() {
                    return Err(400);
                }
                let esc = self.src[self.pos];
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{0008}'),
                    b'f' => out.push('\u{000C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let code = self.parse_hex4()?;
                        if (0xD800..=0xDBFF).contains(&code) {
                            // UTF-16 high surrogate: expect `\uXXXX` low surrogate
                            if self.pos + 2 > self.src.len()
                                || self.src[self.pos] != b'\\'
                                || self.src[self.pos + 1] != b'u'
                            {
                                return Err(400);
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return Err(400);
                            }
                            let cp = 0x10000
                                + (((code as u32 - 0xD800) << 10) | (low as u32 - 0xDC00));
                            let ch = char::from_u32(cp).ok_or(400)?;
                            out.push(ch);
                        } else {
                            let ch = char::from_u32(code as u32).ok_or(400)?;
                            out.push(ch);
                        }
                    }
                    _ => return Err(400),
                }
                chunk_start = self.pos;
            } else {
                self.pos += 1;
            }
        }
        Err(400)
    }

    fn parse_hex4(&mut self) -> Result<u16, i64> {
        if self.pos + 4 > self.src.len() {
            return Err(400);
        }
        let hex = std::str::from_utf8(&self.src[self.pos..self.pos + 4]).map_err(|_| 400)?;
        self.pos += 4;
        u16::from_str_radix(hex, 16).map_err(|_| 400)
    }

    fn parse_number(&mut self) -> Result<JsonNode, i64> {
        let start = self.pos;
        if self.peek() == Some(b'-') {
            self.pos += 1;
        }
        match self.peek() {
            Some(b'0') => {
                self.pos += 1;
            }
            Some(b'1'..=b'9') => {
                self.pos += 1;
                while matches!(self.peek(), Some(b'0'..=b'9')) {
                    self.pos += 1;
                }
            }
            _ => return Err(400),
        }
        let mut is_float = false;
        if self.peek() == Some(b'.') {
            is_float = true;
            self.pos += 1;
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(400);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            is_float = true;
            self.pos += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.pos += 1;
            }
            if !matches!(self.peek(), Some(b'0'..=b'9')) {
                return Err(400);
            }
            while matches!(self.peek(), Some(b'0'..=b'9')) {
                self.pos += 1;
            }
        }
        let raw = std::str::from_utf8(&self.src[start..self.pos]).map_err(|_| 400)?;
        if !is_float {
            if let Ok(n) = raw.parse::<i64>() {
                return Ok(JsonNode::Int(n));
            }
        }
        let f = raw.parse::<f64>().map_err(|_| 400)?;
        if !f.is_finite() {
            return Err(400);
        }
        Ok(JsonNode::Float(f))
    }
}

pub(crate) fn parse_json_str(input: &str) -> Result<JsonNode, i64> {
    Parser::new(input).parse_root()
}

// ============================================================================
// RFC 8259 JSON Serializer
// ============================================================================

fn write_escaped_str(s: &str, out: &mut String) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{0008}' => out.push_str("\\b"),
            '\u{000C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn write_json(node: &JsonNode, out: &mut String) {
    match node {
        JsonNode::Null => out.push_str("null"),
        JsonNode::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        JsonNode::Int(n) => {
            let _ = write!(out, "{n}");
        }
        JsonNode::Float(f) => {
            if f.is_finite() {
                let _ = write!(out, "{f}");
            } else {
                out.push_str("null");
            }
        }
        JsonNode::Str(s) => write_escaped_str(s, out),
        JsonNode::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_json(item, out);
            }
            out.push(']');
        }
        JsonNode::Object(fields) => {
            out.push('{');
            for (i, (k, v)) in fields.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_escaped_str(k, out);
                out.push(':');
                write_json(v, out);
            }
            out.push('}');
        }
    }
}

fn object_lookup<'a>(val: *const DivJsonValue, key: &str) -> Result<&'a JsonNode, u64> {
    if val.is_null() {
        return Err(400);
    }
    let v = unsafe { &*val };
    match &v.node {
        JsonNode::Object(fields) => fields
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, node)| node)
            .ok_or(404),
        _ => Err(400),
    }
}

fn object_set(val: *mut DivJsonValue, key: &str, new_node: JsonNode) {
    if val.is_null() {
        return;
    }
    let v = unsafe { &mut *val };
    if let JsonNode::Object(fields) = &mut v.node {
        if let Some(existing) = fields.iter_mut().find(|(k, _)| k == key) {
            existing.1 = new_node;
        } else {
            fields.push((key.to_string(), new_node));
        }
    }
}

fn array_push(val: *mut DivJsonValue, new_node: JsonNode) {
    if val.is_null() {
        return;
    }
    let v = unsafe { &mut *val };
    if let JsonNode::Array(items) = &mut v.node {
        items.push(new_node);
    }
}

// ============================================================================
// C-ABI Exports Linked Directly Into DIV Native Code (`std.json`)
// ============================================================================

#[no_mangle]
pub extern "C" fn div_rt_json_parse(out_res: *mut u64, ptr: *const u8, len: usize) {
    let text = unsafe { bytes_to_str(ptr, len) };
    match parse_json_str(text) {
        Ok(node) => {
            let handle = DivJsonValue::into_raw(node);
            unsafe { write_result(out_res, 0, handle as u64) };
        }
        Err(code) => unsafe { write_result(out_res, 1, code as u64) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_object() -> *mut DivJsonValue {
    DivJsonValue::into_raw(JsonNode::Object(Vec::new()))
}

#[no_mangle]
pub extern "C" fn div_rt_json_array() -> *mut DivJsonValue {
    DivJsonValue::into_raw(JsonNode::Array(Vec::new()))
}

#[no_mangle]
pub extern "C" fn div_rt_json_free(val: *mut DivJsonValue) {
    if !val.is_null() {
        track_owned_free();
        unsafe {
            let _ = Box::from_raw(val);
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_len(val: *const DivJsonValue) -> i64 {
    if val.is_null() {
        return 0;
    }
    match unsafe { &(*val).node } {
        JsonNode::Object(f) => f.len() as i64,
        JsonNode::Array(a) => a.len() as i64,
        JsonNode::Str(s) => s.len() as i64,
        _ => 0,
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_is_null(val: *const DivJsonValue) -> u8 {
    if val.is_null() {
        return 1;
    }
    if matches!(unsafe { &(*val).node }, JsonNode::Null) {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_has(
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) -> u8 {
    let key = unsafe { bytes_to_str(kptr, klen) };
    if object_lookup(val, key).is_ok() { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn div_rt_json_get(
    out_res: *mut u64,
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    match object_lookup(val, key) {
        Ok(node) => {
            let handle = DivJsonValue::into_raw(node.clone());
            unsafe { write_result(out_res, 0, handle as u64) };
        }
        Err(code) => unsafe { write_result(out_res, 1, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_get_str(
    out_res: *mut u64,
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    match object_lookup(val, key) {
        Ok(JsonNode::Str(s)) => {
            let handle = div_rt_str_from(s.as_ptr(), s.len());
            unsafe { write_result(out_res, 0, handle as u64) };
        }
        Ok(_) => unsafe { write_result(out_res, 1, 400) },
        Err(code) => unsafe { write_result(out_res, 1, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_get_i64(
    out_res: *mut u64,
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    match object_lookup(val, key) {
        Ok(JsonNode::Int(n)) => unsafe { write_result(out_res, 0, *n as u64) },
        Ok(JsonNode::Float(f)) if f.fract() == 0.0 => {
            unsafe { write_result(out_res, 0, (*f as i64) as u64) }
        }
        Ok(_) => unsafe { write_result(out_res, 1, 400) },
        Err(code) => unsafe { write_result(out_res, 1, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_get_f64(
    out_res: *mut u64,
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    match object_lookup(val, key) {
        Ok(JsonNode::Float(f)) => unsafe { write_result(out_res, 0, f.to_bits()) },
        Ok(JsonNode::Int(n)) => unsafe { write_result(out_res, 0, (*n as f64).to_bits()) },
        Ok(_) => unsafe { write_result(out_res, 1, 400) },
        Err(code) => unsafe { write_result(out_res, 1, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_get_bool(
    out_res: *mut u64,
    val: *const DivJsonValue,
    kptr: *const u8,
    klen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    match object_lookup(val, key) {
        Ok(JsonNode::Bool(b)) => unsafe { write_result(out_res, 0, if *b { 1 } else { 0 }) },
        Ok(_) => unsafe { write_result(out_res, 1, 400) },
        Err(code) => unsafe { write_result(out_res, 1, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_at(out_res: *mut u64, val: *const DivJsonValue, idx: i64) {
    if val.is_null() || idx < 0 {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Array(items) => match items.get(idx as usize) {
            Some(node) => {
                let handle = DivJsonValue::into_raw(node.clone());
                unsafe { write_result(out_res, 0, handle as u64) };
            }
            None => unsafe { write_result(out_res, 1, 404) },
        },
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_at_i64(out_res: *mut u64, val: *const DivJsonValue, idx: i64) {
    if val.is_null() || idx < 0 {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Array(items) => match items.get(idx as usize) {
            Some(JsonNode::Int(n)) => unsafe { write_result(out_res, 0, *n as u64) },
            Some(JsonNode::Float(f)) if f.fract() == 0.0 => {
                unsafe { write_result(out_res, 0, (*f as i64) as u64) }
            }
            Some(_) => unsafe { write_result(out_res, 1, 400) },
            None => unsafe { write_result(out_res, 1, 404) },
        },
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_at_str(out_res: *mut u64, val: *const DivJsonValue, idx: i64) {
    if val.is_null() || idx < 0 {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Array(items) => match items.get(idx as usize) {
            Some(JsonNode::Str(s)) => {
                let handle = div_rt_str_from(s.as_ptr(), s.len());
                unsafe { write_result(out_res, 0, handle as u64) };
            }
            Some(_) => unsafe { write_result(out_res, 1, 400) },
            None => unsafe { write_result(out_res, 1, 404) },
        },
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_as_str(out_res: *mut u64, val: *const DivJsonValue) {
    if val.is_null() {
        unsafe { write_result(out_res, 1, 400) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Str(s) => {
            let handle = div_rt_str_from(s.as_ptr(), s.len());
            unsafe { write_result(out_res, 0, handle as u64) };
        }
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_as_i64(out_res: *mut u64, val: *const DivJsonValue) {
    if val.is_null() {
        unsafe { write_result(out_res, 1, 400) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Int(n) => unsafe { write_result(out_res, 0, *n as u64) },
        JsonNode::Float(f) if f.fract() == 0.0 => {
            unsafe { write_result(out_res, 0, (*f as i64) as u64) }
        }
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_as_f64(out_res: *mut u64, val: *const DivJsonValue) {
    if val.is_null() {
        unsafe { write_result(out_res, 1, 400) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Float(f) => unsafe { write_result(out_res, 0, f.to_bits()) },
        JsonNode::Int(n) => unsafe { write_result(out_res, 0, (*n as f64).to_bits()) },
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_as_bool(out_res: *mut u64, val: *const DivJsonValue) {
    if val.is_null() {
        unsafe { write_result(out_res, 1, 400) };
        return;
    }
    match unsafe { &(*val).node } {
        JsonNode::Bool(b) => unsafe { write_result(out_res, 0, if *b { 1 } else { 0 }) },
        _ => unsafe { write_result(out_res, 1, 400) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_str(
    val: *mut DivJsonValue,
    kptr: *const u8,
    klen: usize,
    vptr: *const u8,
    vlen: usize,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    let v = unsafe { bytes_to_str(vptr, vlen) };
    object_set(val, key, JsonNode::Str(v.to_string()));
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_i64(
    val: *mut DivJsonValue,
    kptr: *const u8,
    klen: usize,
    v: i64,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    object_set(val, key, JsonNode::Int(v));
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_f64(
    val: *mut DivJsonValue,
    kptr: *const u8,
    klen: usize,
    v: f64,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    object_set(val, key, JsonNode::Float(v));
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_bool(
    val: *mut DivJsonValue,
    kptr: *const u8,
    klen: usize,
    v: u8,
) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    object_set(val, key, JsonNode::Bool(v != 0));
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_null(val: *mut DivJsonValue, kptr: *const u8, klen: usize) {
    let key = unsafe { bytes_to_str(kptr, klen) };
    object_set(val, key, JsonNode::Null);
}

#[no_mangle]
pub extern "C" fn div_rt_json_set_val(
    val: *mut DivJsonValue,
    kptr: *const u8,
    klen: usize,
    child: *const DivJsonValue,
) {
    if child.is_null() {
        return;
    }
    let key = unsafe { bytes_to_str(kptr, klen) };
    let cloned = unsafe { (*child).node.clone() };
    object_set(val, key, cloned);
}

#[no_mangle]
pub extern "C" fn div_rt_json_push_str(val: *mut DivJsonValue, vptr: *const u8, vlen: usize) {
    let v = unsafe { bytes_to_str(vptr, vlen) };
    array_push(val, JsonNode::Str(v.to_string()));
}

#[no_mangle]
pub extern "C" fn div_rt_json_push_i64(val: *mut DivJsonValue, v: i64) {
    array_push(val, JsonNode::Int(v));
}

#[no_mangle]
pub extern "C" fn div_rt_json_push_f64(val: *mut DivJsonValue, v: f64) {
    array_push(val, JsonNode::Float(v));
}

#[no_mangle]
pub extern "C" fn div_rt_json_push_bool(val: *mut DivJsonValue, v: u8) {
    array_push(val, JsonNode::Bool(v != 0));
}

#[no_mangle]
pub extern "C" fn div_rt_json_push_val(val: *mut DivJsonValue, child: *const DivJsonValue) {
    if child.is_null() {
        return;
    }
    let cloned = unsafe { (*child).node.clone() };
    array_push(val, cloned);
}

#[no_mangle]
pub extern "C" fn div_rt_json_stringify(val: *const DivJsonValue) -> *mut DivString {
    if val.is_null() {
        return div_rt_str_from(b"null".as_ptr(), 4);
    }
    let text = unsafe { (*val).stringify_to_string() };
    div_rt_str_from(text.as_ptr(), text.len())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{div_rt_str_equals, div_rt_str_free};

    #[test]
    fn runtime_json_parse_build_nested_escapes_and_reject_invalid() {
        let raw = r#"{"name":"Divo \"Pro\"\n","score":99,"rate":2.5,"ok":true,"meta":{"tags":["fast","safe"]},"nil":null}"#;
        let mut res = [0u64; 2];
        div_rt_json_parse(res.as_mut_ptr(), raw.as_ptr(), raw.len());
        assert_eq!(res[0], 0);
        let doc = res[1] as *mut DivJsonValue;
        assert_eq!(div_rt_json_len(doc), 6);
        assert_eq!(div_rt_json_has(doc, b"name".as_ptr(), 4), 1);
        assert_eq!(div_rt_json_has(doc, b"nope".as_ptr(), 4), 0);

        div_rt_json_get_str(res.as_mut_ptr(), doc, b"name".as_ptr(), 4);
        assert_eq!(res[0], 0);
        let name_s = res[1] as *mut DivString;
        assert_eq!(div_rt_str_equals(name_s, b"Divo \"Pro\"\n".as_ptr(), 11), 1);
        div_rt_str_free(name_s);

        div_rt_json_get_i64(res.as_mut_ptr(), doc, b"score".as_ptr(), 5);
        assert_eq!(res[0], 0);
        assert_eq!(res[1] as i64, 99);

        div_rt_json_get_f64(res.as_mut_ptr(), doc, b"rate".as_ptr(), 4);
        assert_eq!(res[0], 0);
        assert!((f64::from_bits(res[1]) - 2.5).abs() < 1e-9);

        div_rt_json_get_bool(res.as_mut_ptr(), doc, b"ok".as_ptr(), 2);
        assert_eq!(res[0], 0);
        assert_eq!(res[1], 1);

        // Nested object -> array -> element
        div_rt_json_get(res.as_mut_ptr(), doc, b"meta".as_ptr(), 4);
        assert_eq!(res[0], 0);
        let meta = res[1] as *mut DivJsonValue;
        div_rt_json_get(res.as_mut_ptr(), meta, b"tags".as_ptr(), 4);
        assert_eq!(res[0], 0);
        let tags = res[1] as *mut DivJsonValue;
        assert_eq!(div_rt_json_len(tags), 2);
        div_rt_json_at_str(res.as_mut_ptr(), tags, 1);
        assert_eq!(res[0], 0);
        let tag1 = res[1] as *mut DivString;
        assert_eq!(div_rt_str_equals(tag1, b"safe".as_ptr(), 4), 1);
        div_rt_str_free(tag1);
        div_rt_json_free(tags);
        div_rt_json_free(meta);

        // Null check & missing key 404
        div_rt_json_get(res.as_mut_ptr(), doc, b"nil".as_ptr(), 3);
        assert_eq!(res[0], 0);
        let nil_v = res[1] as *mut DivJsonValue;
        assert_eq!(div_rt_json_is_null(nil_v), 1);
        div_rt_json_free(nil_v);

        div_rt_json_get_i64(res.as_mut_ptr(), doc, b"missing".as_ptr(), 7);
        assert_eq!(res[0], 1);
        assert_eq!(res[1], 404);

        div_rt_json_free(doc);

        // Invalid JSON rejected with Err(400)
        for bad in ["{broken", "[1,2,]", "\"unterminated", "123 trailing", ""] {
            div_rt_json_parse(res.as_mut_ptr(), bad.as_ptr(), bad.len());
            assert_eq!(res[0], 1, "expected error for `{bad}`");
            assert_eq!(res[1], 400);
        }

        // Builder & deterministic stringify roundtrip
        let obj = div_rt_json_object();
        div_rt_json_set_str(obj, b"lang".as_ptr(), 4, b"DIV".as_ptr(), 3);
        div_rt_json_set_i64(obj, b"ver".as_ptr(), 3, 42);
        div_rt_json_set_bool(obj, b"ready".as_ptr(), 5, 1);
        let arr = div_rt_json_array();
        div_rt_json_push_i64(arr, 10);
        div_rt_json_push_i64(arr, 20);
        div_rt_json_set_val(obj, b"nums".as_ptr(), 4, arr);
        div_rt_json_free(arr);

        let serialized = div_rt_json_stringify(obj);
        let expected = r#"{"lang":"DIV","ver":42,"ready":true,"nums":[10,20]}"#;
        assert_eq!(
            div_rt_str_equals(serialized, expected.as_ptr(), expected.len()),
            1
        );
        div_rt_str_free(serialized);
        div_rt_json_free(obj);
    }
}
