# Fair Benchmark Counterpart (Python): Pure CPU recursive fib(38)
import time

def fib(n: int) -> int:
    if n <= 1:
        return n
    return fib(n - 1) + fib(n - 2)

def main():
    t0 = time.perf_counter()
    res = fib(38)
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    print(f"Python fib(38) = {res} | Exec: {elapsed_ms:.2f} ms")

if __name__ == "__main__":
    main()
