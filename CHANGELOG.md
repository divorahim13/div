# Changelog — DIV Programming Language (`divc`)

All notable changes to the DIV compiler, runtime, standard library, and toolchain are documented here.

## [1.1.0] — 2026-12-03 (Production Backend, Native TLS/PostgreSQL & Bare-Metal Kernel Release)
### Added
- **Native PostgreSQL v3.0 Wire Protocol Driver (`std.pg` — 0 external crates):** Full RFC 1321 MD5, FIPS 180-4 SHA-256, HMAC-SHA256, PBKDF2-HMAC-SHA256, OpenSSL-verified RFC 7677 `SCRAM-SHA-256` authentication, Simple (`'Q'`) and SQL-injection-proof Extended (`'P'/'B'/'D'/'E'/'S'` `$1` bind) queries, SQL `NULL` inspection, polite `'X'` Terminate, and deterministic RAII auto-drop (`0` heap leaks).
- **Native OS TLS 1.2/1.3 & HTTPS (`std.tls` — 0 external crates):** Direct Windows SChannel SSPI (`secur32.dll`, system Root CA verification + explicit `*_insecure` dev mode) and Unix dynamic `dlopen` OpenSSL (`libssl.so.3` / `libssl.dylib`). Includes `tls.connect`, `tls.https_get`, `tls.https_post`, `tls.Stream` RAII auto-close, HTTP `Content-Length` & chunked decoding, and strict `SEC_I_CONTEXT_EXPIRED` close-notify EOF handling.
- **PostgreSQL over TLS (`?sslmode=require` / `require-insecure`):** Full 8-byte PostgreSQL `SSLRequest` (`80877103`) wire upgrade into native OS TLS 1.2/1.3 before `SCRAM-SHA-256` startup, strictly rejecting unknown `sslmode` values with `Err(400)`.
- **High-Concurrency Non-Blocking Event-Loop HTTP Reactor (`std.http`):** Upgraded `div_rt::http` to a fixed-worker (`2..=16` CPU cores) non-blocking multiplexed event loop (`WSAPoll` on Windows / POSIX `poll` on Linux & macOS) with per-worker O(1) arena checkpoint/reset — certified at **`314,357 req/sec`** across **128 concurrent Keep-Alive connections** (`188,092–193,048 req/sec`, P99 `94–98 µs` at 8 connections) with a `3,584 B` LLVM `-O3` server binary.
- **Fixed-Width Hardware Integer Types (`u8`, `u16`, `u32`, `i32`):** Full C11 natural-alignment struct layout across both Cranelift JIT and LLVM/C (verified byte-for-byte via `addr_of` + volatile MMIO loads/stores), `Slice<u8/u16/u32/i32>` stride support, Trojan Horse `uint8_t`/`uint16_t`/`uint32_t`/`int32_t` & TypedArray mappings, and new volatile MMIO intrinsics `ptr_read_u16`, `ptr_write_u16`, `ptr_read_u32`, `ptr_write_u32`.
- **First-Class Inline Assembly (`asm!("...")`):** Guarded by `E0310` outside `unsafe { ... }`, permitted in `@no_std` / `--no-std`, emits real `__asm__ volatile("..." ::: "memory")` in LLVM/C and hardware fences in Cranelift JIT — audited via `llvm-objdump -d` on bare-metal ELF64 (`x86_64-none` `912 B`: `mfence` `0f ae f0`, `pause` `f3 90`; `aarch64-none` `832 B`: `dsb sy`, `isb`, `wfi`; **0 undefined symbols**).
- **Showcases 23, 24, 25:** `examples/23_postgres_wire_driver.div`, `examples/24_tls_https_and_pg_ssl.div`, and `examples/25_kernel_fixed_width_and_asm.div`.

### Changed
- Bumped all 14 workspace crates, VS Code extension (`1.1.0`), generated FFI headers/wrappers, `THE_DIV_BOOK.md`, `DIV_ABI_V1.md`, website, and release packaging scripts to **`1.1.0`** (100% additive under frozen `div_abi_v1`).

## [1.0.0] — 2026-12-03 (Official Production Release)
### Added
- **Stable ABI v1 Freeze (`div_abi_v1`):** Official specification ([docs/DIV_ABI_V1.md](docs/DIV_ABI_V1.md)), runtime introspection symbols `div_rt_abi_version() -> u32` & `div_rt_version_cstr()`, frozen `DivResult` struct, and automated size/alignment/offset conformance tests in `div_rt`, Cranelift, and LLVM/C.
- **Environment Diagnostics (`div doctor`):** Instant self-check verifying compiler & `div_abi_v1` runtime version, `div_rt` discovery, LLVM Clang optimizer, `rust-lld` linker, optional Python/Node hosts, and a live JIT + RAII zero-leak test.
- **Release Packaging (`scripts/package_release.ps1`):** Reproducible versioned distribution archive (`div-1.0.0-windows-x86_64.zip`) with `install.ps1` and verified `SHA256SUMS.txt`.
- **The DIV Book v1.0.0:** Expanded to 12 complete chapters covering `no_std` bare-metal, controlled `unsafe`, `div_abi_v1`, fuzzing, and release packaging.
- **VS Code Extension v1.0.0:** Updated syntax grammar for `bench`, `unsafe`, `Task`, hex (`0x...`), and binary (`0b...`) literals.

### Changed
- Bumped all 14 workspace crates, VS Code extension, and generated FFI headers/wrappers (`C`, `Python`, `Node`, `WASM`, `.d.ts`) to **`1.0.0`** (`div_abi_v1`).

## [0.9.2] — 2026-12-03 (Sprint `v1.0.2`: Freestanding `no_std` & Controlled `unsafe`)
- Added true freestanding `no_std` mode (`--no-std`, `@no_std`, `E0311`, `-ffreestanding -fno-builtin -fno-stack-protector -mno-red-zone`, hardware `__builtin_trap()` / `ud2`).
- Added controlled `unsafe { ... }` blocks (`E0310`) with 6 raw-memory/volatile MMIO intrinsics (`addr_of`, `slice_ptr`, `ptr_read_u8`, `ptr_write_u8`, `ptr_read_u64`, `ptr_write_u64`) and hex (`0x...`) / binary (`0b...`) integer literals across Cranelift JIT and LLVM Clang 20.
- Added bare-metal targets `x86_64-none` (`x86_64-unknown-none-elf`) and `aarch64-none` (`aarch64-unknown-none-elf`) verified via `llvm-nm` with **0 undefined external symbols**.

## [0.9.1] — 2026-12-03 (Sprint `v1.0.1`: Fuzzing & Differential Hardening)
- Added Crate #14 `divc_fuzz` (0 external dependencies, 5 campaigns / 3,118 cases including bit-for-bit Differential Cranelift JIT vs LLVM Clang 20 `-O3`).
- Found and permanently fixed 3 critical compiler bugs: parser error-recovery infinite-loop OOM, `HashMap.get()` borrowed temporary double-free across 30 codegen sites, and deep-nesting stack overflow (`MAX_PARSE_DEPTH = 48`, `E0109`).

## [0.8.3] — 2026-12-03 (Fase `v0.8`: Ecosystem, Drivers, Profiler & Book)
- Built-in `bench "..."` syntax, anti-DCE `black_box(x)`, statistical profiler `div bench [--release|--compare|--json]`, and *The DIV Book*.
- Native zero-dep `std.tcp`, crash-safe IEEE 802.3 CRC32 WAL `std.db`, and Redis RESP2/RESP3 client (26 C-ABI symbols, 0 leaks).
- Crate #13 `divc_pkg`: zero-dep package manager with FIPS 180-4 SHA-256 `div.lock` and transitive dependency resolution.

## [0.5.3] — 2026-12-02 (Fase `v0.5`: Dual-Backend LLVM 20, Trojan Horse & Cross-Linking)
- Crate #12 `divc_codegen_c`: Freestanding C11 + LLVM Clang 20 `-O3 -march=native` AVX2 backend.
- Trojan Horse targets `--for node` (zero-`node-gyp` N-API v8 `.node`) and `--for wasm` (WASM32 SIMD128 `.wasm`).
- Cross-platform linker driver (Windows COFF, Linux ELF64 `x86_64`/`aarch64`, macOS Mach-O) and recursive collection element destructors (`Vec<Vec<String>>`, `HashMap<K, Vec<String>>`).

## [0.4.3] — 2026-12-02 (Fase `v0.4`: Deterministic RAII, Stdlib & Concurrency)
- Deterministic RAII Auto-Drop + recursive struct/enum drop glue (`0` leaks).
- Native `std.fs`, `std.env`, RFC 8259 `std.json`, full REST `std.http`, `Type::Never`, multi-core structured `scope |s|`, and Perceus atomic `shared<T>`.

## [0.3.3] — 2026-12-02 (Fase `v0.3`: Generics, Interfaces, LSP & Formatter)
- User generics, lightweight `interface`/`impl` + `mut self`, monomorphization, Crate #10 `divc_lsp` + VS Code extension, and Crate #11 `divc_fmt`.

## [0.2.3] — 2026-12-02 (Fase `v0.2`: Expressive Core & Standalone `.exe`)
- `enum`, exhaustive `match`, `sret` native `Result<T, E>` + `?`, `String`/`Vec`/`HashMap`, standalone `div build --exe`, Crate #9 `divc_modules`, and built-in `div test`.

## [0.1.0] — 2026-12-02 (MVP Alpha)
- 5-station compiler pipeline (`divc_span`, `divc_lexer`, `divc_parser`, `divc_sema`, `divc_vra`, `divc_codegen_cranelift`, `div_rt`, `div_cli`), VRA safety, O(1) `region` arena, first-class `soa struct`, Python Trojan Horse DLL, and zero-copy `std.http` server.
