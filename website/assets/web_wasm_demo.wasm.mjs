// Auto-generated DIV Trojan Horse WebAssembly Module (divc v1.1.0 — div_abi_v1 / WASM32 SIMD128)
// Universal ESM loader (Node.js + Browser + Edge) backed by `web_wasm_demo.wasm`.

async function _loadWasmBytes(source) {
  if (source instanceof Uint8Array || source instanceof ArrayBuffer) {
    return source;
  }
  const wasmUrl = source ? new URL(source, import.meta.url) : new URL("./web_wasm_demo.wasm", import.meta.url);
  if (typeof process !== "undefined" && process.versions && process.versions.node && wasmUrl.protocol === "file:") {
    const { readFile } = await import("node:fs/promises");
    return await readFile(wasmUrl);
  }
  const res = await fetch(wasmUrl);
  return await res.arrayBuffer();
}

function _toNumber(v) {
  return typeof v === "bigint" ? Number(v) : v;
}

/**
 * Instantiates the DIV WebAssembly module `web_wasm_demo`.
 * High-level methods automatically marshal TypedArray slices via DIV's built-in O(1) bump arena.
 * For zero-copy reuse across calls, access `mod._wasm` (`memory`, `alloc`, `reset`, `exports`).
 */
export async function load(source) {
  const bytes = await _loadWasmBytes(source);
  const { instance } = await WebAssembly.instantiate(bytes, {});
  const raw = instance.exports;
  const memory = raw.memory;
  const alloc = raw.div_wasm_alloc;
  const reset = raw.div_wasm_reset;
  const heapUsed = raw.div_wasm_heap_used;

  function _copyIn(arr, TypedArr, elemBytes) {
    const len = arr.length;
    const ptr = alloc(len * elemBytes);
    if (ptr === 0 && len > 0) throw new RangeError("DIV WASM arena out of memory");
    const view = new TypedArr(memory.buffer, ptr, len);
    if (arr instanceof TypedArr) {
      view.set(arr);
    } else {
      for (let i = 0; i < len; i++) view[i] = arr[i];
    }
    return { ptr, len };
  }

  return {
    _wasm: { memory, alloc, reset, heapUsed, exports: raw },
    fib(n) {
      const _res = raw.fib(BigInt(n));
      return _toNumber(_res);
    },
    apply_discount_and_sum(prices, discount) {
      try {
        const _prices_buf = _copyIn(prices, Float64Array, 8);
        const _res = raw.apply_discount_and_sum(_prices_buf.ptr, BigInt(_prices_buf.len), discount);
        if (prices instanceof Float64Array) { prices.set(new Float64Array(memory.buffer, _prices_buf.ptr, _prices_buf.len)); } else { const _wb = new Float64Array(memory.buffer, _prices_buf.ptr, _prices_buf.len); for (let _i = 0; _i < _prices_buf.len; _i++) prices[_i] = _wb[_i]; }
        return _res;
      } finally {
        reset();
      }
    },
  };
}
