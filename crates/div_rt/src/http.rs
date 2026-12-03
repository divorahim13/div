use crate::collections::{div_rt_str_from, DivString};
use crate::json::{parse_json_str, DivJsonValue};
use crate::{div_rt_arena_head, div_rt_region_exit_slow};
use std::io::{self, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

/// C-ABI callback signature for a compiled DIV HTTP route handler:
/// `fn handler(req: http.Request, mut res: http.Response)`
pub type DivHttpHandler = extern "C" fn(*const DivHttpReq, *mut DivHttpRes);

struct Route {
    method: Vec<u8>,
    path: Vec<u8>,
    handler: DivHttpHandler,
}

pub struct DivHttpServer {
    addr: String,
    routes: Vec<Route>,
}

/// Zero-copy view into the connection's reusable read buffer (0 heap allocations per request!).
#[repr(C)]
pub struct DivHttpReq {
    method_ptr: *const u8,
    method_len: usize,
    path_ptr: *const u8,
    path_len: usize,
    query_ptr: *const u8,
    query_len: usize,
    headers_ptr: *const u8,
    headers_len: usize,
    body_ptr: *const u8,
    body_len: usize,
}

/// Pre-allocated reusable response buffer (0 heap allocations per request after warmup!).
pub struct DivHttpRes {
    status: i64,
    is_json: bool,
    body_buf: Vec<u8>,
    extra_headers: Vec<u8>,
}

impl DivHttpRes {
    fn new() -> Self {
        Self {
            status: 200,
            is_json: false,
            body_buf: Vec::with_capacity(4096),
            extra_headers: Vec::with_capacity(512),
        }
    }

    fn reset(&mut self) {
        self.status = 200;
        self.is_json = false;
        self.body_buf.clear();
        self.extra_headers.clear();
    }

    fn set_body(&mut self, status: i64, is_json: bool, bytes: &[u8]) {
        self.status = status;
        self.is_json = is_json;
        self.body_buf.clear();
        self.body_buf.extend_from_slice(bytes);
    }

    fn add_header(&mut self, name: &[u8], val: &[u8]) {
        if name.is_empty() {
            return;
        }
        // Guard against CRLF header injection
        for &b in name {
            if b != b'\r' && b != b'\n' && b != b':' {
                self.extra_headers.push(b);
            }
        }
        self.extra_headers.extend_from_slice(b": ");
        for &b in val {
            if b != b'\r' && b != b'\n' {
                self.extra_headers.push(b);
            }
        }
        self.extra_headers.extend_from_slice(b"\r\n");
    }
}

unsafe fn write_result(out: *mut u64, tag: u64, payload: u64) {
    if !out.is_null() {
        *out = tag;
        *out.add(1) = payload;
    }
}

// ============================================================================
// Zero-Copy HTTP/1.1 Request Parser (Method, Path, Query, Headers & Body)
// ============================================================================

struct ParsedRequest<'a> {
    method: &'a [u8],
    path: &'a [u8],
    query: &'a [u8],
    headers: &'a [u8],
    body: &'a [u8],
    total_len: usize,
}

/// Parses a full HTTP/1.1 request including `Content-Length` body with ZERO allocations.
/// Returns `None` if headers or the full `Content-Length` body haven't arrived yet!
#[inline]
fn parse_http_request(buf: &[u8]) -> Option<ParsedRequest<'_>> {
    // Find end of HTTP headers `\r\n\r\n`
    let header_split = buf.windows(4).position(|w| w == b"\r\n\r\n")?;
    let header_end = header_split + 4;

    // Parse request line: `METHOD <SP> TARGET <SP> HTTP/1.x\r\n`
    let line_end = buf[..header_end].windows(2).position(|w| w == b"\r\n")?;
    let line = &buf[..line_end];

    let sp1 = line.iter().position(|&b| b == b' ')?;
    let method = &line[..sp1];
    let rest = &line[sp1 + 1..];
    let sp2 = rest.iter().position(|&b| b == b' ')?;
    let target = &rest[..sp2];

    let (path, query) = if let Some(qpos) = target.iter().position(|&b| b == b'?') {
        (&target[..qpos], &target[qpos + 1..])
    } else {
        (target, &[][..])
    };

    let headers_start = (line_end + 2).min(header_split);
    let headers = &buf[headers_start..header_split];

    // Check Content-Length (case-insensitive) for POST/PUT/PATCH bodies
    let content_len = parse_header_bytes(headers, b"content-length")
        .map(|v| parse_ascii_i64(v).max(0) as usize)
        .unwrap_or(0);

    let total_len = header_end + content_len;
    if buf.len() < total_len {
        return None; // Wait for remaining TCP body bytes
    }

    let body = &buf[header_end..total_len];
    Some(ParsedRequest {
        method,
        path,
        query,
        headers,
        body,
        total_len,
    })
}

/// Case-insensitive zero-copy HTTP header lookup (`Authorization`, `Content-Type`, `X-Api-Key`).
#[inline]
fn parse_header_bytes<'a>(headers: &'a [u8], name: &[u8]) -> Option<&'a [u8]> {
    if headers.is_empty() || name.is_empty() {
        return None;
    }
    let mut start = 0usize;
    while start < headers.len() {
        let end = headers[start..]
            .windows(2)
            .position(|w| w == b"\r\n")
            .map(|p| start + p)
            .unwrap_or(headers.len());
        let line = &headers[start..end];
        if let Some(colon) = line.iter().position(|&b| b == b':') {
            let hname = trim_ascii(&line[..colon]);
            if hname.eq_ignore_ascii_case(name) {
                return Some(trim_ascii(&line[colon + 1..]));
            }
        }
        start = end + 2;
    }
    None
}

#[inline]
fn trim_ascii(mut b: &[u8]) -> &[u8] {
    while let Some(&first) = b.first() {
        if first == b' ' || first == b'\t' {
            b = &b[1..];
        } else {
            break;
        }
    }
    while let Some(&last) = b.last() {
        if last == b' ' || last == b'\t' {
            b = &b[..b.len() - 1];
        } else {
            break;
        }
    }
    b
}

/// Zero-copy string value extractor from URL query string (`name=divo&role=admin`).
#[inline]
fn parse_query_bytes<'a>(query: &'a [u8], key: &[u8]) -> Option<&'a [u8]> {
    if query.is_empty() || key.is_empty() {
        return None;
    }
    for pair in query.split(|&b| b == b'&') {
        if let Some(eq) = pair.iter().position(|&b| b == b'=') {
            if &pair[..eq] == key {
                return Some(&pair[eq + 1..]);
            }
        }
    }
    None
}

/// Zero-copy integer parser from URL query string (`qty=25&unit=400`).
#[inline]
fn parse_query_i64(query: &[u8], key: &[u8]) -> i64 {
    parse_query_bytes(query, key)
        .map(parse_ascii_i64)
        .unwrap_or(0)
}

#[inline]
fn parse_ascii_i64(bytes: &[u8]) -> i64 {
    if bytes.is_empty() {
        return 0;
    }
    let (neg, digits) = if bytes[0] == b'-' {
        (true, &bytes[1..])
    } else {
        (false, bytes)
    };
    let mut acc: i64 = 0;
    for &b in digits {
        if b.is_ascii_digit() {
            acc = acc.wrapping_mul(10).wrapping_add((b - b'0') as i64);
        } else {
            break;
        }
    }
    if neg { -acc } else { acc }
}

#[inline]
fn status_reason(status: i64) -> &'static [u8] {
    match status {
        200 => b"OK",
        201 => b"Created",
        204 => b"No Content",
        400 => b"Bad Request",
        401 => b"Unauthorized",
        403 => b"Forbidden",
        404 => b"Not Found",
        405 => b"Method Not Allowed",
        409 => b"Conflict",
        422 => b"Unprocessable Entity",
        500 => b"Internal Server Error",
        503 => b"Service Unavailable",
        _ => b"OK",
    }
}

/// Fast zero-allocation integer-to-ASCII writer into stack buffer.
#[inline]
fn write_i64_buf(val: i64, out: &mut [u8]) -> usize {
    if val == 0 {
        out[0] = b'0';
        return 1;
    }
    let mut tmp = [0u8; 24];
    let mut idx = 0;
    let neg = val < 0;
    let mut u = if neg {
        val.wrapping_neg() as u64
    } else {
        val as u64
    };
    while u > 0 {
        tmp[idx] = b'0' + (u % 10) as u8;
        u /= 10;
        idx += 1;
    }
    let mut pos = 0;
    if neg {
        out[pos] = b'-';
        pos += 1;
    }
    while idx > 0 {
        idx -= 1;
        out[pos] = tmp[idx];
        pos += 1;
    }
    pos
}

// ============================================================================
// Multi-Worker Non-Blocking Event-Loop Reactor (`WSAPoll` / POSIX `poll`)
// Serves 1,000+ concurrent Keep-Alive connections on fixed CPU-core workers
// with ZERO per-connection thread spawns and O(1) per-request Arena reset!
// ============================================================================

#[cfg(windows)]
mod reactor_poll {
    use std::net::TcpStream;
    use std::os::windows::io::AsRawSocket;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PollFd {
        pub fd: usize,
        pub events: i16,
        pub revents: i16,
    }

    pub const EV_READ: i16 = 0x0100;  // POLLRDNORM
    pub const EV_WRITE: i16 = 0x0010; // POLLWRNORM
    pub const EV_ERR: i16 = 0x0001 | 0x0002 | 0x0004; // POLLERR | POLLHUP | POLLNVAL

    #[link(name = "ws2_32")]
    extern "system" {
        fn WSAPoll(fd_array: *mut PollFd, fds: u32, timeout: i32) -> i32;
    }

    #[inline]
    pub fn make_fd(stream: &TcpStream, want_write: bool) -> PollFd {
        PollFd {
            fd: stream.as_raw_socket() as usize,
            events: if want_write { EV_READ | EV_WRITE } else { EV_READ },
            revents: 0,
        }
    }

    #[inline]
    pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
        if fds.is_empty() {
            return 0;
        }
        unsafe { WSAPoll(fds.as_mut_ptr(), fds.len() as u32, timeout_ms) }
    }
}

#[cfg(not(windows))]
mod reactor_poll {
    use std::net::TcpStream;
    use std::os::unix::io::AsRawFd;

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct PollFd {
        pub fd: i32,
        pub events: i16,
        pub revents: i16,
    }

    pub const EV_READ: i16 = 0x0001;  // POLLIN
    pub const EV_WRITE: i16 = 0x0004; // POLLOUT
    pub const EV_ERR: i16 = 0x0008 | 0x0010 | 0x0020; // POLLERR | POLLHUP | POLLNVAL

    extern "C" {
        fn poll(fds: *mut PollFd, nfds: usize, timeout: i32) -> i32;
    }

    #[inline]
    pub fn make_fd(stream: &TcpStream, want_write: bool) -> PollFd {
        PollFd {
            fd: stream.as_raw_fd(),
            events: if want_write { EV_READ | EV_WRITE } else { EV_READ },
            revents: 0,
        }
    }

    #[inline]
    pub fn poll_fds(fds: &mut [PollFd], timeout_ms: i32) -> i32 {
        if fds.is_empty() {
            return 0;
        }
        unsafe { poll(fds.as_mut_ptr(), fds.len(), timeout_ms) }
    }
}

struct ConnState {
    stream: TcpStream,
    read_buf: Vec<u8>,
    filled: usize,
    write_buf: Vec<u8>,
    write_off: usize,
}

impl ConnState {
    fn new(stream: TcpStream) -> Self {
        let _ = stream.set_nodelay(true);
        let _ = stream.set_nonblocking(true);
        Self {
            stream,
            read_buf: vec![0u8; 8192],
            filled: 0,
            write_buf: Vec::with_capacity(4096),
            write_off: 0,
        }
    }

    #[inline]
    fn has_pending_write(&self) -> bool {
        self.write_off < self.write_buf.len()
    }

    /// Flushes queued response bytes without blocking. Returns `false` if connection broke.
    #[inline]
    fn flush_write(&mut self) -> bool {
        while self.write_off < self.write_buf.len() {
            match self.stream.write(&self.write_buf[self.write_off..]) {
                Ok(0) => return false,
                Ok(n) => self.write_off += n,
                Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => return true,
                Err(_) => return false,
            }
        }
        self.write_buf.clear();
        self.write_off = 0;
        true
    }
}

fn format_response_into(res: &DivHttpRes, out: &mut Vec<u8>) {
    out.extend_from_slice(b"HTTP/1.1 ");
    let mut num_tmp = [0u8; 24];
    let slen = write_i64_buf(res.status, &mut num_tmp);
    out.extend_from_slice(&num_tmp[..slen]);
    out.push(b' ');
    out.extend_from_slice(status_reason(res.status));
    if res.is_json {
        out.extend_from_slice(b"\r\nContent-Type: application/json\r\n");
    } else {
        out.extend_from_slice(b"\r\nContent-Type: text/plain; charset=utf-8\r\n");
    }
    if !res.extra_headers.is_empty() {
        out.extend_from_slice(&res.extra_headers);
    }
    out.extend_from_slice(b"Connection: keep-alive\r\nContent-Length: ");
    let clen = write_i64_buf(res.body_buf.len() as i64, &mut num_tmp);
    out.extend_from_slice(&num_tmp[..clen]);
    out.extend_from_slice(b"\r\n\r\n");
    out.extend_from_slice(&res.body_buf);
}

fn run_event_loop_worker(
    rx: mpsc::Receiver<TcpStream>,
    routes: Arc<Vec<Route>>,
    remaining_budget: Option<Arc<AtomicI64>>,
    shutdown: Arc<AtomicBool>,
) {
    let mut conns: Vec<ConnState> = Vec::with_capacity(64);
    let mut poll_fds: Vec<reactor_poll::PollFd> = Vec::with_capacity(64);
    let mut res = DivHttpRes::new();
    let arena_head = div_rt_arena_head();

    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Drain newly assigned connections from the acceptor
        if conns.is_empty() {
            match rx.recv_timeout(Duration::from_millis(2)) {
                Ok(s) => conns.push(ConnState::new(s)),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(s) = rx.try_recv() {
            conns.push(ConnState::new(s));
        }

        poll_fds.clear();
        for c in &conns {
            poll_fds.push(reactor_poll::make_fd(&c.stream, c.has_pending_write()));
        }

        let ready = reactor_poll::poll_fds(&mut poll_fds, 1);
        if ready <= 0 {
            continue;
        }

        let mut idx = 0usize;
        while idx < conns.len() {
            let revents = poll_fds[idx].revents;
            if revents == 0 {
                idx += 1;
                continue;
            }
            let mut alive = true;

            if (revents & reactor_poll::EV_WRITE) != 0 && conns[idx].has_pending_write() {
                if !conns[idx].flush_write() {
                    alive = false;
                }
            }

            if alive && (revents & reactor_poll::EV_READ) != 0 {
                let conn = &mut conns[idx];
                loop {
                    if conn.filled == conn.read_buf.len() {
                        if conn.read_buf.len() >= 65536 {
                            alive = false;
                            break;
                        }
                        conn.read_buf.resize(conn.read_buf.len() * 2, 0);
                    }
                    match conn.stream.read(&mut conn.read_buf[conn.filled..]) {
                        Ok(0) => {
                            alive = false;
                            break;
                        }
                        Ok(n) => conn.filled += n,
                        Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(_) => {
                            alive = false;
                            break;
                        }
                    }
                }

                // Process every complete pipelined/keep-alive HTTP request in this connection's buffer
                let mut consumed = 0usize;
                while let Some(parsed) = parse_http_request(&conn.read_buf[consumed..conn.filled]) {
                    if let Some(ref budget) = remaining_budget {
                        if budget.load(Ordering::Acquire) <= 0 {
                            shutdown.store(true, Ordering::Release);
                            break;
                        }
                    }

                    res.reset();
                    let req = DivHttpReq {
                        method_ptr: parsed.method.as_ptr(),
                        method_len: parsed.method.len(),
                        path_ptr: parsed.path.as_ptr(),
                        path_len: parsed.path.len(),
                        query_ptr: parsed.query.as_ptr(),
                        query_len: parsed.query.len(),
                        headers_ptr: parsed.headers.as_ptr(),
                        headers_len: parsed.headers.len(),
                        body_ptr: parsed.body.as_ptr(),
                        body_len: parsed.body.len(),
                    };

                    // === ARENA-PER-REQUEST O(1) CHECKPOINT ===
                    let (saved_ptr, saved_chunk) =
                        unsafe { ((*arena_head).ptr, (*arena_head).chunk_id) };

                    if let Some(route) = routes.iter().find(|r| {
                        r.method.as_slice() == parsed.method && r.path.as_slice() == parsed.path
                    }) {
                        (route.handler)(&req as *const DivHttpReq, &mut res as *mut DivHttpRes);
                    } else if routes.iter().any(|r| r.path.as_slice() == parsed.path) {
                        res.set_body(405, true, b"{\"error\":\"method_not_allowed\"}");
                    } else {
                        res.set_body(404, true, b"{\"error\":\"not_found\"}");
                    }

                    // === ARENA-PER-REQUEST O(1) RESET (1 CPU store on fast path!) ===
                    unsafe {
                        if (*arena_head).chunk_id == saved_chunk {
                            (*arena_head).ptr = saved_ptr;
                        } else {
                            div_rt_region_exit_slow(saved_ptr, saved_chunk);
                        }
                    }

                    format_response_into(&res, &mut conn.write_buf);
                    consumed += parsed.total_len;

                    if let Some(ref budget) = remaining_budget {
                        if budget.fetch_sub(1, Ordering::AcqRel) <= 1 {
                            let _ = conn.flush_write();
                            shutdown.store(true, Ordering::Release);
                            break;
                        }
                    }
                }

                if consumed > 0 {
                    let rem = conn.filled - consumed;
                    if rem > 0 {
                        conn.read_buf.copy_within(consumed..conn.filled, 0);
                    }
                    conn.filled = rem;
                    if !conn.flush_write() {
                        alive = false;
                    }
                }
            }

            if !alive || ((revents & reactor_poll::EV_ERR) != 0 && !conns[idx].has_pending_write()) {
                conns.swap_remove(idx);
                poll_fds.swap_remove(idx);
            } else {
                idx += 1;
            }
        }
    }
}

fn run_http_reactor(listener: TcpListener, routes: Vec<Route>, max_requests: Option<i64>) {
    let num_workers = thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(4)
        .clamp(2, 16);
    let routes = Arc::new(routes);
    let budget = max_requests.map(|n| Arc::new(AtomicI64::new(n)));
    let shutdown = Arc::new(AtomicBool::new(false));

    let mut senders = Vec::with_capacity(num_workers);
    let mut handles = Vec::with_capacity(num_workers);
    for _ in 0..num_workers {
        let (tx, rx) = mpsc::channel::<TcpStream>();
        let r = Arc::clone(&routes);
        let b = budget.clone();
        let sh = Arc::clone(&shutdown);
        senders.push(tx);
        handles.push(thread::spawn(move || run_event_loop_worker(rx, r, b, sh)));
    }

    if max_requests.is_some() {
        let _ = listener.set_nonblocking(true);
    }

    let mut next_worker = 0usize;
    loop {
        if shutdown.load(Ordering::Acquire) {
            break;
        }
        match listener.accept() {
            Ok((stream, _)) => {
                let target = next_worker % num_workers;
                next_worker = next_worker.wrapping_add(1);
                let _ = senders[target].send(stream);
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {
                thread::sleep(Duration::from_micros(200));
            }
            Err(_) => break,
        }
    }

    shutdown.store(true, Ordering::Release);
    drop(senders);
    for h in handles {
        let _ = h.join();
    }
}

fn register_route(
    server: *mut DivHttpServer,
    method: &[u8],
    path_ptr: *const u8,
    path_len: usize,
    handler: DivHttpHandler,
) -> *mut DivHttpServer {
    assert!(!server.is_null());
    let path_bytes = if path_ptr.is_null() || path_len == 0 {
        b"/"
    } else {
        unsafe { slice::from_raw_parts(path_ptr, path_len) }
    };
    unsafe {
        (*server).routes.push(Route {
            method: method.to_vec(),
            path: path_bytes.to_vec(),
            handler,
        });
    }
    server
}

// ============================================================================
// C-ABI Exports Linked Directly Into DIV Native Code (`std.http`)
// ============================================================================

#[no_mangle]
pub extern "C" fn div_rt_http_server_new(addr_ptr: *const u8, addr_len: usize) -> *mut DivHttpServer {
    let addr_bytes = unsafe { slice::from_raw_parts(addr_ptr, addr_len) };
    let addr = String::from_utf8_lossy(addr_bytes).into_owned();
    Box::into_raw(Box::new(DivHttpServer {
        addr,
        routes: Vec::new(),
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_http_server_get(
    server: *mut DivHttpServer,
    path_ptr: *const u8,
    path_len: usize,
    handler: DivHttpHandler,
) -> *mut DivHttpServer {
    register_route(server, b"GET", path_ptr, path_len, handler)
}

#[no_mangle]
pub extern "C" fn div_rt_http_server_post(
    server: *mut DivHttpServer,
    path_ptr: *const u8,
    path_len: usize,
    handler: DivHttpHandler,
) -> *mut DivHttpServer {
    register_route(server, b"POST", path_ptr, path_len, handler)
}

#[no_mangle]
pub extern "C" fn div_rt_http_server_put(
    server: *mut DivHttpServer,
    path_ptr: *const u8,
    path_len: usize,
    handler: DivHttpHandler,
) -> *mut DivHttpServer {
    register_route(server, b"PUT", path_ptr, path_len, handler)
}

#[no_mangle]
pub extern "C" fn div_rt_http_server_delete(
    server: *mut DivHttpServer,
    path_ptr: *const u8,
    path_len: usize,
    handler: DivHttpHandler,
) -> *mut DivHttpServer {
    register_route(server, b"DELETE", path_ptr, path_len, handler)
}

#[no_mangle]
pub extern "C" fn div_rt_http_server_listen(server: *mut DivHttpServer) {
    assert!(!server.is_null());
    let srv = unsafe { Box::from_raw(server) };
    let listener = TcpListener::bind(&srv.addr)
        .unwrap_or_else(|e| panic!("DIV http.Server failed to bind `{}`: {e}", srv.addr));
    run_http_reactor(listener, srv.routes, None);
}

/// Binds, serves exactly `max_requests` HTTP requests across simultaneous concurrent connections
/// via the Multi-Worker Non-Blocking Event-Loop (`WSAPoll`/`poll`), then shuts down cleanly!
#[no_mangle]
pub extern "C" fn div_rt_http_server_serve_n(server: *mut DivHttpServer, max_requests: i64) {
    assert!(!server.is_null());
    let srv = unsafe { Box::from_raw(server) };
    if max_requests <= 0 {
        return;
    }
    let listener = TcpListener::bind(&srv.addr)
        .unwrap_or_else(|e| panic!("DIV http.Server failed to bind `{}`: {e}", srv.addr));
    run_http_reactor(listener, srv.routes, Some(max_requests));
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_method(req: *const DivHttpReq) -> *mut DivString {
    if req.is_null() {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    unsafe {
        let r = &*req;
        div_rt_str_from(r.method_ptr, r.method_len)
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_path(req: *const DivHttpReq) -> *mut DivString {
    if req.is_null() {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    unsafe {
        let r = &*req;
        div_rt_str_from(r.path_ptr, r.path_len)
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_query_i64(
    req: *const DivHttpReq,
    key_ptr: *const u8,
    key_len: usize,
) -> i64 {
    if req.is_null() {
        return 0;
    }
    unsafe {
        let r = &*req;
        let query = if r.query_ptr.is_null() || r.query_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(r.query_ptr, r.query_len)
        };
        let key = if key_ptr.is_null() || key_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(key_ptr, key_len)
        };
        parse_query_i64(query, key)
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_query(
    out_res: *mut u64,
    req: *const DivHttpReq,
    key_ptr: *const u8,
    key_len: usize,
) {
    if req.is_null() {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    unsafe {
        let r = &*req;
        let query = if r.query_ptr.is_null() || r.query_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(r.query_ptr, r.query_len)
        };
        let key = if key_ptr.is_null() || key_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(key_ptr, key_len)
        };
        match parse_query_bytes(query, key) {
            Some(val) => {
                let s = div_rt_str_from(val.as_ptr(), val.len());
                write_result(out_res, 0, s as u64);
            }
            None => write_result(out_res, 1, 404),
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_header(
    out_res: *mut u64,
    req: *const DivHttpReq,
    name_ptr: *const u8,
    name_len: usize,
) {
    if req.is_null() {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    unsafe {
        let r = &*req;
        let headers = if r.headers_ptr.is_null() || r.headers_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(r.headers_ptr, r.headers_len)
        };
        let name = if name_ptr.is_null() || name_len == 0 {
            &[]
        } else {
            slice::from_raw_parts(name_ptr, name_len)
        };
        match parse_header_bytes(headers, name) {
            Some(val) => {
                let s = div_rt_str_from(val.as_ptr(), val.len());
                write_result(out_res, 0, s as u64);
            }
            None => write_result(out_res, 1, 404),
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_body(req: *const DivHttpReq) -> *mut DivString {
    if req.is_null() {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    unsafe {
        let r = &*req;
        div_rt_str_from(r.body_ptr, r.body_len)
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_req_json(out_res: *mut u64, req: *const DivHttpReq) {
    if req.is_null() {
        unsafe { write_result(out_res, 1, 400) };
        return;
    }
    unsafe {
        let r = &*req;
        let body = if r.body_ptr.is_null() || r.body_len == 0 {
            ""
        } else {
            let bytes = slice::from_raw_parts(r.body_ptr, r.body_len);
            std::str::from_utf8(bytes).unwrap_or("")
        };
        match parse_json_str(body) {
            Ok(node) => {
                let handle = DivJsonValue::into_raw(node);
                write_result(out_res, 0, handle as u64);
            }
            Err(code) => write_result(out_res, 1, code as u64),
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_http_res_header(
    res: *mut DivHttpRes,
    name_ptr: *const u8,
    name_len: usize,
    val_ptr: *const u8,
    val_len: usize,
) {
    if res.is_null() {
        return;
    }
    let name = if name_ptr.is_null() || name_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(name_ptr, name_len) }
    };
    let val = if val_ptr.is_null() || val_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(val_ptr, val_len) }
    };
    unsafe { (*res).add_header(name, val) };
}

#[no_mangle]
pub extern "C" fn div_rt_http_res_json(
    res: *mut DivHttpRes,
    status: i64,
    body_ptr: *const u8,
    body_len: usize,
) {
    if res.is_null() {
        return;
    }
    let bytes = if body_ptr.is_null() || body_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(body_ptr, body_len) }
    };
    unsafe { (*res).set_body(status, true, bytes) };
}

#[no_mangle]
pub extern "C" fn div_rt_http_res_send_json(
    res: *mut DivHttpRes,
    status: i64,
    val: *const DivJsonValue,
) {
    if res.is_null() {
        return;
    }
    if val.is_null() {
        unsafe { (*res).set_body(status, true, b"null") };
        return;
    }
    let serialized = unsafe { (*val).stringify_to_string() };
    unsafe { (*res).set_body(status, true, serialized.as_bytes()) };
}

#[no_mangle]
pub extern "C" fn div_rt_http_res_text(
    res: *mut DivHttpRes,
    status: i64,
    body_ptr: *const u8,
    body_len: usize,
) {
    if res.is_null() {
        return;
    }
    let bytes = if body_ptr.is_null() || body_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(body_ptr, body_len) }
    };
    unsafe { (*res).set_body(status, false, bytes) };
}

/// Zero-allocation fast JSON object response: `{"<key>":<val>}`!
#[no_mangle]
pub extern "C" fn div_rt_http_res_json_i64(
    res: *mut DivHttpRes,
    status: i64,
    key_ptr: *const u8,
    key_len: usize,
    val: i64,
) {
    if res.is_null() {
        return;
    }
    let key = unsafe { slice::from_raw_parts(key_ptr, key_len) };
    let mut tmp = [0u8; 128];
    let mut pos = 0usize;
    tmp[pos] = b'{';
    pos += 1;
    tmp[pos] = b'"';
    pos += 1;
    let klen = key.len().min(64);
    tmp[pos..pos + klen].copy_from_slice(&key[..klen]);
    pos += klen;
    tmp[pos] = b'"';
    pos += 1;
    tmp[pos] = b':';
    pos += 1;
    let nlen = write_i64_buf(val, &mut tmp[pos..]);
    pos += nlen;
    tmp[pos] = b'}';
    pos += 1;

    unsafe { (*res).set_body(status, true, &tmp[..pos]) };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn zero_copy_http_parser_and_query_extract() {
        let raw = b"GET /price?qty=25&unit=400&tag=vip HTTP/1.1\r\nHost: localhost\r\nX-Api-Key: secret-123\r\n\r\n";
        let p = parse_http_request(raw).unwrap();
        assert_eq!(p.method, b"GET");
        assert_eq!(p.path, b"/price");
        assert_eq!(p.query, b"qty=25&unit=400&tag=vip");
        assert_eq!(p.body, b"");
        assert_eq!(p.total_len, raw.len());
        assert_eq!(parse_query_i64(p.query, b"qty"), 25);
        assert_eq!(parse_query_i64(p.query, b"unit"), 400);
        assert_eq!(parse_query_i64(p.query, b"missing"), 0);
        assert_eq!(parse_query_bytes(p.query, b"tag"), Some(&b"vip"[..]));
        assert_eq!(
            parse_header_bytes(p.headers, b"x-api-key"),
            Some(&b"secret-123"[..])
        );
        assert_eq!(parse_header_bytes(p.headers, b"Authorization"), None);
    }

    #[test]
    fn zero_copy_http_post_body_and_partial_tcp_wait() {
        let body = br#"{"item":"keyboard","qty":3}"#;
        let full = format!(
            "POST /api/orders HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            std::str::from_utf8(body).unwrap()
        );
        let bytes = full.as_bytes();
        // Partial TCP packet (missing last 5 bytes) MUST return None and wait!
        assert!(parse_http_request(&bytes[..bytes.len() - 5]).is_none());
        // Full packet parses cleanly with exact body slice!
        let p = parse_http_request(bytes).unwrap();
        assert_eq!(p.method, b"POST");
        assert_eq!(p.path, b"/api/orders");
        assert_eq!(p.body, body);
        assert_eq!(p.total_len, bytes.len());
    }

    extern "C" fn test_price_handler(req: *const DivHttpReq, res: *mut DivHttpRes) {
        let qty = div_rt_http_req_query_i64(req, b"qty".as_ptr(), 3);
        let unit = div_rt_http_req_query_i64(req, b"unit".as_ptr(), 4);
        div_rt_http_res_json_i64(res, 200, b"total".as_ptr(), 5, qty * unit);
    }

    #[test]
    fn event_loop_serves_128_concurrent_keepalive_connections_with_fixed_workers() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let routes = vec![Route {
            method: b"GET".to_vec(),
            path: b"/price".to_vec(),
            handler: test_price_handler,
        }];
        let total_conns = 128usize;
        let reqs_per_conn = 2usize;
        let srv = thread::spawn(move || {
            run_http_reactor(listener, routes, Some((total_conns * reqs_per_conn) as i64));
        });

        // Open ALL 128 persistent connections simultaneously BEFORE sending requests!
        // A sequential server would deadlock here; the non-blocking event-loop handles all 128 effortlessly.
        let mut clients: Vec<TcpStream> = (0..total_conns)
            .map(|_| {
                let s = TcpStream::connect(addr).unwrap();
                let _ = s.set_read_timeout(Some(Duration::from_secs(5)));
                s
            })
            .collect();

        let req_bytes = b"GET /price?qty=25&unit=400 HTTP/1.1\r\nHost: localhost\r\nConnection: keep-alive\r\n\r\n";
        for _round in 0..reqs_per_conn {
            for c in &mut clients {
                c.write_all(req_bytes).unwrap();
            }
            for c in &mut clients {
                let mut buf = [0u8; 256];
                let n = c.read(&mut buf).unwrap();
                let text = std::str::from_utf8(&buf[..n]).unwrap();
                assert!(text.contains("200 OK"), "unexpected response: {text}");
                assert!(text.contains("{\"total\":10000}"), "unexpected body: {text}");
            }
        }
        drop(clients);
        srv.join().unwrap();
    }
}
