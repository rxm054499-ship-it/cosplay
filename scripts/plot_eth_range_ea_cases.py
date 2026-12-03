"""用真实 ETH 5m K 线讲解震荡 EA 的四种场景。

数据：caches/backtest/okx_02/ETH-USDT-SWAP-1m.csv（1m，聚合为 5m）
指标：与 bot-rust/src/ema_amp.rs 的 U/L/M 口径一致（通过 plot_ema_amplitude_tracks 复用）。
交易：按 docs/strategy/range_ea_mvp.md 的规则做 Python 近似回放，仅用于讲解，不是正式回测。

输出：
- docs/strategy/eth_case_chop.png / .svg
- docs/strategy/eth_case_up.png / .svg
- docs/strategy/eth_case_down.png / .svg
- docs/strategy/eth_case_event.png / .svg
"""

from __future__ import annotations

import sys
from dataclasses import dataclass, field
from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.dates as mdates
import matplotlib.pyplot as plt
import numpy as np
import pandas as pd
from matplotlib.patches import Rectangle

sys.path.insert(0, str(Path(__file__).resolve().parent))

from plot_ema_amplitude_tracks import (  # noqa: E402
    BAND_SMOOTH,
    N,
    PAUSE_BARS,
    detect_events,
    segment_indicators,
)

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]
DATA = ROOT / "caches" / "backtest" / "okx_02" / "ETH-USDT-SWAP-1m.csv"
OUT_DIR = ROOT / "docs" / "strategy"

BAR_MINUTES = 5
ENTRY_FRAC = 0.10
TP_FRAC = 0.50
STOP_FRAC = 0.25
MIN_AMP_PCT = 0.4
MAX_AMP_PCT = 8.0
TREND_K = 12
TREND_DISP = 0.8
TREND_RATIO = 0.6
TREND_M = 0.5
MAX_ADDS = 1
ADD_STEP = 0.5
ADD_SIZE = 0.5
ORDER_TTL = 3

GREEN = "#16a34a"
RED = "#dc2626"
BLUE = "#2563eb"
AMBER = "#d97706"
SLATE = "#475569"


@dataclass
class Bars:
    dt: pd.DatetimeIndex
    open: np.ndarray
    high: np.ndarray
    low: np.ndarray
    close: np.ndarray
    upper: np.ndarray
    lower: np.ndarray
    mid: np.ndarray
    amp: np.ndarray
    amp_pct: np.ndarray
    up: np.ndarray
    down: np.ndarray
    paused: np.ndarray
    events: list[tuple[int, str]] = field(default_factory=list)


@dataclass
class Trade:
    side: str
    entry_i: int
    entry: float
    exit_i: int
    exit: float
    tp: float
    sl: float
    result: str
    layers: int = 0
    add_i: int | None = None
    add_price: float | None = None

    @property
    def pnl_pct(self) -> float:
        sign = 1.0 if self.side == "long" else -1.0
        return sign * (self.exit / self.entry - 1.0) * 100.0


def load_bars() -> Bars:
    df = pd.read_csv(DATA)
    df["bucket"] = df["ts_ms"] // (BAR_MINUTES * 60_000) * (BAR_MINUTES * 60_000)
    g = df.groupby("bucket").agg(
        open=("open", "first"),
        high=("high", "max"),
        low=("low", "min"),
        close=("close", "last"),
        volume=("volume", "sum"),
        n=("ts_ms", "count"),
    )
    g = g[g["n"] == BAR_MINUTES].reset_index()
    g["dt"] = pd.to_datetime(g["bucket"], unit="ms", utc=True).dt.tz_convert("Asia/Shanghai")

    raw = {k: g[k].to_numpy(float) for k in ("open", "high", "low", "close")}
    n = len(g)
    events = detect_events(raw)
    bounds = [0] + [i + 1 for i, _ in events] + [n]
    panels = {
        k: np.full(n, np.nan)
        for k in ("upper", "lower", "mid", "amp", "amp_pct", "anchor",
                  "up_leg", "down_leg", "raw_amp")
    }
    for a, b in zip(bounds[:-1], bounds[1:]):
        if b <= a:
            continue
        seg = segment_indicators(raw, a, b)
        for k, v in seg.items():
            panels[k][a:b] = v

    paused = np.zeros(n, dtype=bool)
    for idx, _ in events:
        paused[idx + 1: min(n, idx + 1 + PAUSE_BARS)] = True

    close = raw["close"]
    mid = panels["mid"]
    amp = panels["amp"]
    up = np.zeros(n, dtype=bool)
    down = np.zeros(n, dtype=bool)
    for i in range(TREND_K, n):
        if not (np.isfinite(mid[i]) and np.isfinite(amp[i]) and amp[i] > 0):
            continue
        net = close[i] - close[i - TREND_K]
        dif = np.diff(close[i - TREND_K:i + 1])
        same = (np.sign(dif) == np.sign(net)).sum() / TREND_K if net != 0 else 0.0
        m_shift = mid[i] - mid[i - TREND_K]
        up[i] = (net >= TREND_DISP * amp[i] and same >= TREND_RATIO) or (
            m_shift >= TREND_M * amp[i] and close[i] > mid[i]
        )
        down[i] = (net <= -TREND_DISP * amp[i] and same >= TREND_RATIO) or (
            m_shift <= -TREND_M * amp[i] and close[i] < mid[i]
        )

    return Bars(
        dt=pd.DatetimeIndex(g["dt"]),
        open=raw["open"], high=raw["high"], low=raw["low"], close=close,
        upper=panels["upper"], lower=panels["lower"], mid=mid,
        amp=amp, amp_pct=panels["amp_pct"], up=up, down=down,
        paused=paused, events=events,
    )


def simulate(bars: Bars, start: int, end: int) -> list[Trade]:
    """按文档规则做单窗口近似回放：非单边才开仓，单边顺势加仓、逆势止损。"""
    trades: list[Trade] = []
    pos: dict | None = None
    pending: dict | None = None

    for i in range(start, end):
        # 1) 处理上一根挂出的限价单
        if pending is not None:
            side, price, expire = pending["side"], pending["price"], pending["expire"]
            if side == "long" and bars.low[i] <= price:
                fill = min(price, bars.open[i])
                pos = {
                    "side": "long", "entry": fill, "qty": 1.0,
                    "tp": pending["tp"], "sl": pending["sl"],
                    "entry_i": i, "layers": 0, "add_i": None, "add_price": None,
                }
                pending = None
            elif side == "short" and bars.high[i] >= price:
                fill = max(price, bars.open[i])
                pos = {
                    "side": "short", "entry": fill, "qty": 1.0,
                    "tp": pending["tp"], "sl": pending["sl"],
                    "entry_i": i, "layers": 0, "add_i": None, "add_price": None,
                }
                pending = None
            elif i >= expire:
                pending = None

        # 进入单边趋势或事件暂停：撤销未成交开仓单
        if pending is not None and (bars.up[i] or bars.down[i] or bars.paused[i]):
            pending = None

        # 2) 持仓离场（止损优先，保守）
        if pos is not None:
            side = pos["side"]
            if side == "long":
                if bars.low[i] <= pos["sl"]:
                    trades.append(Trade(
                        "long", pos["entry_i"], pos["entry"], i, pos["sl"],
                        pos["tp"], pos["sl"], "止损", pos["layers"],
                        pos["add_i"], pos["add_price"],
                    ))
                    pos = None
                elif bars.high[i] >= pos["tp"]:
                    trades.append(Trade(
                        "long", pos["entry_i"], pos["entry"], i, pos["tp"],
                        pos["tp"], pos["sl"], "止盈", pos["layers"],
                        pos["add_i"], pos["add_price"],
                    ))
                    pos = None
            else:
                if bars.high[i] >= pos["sl"]:
                    trades.append(Trade(
                        "short", pos["entry_i"], pos["entry"], i, pos["sl"],
                        pos["tp"], pos["sl"], "止损", pos["layers"],
                        pos["add_i"], pos["add_price"],
                    ))
                    pos = None
                elif bars.low[i] <= pos["tp"]:
                    trades.append(Trade(
                        "short", pos["entry_i"], pos["entry"], i, pos["tp"],
                        pos["tp"], pos["sl"], "止盈", pos["layers"],
                        pos["add_i"], pos["add_price"],
                    ))
                    pos = None

        # 3) 顺势加仓（只加一次）
        if pos is not None and pos["layers"] < MAX_ADDS:
            amp = bars.amp[i]
            if np.isfinite(amp):
                if pos["side"] == "long" and bars.up[i] and bars.close[i] - pos["entry"] >= ADD_STEP * amp:
                    pos["qty"] += ADD_SIZE
                    pos["entry"] = (pos["entry"] + ADD_SIZE * bars.close[i]) / pos["qty"]
                    pos["layers"] += 1
                    pos["add_i"], pos["add_price"] = i, bars.close[i]
                elif pos["side"] == "short" and bars.down[i] and pos["entry"] - bars.close[i] >= ADD_STEP * amp:
                    pos["qty"] += ADD_SIZE
                    pos["entry"] = (pos["entry"] + ADD_SIZE * bars.close[i]) / pos["qty"]
                    pos["layers"] += 1
                    pos["add_i"], pos["add_price"] = i, bars.close[i]

        # 4) 新开仓
        if pos is None and pending is None:
            if bars.paused[i] or bars.up[i] or bars.down[i]:
                continue
            amp = bars.amp[i]
            if not (np.isfinite(amp) and amp > 0 and np.isfinite(bars.amp_pct[i])):
                continue
            if not (MIN_AMP_PCT <= bars.amp_pct[i] <= MAX_AMP_PCT):
                continue
            entry_long = bars.lower[i] + ENTRY_FRAC * amp
            entry_short = bars.upper[i] - ENTRY_FRAC * amp
            d_long = bars.close[i] - entry_long
            d_short = entry_short - bars.close[i]
            if d_long <= 0 and d_short <= 0:
                continue
            side = "long" if (d_long > 0 and (d_short <= 0 or d_long <= d_short)) else "short"
            if side == "long":
                pending = {
                    "side": "long", "price": entry_long, "expire": i + ORDER_TTL,
                    "tp": bars.lower[i] + TP_FRAC * amp,
                    "sl": bars.lower[i] - STOP_FRAC * amp,
                }
            else:
                pending = {
                    "side": "short", "price": entry_short, "expire": i + ORDER_TTL,
                    "tp": bars.upper[i] - TP_FRAC * amp,
                    "sl": bars.upper[i] + STOP_FRAC * amp,
                }

    if pos is not None:
        i = end - 1
        trades.append(Trade(
            pos["side"], pos["entry_i"], pos["entry"], i, bars.close[i],
            pos["tp"], pos["sl"], "窗口结束", pos["layers"],
            pos["add_i"], pos["add_price"],
        ))
    return trades


def infer_index(bars: Bars, text: str) -> int:
    ts = pd.Timestamp(text, tz="Asia/Shanghai")
    return int(bars.dt.searchsorted(ts))


def draw_candles(ax, bars: Bars, start: int, end: int) -> None:
    x = np.arange(start, end)
    o, h, l, c = (bars.open[start:end], bars.high[start:end],
                  bars.low[start:end], bars.close[start:end])
    up = c >= o
    colors = np.where(up, GREEN, RED)
    ax.vlines(x, l, h, color=colors, linewidth=0.45, alpha=0.85)
    body_low = np.minimum(o, c)
    body_h = np.maximum(np.abs(c - o), (h - l) * 0.02 + 1e-9)
    for xi, y, hh, col in zip(x, body_low, body_h, colors):
        ax.add_patch(Rectangle((xi - 0.32, y), 0.64, hh, facecolor=col,
                               edgecolor=col, linewidth=0.2, alpha=0.9))


def style_axis(ax, bars: Bars, start: int, end: int) -> None:
    ticks = [
        i for i in range(start, end)
        if bars.dt[i].minute == 0 and bars.dt[i].hour % 6 == 0
    ]
    ax.set_xticks(ticks)
    ax.set_xticklabels([bars.dt[i].strftime("%m-%d %H:%M") for i in ticks],
                       rotation=0, fontsize=7.5)
    ax.grid(alpha=0.15)
    ax.tick_params(labelsize=7.5, length=2)


def shade_trends(ax, bars: Bars, start: int, end: int) -> None:
    """给单边趋势区间加淡色底，说明这些时段禁止新开仓。"""
    first = {"up": True, "down": True}
    for arr, color, key, label in (
        (bars.up, RED, "up", "单边上涨（禁止新开仓）"),
        (bars.down, BLUE, "down", "单边下跌（禁止新开仓）"),
    ):
        i = start
        while i < end:
            if not arr[i]:
                i += 1
                continue
            j = i
            while j < end and arr[j]:
                j += 1
            if j - i >= 4:
                ax.axvspan(i, j, color=color, alpha=0.055, linewidth=0,
                           label=label if first[key] else None)
                first[key] = False
            i = j


def pick_marks(trades: list[Trade], start: int, end: int, max_marks: int) -> list[Trade]:
    """在窗口内均匀挑选代表性交易，避免标注堆在一起。"""
    pool = [t for t in trades if start <= t.entry_i < end]
    if len(pool) <= max_marks:
        return pool
    idx = np.linspace(0, len(pool) - 1, max_marks).round().astype(int)
    return [pool[i] for i in idx]


def plot_case(
    bars: Bars,
    start: int,
    end: int,
    trades: list[Trade],
    *,
    title: str,
    note: str,
    out_name: str,
    max_marks: int = 5,
    zoom_event: int | None = None,
    show_trend: bool = True,
) -> None:
    fig, ax = plt.subplots(figsize=(16.5, 7.2))
    x = np.arange(start, end)

    if show_trend:
        shade_trends(ax, bars, start, end)
    valid = np.isfinite(bars.upper[start:end]) & np.isfinite(bars.lower[start:end])
    ax.fill_between(x, bars.lower[start:end], bars.upper[start:end],
                    where=valid, color="#dbeafe", alpha=0.35, linewidth=0, label="振幅带 U−L")
    draw_candles(ax, bars, start, end)
    ax.plot(x, bars.upper[start:end], color=RED, lw=1.25, ls="--", label="U 极大值轨")
    ax.plot(x, bars.lower[start:end], color=GREEN, lw=1.25, ls="--", label="L 极小值轨")
    ax.plot(x, bars.mid[start:end], color=SLATE, lw=1.0, label="M 中轨")

    # 事件暂停区
    pause_idx = [i for i in range(start, end) if bars.paused[i]]
    if pause_idx:
        ax.axvspan(pause_idx[0], pause_idx[-1] + 1, color=AMBER, alpha=0.12)
        ax.text(pause_idx[0] + 1, ax.get_ylim()[1], "事件暂停", color=AMBER,
                fontsize=8, va="top")
    if zoom_event is not None:
        ax.axvline(zoom_event, color=AMBER, lw=1.4)
        ax.annotate("太阳/太阴事件", (zoom_event, bars.high[zoom_event]),
                    xytext=(6, 10), textcoords="offset points",
                    fontsize=8, color=AMBER,
                    arrowprops=dict(arrowstyle="->", color=AMBER, lw=0.8))

    # 标注代表性交易
    marks = pick_marks(trades, start, end, max_marks)
    for no, t in enumerate(marks, 1):
        color = GREEN if t.side == "long" else RED
        marker = "^" if t.side == "long" else "v"
        ax.scatter([t.entry_i], [t.entry], marker=marker, s=70, color=color,
                   edgecolors="white", linewidths=0.8, zorder=6)
        side_cn = "买" if t.side == "long" else "卖"
        dy = 10 if no % 2 else -17
        ax.annotate(f"{no}{side_cn}", (t.entry_i, t.entry), xytext=(4, dy),
                    textcoords="offset points", fontsize=8, color=color)
        ax.plot([t.entry_i, t.exit_i], [t.tp, t.tp], color=color, lw=0.9, ls=":")
        ax.plot([t.entry_i, t.exit_i], [t.sl, t.sl], color=RED, lw=0.9, ls=":")
        ax.scatter([t.exit_i], [t.exit], marker="x", s=55, color=color,
                   linewidths=1.2, zorder=6)
        pnl = t.pnl_pct
        ax.annotate(f"{t.result} {pnl:+.2f}%", (t.exit_i, t.exit), xytext=(4, dy),
                    textcoords="offset points", fontsize=7.5, color=color)
        if t.add_i is not None:
            ax.scatter([t.add_i], [t.add_price], marker="+", s=80, color=AMBER, zorder=6)
            ax.annotate("加仓", (t.add_i, t.add_price), xytext=(4, 6),
                        textcoords="offset points", fontsize=7.5, color=AMBER)

    style_axis(ax, bars, start, end)
    ax.margins(y=0.12)
    ax.set_title(title, fontsize=12)
    ax.legend(loc="upper left", fontsize=7.2, ncol=5, framealpha=0.85)
    ax.text(0.01, 0.02, note, transform=ax.transAxes, fontsize=8,
            color="#334155", va="bottom",
            bbox=dict(boxstyle="round,pad=0.35", fc="white", ec="#e2e8f0", alpha=0.92))
    fig.autofmt_xdate(rotation=0)
    fig.tight_layout()
    fig.savefig(OUT_DIR / f"{out_name}.png", dpi=150)
    fig.savefig(OUT_DIR / f"{out_name}.svg")
    plt.close(fig)


def summarize(name: str, trades: list[Trade]) -> None:
    if not trades:
        print(f"{name}: no trades")
        return
    wins = sum(1 for t in trades if t.pnl_pct > 0)
    total = sum(t.pnl_pct for t in trades)
    print(f"{name}: trades={len(trades)} win={wins}/{len(trades)} "
          f"gross_sum={total:+.2f}% avg={total/len(trades):+.2f}%")
    for t in trades[:8]:
        print(f"  {t.side} entry_i={t.entry_i} {t.entry:.2f} -> {t.exit:.2f} "
              f"{t.result} {t.pnl_pct:+.2f}% layers={t.layers}")


def main() -> None:
    bars = load_bars()

    cases = {
        "chop": ("2026-08-31 00:00", "2026-09-01 00:00"),
        "up": ("2026-09-18 05:20", "2026-09-19 05:20"),
        "down": ("2026-10-22 02:30", "2026-10-23 02:30"),
    }

    for name, (a, b) in cases.items():
        start, end = infer_index(bars, a), infer_index(bars, b)
        trades = simulate(bars, start, end)
        summarize(name, trades)
        if name == "chop":
            plot_case(
                bars, start, end, trades,
                title="ETH 非单边行情：低买高卖（2026-08-31 00:00 → 09-01 00:00，北京时间）",
                note="非单边时只在靠近 L/U 的一侧挂限价；成交后 TP 取 L+0.5A / U−0.5A，"
                     "SL 取轨外 0.25A。图中三角为入场、× 为止盈/止损；不含手续费。",
                out_name="eth_case_chop",
                max_marks=4,
                show_trend=False,
            )
        elif name == "up":
            plot_case(
                bars, start, end, trades,
                title="ETH 单边上涨：逆势空止损，顺势多持有/加仓（2026-09-18 05:20 → 09-19 05:20）",
                note="单边上涨被识别时不再新开仓：已有空单到止损离场，已有顺势多单可加仓；"
                     "未被识别为单边的回撤段仍可能触发逆势空，这是当前阈值下的真实风险。",
                out_name="eth_case_up",
                max_marks=4,
            )
        else:
            plot_case(
                bars, start, end, trades,
                title="ETH 单边下跌：逆势多止损，顺势空持有/加仓（2026-10-22 02:30 → 10-23 02:30）",
                note="单边下跌的镜像：逆势多单到止损离场，顺势空单可加仓；"
                     "空仓不追空，等待非单边恢复后再挂低买/高卖。",
                out_name="eth_case_down",
                max_marks=4,
            )

    # 事件放大图
    ev_start = infer_index(bars, "2026-09-04 18:00")
    ev_end = infer_index(bars, "2026-09-05 04:00")
    ev_idx = [i for i, _ in bars.events if ev_start <= i < ev_end]
    plot_case(
        bars, ev_start, ev_end, simulate(bars, ev_start, ev_end),
        title="ETH 事件暂停：大 K 线后 1.5 小时不新开仓（2026-09-04 20:30 太阴事件）",
        note="事件后指标从下一根重新统计，暂停 N+s=18 根 5m；暂停区内只处理已有仓位，"
             "不挂新单。暂停结束后若仍为非单边，才恢复低买高卖。",
        out_name="eth_case_event",
        max_marks=4,
        zoom_event=ev_idx[0] if ev_idx else None,
        show_trend=False,
    )


if __name__ == "__main__":
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    main()
