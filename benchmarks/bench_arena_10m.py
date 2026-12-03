# Fair Benchmark Counterpart (Python): 10,000,000 per-request object allocations (1,000 requests x 10,000 items)
import time

class RequestItem:
    __slots__ = ("id", "price", "qty")
    def __init__(self, id, price, qty):
        self.id = id
        self.price = price
        self.qty = qty

def main():
    t0 = time.perf_counter()
    grand_total = 0
    for req_id in range(1000):
        acc = 0
        for i in range(10000):
            item = RequestItem(req_id + i, i * 3, (i % 7) + 1)
            acc += item.price * item.qty
        grand_total += acc
    elapsed_ms = (time.perf_counter() - t0) * 1000.0
    print(f"Python (__slots__) 10M Alloc => grand_total = {grand_total} | Exec: {elapsed_ms:.2f} ms")

if __name__ == "__main__":
    main()
