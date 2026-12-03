# DIV Programming Language (`div 1.1.0`)

**Fast to compile. Zero GC pauses. Memory-safe without `'a` lifetime syntax. Drop-in native speed for Python, Node.js, WebAssembly, C, Production Cloud Backends (HTTP/TLS/PostgreSQL), and Bare-Metal `no_std`.**

- **License:** MIT ([LICENSE](LICENSE))
- **Website:** https://divorahim13.github.io/div/
- **Stable ABI:** Frozen `div_abi_v1` ([docs/DIV_ABI_V1.md](docs/DIV_ABI_V1.md))
- **Documentation:** *The DIV Book* ([docs/THE_DIV_BOOK.md](docs/THE_DIV_BOOK.md))
- **AI / LLM Spec:** [llms.txt](llms.txt) · [DIV for AI Agents](docs/DIV_FOR_AI.md) · [Formal EBNF Grammar](docs/GRAMMAR.ebnf) · [AI Rosetta Idioms](examples/26_ai_rosetta_idioms.div)
- **Changelog:** [CHANGELOG.md](CHANGELOG.md)

---

## Why DIV?

| Pillar | What DIV Ships in `v1.1.0` |
| :--- | :--- |
| **VRA Memory Safety** | Compile-time Value + Lexical Region (`region`) + Affine Ownership (`in`/`mut`/`take`) + Deterministic RAII Auto-Drop (`0` GC pauses, `0` `'a` lifetimes, `0` leaks). |
| **Dual-Backend Speed** | **Cranelift 0.138 JIT/AOT** (`~1–5 ms` dev compiles) + **LLVM Clang 20 `-O3 -march=native`** release optimizer with AVX2/NEON auto-vectorization. |
| **Production Backend Stdlib (0 external crates)** | Non-blocking `WSAPoll`/`poll` event-loop `std.http` (`314k req/s` @ 128 conn), native OS TLS 1.2/1.3 & HTTPS (`std.tls` — Windows SChannel / Unix OpenSSL), native PostgreSQL v3.0 wire driver (`std.pg` — `SCRAM-SHA-256` + `sslmode=require`), RFC 8259 `std.json`, `std.tcp`, CRC32 WAL `std.db`, Redis RESP client, `std.fs`, `std.env`. |
| **Data-Oriented `soa struct`** | First-class 64-byte cache-line aligned Structure-of-Arrays (`Table<T>`) with column pointer hoisting. |
| **Zero-Coloring Concurrency** | Multi-core structured `scope \|s\| { s.spawn(...) }` + Perceus atomic `shared<T>` without `async`/`await` function coloring. |
| **Trojan Horse Interop** | Compile one `.div` file into zero-copy native modules for **Python** (`.dll`/`.so` + `.py`), **Node.js** (`.node` N-API v8, zero `node-gyp` + `.mjs`/`.d.ts`), **WebAssembly** (`.wasm` SIMD128 + O(1) arena), and **C** (`.h`). |
| **Bare-Metal `no_std`, `u8`/`u16`/`u32`/`i32` & `asm!`** | `--no-std` freestanding ELF64 (`x86_64-none`, `aarch64-none`) with **0 undefined / 0 `div_rt_*` / 0 `libc` symbols**, C11 fixed-width `abi struct` offsets, `unsafe { asm!("mfence") }`, volatile MMIO (`ptr_read/write_u8/16/32/64`), and hardware `ud2` trap. |
| **All-in-One Toolchain** | `div check`, `div run`, `div build`, `div test`, `div bench`, `div fmt`, `div pkg` (SHA-256 `div.lock`), `div lsp` (+ VS Code extension `1.1.0`), and `div doctor`. |

---

## Quick Start

```bash
# Verify your environment & run a live JIT + RAII zero-leak self-test
div doctor

# Scaffold a new project
div init hello_div
cd hello_div
div run src/main.div

# Run built-in tests & dual-backend microbenchmarks
div test examples
div bench examples/21_benchmarks.div --compare

# Build standalone optimized executable (LLVM -O3)
div build examples/20_tcp_db_and_redis.div --exe --release

# Build drop-in native libraries for Python, Node.js, or WebAssembly
div build examples/18_trojan_node_and_wasm.div --for node --release
div build examples/18_trojan_node_and_wasm.div --for wasm --release

# Build 0-dependency bare-metal ELF64 object file (x86_64 or AArch64) with u8/u16/u32 & inline asm!
div build examples/25_kernel_fixed_width_and_asm.div --no-std --target x86_64-none
```

---

## Measured Benchmarks (Windows x86_64, Intel Core i5-14400F)

All numbers below are directly measured on real hardware (never estimated):

- **SoA 50M rows (`Table<soa struct>`, LLVM `-O3`):** `5.47x` faster than idiomatic Rust AoS (`rustc 1.98.1 -O3`), `153.6x` faster than Python 3.11.
- **Node.js `v22.22.0` N-API v8 `.node` (`8.5 KB`, zero `node-gyp`):** `4.18x` faster than V8 on `fib(38)`, `12.05x` faster than V8 on in-place `Float64Array` AVX2 compute.
- **WebAssembly SIMD128 `.wasm` (`2.1 KB`):** `9.21x` faster than V8 JavaScript on `Float64Array` transforms.
- **HTTP Non-Blocking `WSAPoll` Event-Loop Server (`std.http`, `3,584 B` LLVM `-O3` `.exe`):** **`314,357 req/sec`** at **128 concurrent Keep-Alive connections** (P99 `899 µs`) and **`188,092–193,048 req/sec`** (P99 `94–98 µs`) at 8 connections on fixed CPU-core workers.
- **Native TLS 1.2/1.3 & PostgreSQL v3.0 (`std.tls` + `std.pg`, `6,656 B` LLVM `-O3` `.exe`):** Zero external crates; certified live over Windows SChannel SSPI (`ECDHE-RSA-AES128/256-GCM`), strict Root CA rejection (`526`), PostgreSQL `SSLRequest` → TLS → `SCRAM-SHA-256` → `$1` bind → `'X'` Terminate, and **`0` heap leaks**.
- **Bare-Metal `no_std` ELF64 (`x86_64-none` `912 B`, `aarch64-none` `832 B`):** Verified via `llvm-nm` (**0 undefined external symbols**) and `llvm-objdump -d` (exact hardware `mfence`/`pause`/`addw`/`movl`/`ud2` on x86_64 and `dsb sy`/`str w8`/`isb`/`wfi` on AArch64).

---

## Building From Source

Requires Rust toolchain (`rustc` + `cargo` + `rust-lld`). LLVM `clang` is recommended for `--release`, `--for wasm`, cross-compilation, and `--no-std`.

```bash
cargo build --release --workspace
cargo test --workspace
```

To create a versioned distribution bundle with `SHA256SUMS.txt` on Windows:

```powershell
powershell -ExecutionPolicy Bypass -File scripts\package_release.ps1
```

---

## Architecture (14 Zero-Warning Crates)

`divc_span` → `divc_lexer` → `divc_parser` → `divc_pkg` → `divc_modules` → `divc_sema` → `divc_vra` → `divc_codegen_cranelift` / `divc_codegen_c` + `div_rt` + `divc_fmt` + `divc_lsp` + `divc_fuzz` + `div_cli`.
