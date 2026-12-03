# DIV Language Specification for AI Agents & LLMs (`div v1.1.0`)

> **Purpose:** Dense, zero-ambiguity reference designed so LLMs (Claude, ChatGPT, Gemini, Cursor, Copilot, autonomous coding agents) write **100% valid, idiomatic, zero-leak DIV code on the first attempt**.
> **Formal Grammar:** [GRAMMAR.ebnf](GRAMMAR.ebnf) · **Full Book:** [THE_DIV_BOOK.md](THE_DIV_BOOK.md) · **Frozen ABI:** [DIV_ABI_V1.md](DIV_ABI_V1.md)

---

## 1. Critical Rules: DO vs. DON'T (Anti-Hallucination Checklist)

When generating DIV code, **NEVER** bleed Rust, Go, or TypeScript syntax into DIV:

| Common LLM Mistake (DON'T ❌) | Valid DIV v1.1.0 Syntax (DO ✅) | Why |
| :--- | :--- | :--- |
| `&x`, `&mut x`, `&'a str` | `x` (default `in`), `mut x`, `str` | DIV uses VRA (`in`/`mut`/`take`), zero `&` or `'a` lifetimes! |
| `foo(x)` when param is `mut`/`take` | `foo(mut x)` / `foo(take x)` | Call-site explicitness (`E0209`) prevents hidden mutations/moves. |
| `Vec::new()`, `String::from("hi")` | `Vec.new()`, `String.from("hi")` | Path & static separator is **`.`** (dot), NEVER `::`! |
| `use std::fs;` | `import std.fs` | Module imports use `import` + dots. |
| `println!("x = {}", x);` | `print("x =", x)` | Built-in `print(...)` takes comma-separated args, no `!`, no `;`. |
| `identity::<i64>(42)` | `identity<i64>(42)` | Zero turbofish! |
| `async fn fetch()` / `.await` | `scope \|s\| { let t = s.spawn(\|\| ...); t.join() }` | Zero async function coloring! |
| `let x = 1; x = 2;` | `let mut x = 1` then `x = 2` | Immutable by default (`E0206`). |
| `fn add(a: i64, b: i64) -> i64 { a + b }` | Both tail expr and `return a + b` work | Both are valid; `return` is preferred for clarity. |
| `ptr_read_u64(p)` or `asm!("mfence")` outside `unsafe` | `unsafe { asm!("mfence"); ptr_read_u64(p) }` | Enforced by `E0310`. |
| `u32` assigned into `u8` implicitly | Match widths or use `u64`/`i64` for lossless widening | Narrowing rejected (`E0208`); integer literals fit any int type. |
| `match n { 0 => "zero" }` | Always add `_ => "..."` on integers | Exhaustive match enforced (`E0225`). |
| `for i in 0..=10` | `for i in 0..11` | Only half-open range `..` exists. |
| `map.insert(k, v)` / `map.contains_key(k)` | `map.set(k, v)` / `map.has(k)` | DIV `HashMap` uses `.set`, `.get`, `.has`. |
| `let arr = [1, 2, 3]` | `let mut v: Vec<i64> = Vec.new(); v.push(1)` | No `[...]` array literal; use `Vec<T>`, `Table<T>`, or `Slice<T>`. |

---

## 2. Rosetta Stone (Rust / Go / Python → DIV)

### Variables, Functions, Explicit `mut` / `take`
```div
fn deposit(mut balance: i64, amount: i64) -> i64 {
    balance += amount
    return balance
}

fn consume_label(take s: String) -> i64 {
    return s.len
} // `s` auto-drops here via deterministic RAII (0 leaks)
```

### Structs (`struct`, `soa struct`, `abi struct`), Generics & Interfaces
```div
// Regular struct
struct Point { x: f64, y: f64 }

// 64-byte cache-line aligned columnar SIMD struct (use with Table<T>)
soa struct Account { id: i64, balance: f64, active: i64 }

// C11 natural-alignment FFI / hardware struct
abi struct PciHeader { vendor: u16, device: u16, class_rev: u32, bar0: u32 }

// Generics + Lightweight Interface
interface Measurable {
    fn score(self) -> i64
}

struct Box<T> { value: T }

impl Measurable for Box<i64> {
    fn score(self) -> i64 { return self.value }
}
```

### Enums, Exhaustive `match`, `Result<T, E>` & `?`
```div
enum Status {
    OkCode(i64),
    NotFound,
}

fn parse_positive(n: i64) -> Result<i64, i64> {
    if n <= 0 {
        return Err(400)
    }
    return Ok(n)
}

fn pipeline(n: i64) -> Result<i64, i64> {
    let v = parse_positive(n)?
    return Ok(v * 2)
}
```

### Lexical Arena (`region`) & Structured Concurrency (`scope |s|`)
```div
struct Node { val: i64 }

fn fast_arena() -> i64 {
    return region tmp {
        let a = @tmp Node { val: 20 }
        let b = @tmp Node { val: 22 }
        a.val + b.val
    } // O(1) bulk reset; `@tmp` pointers cannot escape (`E0305`)
}

fn parallel_sum() -> i64 {
    let tag = shared.new(String.from("job-1"))
    let mut sum = 0
    scope |s| {
        let t1 = s.spawn(|| { return tag.clone().get().len + 10 })
        let t2 = s.spawn(|| { return 27 })
        sum = t1.join() + t2.join()
    }
    return sum
}
```

---

## 3. Complete Built-in & Stdlib API Surface (`v1.1.0`, Zero External Crates)

### Built-in Functions
- **General:** `print(...)`, `assert(cond[, msg])`, `now_ms() -> f64`, `sleep_ms(ms: i64)`, `thread_id() -> i64`, `live_allocs() -> i64`, `black_box(x: T) -> T`
- **Result Constructors:** `Ok(val)`, `Err(err)`
- **Unsafe Raw/MMIO (`unsafe { ... }` only — `E0310`):**
  `addr_of(s: struct) -> u64`, `slice_ptr(s: Slice<T>) -> u64`,
  `ptr_read_u8(addr) -> u64`, `ptr_write_u8(addr, val)`,
  `ptr_read_u16(addr) -> u16`, `ptr_write_u16(addr, val)`,
  `ptr_read_u32(addr) -> u32`, `ptr_write_u32(addr, val)`,
  `ptr_read_u64(addr) -> u64`, `ptr_write_u64(addr, val)`,
  `asm!("instruction")`

### Core Collections (Deterministic RAII Auto-Drop)
- **`String`:** `String.new()`, `String.from(s)`, `.len`, `.push_str(s)`, `.push_i64(n)`, `.equals(s) -> bool`, `.contains(s) -> bool`
- **`Vec<T>`:** `Vec.new()`, `.len`, `.push(v)`, `.pop() -> T`, `v[i]`
- **`HashMap<K, V>`:** `HashMap.new()`, `.len`, `.set(k, v)`, `.get(k) -> V`, `.has(k) -> bool`
- **`Table<soa struct>`:** `Table.new(cap)`, `.len`, `.push(row)`, `for row in table { ... }`
- **`shared<T>`:** `shared.new(val)`, `.clone()`, `.get()`, `.refcount() -> i64`, `.is_unique() -> bool`

### Standard Library Modules (`import std.<mod>`)
- **`std.fs`:** `fs.read_to_string(path)`, `fs.write_string(path, data)`, `fs.append_string(path, data)`, `fs.exists(path) -> bool`, `fs.remove(path)`
- **`std.env`:** `env.get(key) -> Result<String, i64>`, `env.set(k, v)`, `env.args_count() -> i64`, `env.arg(i) -> Result<String, i64>`, `env.cwd() -> Result<String, i64>`
- **`std.json`:** `json.parse(s) -> Result<json.Value, i64>`, `json.object()`, `json.array()`, `.get(k)`, `.get_str(k)`, `.get_i64(k)`, `.get_f64(k)`, `.get_bool(k)`, `.at(i)`, `.set_str(k, v)`, `.set_i64(k, v)`, `.push(v)`, `.stringify() -> String`
- **`std.http`:** `http.Server.new(addr).get(path, fn).post(path, fn).put(path, fn).delete(path, fn).listen()` (handler `fn(req: http.Request, mut res: http.Response)` with `req.method()`, `req.path()`, `req.query(k)`, `req.query_i64(k)`, `req.header(h)`, `req.body()`, `req.json()`, `res.header(k, v)`, `res.text(code, s)`, `res.json(code, s)`, `res.json_i64(code, k, v)`, `res.send_json(code, jval)`)
- **`std.tcp`:** `tcp.bind(addr) -> Result<tcp.Listener, i64>`, `tcp.connect(addr) -> Result<tcp.Stream, i64>`, `listener.local_port() -> i64`, `listener.accept()`, `stream.write(s)`, `stream.read_line()`, `stream.read_bytes(n)`, `.close()`
- **`std.tls`:** `tls.connect(host, port) -> Result<tls.Stream, i64>`, `tls.connect_insecure(host, port)`, `tls.https_get(url) -> Result<String, i64>`, `tls.https_get_insecure(url)`, `tls.https_post(url, body, ctype)`, `stream.write(s)`, `stream.read_line()`, `stream.read_bytes(n)`, `stream.close()`
- **`std.db`:** `db.open(path) -> Result<db.Store, i64>` (`.set`, `.set_i64`, `.get`, `.get_i64`, `.has`, `.delete`, `.len`, `.compact`, `.close`) & `db.redis_connect(addr) -> Result<db.Redis, i64>` (`.ping`, `.set`, `.get`, `.incr`, `.del`, `.close`)
- **`std.pg`:** `pg.connect(conn_str) -> Result<pg.Client, i64>` (supports `SCRAM-SHA-256`, `MD5`, `?sslmode=require` / `require-insecure`; `conn.ping()`, `conn.exec(sql)`, `conn.exec_param(sql, p1)`, `conn.query(sql) -> Result<pg.Rows, i64>`, `conn.query_param(sql, p1)`, `rows.len()`, `rows.cols()`, `rows.col_name(c)`, `rows.get_str(r, c)`, `rows.get_i64(r, c)`, `rows.is_null(r, c)`)

---

## 4. Recommended Autonomous Agent Workflow

Always verify generated DIV code using this fast loop (`< 15 ms` per iteration):
```bash
div check file.div              # Parse + TypeCheck + VRA safety (~1 ms)
div fmt file.div                # Canonical formatting (~0.5 ms)
div test file.div               # Native JIT test execution + RAII check (~5 ms)
div build file.div --exe --release   # LLVM Clang -O3 optimized standalone binary
```

### Self-Healing Diagnostic Codes
- `E0206`: Mutating an immutable binding → add `mut` (`let mut x = ...`).
- `E0208`: Type mismatch / disallowed implicit narrowing.
- `E0209`: Missing explicit `mut` or `take` at call site.
- `E0225`: Non-exhaustive `match` → cover all variants or add `_ => ...`.
- `E0301` / `E0302`: Use-after-move (`take`) or move inside a loop.
- `E0303`: Mutable aliasing violation (passing same var twice when one is `mut`).
- `E0305`: Region reference `@r` escaping `region r { ... }`.
- `E0310`: Raw pointer intrinsic or `asm!` used outside `unsafe { ... }`.
- `E0311`: Heap/OS stdlib feature used in `--no-std` / `@no_std`.
