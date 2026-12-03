"""range_watch P0 扫描编排：过滤 → 拉 1H → 分类 → 排名 → CSV + 控制台输出。

只读，不下单。运行：`bigbi range-watch-scan --proxy ... [--symbols ...] [--out ...]`
"""

from __future__ import annotations

import csv
import sys
import time
from collections import Counter
from datetime import datetime
from pathlib import Path

from .classify import analyze
from .market import (
    fetch_1h_many,
    fetch_all_tickers,
    fetch_swap_instruments,
    liquidity_filter,
)
from .params import ScanParams

# 用户给出的两个"拉升后横盘"样例，用于自检命中
_EXAMPLE_SYMBOLS = ["UNITREE-USDT-SWAP", "APP-USDT-SWAP"]

_CSV_FIELDS = [
    "rank", "symbol", "state", "direction", "score", "lever", "lever_tier",
    "last", "B_pct", "ER", "contain", "slope_pct",
    "ema_band_pct", "ema_fast_slope_pct", "ema_ready",
    "ema_fast_last", "ema_slow_last", "ema_trend_used",
    "sm_found", "sm_dir", "sm_body_pct", "sm_body_ratio", "sm_bars", "sm_age_hours",
    "sm_range_pct", "sm_retrace", "pre_range_pct", "contrast_ok",
    "impulse_ret_pct", "impulse_hours", "impulse_ER", "retrace", "vol_shrink",
    "box_high", "box_low", "p0", "D_entry_pct", "trigger_up", "trigger_down",
    "spread_pct", "vol24h", "reject_reasons",
]


def _norm(bars: list[dict]) -> list[dict]:
    """把 OKX/cache 的 bar（open/high/low/close/volume）映射成 classify 用的 o/h/l/c/v。"""
    out = []
    for b in bars:
        out.append(
            {
                "ts_ms": b["ts_ms"],
                "o": float(b["open"]),
                "h": float(b["high"]),
                "l": float(b["low"]),
                "c": float(b["close"]),
                "v": float(b["volume"]),
            }
        )
    return out


def _lever_tier(lever: float) -> str:
    if lever >= 50:
        return "high"
    if lever >= 20:
        return "mid"
    return "low"


def _row_for_csv(rank: int, r: dict) -> dict:
    return {
        "rank": rank,
        "symbol": r.get("symbol"),
        "state": r.get("state"),
        "direction": r.get("direction"),
        "score": f"{r.get('score', 0):.4f}",
        "lever": r.get("lever"),
        "lever_tier": _lever_tier(float(r.get("lever") or 0)),
        "last": r.get("last"),
        "B_pct": f"{r.get('B_pct', 0):.3f}",
        "ER": f"{r.get('ER', 0):.3f}",
        "contain": f"{r.get('contain', 0):.2f}",
        "slope_pct": f"{r.get('slope_pct', 0):+.3f}",
        "ema_band_pct": f"{r.get('ema_band_pct', 0):.3f}",
        "ema_fast_slope_pct": f"{r.get('ema_fast_slope_pct', 0):+.3f}",
        "ema_ready": r.get("ema_ready"),
        "ema_fast_last": f"{r.get('ema_fast_last', 0):.4f}",
        "ema_slow_last": f"{r.get('ema_slow_last', 0):.4f}",
        "ema_trend_used": r.get("ema_trend_used", False),
        "sm_found": r.get("sm_found", False),
        "sm_dir": r.get("sm_dir", 0),
        "sm_body_pct": f"{r.get('sm_body_pct', 0):.2f}",
        "sm_body_ratio": f"{r.get('sm_body_ratio', 0):.2f}",
        "sm_bars": r.get("sm_bars", 0),
        "sm_age_hours": r.get("sm_age_hours", 0),
        "sm_range_pct": f"{r.get('sm_range_pct', 0):.2f}",
        "sm_retrace": f"{r.get('sm_retrace', 0):.2f}",
        "pre_range_pct": f"{r.get('pre_range_pct', 0):.2f}",
        "contrast_ok": r.get("contrast_ok", False),
        "impulse_ret_pct": f"{r.get('impulse_ret_pct', 0):+.2f}",
        "impulse_hours": r.get("impulse_hours"),
        "impulse_ER": f"{r.get('impulse_ER', 0):.3f}",
        "retrace": f"{r.get('retrace', 0):.2f}",
        "vol_shrink": f"{r.get('vol_shrink', 0):.2f}",
        "box_high": r.get("box_high"),
        "box_low": r.get("box_low"),
        "p0": r.get("p0"),
        "D_entry_pct": f"{r.get('D_entry_pct', 0):.3f}",
        "trigger_up": r.get("trigger_up"),
        "trigger_down": r.get("trigger_down"),
        "spread_pct": f"{r.get('spread_pct', 0):.3f}",
        "vol24h": f"{r.get('vol24h', 0):.0f}",
        "reject_reasons": "; ".join(r.get("reject_reasons", [])),
    }


def run_scan(
    proxy: str,
    symbols: list[str] | None = None,
    demo: bool = False,
    params: ScanParams | None = None,
    out: str | None = None,
    concurrency: int = 5,
    verbose: bool = False,
) -> dict:
    """执行一轮扫描。打印到控制台，写 CSV。返回 {qualified, rejected, candidates, errors}。"""
    params = params or ScanParams()
    t0 = time.time()

    print(f"[scan] 拉取合约池与全量 tickers (demo={demo}) ...")
    insts = fetch_swap_instruments(proxy, demo=demo)
    tickers = fetch_all_tickers(proxy, demo=demo)
    now_ms = int(time.time() * 1000)
    candidates = liquidity_filter(insts, tickers, params, now_ms)
    print(f"[scan] 合约池 {len(insts)} → 流动性过滤后 {len(candidates)} 个候选")

    if symbols:
        want = set(symbols)
        candidates = [c for c in candidates if c["inst_id"] in want]
        missing = want - {c["inst_id"] for c in candidates}
        if missing:
            print(f"[scan] WARNING: 指定币种未通过流动性过滤或不存在: {sorted(missing)}")
        print(f"[scan] 限定扫描 {len(candidates)} 个币种")

    if not candidates:
        print("[scan] 没有候选币种，退出")
        return {"qualified": [], "rejected": [], "candidates": [], "errors": []}

    syms = [c["inst_id"] for c in candidates]
    print(f"[scan] 拉取 1H K 线（{len(syms)} 个，并发 {concurrency}）...")
    bars_map, errors = fetch_1h_many(syms, proxy, params.lookback_1h, concurrency)
    if errors:
        print(f"[scan] {len(errors)} 个币种拉取失败（已跳过）:")
        for e in errors[:8]:
            print(f"        - {e}")

    cand_by_id = {c["inst_id"]: c for c in candidates}
    rows: list[dict] = []
    for inst_id in syms:
        bars = _norm(bars_map.get(inst_id, []))
        c = cand_by_id[inst_id]
        r = analyze(bars, params, c["lever"], c["last"])
        r["symbol"] = inst_id
        r["last"] = c["last"]
        r["spread_pct"] = c["spread_pct"]
        r["vol24h"] = c["vol24h"]
        rows.append(r)

    qualified = sorted(
        [r for r in rows if r["qualified"]],
        key=lambda r: (-r["score"], r.get("sm_age_hours", 999)),
    )
    rejected = [r for r in rows if not r["qualified"]]

    # ---- 控制台：摘要 ----
    elapsed = time.time() - t0
    state_counter = Counter(r["state"] for r in qualified)
    tier_counter = Counter(_lever_tier(float(r.get("lever") or 0)) for r in qualified)
    print("\n" + "=" * 78)
    print(f" 扫描完成：{len(qualified)} 个入选 / {len(rejected)} 个未入选 "
          f"（用时 {elapsed:.1f}s，拉取失败 {len(errors)}）")
    print(f"  状态分布：{dict(state_counter)}  杠杆分层：{dict(tier_counter)}")
    print("=" * 78)

    # ---- 控制台：入选榜单 ----
    if qualified:
        print(f"\n{'rank':>4} {'symbol':<22} {'state':<10} {'score':>7} {'L':>4} "
              f"{'age':>4} {'B%':>6} {'ER':>5} {'smB%':>6} {'impH':>4} {'Dentry%':>7} {'dir':<5}")
        print("-" * 100)
        for i, r in enumerate(qualified, 1):
            print(f"{i:>4} {r['symbol']:<22} {str(r['state']):<10} {r['score']:>7.3f} "
                  f"{r.get('lever',0):>4.0f} {r.get('sm_age_hours',0):>4} "
                  f"{r.get('B_pct',0):>6.2f} {r.get('ER',0):>5.3f} "
                  f"{r.get('sm_body_pct',0):>6.1f} {r.get('impulse_hours',0):>4} "
                  f"{r.get('D_entry_pct',0):>7.3f} {str(r.get('direction')):<5}")

    # ---- 控制台：样例币自检 ----
    print("\n--- 样例币自检（UNITREE / APP 应为 post_pump）---")
    check = _EXAMPLE_SYMBOLS + (symbols or [])
    seen = set()
    for s in check:
        if s in seen:
            continue
        seen.add(s)
        r = next((x for x in rows if x["symbol"] == s), None)
        if r is None:
            print(f"  {s}: 未拉到数据/未通过过滤")
            continue
        tag = "OK" if (r["qualified"] and r["state"] in ("post_pump", "post_dump", "flat")) else "MISS"
        trend_tag = " [ema-trend]" if r.get("ema_trend_used") else ""
        d = r.get("sm_dir", 0)
        sm_label = "阳" if d > 0 else ("阴" if d < 0 else "无")
        ctag = "OK" if r.get("contrast_ok") else "NO"
        _sc = r.get("score")
        _sc = 0.0 if _sc is None else float(_sc)
        print(f"  {s}: {tag}  qualified={r['qualified']} state={r['state']}{trend_tag} "
              f"score={_sc:.3f} B={r.get('B_pct',0):.2f}% "
              f"ER={r.get('ER',0):.3f} slope={r.get('slope_pct',0):+.3f}%/h "
              f"sm={sm_label}({r.get('sm_body_pct',0):.1f}%/{r.get('sm_bars',0)}h,"
              f"{r.get('sm_age_hours',0)}h前) "
              f"preRng={r.get('pre_range_pct',0):.1f}% contrast={ctag} "
              f"ema_band={r.get('ema_band_pct',0):.2f}% "
              f"impulse={r.get('impulse_ret_pct',0):+.2f}%/{r.get('impulse_hours',0)}h "
              f"retrace={r.get('retrace',0):.2f}")
        if not r["qualified"]:
            print(f"      拒绝理由: {r['reject_reasons']}  "
                  f"(sm_body={r.get('sm_body_pct',0):.2f}% sm_age={r.get('sm_age_hours',0)}h "
                  f"contrast={r.get('contrast_ok')} preRng={r.get('pre_range_pct',0):.2f}%)")

    # ---- 控制台：未入选 Top 拒绝理由（帮助调参）----
    if rejected and verbose:
        reason_counter: Counter = Counter()
        for r in rejected:
            for reason in r.get("reject_reasons", []):
                # 归并：取首段（到第一个空格/=/</> 为止），去掉具体数值
                key = reason.split(" ")[0].split("=")[0].split(">")[0].split("<")[0]
                reason_counter[key] += 1
        print("\n--- 未入选原因 Top（归并后）---")
        for reason, cnt in reason_counter.most_common(10):
            print(f"  {cnt:>4}  {reason}")

    # ---- 写 CSV ----
    if out is None:
        stamp = datetime.now().strftime("%Y%m%d_%H%M%S")
        out = str(Path("reports") / f"range_watch_scan_{stamp}.csv")
    Path(out).parent.mkdir(parents=True, exist_ok=True)
    with open(out, "w", encoding="utf-8", newline="") as f:
        w = csv.DictWriter(f, fieldnames=_CSV_FIELDS)
        w.writeheader()
        for i, r in enumerate(qualified, 1):
            w.writerow(_row_for_csv(i, r))
        # 未入选也写入（rank=0），便于调参时看特征
        for r in rejected:
            w.writerow(_row_for_csv(0, r))
    print(f"\n[scan] CSV 已写入: {out}")
    if not qualified:
        print("[scan] 本轮无入选币种。可调高 max_box_pct / 调低 pump_min_pct 后重跑。")

    return {
        "qualified": qualified,
        "rejected": rejected,
        "candidates": candidates,
        "errors": errors,
    }
