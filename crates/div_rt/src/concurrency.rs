use crate::collections::{div_rt_str_from, DivString};
use crate::{track_owned_alloc, track_owned_free};
use std::cell::UnsafeCell;
use std::collections::VecDeque;
use std::hash::{Hash, Hasher};
use std::slice;
use std::sync::atomic::{fence, AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::Duration;

/// C-ABI thunk signature for a DIV spawned task: `fn(env_ptr: *mut u8) -> u64`.
pub type DivTaskThunk = extern "C" fn(*mut u8) -> u64;

/// Optional C-ABI destructor for heap-owned payloads inside `shared<T>`.
pub type DivDropFn = extern "C" fn(*mut u8);

// ============================================================================
// Persistent Work-Stealing Multi-Core OS Thread Pool (Zero External Crates!)
// ============================================================================

struct TaskState {
    thunk: DivTaskThunk,
    env: UnsafeCell<Vec<u8>>,
    result: UnsafeCell<u64>,
    done: Mutex<bool>,
    cvar: Condvar,
    started: AtomicBool,
}

unsafe impl Send for TaskState {}
unsafe impl Sync for TaskState {}

impl TaskState {
    fn execute(&self) {
        if self.started.swap(true, Ordering::AcqRel) {
            return;
        }
        let env_ptr = unsafe {
            let v = &mut *self.env.get();
            if v.is_empty() {
                std::ptr::null_mut()
            } else {
                v.as_mut_ptr()
            }
        };
        let res = (self.thunk)(env_ptr);
        unsafe {
            *self.result.get() = res;
            // Drop captured env buffer immediately after thunk completes
            (*self.env.get()).clear();
            (*self.env.get()).shrink_to_fit();
        }
        let mut done = self.done.lock().unwrap();
        *done = true;
        self.cvar.notify_all();
    }

    fn wait_result(&self, pool: &WorkerPool) -> u64 {
        loop {
            {
                let done = self.done.lock().unwrap();
                if *done {
                    return unsafe { *self.result.get() };
                }
            }
            // Work-stealing on wait: help drain queued tasks to guarantee 0 deadlocks on nested scopes!
            if let Some(job) = pool.try_pop_job() {
                job.execute();
                continue;
            }
            let mut done = self.done.lock().unwrap();
            while !*done {
                let (guard, _) = self
                    .cvar
                    .wait_timeout(done, Duration::from_millis(1))
                    .unwrap();
                done = guard;
                if !*done {
                    drop(done);
                    if let Some(job) = pool.try_pop_job() {
                        job.execute();
                    }
                    break;
                }
            }
        }
    }
}

struct WorkerPool {
    queue: Mutex<VecDeque<Arc<TaskState>>>,
    cvar: Condvar,
}

impl WorkerPool {
    fn try_pop_job(&self) -> Option<Arc<TaskState>> {
        let mut q = self.queue.lock().unwrap();
        q.pop_front()
    }
}

struct GlobalRuntimePool {
    inner: Arc<WorkerPool>,
}

fn global_pool() -> &'static Arc<WorkerPool> {
    static RUNTIME_POOL: OnceLock<GlobalRuntimePool> = OnceLock::new();
    let rp = RUNTIME_POOL.get_or_init(|| {
        let inner = Arc::new(WorkerPool {
            queue: Mutex::new(VecDeque::new()),
            cvar: Condvar::new(),
        });
        let worker_count = thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4)
            .clamp(4, 16);
        for _ in 0..worker_count {
            let p = Arc::clone(&inner);
            let _ = thread::Builder::new()
                .name("div-worker".to_string())
                .spawn(move || loop {
                    let job = {
                        let mut q = p.queue.lock().unwrap();
                        while q.is_empty() {
                            q = p.cvar.wait(q).unwrap();
                        }
                        q.pop_front()
                    };
                    if let Some(task) = job {
                        task.execute();
                    }
                });
        }
        GlobalRuntimePool { inner }
    });
    &rp.inner
}

/// Structured Concurrency Scope: guarantees ALL spawned child tasks finish BEFORE `scope` exits!
pub struct DivScope {
    tasks: Vec<Arc<TaskState>>,
}

/// Owned handle to a spawned concurrent task (`Task<T>`), tracked by DIV RAII!
pub struct DivTask {
    state: Arc<TaskState>,
}

// ============================================================================
// C-ABI Structured Concurrency Exports (`scope |s|`, `s.spawn`, `t.join`)
// ============================================================================

#[no_mangle]
pub extern "C" fn div_rt_scope_enter() -> *mut DivScope {
    // Ensure global pool is initialized before entering scope
    let _ = global_pool();
    Box::into_raw(Box::new(DivScope { tasks: Vec::new() }))
}

#[no_mangle]
pub extern "C" fn div_rt_scope_spawn(
    scope: *mut DivScope,
    thunk: DivTaskThunk,
    env_ptr: *const u8,
    env_size: usize,
) -> *mut DivTask {
    assert!(!scope.is_null(), "div_rt_scope_spawn called with null scope");
    let env_copy = if env_ptr.is_null() || env_size == 0 {
        Vec::new()
    } else {
        unsafe { slice::from_raw_parts(env_ptr, env_size) }.to_vec()
    };

    let state = Arc::new(TaskState {
        thunk,
        env: UnsafeCell::new(env_copy),
        result: UnsafeCell::new(0),
        done: Mutex::new(false),
        cvar: Condvar::new(),
        started: AtomicBool::new(false),
    });

    unsafe {
        (*scope).tasks.push(Arc::clone(&state));
    }

    let pool = global_pool();
    {
        let mut q = pool.queue.lock().unwrap();
        q.push_back(Arc::clone(&state));
    }
    pool.cvar.notify_one();

    track_owned_alloc();
    Box::into_raw(Box::new(DivTask { state }))
}

#[no_mangle]
pub extern "C" fn div_rt_task_join(task: *mut DivTask) -> u64 {
    if task.is_null() {
        return 0;
    }
    let pool = global_pool();
    unsafe { (*task).state.wait_result(pool) }
}

#[no_mangle]
pub extern "C" fn div_rt_task_free(task: *mut DivTask) {
    if !task.is_null() {
        track_owned_free();
        unsafe {
            let _ = Box::from_raw(task);
        }
    }
}

/// Structured Concurrency Barrier: waits for EVERY task spawned in this `scope` before exiting!
#[no_mangle]
pub extern "C" fn div_rt_scope_exit(scope: *mut DivScope) {
    if scope.is_null() {
        return;
    }
    let s = unsafe { Box::from_raw(scope) };
    let pool = global_pool();
    for task in &s.tasks {
        let _ = task.wait_result(pool);
    }
}

/// Allocates a heap return buffer for `sret` aggregates (`Struct`/`Enum`/`Result`) returned from a spawned task.
#[no_mangle]
pub extern "C" fn div_rt_sret_box_alloc(size: usize) -> *mut u8 {
    let words = (size.max(8) + 7) / 8;
    let boxed: Box<[u64]> = vec![0u64; words].into_boxed_slice();
    Box::into_raw(boxed) as *mut u8
}

/// Frees a heap return buffer allocated by `div_rt_sret_box_alloc` after copying into caller stack.
#[no_mangle]
pub extern "C" fn div_rt_sret_box_free(ptr: *mut u8, size: usize) {
    if !ptr.is_null() {
        let words = (size.max(8) + 7) / 8;
        let slice_ptr = std::ptr::slice_from_raw_parts_mut(ptr as *mut u64, words);
        unsafe {
            let _ = Box::from_raw(slice_ptr);
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_sleep_ms(ms: i64) {
    if ms > 0 {
        thread::sleep(Duration::from_millis(ms as u64));
    }
}

#[no_mangle]
pub extern "C" fn div_rt_thread_id() -> i64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    thread::current().id().hash(&mut hasher);
    (hasher.finish() & 0x7FFF_FFFF_FFFF_FFFF) as i64
}

// ============================================================================
// Perceus CTRC `shared<T>` — Thread-Safe Atomic RefCounted Container + RAII
// ============================================================================

#[repr(C)]
pub struct DivShared {
    refcount: AtomicI64,
    payload: AtomicU64,
    drop_fn: Option<DivDropFn>,
}

#[no_mangle]
pub extern "C" fn div_rt_shared_new(payload: u64, drop_fn: *const u8) -> *mut DivShared {
    track_owned_alloc();
    let d_fn: Option<DivDropFn> = if drop_fn.is_null() {
        None
    } else {
        Some(unsafe { std::mem::transmute::<*const u8, DivDropFn>(drop_fn) })
    };
    Box::into_raw(Box::new(DivShared {
        refcount: AtomicI64::new(1),
        payload: AtomicU64::new(payload),
        drop_fn: d_fn,
    }))
}

#[no_mangle]
pub extern "C" fn div_rt_shared_clone(s: *mut DivShared) -> *mut DivShared {
    if s.is_null() {
        return std::ptr::null_mut();
    }
    unsafe {
        (*s).refcount.fetch_add(1, Ordering::Relaxed);
    }
    s
}

#[no_mangle]
pub extern "C" fn div_rt_shared_get(s: *const DivShared) -> u64 {
    if s.is_null() {
        return 0;
    }
    unsafe { (*s).payload.load(Ordering::Acquire) }
}

/// Safe `String` clone getter for `shared<String>` so callers receive an independent RAII-owned `String`!
#[no_mangle]
pub extern "C" fn div_rt_shared_get_string(s: *const DivShared) -> *mut DivString {
    if s.is_null() {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    let raw = unsafe { (*s).payload.load(Ordering::Acquire) } as *const DivString;
    if raw.is_null() {
        return div_rt_str_from(std::ptr::null(), 0);
    }
    unsafe { div_rt_str_from((*raw).ptr, (*raw).len as usize) }
}

/// Updates `shared<T>` payload (Perceus in-place reuse!), freeing the previous heap payload if any.
#[no_mangle]
pub extern "C" fn div_rt_shared_set(s: *mut DivShared, new_payload: u64) {
    if s.is_null() {
        return;
    }
    unsafe {
        let old = (*s).payload.swap(new_payload, Ordering::AcqRel);
        if old != 0 && old != new_payload {
            if let Some(df) = (*s).drop_fn {
                df(old as *mut u8);
            }
        }
    }
}

#[no_mangle]
pub extern "C" fn div_rt_shared_ref_count(s: *const DivShared) -> i64 {
    if s.is_null() {
        return 0;
    }
    unsafe { (*s).refcount.load(Ordering::Acquire) }
}

#[no_mangle]
pub extern "C" fn div_rt_shared_is_unique(s: *const DivShared) -> u8 {
    if s.is_null() {
        return 0;
    }
    if unsafe { (*s).refcount.load(Ordering::Acquire) } == 1 {
        1
    } else {
        0
    }
}

#[no_mangle]
pub extern "C" fn div_rt_shared_drop(s: *mut DivShared) {
    if s.is_null() {
        return;
    }
    unsafe {
        if (*s).refcount.fetch_sub(1, Ordering::Release) == 1 {
            fence(Ordering::Acquire);
            let payload = (*s).payload.load(Ordering::Relaxed);
            if payload != 0 {
                if let Some(df) = (*s).drop_fn {
                    df(payload as *mut u8);
                }
            }
            track_owned_free();
            let _ = Box::from_raw(s);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::collections::{div_rt_str_equals, div_rt_str_free};
    use std::time::Instant;

    extern "C" fn sleep_and_add_thunk(env: *mut u8) -> u64 {
        let val = unsafe { *(env as *const i64) };
        div_rt_sleep_ms(40);
        (val * 10) as u64
    }

    #[test]
    fn runtime_structured_scope_runs_parallel_and_shared_rc_drops_cleanly() {
        let t0 = Instant::now();
        let scope = div_rt_scope_enter();
        let inputs = [1i64, 2, 3, 4];
        let mut tasks = Vec::new();
        for inp in &inputs {
            tasks.push(div_rt_scope_spawn(
                scope,
                sleep_and_add_thunk,
                inp as *const i64 as *const u8,
                8,
            ));
        }
        let mut sum = 0i64;
        for t in &tasks {
            sum += div_rt_task_join(*t) as i64;
            div_rt_task_free(*t);
        }
        div_rt_scope_exit(scope);
        let elapsed_ms = t0.elapsed().as_millis();
        assert_eq!(sum, 100);
        // 4 tasks x 40ms sequentially = 160ms; parallel on >=4 workers should finish well under 130ms!
        assert!(
            elapsed_ms < 140,
            "expected parallel execution (<140ms), got {elapsed_ms}ms"
        );

        // Perceus shared<String> atomic refcount lifecycle!
        let s_raw = div_rt_str_from(b"hello_shared".as_ptr(), 12);
        let sh1 = div_rt_shared_new(s_raw as u64, div_rt_str_free as *const u8);
        assert_eq!(div_rt_shared_ref_count(sh1), 1);
        assert_eq!(div_rt_shared_is_unique(sh1), 1);

        let sh2 = div_rt_shared_clone(sh1);
        assert_eq!(div_rt_shared_ref_count(sh1), 2);
        assert_eq!(div_rt_shared_is_unique(sh1), 0);

        let got = div_rt_shared_get_string(sh2);
        assert_eq!(div_rt_str_equals(got, b"hello_shared".as_ptr(), 12), 1);
        div_rt_str_free(got);

        div_rt_shared_drop(sh2);
        assert_eq!(div_rt_shared_ref_count(sh1), 1);
        assert_eq!(div_rt_shared_is_unique(sh1), 1);
        div_rt_shared_drop(sh1);
    }
}
