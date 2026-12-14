"""验证：Rust BTP1 今日到底有没有入场，还是完全卡死了。"""
import sys
sys.path.insert(0, "src")
from bigbi.backtest.runner import run_backtest
from bigbi.config.schema import load_config

cfg = load_config("configs/okx_02.json")
result = run_backtest(cfg, ["BTC-USDT-SWAP"], "2026-12-14", "2026-12-14")

print("\n=== Fills by strategy ===")
from collections import Counter
fc = Counter()
for f in result.get("fills", []):
    strat = f.get("strategy", "?")
    reason = f.get("reason", "?")
    fc[(strat, reason)] += 1
for (s, r), c in sorted(fc.items(), key=lambda x: -x[1]):
    print(f"  strat={s:6s}  reason={r:45s}  count={c}")

print("\n=== btp1_entry traces (dynamic reason strings) ===")
tc = Counter()
for t in result.get("traces", []):
    code = t.get("reason", "")
    if code.startswith("btp1_entry"):
        tc[code[:60]] += 1
for k, c in sorted(tc.items(), key=lambda x: -x[1]):
    print(f"  count={c:3d}  {k}")

if not tc:
    print("  (NONE — BTP1 今日完全没有入场 trace!)")

print("\n=== btp1_no_breakout sample context ===")
nob = [t for t in result.get("traces", []) if t["reason"] == "btp1_no_breakout"]
for t in nob[:3]:
    ctx = t.get("context", "")
    print(f"  ts={t.get('ts_ms')}  context={ctx[:300]}")
