use crate::json::Json;
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};

/// Reads one LSP JSON-RPC 2.0 message framed with `Content-Length: <N>\r\n\r\n<body>`.
/// Returns `Ok(None)` cleanly on EOF.
pub fn read_message<R: BufRead>(reader: &mut R) -> io::Result<Option<Json>> {
    let mut content_length: Option<usize> = None;
    let mut header_line = String::new();

    loop {
        header_line.clear();
        let n = reader.read_line(&mut header_line)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header_line.trim_end_matches(&['\r', '\n'][..]);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            if k.eq_ignore_ascii_case("Content-Length") {
                content_length = v.trim().parse::<usize>().ok();
            }
        }
    }

    let Some(len) = content_length else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "missing Content-Length header",
        ));
    };

    let mut body = vec![0u8; len];
    reader.read_exact(&mut body)?;
    let text = String::from_utf8(body)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let json = Json::parse(&text)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(json))
}

/// Writes one LSP JSON-RPC 2.0 message with exact `Content-Length` header and flushes.
pub fn write_message<W: Write>(writer: &mut W, msg: &Json) -> io::Result<()> {
    let body = msg.to_json_string();
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

/// Converts a VS Code `file:///` URI (including Windows `file:///c%3A/...`) into a local `PathBuf`.
pub fn uri_to_path(uri: &str) -> PathBuf {
    let stripped = uri
        .strip_prefix("file:///")
        .or_else(|| uri.strip_prefix("file://"))
        .unwrap_or(uri);
    let decoded = percent_decode(stripped);
    // On Windows, `file:///c:/Users/...` -> `c:/Users/...`
    #[cfg(windows)]
    {
        let normalized = decoded.replace('/', "\\");
        PathBuf::from(normalized)
    }
    #[cfg(not(windows))]
    {
        if decoded.starts_with('/') {
            PathBuf::from(decoded)
        } else {
            PathBuf::from(format!("/{decoded}"))
        }
    }
}

/// Converts a local filesystem `Path` into a standards-compliant `file:///` LSP URI.
pub fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    // Strip Windows extended-length prefix `//?/C:/...` from `fs::canonicalize`
    let clean = raw
        .strip_prefix("//?/")
        .unwrap_or(&raw);
    let encoded = percent_encode_path(clean);
    if encoded.starts_with('/') {
        format!("file://{encoded}")
    } else {
        format!("file:///{encoded}")
    }
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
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

fn percent_encode_path(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b' ' => out.push_str("%20"),
            b'#' => out.push_str("%23"),
            b'?' => out.push_str("%3F"),
            b'%' => out.push_str("%25"),
            _ => out.push(b as char),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn framing_roundtrip_and_windows_uri() {
        let mut buf = Vec::new();
        let req = Json::obj(vec![("jsonrpc", Json::s("2.0")), ("method", Json::s("ping"))]);
        write_message(&mut buf, &req).unwrap();

        let mut cursor = Cursor::new(buf);
        let read_back = read_message(&mut cursor).unwrap().unwrap();
        assert_eq!(read_back, req);

        let p = uri_to_path("file:///c%3A/Users/MAS%20DIVO/app.div");
        assert!(p.to_string_lossy().contains("MAS DIVO"));
    }
}
