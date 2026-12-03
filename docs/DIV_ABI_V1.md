# DIV Stable ABI v1 Specification (`div_abi_v1`)

> **Status:** FROZEN (SemVer `1.0.0`+)  
> **ABI Version Constant:** `DIV_ABI_VERSION = 1` (`div_rt_abi_version() -> uint32_t`)  
> **Applies To:** Cranelift JIT/AOT, LLVM Clang `--release`, `--for c`, `--for python`, `--for node` (N-API v8), `--for wasm` (WASM32 SIMD128), and `--no-std` Freestanding ELF64 (`x86_64-unknown-none-elf`, `aarch64-unknown-none-elf`).

---

## 1. Compatibility Guarantee (`1.x`)

Under **`div_abi_v1`**, all releases in the `1.x` series MUST preserve binary compatibility for:
1. Scalar primitive representations and alignment.
2. `abi struct` field ordering, alignment, and size.
3. `@export(c)`, `@export(python)`, `@export(node)`, and `@export(wasm)` calling conventions.
4. Runtime header layouts (`ArenaFastHead`, `DivString`, `DivVec`, `DivSoaTable`, `DivResult`).
5. Existing `div_rt_*` C-ABI symbol signatures.

Additive runtime symbols and new compiler features are allowed in `1.y.z` minor releases. Breaking any layout or calling convention below requires incrementing the ABI identifier to `div_abi_v2` and a major `2.0.0` release.

---

## 2. Runtime Version Introspection

Hosted binaries linking against `div_rt` (`div_rt.dll`, `libdiv_rt.so`, `libdiv_rt.dylib`) expose:

```c
uint32_t    div_rt_abi_version(void);   // Always returns 1 for div_abi_v1
const char* div_rt_version_cstr(void);  // NUL-terminated SemVer string, e.g. "1.1.0"
```

Freestanding `--no-std` targets emit **zero** `div_rt_*` references and do not link `div_rt`.

---

## 3. Primitive Type Layout (64-bit Targets: x86_64 & AArch64)

| DIV Type | C11 / C99 Equivalent | Size (bytes) | Alignment (bytes) | Notes |
| :--- | :--- | :---: | :---: | :--- |
| `i64` | `int64_t` | 8 | 8 | Two's complement signed 64-bit integer |
| `u64` | `uint64_t` | 8 | 8 | Unsigned 64-bit integer / raw address |
| `i32` | `int32_t` | 4 | 4 | Two's complement signed 32-bit integer (added in `1.1.0`, C11 natural alignment) |
| `u32` | `uint32_t` | 4 | 4 | Unsigned 32-bit integer / MMIO register (added in `1.1.0`) |
| `u16` | `uint16_t` | 2 | 2 | Unsigned 16-bit integer / PCI/network field (added in `1.1.0`) |
| `u8` | `uint8_t` | 1 | 1 | Unsigned 8-bit byte / VGA cell / raw buffer (added in `1.1.0`) |
| `f64` | `double` | 8 | 8 | IEEE-754 binary64 (`-ffp-contract=off` for determinism) |
| `bool` | `uint8_t` / `bool` | 1 | 1 | `0` = `false`, `1` = `true` |
| `str` | `{ const char* ptr; int64_t len; }` | 16 | 8 | Passed as 2 arguments `(ptr, len)` across C ABI |
| `Slice<T>` | `{ const T* ptr; int64_t len; }` | 16 | 8 | Passed as 2 arguments `(ptr, len)` (`T*` when `mut`) |
| `Result<T, E>` | `struct { uint64_t tag; uint64_t val; }` | 16 | 8 | `tag == 0` (`Ok`), `tag == 1` (`Err`); returned via caller `sret` or struct value |

On `wasm32`, pointer fields are 32-bit (`uint32_t` linear memory offsets) while `i64`/`u64`/`f64` remain 8 bytes.

---

## 4. Aggregate & Struct Layout Rules

### 4.1 `abi struct` (FFI-Stable C Layout)
- Fields are laid out **strictly in source declaration order** — compilers MUST NEVER reorder fields.
- Standard C11 natural alignment and trailing padding apply (`#[repr(C)]` equivalent) across both Cranelift and LLVM/C backends.
- For homogeneous 64-bit fields (`i64`, `u64`, `f64`), field `k` is guaranteed to sit at byte offset `k * 8`.
- For fixed-width hardware structs (e.g. `abi struct PciConfigHeader { vendor: u16, device: u16, cmd: u16, status: u16, class_rev: u32, bar0: u32 }`), offsets are exact C11 offsets (`0, 2, 4, 6, 8, 12`, total size `16 B`).
- Passing `mut s: MyAbiStruct` crosses the boundary as `MyAbiStruct*`.

### 4.2 Default `struct` & `soa struct`
- Default `struct` (without `abi`) is compiler-internal and reserved for future layout optimization.
- `soa struct` used inside `Table<T>` stores each field in an independent **64-byte cache-line aligned** contiguous array (AVX2/AVX-512 & NEON friendly).

### 4.3 Additive `1.1.0` Runtime Symbol Groups
Without changing any `div_abi_v1` header or existing symbol, `1.1.0` adds:
- **PostgreSQL v3.0 Wire Driver (`std.pg`):** 14 `div_rt_pg_*` symbols (`connect`, `ping`, `exec`, `exec_param`, `query`, `query_param`, `close`, `rows_len`, `rows_cols`, `rows_col_name`, `rows_get_str`, `rows_get_i64`, `rows_is_null`, `rows_free`).
- **Native OS TLS 1.2/1.3 & HTTPS (`std.tls`):** 9 `div_rt_tls_*` symbols (`connect`, `connect_insecure`, `write`, `read_line`, `read_bytes`, `close`, `https_get`, `https_get_insecure`, `https_post`).

---

## 5. Frozen Runtime Header Structs (64-bit)

All offsets below are verified by automated unit tests in `crates/div_rt/src/lib.rs`:

| Struct | Total Size | Alignment | Frozen Field Offsets |
| :--- | :---: | :---: | :--- |
| `ArenaFastHead` | 24 B | 8 B | `ptr @ 0`, `end @ 8`, `chunk_id @ 16` |
| `DivString` | 24 B | 8 B | `len @ 0`, `cap @ 8`, `ptr @ 16` |
| `DivVec` | 32 B | 8 B | `len @ 0`, `cap @ 8`, `data @ 16`, `elem_drop @ 24` |
| `DivSoaTable` | 32 B | 8 B | `len @ 0`, `cap @ 8`, `num_cols @ 16`, `cols @ 24` (each col 64B-aligned) |
| `DivResult` | 16 B | 8 B | `tag @ 0` (`0=Ok`, `1=Err`), `val @ 8` (bit-cast payload) |

---

## 6. Cross-Ecosystem Calling Conventions

1. **C / Python (`@export(c, python)`):**
   - Platform C ABI (Win64 x64 on Windows, System V AMD64 on Linux/macOS x86_64, AAPCS64 on ARM64).
   - `Slice<T>` expands to `(const T* ptr, int64_t len)` (or `(T* ptr, int64_t len)` for `mut Slice<T>`).
   - `str` expands to `(const char* ptr, int64_t len)`.
2. **Node.js Native Addon (`@export(node)`):**
   - Standard **Node-API (N-API) v8** module exporting `napi_register_module_v1`.
   - Zero-copy `Float64Array` / `BigInt64Array` / `BigUint64Array` mapped directly to `Slice<f64>` / `Slice<i64>` / `Slice<u64>`.
3. **WebAssembly (`@export(wasm)`):**
   - Pure `wasm32` SIMD128 (`-msimd128`), zero WASI imports.
   - Exports built-in O(1) linear-memory arena helpers: `div_wasm_alloc(u32) -> u32`, `div_wasm_reset()`, `div_wasm_heap_used() -> u32`.
4. **Freestanding Bare-Metal (`--no-std`):**
   - Zero `div_rt_*` and zero `libc` external symbols (`llvm-nm` reports 0 undefined symbols).
   - Compiled with `-ffreestanding -fno-builtin -fno-stack-protector` (+ `-mno-red-zone` on `x86_64-unknown-none-elf`).
   - `assert(cond)` traps directly via hardware instruction (`__builtin_trap()` / `ud2`).
