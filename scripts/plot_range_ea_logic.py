"""生成震荡 EA 运行逻辑示意图（流程 + 四种场景结果）。

输出：
- docs/strategy/range_ea_logic.png
- docs/strategy/range_ea_logic.svg
"""

from __future__ import annotations

from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.pyplot as plt
import numpy as np
from matplotlib.patches import FancyArrowPatch, FancyBboxPatch

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]
OUT_DIR = ROOT / "docs" / "strategy"

GREEN = "#16a34a"
RED = "#dc2626"
BLUE = "#2563eb"
AMBER = "#d97706"
SLATE = "#475569"


def box(ax, x, y, w, h, text, *, fc="#f8fafc", ec=SLATE, ls="-", fontsize=9):
    patch = FancyBboxPatch(
        (x, y), w, h,
        boxstyle="round,pad=0.35,rounding_size=0.6",
        linewidth=1.1, facecolor=fc, edgecolor=ec, linestyle=ls,
    )
    ax.add_patch(patch)
    ax.text(x + w / 2, y + h / 2, text, ha="center", va="center",
            fontsize=fontsize, color="#0f172a", linespacing=1.5)


def arrow(ax, x1, y1, x2, y2, color=SLATE):
    ax.add_patch(FancyArrowPatch(
        (x1, y1), (x2, y2), arrowstyle="-|>", mutation_scale=12,
        linewidth=1.1, color=color, shrinkA=0, shrinkB=0,
    ))


def flow_panel(ax) -> None:
    ax.set_xlim(0, 100)
    ax.set_ylim(0, 30)
    ax.axis("off")
    ax.set_title(
        "运行流程：不判断“是否震荡”，只判断“是否单边趋势”",
        fontsize=12, pad=8,
    )

    box(ax, 2, 20, 18, 6,
        "读取快照\nU/L/M/A、A%\n持仓、挂单、runtime", fc="#eef2ff", ec=BLUE)
    box(ax, 25, 19, 14, 8, "单边趋势？", fc="#fff7ed", ec=AMBER, fontsize=10)
    box(ax, 44, 24, 14, 4.5, "否 → 非单边", fc="#ecfdf5", ec=GREEN, fontsize=9.5)
    box(ax, 44, 10, 14, 4.5, "是 → 单边趋势", fc="#fef2f2", ec=RED, fontsize=9.5)

    box(ax, 63, 20.5, 34, 11,
        "空仓：挂近侧限价（低买 / 高卖），同一时间只持一个方向\n"
        "成交后挂 TP 限价 + SL 限价\n"
        "有仓：维持 TP/SL，不新开另一方向",
        fc="#f0fdf4", ec=GREEN, ls="--", fontsize=8.8)
    box(ax, 63, 3.5, 34, 12.5,
        "空仓：不开新仓，撤销开仓单\n"
        "顺势仓：持有，满足条件可加仓\n"
        "逆势仓：确保止损，到达即离场",
        fc="#fef2f2", ec=RED, ls="--", fontsize=8.8)

    arrow(ax, 20, 23, 25, 23)
    arrow(ax, 39, 24.5, 44, 26)
    arrow(ax, 39, 21.5, 44, 12.5)
    ax.text(40.5, 26.2, "否", fontsize=8, color=GREEN)
    ax.text(40.5, 10.3, "是", fontsize=8, color=RED)
    arrow(ax, 58, 26.2, 63, 26)
    arrow(ax, 58, 12.2, 63, 10)


def scenario(
    ax,
    *,
    title: str,
    outcome: str,
    color: str,
    price: np.ndarray,
    upper: np.ndarray,
    lower: np.ndarray,
    marks: list[tuple[int, float, str, str]],
    shade: tuple[int, int] | None = None,
) -> None:
    x = np.arange(len(price))
    ax.fill_between(x, lower, upper, color="#dbeafe", alpha=0.45, linewidth=0)
    ax.plot(x, upper, color=RED, lw=1.0, ls="--")
    ax.plot(x, lower, color=GREEN, lw=1.0, ls="--")
    ax.plot(x, price, color="#334155", lw=1.4)
    if shade is not None:
        ax.axvspan(shade[0], shade[1], color=AMBER, alpha=0.18)
    for idx, y, marker, label in marks:
        c = GREEN if marker == "^" else RED
        edge = {"edgecolors": "white", "linewidths": 0.6} if marker in ("^", "v") else {}
        ax.scatter([idx], [y], marker=marker, s=42, color=c, zorder=5, **edge)
        ax.annotate(label, (idx, y), xytext=(4, 6), textcoords="offset points",
                    fontsize=7.5, color=c)
    ax.set_title(title, fontsize=10.5, color=color, pad=6)
    ax.text(0.02, 0.03, outcome, transform=ax.transAxes, fontsize=7.6,
            color="#334155", va="bottom",
            bbox=dict(boxstyle="round,pad=0.3", fc="white", ec="#e2e8f0", alpha=0.9))
    ax.tick_params(labelsize=7, length=2)
    ax.grid(alpha=0.15)


def main() -> None:
    fig = plt.figure(figsize=(16, 11))
    gs = fig.add_gridspec(
        2, 4, height_ratios=[1.3, 1.0],
        left=0.03, right=0.99, top=0.94, bottom=0.06,
        hspace=0.25, wspace=0.16,
    )

    flow = fig.add_subplot(gs[0, :])
    flow_panel(flow)

    # 场景 1：非单边
    ax1 = fig.add_subplot(gs[1, 0])
    t = np.linspace(0, 4 * np.pi, 240)
    p1 = 100 + 1.5 * np.sin(t)
    u1 = np.full_like(t, 101.6)
    l1 = np.full_like(t, 98.4)
    marks1 = [
        (int(len(t) * 0.37), 98.55, "^", "买 L+0.1A"),
        (int(len(t) * 0.50), 100.0, "x", "TP"),
        (int(len(t) * 0.87), 101.45, "v", "卖 U−0.1A"),
        (int(len(t) * 0.99), 100.0, "x", "TP"),
    ]
    scenario(
        ax1, title="① 非单边", outcome="低买高卖，来回止盈；手续费是主要成本",
        color=GREEN, price=p1, upper=u1, lower=l1, marks=marks1,
    )

    # 场景 2：单边上涨
    ax2 = fig.add_subplot(gs[1, 1])
    x = np.arange(240)
    p2 = 100 + 0.030 * x
    u2 = 101.2 + 0.030 * x
    l2 = 98.8 + 0.030 * x
    marks2 = [
        (35, u2[35] - 0.25, "v", "逆势空"),
        (55, u2[55] + 0.55, "x", "止损"),
        (80, l2[80] + 0.25, "^", "顺势多"),
        (160, l2[160] + 1.20, "+", "加仓"),
    ]
    scenario(
        ax2, title="② 单边上涨", outcome="逆势空 → 止损；顺势多 → 持有/加仓",
        color=RED, price=p2, upper=u2, lower=l2, marks=marks2,
    )

    # 场景 3：单边下跌
    ax3 = fig.add_subplot(gs[1, 2])
    p3 = 100 - 0.030 * x
    u3 = 101.2 - 0.030 * x
    l3 = 98.8 - 0.030 * x
    marks3 = [
        (35, l3[35] + 0.25, "^", "逆势多"),
        (55, l3[55] - 0.55, "x", "止损"),
        (80, u3[80] - 0.25, "v", "顺势空"),
        (160, u3[160] - 1.20, "+", "加仓"),
    ]
    scenario(
        ax3, title="③ 单边下跌", outcome="逆势多 → 止损；顺势空 → 持有/加仓",
        color=RED, price=p3, upper=u3, lower=l3, marks=marks3,
    )

    # 场景 4：事件暂停
    ax4 = fig.add_subplot(gs[1, 3])
    t4 = np.linspace(0, 4 * np.pi, 240)
    p4 = 100 + 1.4 * np.sin(t4)
    p4[120:] += 2.2
    u4 = np.where(np.arange(240) < 120, 101.5, 103.7)
    l4 = np.where(np.arange(240) < 120, 98.5, 100.7)
    marks4 = [
        (110, 98.7, "^", "事件前挂单"),
    ]
    scenario(
        ax4, title="④ 事件暂停", outcome="事件后暂停新开仓；已有仓按趋势规则处理",
        color=AMBER, price=p4, upper=u4, lower=l4, marks=marks4,
        shade=(118, 138),
    )
    ax4.text(128, 104.6, "暂停区", fontsize=7.5, color=AMBER, ha="center")

    fig.text(
        0.03, 0.012,
        "说明：U/L 为 EMA 平滑后的极值轨；A=U−L；挂单价取轨内 entry_frac×A；"
        "TP 取 tp_frac×A；SL 取轨外 stop_frac×A（默认限价）。\n"
        "非单边才允许新开仓；单边趋势下空仓不追单，只处理已有仓位。示意图为合成行情，仅说明规则。",
        fontsize=8, color="#64748b",
    )

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    fig.savefig(OUT_DIR / "range_ea_logic.svg", format="svg")
    fig.savefig(OUT_DIR / "range_ea_logic.png", dpi=150)
    print(f"saved: {OUT_DIR / 'range_ea_logic.png'}")


if __name__ == "__main__":
    main()
