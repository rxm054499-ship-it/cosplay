import json, sys
sys.path.insert(0, "src")
from pathlib import Path
from bigbi.backtest.report import build_btp2_boxes, build_boxes, load_config, get_range, QuietLog, BOX_MS, BAR_MS

cfg = load_config("configs/okx_02.json")
with open("backtest_btp2_v3.json") as f:
    result = json.load(f)

start_ms = int(result["start_ms"])
end_ms = int(result["end_ms"])

bars = get_range(cfg.live.account_name, "BTC-USDT-SWAP", start_ms - 120 * BAR_MS, end_ms, cfg.live.proxy, QuietLog())
bars = [b for b in bars if int(b["ts_ms"]) >= start_ms]

print(f"bars: {len(bars)}, start={bars[0]['ts_ms'] if bars else 'N/A'} end={bars[-1]['ts_ms'] if bars else 'N/A'}")

# BTP1
p1 = {"min_box_pct": 0.0008, "box_trend_min_pct": 0.3, "spin_body_pct": 0.00038, "near_breakout_bps": 0, "near_min_body_frac": 0}
boxes1 = build_boxes(bars, p1, [])
print(f"\nBTP1 boxes: {len(boxes1)}")
if boxes1:
    kinds = {}
    for b in boxes1:
        kinds[b[4]] = kinds.get(b[4], 0) + 1
    print(f"  kind distribution: {kinds}")

# BTP2
boxes2 = build_btp2_boxes(bars, atr_n=30, min_atr_ratio=1.0)
print(f"\nBTP2 boxes: {len(boxes2)}")
if boxes2:
    for b in boxes2[:5]:
        print(f"  ts={b[0]} kind={b[4]} label={b[7]} color={b[8]}")
    kinds = {}
    for b in boxes2:
        kinds[b[4]] = kinds.get(b[4], 0) + 1
    print(f"  kind distribution: {kinds}")
else:
    print("  NONE! 检查条件...")
    # 手动查 known 箱体
    known = []
    for i in range(len(bars) - 4):
        ts = int(bars[i]["ts_ms"])
        if ts % BOX_MS != 0:
            continue
        block = bars[i : i + 5]
        if any(int(b["ts_ms"]) != ts + k * BAR_MS for k, b in enumerate(block)):
            continue
        up = max(float(b["high"]) for b in block)
        low = min(float(b["low"]) for b in block)
        known.append({"ts": ts, "up": up, "low": low})
    print(f"  known boxes: {len(known)}")
    for i in range(1, min(4, len(known))):
        b0, b1 = known[i-1], known[i]
        r0 = b0["up"] - b0["low"]
        super_up = b1["low"] > b0["up"] - r0 * 0.786
        lo = b0["low"] + r0 * 0.236
        hi = b0["low"] + r0 * 0.382
        super_down = lo <= b1["up"] < hi
        print(f"  b0[{b0['ts']%10000000:07d}]=[{b0['low']:.1f},{b0['up']:.1f}] b1[{b1['ts']%10000000:07d}]=[{b1['low']:.1f},{b1['up']:.1f}] r0={r0:.1f} super_up={super_up} super_down={super_down}")
