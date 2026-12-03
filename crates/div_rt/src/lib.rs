pub mod bench;
pub mod collections;
pub mod concurrency;
pub mod fs_env;
pub mod http;
pub mod json;
pub mod net_db;
pub mod pg;
pub mod tls;

use std::alloc::{alloc, dealloc, Layout};
use std::cell::{Cell, RefCell, UnsafeCell};
use std::io::{self, Write};
use std::slice;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::OnceLock;
use std::time::Instant;

static LIVE_OWNED_ALLOCS: AtomicI64 = AtomicI64::new(0);

#[inline]
pub(crate) fn track_owned_alloc() {
    LIVE_OWNED_ALLOCS.fetch_add(1, Ordering::Relaxed);
}

#[inline]
pub(crate) fn track_owned_free() {
    LIVE_OWNED_ALLOCS.fetch_sub(1, Ordering::Relaxed);
}

/// Frozen DIV Stable ABI version identifier (`div_abi_v1` = `1`).
pub const DIV_ABI_VERSION: u32 = 1;

/// Frozen 16-byte C-ABI `Result<T, E>` wire layout (`div_abi_v1`).
/// - `tag == 0` => `Ok(val)`
/// - `tag == 1` => `Err(val)`
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DivResult {
    pub tag: u64,
    pub val: u64,
}

/// Returns the frozen runtime ABI version (`1` for `div_abi_v1`).
#[no_mangle]
pub extern "C" fn div_rt_abi_version() -> u32 {
    DIV_ABI_VERSION
}

/// Returns a NUL-terminated C string containing the DIV runtime SemVer (`"1.0.0\0"`).
#[no_mangle]
pub extern "C" fn div_rt_version_cstr() -> *const u8 {
    concat!(env!("CARGO_PKG_VERSION"), "\0").as_ptr()
}

/// Returns the current number of live heap-owned DIV handles (`String`, `Vec`, `HashMap`, `Table`).
/// Exposed for deterministic zero-leak verification in tests & diagnostics!
#[no_mangle]
pub extern "C" fn div_rt_live_allocs() -> i64 {
    LIVE_OWNED_ALLOCS.load(Ordering::Relaxed)
}

/// Default slab size per thread-local arena chunk (16 MiB — covers massive workloads with 0 syscalls).
const DEFAULT_CHUNK_SIZE: usize = 16 * 1024 * 1024;
const ARENA_ALIGN: usize = 16;

/// Hot-path header exposed to Cranelift-generated native machine code via C ABI.
/// Allows 4-instruction inlined bump-pointer allocation and 1-instruction O(1) region exit!
#[repr(C)]
pub struct ArenaFastHead {
    pub ptr: *mut u8,
    pub end: *mut u8,
    pub chunk_id: usize,
}

struct Chunk {
    base: *mut u8,
    cap: usize,
}

impl Drop for Chunk {
    fn drop(&mut self) {
        if !self.base.is_null() && self.cap > 0 {
            let layout = Layout::from_size_align(self.cap, ARENA_ALIGN).unwrap();
            unsafe { dealloc(self.base, layout) };
        }
    }
}

struct ThreadArena {
    head: ArenaFastHead,
    chunks: Vec<Chunk>,
}

impl ThreadArena {
    fn new() -> Self {
        let mut arena = Self {
            head: ArenaFastHead {
                ptr: std::ptr::null_mut(),
                end: std::ptr::null_mut(),
                chunk_id: 0,
            },
            chunks: Vec::new(),
        };
        arena.push_chunk(DEFAULT_CHUNK_SIZE);
        arena
    }

    fn push_chunk(&mut self, min_size: usize) {
        let cap = min_size.max(DEFAULT_CHUNK_SIZE);
        let layout = Layout::from_size_align(cap, ARENA_ALIGN).unwrap();
        let base = unsafe { alloc(layout) };
        assert!(!base.is_null(), "DIV arena out of memory");
        self.chunks.push(Chunk { base, cap });
        self.head.ptr = base;
        self.head.end = unsafe { base.add(cap) };
        self.head.chunk_id = self.chunks.len() - 1;
    }

    #[inline(never)]
    fn alloc_slow(&mut self, size: usize) -> *mut u8 {
        let aligned_size = (size + 7) & !7;
        // Reuse next pre-allocated chunk if available, otherwise allocate a new chunk
        let next_id = self.head.chunk_id + 1;
        if next_id < self.chunks.len() && self.chunks[next_id].cap >= aligned_size {
            let c = &self.chunks[next_id];
            self.head.ptr = unsafe { c.base.add(aligned_size) };
            self.head.end = unsafe { c.base.add(c.cap) };
            self.head.chunk_id = next_id;
            return c.base;
        }
        self.push_chunk(aligned_size);
        let base = self.head.ptr;
        self.head.ptr = unsafe { base.add(aligned_size) };
        base
    }

    #[inline(never)]
    fn exit_slow(&mut self, saved_ptr: *mut u8, saved_chunk_id: usize) {
        // O(1) rollback across chunks — keep chunks pooled for subsequent requests (zero malloc churn!)
        let c = &self.chunks[saved_chunk_id];
        self.head.ptr = saved_ptr;
        self.head.end = unsafe { c.base.add(c.cap) };
        self.head.chunk_id = saved_chunk_id;
    }
}

thread_local! {
    static THREAD_ARENA: UnsafeCell<ThreadArena> = UnsafeCell::new(ThreadArena::new());
    static TEST_MODE: Cell<bool> = const { Cell::new(false) };
    static TEST_FAILURES: Cell<usize> = const { Cell::new(0) };
    static TEST_FAIL_MSG: RefCell<Option<String>> = const { RefCell::new(None) };
    static TEST_ARENA_SAVED_PTR: Cell<*mut u8> = const { Cell::new(std::ptr::null_mut()) };
    static TEST_ARENA_SAVED_CHUNK: Cell<usize> = const { Cell::new(0) };
}

/// Activates safe test-harness mode and saves an O(1) arena checkpoint before running a DIV `test` block.
pub fn test_begin() {
    TEST_MODE.with(|m| m.set(true));
    TEST_FAILURES.with(|f| f.set(0));
    TEST_FAIL_MSG.with(|msg| *msg.borrow_mut() = None);
    THREAD_ARENA.with(|cell| unsafe {
        let head = &(*cell.get()).head;
        TEST_ARENA_SAVED_PTR.with(|p| p.set(head.ptr));
        TEST_ARENA_SAVED_CHUNK.with(|c| c.set(head.chunk_id));
    });
}

/// Ends a DIV `test` block, rolls back the thread-local arena (even if an assertion exited early!),
/// and returns `Ok(())` on pass or `Err(reason)` on failure.
pub fn test_end() -> Result<(), String> {
    TEST_MODE.with(|m| m.set(false));
    let saved_ptr = TEST_ARENA_SAVED_PTR.with(|p| p.get());
    let saved_chunk = TEST_ARENA_SAVED_CHUNK.with(|c| c.get());
    if !saved_ptr.is_null() {
        THREAD_ARENA.with(|cell| unsafe {
            let arena = &mut *cell.get();
            if arena.head.chunk_id == saved_chunk {
                arena.head.ptr = saved_ptr;
            } else {
                arena.exit_slow(saved_ptr, saved_chunk);
            }
        });
    }
    let fails = TEST_FAILURES.with(|f| f.get());
    let msg = TEST_FAIL_MSG.with(|m| m.borrow_mut().take());
    if fails == 0 {
        Ok(())
    } else {
        Err(msg.unwrap_or_else(|| "assertion failed".to_string()))
    }
}

// ============================================================================
// C-ABI Runtime Functions Linked Directly Into Cranelift JIT & Native Binaries
// ============================================================================

/// Returns pointer to the current thread's `ArenaFastHead` for inlined x86_64 bump allocation.
#[no_mangle]
pub extern "C" fn div_rt_arena_head() -> *mut ArenaFastHead {
    THREAD_ARENA.with(|cell| unsafe { &mut (*cell.get()).head as *mut ArenaFastHead })
}

/// Slow-path allocation called only when a 16 MiB slab fills up.
#[no_mangle]
pub extern "C" fn div_rt_region_alloc_slow(size: usize) -> *mut u8 {
    THREAD_ARENA.with(|cell| unsafe { (*cell.get()).alloc_slow(size) })
}

/// Slow-path region exit called only when allocations spanned multiple 16 MiB slabs.
#[no_mangle]
pub extern "C" fn div_rt_region_exit_slow(saved_ptr: *mut u8, saved_chunk_id: usize) {
    THREAD_ARENA.with(|cell| unsafe { (*cell.get()).exit_slow(saved_ptr, saved_chunk_id) })
}

#[no_mangle]
pub extern "C" fn div_rt_print_str(ptr: *const u8, len: usize) {
    if ptr.is_null() || len == 0 {
        return;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr, len) };
    let _ = io::stdout().write_all(bytes);
}

#[no_mangle]
pub extern "C" fn div_rt_print_i64(v: i64) {
    print!("{}", v);
}

#[no_mangle]
pub extern "C" fn div_rt_print_u64(v: u64) {
    print!("{}", v);
}

#[no_mangle]
pub extern "C" fn div_rt_print_f64(v: f64) {
    print!("{}", v);
}

#[no_mangle]
pub extern "C" fn div_rt_print_bool(v: u8) {
    print!("{}", v != 0);
}

#[no_mangle]
pub extern "C" fn div_rt_print_space() {
    print!(" ");
}

#[no_mangle]
pub extern "C" fn div_rt_print_newline() {
    println!();
    let _ = io::stdout().flush();
}

/// Checks an assertion condition.
/// Returns `0` on pass, or `1` when failing inside `div test` mode (allowing clean early return without UB/abort).
/// Outside `div test`, prints the error and exits with status 1.
#[no_mangle]
pub extern "C" fn div_rt_assert(cond: u8) -> u8 {
    if cond != 0 {
        return 0;
    }
    if TEST_MODE.with(|m| m.get()) {
        TEST_FAILURES.with(|f| f.set(f.get() + 1));
        TEST_FAIL_MSG.with(|m| {
            let mut slot = m.borrow_mut();
            if slot.is_none() {
                *slot = Some("assertion failed".to_string());
            }
        });
        return 1;
    }
    eprintln!("DIV runtime panic: assertion failed!");
    let _ = io::stdout().flush();
    std::process::exit(1);
}

/// Checks an assertion condition with a custom failure message `assert(cond, "reason")`.
#[no_mangle]
pub extern "C" fn div_rt_assert_msg(cond: u8, ptr: *const u8, len: usize) -> u8 {
    if cond != 0 {
        return 0;
    }
    let msg = if !ptr.is_null() && len > 0 {
        let bytes = unsafe { slice::from_raw_parts(ptr, len) };
        String::from_utf8_lossy(bytes).into_owned()
    } else {
        "assertion failed".to_string()
    };
    if TEST_MODE.with(|m| m.get()) {
        TEST_FAILURES.with(|f| f.set(f.get() + 1));
        TEST_FAIL_MSG.with(|m| {
            let mut slot = m.borrow_mut();
            if slot.is_none() {
                *slot = Some(msg);
            }
        });
        return 1;
    }
    eprintln!("DIV runtime panic: assertion failed: {}", msg);
    let _ = io::stdout().flush();
    std::process::exit(1);
}

/// Clean process termination entry exit for standalone DIV `.exe` binaries!
#[no_mangle]
pub extern "C" fn div_rt_exit(code: i32) -> ! {
    let _ = io::stdout().flush();
    std::process::exit(code);
}

static START_TIME: OnceLock<Instant> = OnceLock::new();

/// High-resolution monotonic timer in milliseconds for built-in DIV benchmarking.
#[no_mangle]
pub extern "C" fn div_rt_now_ms() -> f64 {
    let start = START_TIME.get_or_init(Instant::now);
    start.elapsed().as_secs_f64() * 1000.0
}

// ============================================================================
// First-Class Data-Oriented SoA Table (`Table<soa struct>`) Runtime
// ============================================================================

/// Cache-line aligned (64-byte) Structure-of-Arrays table header (`div_abi_v1`).
/// Field offsets are fixed and trusted by Cranelift codegen:
/// - `len`      : offset 0
/// - `cap`      : offset 8
/// - `num_cols` : offset 16
/// - `cols`     : offset 24 (`*mut *mut u8`, pointer to array of `num_cols` column buffers)
#[repr(C)]
pub struct DivSoaTable {
    pub len: i64,
    pub cap: i64,
    pub num_cols: i64,
    pub cols: *mut *mut u8,
}

const SOA_COL_ALIGN: usize = 64; // 64-byte CPU cache line & AVX-512 alignment!

#[no_mangle]
pub extern "C" fn div_rt_table_new(num_cols: i64, cap: i64) -> *mut DivSoaTable {
    let n_cols = num_cols.max(1) as usize;
    let capacity = cap.max(16) as usize;

    let cols_layout = Layout::array::<*mut u8>(n_cols).unwrap();
    let cols_ptr = unsafe { alloc(cols_layout) as *mut *mut u8 };
    assert!(!cols_ptr.is_null(), "DIV SoA table cols allocation failed");

    let col_bytes = capacity * 8;
    let col_layout = Layout::from_size_align(col_bytes, SOA_COL_ALIGN).unwrap();

    for c in 0..n_cols {
        let buf = unsafe { alloc(col_layout) };
        assert!(!buf.is_null(), "DIV SoA column allocation failed");
        unsafe { *cols_ptr.add(c) = buf };
    }

    let table = Box::new(DivSoaTable {
        len: 0,
        cap: capacity as i64,
        num_cols: n_cols as i64,
        cols: cols_ptr,
    });
    track_owned_alloc();
    Box::into_raw(table)
}

#[no_mangle]
pub extern "C" fn div_rt_table_grow(table_ptr: *mut DivSoaTable) {
    assert!(!table_ptr.is_null());
    let table = unsafe { &mut *table_ptr };
    let old_cap = table.cap as usize;
    let new_cap = (old_cap * 2).max(16);
    let n_cols = table.num_cols as usize;

    let old_layout = Layout::from_size_align(old_cap * 8, SOA_COL_ALIGN).unwrap();
    let new_layout = Layout::from_size_align(new_cap * 8, SOA_COL_ALIGN).unwrap();

    for c in 0..n_cols {
        unsafe {
            let old_buf = *table.cols.add(c);
            let new_buf = alloc(new_layout);
            assert!(!new_buf.is_null(), "DIV SoA table grow failed");
            std::ptr::copy_nonoverlapping(old_buf, new_buf, (table.len as usize) * 8);
            dealloc(old_buf, old_layout);
            *table.cols.add(c) = new_buf;
        }
    }
    table.cap = new_cap as i64;
}

#[no_mangle]
pub extern "C" fn div_rt_table_free(table_ptr: *mut DivSoaTable) {
    if table_ptr.is_null() {
        return;
    }
    track_owned_free();
    unsafe {
        let table = Box::from_raw(table_ptr);
        let cap = table.cap as usize;
        let n_cols = table.num_cols as usize;
        let col_layout = Layout::from_size_align(cap * 8, SOA_COL_ALIGN).unwrap();
        for c in 0..n_cols {
            let buf = *table.cols.add(c);
            if !buf.is_null() {
                dealloc(buf, col_layout);
            }
        }
        let cols_layout = Layout::array::<*mut u8>(n_cols).unwrap();
        dealloc(table.cols as *mut u8, cols_layout);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arena_fast_bump_and_o1_reset() {
        let head = div_rt_arena_head();
        unsafe {
            let saved_ptr = (*head).ptr;
            let saved_chunk = (*head).chunk_id;

            // Allocate 1,000,000 × 16-byte structs cleanly inside the arena
            for _ in 0..1_000_000 {
                let p = (*head).ptr;
                let next = p.add(16);
                if next <= (*head).end {
                    (*head).ptr = next;
                } else {
                    let _ = div_rt_region_alloc_slow(16);
                }
            }

            // O(1) region exit restores pointer immediately
            if (*head).chunk_id == saved_chunk {
                (*head).ptr = saved_ptr;
            } else {
                div_rt_region_exit_slow(saved_ptr, saved_chunk);
            }
            assert_eq!((*head).ptr, saved_ptr);
            assert_eq!((*head).chunk_id, saved_chunk);
        }
    }

    #[test]
    fn div_abi_v1_layout_and_offsets_are_frozen() {
        use std::mem::{align_of, offset_of, size_of};
        use crate::collections::{DivString, DivVec};

        // 1. Frozen ABI & runtime SemVer introspection
        assert_eq!(div_rt_abi_version(), 1);
        let ver_ptr = div_rt_version_cstr();
        assert!(!ver_ptr.is_null());
        let ver_cstr = unsafe { std::ffi::CStr::from_ptr(ver_ptr as *const i8) };
        assert_eq!(ver_cstr.to_str().unwrap(), env!("CARGO_PKG_VERSION"));

        // 2. ArenaFastHead (24 B on 64-bit)
        assert_eq!(size_of::<ArenaFastHead>(), 24);
        assert_eq!(align_of::<ArenaFastHead>(), 8);
        assert_eq!(offset_of!(ArenaFastHead, ptr), 0);
        assert_eq!(offset_of!(ArenaFastHead, end), 8);
        assert_eq!(offset_of!(ArenaFastHead, chunk_id), 16);

        // 3. DivString (24 B on 64-bit)
        assert_eq!(size_of::<DivString>(), 24);
        assert_eq!(align_of::<DivString>(), 8);
        assert_eq!(offset_of!(DivString, len), 0);
        assert_eq!(offset_of!(DivString, cap), 8);
        assert_eq!(offset_of!(DivString, ptr), 16);

        // 4. DivVec (32 B on 64-bit)
        assert_eq!(size_of::<DivVec>(), 32);
        assert_eq!(align_of::<DivVec>(), 8);
        assert_eq!(offset_of!(DivVec, len), 0);
        assert_eq!(offset_of!(DivVec, cap), 8);
        assert_eq!(offset_of!(DivVec, data), 16);
        assert_eq!(offset_of!(DivVec, elem_drop), 24);

        // 5. DivSoaTable (32 B on 64-bit, columns 64B cache-line aligned)
        assert_eq!(size_of::<DivSoaTable>(), 32);
        assert_eq!(align_of::<DivSoaTable>(), 8);
        assert_eq!(offset_of!(DivSoaTable, len), 0);
        assert_eq!(offset_of!(DivSoaTable, cap), 8);
        assert_eq!(offset_of!(DivSoaTable, num_cols), 16);
        assert_eq!(offset_of!(DivSoaTable, cols), 24);

        // 6. DivResult (16 B: tag @ 0, val @ 8)
        assert_eq!(size_of::<DivResult>(), 16);
        assert_eq!(align_of::<DivResult>(), 8);
        assert_eq!(offset_of!(DivResult, tag), 0);
        assert_eq!(offset_of!(DivResult, val), 8);
    }
}
