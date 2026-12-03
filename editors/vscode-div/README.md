# DIV Programming Language — Official VS Code Extension (`v0.3.2`)

Zero-dependency VS Code extension powered by **`div lsp`** (written in pure Rust, `< 5 ms` real-time analysis).

## Features
- **Syntax Highlighting:** Full TextMate grammar for `.div` files (`fn`, `struct`, `soa`, `enum`, `interface`, `impl`, `match`, `region`, `@arena`, `mut`, `take`, `test`).
- **Real-Time Diagnostics (`< 5 ms`):** Instant red squiggles for syntax, type mismatches, interface bounds (`E0240`–`E0242`), private cross-module access (`E0230`), and **VRA memory & region safety** (`E0301`–`E0307`) as you type — even before saving!
- **Hover Types & Signatures:** Point at any expression, function, struct, enum, interface, or DIV keyword.
- **Cross-File Go-to-Definition (`F12`):** Jump straight to local bindings, functions, structs, or imported module definitions (`math.manhattan` -> `utils/math.div`).
- **Smart Dot Autocomplete (`.`):** Struct fields, `impl` methods, `String`/`Vec`/`HashMap`/`Table` methods, enum variants, and imported module exports!
- **Outline & Symbol Picker (`Ctrl+Shift+O`):** Lists all `struct`, `enum`, `interface`, `impl` methods, `fn`, and `test` blocks.

## Instant Local Installation (Zero `npm install`!)
```powershell
.\editors\vscode-div\install-local.ps1
```
Then reload VS Code (`Ctrl+Shift+P` -> `Developer: Reload Window`) and open any `.div` file!
