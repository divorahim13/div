use crate::collections::div_rt_str_from;
use crate::DivResult;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::slice;
use std::time::Duration;

// ============================================================================
// Platform-Native TLS 1.2 / 1.3 Transport (`TlsTransport`) — ZERO External Crates!
// - Windows: Microsoft SChannel SSPI (`secur32.dll`, system Root CA + TLS 1.2/1.3)
// - Unix   : Dynamic OpenSSL `libssl` via `dlopen` (`libssl.so.3`/`libssl.dylib`)
// ============================================================================

#[cfg(windows)]
mod backend {
    use std::ffi::c_void;
    use std::io::{self, Read, Write};
    use std::net::TcpStream;
    use std::ptr;

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct SecHandle {
        dw_lower: usize,
        dw_upper: usize,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct TimeStamp {
        low_part: u32,
        high_part: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct SecBuffer {
        cb_buffer: u32,
        buffer_type: u32,
        pv_buffer: *mut c_void,
    }

    #[repr(C)]
    struct SecBufferDesc {
        ul_version: u32,
        c_buffers: u32,
        p_buffers: *mut SecBuffer,
    }

    #[repr(C)]
    struct SchannelCred {
        dw_version: u32,
        c_creds: u32,
        pa_cred: *const c_void,
        h_root_store: *mut c_void,
        c_mappers: u32,
        aph_mappers: *mut c_void,
        c_supported_algs: u32,
        palg_supported_algs: *const u32,
        grbit_enabled_protocols: u32,
        dw_minimum_cipher_strength: u32,
        dw_maximum_cipher_strength: u32,
        dw_session_lifespan: u32,
        dw_flags: u32,
        dw_cred_format: u32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct SecPkgContextStreamSizes {
        cb_header: u32,
        cb_trailer: u32,
        cb_maximum_message: u32,
        c_buffers: u32,
        cb_block_size: u32,
    }

    const SECPKG_CRED_OUTBOUND: u32 = 2;
    const SECURITY_NATIVE_DREP: u32 = 0x0000_0010;
    const SECBUFFER_VERSION: u32 = 0;
    const SECBUFFER_EMPTY: u32 = 0;
    const SECBUFFER_DATA: u32 = 1;
    const SECBUFFER_TOKEN: u32 = 2;
    const SECBUFFER_EXTRA: u32 = 5;
    const SECBUFFER_STREAM_TRAILER: u32 = 6;
    const SECBUFFER_STREAM_HEADER: u32 = 7;

    const SCHANNEL_CRED_VERSION: u32 = 4;
    const SCH_CRED_MANUAL_CRED_VALIDATION: u32 = 0x0000_0008;
    const SCH_CRED_NO_DEFAULT_CREDS: u32 = 0x0000_0010;
    const SCH_CRED_AUTO_CRED_VALIDATION: u32 = 0x0000_0020;
    const SCH_CRED_IGNORE_NO_REVOCATION_CHECK: u32 = 0x0000_0080;
    const SCH_CRED_IGNORE_REVOCATION_OFFLINE: u32 = 0x0000_0100;
    const SCH_USE_STRONG_CRYPTO: u32 = 0x0040_0000;
    const SCHANNEL_SHUTDOWN: u32 = 1;

    const ISC_REQ_REPLAY_DETECT: u32 = 0x0000_0004;
    const ISC_REQ_SEQUENCE_DETECT: u32 = 0x0000_0008;
    const ISC_REQ_CONFIDENTIALITY: u32 = 0x0000_0010;
    const ISC_REQ_ALLOCATE_MEMORY: u32 = 0x0000_0100;
    const ISC_REQ_STREAM: u32 = 0x0000_8000;
    const ISC_REQ_MANUAL_CRED_VALIDATION: u32 = 0x0008_0000;

    const SECPKG_ATTR_STREAM_SIZES: u32 = 4;

    const SEC_E_OK: i32 = 0;
    const SEC_I_CONTINUE_NEEDED: i32 = 0x0009_0312;
    const SEC_I_CONTEXT_EXPIRED: i32 = 0x0009_0317;
    const SEC_I_RENEGOTIATE: i32 = 0x0009_0321;
    const SEC_E_INCOMPLETE_MESSAGE: i32 = -2146893032; // 0x80090318

    #[link(name = "secur32")]
    extern "system" {
        fn AcquireCredentialsHandleW(
            psz_principal: *const u16,
            psz_package: *const u16,
            f_credential_use: u32,
            pv_logon_id: *mut c_void,
            p_auth_data: *mut c_void,
            p_get_key_fn: *mut c_void,
            pv_get_key_argument: *mut c_void,
            ph_credential: *mut SecHandle,
            pts_expiry: *mut TimeStamp,
        ) -> i32;

        fn InitializeSecurityContextW(
            ph_credential: *mut SecHandle,
            ph_context: *mut SecHandle,
            psz_target_name: *const u16,
            f_context_req: u32,
            reserved1: u32,
            target_data_rep: u32,
            p_input: *mut SecBufferDesc,
            reserved2: u32,
            ph_new_context: *mut SecHandle,
            p_output: *mut SecBufferDesc,
            pf_context_attr: *mut u32,
            pts_expiry: *mut TimeStamp,
        ) -> i32;

        fn QueryContextAttributesW(
            ph_context: *mut SecHandle,
            ul_attribute: u32,
            p_buffer: *mut c_void,
        ) -> i32;

        fn EncryptMessage(
            ph_context: *mut SecHandle,
            f_qop: u32,
            p_message: *mut SecBufferDesc,
            message_seq_no: u32,
        ) -> i32;

        fn DecryptMessage(
            ph_context: *mut SecHandle,
            p_message: *mut SecBufferDesc,
            message_seq_no: u32,
            pf_qop: *mut u32,
        ) -> i32;

        fn ApplyControlToken(
            ph_context: *mut SecHandle,
            p_input: *mut SecBufferDesc,
        ) -> i32;

        fn FreeContextBuffer(pv_context_buffer: *mut c_void) -> i32;
        fn DeleteSecurityContext(ph_context: *mut SecHandle) -> i32;
        fn FreeCredentialsHandle(ph_credential: *mut SecHandle) -> i32;
    }

    fn to_wide_nul(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub struct TlsTransport {
        stream: TcpStream,
        cred: SecHandle,
        ctxt: SecHandle,
        sizes: SecPkgContextStreamSizes,
        enc_buf: Vec<u8>,
        dec_buf: Vec<u8>,
        dec_pos: usize,
        eof: bool,
        closed: bool,
    }

    // Safety: Each `TlsTransport` has exclusive ownership of its `TcpStream` and SChannel handles.
    unsafe impl Send for TlsTransport {}

    impl TlsTransport {
        pub fn handshake(
            mut stream: TcpStream,
            host: &str,
            allow_insecure: bool,
        ) -> Result<Self, i64> {
            let pkg_name = to_wide_nul("Microsoft Unified Security Protocol Provider");
            let flags = if allow_insecure {
                SCH_CRED_NO_DEFAULT_CREDS
                    | SCH_CRED_MANUAL_CRED_VALIDATION
                    | SCH_CRED_IGNORE_NO_REVOCATION_CHECK
                    | SCH_CRED_IGNORE_REVOCATION_OFFLINE
            } else {
                SCH_CRED_NO_DEFAULT_CREDS
                    | SCH_CRED_AUTO_CRED_VALIDATION
                    | SCH_USE_STRONG_CRYPTO
            };
            let mut schannel_cred = SchannelCred {
                dw_version: SCHANNEL_CRED_VERSION,
                c_creds: 0,
                pa_cred: ptr::null(),
                h_root_store: ptr::null_mut(),
                c_mappers: 0,
                aph_mappers: ptr::null_mut(),
                c_supported_algs: 0,
                palg_supported_algs: ptr::null(),
                grbit_enabled_protocols: 0, // OS default (TLS 1.2 + TLS 1.3)
                dw_minimum_cipher_strength: 0,
                dw_maximum_cipher_strength: 0,
                dw_session_lifespan: 0,
                dw_flags: flags,
                dw_cred_format: 0,
            };

            let mut cred = SecHandle::default();
            let mut expiry = TimeStamp::default();
            let status = unsafe {
                AcquireCredentialsHandleW(
                    ptr::null(),
                    pkg_name.as_ptr(),
                    SECPKG_CRED_OUTBOUND,
                    ptr::null_mut(),
                    &mut schannel_cred as *mut _ as *mut c_void,
                    ptr::null_mut(),
                    ptr::null_mut(),
                    &mut cred,
                    &mut expiry,
                )
            };
            if status != SEC_E_OK {
                return Err(525);
            }

            let target_w = to_wide_nul(host);
            let mut req_flags = ISC_REQ_SEQUENCE_DETECT
                | ISC_REQ_REPLAY_DETECT
                | ISC_REQ_CONFIDENTIALITY
                | ISC_REQ_ALLOCATE_MEMORY
                | ISC_REQ_STREAM;
            if allow_insecure {
                req_flags |= ISC_REQ_MANUAL_CRED_VALIDATION;
            }

            let mut ctxt = SecHandle::default();
            let mut in_buf: Vec<u8> = Vec::with_capacity(16384);
            let mut out_attr = 0u32;

            // Step 1: ClientHello
            let mut out_sec = SecBuffer {
                cb_buffer: 0,
                buffer_type: SECBUFFER_TOKEN,
                pv_buffer: ptr::null_mut(),
            };
            let mut out_desc = SecBufferDesc {
                ul_version: SECBUFFER_VERSION,
                c_buffers: 1,
                p_buffers: &mut out_sec,
            };

            let mut sc = unsafe {
                InitializeSecurityContextW(
                    &mut cred,
                    ptr::null_mut(),
                    target_w.as_ptr(),
                    req_flags,
                    0,
                    SECURITY_NATIVE_DREP,
                    ptr::null_mut(),
                    0,
                    &mut ctxt,
                    &mut out_desc,
                    &mut out_attr,
                    &mut expiry,
                )
            };

            if sc != SEC_I_CONTINUE_NEEDED && sc != SEC_E_OK {
                unsafe { FreeCredentialsHandle(&mut cred) };
                return Err(525);
            }

            if !out_sec.pv_buffer.is_null() && out_sec.cb_buffer > 0 {
                let bytes = unsafe {
                    std::slice::from_raw_parts(
                        out_sec.pv_buffer as *const u8,
                        out_sec.cb_buffer as usize,
                    )
                };
                let write_res = stream.write_all(bytes).and_then(|_| stream.flush());
                unsafe { FreeContextBuffer(out_sec.pv_buffer) };
                if write_res.is_err() {
                    unsafe {
                        DeleteSecurityContext(&mut ctxt);
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(502);
                }
            }

            // Step 2: Handshake loop until SEC_E_OK
            while sc == SEC_I_CONTINUE_NEEDED || sc == SEC_E_INCOMPLETE_MESSAGE {
                if in_buf.is_empty() || sc == SEC_E_INCOMPLETE_MESSAGE {
                    let mut tmp = [0u8; 8192];
                    match stream.read(&mut tmp) {
                        Ok(0) => {
                            unsafe {
                                DeleteSecurityContext(&mut ctxt);
                                FreeCredentialsHandle(&mut cred);
                            }
                            return Err(525);
                        }
                        Ok(n) => in_buf.extend_from_slice(&tmp[..n]),
                        Err(_) => {
                            unsafe {
                                DeleteSecurityContext(&mut ctxt);
                                FreeCredentialsHandle(&mut cred);
                            }
                            return Err(525);
                        }
                    }
                }

                let mut in_buffers = [
                    SecBuffer {
                        cb_buffer: in_buf.len() as u32,
                        buffer_type: SECBUFFER_TOKEN,
                        pv_buffer: in_buf.as_mut_ptr() as *mut c_void,
                    },
                    SecBuffer {
                        cb_buffer: 0,
                        buffer_type: SECBUFFER_EMPTY,
                        pv_buffer: ptr::null_mut(),
                    },
                ];
                let mut in_desc = SecBufferDesc {
                    ul_version: SECBUFFER_VERSION,
                    c_buffers: 2,
                    p_buffers: in_buffers.as_mut_ptr(),
                };
                let mut out_sec2 = SecBuffer {
                    cb_buffer: 0,
                    buffer_type: SECBUFFER_TOKEN,
                    pv_buffer: ptr::null_mut(),
                };
                let mut out_desc2 = SecBufferDesc {
                    ul_version: SECBUFFER_VERSION,
                    c_buffers: 1,
                    p_buffers: &mut out_sec2,
                };

                sc = unsafe {
                    InitializeSecurityContextW(
                        &mut cred,
                        &mut ctxt,
                        target_w.as_ptr(),
                        req_flags,
                        0,
                        SECURITY_NATIVE_DREP,
                        &mut in_desc,
                        0,
                        ptr::null_mut(),
                        &mut out_desc2,
                        &mut out_attr,
                        &mut expiry,
                    )
                };

                if sc == SEC_E_INCOMPLETE_MESSAGE {
                    continue;
                }

                if !out_sec2.pv_buffer.is_null() && out_sec2.cb_buffer > 0 {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(
                            out_sec2.pv_buffer as *const u8,
                            out_sec2.cb_buffer as usize,
                        )
                    };
                    let wres = stream.write_all(bytes).and_then(|_| stream.flush());
                    unsafe { FreeContextBuffer(out_sec2.pv_buffer) };
                    if wres.is_err() {
                        unsafe {
                            DeleteSecurityContext(&mut ctxt);
                            FreeCredentialsHandle(&mut cred);
                        }
                        return Err(502);
                    }
                }

                if sc == SEC_E_OK || sc == SEC_I_CONTINUE_NEEDED {
                    if in_buffers[1].buffer_type == SECBUFFER_EXTRA && in_buffers[1].cb_buffer > 0 {
                        let extra = in_buffers[1].cb_buffer as usize;
                        let start = in_buf.len().saturating_sub(extra);
                        in_buf.drain(..start);
                    } else {
                        in_buf.clear();
                    }
                } else {
                    unsafe {
                        DeleteSecurityContext(&mut ctxt);
                        FreeCredentialsHandle(&mut cred);
                    }
                    return Err(526); // TLS certificate / handshake verification failure
                }
            }

            let mut sizes = SecPkgContextStreamSizes::default();
            let qst = unsafe {
                QueryContextAttributesW(
                    &mut ctxt,
                    SECPKG_ATTR_STREAM_SIZES,
                    &mut sizes as *mut _ as *mut c_void,
                )
            };
            if qst != SEC_E_OK {
                unsafe {
                    DeleteSecurityContext(&mut ctxt);
                    FreeCredentialsHandle(&mut cred);
                }
                return Err(525);
            }

            Ok(Self {
                stream,
                cred,
                ctxt,
                sizes,
                enc_buf: in_buf,
                dec_buf: Vec::with_capacity(16384),
                dec_pos: 0,
                eof: false,
                closed: false,
            })
        }

        pub fn shutdown(&mut self) {
            if self.closed {
                return;
            }
            self.closed = true;
            let mut shut_val = SCHANNEL_SHUTDOWN;
            let mut in_buf = SecBuffer {
                cb_buffer: std::mem::size_of::<u32>() as u32,
                buffer_type: SECBUFFER_TOKEN,
                pv_buffer: &mut shut_val as *mut _ as *mut c_void,
            };
            let mut in_desc = SecBufferDesc {
                ul_version: SECBUFFER_VERSION,
                c_buffers: 1,
                p_buffers: &mut in_buf,
            };
            unsafe {
                if ApplyControlToken(&mut self.ctxt, &mut in_desc) == SEC_E_OK {
                    let mut out_sec = SecBuffer {
                        cb_buffer: 0,
                        buffer_type: SECBUFFER_TOKEN,
                        pv_buffer: ptr::null_mut(),
                    };
                    let mut out_desc = SecBufferDesc {
                        ul_version: SECBUFFER_VERSION,
                        c_buffers: 1,
                        p_buffers: &mut out_sec,
                    };
                    let mut out_attr = 0u32;
                    let mut expiry = TimeStamp::default();
                    let req = ISC_REQ_SEQUENCE_DETECT
                        | ISC_REQ_REPLAY_DETECT
                        | ISC_REQ_CONFIDENTIALITY
                        | ISC_REQ_ALLOCATE_MEMORY
                        | ISC_REQ_STREAM;
                    let _ = InitializeSecurityContextW(
                        &mut self.cred,
                        &mut self.ctxt,
                        ptr::null(),
                        req,
                        0,
                        SECURITY_NATIVE_DREP,
                        ptr::null_mut(),
                        0,
                        ptr::null_mut(),
                        &mut out_desc,
                        &mut out_attr,
                        &mut expiry,
                    );
                    if !out_sec.pv_buffer.is_null() && out_sec.cb_buffer > 0 {
                        let bytes = std::slice::from_raw_parts(
                            out_sec.pv_buffer as *const u8,
                            out_sec.cb_buffer as usize,
                        );
                        let _ = self.stream.write_all(bytes);
                        let _ = self.stream.flush();
                        FreeContextBuffer(out_sec.pv_buffer);
                    }
                }
                DeleteSecurityContext(&mut self.ctxt);
                FreeCredentialsHandle(&mut self.cred);
            }
        }
    }

    impl Drop for TlsTransport {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl Write for TlsTransport {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if data.is_empty() {
                return Ok(0);
            }
            let max_msg = (self.sizes.cb_maximum_message as usize).max(1024);
            let hdr_len = self.sizes.cb_header as usize;
            let trl_len = self.sizes.cb_trailer as usize;

            let chunk = &data[..data.len().min(max_msg)];
            let mut buf = vec![0u8; hdr_len + chunk.len() + trl_len];
            buf[hdr_len..hdr_len + chunk.len()].copy_from_slice(chunk);

            let mut sec_bufs = [
                SecBuffer {
                    cb_buffer: hdr_len as u32,
                    buffer_type: SECBUFFER_STREAM_HEADER,
                    pv_buffer: buf.as_mut_ptr() as *mut c_void,
                },
                SecBuffer {
                    cb_buffer: chunk.len() as u32,
                    buffer_type: SECBUFFER_DATA,
                    pv_buffer: unsafe { buf.as_mut_ptr().add(hdr_len) as *mut c_void },
                },
                SecBuffer {
                    cb_buffer: trl_len as u32,
                    buffer_type: SECBUFFER_STREAM_TRAILER,
                    pv_buffer: unsafe { buf.as_mut_ptr().add(hdr_len + chunk.len()) as *mut c_void },
                },
                SecBuffer {
                    cb_buffer: 0,
                    buffer_type: SECBUFFER_EMPTY,
                    pv_buffer: ptr::null_mut(),
                },
            ];
            let mut desc = SecBufferDesc {
                ul_version: SECBUFFER_VERSION,
                c_buffers: 4,
                p_buffers: sec_bufs.as_mut_ptr(),
            };
            let sc = unsafe { EncryptMessage(&mut self.ctxt, 0, &mut desc, 0) };
            if sc != SEC_E_OK {
                return Err(io::Error::new(
                    io::ErrorKind::Other,
                    format!("SChannel EncryptMessage failed: 0x{:08x}", sc as u32),
                ));
            }
            let total = (sec_bufs[0].cb_buffer + sec_bufs[1].cb_buffer + sec_bufs[2].cb_buffer) as usize;
            self.stream.write_all(&buf[..total])?;
            Ok(chunk.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            self.stream.flush()
        }
    }

    impl Read for TlsTransport {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            if out.is_empty() {
                return Ok(0);
            }
            loop {
                if self.dec_pos < self.dec_buf.len() {
                    let avail = self.dec_buf.len() - self.dec_pos;
                    let n = avail.min(out.len());
                    out[..n].copy_from_slice(&self.dec_buf[self.dec_pos..self.dec_pos + n]);
                    self.dec_pos += n;
                    if self.dec_pos == self.dec_buf.len() {
                        self.dec_buf.clear();
                        self.dec_pos = 0;
                    }
                    return Ok(n);
                }
                if self.eof {
                    return Ok(0);
                }

                if !self.enc_buf.is_empty() {
                    let mut sec_bufs = [
                        SecBuffer {
                            cb_buffer: self.enc_buf.len() as u32,
                            buffer_type: SECBUFFER_DATA,
                            pv_buffer: self.enc_buf.as_mut_ptr() as *mut c_void,
                        },
                        SecBuffer {
                            cb_buffer: 0,
                            buffer_type: SECBUFFER_EMPTY,
                            pv_buffer: ptr::null_mut(),
                        },
                        SecBuffer {
                            cb_buffer: 0,
                            buffer_type: SECBUFFER_EMPTY,
                            pv_buffer: ptr::null_mut(),
                        },
                        SecBuffer {
                            cb_buffer: 0,
                            buffer_type: SECBUFFER_EMPTY,
                            pv_buffer: ptr::null_mut(),
                        },
                    ];
                    let mut desc = SecBufferDesc {
                        ul_version: SECBUFFER_VERSION,
                        c_buffers: 4,
                        p_buffers: sec_bufs.as_mut_ptr(),
                    };
                    let sc = unsafe { DecryptMessage(&mut self.ctxt, &mut desc, 0, ptr::null_mut()) };
                    if sc == SEC_I_CONTEXT_EXPIRED {
                        // Peer sent TLS close_notify alert: sec_bufs[0] still holds raw alert bytes,
                        // NOT application plaintext! Mark clean EOF without copying ciphertext.
                        self.enc_buf.clear();
                        self.eof = true;
                        continue;
                    } else if sc == SEC_E_OK {
                        let mut extra_slice: Option<(usize, usize)> = None;
                        let base = self.enc_buf.as_ptr() as usize;
                        for sb in &sec_bufs {
                            if sb.buffer_type == SECBUFFER_DATA && sb.cb_buffer > 0 && !sb.pv_buffer.is_null() {
                                let plain = unsafe {
                                    std::slice::from_raw_parts(
                                        sb.pv_buffer as *const u8,
                                        sb.cb_buffer as usize,
                                    )
                                };
                                self.dec_buf.extend_from_slice(plain);
                            } else if sb.buffer_type == SECBUFFER_EXTRA && sb.cb_buffer > 0 && !sb.pv_buffer.is_null() {
                                let off = (sb.pv_buffer as usize).saturating_sub(base);
                                extra_slice = Some((off, sb.cb_buffer as usize));
                            }
                        }
                        if let Some((off, len)) = extra_slice {
                            self.enc_buf.copy_within(off..off + len, 0);
                            self.enc_buf.truncate(len);
                        } else {
                            self.enc_buf.clear();
                        }
                        if !self.dec_buf.is_empty() {
                            continue;
                        }
                    } else if sc == SEC_I_RENEGOTIATE {
                        self.enc_buf.clear();
                        continue;
                    } else if sc != SEC_E_INCOMPLETE_MESSAGE {
                        return Err(io::Error::new(
                            io::ErrorKind::Other,
                            format!("SChannel DecryptMessage failed: 0x{:08x}", sc as u32),
                        ));
                    }
                }

                // Need more encrypted bytes from socket
                let mut tmp = [0u8; 8192];
                match self.stream.read(&mut tmp)? {
                    0 => {
                        self.eof = true;
                        return Ok(0);
                    }
                    n => self.enc_buf.extend_from_slice(&tmp[..n]),
                }
            }
        }
    }
}

#[cfg(not(windows))]
mod backend {
    use std::ffi::{c_char, c_int, c_long, c_void, CString};
    use std::io::{self, Read, Write};
    use std::net::TcpStream;
    use std::os::unix::io::AsRawFd;
    use std::ptr;
    use std::sync::OnceLock;

    const RTLD_LAZY: c_int = 1;
    const SSL_CTRL_SET_TLSEXT_HOSTNAME: c_int = 55;
    const TLSEXT_NAMETYPE_HOST_NAME: c_long = 0;
    const SSL_VERIFY_PEER: c_int = 1;
    const SSL_VERIFY_NONE: c_int = 0;

    extern "C" {
        fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    }

    struct OpenSslFns {
        tls_client_method: unsafe extern "C" fn() -> *const c_void,
        ctx_new: unsafe extern "C" fn(*const c_void) -> *mut c_void,
        ctx_free: unsafe extern "C" fn(*mut c_void),
        ctx_set_default_verify_paths: unsafe extern "C" fn(*mut c_void) -> c_int,
        ctx_set_verify: unsafe extern "C" fn(*mut c_void, c_int, *const c_void),
        ssl_new: unsafe extern "C" fn(*mut c_void) -> *mut c_void,
        ssl_free: unsafe extern "C" fn(*mut c_void),
        ssl_set_fd: unsafe extern "C" fn(*mut c_void, c_int) -> c_int,
        ssl_ctrl: unsafe extern "C" fn(*mut c_void, c_int, c_long, *mut c_void) -> c_long,
        ssl_connect: unsafe extern "C" fn(*mut c_void) -> c_int,
        ssl_read: unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int,
        ssl_write: unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int,
        ssl_shutdown: unsafe extern "C" fn(*mut c_void) -> c_int,
    }
    unsafe impl Sync for OpenSslFns {}
    unsafe impl Send for OpenSslFns {}

    static OPENSSL: OnceLock<Option<OpenSslFns>> = OnceLock::new();

    fn load_openssl() -> Option<&'static OpenSslFns> {
        OPENSSL
            .get_or_init(|| unsafe {
                let candidates = [
                    "libssl.so.3\0",
                    "libssl.so.1.1\0",
                    "libssl.so\0",
                    "libssl.3.dylib\0",
                    "libssl.dylib\0",
                    "/opt/homebrew/opt/openssl@3/lib/libssl.3.dylib\0",
                ];
                let mut h = ptr::null_mut();
                for name in candidates {
                    h = dlopen(name.as_ptr() as *const c_char, RTLD_LAZY);
                    if !h.is_null() {
                        break;
                    }
                }
                if h.is_null() {
                    return None;
                }
                macro_rules! sym {
                    ($s:literal) => {{
                        let p = dlsym(h, concat!($s, "\0").as_ptr() as *const c_char);
                        if p.is_null() {
                            return None;
                        }
                        std::mem::transmute(p)
                    }};
                }
                Some(OpenSslFns {
                    tls_client_method: sym!("TLS_client_method"),
                    ctx_new: sym!("SSL_CTX_new"),
                    ctx_free: sym!("SSL_CTX_free"),
                    ctx_set_default_verify_paths: sym!("SSL_CTX_set_default_verify_paths"),
                    ctx_set_verify: sym!("SSL_CTX_set_verify"),
                    ssl_new: sym!("SSL_new"),
                    ssl_free: sym!("SSL_free"),
                    ssl_set_fd: sym!("SSL_set_fd"),
                    ssl_ctrl: sym!("SSL_ctrl"),
                    ssl_connect: sym!("SSL_connect"),
                    ssl_read: sym!("SSL_read"),
                    ssl_write: sym!("SSL_write"),
                    ssl_shutdown: sym!("SSL_shutdown"),
                })
            })
            .as_ref()
    }

    pub struct TlsTransport {
        _stream: TcpStream,
        ctx: *mut c_void,
        ssl: *mut c_void,
        fns: &'static OpenSslFns,
        closed: bool,
    }
    unsafe impl Send for TlsTransport {}

    impl TlsTransport {
        pub fn handshake(
            stream: TcpStream,
            host: &str,
            allow_insecure: bool,
        ) -> Result<Self, i64> {
            let fns = load_openssl().ok_or(501i64)?;
            unsafe {
                let method = (fns.tls_client_method)();
                let ctx = (fns.ctx_new)(method);
                if ctx.is_null() {
                    return Err(525);
                }
                if allow_insecure {
                    (fns.ctx_set_verify)(ctx, SSL_VERIFY_NONE, ptr::null());
                } else {
                    (fns.ctx_set_default_verify_paths)(ctx);
                    (fns.ctx_set_verify)(ctx, SSL_VERIFY_PEER, ptr::null());
                }
                let ssl = (fns.ssl_new)(ctx);
                if ssl.is_null() {
                    (fns.ctx_free)(ctx);
                    return Err(525);
                }
                if let Ok(chost) = CString::new(host) {
                    (fns.ssl_ctrl)(
                        ssl,
                        SSL_CTRL_SET_TLSEXT_HOSTNAME,
                        TLSEXT_NAMETYPE_HOST_NAME,
                        chost.as_ptr() as *mut c_void,
                    );
                }
                (fns.ssl_set_fd)(ssl, stream.as_raw_fd());
                if (fns.ssl_connect)(ssl) != 1 {
                    (fns.ssl_free)(ssl);
                    (fns.ctx_free)(ctx);
                    return Err(526);
                }
                Ok(Self {
                    _stream: stream,
                    ctx,
                    ssl,
                    fns,
                    closed: false,
                })
            }
        }

        pub fn shutdown(&mut self) {
            if self.closed {
                return;
            }
            self.closed = true;
            unsafe {
                (self.fns.ssl_shutdown)(self.ssl);
                (self.fns.ssl_free)(self.ssl);
                (self.fns.ctx_free)(self.ctx);
            }
        }
    }

    impl Drop for TlsTransport {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl Write for TlsTransport {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let n = unsafe {
                (self.fns.ssl_write)(self.ssl, buf.as_ptr() as *const c_void, buf.len() as c_int)
            };
            if n <= 0 {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "SSL_write failed"))
            } else {
                Ok(n as usize)
            }
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Read for TlsTransport {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if buf.is_empty() {
                return Ok(0);
            }
            let n = unsafe {
                (self.fns.ssl_read)(self.ssl, buf.as_mut_ptr() as *mut c_void, buf.len() as c_int)
            };
            if n <= 0 {
                Ok(0)
            } else {
                Ok(n as usize)
            }
        }
    }
}

pub(crate) use backend::TlsTransport;

// ============================================================================
// Public RAII `std.tls` Handle & HTTPS Helper Functions (`div_abi_v1` additive)
// ============================================================================

pub struct DivTlsStream {
    reader: Option<BufReader<TlsTransport>>,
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

fn tls_connect_inner(host: &str, port: i64, allow_insecure: bool) -> Result<DivTlsStream, i64> {
    if host.is_empty() || !(1..=65535).contains(&port) {
        return Err(400);
    }
    let addr = format!("{host}:{port}");
    let stream = TcpStream::connect(&addr).map_err(|_| 503i64)?;
    let _ = stream.set_nodelay(true);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let tls = TlsTransport::handshake(stream, host, allow_insecure)?;
    Ok(DivTlsStream {
        reader: Some(BufReader::new(tls)),
    })
}

fn parse_https_url(raw: &str) -> Result<(String, u16, String), i64> {
    let trimmed = raw.trim();
    let rest = trimmed.strip_prefix("https://").ok_or(400i64)?;
    let (hostport, path) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx..]),
        None => (rest, "/"),
    };
    if hostport.is_empty() {
        return Err(400);
    }
    let (host, port) = match hostport.rfind(':') {
        Some(c) => {
            let p: u16 = hostport[c + 1..].parse().map_err(|_| 400i64)?;
            (hostport[..c].to_string(), p)
        }
        None => (hostport.to_string(), 443),
    };
    if host.is_empty() {
        return Err(400);
    }
    Ok((host, port, path.to_string()))
}

fn run_https_request(
    url: &str,
    method: &str,
    body: Option<(&[u8], &str)>,
    allow_insecure: bool,
) -> Result<Vec<u8>, i64> {
    let (host, port, path) = parse_https_url(url)?;
    let mut tls_stream = tls_connect_inner(&host, port as i64, allow_insecure)?;
    let Some(ref mut reader) = tls_stream.reader else {
        return Err(502);
    };

    let mut req = Vec::with_capacity(256 + body.map(|(b, _)| b.len()).unwrap_or(0));
    let _ = write!(
        req,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: DIV/1.1.0\r\nConnection: close\r\n"
    );
    if let Some((b, ct)) = body {
        let _ = write!(
            req,
            "Content-Type: {ct}\r\nContent-Length: {}\r\n\r\n",
            b.len()
        );
        req.extend_from_slice(b);
    } else {
        req.extend_from_slice(b"\r\n");
    }

    reader.get_mut().write_all(&req).map_err(|_| 502i64)?;
    reader.get_mut().flush().map_err(|_| 502i64)?;

    let mut resp = Vec::with_capacity(4096);
    let mut tmp = [0u8; 4096];
    loop {
        match reader.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => {
                resp.extend_from_slice(&tmp[..n]);
                if resp.len() > 16 * 1024 * 1024 {
                    break;
                }
            }
            Err(ref e) if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut => break,
            Err(_) => {
                if !resp.is_empty() {
                    break;
                }
                return Err(502);
            }
        }
    }

    // Extract HTTP status, optional Content-Length / chunked framing, and body cleanly
    let Some(hdr_end) = resp.windows(4).position(|w| w == b"\r\n\r\n") else {
        return Err(502);
    };
    let headers_str = std::str::from_utf8(&resp[..hdr_end]).unwrap_or("");
    let status_line = headers_str.lines().next().unwrap_or("");
    let status_code: i64 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(502);
    if status_code >= 400 {
        return Err(status_code);
    }
    let mut content_length: Option<usize> = None;
    let mut is_chunked = false;
    for line in headers_str.lines().skip(1) {
        if let Some((k, v)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("content-length") {
                content_length = v.trim().parse::<usize>().ok();
            } else if k.trim().eq_ignore_ascii_case("transfer-encoding")
                && v.to_ascii_lowercase().contains("chunked")
            {
                is_chunked = true;
            }
        }
    }
    let raw_body = &resp[hdr_end + 4..];
    if is_chunked {
        let mut decoded = Vec::new();
        let mut pos = 0usize;
        while pos < raw_body.len() {
            let Some(rn) = raw_body[pos..].windows(2).position(|w| w == b"\r\n") else {
                break;
            };
            let size_hex = std::str::from_utf8(&raw_body[pos..pos + rn])
                .unwrap_or("0")
                .split(';')
                .next()
                .unwrap_or("0")
                .trim();
            let chunk_len = usize::from_str_radix(size_hex, 16).unwrap_or(0);
            pos += rn + 2;
            if chunk_len == 0 || pos + chunk_len > raw_body.len() {
                break;
            }
            decoded.extend_from_slice(&raw_body[pos..pos + chunk_len]);
            pos += chunk_len + 2;
        }
        return Ok(decoded);
    }
    if let Some(cl) = content_length {
        return Ok(raw_body[..raw_body.len().min(cl)].to_vec());
    }
    Ok(raw_body.to_vec())
}

// ============================================================================
// Exported C-ABI Symbols (`div_abi_v1` additive — 9 symbols!)
// ============================================================================

#[no_mangle]
pub extern "C" fn div_rt_tls_connect(
    out: *mut DivResult,
    host_ptr: *const u8,
    host_len: usize,
    port: i64,
) {
    let host = String::from_utf8_lossy(unsafe { read_str_bytes(host_ptr, host_len) }).into_owned();
    match tls_connect_inner(&host, port, false) {
        Ok(s) => {
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(s));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_connect_insecure(
    out: *mut DivResult,
    host_ptr: *const u8,
    host_len: usize,
    port: i64,
) {
    let host = String::from_utf8_lossy(unsafe { read_str_bytes(host_ptr, host_len) }).into_owned();
    match tls_connect_inner(&host, port, true) {
        Ok(s) => {
            crate::track_owned_alloc();
            let raw = Box::into_raw(Box::new(s));
            unsafe { write_ok(out, raw as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_write(
    out: *mut DivResult,
    stream: *mut DivTlsStream,
    data_ptr: *const u8,
    data_len: usize,
) {
    if stream.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(ref mut reader) = (unsafe { &mut (*stream).reader }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let data = unsafe { read_str_bytes(data_ptr, data_len) };
    match reader.get_mut().write_all(data).and_then(|_| reader.get_mut().flush()) {
        Ok(()) => unsafe { write_ok(out, data.len() as u64) },
        Err(_) => unsafe { write_err(out, 502) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_read_line(out: *mut DivResult, stream: *mut DivTlsStream) {
    if stream.is_null() {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(ref mut reader) = (unsafe { &mut (*stream).reader }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let mut line = String::new();
    match reader.read_line(&mut line) {
        Ok(_) => {
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            let s = div_rt_str_from(trimmed.as_ptr(), trimmed.len());
            unsafe { write_ok(out, s as u64) };
        }
        Err(_) => unsafe { write_err(out, 502) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_read_bytes(
    out: *mut DivResult,
    stream: *mut DivTlsStream,
    max_len: i64,
) {
    if stream.is_null() || max_len <= 0 {
        unsafe { write_err(out, 400) };
        return;
    }
    let Some(ref mut reader) = (unsafe { &mut (*stream).reader }) else {
        unsafe { write_err(out, 502) };
        return;
    };
    let cap = (max_len as usize).min(16 * 1024 * 1024);
    let mut buf = vec![0u8; cap];
    match reader.read(&mut buf) {
        Ok(n) => {
            let s = div_rt_str_from(buf.as_ptr(), n);
            unsafe { write_ok(out, s as u64) };
        }
        Err(_) => unsafe { write_err(out, 502) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_close(stream: *mut DivTlsStream) {
    if stream.is_null() {
        return;
    }
    crate::track_owned_free();
    let mut boxed = unsafe { Box::from_raw(stream) };
    if let Some(mut reader) = boxed.reader.take() {
        reader.get_mut().shutdown();
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_https_get(out: *mut DivResult, url_ptr: *const u8, url_len: usize) {
    let url = String::from_utf8_lossy(unsafe { read_str_bytes(url_ptr, url_len) }).into_owned();
    match run_https_request(&url, "GET", None, false) {
        Ok(body) => {
            let s = div_rt_str_from(body.as_ptr(), body.len());
            unsafe { write_ok(out, s as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_https_get_insecure(
    out: *mut DivResult,
    url_ptr: *const u8,
    url_len: usize,
) {
    let url = String::from_utf8_lossy(unsafe { read_str_bytes(url_ptr, url_len) }).into_owned();
    match run_https_request(&url, "GET", None, true) {
        Ok(body) => {
            let s = div_rt_str_from(body.as_ptr(), body.len());
            unsafe { write_ok(out, s as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[no_mangle]
pub extern "C" fn div_rt_tls_https_post(
    out: *mut DivResult,
    url_ptr: *const u8,
    url_len: usize,
    body_ptr: *const u8,
    body_len: usize,
    ct_ptr: *const u8,
    ct_len: usize,
) {
    let url = String::from_utf8_lossy(unsafe { read_str_bytes(url_ptr, url_len) }).into_owned();
    let body = unsafe { read_str_bytes(body_ptr, body_len) };
    let ct = String::from_utf8_lossy(unsafe { read_str_bytes(ct_ptr, ct_len) }).into_owned();
    match run_https_request(&url, "POST", Some((body, &ct)), false) {
        Ok(resp) => {
            let s = div_rt_str_from(resp.as_ptr(), resp.len());
            unsafe { write_ok(out, s as u64) };
        }
        Err(code) => unsafe { write_err(out, code) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_url_parser_validates_strict_https_scheme() {
        let (h, p, path) = parse_https_url("https://api.divlang.dev/v1/health").unwrap();
        assert_eq!(h, "api.divlang.dev");
        assert_eq!(p, 443);
        assert_eq!(path, "/v1/health");

        let (h2, p2, path2) = parse_https_url("https://127.0.0.1:8443").unwrap();
        assert_eq!(h2, "127.0.0.1");
        assert_eq!(p2, 8443);
        assert_eq!(path2, "/");

        assert_eq!(parse_https_url("http://insecure.local/test"), Err(400));
        assert_eq!(parse_https_url("not-a-url"), Err(400));
    }
}
