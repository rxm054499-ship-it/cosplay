"""试行：极值上下沿入场 + 5 分钟内保证金收益 5% 全平 + 复利再开。

规则（按 2026-11-17 讨论确认）：
- 入场：1m 价格触及最近已完成 5m 箱体的 L（做多）或 U（做空），限价成交；
- 首次止盈：开仓后 5 分钟内，保证金收益率 >= 5% 即全平；
- 未在 5 分钟内达到 5%：持有到对侧轨（多→U，空→L）或轨外 0.25A 止损；
- 平仓后等价格再次回到极值上下沿，再开；首仓 + 再开最多 3 次（共 4 次入场/平仓）；
- 第 4 次平仓后只观察，不再下单；
- 每次保证金 = 当前权益 × margin_frac，盈利滚入下一次（复利）。

这是 Python 近似试行，不是正式 Rust 回测；未加 1h 否决、事件暂停、最小振幅过滤。
"""

from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import Path

import numpy as np
import pandas as pd

sys.path.insert(0, str(Path(__file__).resolve().parent))

import plot_eth_range_ea_cases as base  # noqa: E402

DATA = Path(__file__).resolve().parents[1] / "caches" / "backtest" / "okx_02" / "ETH-USDT-SWAP-1m.csv"

LEVERAGE = 30
START_EQUITY = 100.0
MARGIN_FRAC = 0.20
QUICK_MINUTES = 5
QUICK_ROI = 0.05
STOP_FRAC = 0.25
MAX_ENTRIES = 4
MAKER_FEE = 0.0002
TAKER_FEE = 0.0005
SLIP = 0.0002


@dataclass
class Trade:
    cycle: int
    side: str
    entry_ts: pd.Timestamp
    entry: float
    exit_ts: pd.Timestamp
    exit: float
    reason: str
    price_ret: float
    net_roi: float
    pnl: float
    equity: float


def load_1m() -> pd.DataFrame:
    df = pd.read_csv(DATA)
    df["dt"] = pd.to_datetime(df["ts_ms"], unit="ms", utc=True).dt.tz_convert("Asia/Shanghai")
    return df


def run_window(df: pd.DataFrame, bars: base.Bars, start: str, end: str) -> list[Trade]:
    t0 = pd.Timestamp(start, tz="Asia/Shanghai")
    t1 = pd.Timestamp(end, tz="Asia/Shanghai")
    sub = df[(df.dt >= t0) & (df.dt < t1)].reset_index(drop=True)
    if sub.empty:
        return []

    b5 = {dt: i for i, dt in enumerate(bars.dt)}
    equity = START_EQUITY
    trades: list[Trade] = []
    pos: dict | None = None
    entries = 0
    observing = False
    observe_touches = 0
    in_touch = False
    cooldown_until = -1
    need_leave = False
    last_side: str | None = None

    for i, row in sub.iterrows():
        ts = row["dt"]
        bucket = ts.floor("5min") - pd.Timedelta(minutes=5)
        bi = b5.get(bucket)
        if bi is None:
            continue
        upper = bars.upper[bi]
        lower = bars.lower[bi]
        amp = bars.amp[bi]
        if not (np.isfinite(upper) and np.isfinite(lower) and np.isfinite(amp) and amp > 0):
            continue

        # 平仓后要求价格先离开原极值区，避免同一分钟反复贴边开仓
        if need_leave and last_side is not None:
            if last_side == "long" and row["low"] > lower + 0.10 * amp:
                need_leave = False
            elif last_side == "short" and row["high"] < upper - 0.10 * amp:
                need_leave = False

        # 观察模式：只记录触边（按触边段计数），不下单
        if observing:
            touching = row["low"] <= lower or row["high"] >= upper
            if touching and not in_touch:
                observe_touches += 1
            in_touch = touching
            if pos is None:
                continue

        # 管理持仓
        if pos is not None:
            side = pos["side"]
            exit_price = None
            reason = ""
            fee_price = 0.0

            if side == "long":
                if row["low"] <= pos["stop"]:
                    exit_price, reason, fee_price = pos["stop"], "止损", MAKER_FEE + TAKER_FEE + 2 * SLIP
                elif i <= pos["deadline"] and row["high"] >= pos["target5"]:
                    exit_price, reason, fee_price = pos["target5"], "5分钟5%", MAKER_FEE + MAKER_FEE + 2 * SLIP
                elif row["high"] >= pos["opposite"]:
                    exit_price, reason, fee_price = pos["opposite"], "对侧轨", MAKER_FEE + MAKER_FEE + 2 * SLIP
            else:
                if row["high"] >= pos["stop"]:
                    exit_price, reason, fee_price = pos["stop"], "止损", MAKER_FEE + TAKER_FEE + 2 * SLIP
                elif i <= pos["deadline"] and row["low"] <= pos["target5"]:
                    exit_price, reason, fee_price = pos["target5"], "5分钟5%", MAKER_FEE + MAKER_FEE + 2 * SLIP
                elif row["low"] <= pos["opposite"]:
                    exit_price, reason, fee_price = pos["opposite"], "对侧轨", MAKER_FEE + MAKER_FEE + 2 * SLIP

            if exit_price is not None:
                sign = 1.0 if side == "long" else -1.0
                price_ret = sign * (exit_price / pos["entry"] - 1.0)
                fee_roi = fee_price * LEVERAGE
                net_roi = price_ret * LEVERAGE - fee_roi
                pnl = pos["margin"] * net_roi
                equity += pnl
                entries += 1
                trades.append(Trade(
                    entries, side, pos["entry_ts"], pos["entry"], ts, exit_price,
                    reason, price_ret, net_roi, pnl, equity,
                ))
                pos = None
                cooldown_until = i + 1
                need_leave = True
                last_side = side
                if entries >= MAX_ENTRIES:
                    observing = True
                continue

        if pos is not None or observing or entries >= MAX_ENTRIES or i < cooldown_until or need_leave:
            continue

        # 新开仓：价格触及 L 做多，触及 U 做空
        touch_long = row["low"] <= lower
        touch_short = row["high"] >= upper
        side = None
        if touch_long and touch_short:
            side = "long" if abs(row["open"] - lower) <= abs(upper - row["open"]) else "short"
        elif touch_long:
            side = "long"
        elif touch_short:
            side = "short"
        if side is None:
            continue

        if side == "long":
            entry = min(lower, row["open"])
            target5 = entry * (1.0 + QUICK_ROI / LEVERAGE)
            opposite = upper
            stop = entry - STOP_FRAC * amp
            if entry >= opposite:
                continue
        else:
            entry = max(upper, row["open"])
            target5 = entry * (1.0 - QUICK_ROI / LEVERAGE)
            opposite = lower
            stop = entry + STOP_FRAC * amp
            if entry <= opposite:
                continue

        margin = equity * MARGIN_FRAC
        pos = {
            "side": side, "entry": entry, "entry_ts": ts, "margin": margin,
            "target5": target5, "opposite": opposite, "stop": stop,
            "deadline": i + QUICK_MINUTES,
        }

    # 窗口结束，按最后收盘价平掉
    if pos is not None:
        last = sub.iloc[-1]
        sign = 1.0 if pos["side"] == "long" else -1.0
        price_ret = sign * (last["close"] / pos["entry"] - 1.0)
        fee_roi = (MAKER_FEE + TAKER_FEE + 2 * SLIP) * LEVERAGE
        net_roi = price_ret * LEVERAGE - fee_roi
        pnl = pos["margin"] * net_roi
        equity += pnl
        entries += 1
        trades.append(Trade(
            entries, pos["side"], pos["entry_ts"], pos["entry"], last["dt"], last["close"],
            "窗口结束", price_ret, net_roi, pnl, equity,
        ))

    print(f"观察触边次数（第4次平仓后）：{observe_touches}")
    return trades


def summarize(name: str, trades: list[Trade]) -> None:
    if not trades:
        print(f"\n{name}: 无成交")
        return
    end_equity = trades[-1].equity
    print(f"\n{name}: {len(trades)} 笔，结束权益 {end_equity:.2f} "
          f"({(end_equity / START_EQUITY - 1) * 100:+.2f}%)")
    for t in trades:
        print(f"  #{t.cycle} {t.side:5s} {t.entry_ts.strftime('%m-%d %H:%M')} "
              f"{t.entry:.2f} -> {t.exit:.2f} {t.reason:8s} "
              f"净ROI {t.net_roi * 100:+.2f}% PnL {t.pnl:+.2f} 权益 {t.equity:.2f}")


def main() -> None:
    df = load_1m()
    bars = base.load_bars()
    windows = [
        ("非单边 08-31", "2026-08-31 00:00", "2026-09-01 00:00"),
        ("单边上涨 09-18", "2026-09-18 05:20", "2026-09-19 05:20"),
        ("单边下跌 10-22", "2026-10-22 02:30", "2026-10-23 02:30"),
        ("事件日 09-04", "2026-09-04 00:00", "2026-09-05 00:00"),
    ]
    for name, a, b in windows:
        trades = run_window(df, bars, a, b)
        summarize(name, trades)


if __name__ == "__main__":
    main()
