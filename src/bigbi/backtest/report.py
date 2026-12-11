"""生成 BTP1 交互式回测报告（箱体分类 + 重力箱体 + 开平仓 + RSI/KDJ）。

用法：
  python scripts/render_btp1_chart_report.py \
    --config configs/okx_02.json \
    --result backtest_btp1_20261206_newrules.json \
    --out btp1_backtest_1m_20261206_100u.html

只读取回测结果和 1m K 线；不参与决策，不修改回测结果。
"""

from __future__ import annotations

import argparse
import datetime
import json
from pathlib import Path

from bigbi.config.loader import load_config
from bigbi.data.candles import ts_to_str
from bigbi.data.history import get_range

BAR_MS = 60_000
BOX_BARS = 5
BOX_MS = BOX_BARS * BAR_MS
TF15_MS = 15 * BAR_MS
HOUR_MS = 60 * BAR_MS

# BTP1 箱体类型：0 严格突破 / 1 近突破 / 3 无信号 / 4 末根破沿
# kind 2（纺锤否决）、5（两者并存）已从 Rust 删除，不再参与分类
KIND_STRICT, KIND_NEAR, KIND_NONE, KIND_LAST = 0, 1, 3, 4
# BTP2 入场场景：10 场景一·多延续 / 11 场景二·空衰减 / 12 场景三·空延续 / 13 场景四·多衰减
# kind 6/8（超级上/下候选）、7/9（加速上/下）已废弃，不再渲染
KIND_BTP2_SC1, KIND_BTP2_SC2, KIND_BTP2_SC3, KIND_BTP2_SC4 = 10, 11, 12, 13
KIND_CN = {
    KIND_STRICT: "严格突破",
    KIND_NEAR: "近突破",
    KIND_NONE: "无信号",
    KIND_LAST: "末根破沿",
    KIND_BTP2_SC1: "一·多延续",
    KIND_BTP2_SC2: "二·多衰竭",
    KIND_BTP2_SC3: "三·空延续",
    KIND_BTP2_SC4: "四·空衰竭",
}
# 只定义当前在用的 kind 颜色（8 项）
KIND_COLORS = {
    KIND_STRICT: "#0ea5e9",
    KIND_NEAR: "#f59e0b",
    KIND_NONE: "#94a3b8",
    KIND_LAST: "#0d9488",
    KIND_BTP2_SC1: "#22c55e",
    KIND_BTP2_SC2: "#e11d48",
    KIND_BTP2_SC3: "#64748b",
    KIND_BTP2_SC4: "#0891b2",
}
# 开仓委托 reason -> 报告里的入场方式
ENTRY_MODE_CN = {
    "btp1_entry": "突破开仓",
    "btp1_pred_entry": "预测开仓",
    "btp1_fib_entry": "回踩开仓",
    "btp1_rebreak_entry": "再突破开仓",
    "btp1_touch_entry": "触碰开仓",
}
# 平仓 / 决策 reason -> 中文含义；表格统一显示“中文（code）”，便于对照日志。
REASON_CN = {
    # ===== BTP1 入场 =====
    "btp1_entry": "突破开仓：监控块收盘突破箱体沿",
    "btp1_pred_entry": "预测开仓：箱体沿附近提前挂单",
    "btp1_fib_entry": "回踩开仓：突破后回踩斐波那契位入场",
    "btp1_rebreak_entry": "再突破开仓：回踩后再次突破入场",
    "btp1_touch_entry": "触碰开仓：两次触沿后预挂沿价限价，最后一根触碰即成交",
    "btp1_touch_ambiguous": "两触方向不明：上下沿触碰次数都达标，跳过",
    # ===== BTP1 平仓 =====
    "btp1_tp": "止盈：到 1.5R 目标价成交",
    "btp1_sl": "初始止损：突破 K 线另一端被击穿",
    "btp1_sl_be": "保本止损：浮盈后止损上移到保本价，回撤触发",
    "btp1_be_exit": "保本离场：浮盈后价格反抽越过保本价，市价平仓",
    "btp1_force_exit": "强制离场：止损/止盈无法推导或风控兜底",
    "btp1_time_stop": "时间止损：持仓超过设定根数仍未走出，市价离场",
    "btp1_rsi_spike_exit": "RSI 尖峰离场：RSI 连续峰谷反转，提前落袋",
    "btp1_indicator_exit": "指标极值离场：RSI 与 KDJ 共振过热，提前止盈",
    "btp1_runner_extreme_exit": "Runner 极值离场：追踪段出现指标极值，提前离场",
    "btp1_runner_stall_exit": "Runner 停滞离场：下一箱体峰值不再抬高，提前离场",
    "btp1_divergence_exit": "背离离场：价格创新高/低但 RSI 未同步，提前离场",
    "btp1_reversal_exit": "转折点提前离场：收盘回到箱体 fib 位 + 放量 + 相对前两箱体创新极值",
    "btp1_indicator_exit_place": "指标离场挂单：挂出或重挂提前离场单",
    # ===== BTP1 重力节点 =====
    "btp1_gravity_boost": "重力节点加仓：前两根 15m 箱体被刺破，信号加权",
    # ===== BTP2 入场场景（四种，rev2）=====
    "btp2_dec_long": "BTP2 多决策：fib50 向上穿越",
    "btp2_dec_short": "BTP2 空决策：fib50 向下穿越",
    "btp2_sc1_long_cont": "BTP2 场景一·多延续：触 fib78.6% + 回调守 50~61.8",
    "btp2_sc2_long_exh": "BTP2 场景二·多衰竭：前置涨停停 + fib50 破 或 未触 fib78.6",
    "btp2_sc3_short_cont": "BTP2 场景三·空延续：触 fib23.6% + 反弹守 38.2~50",
    "btp2_sc4_short_exh": "BTP2 场景四·空衰竭：前置跌停停 + fib78.6 未突破",
    # ===== 通用 =====
    "hard_stop_loss": "硬止损：触及全局风控止损线",
}
SIDE_CN = {"long": "多", "short": "空", "-": "无方向"}


def reason_label(code: str) -> str:
    """reason code -> “中文含义（code）”；未知 code 原样返回。"""
    text = REASON_CN.get(code)
    return f"{text}（{code}）" if text else code


def decision_label(key: str) -> str:
    """决策 key（symbol|side|code）-> 可读中文，保留币种与方向。"""
    parts = key.split("|")
    if len(parts) == 3:
        symbol, side, code = parts
        return f"{symbol} · {SIDE_CN.get(side, side)} · {reason_label(code)}"
    return reason_label(key)


class QuietLog:
    def info(self, *args, **kwargs):
        pass

    def warn(self, *args, **kwargs):
        pass

    def error(self, *args, **kwargs):
        pass


def rsi_at(closes: list[float], end: int, period: int = 14, warmup: int = 120):
    if end + 1 < max(warmup, period + 1):
        return None
    n = period
    seg = closes[end + 1 - max(warmup, n + 1) : end + 1]
    gain = loss = 0.0
    for i in range(1, n + 1):
        d = seg[i] - seg[i - 1]
        if d >= 0:
            gain += d
        else:
            loss -= d
    avg_gain = gain / n
    avg_loss = loss / n
    for i in range(n + 1, len(seg)):
        d = seg[i] - seg[i - 1]
        g = d if d >= 0 else 0.0
        l = -d if d < 0 else 0.0
        avg_gain = (avg_gain * (n - 1) + g) / n
        avg_loss = (avg_loss * (n - 1) + l) / n
    if avg_loss == 0:
        return 100.0
    if avg_gain == 0:
        return 0.0
    rs = avg_gain / avg_loss
    return 100.0 - 100.0 / (1.0 + rs)


def kdj_at(
    bars: list[dict],
    end: int,
    n: int = 9,
    k_smooth: int = 3,
    d_smooth: int = 3,
    warmup: int = 60,
):
    if end + 1 < max(warmup, n + 1):
        return None
    seg = bars[end + 1 - max(warmup, n + 1) : end + 1]
    k = d = 50.0
    ks = float(k_smooth) if k_smooth > 0 else 3.0
    ds = float(d_smooth) if d_smooth > 0 else 3.0
    for i in range(n - 1, len(seg)):
        window = seg[i + 1 - n : i + 1]
        hh = max(float(b["high"]) for b in window)
        ll = min(float(b["low"]) for b in window)
        rsv = 50.0 if hh <= ll else (seg[i]["close"] - ll) / (hh - ll) * 100.0
        k = (ks - 1.0) / ks * k + rsv / ks
        d = (ds - 1.0) / ds * d + k / ds
    return k, d, 3.0 * k - 2.0 * d


def good_bar(bar: dict) -> bool:
    try:
        o = float(bar["open"])
        h = float(bar["high"])
        low = float(bar["low"])
        c = float(bar["close"])
    except (KeyError, TypeError, ValueError):
        return False
    return o > 0 and h > 0 and low > 0 and c > 0 and h >= low


def last_bar_breaks_prev_edge(block: list[dict], prev_block: list[dict]) -> bool:
    """箱体内最后一根 K 线收盘突破上一箱沿（“突破”用收盘；“触碰”另算）。"""
    if len(prev_block) != 5 or not all(good_bar(b) for b in block + prev_block):
        return False
    prev_up = max(float(b["high"]) for b in prev_block)
    prev_low = min(float(b["low"]) for b in prev_block)
    close = float(block[-1]["close"])
    return close > prev_up or close < prev_low


def classify_box(block: list[dict], prev_block: list[dict], monitor: list[dict], p: dict) -> int:
    """箱体类型：末根破沿 → 严格突破 → 近突破 → 无信号（先到先得）。

    注意：纺锤否决 / 两者并存 已从 Rust btp1.rs 删除，此函数不再判定。
    """
    last_break = last_bar_breaks_prev_edge(block, prev_block)
    if last_break:
        return KIND_LAST

    up = max(float(b["high"]) for b in block)
    low = min(float(b["low"]) for b in block)
    tol = float(p.get("near_breakout_bps") or 0.0) / 10_000.0
    min_body = float(p.get("near_min_body_frac") or 0.0)

    for j, candle in enumerate(monitor):
        close = float(candle["close"])
        if close > up or close < low:
            return KIND_STRICT
        rng = float(candle["high"]) - float(candle["low"])
        body = abs(close - float(candle["open"]))
        body_ok = rng > 0 and (min_body <= 0 or body / rng >= min_body)
        long_near = (
            body_ok
            and tol > 0
            and float(candle["high"]) >= up
            and (up - close) / up <= tol
        )
        short_near = (
            body_ok
            and tol > 0
            and float(candle["low"]) <= low
            and (close - low) / low <= tol
        )
        if long_near == short_near:
            continue
        touched = False
        for prev in monitor[:j]:
            if long_near and float(prev["high"]) >= up * (1.0 - tol):
                touched = True
                break
            if short_near and float(prev["low"]) <= low * (1.0 + tol):
                touched = True
                break
        if touched:
            return KIND_NEAR
    return KIND_NONE


def box_decision(box_fill: dict | None, kind: int) -> tuple[str, str]:
    """箱体决策标签与颜色：优先展示该箱体触发的开仓方式，否则展示箱体类型。"""
    if box_fill is None:
        return KIND_CN[kind], KIND_COLORS[kind]
    mode = ENTRY_MODE_CN.get(str(box_fill.get("reason") or ""), "开仓")
    long_side = box_fill.get("side") == "long"
    label = f"{KIND_CN[kind]} → {mode} {'多' if long_side else '空'}"
    return label, "#16a34a" if long_side else "#dc2626"


def build_boxes(bars: list[dict], p: dict, entry_fills: list[dict]) -> list[list]:
    """收集所有 5m 对齐完整箱体，每箱有两层：kind=3（灰色底层，永远画）+ BTP1 分类（0/1/4 叠加）。

    返回的 boxes 列表里：
    - 所有箱体以 kind=3 先存一份（灰色底层，永远显示，不受任何开关影响）
    - 叠加标记（kind 0/1/4 严格/近/末根破沿、kind 10-13 BTP2 四种场景）额外追加，draw loop 先画底层再画叠加
    """
    raw: list[list] = []  # (ts, mon_end, up, low, kind_from_classify)
    for i in range(len(bars) - 4):
        ts = int(bars[i]["ts_ms"])
        if ts % BOX_MS != 0:
            continue
        block = bars[i : i + 5]
        if any(int(b["ts_ms"]) != ts + k * BAR_MS for k, b in enumerate(block)):
            continue
        if not all(good_bar(b) for b in block):
            continue
        up = max(float(b["high"]) for b in block)
        low = min(float(b["low"]) for b in block)
        close_last = float(block[-1]["close"])
        if not (up > low) or close_last <= 0:
            continue
        if float(p.get("min_box_pct") or 0.0) > 0:
            if (up - low) / close_last < float(p["min_box_pct"]):
                continue
        mon_end = ts + BOX_MS
        monitor: list[dict] = []
        j = i + 5
        while j < len(bars) and int(bars[j]["ts_ms"]) < mon_end + BOX_MS:
            if int(bars[j]["ts_ms"]) != ts + (j - i) * BAR_MS:
                break
            monitor.append(bars[j])
            j += 1
        prev_block = bars[i - 5 : i] if i >= 5 else []
        if prev_block and any(
            int(b["ts_ms"]) != ts - (5 - k) * BAR_MS for k, b in enumerate(prev_block)
        ):
            prev_block = []
        kind = classify_box(block, prev_block, monitor, p)
        raw.append([ts, mon_end, up, low, kind])

    # 每笔开仓只归属一个箱体（监控窗口重叠时取 mon_end 最近）
    assigned: dict[int, dict] = {}
    for f in entry_fills:
        ts = int(f.get("opened_ms") or f.get("ts_ms") or 0)
        best = -1
        for idx, bx in enumerate(raw):
            if bx[1] <= ts <= bx[1] + 7 * BAR_MS and (best < 0 or bx[1] > raw[best][1]):
                best = idx
        if best >= 0:
            assigned.setdefault(best, f)

    boxes: list[list] = []
    for idx, bx in enumerate(raw):
        ts, mon_end, up, low, kind = bx
        hit = assigned.get(idx)
        label, color = box_decision(hit, kind)
        hot = 1 if hit is not None else 0
        # 1. 灰色底层 kind=3（所有完整 5m 箱体都有，永远画）
        boxes.append([ts, mon_end, up, low, KIND_NONE, mon_end + BOX_MS, 0, "底层", "#94a3b8"])
        # 2. 叠加标记层（BTP1 kind 0/1/4 或 BTP2 kind 10-13）
        if kind != KIND_NONE:
            boxes.append([ts, mon_end, up, low, kind, mon_end + BOX_MS, hot, label, color])
    return boxes


# ====================================================================
# BTP2 候选箱体（rev2：前置铁顶/铁底扫描 + 四种新场景）
KIND_BTP2_SC1 = 10  # 一·多延续
KIND_BTP2_SC2 = 11  # 二·多衰竭
KIND_BTP2_SC3 = 12  # 三·空延续
KIND_BTP2_SC4 = 13  # 四·空衰竭
# ====================================================================

FIB_236, FIB_382, FIB_500, FIB_618, FIB_786 = 0.236, 0.382, 0.500, 0.618, 0.786


# ====================================================================
# BTP2 四种入场场景判定（严格复刻 Rust btp2.rs detect_entry 口径）
# 关键约束：runbox.low/high **只用 k0/k1 两根**（k2 尚未开盘），不泄露 future data
# ====================================================================


def _is_super_up(b0: dict, b1: dict) -> bool:
    """b1.low > b0.up - (b0.up - b0.low) * 0.786 → b1 整体抬升到 b0 高位区域"""
    r = b0["up"] - b0["low"]
    return b1["low"] > b0["up"] - r * FIB_786


def _is_super_down(b0: dict, b1: dict) -> bool:
    """b0.low + 0.236*range ≤ b1.up < b0.low + 0.382*range → b1.up 落在 b0 低位区间"""
    r = b0["up"] - b0["low"]
    return b1["up"] >= b0["low"] + r * FIB_236 and b1["up"] < b0["low"] + r * FIB_382


def _is_iron_floor(k0: dict, k1: dict, tol_bps: float = 5.0) -> bool:
    avg = (float(k0["low"]) + float(k1["low"])) / 2.0
    return avg > 0 and abs(float(k0["low"]) - float(k1["low"])) / avg * 10000.0 <= tol_bps


def _is_iron_ceiling(k0: dict, k1: dict, tol_bps: float = 5.0) -> bool:
    avg = (float(k0["high"]) + float(k1["high"])) / 2.0
    return avg > 0 and abs(float(k0["high"]) - float(k1["high"])) / avg * 10000.0 <= tol_bps


def _box_has_iron_floor(bx_bars: list[dict], tol_bps: float = 5.0) -> bool:
    for i in range(len(bx_bars) - 1):
        avg = (float(bx_bars[i]["low"]) + float(bx_bars[i + 1]["low"])) / 2.0
        if avg > 0 and abs(float(bx_bars[i]["low"]) - float(bx_bars[i + 1]["low"])) / avg * 10000.0 <= tol_bps:
            return True
    return False

def _box_has_iron_ceiling(bx_bars: list[dict], tol_bps: float = 5.0) -> bool:
    for i in range(len(bx_bars) - 1):
        avg = (float(bx_bars[i]["high"]) + float(bx_bars[i + 1]["high"])) / 2.0
        if avg > 0 and abs(float(bx_bars[i]["high"]) - float(bx_bars[i + 1]["high"])) / avg * 10000.0 <= tol_bps:
            return True
    return False

def _touches_from_below(bar_high: float, fib: float, tol_bps: float = 5.0) -> bool:
    return bar_high >= fib - tol_bps / 10000.0 * fib

def _touches_from_above(bar_low: float, fib: float, tol_bps: float = 5.0) -> bool:
    return bar_low <= fib + tol_bps / 10000.0 * fib

def _scan_iron_bg_global(known: list[dict], tol_bps: float) -> tuple[str, dict | None]:
    """全局前置扫描 — 完整复刻 Rust scan_iron_background。

    从最近已知箱体往前扫，直到找到：
      rising + b1铁顶 + b2铁顶 → ("super_up", b2)
      falling + b1铁底 + b2铁底 → ("super_down", b2)
      停停停 → 跳过继续
      都没找到 → ("flat", 最近的 known)
    """
    for i in range(len(known) - 1, 1, -1):
        b0 = known[i - 2]
        b1 = known[i - 1]
        b2 = known[i]

        b1_f, b1_c = _box_has_iron_floor(b1.get("bars", []), tol_bps), _box_has_iron_ceiling(b1.get("bars", []), tol_bps)
        b2_f, b2_c = _box_has_iron_floor(b2.get("bars", []), tol_bps), _box_has_iron_ceiling(b2.get("bars", []), tol_bps)

        # 方向判定：三箱体连续方向
        rising = (b1["low"] > b0["low"] and b1["up"] > b0["up"]
                  and b2["low"] > b1["low"] and b2["up"] > b1["up"])
        falling = (b1["low"] < b0["low"] and b1["up"] < b0["up"]
                   and b2["low"] < b1["low"] and b2["up"] < b1["up"])

        flat = (b1_f and b1_c) and (b2_f and b2_c)  # 停停停

        if flat:
            continue

        if rising and b1_c and b2_c:
            return ("super_up", b2)
        if falling and b1_f and b2_f:
            return ("super_down", b2)

    return ("flat", known[-1] if known else None)


def build_btp2_boxes(bars: list[dict], tol_bps: float = 5.0) -> list[list]:
    """BTP2 rev2 四种场景判定（完整复刻 Rust btp2.rs calc_orders）。

    对齐 Rust：
      对每个 runbox，截取当时已有的 known boxes 前缀 → scan_iron_background
      得到专属 bg_kind + bg.b2，fib_base = bg.b2（scan 命中时）或 b1（fallback）

    kind: 10=一·多延续, 11=二·多衰竭, 12=三·空延续, 13=四·空衰竭
    返回格式：[ts, mon_end, up, low, kind, ext, hot, label, color]
    """
    if len(bars) < BOX_BARS * 3:
        return []

    # ---- 1. 收集已知 5m 箱体（带 bars）----
    known: list[dict] = []
    for i in range(len(bars) - 4):
        ts = int(bars[i]["ts_ms"])
        if ts % BOX_MS != 0:
            continue
        block = bars[i : i + 5]
        if any(int(b["ts_ms"]) != ts + k * BAR_MS for k, b in enumerate(block)):
            continue
        if not all(good_bar(b) for b in block):
            continue
        up = max(float(b["high"]) for b in block)
        low = min(float(b["low"]) for b in block)
        known.append({"ts": ts, "up": up, "low": low, "bars": list(block)})

    if len(known) < 3:
        return []

    known_by_ts = {bx["ts"]: bx for bx in known}

    # ---- 2. K 线索引 ----
    bar_by_ts = {int(b["ts_ms"]): b for b in bars}

    # ---- 3. 遍历每个 runbox，独立 scan ----
    btp2_boxes: list[list] = []
    for i in range(len(known) - 2):
        b0 = known[i]
        b1 = known[i + 1]
        runbox_ts = b1["ts"] + BOX_MS

        k0 = bar_by_ts.get(runbox_ts)
        k1 = bar_by_ts.get(runbox_ts + BAR_MS)
        if k0 is None or k1 is None or not good_bar(k0) or not good_bar(k1):
            continue

        rb_low = min(float(k0["low"]), float(k1["low"]))
        rb_up = max(float(k0["high"]), float(k1["high"]))

        # === 对这个 runbox：用当时已有的 known boxes 做 scan ===
        prefix = known[: i + 2]
        bg_kind, bg_b2 = _scan_iron_bg_global(prefix, tol_bps)

        # fib_base 只用于斐波那契比率计算（场景判定需要）
        if bg_b2 is not None and (bg_b2["up"] - bg_b2["low"]) > 0:
            fib_base = bg_b2
        else:
            fib_base = b1

        h = fib_base["up"] - fib_base["low"]
        fib236 = fib_base["low"] + h * FIB_236
        fib382 = fib_base["low"] + h * FIB_382
        fib500 = fib_base["low"] + h * FIB_500
        fib618 = fib_base["low"] + h * FIB_618
        fib786 = fib_base["low"] + h * FIB_786

        tol_frac = tol_bps / 10000.0

        kind = -1
        label = ""

        if bg_kind == "super_up":
            rb_down_fib50 = rb_low < fib500
            never_touch_786 = rb_up < fib786 - tol_frac * fib786
            if rb_down_fib50 or never_touch_786:
                kind = KIND_BTP2_SC2
                label = "二·多衰竭"

        if kind < 0 and bg_kind == "super_down":
            top_blocked = rb_up < fib786 - tol_frac * fib786
            going_down = float(k1["close"]) < float(k0["open"]) or rb_low < float(k0["low"])
            if top_blocked and going_down:
                kind = KIND_BTP2_SC4
                label = "四·空衰竭"

        if kind < 0:
            touch_786 = _touches_from_below(rb_up, fib786, tol_bps)
            cb_ok = rb_low >= fib500
            if touch_786 and cb_ok:
                kind = KIND_BTP2_SC1
                label = "一·多延续"

        if kind < 0:
            touch_236 = _touches_from_above(rb_low, fib236, tol_bps)
            rb_ok = rb_up <= fib500
            if touch_236 and rb_ok:
                kind = KIND_BTP2_SC3
                label = "三·空延续"

        if kind >= 0:
            # ★ 关键修复：画框用实际 5min 箱体的 up/low，而不是 fib_base 的 up/low ★
            # runbox_ts 对应的完整 5min 箱体如果存在，用它的真实数值
            actual_box = known_by_ts.get(runbox_ts)
            if actual_box is not None:
                draw_up = actual_box["up"]
                draw_low = actual_box["low"]
            else:
                # 数据覆盖不足，fallback 到 runbox 内已有的 k0/k1
                draw_up = max(rb_up, float(k0["high"]), float(k1["high"]))
                draw_low = min(rb_low, float(k0["low"]), float(k1["low"]))

            btp2_boxes.append([
                runbox_ts, runbox_ts + BOX_MS, draw_up, draw_low,
                kind, runbox_ts + BOX_MS, 1, label, KIND_COLORS[kind]
            ])

    return btp2_boxes


def build_gravity(all_bars: list[dict], start_ms: int, end_ms: int, p: dict) -> list[list]:
    """重力节点箱体 — 对齐实盘 orchestrator.rs::calc_gravity_buff 新逻辑。

    关键约束（必须 100% 对齐实盘）：
    1. 触发窗口：zone-30 (min 30-44, buff×1.5) / zone-45 (min 45-59, buff×2.0)
       — 硬编码，不吃 gravity_nodes_min 参数（老逻辑用那个，已废弃）
    2. 参考区间：**最后两根已收盘 15m K 线**（= 当前时刻往前 30 根 1m）
    3. 生效窗口：[start_of_zone, next_15m_boundary) — 持续到当前 15m K 线收盘
    4. 触发展示：窗口内 close 突破 range_high/range_low 的 1m K 线位置

    返回格式：同旧版兼容 draw loop
      [src_start, src_end, up, low, [[zone_start, trigger_ts, side, buff_mult, end_ms], ...]]
    """
    # 参考区间固定 = 最后两根已收盘 15m = 30 根 1m K 线
    REF_BARS = 30
    # 两个 zone 的起始分钟（硬编码，对齐 calc_gravity_buff）
    ZONE_STARTS = [30, 45]
    # buff 倍率
    ZONE_BUFF = {30: 1.5, 45: 2.0}

    if not p.get("gravity_enabled"):
        return []

    bar_by_ts = {int(b["ts_ms"]): b for b in all_bars}
    groups: dict[int, list] = {}  # key = 参考区间起点（15m 桶对齐）

    # 遍历所有可能触发重力的 zone
    # 遍历粒度 = 每个 zone 起始时刻
    cur_hour = start_ms - (start_ms % HOUR_MS)
    while cur_hour < end_ms + HOUR_MS:
        for zone_min in ZONE_STARTS:
            zone_start = cur_hour + zone_min * BAR_MS
            if zone_start >= end_ms:
                break
            # 下一个整点结束 zone
            zone_hour_end = cur_hour + HOUR_MS
            # zone 内生效到哪个 15m 边界？对齐 calc_gravity_buff 的 end_ms 逻辑
            # end_ms = min(next_15m_boundary_of_zone_start, zone_hour_end)
            next_15m = ((zone_start // TF15_MS) + 1) * TF15_MS
            # 如果 zone 起始本身就在 15m 边界（比如 min 30 就是 30min = 15m 边界），
            # 那生效窗口就是 zone_start → next_15m
            effective_end = min(next_15m, zone_hour_end)

            # zone 内所有 bar（从 zone_start 到 effective_end，不含 end）
            zone_bars = [
                b for b in all_bars
                if zone_start <= int(b["ts_ms"]) < effective_end
            ]
            if not zone_bars:
                continue

            # 找"参考区间"：zone_start 时刻往前数 30 根已收盘 1m
            # calc_gravity_buff 里是 candles[len-30:]，即最后两根已收盘 15m
            # 所以参考区间 = zone_start 往前 30*60s = 30 根已收盘 1m
            # 但 zone_start 本身是整点或半点，那之前正好是 2 根完整 15m
            ref_start = zone_start - REF_BARS * BAR_MS  # zone_start - 30min
            ref_end = zone_start  # 已收盘，不含 zone_start 那根（还没收盘）
            ref_bars = [
                b for b in all_bars
                if ref_start <= int(b["ts_ms"]) < ref_end
            ]
            # 必须正好 30 根，全 good（这也是 Rust block_candles 的校验）
            if len(ref_bars) != REF_BARS or not all(good_bar(b) for b in ref_bars):
                continue

            up = max(float(b["high"]) for b in ref_bars)
            low = min(float(b["low"]) for b in ref_bars)
            if not (up > low):
                continue

            # 扫描 zone 内每根 bar，看 close 是否突破区间
            trigger_ts, trigger_side = 0, 0
            for bar in zone_bars:
                if not good_bar(bar):
                    trigger_ts, trigger_side = 0, 0
                    break
                close = float(bar["close"])
                # Rust calc_gravity_buff 用 last().close 和 high_max/low_min 比
                # 所以突破判定是 close > high 或 close < low（不是 high > high_max）
                long_hit = close > up
                short_hit = close < low
                # 双向同时突破 → 放弃（和 gravity_signal 一致）
                if long_hit and short_hit:
                    trigger_ts, trigger_side = 0, 0
                    break
                if long_hit:
                    trigger_ts, trigger_side = int(bar["ts_ms"]), 1
                    break
                if short_hit:
                    trigger_ts, trigger_side = int(bar["ts_ms"]), -1
                    break

            # 按参考区间起点分桶（同一 15m 桶的 zone 合并成一个组）
            t15_key = (ref_start // TF15_MS) * TF15_MS
            group = groups.get(t15_key)
            if group is None:
                groups[t15_key] = [ref_start, ref_end, up, low,
                                   [[zone_start, trigger_ts, trigger_side,
                                     ZONE_BUFF[zone_min], effective_end]]]
            else:
                # up/low 可能已存在，更新为合并值（多个 zone 共享同一参考区间）
                group[2] = max(group[2], up)
                group[3] = min(group[3], low)
                group[4].append([zone_start, trigger_ts, trigger_side,
                                 ZONE_BUFF[zone_min], effective_end])

        cur_hour += HOUR_MS

    # ★ 关键修复：只保留至少有一个 zone 实际触发的 group；没触发就不画
    triggered = [g for g in groups.values() if any(z[1] != 0 for z in g[4])]
    return sorted(triggered, key=lambda g: g[0])


def aggregate(bars: list[dict], tf_ms: int) -> list[list]:
    rows: list[list] = []
    cur: list | None = None
    for bar in bars:
        ts = int(bar["ts_ms"])
        key = (ts // tf_ms) * tf_ms
        o = float(bar["open"])
        h = float(bar["high"])
        low = float(bar["low"])
        c = float(bar["close"])
        v = float(bar.get("volume") or 0.0)
        if cur is None or cur[0] != key:
            if cur is not None:
                rows.append(cur)
            cur = [key, o, h, low, c, v]
        else:
            cur[2] = max(cur[2], h)
            cur[3] = min(cur[3], low)
            cur[4] = c
            cur[5] += v
    if cur is not None:
        rows.append(cur)
    return rows


def build_symbol_data(
    symbol: str,
    raw_bars: list[dict],
    fills: list[dict],
    start_ms: int,
    end_ms: int,
    params: dict,
) -> dict:
    all_bars = [b for b in raw_bars if int(b["ts_ms"]) <= end_ms]
    all_bars.sort(key=lambda b: int(b["ts_ms"]))
    all_closes = [float(b["close"]) for b in all_bars]
    index_by_ts = {int(b["ts_ms"]): i for i, b in enumerate(all_bars)}
    bars = [b for b in all_bars if int(b["ts_ms"]) >= start_ms]

    sym_fills = sorted(
        [f for f in fills if f.get("symbol") == symbol],
        key=lambda f: int(f["ts_ms"]),
    )
    entry_fills = [f for f in sym_fills if not f.get("reduce_only")]
    boxes = build_boxes(bars, params, entry_fills)
    # BTP2 候选箱体（Python 侧独立实现，用于可视化核对趋势判定）
    try:
        btp2_boxes = build_btp2_boxes(bars)
        boxes.extend(btp2_boxes)
    except Exception:
        pass

    def entry_kind(ts: int) -> int:
        best = None
        for bx in boxes:
            box_end = bx[0] + BOX_MS
            if box_end <= ts <= box_end + 7 * BAR_MS:
                if best is None or bx[0] > best[0]:
                    best = bx
        return int(best[4]) if best is not None else KIND_NONE

    links = []
    close_net: dict[int, float] = {}
    opened = None
    for f in sym_fills:
        if not f.get("reduce_only"):
            opened = f
        elif opened is not None:
            net = (
                float(f.get("pnl") or 0.0)
                - float(opened.get("fee") or 0.0)
                - float(f.get("fee") or 0.0)
            )
            links.append(
                [
                    int(opened["ts_ms"]),
                    int(f["ts_ms"]),
                    float(opened.get("price") or 0.0),
                    net,
                ]
            )
            close_net[int(f["ts_ms"])] = net
            opened = None
    # 未平仓也画一条真实委托价横线，终点取图表最后一根。
    if opened is not None:
        end_ts = int(bars[-1]["ts_ms"]) if bars else int(opened["ts_ms"])
        links.append(
            [
                int(opened["ts_ms"]),
                end_ts,
                float(opened.get("price") or 0.0),
                0.0,
            ]
        )

    fill_rows = []
    for f in sym_fills:
        is_open = not f.get("reduce_only")
        raw_ts = int(f["ts_ms"])
        # 开仓标记用入场 K 线开盘时刻，避免报告视觉上晚 1 分钟。
        ts = int(f.get("opened_ms") or raw_ts) if is_open else raw_ts
        size = float(f.get("size") or 0.0)
        price = float(f.get("price") or 0.0)
        lev = float(f.get("leverage") or 100.0)
        notional = size * price
        margin = notional / lev if lev > 0 else 0
        signals = str(f.get("signals") or "")
        fill_rows.append(
            [
                ts,
                str(f.get("side") or ""),
                1 if is_open else 0,
                price,
                float(f.get("pnl") or 0.0),
                str(f.get("reason") or ""),
                entry_kind(raw_ts) if is_open else -1,
                close_net.get(raw_ts, 0.0) if not is_open else 0.0,
                size,       # [8] 合约张数/币数量
                notional,   # [9] 名义金额 USDT
                margin,     # [10] 保证金 USDT
                signals,    # [11] 来源 "btp1" / "btp2" / "btp2+btp1"
            ]
        )

    rsi_periods = params.get("rsi_periods") or [6, 12, 24]
    rsi_periods = (list(rsi_periods) + [14, 14, 14])[:3]
    kdj_n = int(params.get("kdj_n", 9))
    kdj_k = int(params.get("kdj_k_smooth", 3))
    kdj_d = int(params.get("kdj_d_smooth", 3))
    indicators = []
    for bar in bars:
        idx = index_by_ts[int(bar["ts_ms"])]
        rsi6 = rsi_at(all_closes, idx, int(rsi_periods[0]))
        rsi12 = rsi_at(all_closes, idx, int(rsi_periods[1]))
        rsi24 = rsi_at(all_closes, idx, int(rsi_periods[2]))
        kdj = kdj_at(all_bars, idx, kdj_n, kdj_k, kdj_d)
        if rsi6 is None or rsi12 is None or rsi24 is None or kdj is None:
            indicators.append([int(bar["ts_ms"]), None, None, None, None, None, None])
        else:
            indicators.append(
                [
                    int(bar["ts_ms"]),
                    rsi6,
                    rsi12,
                    rsi24,
                    kdj[0],
                    kdj[1],
                    kdj[2],
                ]
            )

    first_fill = min((int(f["ts_ms"]) for f in sym_fills), default=None)
    return {
        "bars": [
            [
                int(b["ts_ms"]),
                float(b["open"]),
                float(b["high"]),
                float(b["low"]),
                float(b["close"]),
                float(b.get("volume") or 0.0),
            ]
            for b in bars
        ],
        "bars5": aggregate(bars, BOX_MS),
        "bars15": aggregate(bars, TF15_MS),
        "boxes": boxes,
        "gravity": build_gravity(all_bars, start_ms, end_ms, params),
        "fills": fill_rows,
        "links": links,
        "ind": indicators,
        "start": int(bars[0]["ts_ms"]) if bars else start_ms,
        "end": int(bars[-1]["ts_ms"]) if bars else end_ms,
        "first": first_fill or (int(bars[0]["ts_ms"]) if bars else start_ms),
    }


def equity_svg(result: dict) -> str:
    """顶部权益曲线：面积图 + 起始权益基线 + 高/低/起/终标注。"""
    curve = [(int(ts), float(eq)) for ts, eq in result.get("equity_curve") or []]
    if len(curve) < 2:
        return "<p class='note'>权益曲线数据不足。</p>"
    width, height = 1180, 236
    left, top, right, bottom = 86, 18, 118, 30
    ts0, ts1 = curve[0][0], curve[-1][0]
    start_balance = float(result.get("starting_balance_usdt") or curve[0][1])
    values = [eq for _, eq in curve] + [start_balance]
    lo, hi = min(values), max(values)
    pad = (hi - lo) * 0.10 or max(abs(hi) * 0.0005, 1.0)
    lo -= pad
    hi += pad
    plot_w = width - left - right
    plot_h = height - top - bottom

    def x_of(ts: int) -> float:
        return left + (ts - ts0) / max(1.0, ts1 - ts0) * plot_w

    def y_of(val: float) -> float:
        return top + (hi - val) / max(1e-12, hi - lo) * plot_h

    pts = [(x_of(ts), y_of(eq)) for ts, eq in curve]
    line_d = "M" + " L".join(f"{px:.2f},{py:.2f}" for px, py in pts)
    area_d = (
        line_d
        + f" L{pts[-1][0]:.2f},{top + plot_h:.2f} L{pts[0][0]:.2f},{top + plot_h:.2f} Z"
    )
    base_y = y_of(start_balance)
    change = curve[-1][1] - start_balance
    change_pct = change / start_balance * 100.0 if start_balance else 0.0
    change_color = "#15803d" if change >= 0 else "#b91c1c"

    grid = []
    for g in range(5):
        val = hi - (hi - lo) * g / 4
        yy = y_of(val)
        grid.append(
            f"<line x1='{left}' x2='{left + plot_w}' y1='{yy:.2f}' y2='{yy:.2f}' stroke='#eef2f7'/>"
        )
        grid.append(
            f"<text x='{left - 8}' y='{yy + 4:.2f}' text-anchor='end' font-size='10' fill='#94a3b8'>{val:,.2f}</text>"
        )

    peak_idx = max(range(len(curve)), key=lambda i: curve[i][1])
    trough_idx = min(range(len(curve)), key=lambda i: curve[i][1])
    return f"""
<svg viewBox="0 0 {width} {height}" class="chart" role="img" aria-label="权益曲线">
  {''.join(grid)}
  <rect x="{left}" y="{top}" width="{plot_w}" height="{plot_h}" fill="#f8fafc" fill-opacity="0.55"/>
  <path d="{area_d}" fill="url(#eqfill)" stroke="none"/>
  <path d="{line_d}" fill="none" stroke="#2563eb" stroke-width="1.8"/>
  <line x1="{left}" x2="{left + plot_w}" y1="{base_y:.2f}" y2="{base_y:.2f}"
        stroke="#94a3b8" stroke-dasharray="5 5"/>
  <text x="{left + 4}" y="{base_y - 4:.2f}" font-size="10" fill="#64748b">起始 {start_balance:,.2f}</text>
  <circle cx="{pts[peak_idx][0]:.2f}" cy="{pts[peak_idx][1]:.2f}" r="3" fill="#16a34a"/>
  <text x="{pts[peak_idx][0]:.2f}" y="{pts[peak_idx][1] - 6:.2f}" text-anchor="middle" font-size="10"
        fill="#15803d">高 {curve[peak_idx][1]:,.2f}</text>
  <circle cx="{pts[trough_idx][0]:.2f}" cy="{pts[trough_idx][1]:.2f}" r="3" fill="#dc2626"/>
  <text x="{pts[trough_idx][0]:.2f}" y="{pts[trough_idx][1] + 13:.2f}" text-anchor="middle" font-size="10"
        fill="#b91c1c">低 {curve[trough_idx][1]:,.2f}</text>
  <text x="{left}" y="{height - 10}" font-size="10" fill="#94a3b8">{ts_to_str(ts0)}</text>
  <text x="{left + plot_w}" y="{height - 10}" text-anchor="end" font-size="10" fill="#94a3b8">{ts_to_str(ts1)}</text>
  <text x="{left + plot_w}" y="{top + 4}" text-anchor="end" font-size="11" font-weight="600"
        fill="{change_color}">{'▲' if change >= 0 else '▼'} {change:+,.2f} USDT ({change_pct:+.2f}%)</text>
  <defs>
    <linearGradient id="eqfill" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#2563eb" stop-opacity="0.22"/>
      <stop offset="100%" stop-color="#2563eb" stop-opacity="0.02"/>
    </linearGradient>
  </defs>
</svg>"""


HTML_TEMPLATE = r"""<!doctype html><html lang='zh'><head><meta charset='utf-8'>
<title>BTP1 回测 · 箱体分类 + 重力箱体 + RSI/KDJ</title>
<style>
:root{color-scheme:light}
body{margin:0;padding:20px;background:#f8fafc;color:#0f172a;font-family:-apple-system,'Segoe UI','Microsoft YaHei',sans-serif}
h1{font-size:20px;margin:0 0 4px}.sub{color:#64748b;font-size:13px;margin-bottom:12px}
.stats{display:grid;grid-template-columns:repeat(auto-fit,minmax(160px,1fr));gap:9px;margin-bottom:12px}
.stat{background:#fff;border:1px solid #e2e8f0;border-radius:9px;padding:9px 12px;display:flex;flex-direction:column;gap:2px}
.stat span{color:#64748b;font-size:12px}.stat strong{font-size:15px}.pos{color:#15803d}.neg{color:#b91c1c}
.panel{background:#fff;border:1px solid #e2e8f0;border-radius:10px;padding:12px 15px;margin-bottom:14px}
.head{display:flex;align-items:baseline;gap:14px;flex-wrap:wrap}.head h2{font-size:16px;margin:0}
.stat-line{font-size:12px;color:#475569}
.controls{display:flex;gap:5px;align-items:center;flex-wrap:wrap;margin:7px 0 0}
.controls button{font-size:12px;padding:3px 9px;border:1px solid #cbd5e1;background:#fff;border-radius:6px;cursor:pointer;color:#334155}
.controls button:hover{background:#f1f5f9}.controls button.on{background:#2563eb;border-color:#2563eb;color:#fff}
.controls .lbl{font-size:11px;color:#94a3b8;margin:0 2px 0 6px}
.controls .sep{width:6px}
.range{font-size:12px;color:#64748b;margin-left:6px;font-variant-numeric:tabular-nums}
.chip{display:inline-flex;align-items:center;gap:4px;font-size:11px;padding:2px 8px;border:1px solid #cbd5e1;border-radius:999px;cursor:pointer;color:#94a3b8;background:#fff;opacity:.55}
.chip.on{color:#334155;opacity:1;background:#f8fafc}
.chip i{width:9px;height:9px;border-radius:2px;display:inline-block}
.parent-cb{display:inline-flex;align-items:center;gap:4px;font-size:11px;color:#334155;cursor:pointer;user-select:none;padding:2px 8px;border:1px solid #cbd5e1;border-radius:6px;background:#fff;gap:5px;margin-right:4px}
.parent-cb input{margin:0;accent-color:#0ea5e9}
.parent-cb b{font-weight:600;color:#0ea5e9}
.tip{font-size:12px;color:#334155;background:#f8fafc;border:1px solid #e2e8f0;border-radius:6px;padding:5px 8px;margin:6px 0;font-variant-numeric:tabular-nums;min-height:18px}
.legend{display:flex;gap:14px;flex-wrap:wrap;align-items:center;font-size:12px;color:#475569;background:#fff;border:1px solid #e2e8f0;border-radius:8px;padding:8px 12px;margin-bottom:12px}
.legend b{color:#334155}.legend i{display:inline-block;margin-right:4px;vertical-align:middle}
.legend .sq{width:12px;height:8px;border:1px dashed}
.legend .tri{width:0;height:0;border-left:5px solid transparent;border-right:5px solid transparent;border-bottom:9px solid #0ea5e9}
.legend .dot{width:9px;height:9px;border-radius:50%}
svg.chart{width:100%;height:auto;display:block;min-width:900px;cursor:crosshair;touch-action:none;margin-top:4px}
table{border-collapse:collapse;width:100%;font-size:12px;margin-top:8px;white-space:nowrap}
th,td{border-bottom:1px solid #eef2f7;padding:5px 8px;text-align:right}th{color:#64748b;background:#f8fafc}
td:first-child{text-align:left}
.note{font-size:11px;color:#64748b;margin-top:8px}
.muted{color:#cbd5e1!important;font-style:italic}
</style></head><body>
<h1>BTP1 回测 · __TITLE__</h1>
<div class='sub'>__SUBTITLE__</div>
<div class='stats'>__STATS__</div>
<section class='panel'><div class='head'><h2>权益曲线</h2><span class='stat-line'>逐根 1m 结算（含未实现盈亏）· 虚线=起始权益</span></div>__EQUITY__</section>
<div class='legend'>
  <b>5m 箱体</b>
  <span><i class='sq' style='border-color:#0ea5e9;background:rgba(14,165,233,.08)'></i>严格突破（BTP1）</span>
  <span><i class='sq' style='border-color:#f59e0b;background:rgba(245,158,11,.08)'></i>近突破（BTP1）</span>
  <span><i class='sq' style='border-color:#0d9488;background:rgba(13,148,136,.08)'></i>末根破沿（BTP1）</span>
  <span><i class='sq' style='border-color:#94a3b8;background:rgba(148,163,184,.06)'></i>无信号（底层永远显示）</span>
  <span><i class='sq' style='border-color:#22c55e;background:rgba(34,197,94,.10)'></i>BTP2·一·多延续（触 fib78.6% + 回调守 50~61.8）</span>
  <span><i class='sq' style='border-color:#e11d48;background:rgba(225,29,72,.10)'></i>BTP2·二·多衰竭（前置涨停停 + fib50 破 或 未触 fib78.6）</span>
  <span><i class='sq' style='border-color:#64748b;background:rgba(100,116,139,.10)'></i>BTP2·三·空延续（触 fib23.6% + 反弹守 38.2~50）</span>
  <span><i class='sq' style='border-color:#0891b2;background:rgba(8,145,178,.10)'></i>BTP2·四·空衰竭（前置跌停停 + fib78.6 未突破）</span>
  <b>重力节点</b>
  <span><i class='sq' style='border-color:#db2777;background:rgba(219,39,119,.06)'></i>前两根已收盘 15m 合并大箱体</span>
  <b>标记</b>
  <span><i class='tri'></i>开仓（按箱体类型着色）</span>
  <span><i class='sq' style='border-color:#16a34a;border-style:dashed'></i>开仓委托价（多绿/空红虚线）</span>
  <span><i class='sq' style='border-color:#f97316;border-style:dashed'></i>预设止损/止盈（橙虚线）</span>
  <span><i class='sq' style='border-color:#2563eb;border-style:solid'></i>决策修正离场线（彩色实线）</span>
  <span><i class='dot' style='background:#16a34a'></i>止盈</span>
  <span><i class='dot' style='background:#dc2626'></i>止损</span>
  <span><i class='dot' style='background:#2563eb'></i>保本</span>
  <span><i class='dot' style='background:#f59e0b'></i>指标离场</span>
  <span><i class='dot' style='background:#7c3aed'></i>Runner 极值</span>
  <span><i class='dot' style='background:#92400e'></i>Runner 停滞</span>
</div>
__PANELS__
<section class='panel'><div class='head'><h2>平仓原因汇总</h2><span class='stat-line'>净盈亏 = 毛盈亏 − 开/平手续费</span></div>__REASON_TABLE__</section>
<section class='panel'><div class='head'><h2>规则触发汇总</h2></div>__SUMMARY_TABLE__</section>
<section class='panel'><div class='head'><h2>小时胜率分布</h2><span class='stat-line'>按平仓成交时刻的本地小时分桶，净盈亏 = 毛盈亏 − 平仓手续费</span></div>__HOUR_TABLE__</section>
<div class='note'>5m 箱体=5 根已收盘 1m；严格/近突破/末根破沿按 Rust btp1 同口径分类，开仓箱体加粗。BTP2 四种入场场景（多延续/空衰减/空延续/多衰减）按 Rust btp2.detect_entry 同口径判定（runbox 只用 k0/k1，不泄露 future data）。5m 底层箱体永远显示，不受策略开关影响。重力节点大箱体=节点前两根已收盘 15m 的合并上下沿。RSI(6/12/24)/KDJ(9,3,3) 为 1m 决策口径（120 根预热）。平仓圆点旁数字 = 该笔净盈亏（毛盈亏 − 开/平手续费），绿盈红亏。开仓价线=多绿/空红虚线；橙虚线=开仓时预设的初始止损与 1.5R 止盈；因保本/指标/RSI/Runner/时间止损等决策修正后，用对应颜色实线标出实际离场线。悬停可看 OHLC 与振幅。滚轮缩放、拖拽平移、周期按钮切换 1m/5m/15m、窗口按钮切换时间跨度。</div>
<script>
const DATA=__DATA__;
const STATE={};
const TF={'1m':60000,'5m':300000,'15m':900000};
const KIND_NONE=3;
const KIND_COLORS=['#0ea5e9','#f59e0b','','#94a3b8','#0d9488','','','','','',
  '#22c55e','#e11d48','#64748b','#0891b2'];
const KIND_CN=['严格突破','近突破','','无信号','末根破沿','','','','','',
  '一·多延续','二·多衰竭','三·空延续','四·空衰竭'];
const EXIT_COLORS={btp1_tp:'#16a34a',btp1_sl:'#dc2626',btp1_sl_be:'#2563eb',btp1_be_exit:'#7c3aed',
  btp1_indicator_exit:'#f59e0b',btp1_runner_extreme_exit:'#7c3aed',btp1_runner_stall_exit:'#92400e',btp1_reversal_exit:'#0891b2',hard_stop_loss:'#111827'};
const L=78, PW=1094, TOP=28, PH=246, VB=282, VH=30, RTOP=338, RH=62, KTOP=428, KH=62, W=1180, H=510;
const VBOT=KTOP+KH;
function fmtTime(t){const d=new Date(t);return String(d.getHours()).padStart(2,'0')+':'+String(d.getMinutes()).padStart(2,'0')}
function fmtP(p){return p>=100?p.toFixed(2):p>=1?p.toFixed(2):p.toFixed(5)}
function lowerBound(bars,t){let lo=0,hi=bars.length;while(lo<hi){const m=(lo+hi)>>1;if(bars[m][0]<t)lo=m+1;else hi=m}return lo}
function barsFor(d,sym){const tf=STATE[sym].tf;return tf==='1m'?d.bars:tf==='5m'?d.bars5:d.bars15}
function clampWin(sym){
  const d=DATA[sym],s=STATE[sym],full=Math.max(60000,d.end-d.start);
  s.winMs=Math.max(10*60000,Math.min(full,s.winMs));
  let ws=s.center-s.winMs/2;
  ws=Math.max(d.start,Math.min(d.end-s.winMs,ws));
  s.center=ws+s.winMs/2;return ws;
}
function line(parts,x1,y1,x2,y2,stroke,w,dash,op){parts.push('<line x1="'+x1+'" x2="'+x2+'" y1="'+y1+'" y2="'+y2+'" stroke="'+stroke+'" stroke-width="'+(w||1)+'"'+(dash?' stroke-dasharray="'+dash+'"':'')+' opacity="'+(op==null?1:op)+'"/>')}
function text(parts,x,y,s,anchor,fill,size,weight){parts.push('<text x="'+x+'" y="'+y+'" text-anchor="'+(anchor||'middle')+'" font-size="'+(size||10)+'" fill="'+(fill||'#94a3b8')+'"'+(weight?' font-weight="'+weight+'"':'')+'>'+s+'</text>')}
function presetFor(d,entryTs,side,entryPx,reason){
  let best=null;
  for(const bx of d.boxes){if(bx[1]<=entryTs&&entryTs<=bx[1]+7*60000){if(!best||bx[0]>best[0])best=bx}}
  if(!best)return null;
  let bi=-1;
  if(reason==='btp1_touch_entry'){
    // 两触入场：K 线本身不是收盘突破，止损取入场前一根的 low/high。
    bi=lowerBound(d.bars,entryTs)-1;
  }else{
    for(let i=lowerBound(d.bars,best[1]);i<d.bars.length&&d.bars[i][0]<=entryTs;i++){
      const c=d.bars[i][4];
      if((side==='long'&&c>best[2])||(side==='short'&&c<best[3])){bi=i;break}
    }
  }
  if(bi<0||bi>=d.bars.length)return null;
  let stop=side==='long'?d.bars[bi][3]:d.bars[bi][2];
  if((side==='long'&&entryPx<=stop)||(side==='short'&&entryPx>=stop)){if(bi>0)stop=side==='long'?d.bars[bi-1][3]:d.bars[bi-1][2]}
  const r=Math.abs(entryPx-stop);if(!(r>0))return null;
  return {stop:stop,tp:side==='long'?entryPx+1.5*r:entryPx-1.5*r,boxStart:best[0]};
}
function beTriggerTs(d,entryTs,closeTs,side,entryPx,r){
  const i0=lowerBound(d.bars,entryTs),i1=lowerBound(d.bars,closeTs);
  for(let i=i0;i<i1;i++){if(side==='long'?d.bars[i][2]>=entryPx+1.2*r:d.bars[i][3]<=entryPx-1.2*r)return d.bars[i][0]}
  return null;
}
function modStartTs(d,closeTs){
  const ci=Math.max(0,Math.min(lowerBound(d.bars,closeTs)-1,d.bars.length-1));
  return d.bars[Math.max(0,ci-2)][0];
}
function render(sym){
  const d=DATA[sym],s=STATE[sym],tfMs=TF[s.tf],bars=barsFor(d,sym);
  const ws0=clampWin(sym),we0=ws0+s.winMs;
  s.ws0=ws0;s.we0=we0;
  const i0=lowerBound(bars,ws0),i1=lowerBound(bars,we0),vis=bars.slice(i0,i1);
  const svg=document.getElementById('svg-'+sym);
  document.getElementById('lab-'+sym).textContent=fmtTime(ws0)+' ~ '+fmtTime(we0)+' · '+vis.length+' 根 '+s.tf;
  if(!vis.length){svg.innerHTML='';return}
  let lo=Infinity,hi=-Infinity,vmax=0;
  for(const b of vis){lo=Math.min(lo,b[3]);hi=Math.max(hi,b[2]);vmax=Math.max(vmax,b[5])}
  for(const f of d.fills){if(f[0]>=ws0&&f[0]<we0){lo=Math.min(lo,f[3]);hi=Math.max(hi,f[3])}}
  for(const bx of d.boxes){if(!s.show[bx[4]])continue;if(bx[1]<ws0||bx[0]>=we0)continue;lo=Math.min(lo,bx[3]);hi=Math.max(hi,bx[2])}
  if(s.grav){for(const g of d.gravity){if(g[1]<ws0||g[0]>=we0)continue;lo=Math.min(lo,g[3]);hi=Math.max(hi,g[2])}}
  const pad=(hi-lo)*0.04||hi*0.001;lo-=pad;hi+=pad;
  const y=p=>TOP+(hi-p)/(hi-lo)*PH;
  const yr=v=>RTOP+(100-Math.max(0,Math.min(100,v)))/100*RH;
  const yk=v=>KTOP+(100-Math.max(0,Math.min(100,v)))/100*KH;
  const tx=t=>L+(t-ws0)/(we0-ws0)*PW;
  const bw=Math.max(1.2,PW*(tfMs/s.winMs)*0.66);
  let parts=[];
  for(let g=0;g<5;g++){const p=hi-(hi-lo)*g/4,yy=y(p);
    line(parts,L,yy,L+PW,yy,'#eef2f7');text(parts,L-8,yy+4,fmtP(p),'end')}
  for(let g=0;g<=6;g++){const t=ws0+(we0-ws0)*g/6,xx=L+PW*g/6;
    text(parts,xx,H-6,fmtTime(t))}
  line(parts,L,VB,L+PW,VB,'#e2e8f0');
  line(parts,L,RTOP,L+PW,RTOP,'#e2e8f0');
  line(parts,L,KTOP,L+PW,KTOP,'#e2e8f0');
  // 重力节点 zone 窗口（只画 zone 生效窗口背景条 + 触发箭头，不画参考区间大矩形）
  // 对齐实盘 calc_gravity_buff：zone-30 (min30-44,buff×1.5) / zone-45 (min45-59,buff×2.0)
  // 用户明确要求："重力区间是要触发后到结束的区域"，只画 zone 窗口
  if(s.grav){
    for(const g of d.gravity){
      const up=g[2],low=g[3],nodes=g[4];
      for(const n of nodes){
        // n = [zone_start, trigger_ts, side, buff_mult, effective_end]
        const zs=n[0],trig=n[1],side=n[2],buff=n[3],endMs=n[4];
        if(zs<ws0||endMs>=we0)continue;
        const ax1=tx(zs),ax2=tx(endMs);
        // zone 生效窗口背景条（淡粉色，全高）
        if(ax2>ax1)parts.push('<rect x="'+ax1+'" y="'+TOP+'" width="'+Math.max(1,ax2-ax1)+'" height="'+PH+'" fill="#db2777" fill-opacity="0.05"/>');
        // zone 起始竖线
        line(parts,tx(zs),y(up)-3,tx(zs),y(low)+3,'#db2777',1,'2 3',0.45);
        // zone 标签（buff 倍率，画在 zone 窗口顶部左侧）
        text(parts,tx(zs)+4,y(TOP)+12,'×'+buff,'start','#db2777',9,'600');
        // zone 结束竖线
        line(parts,tx(endMs),y(up)-3,tx(endMs),y(low)+3,'#db2777',1,'2 3',0.3);
        if(trig&&trig>=ws0&&trig<we0){
          const xc=tx(trig+30000);
          const tip='重力 zone '+fmtTime(zs)+'→'+fmtTime(endMs)+' · buff×'+buff+' · '+(side>0?'向上':'向下')+'突破 '+fmtTime(trig);
          if(side>0){parts.push('<g><title>'+tip+'</title><polygon points="'+xc+','+(y(up)-13)+' '+(xc-5)+','+(y(up)-4)+' '+(xc+5)+','+(y(up)-4)+'" fill="#db2777"/></g>')}
          else{parts.push('<g><title>'+tip+'</title><polygon points="'+xc+','+(y(low)+13)+' '+(xc-5)+','+(y(low)+4)+' '+(xc+5)+','+(y(low)+4)+'" fill="#db2777"/></g>')}
        }
      }
    }
  }
  // ====== 第 0 层：5m 箱体底层（所有完整 5m 对齐箱体，永远画，灰色细边框 fill none，不受任何策略开关影响）======
  // 只遍历底层条目（kind=KIND_NONE），避免叠加标记条目重复画边框
  for(const bx of d.boxes){
    const bs=bx[0],be=bx[1],up=bx[2],low=bx[3],kind=bx[4];
    if(kind!==KIND_NONE)continue;
    if(be<ws0||bs>=we0)continue;
    const x1=tx(bs),x2=tx(be);
    parts.push('<rect x="'+x1+'" y="'+y(up)+'" width="'+Math.max(1,x2-x1)+'" height="'+Math.max(1,y(low)-y(up))+'" fill="none" stroke="#94a3b8" stroke-opacity="0.45" stroke-dasharray="3 3" stroke-width="0.75"/>');
  }

  // ====== 第 0.5 层：斐波那契工具层（勾了 s.fib 就画，基于底层所有 5m 箱体的 up/low，独立于策略开关）======
  const FIB_RATIOS=[0.236,0.382,0.5,0.618,0.786];
  const FIB_COLORS=['#94a3b8','#64748b','#475569','#334155','#94a3b8'];
  if(s.fib){
    for(const bx of d.boxes){
      // 取底层 5m 箱体（我们用 ts+be 匹配，或直接遍历所有条目——因为斐波那契是工具，应该基于所有完整箱体）
      // 简化：遍历 boxes 里的条目，只画一次（底层那 292 个条目）
      const bs=bx[0],be=bx[1],up=bx[2],low=bx[3],kind=bx[4];
      // 只在底层条目上画（避免叠加层重复画）——底层条目的 kind=KIND_NONE
      if(kind!==KIND_NONE)continue;
      if(be<ws0||bs>=we0)continue;
      const xF1=Math.max(L,tx(bs)),xF2=Math.min(L+PW,tx(be));
      if(xF2<=xF1)continue;
      for(let fi=0;fi<FIB_RATIOS.length;fi++){
        const r=FIB_RATIOS[fi],fy=low+(up-low)*r;
        if(fy<=low||fy>=up)continue;
        const fyPix=y(fy);
        if(fyPix<TOP+4||fyPix>VB-4)continue;
        line(parts,xF1,fyPix,xF2,fyPix,FIB_COLORS[fi],0.9,'2 4',0.55);
        if(xF2-xF1>60){text(parts,xF2-2,fyPix-2,(r*100).toFixed(1)+'%','end','#94a3b8',8)}
      }
    }
  }

  // ====== 第 1 层：策略叠加标记 ======
  for(const bx of d.boxes){
    const [bs,be,up,low,kind,ext,hot,lab,dcol]=bx;
    // 底层条目 (kind=KIND_NONE) 跳过；这里只处理叠加标记（BTP1 kind 0/1/3/4 + BTP2 kind 10-13）
    if(kind===KIND_NONE)continue;
    // 过滤：BTP1 开关 + 子 chip（含 kind=3 "无信号"）、BTP2 开关 + 子 chip
    if(!((kind===0||kind===1||kind===3||kind===4) && s.btp1 && s.show[kind]
      || (kind>=10&&kind<=13) && s.btp2 && s.show[kind]))continue;
    if(be<ws0||bs>=we0)continue;
    const col=KIND_COLORS[kind],x1=tx(bs),x2=tx(be);
    const label=lab||KIND_CN[kind],dc=dcol||col;
    const amp=up-low;
    const ampPct=(low>0?amp/low*100:0);
    const isBtp2=kind>=10;
    const isNone=kind===KIND_NONE;
    const op=hot?0.95:(isBtp2?0.8:0.7),w=hot?1.8:(isBtp2?1.4:1.2);
    const fillOp=hot?0.14:(isBtp2?0.10:0.06);
    parts.push('<rect x="'+x1+'" y="'+y(up)+'" width="'+Math.max(1,x2-x1)+'" height="'+Math.max(1,y(low)-y(up))+'" fill="'+col+'" fill-opacity="'+fillOp+'" stroke="'+col+'" stroke-opacity="'+op+'" stroke-dasharray="3 3" stroke-width="'+w+'"/>');
    const xAmp=x2+4,yAmp=y(up)-3;
    if(xAmp+80<L+PW){
      const ampTxt='h='+amp.toFixed(2)+' ('+ampPct.toFixed(2)+'%)';
      parts.push('<text x="'+xAmp+'" y="'+yAmp+'" font-size="8.5" font-weight="600" fill="'+col+'" opacity="'+Math.max(0.55,op)+'" stroke="#fff" stroke-width="2" paint-order="stroke">'+ampTxt+'</text>');
    }
    const ym=(y(up)+y(low))/2;
    if(x2-x1>44){
      const shortLab=label.indexOf(' → ')>=0?label.split(' → ')[1]:label;
      if(x2-x1>shortLab.length*9.5){
        parts.push('<text x="'+((x1+x2)/2)+'" y="'+(ym+3)+'" text-anchor="middle" font-size="9" font-weight="600" fill="'+dc+'" stroke="#fff" stroke-width="2.4" paint-order="stroke">'+shortLab+'</text>');
      }
    }
  }
  for(const lk of d.links){
    const ot=lk[0],ct=lk[1],pr=lk[2];
    if(ct<ws0||ot>=we0)continue;
    const cf0=d.fills.find(f=>f[0]===ct&&f[2]===0);
    // 开仓 fill 的时间戳可能是该根开盘，链接里存的是成交时刻，允许 1 根内的偏移。
    const of0=d.fills.find(f=>f[2]===1&&f[0]<=ot&&ot-f[0]<=180000&&Math.abs(f[3]-pr)<1e-6);
    const side=cf0?cf0[1]:(of0?of0[1]:'long'),ecol=side==='long'?'#16a34a':'#dc2626';
    const ef=of0;
    const startTs=ef?ef[0]:ot;
    parts.push('<g><title>'+fmtTime(startTs)+' 开仓委托价 '+fmtP(pr)+' · '+(side==='long'?'多':'空')+'</title><line x1="'+tx(startTs)+'" x2="'+tx(ct)+'" y1="'+y(pr)+'" y2="'+y(pr)+'" stroke="'+ecol+'" stroke-width="2.2" stroke-dasharray="6 3" opacity="0.95"/></g>');
    const ps=ef?presetFor(d,startTs,side,pr,ef[5]):null;
    if(ps){
      const x1=Math.max(tx(startTs),L),x2=Math.min(tx(ct),L+PW);
      if(x2>x1){
        line(parts,x1,y(ps.stop),x2,y(ps.stop),'#f97316',2,'6 4',0.9);
        line(parts,x1,y(ps.tp),x2,y(ps.tp),'#f97316',2,'6 4',0.9);
        if(x2-x1>40){text(parts,x2-2,y(ps.stop)-4,'SL','end','#c2410c',9,'700');text(parts,x2-2,y(ps.tp)+10,'TP','end','#c2410c',9,'700')}
      }
    }
    const cf=cf0;
    if(cf&&cf[5]&&cf[5]!=='btp1_tp'&&cf[5]!=='btp1_sl'){
      const mcol=EXIT_COLORS[cf[5]]||'#64748b';
      let start=modStartTs(d,ct),mpx=cf[3];
      if(ps&&(cf[5]==='btp1_sl_be'||cf[5]==='btp1_be_exit')){
        mpx=side==='long'?pr*1.003:pr*0.997;
        const bt=beTriggerTs(d,startTs,ct,side,pr,Math.abs(pr-ps.stop));
        if(bt)start=bt;
      }
      const mx1=Math.max(tx(start),L),mx2=Math.min(tx(ct),L+PW);
      if(mx2>mx1)line(parts,mx1,y(mpx),mx2,y(mpx),mcol,2.6,null,0.95);
    }
  }
  // 每笔开仓单独补画委托价 + 预设 SL/TP，保证 stacking / 未平仓也能看见。
  for(const f of d.fills){
    if(f[2]!==1)continue;
    const ot=f[0],side=f[1],pr=f[3];
    let ct=d.end;
    for(const g of d.fills){if(g[2]===0&&g[1]===side&&g[0]>=ot){ct=g[0];break}}
    if(ct<ws0||ot>=we0)continue;
    const ecol=side==='long'?'#16a34a':'#dc2626';
    parts.push('<line x1="'+tx(ot)+'" x2="'+tx(ct)+'" y1="'+y(pr)+'" y2="'+y(pr)+'" stroke="'+ecol+'" stroke-width="2.2" stroke-dasharray="6 3" opacity="0.95"/>');
    const ps=presetFor(d,ot,side,pr,f[5]);
    if(ps){
      const x1=Math.max(tx(ot),L),x2=Math.min(tx(ct),L+PW);
      if(x2>x1){
        line(parts,x1,y(ps.stop),x2,y(ps.stop),'#f97316',2,'6 4',0.75);
        line(parts,x1,y(ps.tp),x2,y(ps.tp),'#f97316',2,'6 4',0.75);
      }
    }
  }
  for(const b of vis){const ts=b[0],o=b[1],h=b[2],l=b[3],c=b[4],v=b[5];const up=c>=o;
    const col=up?'#16a34a':'#dc2626',xc=tx(ts+tfMs/2);
    line(parts,xc,y(h),xc,y(l),col,bw>2?1:0.8);
    let y1=y(Math.max(o,c)),y2=y(Math.min(o,c));if(y2-y1<1)y2=y1+1;
    parts.push('<rect x="'+(xc-bw/2)+'" y="'+y1+'" width="'+bw+'" height="'+(y2-y1)+'" fill="'+col+'" fill-opacity="0.9"/>');
    const vh=vmax>0?v/vmax*VH:0;
    parts.push('<rect x="'+(xc-bw/2)+'" y="'+(VB+VH-vh)+'" width="'+bw+'" height="'+vh+'" fill="'+col+'" opacity="0.25"/>');
  }
  for(const f of d.fills){const ts=f[0],side=f[1],open=f[2],price=f[3],pnl=f[4],reason=f[5],kind=f[6],net=f[7];
    const size=f[8]||0,notional=f[9]||0,margin=f[10]||0,src=f[11]||'';
    if(ts<ws0||ts>=we0)continue;
    const xc=tx(ts+30000),yy=y(price);
    const srcTag=src?(' ['+src+']'):'';
    const moneyTag=open?(' 名义='+notional.toFixed(0)+'U 保证金='+margin.toFixed(0)+'U 数量='+size.toFixed(2)):'';
    const tip=fmtTime(ts)+' '+(open?'开仓':'平仓')+' '+side+srcTag+' 价'+fmtP(price)+moneyTag+(open?'':' 毛盈亏'+pnl.toFixed(2)+' 净盈亏'+Number(net||0).toFixed(2))+' '+reason;
    if(open){const up=side==='long';const col=KIND_COLORS[kind>=0?kind:3];const ay=y(price)+(up?12:-12);
      const pts=up?[(xc)+','+(ay-7),(xc-7)+','+(ay+7),(xc+7)+','+(ay+7)]:[(xc)+','+(ay+7),(xc-7)+','+(ay-7),(xc+7)+','+(ay-7)];
      parts.push('<g><title>'+tip+'</title><polygon points="'+pts.join(' ')+'" fill="'+col+'" stroke="#fff" stroke-width="1"/>');
      // marker 旁边标保证金（如 "100U"），便于一眼看出委托金额
      const mTag=margin>=1000?(margin/1000).toFixed(1)+'kU':margin.toFixed(0)+'U';
      const mx=xc+9, my=up?ay-10:ay+16;
      parts.push('<text x="'+mx+'" y="'+my+'" font-size="9" font-weight="700" fill="'+col+'" stroke="#fff" stroke-width="2" paint-order="stroke">'+mTag+'</text>');
      // 来源小标签
      if(src){
        const sx=mx, sy=my+(up?9:-9);
        parts.push('<text x="'+sx+'" y="'+sy+'" font-size="7" fill="#64748b">'+src+'</text>');
      }
      parts.push('</g>');
    }else{
      const col=EXIT_COLORS[reason]||'#64748b';
      parts.push('<g><title>'+tip+'</title><circle cx="'+xc+'" cy="'+yy+'" r="4.2" fill="'+col+'" stroke="#fff" stroke-width="1.1"/></g>');
      if(xc<L+PW-26){
        const nv=Number(net||0);
        parts.push('<text x="'+(xc+6)+'" y="'+(yy-4)+'" font-size="9" font-weight="600" fill="'+(nv>=0?'#15803d':'#b91c1c')+'">'+(nv>=0?'+':'')+nv.toFixed(1)+'</text>');
      }
    }}
  for(const v of [30,70]){const yy=yr(v);line(parts,L,yy,L+PW,yy,'#eef2f7',1,'3 3');text(parts,L-8,yy+4,String(v),'end')}
  for(const v of [20,80]){const yy=yk(v);line(parts,L,yy,L+PW,yy,'#eef2f7',1,'3 3');text(parts,L-8,yy+4,String(v),'end')}
  text(parts,L+PW,RTOP-6,'RSI 6 / 12 / 24（1m 口径）','end','#7c3aed',11,'600');
  text(parts,L+PW,KTOP-6,'KDJ 9,3,3（1m 口径）','end','#2563eb',11,'600');
  let r6Pts=[],r12Pts=[],r24Pts=[],kPts=[],dPts=[],jPts=[];
  const j0=lowerBound(d.ind,ws0),j1=lowerBound(d.ind,we0);
  const stride=Math.max(1,Math.floor((j1-j0)/900));
  for(let i=j0;i<j1;i+=stride){const row=d.ind[i];if(!row||row[1]==null)continue;
    const x=tx(row[0]+30000);
    r6Pts.push(x+','+yr(row[1]));r12Pts.push(x+','+yr(row[2]));r24Pts.push(x+','+yr(row[3]));
    kPts.push(x+','+yk(row[4]));dPts.push(x+','+yk(row[5]));jPts.push(x+','+yk(row[6]));
  }
  if(r6Pts.length>1)parts.push('<polyline points="'+r6Pts.join(' ')+'" fill="none" stroke="#7c3aed" stroke-width="1.5"/>');
  if(r12Pts.length>1)parts.push('<polyline points="'+r12Pts.join(' ')+'" fill="none" stroke="#0ea5e9" stroke-width="1.3"/>');
  if(r24Pts.length>1)parts.push('<polyline points="'+r24Pts.join(' ')+'" fill="none" stroke="#64748b" stroke-width="1.2"/>');
  if(kPts.length>1)parts.push('<polyline points="'+kPts.join(' ')+'" fill="none" stroke="#2563eb" stroke-width="1.3"/>');
  if(dPts.length>1)parts.push('<polyline points="'+dPts.join(' ')+'" fill="none" stroke="#f59e0b" stroke-width="1.3"/>');
  if(jPts.length>1)parts.push('<polyline points="'+jPts.join(' ')+'" fill="none" stroke="#94a3b8" stroke-width="1" opacity="0.8"/>');
  parts.push('<line id="cx-'+sym+'" x1="0" x2="0" y1="'+TOP+'" y2="'+VBOT+'" stroke="#94a3b8" stroke-dasharray="3 3" visibility="hidden"/>');
  svg.innerHTML=parts.join('');
}
function init(sym){
  const d=DATA[sym],first=d.first||d.start;
  STATE[sym]={tf:'15m',winMs:21600000,center:first+3600000,
    btp1:true,btp2:true,grav:true,fib:true,
    // show 数组索引 0..13 对应箱体 kind：
    //   [0严格突破, 1近突破, 3无信号, 4末根破沿, 10-13 BTP2 四种场景]
    //   2/5/6/7/8/9 已废弃，对应位置置空
    show:[true,true,false,true,true,false,false,false,false,false,true,true,true,true]};
  const svg=document.getElementById('svg-'+sym),tip=document.getElementById('tip-'+sym);
  svg.addEventListener('wheel',e=>{e.preventDefault();const r=svg.getBoundingClientRect();
    const px=(e.clientX-r.left)/r.width*W;if(px<L||px>L+PW)return;
    const s=STATE[sym],t=s.ws0+(px-L)/PW*(s.we0-s.ws0),full=Math.max(60000,d.end-d.start);
    const factor=e.deltaY>0?1.25:0.8,old=s.winMs;
    s.winMs=Math.max(10*60000,Math.min(full,s.winMs*factor));
    const rel=(t-s.ws0)/old;s.center=t+(0.5-rel)*s.winMs;render(sym);},{passive:false});
  let drag=null;
  svg.addEventListener('mousedown',e=>{const r=svg.getBoundingClientRect();
    drag={x:e.clientX,w:r.width,c:STATE[sym].center};svg.style.cursor='grabbing'});
  window.addEventListener('mousemove',e=>{
    const s=STATE[sym];
    if(drag){const dx=(e.clientX-drag.x)/drag.w*W;s.center=drag.c-(dx/PW)*s.winMs;render(sym);return}
    const r=svg.getBoundingClientRect(),px=(e.clientX-r.left)/r.width*W;
    if(e.clientX<r.left||e.clientX>r.right||e.clientY<r.top||e.clientY>r.bottom)return;
    const cx=document.getElementById('cx-'+sym);if(!cx)return;
    if(px<L||px>L+PW){cx.setAttribute('visibility','hidden');return}
    const tfMs=TF[s.tf],bars=barsFor(d,sym);
    const t=s.ws0+(px-L)/PW*(s.we0-s.ws0);
    const i=Math.max(0,Math.min(lowerBound(bars,t+1)-1,bars.length-1)),b=bars[i];
    if(!b)return;
    const up=b[4]>=b[1],chg=b[4]-b[1],amp=b[2]-b[3];
    const iEnd=Math.max(0,Math.min(lowerBound(d.ind,b[0]+tfMs)-1,d.ind.length-1));
    const ind=d.ind[iEnd]||[b[0],null,null,null,null,null,null];
    const fmt=v=>v==null?'—':Number(v).toFixed(1);
    tip.innerHTML='<b>'+fmtTime(b[0])+'</b> '+s.tf+'　开 <b>'+fmtP(b[1])+'</b>　高 <b>'+fmtP(b[2])+'</b>　低 <b>'+fmtP(b[3])+'</b>　收 <b>'+fmtP(b[4])+'</b>　振幅 <b>'+fmtP(amp)+' ('+(amp/b[1]*100).toFixed(2)+'%)</b>　<span class="'+(up?'pos':'neg')+'">'+(chg>=0?'+':'')+fmtP(chg)+' ('+(chg/b[1]*100).toFixed(2)+'%)</span>　|　RSI6 '+fmt(ind[1])+' / RSI12 '+fmt(ind[2])+' / RSI24 '+fmt(ind[3])+'　K '+fmt(ind[4])+'　D '+fmt(ind[5])+'　J '+fmt(ind[6]);
    const xx=L+(b[0]+tfMs/2-s.ws0)/(s.we0-s.ws0)*PW;
    cx.setAttribute('x1',xx);cx.setAttribute('x2',xx);cx.setAttribute('visibility','visible');
  });
  window.addEventListener('mouseup',()=>{drag=null;svg.style.cursor='crosshair'});
  svg.addEventListener('mouseleave',()=>{const cx=document.getElementById('cx-'+sym);if(cx)cx.setAttribute('visibility','hidden');tip.textContent='滚轮缩放 · 拖拽平移 · 悬停看 OHLC / 振幅 / RSI / KDJ'});
  const panel=svg.closest('.panel');
  panel.querySelectorAll('[data-tf]').forEach(btn=>btn.addEventListener('click',()=>{
    panel.querySelectorAll('[data-tf]').forEach(x=>x.classList.remove('on'));btn.classList.add('on');
    STATE[sym].tf=btn.dataset.tf;render(sym);}));
  panel.querySelectorAll('[data-zoom]').forEach(btn=>btn.addEventListener('click',()=>{
    panel.querySelectorAll('[data-zoom]').forEach(x=>x.classList.remove('on'));btn.classList.add('on');
    const s=STATE[sym];s.winMs=+btn.dataset.zoom;render(sym);}));
  panel.querySelector('[data-full]').addEventListener('click',()=>{
    panel.querySelectorAll('[data-zoom]').forEach(x=>x.classList.remove('on'));
    const s=STATE[sym];s.winMs=d.end-d.start;s.center=(d.start+d.end)/2;render(sym);});
  panel.querySelectorAll('[data-pan]').forEach(btn=>btn.addEventListener('click',()=>{
    const s=STATE[sym];s.center+=(+btn.dataset.pan)*s.winMs;render(sym);}));
  panel.querySelectorAll('[data-kind]').forEach(btn=>btn.addEventListener('click',()=>{
    const k=+btn.dataset.kind,s=STATE[sym];
    // 子组按钮：必须父组开着才能响应
    const pKey=btn.dataset.parent;
    if((pKey==='btp1'&&!s.btp1)||(pKey==='btp2'&&!s.btp2))return;
    s.show[k]=!s.show[k];
    btn.classList.toggle('on',s.show[k]);render(sym);}));
  // 主组 checkbox 联动（勾/关 → 子组级联显影 + 子按钮 .on 同步）
  panel.querySelectorAll('input[data-parent]').forEach(cb=>cb.addEventListener('change',()=>{
    const pKey=cb.dataset.parent,s=STATE[sym];
    const newVal=cb.checked;
    if(pKey==='btp1'){
      s.btp1=newVal;
      panel.querySelectorAll('[data-parent="btp1"][data-kind]').forEach(b=>{
        // 父关 → 子按钮强制变灰 (.on 移除 + opacity 0.3)
        // 父开 → 恢复子按钮自己的 s.show[k] 状态
        const k=parseInt(b.dataset.kind,10);
        if(!newVal){b.classList.remove('on');b.style.opacity='0.3'}
        else{b.classList.toggle('on',s.show[k]);b.style.opacity=''}
      });
    }else if(pKey==='btp2'){
      s.btp2=newVal;
      panel.querySelectorAll('[data-parent="btp2"][data-kind]').forEach(b=>{
        const k=parseInt(b.dataset.kind,10);
        if(!newVal){b.classList.remove('on');b.style.opacity='0.3'}
        else{b.classList.toggle('on',s.show[k]);b.style.opacity=''}
      });
    }else if(pKey==='grav'){
      s.grav=newVal;
    }else if(pKey==='fib'){
      s.fib=newVal;
    }
    render(sym);
  }));
  // 初始化父组 checkbox 状态
  panel.querySelectorAll('input[data-parent]').forEach(cb=>{
    const pKey=cb.dataset.parent,s=STATE[sym];
    if(pKey==='btp1')cb.checked=s.btp1;
    else if(pKey==='grav')cb.checked=s.grav;
    else if(pKey==='fib')cb.checked=s.fib;
  });
  render(sym);
}
document.addEventListener('DOMContentLoaded',()=>{for(const sym in DATA)init(sym);});
</script></body></html>
"""


def build_panels(data: dict, result: dict) -> str:
    panels = []
    for sym in data:
        close_fills = [
            f
            for f in result["fills"]
            if f.get("symbol") == sym and f.get("reduce_only")
        ]
        wins = sum(1 for f in close_fills if float(f.get("pnl") or 0) > 0)
        losses = len(close_fills) - wins
        net = sum(
            float(f.get("pnl") or 0) - float(f.get("fee") or 0) for f in close_fills
        )
        entry_fees = sum(
            float(f.get("fee") or 0)
            for f in result["fills"]
            if f.get("symbol") == sym and not f.get("reduce_only")
        )
        net -= entry_fees
        cls = "pos" if net >= 0 else "neg"
        panels.append(
            f"""<section class='panel' data-sym='{sym}'>
  <div class='head'><h2>{sym}</h2>
    <span class='stat-line'>平仓 {len(close_fills)} 笔 · 胜 {wins} / 负 {losses} · <b class='{cls}'>{net:,.2f} USDT</b></span>
  </div>
  <div class='controls'>
    <span class='lbl'>周期</span>
    <button data-tf='1m'>1m</button><button data-tf='5m'>5m</button><button data-tf='15m' class='on'>15m</button>
    <span class='sep'></span><span class='lbl'>窗口</span>
    <button data-zoom='3600000'>1h</button><button data-zoom='10800000'>3h</button>
    <button data-zoom='21600000' class='on'>6h</button><button data-zoom='43200000'>12h</button>
    <button data-full>全天</button>
    <span class='sep'></span><button data-pan='-1'>←</button><button data-pan='1'>→</button>
    <span class='range' id='lab-{sym}'></span>
  </div>
  <div class='controls'>
    <span class='lbl'>箱体边框 <label class='parent-cb'><input type='checkbox' data-parent='btp1' checked><b>BTP1</b></label></span>
    <button class='chip on' data-kind='0' data-parent='btp1'><i style='background:#0ea5e9'></i>严格突破</button>
    <button class='chip on' data-kind='1' data-parent='btp1'><i style='background:#f59e0b'></i>近突破</button>
    <button class='chip on' data-kind='4' data-parent='btp1'><i style='background:#0d9488'></i>末根破沿</button>
    <button class='chip' data-kind='3' data-parent='btp1'><i style='background:#94a3b8'></i>无信号</button>
    <span class='sep'></span>
    <span class='lbl'>BTP2 入场场景 <label class='parent-cb'><input type='checkbox' data-parent='btp2' checked><b>BTP2</b></label></span>
    <button class='chip on' data-kind='10' data-parent='btp2'><i style='background:#22c55e'></i>一·多延续</button>
    <button class='chip on' data-kind='11' data-parent='btp2'><i style='background:#e11d48'></i>二·多衰竭</button>
    <button class='chip on' data-kind='12' data-parent='btp2'><i style='background:#64748b'></i>三·空延续</button>
    <button class='chip on' data-kind='13' data-parent='btp2'><i style='background:#0891b2'></i>四·空衰竭</button>
    <span class='sep'></span>
    <label class='parent-cb'><input type='checkbox' data-parent='grav' checked><b>重力节点</b></label>
    <span class='sep'></span>
    <label class='parent-cb'><input type='checkbox' data-parent='fib' checked><b>斐波那契</b></label>
    <span class='hint'>5m 底层箱体永远显示，不受策略开关影响</span>
  </div>
  <div class='tip' id='tip-{sym}'>滚轮缩放 · 拖拽平移 · 悬停看 OHLC / 振幅 / RSI / KDJ</div>
  <svg id='svg-{sym}' class='chart' viewBox='0 0 1180 510' preserveAspectRatio='xMidYMid meet'></svg>
</section>"""
        )
    return "\n".join(panels)


def render_html(result: dict, context: dict | None = None, config_path: str | None = None) -> str:
    """函数式入口：供 cli.py 内部调用，返回完整 HTML 字符串。

    与 main() 逻辑完全一致（拉 K 线 → build_symbol_data → 组装 HTML），
    只是吃 dict 参数而非 CLI 参数，且不写文件。

    Args:
        result: runner.run 返回的 out dict（含 fills, start_ms, end_ms 等）
        context: runner.run 返回的 context dict（暂未使用，保持签名兼容）
        config_path: 账户配置 JSON 路径（供 load_config 使用，必须有）
    """
    if not config_path:
        raise ValueError("report.render_html 必须传 config_path")

    cfg = load_config(config_path)
    start_ms = int(result["start_ms"])
    end_ms = int(result["end_ms"])
    symbols = sorted({f["symbol"] for f in result.get("fills", [])})
    if not symbols:
        symbols = cfg.whitelisted_symbols()

    param_map = {
        row["symbol"]: (row.get("btp1") or {})
        for row in cfg.strategy_set(symbols)["symbols"]
    }

    data = {}
    for sym in symbols:
        bars = get_range(
            cfg.live.account_name,
            sym,
            start_ms - 120 * BAR_MS,
            end_ms,
            cfg.live.proxy,
            QuietLog(),
        )
        data[sym] = build_symbol_data(
            sym, bars, result.get("fills", []), start_ms, end_ms, param_map.get(sym, {})
        )

    # ---- stats ----
    stats_html = "".join(
        [
            f"<div class='stat'><span>净盈亏</span><strong class='{'pos' if result['net_pnl']>=0 else 'neg'}'>{result['net_pnl']:,.2f} USDT ({result['return_pct']:.2f}%)</strong></div>",
            f"<div class='stat'><span>期末权益</span><strong>{result['final_equity']:,.2f} USDT</strong></div>",
            f"<div class='stat'><span>平仓笔数</span><strong>{result['close_fills']}</strong></div>",
            f"<div class='stat'><span>胜率</span><strong>{result['win_rate_pct']:.2f}%（{result['close_wins']}胜 / {result['close_losses']}负）</strong></div>",
            f"<div class='stat'><span>手续费</span><strong>{result['fees_paid']:,.2f} USDT</strong></div>",
            f"<div class='stat'><span>最大回撤</span><strong>{result['max_drawdown_pct']:.2f}%</strong></div>",
            f"<div class='stat'><span>强平</span><strong>{result['liquidation_count']} 笔</strong></div>",
            f"<div class='stat'><span>撮合</span><strong>{result.get('entry_fast_mode','')}</strong></div>",
        ]
    )

    # ---- reason 汇总 ----
    reason_stats: dict[str, list] = {}
    for sym_data in data.values():
        for f in sym_data["fills"]:
            if f[2] != 0:
                continue
            rec = reason_stats.setdefault(f[5], [0, 0.0])
            rec[0] += 1
            rec[1] += float(f[7] or 0.0)
    reason_rows = "".join(
        f"<tr><td>{reason_label(name)}</td><td>{count}</td>"
        f"<td class='{'pos' if net >= 0 else 'neg'}'>{net:,.2f}</td>"
        f"<td>{net / count:,.2f}</td></tr>"
        for name, (count, net) in sorted(
            reason_stats.items(), key=lambda kv: (-kv[1][0], kv[0])
        )
    ) or "<tr><td>（无）</td><td>0</td><td>0.00</td><td>0.00</td></tr>"
    reason_table = (
        "<table><thead><tr><th>原因</th><th>笔数</th><th>净盈亏 USDT</th>"
        "<th>单笔均值</th></tr></thead><tbody>"
        + reason_rows
        + "</tbody></table>"
    )

    # ---- rule 触发汇总（BTP1 / BTP2 分拆）----
    decision_counts = result.get("decision_counts") or {}
    rule_stats: dict[str, list] = {}
    for key, count in decision_counts.items():
        parts = key.split("|")
        if len(parts) != 3:
            continue
        _sym, side, code = parts
        rec = rule_stats.setdefault(code, [0, side, 0])
        rec[0] += 1
        rec[2] += count
    rule_rows = "".join(
        f"<tr><td>{reason_label(code)}</td><td>{side}</td><td>{total}</td></tr>"
        for code, (_dup, side, total) in sorted(
            rule_stats.items(), key=lambda kv: -kv[1][2]
        )
    ) or "<tr><td>（无）</td><td>-</td><td>0</td></tr>"
    rule_table = (
        "<table><thead><tr><th>规则</th><th>方向</th><th>触发次数</th>"
        "</tr></thead><tbody>"
        + rule_rows
        + "</tbody></table>"
    )

    # ---- 小时胜率分布 ----
    hour_stats: dict[int, list] = {}
    for sym_data in data.values():
        for f in sym_data["fills"]:
            if f[2] != 0:
                continue
            hh = datetime.datetime.fromtimestamp(f[0] / 1000, tz=datetime.timezone.utc).hour
            rec = hour_stats.setdefault(hh, [0, 0.0, 0])
            rec[0] += 1
            net = float(f[7] or 0.0)
            rec[1] += net
            rec[2] += 1 if net > 0 else 0
    hour_rows = "".join(
        f"<tr><td>{h:02d}</td><td>{count}</td>"
        f"<td class='{'pos' if avg >= 0 else 'neg'}'>{avg:,.2f}</td>"
        f"<td>{wins}/{count}</td><td>{wins / count * 100:.1f}%</td></tr>"
        for h, (count, total, wins) in sorted(hour_stats.items())
        for avg in [total / count if count > 0 else 0.0]
    ) or "<tr><td colspan='5'>（无）</td></tr>"
    hour_table = (
        "<table><thead><tr><th>小时（UTC）</th><th>笔数</th><th>净盈亏 USDT</th>"
        "<th>胜/笔</th><th>胜率</th></tr></thead><tbody>"
        + hour_rows
        + "</tbody></table>"
    )

    # ---- 组装 HTML ----
    panels_html_str = build_panels(data, result)
    title = f"{datetime.datetime.utcfromtimestamp(start_ms/1000).strftime('%Y-%m-%d')} · {cfg.live.account_name} · 100U"
    subtitle = (
        f"回测区间 {ts_to_str(start_ms)} – {ts_to_str(end_ms)} · "
        f"{len(data)} 个币种（{', '.join(data.keys())}） · "
        f"BTP1 箱体分类 + BTP2 超级箱体 + 重力节点 + RSI/KDJ"
    )

    equity = equity_svg(result)

    return HTML_TEMPLATE.replace("__TITLE__", title) \
        .replace("__SUBTITLE__", subtitle) \
        .replace("__STATS__", stats_html) \
        .replace("__EQUITY__", equity) \
        .replace("__PANELS__", panels_html_str) \
        .replace("__REASON_TABLE__", reason_table) \
        .replace("__SUMMARY_TABLE__", rule_table) \
        .replace("__HOUR_TABLE__", hour_table) \
        .replace("__DATA__", json.dumps(data, ensure_ascii=False))


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--config", default="configs/okx_02.json")
    ap.add_argument("--result", required=True)
    ap.add_argument("--out", required=True)
    ap.add_argument("--title", default="2026-12-06 · 固定 100U 保证金")
    args = ap.parse_args()

    cfg = load_config(args.config)
    result = json.loads(Path(args.result).read_text(encoding="utf-8"))
    start_ms = int(result["start_ms"])
    end_ms = int(result["end_ms"])
    symbols = sorted({f["symbol"] for f in result.get("fills", [])})
    if not symbols:
        symbols = cfg.whitelisted_symbols()

    param_map = {
        row["symbol"]: (row.get("btp1") or {})
        for row in cfg.strategy_set(symbols)["symbols"]
    }

    data = {}
    for sym in symbols:
        bars = get_range(
            cfg.live.account_name,
            sym,
            start_ms - 120 * BAR_MS,
            end_ms,
            cfg.live.proxy,
            QuietLog(),
        )
        data[sym] = build_symbol_data(
            sym, bars, result.get("fills", []), start_ms, end_ms, param_map.get(sym, {})
        )

    stats_html = "".join(
        [
            f"<div class='stat'><span>净盈亏</span><strong class='{'pos' if result['net_pnl']>=0 else 'neg'}'>{result['net_pnl']:,.2f} USDT ({result['return_pct']:.2f}%)</strong></div>",
            f"<div class='stat'><span>期末权益</span><strong>{result['final_equity']:,.2f} USDT</strong></div>",
            f"<div class='stat'><span>平仓笔数</span><strong>{result['close_fills']}</strong></div>",
            f"<div class='stat'><span>胜率</span><strong>{result['win_rate_pct']:.2f}%（{result['close_wins']}胜 / {result['close_losses']}负）</strong></div>",
            f"<div class='stat'><span>手续费</span><strong>{result['fees_paid']:,.2f} USDT</strong></div>",
            f"<div class='stat'><span>最大回撤</span><strong>{result['max_drawdown_pct']:.2f}%</strong></div>",
            f"<div class='stat'><span>强平</span><strong>{result['liquidation_count']} 笔</strong></div>",
            f"<div class='stat'><span>撮合</span><strong>{result.get('entry_fast_mode','')}</strong></div>",
        ]
    )

    reason_stats: dict[str, list] = {}
    for sym_data in data.values():
        for f in sym_data["fills"]:
            if f[2] != 0:
                continue
            rec = reason_stats.setdefault(f[5], [0, 0.0])
            rec[0] += 1
            rec[1] += float(f[7] or 0.0)
    reason_rows = "".join(
        f"<tr><td>{reason_label(name)}</td><td>{count}</td>"
        f"<td class='{'pos' if net >= 0 else 'neg'}'>{net:,.2f}</td>"
        f"<td>{net / count:,.2f}</td></tr>"
        for name, (count, net) in sorted(
            reason_stats.items(), key=lambda kv: (-kv[1][0], kv[0])
        )
    ) or "<tr><td>（无）</td><td>0</td><td>0.00</td><td>0.00</td></tr>"
    reason_table = (
        "<table><thead><tr><th>原因</th><th>笔数</th><th>净盈亏 USDT</th>"
        "<th>单笔均值</th></tr></thead><tbody>"
        + reason_rows
        + "</tbody></table>"
    )

    dc = result.get("decision_counts", {})
    keys = [
        k
        for k in dc
        if any(s in k for s in ("indicator_exit", "runner_", "gravity_boost", "pred_entry"))
        and "no_history" not in k
    ]
    rows = "".join(
        f"<tr><td>{decision_label(k)}</td><td>{dc[k]}</td></tr>" for k in sorted(keys)
    ) or "<tr><td>（无）</td><td>0</td></tr>"
    summary_table = (
        "<table><thead><tr><th>原因</th><th>决策次数</th></tr></thead><tbody>"
        + rows
        + "</tbody></table>"
    )

    # 小时胜率统计（按平仓成交时刻的小时分桶）
    from collections import defaultdict
    hour_stats: dict[int, dict] = defaultdict(lambda: {"n": 0, "win": 0, "pnl": 0.0, "fees": 0.0})
    for f in result.get("fills", []):
        if not f.get("reduce_only"):
            continue
        ts = int(f.get("ts_ms") or 0)
        if ts <= 0:
            continue
        hour = datetime.datetime.fromtimestamp(ts / 1000).hour
        h = hour_stats[hour]
        h["n"] += 1
        pnl_gross = float(f.get("pnl") or 0.0)
        fee = float(f.get("fee") or 0.0)
        h["pnl"] += pnl_gross
        h["fees"] += fee
        if pnl_gross > 0:
            h["win"] += 1
    # 补全 24 小时空桶
    hour_rows_html = ""
    for h in range(24):
        stats = hour_stats.get(h)
        if stats is None:
            hour_rows_html += (
                f"<tr><td>{h:02d}:00</td><td>0</td><td class='muted'>—</td>"
                f"<td class='muted'>—</td><td class='muted'>—</td></tr>"
            )
        else:
            n = stats["n"]
            win = stats["win"]
            wr = win / n * 100 if n > 0 else 0
            net = stats["pnl"] - stats["fees"]
            cls = "pos" if net >= 0 else "neg"
            wcls = "pos" if wr >= 50 else "neg"
            hour_rows_html += (
                f"<tr><td><b>{h:02d}:00</b></td><td>{n}</td>"
                f"<td class='{wcls}'>{wr:.0f}%</td>"
                f"<td>{win}/{n - win}</td>"
                f"<td class='{cls}'>{net:+,.2f}</td></tr>"
            )
    hour_table = (
        "<table><thead><tr><th>小时</th><th>平仓笔数</th><th>胜率</th>"
        "<th>胜/负</th><th>净盈亏 USDT</th></tr></thead><tbody>"
        + hour_rows_html
        + "</tbody></table>"
    )

    panels = build_panels(data, result)
    subtitle = (
        f"区间 {result['start_ms']} ~ {result['end_ms']} · ticks {result['ticks']} · "
        f"撮合 {result.get('entry_fast_mode','')} · 开仓挂撤 {result.get('entry_quote_mode','off')} · 箱体=5m，重力节点=前两根已收盘 15m，指标=RSI(6/12/24) + KDJ(9,3,3)"
    )
    html = (
        HTML_TEMPLATE.replace("__TITLE__", args.title)
        .replace("__SUBTITLE__", subtitle)
        .replace("__STATS__", stats_html)
        .replace("__EQUITY__", equity_svg(result))
        .replace("__PANELS__", panels)
        .replace("__REASON_TABLE__", reason_table)
        .replace("__SUMMARY_TABLE__", summary_table)
        .replace("__HOUR_TABLE__", hour_table)
        .replace("__DATA__", json.dumps(data, ensure_ascii=False, separators=(",", ":")))
    )
    Path(args.out).write_text(html, encoding="utf-8")
    print(f"report: {args.out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
