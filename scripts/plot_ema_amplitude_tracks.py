"""生成「U/L/M 三轨 EMA 振幅」指标示意图（合成行情，仅指标、无交易逻辑）。

与 `bot-rust/src/ema_amp.rs` 的 `analyze` 口径一致：
- 1m -> 5m 聚合后，用最近 N=12 根（1 小时）极值做 HH/LL；
- U = EMA(HH, s)、L = EMA(LL, s)，s=6 根；
- M = (U[t−N] + L[t−N]) / 2，整体滞后 1 小时；
- A = U − L，A% = A / |M| × 100；
- 锚点 anchor = close[t−N]，涨幅线 = HH − anchor，跌幅线 = anchor − LL；
- 太阳/太阴事件后从下一根重新统计，暂停 N+s=18 根（1.5 小时）。

输出：
- docs/strategy/ema_amplitude_tracks.svg
- docs/strategy/ema_amplitude_tracks.png
"""

from __future__ import annotations

from pathlib import Path

import matplotlib

matplotlib.use("Agg")

import matplotlib.pyplot as plt
import numpy as np

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]
OUT_DIR = ROOT / "docs" / "strategy"

BAR_MINUTES = 5
BARS_PER_HOUR = 60 // BAR_MINUTES
N_HOURS = 1
N = N_HOURS * BARS_PER_HOUR          # 12 根 5m
BAND_SMOOTH = BARS_PER_HOUR // 2     # 6 根
EVENT_LOOKBACK = 96                  # 事件检测回看 8 小时
EVENT_RANGE_MULT = 3.0
EVENT_BODY_RATIO = 0.60
EVENT_MIN_RANGE_PCT = 0.015
PAUSE_BARS = N + BAND_SMOOTH         # 事件后暂停 18 根 5m
N_BARS = 864                         # 3 天


def ema(values: np.ndarray, length: int) -> np.ndarray:
    """SMA 种子 + 递推 EMA；前导 NaN 跳过（与 Rust ema() 一致）。"""
    out = np.full(values.shape, np.nan, dtype=float)
    prev = np.nan
    seed_sum = 0.0
    seed_count = 0
    alpha = 2.0 / (length + 1.0)
    for i, v in enumerate(values):
        if np.isnan(v):
            continue
        if np.isnan(prev):
            if seed_count < length:
                seed_sum += v
                seed_count += 1
                if seed_count == length:
                    prev = seed_sum / length
                    out[i] = prev
        else:
            prev = alpha * v + (1.0 - alpha) * prev
            out[i] = prev
    return out


def rolling_extreme(values: np.ndarray, window: int, kind: str) -> np.ndarray:
    """段内滚动极值；不足 window 根时保持 NaN。"""
    out = np.full(values.shape, np.nan, dtype=float)
    for i in range(window - 1, len(values)):
        seg = values[i + 1 - window : i + 1]
        out[i] = np.max(seg) if kind == "max" else np.min(seg)
    return out


def make_bars() -> dict[str, np.ndarray]:
    """合成震荡 + 上行 + 下行行情，并注入两根异常大 K 线（太阳/太阴）。"""
    rng = np.random.default_rng(20261117)
    t = np.arange(N_BARS)
    base = 100.0 + 1.10 * np.sin(2 * np.pi * t / 48.0) + 0.30 * np.sin(2 * np.pi * t / 15.0)
    trend = np.zeros(N_BARS)
    up = (t >= 240) & (t < 390)
    trend[up] = 0.018 * (t[up] - 240)
    trend[t >= 390] = 0.018 * 150
    down = (t >= 600) & (t < 750)
    trend[down] = 0.018 * 150 - 0.018 * (t[down] - 600)
    trend[t >= 750] = 0.0

    close = base + trend + rng.normal(0.0, 0.040, N_BARS)
    open_ = np.r_[close[0], close[:-1]]
    spread = 0.10 + 0.07 * rng.random(N_BARS)
    high = np.maximum(open_, close) + spread
    low = np.minimum(open_, close) - spread

    # 太阳/太阴事件：价格一次性跳变 3.2 并保持平移，避免制造反向回归大 K 线
    for idx, direction in ((300, 1.0), (540, -1.0)):
        close[idx:] += direction * 3.2
        open_ = np.r_[close[0], close[:-1]]
        high = np.maximum(open_, close) + spread
        low = np.minimum(open_, close) - spread

    return {"open": open_, "high": high, "low": low, "close": close}


def detect_events(bars: dict[str, np.ndarray]) -> list[tuple[int, str]]:
    """识别太阳/太阴事件：振幅 >= 3×近期中位数、实体占比 >= 60%、绝对振幅 >= 1.5%。"""
    high, low, close, open_ = bars["high"], bars["low"], bars["close"], bars["open"]
    ranges = high - low
    body = np.abs(close - open_)
    events: list[tuple[int, str]] = []
    for i in range(1, len(close)):
        start = max(0, i - EVENT_LOOKBACK)
        if i - start < 20:
            continue
        med = float(np.median(ranges[start:i]))
        if not np.isfinite(med) or med <= 0:
            continue
        if ranges[i] / med < EVENT_RANGE_MULT:
            continue
        if body[i] / max(ranges[i], 1e-12) < EVENT_BODY_RATIO:
            continue
        if ranges[i] / max(abs(close[i]), 1e-12) < EVENT_MIN_RANGE_PCT:
            continue
        events.append((i, "sun" if close[i] > open_[i] else "moon"))
    return events


def segment_indicators(
    bars: dict[str, np.ndarray], start: int, end: int
) -> dict[str, np.ndarray]:
    """在 [start, end) 干净窗口内计算 U/L/M 与锚点分解，不继承事件前数据。"""
    high = bars["high"][start:end]
    low = bars["low"][start:end]
    close = bars["close"][start:end]
    length = len(close)

    hh = rolling_extreme(high, N, "max")
    ll = rolling_extreme(low, N, "min")
    upper = ema(hh, BAND_SMOOTH)
    lower = ema(ll, BAND_SMOOTH)

    mid = np.full(length, np.nan)
    if length > N:
        mid[N:] = (upper[:-N] + lower[:-N]) / 2.0

    amp = np.full(length, np.nan)
    valid = np.isfinite(upper) & np.isfinite(lower)
    amp[valid] = upper[valid] - lower[valid]

    amp_pct = np.full(length, np.nan)
    m_ok = np.isfinite(amp) & np.isfinite(mid) & (np.abs(mid) > 1e-12)
    amp_pct[m_ok] = amp[m_ok] / np.abs(mid[m_ok]) * 100.0

    anchor = np.full(length, np.nan)
    up_leg = np.full(length, np.nan)
    down_leg = np.full(length, np.nan)
    raw_amp = np.full(length, np.nan)
    if length > N:
        anchor[N:] = close[:-N]
        up_leg[N:] = hh[N:] - anchor[N:]
        down_leg[N:] = anchor[N:] - ll[N:]
        raw_amp[N:] = hh[N:] - ll[N:]

    return {
        "upper": upper,
        "lower": lower,
        "mid": mid,
        "amp": amp,
        "amp_pct": amp_pct,
        "anchor": anchor,
        "up_leg": up_leg,
        "down_leg": down_leg,
        "raw_amp": raw_amp,
    }


def main() -> None:
    bars = make_bars()
    events = detect_events(bars)
    boundaries = [0] + [idx + 1 for idx, _ in events] + [N_BARS]

    panels = {
        key: np.full(N_BARS, np.nan)
        for key in ("upper", "lower", "mid", "amp", "amp_pct", "anchor",
                    "up_leg", "down_leg", "raw_amp")
    }
    for pos in range(len(boundaries) - 1):
        start, end = boundaries[pos], boundaries[pos + 1]
        if end <= start:
            continue
        seg = segment_indicators(bars, start, end)
        for key, values in seg.items():
            panels[key][start:end] = values

    x = np.arange(N_BARS) * BAR_MINUTES / 60.0
    close = bars["close"]

    fig, (ax, ax2, ax3) = plt.subplots(
        3, 1, figsize=(14, 10.2), sharex=True,
        gridspec_kw={"height_ratios": [3.2, 0.9, 1.15], "hspace": 0.1},
    )

    valid = np.isfinite(panels["upper"]) & np.isfinite(panels["lower"])
    ax.fill_between(x, panels["lower"], panels["upper"], where=valid,
                    color="#dbeafe", alpha=0.42, label="振幅带 U−L")
    ax.plot(x, close, color="#94a3b8", lw=0.9, label="5m 收盘价")
    ax.plot(x, panels["upper"], color="#dc2626", lw=1.6, ls="--",
            label="U 极大值轨道 = EMA(最近 1h 最高价, 6 根)")
    ax.plot(x, panels["lower"], color="#16a34a", lw=1.6, ls="--",
            label="L 极小值轨道 = EMA(最近 1h 最低价, 6 根)")
    ax.plot(x, panels["mid"], color="#475569", lw=1.2,
            label="M 中轨 = (U+L)/2 整体滞后 1h")

    for idx, kind in events:
        color = "#f59e0b" if kind == "sun" else "#6366f1"
        label = "太阳事件" if kind == "sun" else "太阴事件"
        ax.axvline(x[idx], color=color, lw=1.2)
        ax.axvspan(x[idx], x[min(idx + PAUSE_BARS, N_BARS - 1)],
                   color=color, alpha=0.10)
        ax.annotate(
            f"{label}\n暂停 {PAUSE_BARS * BAR_MINUTES / 60:g}h 后重统计",
            (x[idx], 0.74), xycoords=("data", "axes fraction"),
            xytext=(4, 0), textcoords="offset points", fontsize=8,
            color=color, va="top", ha="left",
            bbox=dict(boxstyle="round,pad=0.2", fc="white", ec=color, alpha=0.85),
        )

    ax.set_ylabel("价格")
    ax.set_title("U/L/M 三轨 EMA 振幅（n=1h，仅指标，无交易逻辑）", fontsize=12, pad=12)
    ax.grid(alpha=0.18)
    ax.legend(loc="upper left", fontsize=8, ncol=2, framealpha=0.92)

    ax2.plot(x, panels["amp_pct"], color="#7c3aed", lw=1.4,
             label="振幅 A% = (U−L)/|M| × 100")
    ax2.set_ylabel("A%")
    ax2.grid(alpha=0.18)
    ax2.legend(loc="upper right", fontsize=8)

    base_px = np.maximum(panels["anchor"], 1e-9)
    ax3.plot(x, panels["up_leg"] / base_px * 100.0, color="#dc2626", lw=1.3,
             label="1 小时涨幅线 = (HH−锚点)/锚点")
    ax3.plot(x, panels["down_leg"] / base_px * 100.0, color="#16a34a", lw=1.3,
             label="1 小时跌幅线 = (锚点−LL)/锚点")
    ax3.plot(x, panels["raw_amp"] / base_px * 100.0, color="#64748b", lw=1.0, ls="--",
             label="涨幅 + 跌幅 = 原始总振幅")
    ax3.plot(x, panels["amp_pct"], color="#7c3aed", lw=1.0, ls=":",
             label="A% 平滑后振幅（对照）")
    ax3.set_ylabel("相对锚点 %")
    ax3.set_xlabel("时间（小时，从样本起点计）")
    ax3.grid(alpha=0.18)
    ax3.legend(loc="upper left", fontsize=7.6, ncol=2, framealpha=0.92)

    fig.text(
        0.01, 0.005,
        "符号说明：U/L = 极值轨（最近 n 小时最高/最低价，再经 s 根 EMA 平滑）；"
        "M = (U+L)/2 且整体滞后 n 根（默认 1 小时）；A = U−L；A% = A/|M|。\n"
        "锚点 = 窗口起点前一根收盘价；涨幅线 = HH−锚点；跌幅线 = 锚点−LL；两者之和 = 原始总振幅（未平滑）。"
        "太阳/太阴事件后暂停 18 根 5m（1.5 小时）并从事件下一根重新统计。\n"
        "当前代码只计算 U/L/M 及派生量，不产生任何订单；图中合成行情仅用于说明指标口径。",
        fontsize=8, color="#64748b",
    )

    OUT_DIR.mkdir(parents=True, exist_ok=True)
    fig.subplots_adjust(top=0.95, bottom=0.10, left=0.07, right=0.99, hspace=0.08)
    fig.savefig(OUT_DIR / "ema_amplitude_tracks.svg", format="svg")
    fig.savefig(OUT_DIR / "ema_amplitude_tracks.png", dpi=150)
    print(f"events={events}")
    print(f"saved: {OUT_DIR / 'ema_amplitude_tracks.png'}")


if __name__ == "__main__":
    main()
