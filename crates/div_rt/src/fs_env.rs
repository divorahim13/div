use crate::collections::div_rt_str_from;
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::Path;
use std::slice;

/// Maps `std::io::Error` into clean HTTP-style numeric status codes for DIV `Result<T, i64>`.
fn io_err_code(err: &std::io::Error) -> u64 {
    match err.kind() {
        ErrorKind::NotFound => 404,
        ErrorKind::PermissionDenied => 403,
        ErrorKind::AlreadyExists => 409,
        ErrorKind::InvalidInput => 400,
        _ => 500,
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
// `std.fs` — Native File I/O Returning DIV `sret` `Result<T, i64>` (`[tag, val]`)
// ============================================================================

/// `fs.read_to_string(path) -> Result<String, i64>`
#[no_mangle]
pub extern "C" fn div_rt_fs_read_to_string(out_res: *mut u64, path_ptr: *const u8, path_len: usize) {
    let path = unsafe { bytes_to_str(path_ptr, path_len) };
    match fs::read(path) {
        Ok(bytes) => {
            let s = div_rt_str_from(bytes.as_ptr(), bytes.len());
            unsafe { write_result(out_res, 0, s as u64) };
        }
        Err(err) => {
            unsafe { write_result(out_res, 1, io_err_code(&err)) };
        }
    }
}

/// `fs.write_string(path, content) -> Result<i64, i64>` (Ok = bytes written)
#[no_mangle]
pub extern "C" fn div_rt_fs_write_string(
    out_res: *mut u64,
    path_ptr: *const u8,
    path_len: usize,
    data_ptr: *const u8,
    data_len: usize,
) {
    let path = unsafe { bytes_to_str(path_ptr, path_len) };
    let data = if data_ptr.is_null() || data_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data_ptr, data_len) }
    };
    match fs::write(path, data) {
        Ok(()) => unsafe { write_result(out_res, 0, data.len() as u64) },
        Err(err) => unsafe { write_result(out_res, 1, io_err_code(&err)) },
    }
}

/// `fs.append_string(path, content) -> Result<i64, i64>` (Ok = bytes appended)
#[no_mangle]
pub extern "C" fn div_rt_fs_append_string(
    out_res: *mut u64,
    path_ptr: *const u8,
    path_len: usize,
    data_ptr: *const u8,
    data_len: usize,
) {
    let path = unsafe { bytes_to_str(path_ptr, path_len) };
    let data = if data_ptr.is_null() || data_len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(data_ptr, data_len) }
    };
    let res = OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .and_then(|mut f| f.write_all(data));
    match res {
        Ok(()) => unsafe { write_result(out_res, 0, data.len() as u64) },
        Err(err) => unsafe { write_result(out_res, 1, io_err_code(&err)) },
    }
}

/// `fs.exists(path) -> bool`
#[no_mangle]
pub extern "C" fn div_rt_fs_exists(path_ptr: *const u8, path_len: usize) -> u8 {
    let path = unsafe { bytes_to_str(path_ptr, path_len) };
    if Path::new(path).exists() { 1 } else { 0 }
}

/// `fs.remove(path) -> Result<i64, i64>`
#[no_mangle]
pub extern "C" fn div_rt_fs_remove(out_res: *mut u64, path_ptr: *const u8, path_len: usize) {
    let path = unsafe { bytes_to_str(path_ptr, path_len) };
    match fs::remove_file(path) {
        Ok(()) => unsafe { write_result(out_res, 0, 1) },
        Err(err) => unsafe { write_result(out_res, 1, io_err_code(&err)) },
    }
}

// ============================================================================
// `std.env` — OS Environment Variables, CLI Arguments & Working Directory
// ============================================================================

/// `env.get(key) -> Result<String, i64>`
#[no_mangle]
pub extern "C" fn div_rt_env_get(out_res: *mut u64, key_ptr: *const u8, key_len: usize) {
    let key = unsafe { bytes_to_str(key_ptr, key_len) };
    match env::var(key) {
        Ok(val) => {
            let s = div_rt_str_from(val.as_ptr(), val.len());
            unsafe { write_result(out_res, 0, s as u64) };
        }
        Err(_) => unsafe { write_result(out_res, 1, 404) },
    }
}

/// `env.set(key, val) -> void`
#[no_mangle]
pub extern "C" fn div_rt_env_set(
    key_ptr: *const u8,
    key_len: usize,
    val_ptr: *const u8,
    val_len: usize,
) {
    let key = unsafe { bytes_to_str(key_ptr, key_len) };
    let val = unsafe { bytes_to_str(val_ptr, val_len) };
    if !key.is_empty() {
        env::set_var(key, val);
    }
}

/// `env.args_count() -> i64`
#[no_mangle]
pub extern "C" fn div_rt_env_args_count() -> i64 {
    env::args().len() as i64
}

/// `env.arg(index: i64) -> Result<String, i64>`
#[no_mangle]
pub extern "C" fn div_rt_env_arg(out_res: *mut u64, index: i64) {
    if index < 0 {
        unsafe { write_result(out_res, 1, 404) };
        return;
    }
    match env::args().nth(index as usize) {
        Some(a) => {
            let s = div_rt_str_from(a.as_ptr(), a.len());
            unsafe { write_result(out_res, 0, s as u64) };
        }
        None => unsafe { write_result(out_res, 1, 404) },
    }
}

/// `env.cwd() -> Result<String, i64>`
#[no_mangle]
pub extern "C" fn div_rt_env_cwd(out_res: *mut u64) {
    match env::current_dir() {
        Ok(p) => {
            let text = p.to_string_lossy();
            let s = div_rt_str_from(text.as_ptr(), text.len());
            unsafe { write_result(out_res, 0, s as u64) };
        }
        Err(err) => unsafe { write_result(out_res, 1, io_err_code(&err)) },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{div_rt_str_equals, div_rt_str_free, DivString};

    #[test]
    fn runtime_fs_and_env_roundtrip() {
        let tmp = env::temp_dir().join(format!("div_rt_fs_test_{}.txt", std::process::id()));
        let path_str = tmp.to_string_lossy().into_owned();
        let mut res = [0u64; 2];

        div_rt_fs_write_string(
            res.as_mut_ptr(),
            path_str.as_ptr(),
            path_str.len(),
            b"DIV ".as_ptr(),
            4,
        );
        assert_eq!(res[0], 0);
        assert_eq!(res[1], 4);
        assert_eq!(div_rt_fs_exists(path_str.as_ptr(), path_str.len()), 1);

        div_rt_fs_append_string(
            res.as_mut_ptr(),
            path_str.as_ptr(),
            path_str.len(),
            b"v0.4".as_ptr(),
            4,
        );
        assert_eq!(res[0], 0);

        div_rt_fs_read_to_string(res.as_mut_ptr(), path_str.as_ptr(), path_str.len());
        assert_eq!(res[0], 0);
        let s = res[1] as *mut DivString;
        assert_eq!(div_rt_str_equals(s, b"DIV v0.4".as_ptr(), 8), 1);
        div_rt_str_free(s);

        div_rt_fs_remove(res.as_mut_ptr(), path_str.as_ptr(), path_str.len());
        assert_eq!(res[0], 0);
        assert_eq!(div_rt_fs_exists(path_str.as_ptr(), path_str.len()), 0);

        // Missing file -> Err(404)
        div_rt_fs_read_to_string(res.as_mut_ptr(), path_str.as_ptr(), path_str.len());
        assert_eq!(res[0], 1);
        assert_eq!(res[1], 404);

        // Env set + get
        let k = "DIV_RT_UNIT_TEST_KEY";
        let v = "hello_div_env";
        div_rt_env_set(k.as_ptr(), k.len(), v.as_ptr(), v.len());
        div_rt_env_get(res.as_mut_ptr(), k.as_ptr(), k.len());
        assert_eq!(res[0], 0);
        let es = res[1] as *mut DivString;
        assert_eq!(div_rt_str_equals(es, v.as_ptr(), v.len()), 1);
        div_rt_str_free(es);

        // CWD
        div_rt_env_cwd(res.as_mut_ptr());
        assert_eq!(res[0], 0);
        let cwd_s = res[1] as *mut DivString;
        assert!(unsafe { (*cwd_s).len } > 0);
        div_rt_str_free(cwd_s);
    }
}
