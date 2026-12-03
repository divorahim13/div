# Security Policy — DIV Programming Language

## Supported Versions

| Version | ABI | Security Updates |
| :--- | :--- | :--- |
| `1.0.x` | `div_abi_v1` | Supported |
| `< 1.0.0` | Pre-release | Unsupported |

## Reporting a Vulnerability

Please report memory-safety soundness bugs (VRA bypasses, double-frees, use-after-free in safe DIV code without `unsafe { ... }`), parser/compiler denial-of-service crashes (OOM / stack overflow), or `div pkg` SHA-256 lockfile verification bypasses privately before public disclosure:

- **Contact:** Open a private GitHub Security Advisory on the repository or email `security@divlang.dev`.
- Include a minimal `.div` reproducer, `div version` / `div doctor` output, and expected vs. actual behavior.
- Every confirmed compiler/VRA bug will be patched with a permanent regression test in `crates/divc_fuzz` or the relevant crate before public disclosure.
