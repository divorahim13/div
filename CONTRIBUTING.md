# Contributing to DIV (`divc`)

Thank you for contributing to the DIV Programming Language! Every contribution is licensed under the **MIT License** ([LICENSE](LICENSE)).

## Engineering Standards (Non-Negotiable)

1. **Zero Warnings:** Both `cargo test --workspace` and `cargo build --release --workspace` MUST compile with `0` warnings (`RUSTFLAGS="-D warnings"` is enforced in CI).
2. **Dual-Backend Parity:** Language features and standard library intrinsics MUST work identically across **Cranelift JIT/AOT** (`crates/divc_codegen_cranelift`) and **LLVM/C `--release`** (`crates/divc_codegen_c`). Verify parity using `divc_fuzz` differential campaigns.
3. **Zero Heap Leaks:** Owned resources (`String`, `Vec<T>`, `HashMap<K, V>`, `Table<T>`, `json.Value`, `tcp.*`, `db.*`, `shared<T>`) MUST drop deterministically via RAII with `live_allocs()` delta == `0`.
4. **Stable ABI v1 (`div_abi_v1`):** Never alter frozen struct layouts or existing `div_rt_*` C-ABI signatures documented in [docs/DIV_ABI_V1.md](docs/DIV_ABI_V1.md). All layout conformance tests in `div_rt`, `divc_codegen_cranelift`, and `divc_codegen_c` MUST pass.
5. **Reproducible Benchmarks Only:** Never submit estimated or unmeasured performance claims. All benchmark numbers must be reproducible via `div bench` or `benchmarks/`.

## Local Verification Checklist Before Opening a PR

```bash
cargo test --workspace
cargo build --release --workspace
./target/release/div doctor
./target/release/div fmt --check examples
./target/release/div test examples
./target/release/div check examples/22_no_std_kernel_and_unsafe.div --no-std
```
