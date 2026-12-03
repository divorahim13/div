# Fair Benchmark Counterpart (Python __slots__): 5,000,000 Accounts, 1x scan scaled (or 10x if fast)
# Note: we run 2 passes and scale cleanly OR run full 1M rows? Let's run EXACT 1,000,000 rows x 10 scans (10M) or 5M x 1 scan!
# Actually 5M __slots__ objects in Python is fast to test 1 scan (~150ms) -> let's run 5,000,000 rows x 10 scans honestly if under 5s!
import time

class FastAccount:
    __slots__ = ("id", "tier", "region_code", "created_at", "updated_at", "risk_score", "balance", "active")
    def __init__(self, id, tier, region_code, created_at, updated_at, risk_score, balance, active):
        self.id = id
        self.tier = tier
        self.region_code = region_code
        self.created_at = created_at
        self.updated_at = updated_at
        self.risk_score = risk_score
        self.balance = balance
        self.active = active

def scan_active_balance(accounts, fee_rate):
    factor = 1.0 - fee_rate
    total = 0.0
    for acc in accounts:
        if acc.active != 0:
            total += acc.balance * factor
    return total

def main():
    n = 1_000_000  # 1M rows in Python (5x smaller than DIV/Rust so it finishes quickly without eating 1GB+ RAM)
    t_pop0 = time.perf_counter()
    accounts = [
        FastAccount(
            i, i % 5, i % 16, 1700000000 + i, 1700001000 + i, 0.15,
            250.5 if i % 4 == 0 else 100.25, i % 2
        )
        for i in range(n)
    ]
    pop_ms = (time.perf_counter() - t_pop0) * 1000.0

    t_scan0 = time.perf_counter()
    checksum = 0.0
    for _ in range(10):
        checksum += scan_active_balance(accounts, 0.05)
    scan_ms = (time.perf_counter() - t_scan0) * 1000.0

    print(f"Python __slots__ (1M rows x 10 scans = 10M rows; est 5x for 50M) => checksum*5 = {checksum * 5:.1f}")
    print(f"  Populate 1M rows : {pop_ms:.2f} ms (est 5M: {pop_ms * 5:.0f} ms)")
    print(f"  10x Scan (10M)   : {scan_ms:.2f} ms (est 50M: {scan_ms * 5:.0f} ms)")

if __name__ == "__main__":
    main()
