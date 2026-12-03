# The DIV Programming Language Book (`v1.1.0`)

> **Fast to compile. Zero GC pauses. Memory-safe without `'a` lifetime syntax. Drop-in native speed for Python, Node.js, WebAssembly, C, Production Cloud Backends (HTTP/TLS/PostgreSQL), and Bare-Metal `no_std`.**
>
> License: **MIT** | Compiler: **`divc` v1.1.0** (14 crates, frozen `div_abi_v1`, zero external runtime dependencies)

---

## Table of Contents

1. [Getting Started & Toolchain Overview](#1-getting-started--toolchain-overview)
2. [Language Fundamentals](#2-language-fundamentals)
3. [Memory Safety with VRA (Value + Region + Affine)](#3-memory-safety-with-vra-value--region--affine)
4. [Generics, Interfaces, Modules & `div pkg`](#4-generics-interfaces-modules--div-pkg)
5. [Data-Oriented Performance (`soa struct`, `Slice<T>`, Dual-Backend)](#5-data-oriented-performance-soa-struct-slicet-dual-backend)
6. [Structured Concurrency Without `async` Coloring](#6-structured-concurrency-without-async-coloring)
7. [Production Standard Library (`fs`, `env`, `json`, `http`, `tcp`, `tls`, `db`, `pg`)](#7-production-standard-library-fs-env-json-http-tcp-tls-db-pg)
8. [Trojan Horse Native Interop (Python, Node.js, WASM, C, Cross-Compile)](#8-trojan-horse-native-interop-python-nodejs-wasm-c-cross-compile)
9. [Testing, Formatting, Profiling (`div bench`) & LSP](#9-testing-formatting-profiling-div-bench--lsp)
10. [Bare-Metal `no_std`, Fixed-Width Structs (`u8`/`u16`/`u32`/`i32`) & Inline `asm!`](#10-bare-metal-no_std-fixed-width-structs-u8u16u32i32--inline-asm)
11. [Stable ABI v1 (`div_abi_v1`), Verification & Release Packaging](#11-stable-abi-v1-div_abi_v1-verification--release-packaging)
12. [CLI Reference, Diagnostic Codes & Honest Post-`v1.1` Roadmap](#12-cli-reference-diagnostic-codes--honest-post-v11-roadmap)

---

## 1. Getting Started & Toolchain Overview

DIV ships a single unified toolchain (`div`) covering diagnostics, checking, formatting, testing, benchmarking, package management, LSP IDE integration, freestanding bare-metal compilation, and dual-backend optimization:

| Command | Purpose |
| :--- | :--- |
| `div doctor` | Verify toolchain health, `div_abi_v1`, LLVM Clang, linker, and run a live JIT+RAII self-test |
| `div init [name]` | Scaffold a new DIV project with `div.toml` and `src/main.div` |
| `div check <file.div> [--no-std]` | Multi-file + package parse, type-check, VRA verification, and optional `no_std` enforcement |
| `div run <file.div>` | Compile via Cranelift JIT (~1–10 ms) and run natively on the host CPU |
| `div build <file.div> --exe [--release]` | Build standalone native executable (Cranelift DEV or LLVM Clang `-O3 -march=native`) |
| `div build <file.div> --no-std [--target ...]` | Build 0-dependency bare-metal ELF64 object (`x86_64-none`, `aarch64-none`) + C header `.h` |
| `div build <file.div> --for python\|node\|wasm\|c` | Build zero-copy native modules (`.dll`/`.so`, `.node`, `.wasm`, `.h`) |
| `div test [file\|dir] [--filter <name>]` | Execute built-in `test "..."` blocks natively |
| `div bench [file\|dir] [--release\|--compare] [--json]` | Statistical microbenchmark profiler with median/P95/P99 & leak auditing |
| `div fmt [file\|dir] [--check]` | Canonical source formatter (4-space indent, preserves comments) |
| `div pkg <new-lib\|add\|remove\|install\|tree\|verify>` | Zero-dependency package manager with deterministic SHA-256 `div.lock` |
| `div lsp` | Built-in Language Server Protocol server over stdio (VS Code extension `1.1.0` ready) |

### Hello World

```div
fn main() {
    print("Hello from DIV!")
}
```

---

## 2. Language Fundamentals

### Variables & Immutability by Default

Bindings are immutable unless explicitly declared `mut`. Mutating an immutable variable or calling a mutating method on it triggers compile-time error **`E0206`**.

```div
fn basics() -> i64 {
    let x: i64 = 10
    let mut total = x
    total += 32
    return total
}
```

Built-in scalar and core types: `i64`, `u64`, `i32`, `u32`, `u16`, `u8`, `f64`, `bool`, `str` (zero-copy fat pointer `{ptr, len}`), `String` (owned growable UTF-8), `Vec<T>`, `HashMap<K, V>`, `Table<T>`, `Slice<T>`, `Result<T, E>`, `shared<T>`, `Task<T>`, `void`.

### Control Flow

```div
fn classify(n: i64) -> str {
    if n < 0 {
        return "negative"
    } else if n == 0 {
        return "zero"
    }
    return "positive"
}

fn sum_range(limit: i64) -> i64 {
    let mut acc = 0
    for i in 0..limit {
        acc += i
    }
    return acc
}
```

### Structs, Enums, Exhaustive `match`, and Native `Result<T, E>` + `?`

Every `match` on an `enum` or `Result<T, E>` is checked for exhaustiveness (**`E0225`**). Functions returning `Result<T, E>` use zero-heap caller-allocated `sret` returns and native `?` error propagation:

```div
enum Shape {
    Point,
    Circle(f64),
    Rect(f64, f64),
}

fn area(s: Shape) -> f64 {
    match s {
        Shape.Point => 0.0,
        Shape.Circle(r) => 3.1415926535 * r * r,
        Shape.Rect(w, h) => w * h,
    }
}

fn safe_div(a: i64, b: i64) -> Result<i64, i64> {
    if b == 0 {
        return Err(400)
    }
    return Ok(a / b)
}

fn compute(x: i64) -> Result<i64, i64> {
    let q = safe_div(100, x)?
    return Ok(q + 1)
}
```

---

## 3. Memory Safety with VRA (Value + Region + Affine)

DIV achieves deterministic zero-GC memory safety **without Rust `'a` lifetime annotations** through four cooperating mechanisms verified in `divc_vra`:

1. **Explicit Parameter Modes (`in`, `mut`, `take`):**
   - Default (`in`): read-only borrow.
   - `mut`: exclusive mutable borrow — call sites must pass `mut x`, and aliasing the same variable twice as `mut` is rejected (**`E0303`**).
   - `take`: ownership transfer (move) — using a moved value afterward is rejected (**`E0301`**), as is moving inside a loop (**`E0302`**).
2. **Lexical Region Arenas (`region r { @r ... }`):**
   - Allocates bump-pointer objects in ~4 CPU instructions and frees the entire arena in O(1) at scope exit.
   - Returning or assigning a `@r` reference out of its lexical region is rejected at compile time (**`E0305`**).
3. **Deterministic RAII Auto-Drop (Zero Leaks, Zero Double-Free):**
   - `String`, `Vec<T>`, `HashMap<K, V>`, `Table<T>`, `json.Value`, `tcp.Listener`, `tcp.Stream`, `db.Store`, `db.Redis`, `shared<T>`, `Task<T>`, and user `struct`/`enum` values containing owned handles are automatically freed at scope exit — including recursive element drops inside `Vec<Vec<String>>` and `HashMap<i64, Vec<String>>` and automatic drop on overwrite (`names[0] = ...`, `map.set(k, ...)`).
   - Built-in `live_allocs() -> i64` lets tests and benchmarks mathematically audit `after == before` (`0` leaked heap allocations).
4. **Atomic Reference Counting (`shared<T>`):**
   - Use `shared.new(val)` when a value must be shared across tasks or owners. Supports `.clone()`, `.get()`, `.ref_count()`, `.is_unique()`, and in-place `.set(v)` when uniquely owned.

```div
struct Node {
    val: i64,
}

fn fast_scratchpad() -> i64 {
    let mut sum = 0
    region r {
        for i in 0..1_000 {
            let n = @r Node { val: i }
            sum += n.val
        }
    }
    return sum
}
```

---

## 4. Generics, Interfaces, Modules & `div pkg`

### User Generics & Lightweight `interface` / `impl`

DIV supports generic structs, generic enums, generic functions, and `interface` bounds with zero-cost monomorphization (no Rust turbofish `::<>` noise):

```div
interface Scorable {
    fn score(self) -> f64
}

struct Player {
    points: f64,
}

impl Scorable for Player {
    fn score(self) -> f64 {
        return self.points
    }
}

fn best<T: Scorable>(a: T, b: T) -> f64 {
    let sa = a.score()
    let sb = b.score()
    if sa > sb {
        return sa
    }
    return sb
}
```

### Multi-File Modules & `div pkg`

Place a `div.toml` at the project root to declare external library packages (local path, local registry, or git):

```toml
[package]
name = "checkout_app"
version = "0.1.0"

[dependencies]
billing = { version = "0.1.0", path = "../billing" }
```

Then lock and verify transitive dependencies with FIPS 180-4 SHA-256:

```bash
div pkg install        # Resolves transitive graph -> writes deterministic div.lock
div pkg tree           # Prints dependency tree with hashes
div pkg verify         # Fails with exit code 1 if any source file was tampered with
```

Imported packages work automatically in `div check`, `div run`, `div test`, `div bench`, `div build`, and `div lsp`:

```div
import billing
import mathkit.stats
```

---

## 5. Data-Oriented Performance (`soa struct`, `Slice<T>`, Dual-Backend)

### First-Class `soa struct` + `Table<T>`

Normal AoS (`Array of Structs`) loads unused fields into CPU cache lines. Marking a struct `soa struct` stores every field in its own **64-byte aligned contiguous column array** inside `Table<T>`, allowing LLVM Clang 20 (`--release`) to auto-vectorize loops into 4-wide AVX2 `vmulpd %ymm` instructions:

```div
soa struct Order {
    id: i64,
    price: f64,
    tax: f64,
    active: bool,
}

fn total_discounted(n: i64) -> f64 {
    let mut orders: Table<Order> = Table.new(n)
    for i in 0..n {
        orders.push(Order { id: i, price: 100.0, tax: 0.1, active: true })
    }
    let mut sum = 0.0
    for row in orders {
        sum += row.price * 0.9
    }
    return sum
}
```

### Dual-Backend Architecture

- **Development (`div run`, `div test`, `div build --exe`):** Cranelift 0.138 compiles in **~1–10 ms** for instant edit-compile-run loops.
- **Release (`div build --exe --release`, `div bench --release`):** Emits zero-header freestanding C11 with `__restrict__` pointers guaranteed alias-free by VRA, then compiles with **LLVM Clang 20 `-O3 -march=native -ffp-contract=off`**.

---

## 6. Structured Concurrency Without `async` Coloring

DIV has **no `async`/`await` function coloring**. Parallel work runs inside lexical `scope |s|` blocks that join every spawned task before exiting — guaranteeing zero dangling borrows and zero orphaned background threads:

```div
fn parallel_work() -> i64 {
    let label = shared.new(String.from("worker"))
    let mut total = 0
    scope |s| {
        let t1 = s.spawn(|| {
            let tag = label.clone()
            return tag.get().len + 10
        })
        let t2 = s.spawn(|| {
            return 26
        })
        total = t1.join() + t2.join()
    }
    return total
}
```

---

## 7. Production Standard Library (`fs`, `env`, `json`, `http`, `tcp`, `tls`, `db`, `pg`)

Every stdlib module is built natively into `div_rt` with **0 external crate dependencies** and **automatic RAII cleanup**:

- **`import std.fs`:** `fs.read_to_string(path)`, `fs.write_string(path, data)`, `fs.append_string(path, data)`, `fs.exists(path)`, `fs.remove(path)`.
- **`import std.env`:** `env.get(key)`, `env.set(key, val)`, `env.args_count()`, `env.arg(idx)`, `env.cwd()`.
- **`import std.json`:** RFC 8259 parser & builder: `json.parse(text)`, `json.object()`, `json.array()`, `.get`, `.get_str`, `.get_i64`, `.get_f64`, `.get_bool`, `.at`, `.set_str`, `.set_i64`, `.push`, `.stringify()`.
- **`import std.http`:** High-concurrency non-blocking multi-worker event-loop HTTP/1.1 REST reactor (`WSAPoll` on Windows / POSIX `poll` on Linux & macOS, fixed `2..=16` CPU-core workers, per-worker O(1) arena reset — measured at `314,357 req/sec` on 128 concurrent Keep-Alive connections): `http.Server.new(addr).get(...).post(...).put(...).delete(...).listen()`, `req.method()`, `req.path()`, `req.query(k)`, `req.header(h)`, `req.body()`, `req.json()`, `res.header(k, v)`, `res.send_json(status, jval)`.
- **`import std.tcp`:** Native TCP sockets (`tcp.bind(addr)`, `tcp.connect(addr)`, `listener.local_port()`, `listener.accept()`, `stream.write(data)`, `stream.read_line()`, `stream.read_bytes(max)`, `.close()`).
- **`import std.tls`:** Native OS TLS 1.2/1.3 & HTTPS client (Windows SChannel SSPI `secur32.dll` / Unix dynamic `libssl`): `tls.connect(host, port)`, `tls.connect_insecure(host, port)`, `tls.https_get(url)`, `tls.https_get_insecure(url)`, `tls.https_post(url, body, content_type)`, and RAII `tls.Stream` (`.write`, `.read_line`, `.read_bytes`, `.close`).
- **`import std.db`:**
  - **Engine A (Crash-Safe CRC32 WAL Embedded Store):** `db.open(path)` -> `store.set`, `store.set_i64`, `store.get`, `store.get_i64`, `store.has`, `store.delete`, `store.len`, `store.compact`, `store.close`.
  - **Engine B (Redis/Valkey RESP2/RESP3 TCP Client):** `db.redis_connect(addr)` -> `redis.ping`, `redis.set`, `redis.get`, `redis.incr`, `redis.del`, `redis.close`.
- **`import std.pg`:** Native PostgreSQL v3.0 wire protocol driver supporting `SCRAM-SHA-256`, `MD5`, `Cleartext`, `Trust`, and TLS `SSLRequest` upgrade (`?sslmode=require` / `require-insecure`): `pg.connect(conn_str)` -> `conn.ping()`, `conn.exec(sql)`, `conn.exec_param(sql, p1)`, `conn.query(sql)`, `conn.query_param(sql, p1)`, `rows.len()`, `rows.cols()`, `rows.col_name(c)`, `rows.get_str(r, c)`, `rows.get_i64(r, c)`, `rows.is_null(r, c)`, automatic `'X'` Terminate & RAII cleanup.

---

## 8. Trojan Horse Native Interop (Python, Node.js, WASM, C, Cross-Compile)

Mark any `pub fn` with `@export(...)` and build drop-in native accelerators from a **single `.div` file**:

```div
@export(python, node, wasm, c)
pub fn relu_dot_product(a: Slice<f64>, b: Slice<f64>) -> f64 {
    let mut sum = 0.0
    for i in 0..a.len {
        let v = a[i] * b[i]
        if v > 0.0 {
            sum += v
        }
    }
    return sum
}
```

```bash
div build kernel.div --for python --release                    # Native DLL + Python wrapper
div build kernel.div --for node --release                      # Native .node N-API v8 (NO node-gyp!) + .mjs + .d.ts
div build kernel.div --for wasm --release                      # SIMD128 .wasm + .mjs + .d.ts
div build kernel.div --for python --target linux-x64 --release # Authentic ELF64 .so directly from Windows!
div build kernel.div --for node --target linux-x64 --release   # Authentic ELF64 .node directly from Windows!
```

Supported `--target` platforms: `windows-x64`, `linux-x64`, `linux-arm64`, `macos-x64`, `macos-arm64`, plus bare-metal freestanding `x86_64-none` and `aarch64-none`.

---

## 9. Testing, Formatting, Profiling (`div bench`) & LSP

### Built-in Unit Tests (`div test`)

```div
test "basic arithmetic" {
    assert(2 + 2 == 4, "math broke")
}
```

### Built-in Statistical Microbenchmarking (`div bench`)

Write first-class `bench "..."` blocks and guard computed outputs with built-in **`black_box(x)`** so LLVM `-O3` cannot eliminate dead benchmark work:

```div
bench "fib(28) recursive" {
    let v = black_box(fib(28))
    assert(v == 317811)
}
```

```bash
div bench examples/21_benchmarks.div                          # Cranelift JIT DEV profiling
div bench examples/21_benchmarks.div --release                # LLVM Clang 20 -O3 profiling
div bench examples/21_benchmarks.div --compare                # Side-by-side Cranelift vs LLVM -O3 speedup!
div bench examples/21_benchmarks.div --compare --json out.json
```

Every benchmark performs: (1) prime run + RAII heap leak audit (`live_allocs()` delta), (2) warmup loop, (3) adaptive batch calibration, and (4) multi-sample `min` / `median` / `P95` / `P99` / `ops/s` statistics. Any leaked allocation fails with exit code `2`.

### Formatter & IDE Support

- `div fmt` / `div fmt --check`: Canonical formatting while preserving comments and verifying re-parse safety.
- `div lsp`: Real-time diagnostics, hover types, cross-file go-to-definition, dot-autocomplete, outline symbols, and document formatting (ready for VS Code via `editors/vscode-div/`).

---

## 10. Bare-Metal `no_std`, Fixed-Width Structs (`u8`/`u16`/`u32`/`i32`) & Inline `asm!`

For OS kernels, embedded firmware, and device drivers where no OS heap or `libc` exists, DIV `v1.1.0` provides **Freestanding `no_std`** mode, exact C11 fixed-width integer types (`u8`, `u16`, `u32`, `i32`), auditable **`unsafe { ... }`** volatile MMIO, first-class inline **`asm!("...")`**, and hex (`0x...`) / binary (`0b...`) integer literals:

```div
abi struct PciConfigHeader {
    vendor: u16,      // offset 0 (2B)
    device: u16,      // offset 2 (2B)
    cmd: u16,         // offset 4 (2B)
    status: u16,      // offset 6 (2B)
    class_rev: u32,   // offset 8 (4B)
    bar0: u32,        // offset 12 (4B)
}

@no_std
@export(c)
pub fn pci_enable_bus_master(pci_mmio: u64, new_bar0: u32) -> u32 {
    assert(pci_mmio != 0)
    unsafe {
        asm!("mfence")
        let cmd: u16 = ptr_read_u16(pci_mmio + 4)
        ptr_write_u16(pci_mmio + 4, cmd + 4)
        ptr_write_u32(pci_mmio + 12, new_bar0)
        asm!("mfence")
        asm!("pause")
        return ptr_read_u32(pci_mmio + 12)
    }
}
```

### Compile-Time Safety Guarantees
- **`E0310`:** Raw-memory & volatile MMIO intrinsics (`addr_of`, `slice_ptr`, `ptr_read_u8/u16/u32/u64`, `ptr_write_u8/u16/u32/u64`) and inline `asm!("...")` are rejected outside `unsafe { ... }`.
- **`E0311`:** In `--no-std` or `@no_std` functions, all heap/OS-dependent features (`import std.*`, `String`, `Vec`, `HashMap`, `Table`, `shared`, `Task`, `region`, `scope`, `print`, `now_ms`, `live_allocs`, `sleep_ms`, `thread_id`) are rejected at compile time.
- **0-Dependency Machine Code:** `div build kernel.div --no-std --target x86_64-none` (or `--target aarch64-none`) compiles with `-ffreestanding -fno-builtin -fno-stack-protector` (+ `-mno-red-zone` on x86_64), maps `assert(...)` directly to hardware trap (`__builtin_trap()` / `ud2`), lowers `asm!("...")` to `__asm__ volatile("..." ::: "memory")`, and emits ELF64 object files with **0 undefined external symbols** (`0` `div_rt_*`, `0` `libc`).

---

## 11. Stable ABI v1 (`div_abi_v1`), Verification & Release Packaging

- **Frozen ABI Contract:** Full type sizes, alignments, `abi struct` ordering, runtime header offsets (`ArenaFastHead`, `DivString`, `DivVec`, `DivSoaTable`, `DivResult`), and cross-ecosystem calling conventions are specified in [DIV_ABI_V1.md](DIV_ABI_V1.md) and enforced by automated conformance tests (`div_rt_abi_version() == 1`).
- **Fuzzing & Differential Hardening (`divc_fuzz`):** Crate #14 runs 5 deterministic campaigns (**3,118+ cases**) including raw UTF-8/corpus crash fuzzing, structured random grammar generation, VRA soundness oracle verification, live JIT RAII torture, and bit-for-bit **Differential Cranelift JIT vs LLVM Clang 20 `-O3`** equivalence checks.
- **Environment Check (`div doctor`):** Run `div doctor` anytime to audit your compiler binary, `div_abi_v1` runtime library, LLVM Clang release optimizer, `rust-lld` linker, optional Python/Node interop hosts, and execute a live 1-ms JIT + RAII zero-leak self-test.
- **Release Distribution:** Run `scripts/package_release.ps1` (Windows) or `scripts/package_release.sh` (Linux/macOS) to produce versioned archives (`div-1.1.0-windows-x86_64.zip`) with installers and SHA-256 verification checksums (`SHA256SUMS.txt`).

---

## 12. CLI Reference, Diagnostic Codes & Honest Post-`v1.1` Roadmap

### Diagnostic Code Families

| Prefix | Subsystem | Examples |
| :--- | :--- | :--- |
| `E00xx` | Lexer (`divc_lexer`) | Unterminated strings, helpful hint on Rust `&x` borrow syntax |
| `E01xx` | Parser (`divc_parser`) | Unexpected tokens, malformed expressions, `E0109` max recursion depth guard |
| `E02xx` | Type Checker (`divc_sema`) | `E0206` immutability, `E0207` arity, `E0208` type mismatch, `E0225` non-exhaustive match, `E0230` private item access, `E0240`–`E0242` interface contracts |
| `E03xx` | VRA, `unsafe` & `no_std` | `E0301` use-after-move, `E0302` move in loop, `E0303` mutable aliasing, `E0305` region escape, `E0310` raw intrinsic / `asm!` outside `unsafe`, `E0311` heap/OS feature in `no_std` |
| `E04xx` | Modules & Packages | `E0402` circular module import, `E_PKG_CYCLE` circular package dependency |

### Honest Post-`v1.1` Ecosystem Roadmap (`v1.2+`)

With **`DIV v1.1.0`**, every item from the original `v1.0` roadmap (`std.pg` PostgreSQL v3.0, `std.tls` native OS TLS 1.2/1.3 & HTTPS, non-blocking `WSAPoll`/`poll` HTTP reactor, `u8`/`u16`/`u32`/`i32` C11 structs, and inline `asm!`) is now shipped and live-certified. Remaining items transparently tracked for community-driven `v1.2+` releases:
1. **Physical Multi-OS & QEMU CI Execution:** GitHub Actions Multi-OS CI/Release workflows (`.github/workflows/ci.yml` & `release.yml`) are ready to execute natively on Linux/macOS/Windows runners once pushed to GitHub; QEMU bare-metal boot CI tests can be added alongside.
2. **Advanced Kernel / Low-Level Features:** Register input/output operands in `asm!`, dedicated interrupt calling conventions (`@interrupt`), and `i8`/`i16`/`f32` types.
3. **Enterprise Cloud Scaling:** Connection pooling for `std.pg`, TLS server mode (`http.Server.listen_tls`), and Linux `io_uring` / Windows `IOCP` zero-syscall backends.
