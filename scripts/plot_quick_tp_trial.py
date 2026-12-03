"""绘制 5% 复利止盈试行的真实 ETH 图：非单边 vs 单边下跌。"""

from __future__ import annotations

import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.pyplot as plt
import numpy as np

sys.path.insert(0, str(Path(__file__).resolve().parent))

import plot_eth_range_ea_cases as base  # noqa: E402
import trial_extreme_compounding as trial  # noqa: E402

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]
OUT = ROOT / "docs" / "strategy" / "eth_quick_tp_trial.png"

GREEN = "#16a34a"
RED = "#dc2626"
AMBER = "#d97706"
SLATE = "#475569"


def panel(ax, bars, start, end, trades, title: str) -> None:
    x = np.arange(start, end)
    valid = np.isfinite(bars.upper[start:end]) & np.isfinite(bars.lower[start:end])
    ax.fill_between(x, bars.lower[start:end], bars.upper[start:end], where=valid,
                    color="#dbeafe", alpha=0.35, linewidth=0, label="U−L 振幅带")
    base.draw_candles(ax, bars, start, end)
    ax.plot(x, bars.upper[start:end], color=RED, lw=1.1, ls="--", label="U")
    ax.plot(x, bars.lower[start:end], color=GREEN, lw=1.1, ls="--", label="L")
    ax.plot(x, bars.mid[start:end], color=SLATE, lw=0.9, label="M")

    for no, t in enumerate(trades, 1):
        ei = int(bars.dt.searchsorted(t.entry_ts))
        xi = int(bars.dt.searchsorted(t.exit_ts))
        color = GREEN if t.side == "long" else RED
        marker = "^" if t.side == "long" else "v"
        ax.scatter([ei], [t.entry], marker=marker, s=80, color=color,
                   edgecolors="white", linewidths=0.8, zorder=6)
        ax.scatter([xi], [t.exit], marker="x", s=60, color=color, linewidths=1.3, zorder=6)
        dy = 12 if no % 2 else -18
        side = "多" if t.side == "long" else "空"
        ax.annotate(f"#{no}{side} {t.reason}", (ei, t.entry), xytext=(4, dy),
                    textcoords="offset points", fontsize=7.8, color=color)
        ax.annotate(f"{t.net_roi * 100:+.2f}%", (xi, t.exit), xytext=(4, dy),
                    textcoords="offset points", fontsize=7.8, color=color)

    base.style_axis(ax, bars, start, end)
    if len(trades) >= trial.MAX_ENTRIES:
        last_x = int(bars.dt.searchsorted(trades[-1].exit_ts))
        ax.axvspan(last_x, end, color=AMBER, alpha=0.06)
        ax.text((last_x + end) / 2, bars.high[start:end].max(), "观察模式（4 次额度用完）",
                ha="center", va="top", fontsize=8, color=AMBER)
    ax.margins(y=0.12)
    ax.set_title(title, fontsize=11)
    ax.legend(loc="upper left", fontsize=7.2, ncol=4, framealpha=0.85)
    ax.grid(alpha=0.15)


def main() -> None:
    bars = base.load_bars()
    df = trial.load_1m()

    fig, axes = plt.subplots(2, 1, figsize=(16.5, 10.5))

    cases = [
        ("2026-08-31 00:00", "2026-09-01 00:00", "非单边：4 笔，结束 102.21（+2.21%）"),
        ("2026-10-22 02:30", "2026-10-23 02:30", "单边下跌：4 笔，结束 94.87（−5.13%）"),
    ]
    for ax, (a, b, title) in zip(axes, cases):
        start, end = base.infer_index(bars, a), base.infer_index(bars, b)
        trades = trial.run_window(df, bars, a, b)
        panel(ax, bars, start, end, trades, title)

    fig.suptitle(
        "5% 复利止盈试行：5 分钟内保证金收益 ≥5% 全平，回极值再开（30x，20% 保证金）",
        fontsize=12,
    )
    fig.text(
        0.01, 0.01,
        "入场价取 L/U 极值；未加 1h 否决与事件暂停；手续费 maker 0.02%/taker 0.05% + 滑点 0.02%/边。"
        "5% 止盈净收益约 +2.6%，0.25A 止损约 −8%，盈亏比需要约 75% 胜率才不亏。",
        fontsize=8, color="#475569",
    )
    fig.tight_layout(rect=(0, 0.03, 1, 0.96))
    fig.savefig(OUT, dpi=150)
    print(f"saved {OUT}")


if __name__ == "__main__":
    main()
