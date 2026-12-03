"""ETH 真实行情：5m 入场与 1h 趋势对照图。

上图：1h K 线 + EMA20/60 + 24h 高低点 + 1h 趋势底色。
下图：5m K 线 + U/L/M 振幅带 + 规则近似回放的入场/止盈止损。
两图共用时间轴，竖线把 5m 入场对应到 1h 结构。

输出：
- docs/strategy/eth_mtf_up.png / .svg
- docs/strategy/eth_mtf_down.png / .svg
- docs/strategy/eth_mtf_chop.png / .svg
"""

from __future__ import annotations

import sys
from dataclasses import dataclass
from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.pyplot as plt
import numpy as np
import pandas as pd
from matplotlib.patches import Rectangle

sys.path.insert(0, str(Path(__file__).resolve().parent))

import plot_eth_range_ea_cases as base  # noqa: E402
from plot_ema_amplitude_tracks import ema  # noqa: E402

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]
DATA = ROOT / "caches" / "backtest" / "okx_02" / "ETH-USDT-SWAP-1m.csv"
OUT_DIR = ROOT / "docs" / "strategy"

GREEN = "#16a34a"
RED = "#dc2626"
BLUE = "#2563eb"
AMBER = "#d97706"
SLATE = "#475569"


@dataclass
class HourBars:
    dt: pd.DatetimeIndex
    open: np.ndarray
    high: np.ndarray
    low: np.ndarray
    close: np.ndarray
    ema20: np.ndarray
    ema60: np.ndarray
    hh: np.ndarray
    ll: np.ndarray
    state: np.ndarray  # 1=up, -1=down, 0=neutral


def load_1h() -> HourBars:
    df = pd.read_csv(DATA)
    step = 3_600_000
    df["bucket"] = df["ts_ms"] // step * step
    g = df.groupby("bucket").agg(
        open=("open", "first"),
        high=("high", "max"),
        low=("low", "min"),
        close=("close", "last"),
        n=("ts_ms", "count"),
    )
    g = g[g["n"] == 60].reset_index()
    g["dt"] = pd.to_datetime(g["bucket"], unit="ms", utc=True).dt.tz_convert("Asia/Shanghai")

    close = g["close"].to_numpy(float)
    e20 = ema(close, 20)
    e60 = ema(close, 60)
    high = g["high"].to_numpy(float)
    low = g["low"].to_numpy(float)
    hh = pd.Series(high).rolling(24, min_periods=24).max().to_numpy()
    ll = pd.Series(low).rolling(24, min_periods=24).min().to_numpy()

    state = np.zeros(len(g), dtype=int)
    for i in range(3, len(g)):
        if not (np.isfinite(e20[i]) and np.isfinite(e60[i])):
            continue
        slope = e20[i] - e20[i - 3]
        eps = 0.001 * close[i]
        if e20[i] > e60[i] and slope > eps:
            state[i] = 1
        elif e20[i] < e60[i] and slope < -eps:
            state[i] = -1

    return HourBars(
        dt=pd.DatetimeIndex(g["dt"]),
        open=g["open"].to_numpy(float), high=high, low=low, close=close,
        ema20=e20, ema60=e60, hh=hh, ll=ll, state=state,
    )


def candles(ax, x, o, h, l, c, width: float) -> None:
    up = c >= o
    colors = np.where(up, GREEN, RED)
    ax.vlines(x, l, h, color=colors, linewidth=0.6, alpha=0.85)
    low_body = np.minimum(o, c)
    height = np.maximum(np.abs(c - o), (h - l) * 0.02 + 1e-9)
    for xi, y, hh, col in zip(x, low_body, height, colors):
        ax.add_patch(Rectangle((xi - width / 2, y), width, hh,
                               facecolor=col, edgecolor=col, linewidth=0.2, alpha=0.9))


def state_at(htf: HourBars, ts: pd.Timestamp) -> int:
    i = int(htf.dt.searchsorted(ts, side="right")) - 1
    if i < 0 or i >= len(htf.state):
        return 0
    return int(htf.state[i])


def shade_state(ax, x, state: np.ndarray) -> None:
    i = 0
    first = {1: True, -1: True}
    while i < len(state):
        s = state[i]
        if s == 0:
            i += 1
            continue
        j = i
        while j < len(state) and state[j] == s:
            j += 1
        color = RED if s == 1 else BLUE
        label = ("1h 多头结构" if s == 1 else "1h 空头结构") if first[s] else None
        first[s] = False
        ax.axvspan(x[i] - 0.5, x[j - 1] + 0.5, color=color, alpha=0.06,
                   linewidth=0, label=label)
        i = j


def plot_case(
    bars: base.Bars,
    htf: HourBars,
    start: int,
    end: int,
    *,
    title: str,
    note: str,
    out_name: str,
    max_marks: int = 4,
) -> None:
    trades = base.simulate(bars, start, end)
    wins = sum(1 for t in trades if t.pnl_pct > 0)
    gross = sum(t.pnl_pct for t in trades)
    marks = base.pick_marks(trades, start, end, max_marks)

    t0 = bars.dt[start]
    hours = (bars.dt[end - 1] - t0).total_seconds() / 3600.0 + 5 / 60
    x5 = (bars.dt[start:end] - t0).total_seconds().to_numpy() / 3600.0

    mask = (htf.dt >= t0 - pd.Timedelta(hours=1)) & (htf.dt <= t0 + pd.Timedelta(hours=hours + 1))
    hdt = htf.dt[mask]
    xh = (hdt - t0).total_seconds().to_numpy() / 3600.0 + 0.5

    fig, (ax1, ax2) = plt.subplots(
        2, 1, figsize=(16.5, 10.6), sharex=True,
        gridspec_kw={"height_ratios": [1.0, 1.7]},
    )

    # ---- 1h 结构 ----
    shade_state(ax1, xh, htf.state[mask])
    candles(ax1, xh, htf.open[mask], htf.high[mask], htf.low[mask], htf.close[mask], 0.58)
    ax1.plot(xh, htf.ema20[mask], color=BLUE, lw=1.2, label="1h EMA20")
    ax1.plot(xh, htf.ema60[mask], color=AMBER, lw=1.2, label="1h EMA60")
    ax1.step(xh, htf.hh[mask], where="mid", color=SLATE, lw=0.8, ls=":",
             label="24h 最高/最低")
    ax1.step(xh, htf.ll[mask], where="mid", color=SLATE, lw=0.8, ls=":")
    ax1.set_ylabel("1h", fontsize=9)
    ax1.grid(alpha=0.15)
    ax1.legend(loc="upper left", fontsize=7.2, ncol=5, framealpha=0.85)
    ax1.set_title(title, fontsize=12, pad=8)

    # ---- 5m 入场 ----
    mask5 = slice(start, end)
    valid = np.isfinite(bars.upper[mask5]) & np.isfinite(bars.lower[mask5])
    ax2.fill_between(x5, bars.lower[mask5], bars.upper[mask5], where=valid,
                     color="#dbeafe", alpha=0.32, linewidth=0, label="5m 振幅带 U−L")
    candles(ax2, x5, bars.open[mask5], bars.high[mask5], bars.low[mask5],
            bars.close[mask5], 0.055)
    ax2.plot(x5, bars.upper[mask5], color=RED, lw=1.0, ls="--", label="5m U")
    ax2.plot(x5, bars.lower[mask5], color=GREEN, lw=1.0, ls="--", label="5m L")
    ax2.plot(x5, bars.mid[mask5], color=SLATE, lw=0.9, label="5m M")
    ax2.set_ylabel("5m", fontsize=9)
    ax2.grid(alpha=0.15)
    ax2.legend(loc="upper left", fontsize=7.2, ncol=5, framealpha=0.85)

    for no, t in enumerate(marks, 1):
        color = GREEN if t.side == "long" else RED
        marker = "^" if t.side == "long" else "v"
        x_entry = (bars.dt[t.entry_i] - t0).total_seconds() / 3600.0
        x_exit = (bars.dt[t.exit_i] - t0).total_seconds() / 3600.0
        st = state_at(htf, bars.dt[t.entry_i])
        st_cn = {1: "1h↑", -1: "1h↓", 0: "1h→"}[st]

        ax1.axvline(x_entry, color=color, lw=0.7, alpha=0.35)
        ax2.axvline(x_entry, color=color, lw=0.7, alpha=0.25)
        ax2.scatter([x_entry], [t.entry], marker=marker, s=70, color=color,
                    edgecolors="white", linewidths=0.8, zorder=6)
        side_cn = "买" if t.side == "long" else "卖"
        ax2.annotate(f"{no}{side_cn} {st_cn}", (x_entry, t.entry),
                     xytext=(4, 10 if no % 2 else -16), textcoords="offset points",
                     fontsize=8, color=color)
        ax2.plot([x_entry, x_exit], [t.tp, t.tp], color=color, lw=0.8, ls=":")
        ax2.plot([x_entry, x_exit], [t.sl, t.sl], color=RED, lw=0.8, ls=":")
        ax2.scatter([x_exit], [t.exit], marker="x", s=55, color=color, linewidths=1.2)
        ax2.annotate(f"{t.result} {t.pnl_pct:+.2f}%", (x_exit, t.exit),
                     xytext=(4, 10 if no % 2 else -16), textcoords="offset points",
                     fontsize=7.4, color=color)

    ticks = np.arange(0, hours + 0.1, 4.0)
    ax2.set_xticks(ticks)
    ax2.set_xticklabels(
        [(t0 + pd.Timedelta(hours=float(h))).strftime("%m-%d %H:%M") for h in ticks],
        fontsize=7.5,
    )
    ax2.set_xlim(-0.6, hours + 0.6)
    ax1.margins(y=0.10)
    ax2.margins(y=0.12)
    fig.align_ylabels([ax1, ax2])
    fig.subplots_adjust(left=0.055, right=0.99, top=0.93, bottom=0.14, hspace=0.08)
    fig.text(
        0.055, 0.018,
        f"{note}\n近似回放：{len(trades)} 笔，{wins} 胜，毛利 {gross:+.2f}%（未扣手续费）。",
        fontsize=8, color="#334155", va="bottom",
    )
    fig.savefig(OUT_DIR / f"{out_name}.png", dpi=150)
    fig.savefig(OUT_DIR / f"{out_name}.svg")
    plt.close(fig)


def main() -> None:
    bars = base.load_bars()
    htf = load_1h()

    cases = [
        (
            "2026-09-18 05:20", "2026-09-19 05:20",
            "ETH 单边上涨：5m 的 U 极值只是 1h 上涨中的停顿",
            "1h EMA20 在 EMA60 上方且价格沿上轨运行；5m 每次摸 U 做空，都是在 1h 多头结构里逆势。",
            "eth_mtf_up",
        ),
        (
            "2026-10-22 02:30", "2026-10-23 02:30",
            "ETH 单边下跌：5m 的 L 极值只是 1h 下跌中的反抽",
            "1h EMA20 在 EMA60 下方且价格沿下轨运行；5m 每次摸 L 做多，都是在 1h 空头结构里逆势。",
            "eth_mtf_down",
        ),
        (
            "2026-08-31 00:00", "2026-09-01 00:00",
            "ETH 非单边：1h 结构走平，5m 极值入场更可信",
            "1h EMA20/60 缠绕、斜率接近 0，价格在 24h 高低点内往复；此时 5m 的 L/U 才是可交易的箱体边沿。",
            "eth_mtf_chop",
        ),
    ]

    for a, b, title, note, out in cases:
        start, end = base.infer_index(bars, a), base.infer_index(bars, b)
        plot_case(bars, htf, start, end, title=title, note=note, out_name=out)


if __name__ == "__main__":
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    main()
