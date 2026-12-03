"""ETH 真实行情：1h 宏观结构 + 15m 微观 K 线 + 5% 复利试行交易标注。

上图：1h K 线、EMA20/60、24h 高低点、1h 结构底色。
下图：15m K 线、5m 箱体投影、试行交易的入场/离场。
"""

from __future__ import annotations

import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.pyplot as plt
import numpy as np
import pandas as pd
from matplotlib.patches import Rectangle

sys.path.insert(0, str(Path(__file__).resolve().parent))

import plot_eth_mtf_cases as mtf  # noqa: E402
import plot_eth_range_ea_cases as base  # noqa: E402
import trial_extreme_compounding as trial  # noqa: E402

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


def load_15m(df: pd.DataFrame) -> pd.DataFrame:
    step = 900_000
    df = df.copy()
    df["bucket"] = df["ts_ms"] // step * step
    g = df.groupby("bucket").agg(
        open=("open", "first"), high=("high", "max"), low=("low", "min"),
        close=("close", "last"), n=("ts_ms", "count"),
    )
    g = g[g["n"] == 15].reset_index()
    g["dt"] = pd.to_datetime(g["bucket"], unit="ms", utc=True).dt.tz_convert("Asia/Shanghai")
    return g


def candles(ax, x, o, h, l, c, width: float) -> None:
    up = c >= o
    colors = np.where(up, GREEN, RED)
    ax.vlines(x, l, h, color=colors, linewidth=0.55, alpha=0.85)
    low_body = np.minimum(o, c)
    height = np.maximum(np.abs(c - o), (h - l) * 0.02 + 1e-9)
    for xi, y, hh, col in zip(x, low_body, height, colors):
        ax.add_patch(Rectangle((xi - width / 2, y), width, hh,
                               facecolor=col, edgecolor=col, linewidth=0.2, alpha=0.9))


def plot_case(bars, htf, df15, trades, start, end, title, note, out_name) -> None:
    t0 = bars.dt[start]
    hours = (bars.dt[end - 1] - t0).total_seconds() / 3600.0 + 5 / 60

    fig, (ax1, ax2) = plt.subplots(
        2, 1, figsize=(16.5, 11.0), sharex=True,
        gridspec_kw={"height_ratios": [1.0, 1.55]},
    )

    # 1h
    mask = (htf.dt >= t0 - pd.Timedelta(hours=1)) & (htf.dt <= t0 + pd.Timedelta(hours=hours + 1))
    hdt = htf.dt[mask]
    xh = (hdt - t0).total_seconds().to_numpy() / 3600.0 + 0.5
    mtf.shade_state(ax1, xh, htf.state[mask])
    candles(ax1, xh, htf.open[mask], htf.high[mask], htf.low[mask], htf.close[mask], 0.58)
    ax1.plot(xh, htf.ema20[mask], color=BLUE, lw=1.2, label="1h EMA20")
    ax1.plot(xh, htf.ema60[mask], color=AMBER, lw=1.2, label="1h EMA60")
    ax1.step(xh, htf.hh[mask], where="mid", color=SLATE, lw=0.8, ls=":", label="24h 高/低")
    ax1.step(xh, htf.ll[mask], where="mid", color=SLATE, lw=0.8, ls=":")
    ax1.set_ylabel("1h", fontsize=9)
    ax1.grid(alpha=0.15)
    ax1.legend(loc="upper left", fontsize=7.2, ncol=5, framealpha=0.85)
    ax1.set_title(title, fontsize=12, pad=8)

    # 15m
    m15 = (df15.dt >= t0) & (df15.dt < t0 + pd.Timedelta(hours=hours))
    d15 = df15[m15]
    x15 = (d15["dt"] - t0).dt.total_seconds().to_numpy() / 3600.0 + 0.125
    candles(ax2, x15, d15.open.to_numpy(), d15.high.to_numpy(),
            d15.low.to_numpy(), d15.close.to_numpy(), 0.18)

    # 5m 箱体投影到 15m（每个 15m 端点取最后一个已完成 5m）
    b5dt = pd.Series(bars.upper, index=bars.dt).resample("15min").last()
    b5lo = pd.Series(bars.lower, index=bars.dt).resample("15min").last()
    b5mid = pd.Series(bars.mid, index=bars.dt).resample("15min").last()
    sel = (b5dt.index >= t0) & (b5dt.index < t0 + pd.Timedelta(hours=hours))
    xb = (b5dt.index[sel] - t0).total_seconds().to_numpy() / 3600.0 + 0.25
    ax2.plot(xb, b5dt.values[sel], color=RED, lw=1.1, ls="--", label="5m U")
    ax2.plot(xb, b5lo.values[sel], color=GREEN, lw=1.1, ls="--", label="5m L")
    ax2.plot(xb, b5mid.values[sel], color=SLATE, lw=0.9, label="5m M")
    ax2.fill_between(xb, b5lo.values[sel], b5dt.values[sel], color="#dbeafe", alpha=0.25)

    for no, t in enumerate(trades, 1):
        entry_ts = getattr(t, "entry_ts", bars.dt[t.entry_i])
        exit_ts = getattr(t, "exit_ts", bars.dt[t.exit_i])
        xe = (entry_ts - t0).total_seconds() / 3600.0
        xx = (exit_ts - t0).total_seconds() / 3600.0
        color = GREEN if t.side == "long" else RED
        marker = "^" if t.side == "long" else "v"
        ax2.scatter([xe], [t.entry], marker=marker, s=75, color=color,
                    edgecolors="white", linewidths=0.8, zorder=6)
        ax2.scatter([xx], [t.exit], marker="x", s=55, color=color, linewidths=1.2, zorder=6)
        side = "多" if t.side == "long" else "空"
        dy = 11 if no % 2 else -17
        ax2.annotate(f"#{no}{side} {t.result}", (xe, t.entry), xytext=(4, dy),
                     textcoords="offset points", fontsize=7.8, color=color)
        if hasattr(t, "net_roi"):
            pnl_txt = f"{t.net_roi * 100:+.2f}%"
        else:
            pnl_txt = f"{t.pnl_pct:+.2f}%"
        ax2.annotate(pnl_txt, (xx, t.exit), xytext=(4, dy),
                     textcoords="offset points", fontsize=7.8, color=color)

    ax2.set_ylabel("15m", fontsize=9)
    ax2.grid(alpha=0.15)
    ax2.legend(loc="upper left", fontsize=7.2, ncol=5, framealpha=0.85)
    ax2.text(
        0.01, 0.02, note, transform=ax2.transAxes, fontsize=8.2, color="#334155",
        va="bottom", bbox=dict(boxstyle="round,pad=0.35", fc="white", ec="#e2e8f0", alpha=0.93),
    )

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
    fig.tight_layout()
    fig.savefig(OUT_DIR / f"{out_name}.png", dpi=150)
    plt.close(fig)


def main() -> None:
    bars = base.load_bars()
    htf = mtf.load_1h()
    df1 = trial.load_1m()
    df15 = load_15m(df1)

    cases = [
        (
            "2026-09-18 05:20", "2026-09-19 05:20",
            "ETH 单边上涨：1h 看方向，15m 看微观",
            "价格沿 5m U 轨上行，近侧挂单永远是空 → 系统在上涨中反复做空；"
            "这不是方向判断错，是“近侧极值”规则的结构性偏置。",
            "eth_mtf_1h_15m_up",
        ),
        (
            "2026-10-22 02:30", "2026-10-23 02:30",
            "ETH 单边下跌：1h 看方向，15m 看微观",
            "价格沿 5m L 轨下行，近侧挂单永远是多 → 系统在下跌中反复做多；"
            "1h 空头结构没有拦住它，因为近侧规则只认距离。",
            "eth_mtf_1h_15m_down",
        ),
        (
            "2026-08-31 00:00", "2026-09-01 00:00",
            "ETH 非单边：1h 走平，15m 低买高卖",
            "1h EMA20/60 贴近、斜率接近 0；15m 在 L/U 间往复，此时近侧极值入场才有意义。",
            "eth_mtf_1h_15m_chop",
        ),
    ]

    for a, b, title, note, out in cases:
        start, end = base.infer_index(bars, a), base.infer_index(bars, b)
        all_trades = base.simulate(bars, start, end)
        trades = base.pick_marks(all_trades, start, end, 6)
        plot_case(bars, htf, df15, trades, start, end, title, note, out)


if __name__ == "__main__":
    OUT_DIR.mkdir(parents=True, exist_ok=True)
    main()
