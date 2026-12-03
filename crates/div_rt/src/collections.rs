use std::alloc::{alloc, dealloc, realloc, Layout};
use std::collections::HashMap;
use std::io::{self, Write};
use std::slice;

// ============================================================================
// 1. Dynamic Owned `String` (`DivString`) — Offset 0 is `len` (1-instruction read!)
// ============================================================================

#[repr(C)]
pub struct DivString {
    pub len: i64,
    pub cap: i64,
    pub ptr: *mut u8,
}

impl DivString {
    fn ensure_cap(&mut self, needed: usize) {
        if needed <= self.cap as usize {
            return;
        }
        let new_cap = (self.cap as usize * 2).max(needed).max(32);
        let new_ptr = if self.ptr.is_null() || self.cap == 0 {
            let layout = Layout::from_size_align(new_cap, 8).unwrap();
            unsafe { alloc(layout) }
        } else {
            let old_layout = Layout::from_size_align(self.cap as usize, 8).unwrap();
            unsafe { realloc(self.ptr, old_layout, new_cap) }
        };
        assert!(!new_ptr.is_null(), "DIV String out of memory");
        self.ptr = new_ptr;
        self.cap = new_cap as i64;
    }

    fn push_bytes(&mut self, bytes: &[u8]) {
        let cur = self.len as usize;
        let needed = cur + bytes.len();
        self.ensure_cap(needed);
        unsafe {
            std::ptr::copy_nonoverlapping(bytes.as_ptr(), self.ptr.add(cur), bytes.len());
        }
        self.len = needed as i64;
    }

    pub fn as_bytes(&self) -> &[u8] {
        if self.ptr.is_null() || self.len <= 0 {
            &[]
        } else {
            unsafe { slice::from_raw_parts(self.ptr, self.len as usize) }
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_str_new() -> *mut DivString {
    crate::track_owned_alloc();
    Box::into_raw(Box::new(DivString {
        len: 0,
        cap: 0,
        ptr: std::ptr::null_mut(),
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_str_from(ptr: *const u8, len: usize) -> *mut DivString {
    crate::track_owned_alloc();
    let mut s = Box::new(DivString {
        len: 0,
        cap: 0,
        ptr: std::ptr::null_mut(),
    });
    if !ptr.is_null() && len > 0 {
        let bytes = unsafe { slice::from_raw_parts(ptr, len) };
        s.push_bytes(bytes);
    }
    Box::into_raw(s)
}

#[no_mangle]
pub extern "C" fn div_rt_str_push_str(s: *mut DivString, ptr: *const u8, len: usize) {
    if s.is_null() || ptr.is_null() || len == 0 {
        return;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    unsafe { (*s).push_bytes(bytes) };
}

#[no_mangle]
pub extern "C" fn div_rt_str_push_string(dst: *mut DivString, src: *const DivString) {
    if dst.is_null() || src.is_null() {
        return;
    }
    let copy = unsafe { (*src).as_bytes().to_vec() };
    unsafe { (*dst).push_bytes(&copy) };
}

#[no_mangle]
pub extern "C" fn div_rt_str_push_i64(s: *mut DivString, val: i64) {
    if s.is_null() {
        return;
    }
    let formatted = val.to_string();
    unsafe { (*s).push_bytes(formatted.as_bytes()) };
}

#[no_mangle]
pub extern "C" fn div_rt_str_equals(s: *const DivString, ptr: *const u8, len: usize) -> u8 {
    if s.is_null() {
        return 0;
    }
    let other = if ptr.is_null() || len == 0 {
        &[]
    } else {
        unsafe { slice::from_raw_parts(ptr, len) }
    };
    let eq = unsafe { (*s).as_bytes() == other };
    if eq { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn div_rt_str_contains(s: *const DivString, ptr: *const u8, len: usize) -> u8 {
    if s.is_null() {
        return 0;
    }
    if ptr.is_null() || len == 0 {
        return 1;
    }
    let hay = unsafe { (*s).as_bytes() };
    let needle = unsafe { slice::from_raw_parts(ptr, len) };
    let found = hay.windows(needle.len()).any(|w| w == needle);
    if found { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn div_rt_print_string(s: *const DivString) {
    if s.is_null() {
        return;
    }
    let bytes = unsafe { (*s).as_bytes() };
    let _ = io::stdout().write_all(bytes);
}

#[no_mangle]
pub extern "C" fn div_rt_str_free(s: *mut DivString) {
    if s.is_null() {
        return;
    }
    crate::track_owned_free();
    unsafe {
        let boxed = Box::from_raw(s);
        if !boxed.ptr.is_null() && boxed.cap > 0 {
            let layout = Layout::from_size_align(boxed.cap as usize, 8).unwrap();
            dealloc(boxed.ptr, layout);
        }
    }
}

// ============================================================================
// 2. Dynamic `Vec<T>` (`DivVec`) — Uniform 8-byte slots (`len` @ 0, `cap` @ 8, `data` @ 16)
// ============================================================================

/// Optional C-ABI element destructor stored in heap containers (`Vec<T>`, `HashMap<K, V>`).
pub type DivElemDropFn = extern "C" fn(*mut u8);

#[inline]
unsafe fn decode_drop_fn(raw: *const u8) -> Option<DivElemDropFn> {
    if raw.is_null() {
        None
    } else {
        Some(std::mem::transmute::<*const u8, DivElemDropFn>(raw))
    }
}

#[repr(C)]
pub struct DivVec {
    pub len: i64,
    pub cap: i64,
    pub data: *mut u64,
    pub elem_drop: Option<DivElemDropFn>,
}

#[no_mangle]
pub extern "C" fn div_rt_vec_new() -> *mut DivVec {
    div_rt_vec_new_with_drop(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn div_rt_vec_new_with_drop(elem_drop: *const u8) -> *mut DivVec {
    let cap = 16usize;
    let layout = Layout::array::<u64>(cap).unwrap();
    let data = unsafe { alloc(layout) as *mut u64 };
    assert!(!data.is_null(), "DIV Vec allocation failed");
    crate::track_owned_alloc();
    Box::into_raw(Box::new(DivVec {
        len: 0,
        cap: cap as i64,
        data,
        elem_drop: unsafe { decode_drop_fn(elem_drop) },
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_vec_push(v: *mut DivVec, val_bits: u64) {
    assert!(!v.is_null());
    let vec = unsafe { &mut *v };
    if vec.len >= vec.cap {
        let old_cap = vec.cap as usize;
        let new_cap = (old_cap * 2).max(16);
        let old_layout = Layout::array::<u64>(old_cap).unwrap();
        let new_data =
            unsafe { realloc(vec.data as *mut u8, old_layout, new_cap * 8) as *mut u64 };
        assert!(!new_data.is_null(), "DIV Vec grow failed");
        vec.data = new_data;
        vec.cap = new_cap as i64;
    }
    unsafe {
        *vec.data.add(vec.len as usize) = val_bits;
    }
    vec.len += 1;
}

/// Overwrites `vec[idx] = val_bits`, deterministically dropping the previous owned element if present!
#[no_mangle]
pub extern "C" fn div_rt_vec_set(v: *mut DivVec, idx: i64, val_bits: u64) {
    assert!(!v.is_null());
    let vec = unsafe { &mut *v };
    assert!(
        idx >= 0 && idx < vec.len,
        "DIV Vec index out of bounds: idx={} len={}",
        idx,
        vec.len
    );
    unsafe {
        let slot = vec.data.add(idx as usize);
        let old_bits = *slot;
        if old_bits != 0 && old_bits != val_bits {
            if let Some(drop_fn) = vec.elem_drop {
                drop_fn(old_bits as *mut u8);
            }
        }
        *slot = val_bits;
    }
}

#[no_mangle]
pub extern "C" fn div_rt_vec_pop(v: *mut DivVec) -> u64 {
    assert!(!v.is_null());
    let vec = unsafe { &mut *v };
    if vec.len <= 0 {
        return 0;
    }
    vec.len -= 1;
    unsafe { *vec.data.add(vec.len as usize) }
}

#[no_mangle]
pub extern "C" fn div_rt_vec_free(v: *mut DivVec) {
    if v.is_null() {
        return;
    }
    crate::track_owned_free();
    unsafe {
        let boxed = Box::from_raw(v);
        if let Some(drop_fn) = boxed.elem_drop {
            if !boxed.data.is_null() && boxed.len > 0 {
                for i in 0..(boxed.len as usize) {
                    let bits = *boxed.data.add(i);
                    if bits != 0 {
                        drop_fn(bits as *mut u8);
                    }
                }
            }
        }
        if !boxed.data.is_null() && boxed.cap > 0 {
            let layout = Layout::array::<u64>(boxed.cap as usize).unwrap();
            dealloc(boxed.data as *mut u8, layout);
        }
    }
}

// ============================================================================
// 3. Fast O(1) `HashMap<K, V>` (`DivMapStr` & `DivMapI64`)
// ============================================================================

pub struct DivMapStr {
    inner: HashMap<Vec<u8>, u64>,
    val_drop: Option<DivElemDropFn>,
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_new() -> *mut DivMapStr {
    div_rt_map_str_new_with_drop(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_new_with_drop(val_drop: *const u8) -> *mut DivMapStr {
    crate::track_owned_alloc();
    Box::into_raw(Box::new(DivMapStr {
        inner: HashMap::new(),
        val_drop: unsafe { decode_drop_fn(val_drop) },
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_set(
    m: *mut DivMapStr,
    kptr: *const u8,
    klen: usize,
    val_bits: u64,
) {
    assert!(!m.is_null());
    let key = unsafe { slice::from_raw_parts(kptr, klen) }.to_vec();
    let map = unsafe { &mut *m };
    if let Some(old_bits) = map.inner.insert(key, val_bits) {
        if old_bits != 0 && old_bits != val_bits {
            if let Some(drop_fn) = map.val_drop {
                drop_fn(old_bits as *mut u8);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_get(m: *const DivMapStr, kptr: *const u8, klen: usize) -> u64 {
    if m.is_null() {
        return 0;
    }
    let key = unsafe { slice::from_raw_parts(kptr, klen) };
    unsafe { (*m).inner.get(key).copied().unwrap_or(0) }
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_has(m: *const DivMapStr, kptr: *const u8, klen: usize) -> u8 {
    if m.is_null() {
        return 0;
    }
    let key = unsafe { slice::from_raw_parts(kptr, klen) };
    let exists = unsafe { (*m).inner.contains_key(key) };
    if exists { 1 } else { 0 }
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_len(m: *const DivMapStr) -> i64 {
    if m.is_null() {
        return 0;
    }
    unsafe { (*m).inner.len() as i64 }
}

#[no_mangle]
pub extern "C" fn div_rt_map_str_free(m: *mut DivMapStr) {
    if !m.is_null() {
        crate::track_owned_free();
        let boxed = unsafe { Box::from_raw(m) };
        if let Some(drop_fn) = boxed.val_drop {
            for bits in boxed.inner.into_values() {
                if bits != 0 {
                    drop_fn(bits as *mut u8);
                }
            }
        }
    }
}

pub struct DivMapI64 {
    inner: HashMap<i64, u64>,
    val_drop: Option<DivElemDropFn>,
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_new() -> *mut DivMapI64 {
    div_rt_map_i64_new_with_drop(std::ptr::null())
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_new_with_drop(val_drop: *const u8) -> *mut DivMapI64 {
    crate::track_owned_alloc();
    Box::into_raw(Box::new(DivMapI64 {
        inner: HashMap::new(),
        val_drop: unsafe { decode_drop_fn(val_drop) },
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_set(m: *mut DivMapI64, key: i64, val_bits: u64) {
    assert!(!m.is_null());
    let map = unsafe { &mut *m };
    if let Some(old_bits) = map.inner.insert(key, val_bits) {
        if old_bits != 0 && old_bits != val_bits {
            if let Some(drop_fn) = map.val_drop {
                drop_fn(old_bits as *mut u8);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_get(m: *const DivMapI64, key: i64) -> u64 {
    if m.is_null() {
        return 0;
    }
    unsafe { (*m).inner.get(&key).copied().unwrap_or(0) }
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_has(m: *const DivMapI64, key: i64) -> u8 {
    if m.is_null() {
        return 0;
    }
    if unsafe { (*m).inner.contains_key(&key) } {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_len(m: *const DivMapI64) -> i64 {
    if m.is_null() {
        return 0;
    }
    unsafe { (*m).inner.len() as i64 }
}

#[no_mangle]
pub extern "C" fn div_rt_map_i64_free(m: *mut DivMapI64) {
    if !m.is_null() {
        crate::track_owned_free();
        let boxed = unsafe { Box::from_raw(m) };
        if let Some(drop_fn) = boxed.val_drop {
            for bits in boxed.inner.into_values() {
                if bits != 0 {
                    drop_fn(bits as *mut u8);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    static TEST_DROPPED_COUNT: AtomicI64 = AtomicI64::new(0);

    extern "C" fn counting_str_drop(ptr: *mut u8) {
        TEST_DROPPED_COUNT.fetch_add(1, Ordering::SeqCst);
        div_rt_str_free(ptr as *mut DivString);
    }

    #[test]
    fn runtime_string_vec_and_hashmap_work_cleanly() {
        // String
        let s = div_rt_str_from(b"Hello".as_ptr(), 5);
        div_rt_str_push_str(s, b", DIV ".as_ptr(), 6);
        div_rt_str_push_i64(s, 2026);
        assert_eq!(div_rt_str_equals(s, b"Hello, DIV 2026".as_ptr(), 15), 1);
        assert_eq!(div_rt_str_contains(s, b"DIV".as_ptr(), 3), 1);
        div_rt_str_free(s);

        // Vec
        let v = div_rt_vec_new();
        for i in 0..50_u64 {
            div_rt_vec_push(v, i * 2);
        }
        assert_eq!(unsafe { (*v).len }, 50);
        assert_eq!(div_rt_vec_pop(v), 98);
        div_rt_vec_free(v);

        // HashMap<str, i64>
        let m = div_rt_map_str_new();
        div_rt_map_str_set(m, b"divo".as_ptr(), 4, 120);
        assert_eq!(div_rt_map_str_has(m, b"divo".as_ptr(), 4), 1);
        assert_eq!(div_rt_map_str_get(m, b"divo".as_ptr(), 4), 120);
        assert_eq!(div_rt_map_str_len(m), 1);
        div_rt_map_str_free(m);
    }

    #[test]
    fn runtime_recursive_vec_and_hashmap_element_drop() {
        TEST_DROPPED_COUNT.store(0, Ordering::SeqCst);

        // 1. Nested Vec<Vec<String>> + Vec[0] overwrite -> 4 Strings total!
        let outer = div_rt_vec_new_with_drop(div_rt_vec_free as *const u8);
        let inner1 = div_rt_vec_new_with_drop(counting_str_drop as *const u8);
        div_rt_vec_push(inner1, div_rt_str_from(b"alpha".as_ptr(), 5) as u64);
        div_rt_vec_push(inner1, div_rt_str_from(b"beta".as_ptr(), 4) as u64);
        // Overwrite slot 0 -> must drop "alpha" immediately!
        div_rt_vec_set(inner1, 0, div_rt_str_from(b"ALPHA".as_ptr(), 5) as u64);
        assert_eq!(TEST_DROPPED_COUNT.load(Ordering::SeqCst), 1);

        let inner2 = div_rt_vec_new_with_drop(counting_str_drop as *const u8);
        div_rt_vec_push(inner2, div_rt_str_from(b"gamma".as_ptr(), 5) as u64);

        div_rt_vec_push(outer, inner1 as u64);
        div_rt_vec_push(outer, inner2 as u64);
        div_rt_vec_free(outer);
        assert_eq!(TEST_DROPPED_COUNT.load(Ordering::SeqCst), 4);

        // 2. HashMap<str, String> with overwrite + HashMap<i64, String> with overwrite -> 4 more Strings!
        let ms = div_rt_map_str_new_with_drop(counting_str_drop as *const u8);
        div_rt_map_str_set(ms, b"k".as_ptr(), 1, div_rt_str_from(b"old".as_ptr(), 3) as u64);
        div_rt_map_str_set(ms, b"k".as_ptr(), 1, div_rt_str_from(b"new".as_ptr(), 3) as u64);
        assert_eq!(TEST_DROPPED_COUNT.load(Ordering::SeqCst), 5);
        div_rt_map_str_free(ms);
        assert_eq!(TEST_DROPPED_COUNT.load(Ordering::SeqCst), 6);

        let mi = div_rt_map_i64_new_with_drop(counting_str_drop as *const u8);
        div_rt_map_i64_set(mi, 1, div_rt_str_from(b"one".as_ptr(), 3) as u64);
        div_rt_map_i64_set(mi, 1, div_rt_str_from(b"ONE".as_ptr(), 3) as u64);
        div_rt_map_i64_free(mi);
        assert_eq!(TEST_DROPPED_COUNT.load(Ordering::SeqCst), 8);
    }
}
