// Auto-generated TypeScript declarations by DIV Compiler (divc v1.1.0 — div_abi_v1)
// Module: web_wasm_demo

export interface DivWasmLowLevel {
  memory: WebAssembly.Memory;
  alloc(byteLength: number): number;
  reset(): void;
  heapUsed(): number;
  exports: Record<string, unknown>;
}

export interface DivWasmModule {
  _wasm: DivWasmLowLevel;
  fib(n: number): number;
  apply_discount_and_sum(prices: Float64Array, discount: number): number;
}

export function load(source?: string | URL | Uint8Array | ArrayBuffer): Promise<DivWasmModule>;
