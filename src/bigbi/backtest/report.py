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
KIND_BTP2_SC5 = 14  # 五·坍缩箱体（rev4）
KIND_CN = {
    KIND_STRICT: "严格突破",
    KIND_NEAR: "近突破",
    KIND_NONE: "无信号",
    KIND_LAST: "末根破沿",
    KIND_BTP2_SC1: "一·多延续",
    KIND_BTP2_SC2: "二·空衰竭",
    KIND_BTP2_SC3: "三·空延续",
    KIND_BTP2_SC4: "四·多衰竭",
    KIND_BTP2_SC5: "五·坍缩箱体",
}
# 只定义当前在用的 kind 颜色
KIND_COLORS = {
    KIND_STRICT: "#0ea5e9",
    KIND_NEAR: "#f59e0b",
    KIND_NONE: "#94a3b8",
    KIND_LAST: "#0d9488",
    KIND_BTP2_SC1: "#22c55e",
    KIND_BTP2_SC2: "#e11d48",
    KIND_BTP2_SC3: "#64748b",
    KIND_BTP2_SC4: "#0891b2",
    KIND_BTP2_SC5: "#a855f7",
}
# 开仓委托 reason -> 报告里的入场方式
ENTRY_MODE_CN = {
    "btp1_entry": "突破开仓",
    "btp1_pred_entry": "预测开仓",
    "btp1_fib_entry": "回踩开仓",
    "btp1_rebreak_entry": "再突破开仓",
    "btp1_touch_entry": "触碰开仓",
}
# reason -> (中文说明, English description)。表格统一“中文 + 英文 + 代码”，
# 代码永远原样保留，便于和决策日志 / 交易日志逐条对照。
REASON_DOC: dict[str, tuple[str, str]] = {
    # ===== BTP1 入场 / 加仓 =====
    "btp1_entry": ("突破开仓：监控块收盘突破箱体沿", "Breakout entry: monitoring block closes beyond the 5m box edge"),
    "btp1_pred_entry": ("预测开仓：箱体沿附近提前挂单", "Predictive entry: quote placed near the box edge before the bar closes"),
    "btp1_fib_entry": ("回踩开仓：突破后回踩斐波那契位入场", "Pullback entry: Fibonacci retest after the breakout"),
    "btp1_entry_fib": ("回踩开仓：突破后回踩斐波那契位入场", "Pullback entry: Fibonacci retest after the breakout"),
    "btp1_rebreak_entry": ("再突破开仓：回踩后再次突破入场", "Re-breakout entry: breakout again after the retest"),
    "btp1_touch_entry": ("触碰开仓：两次触沿后预挂沿价限价，最后一根触碰即成交", "Touch entry: two edge touches, then a limit at the edge is filled"),
    "btp1_touch_ambiguous": ("两触方向不明：上下沿触碰次数都达标，跳过", "Touch ambiguous: both edges reached the touch count, skipped"),
    "btp1_breakout_ambiguous": ("突破方向不明：上下沿同时被试探，跳过", "Breakout ambiguous: both edges probed, skipped"),
    "btp1_fib_wait": ("回踩等待：已突破但尚未回踩到斐波那契位", "Pullback wait: breakout done, waiting for the Fibonacci retest"),
    "btp1_entry_pending": ("已有开仓挂单，等待成交", "Entry order already resting, waiting for the fill"),
    "btp1_entry_window_missed": ("入场窗口错过：突破发生在监控块之外", "Entry window missed: breakout happened outside the monitoring block"),
    "btp1_stack_limit": ("叠加层数已达上限，不再加仓", "Stack limit reached: no further add-on"),
    "btp1_stack_opposite_ignored": ("反向叠加忽略：已有反向持仓", "Opposite stack ignored: an opposite position is held"),
    "btp1_gravity_boost": ("重力节点加仓：前两根 15m 箱体被刺破，信号加权", "Gravity-node add-on: prior two 15m boxes pierced, signal boosted"),
    "btp1_no_stop": ("无有效止损位，放弃开仓", "No valid stop: entry skipped"),
    "btp1_cost_gate": ("成本闸门拒绝：预期收益不足以覆盖成本", "Cost gate rejected: expected edge below trading cost"),
    "btp1_no_budget": ("预算不足：保证金分配不到该笔", "No budget: margin allocation rejected"),
    "btp1_leverage_or_size_rejected": ("杠杆或下单量被交易所规格拒绝", "Leverage/size rejected by instrument spec"),
    "btp1_foreign_position": ("存在非本策略持仓，跳过", "Foreign position held, skipped"),
    # ===== BTP1 数据 / 参数 =====
    "btp1_bad_params": ("参数非法，跳过该币种", "Invalid params, symbol skipped"),
    "btp1_no_data": ("缺少 K 线行情", "Missing candle data"),
    "btp1_bad_data": ("K 线数据非法", "Invalid candle data"),
    "btp1_no_instrument": ("缺少合约规格", "Missing instrument spec"),
    "btp1_bad_instrument": ("合约规格非法", "Invalid instrument spec"),
    "btp1_no_mark": ("缺少标记价格", "Missing mark price"),
    "btp1_bad_mark": ("标记价格非法", "Invalid mark price"),
    # ===== BTP1 持仓管理 / 离场 =====
    "btp1_tp": ("止盈：到 1.5R 目标价成交", "Take profit: 1.5R target filled"),
    "btp1_sl": ("初始止损：突破 K 线另一端被击穿", "Initial stop: the other end of the breakout bar is breached"),
    "btp1_sl_be": ("保本止损：浮盈后止损上移到保本价，回撤触发", "Break-even stop: stop moved to entry after profit, then hit"),
    "btp1_be_exit": ("保本离场：浮盈后价格反抽越过保本价，市价平仓", "Break-even exit: price retraced through entry, closed at market"),
    "btp1_be_no_history": ("保本判定缺少历史数据，本轮跳过", "Break-even check lacks history, skipped this round"),
    "btp1_be_skip_cross_tp": ("保本价与止盈价交叉，跳过保本上移", "Break-even crosses TP price, stop move skipped"),
    "btp1_force_exit": ("强制离场：止损/止盈无法推导或风控兜底", "Forced exit: stop/TP underivable or risk fallback"),
    "btp1_no_stop_force_exit": ("无止损可推导，强制市价离场", "No derivable stop, forced market exit"),
    "btp1_bad_tp_force_exit": ("止盈价非法，强制市价离场", "Invalid TP price, forced market exit"),
    "btp1_time_stop": ("时间止损：持仓超过设定根数仍未走出，市价离场", "Time stop: holding beyond the bar limit without progress, market exit"),
    "btp1_rsi_spike_exit": ("RSI 尖峰离场：RSI 连续峰谷反转，提前落袋", "RSI spike exit: consecutive RSI peak/trough reversal"),
    "btp1_indicator_exit": ("指标极值离场：RSI 与 KDJ 共振过热，提前止盈", "Indicator extreme exit: RSI and KDJ both overbought/oversold"),
    "btp1_indicator_exit_place": ("指标离场挂单：挂出或重挂提前离场单", "Indicator exit order placed or re-quoted"),
    "btp1_indicator_no_history": ("指标离场缺少预热数据，跳过", "Indicator exit lacks warmup history, skipped"),
    "btp1_runner_extreme_exit": ("Runner 极值离场：追踪段出现指标极值，提前离场", "Runner extreme exit: indicator extreme during the runner phase"),
    "btp1_runner_stall_exit": ("Runner 停滞离场：下一箱体峰值不再抬高，提前离场", "Runner stall exit: next box peak no longer extends"),
    "btp1_divergence_exit": ("背离离场：价格创新高/低但 RSI 未同步，提前离场", "Divergence exit: new price extreme without matching RSI"),
    "btp1_reversal_exit": ("转折点提前离场：收盘回到箱体 fib 位 + 放量 + 相对前两箱体创新极值", "Reversal exit: close back at box fib + volume + new extreme vs prior boxes"),
    "btp1_exit_requote": ("离场单重挂：修正离场价", "Exit order re-quoted at a revised price"),
    "btp1_cancel_stale": ("过期挂单撤销", "Stale resting order cancelled"),
    "btp1_manage_exits": ("持仓管理中：本轮未触发离场", "Position managed: no exit triggered this round"),
    # ===== BTP2 L1 前置情景（只定方向）=====
    "btp2_sc1_long_cont": ("L1 一·多延续：三箱体抬高、无铁顶 → 定为多头", "L1 scenario 1 bull continuation: rising boxes, no iron top -> long"),
    "btp2_sc2_short_exh": ("L1 二·空衰竭：三箱体下跌 + 铁底 → 定为多头", "L1 scenario 2 short exhaustion: falling boxes with iron floor -> long"),
    "btp2_sc3_short_cont": ("L1 三·空延续：三箱体下跌、无铁底 → 定为空头", "L1 scenario 3 bear continuation: falling boxes, no iron floor -> short"),
    "btp2_sc4_long_exh": ("L1 四·多衰竭：三箱体抬高 + 铁顶 → 定为空头", "L1 scenario 4 bull exhaustion: rising boxes with iron top -> short"),
    # 旧版（rev4）名词，保留兼容历史结果
    "btp2_sc2_long_exh": ("L1 二·空衰竭（旧名 long_exh）→ 定为多头", "L1 scenario 2 short exhaustion (legacy name) -> long"),
    "btp2_sc4_short_exh": ("L1 四·多衰竭（旧名 short_exh）→ 定为空头", "L1 scenario 4 bull exhaustion (legacy name) -> short"),
    "btp2_sc5_collapse": ("L1 五·坍缩箱体 → 不定向，不做", "L1 scenario 5 collapse box -> no direction, no trade"),
    # ===== BTP2 L2 runbox 路径（只定路径）=====
    "btp2_form_breakout_up": ("L2 越界·上破：开盘即脱箱向上 → 贴价多", "L2 breakout up: box escaped upward at open -> market long"),
    "btp2_form_breakout_down": ("L2 越界·下破：开盘即脱箱向下 → 贴价空", "L2 breakout down: box escaped downward at open -> market short"),
    "btp2_form_mid_return_yin_yang": ("L2 中位回归·先阴后阳：先下探后回升到 50% → 挂多", "L2 mid return yin-yang: dip then recover to 50% -> limit long"),
    "btp2_form_mid_return_yang_yin": ("L2 中位回归·先阳后阴：先上冲后回落到 50% → 挂空", "L2 mid return yang-yin: spike then fall back to 50% -> limit short"),
    "btp2_form_slope_up": ("L2 斜向上：单边推升 → 挂多", "L2 slope up: one-way push higher -> limit long"),
    "btp2_form_slope_down": ("L2 斜向下：单边下压 → 挂空", "L2 slope down: one-way push lower -> limit short"),
    "btp2_sc0_undefined": ("L2 未定：路径不明，本根不做", "L2 undefined: path unclear, no trade"),
    # ===== BTP2 L3 决策 / 定价 =====
    "btp2_dec_long": ("L3 决策：L1 方向 × L2 路径 → 开多", "L3 decision: L1 direction x L2 path -> long entry"),
    "btp2_dec_short": ("L3 决策：L1 方向 × L2 路径 → 开空", "L3 decision: L1 direction x L2 path -> short entry"),
    "btp2_bad_risk": ("定价拒绝：止损距离超过 max_risk_ratio × 振幅", "Pricing rejected: stop distance beyond max_risk_ratio x range"),
    "btp2_bad_tp": ("定价拒绝：止盈方向错误", "Pricing rejected: TP on the wrong side"),
    "btp2_bad_vbox": ("虚拟箱体无效：尺寸 ≤ 0，无法定价", "Invalid virtual box: non-positive size, cannot price"),
    "btp2_tp": ("BTP2 止盈：到 2R 目标价成交", "BTP2 take profit: 2R target filled"),
    "btp2_sl": ("BTP2 止损：虚拟箱体止损被击穿", "BTP2 stop: virtual-box stop breached"),
    "btp2+btp1_sl": ("多源叠加止损：btp2 + btp1 联合信号的止损", "Multi-source stop: btp2 + btp1 combined signal"),
    "btp2+btp1_tp": ("多源叠加止盈：btp2 + btp1 联合信号的止盈", "Multi-source TP: btp2 + btp1 combined signal"),
    # ===== BTP2 扫描 / 预热 =====
    "btp2_wait": ("等待：L1 情景与 L2 路径未同时成立", "Wait: L1 scenario and L2 path not both satisfied"),
    "btp2_warmup": ("预热不足：已收盘箱体数量不够", "Warmup: not enough closed boxes"),
    "btp2_no_boxes": ("无已收盘箱体，无法扫描", "No closed boxes to scan"),
    "btp2_box_atr_fail": ("箱体振幅不达标，跳过前置扫描", "Box range below threshold, pre-scan skipped"),
    "btp2_no_runbox": ("runbox 未形成：k0/k1 不足", "No runbox: k0/k1 unavailable"),
    "btp2_runbox_short": ("runbox K 线不足，无法判定路径", "Runbox too short to classify the path"),
    "btp2_amp_insufficient": ("振幅窗口不足：amp_stats 样本不够", "Amplitude window insufficient: not enough amp samples"),
    "btp2_bad_params": ("BTP2 参数非法，跳过该币种", "Invalid BTP2 params, symbol skipped"),
    "btp2_no_data": ("缺少 BTP2 所需 K 线", "Missing candles required by BTP2"),
    # ===== 仓位分配 / 通用风控 =====
    "sizer_fixed": ("固定保证金下单：单信号走 FixedFracSizer", "Fixed-margin sizing: single signal via FixedFracSizer"),
    "sizer_kelly": ("凯利仓位下单：多信号叠加联合胜率", "Kelly sizing: multi-signal joint win rate"),
    "hard_stop_loss": ("硬止损：触及全局风控止损线", "Hard stop: global risk stop line hit"),
}
REASON_CN = {code: cn for code, (cn, _en) in REASON_DOC.items()}
REASON_EN = {code: en for code, (_cn, en) in REASON_DOC.items()}

# 规则触发汇总的分组（顺序即展示顺序）
REASON_GROUPS: dict[str, list[str]] = {
    "BTP1 · 入场 / 加仓": [
        "btp1_entry", "btp1_pred_entry", "btp1_fib_entry", "btp1_entry_fib",
        "btp1_rebreak_entry", "btp1_touch_entry", "btp1_touch_ambiguous",
        "btp1_breakout_ambiguous", "btp1_fib_wait", "btp1_entry_pending",
        "btp1_entry_window_missed", "btp1_stack_limit",
        "btp1_stack_opposite_ignored", "btp1_gravity_boost",
    ],
    "BTP1 · 持仓管理 / 离场": [
        "btp1_tp", "btp1_sl", "btp1_sl_be", "btp1_be_exit", "btp1_be_no_history",
        "btp1_be_skip_cross_tp", "btp1_force_exit", "btp1_no_stop_force_exit",
        "btp1_bad_tp_force_exit", "btp1_time_stop", "btp1_rsi_spike_exit",
        "btp1_indicator_exit", "btp1_indicator_exit_place",
        "btp1_indicator_no_history", "btp1_runner_extreme_exit",
        "btp1_runner_stall_exit", "btp1_divergence_exit", "btp1_reversal_exit",
        "btp1_exit_requote", "btp1_cancel_stale", "btp1_manage_exits",
    ],
    "BTP1 · 数据 / 闸门": [
        "btp1_no_stop", "btp1_cost_gate", "btp1_no_budget",
        "btp1_leverage_or_size_rejected", "btp1_foreign_position",
        "btp1_bad_params", "btp1_no_data", "btp1_bad_data",
        "btp1_no_instrument", "btp1_bad_instrument", "btp1_no_mark", "btp1_bad_mark",
    ],
    "BTP2 · L1 前置情景（定方向）": [
        "btp2_sc1_long_cont", "btp2_sc2_short_exh", "btp2_sc3_short_cont",
        "btp2_sc4_long_exh", "btp2_sc2_long_exh", "btp2_sc4_short_exh",
        "btp2_sc5_collapse",
    ],
    "BTP2 · L2 runbox 路径（定路径）": [
        "btp2_form_breakout_up", "btp2_form_breakout_down",
        "btp2_form_mid_return_yin_yang", "btp2_form_mid_return_yang_yin",
        "btp2_form_slope_up", "btp2_form_slope_down", "btp2_sc0_undefined",
    ],
    "BTP2 · L3 决策 / 定价 / 离场": [
        "btp2_dec_long", "btp2_dec_short", "btp2_bad_risk", "btp2_bad_tp",
        "btp2_bad_vbox", "btp2_tp", "btp2_sl", "btp2+btp1_sl", "btp2+btp1_tp",
    ],
    "BTP2 · 扫描 / 预热": [
        "btp2_wait", "btp2_warmup", "btp2_no_boxes", "btp2_box_atr_fail",
        "btp2_no_runbox", "btp2_runbox_short", "btp2_amp_insufficient",
        "btp2_bad_params", "btp2_no_data",
    ],
    "仓位分配 / 通用风控": ["sizer_fixed", "sizer_kelly", "hard_stop_loss"],
}
GROUP_OF_REASON = {
    code: group for group, codes in REASON_GROUPS.items() for code in codes
}
SIDE_CN = {"long": "多", "short": "空", "-": "无方向"}


def reason_label(code: str) -> str:
    """reason code -> “中文含义（code）”；未知 code 原样返回。"""
    text = REASON_CN.get(code)
    return f"{text}（{code}）" if text else code


def reason_group(code: str) -> str:
    """规则所属模块；未收录的 code 归到“其他”。"""
    return GROUP_OF_REASON.get(code, "其他 / 未收录")


def strategy_of_reason(code: str) -> str:
    """按 reason 前缀判定策略归属：btp2* -> btp2，其余（含 btp2+btp1）按首段。"""
    return "btp2" if str(code).startswith("btp2") else "btp1"


def exit_source_label(code: str, strat: str) -> str:
    """离场来源：策略自己平的，还是总阀门规则平的（exit_<rule>_<strategy>）。"""
    text = str(code or "")
    if text.startswith("exit_"):
        parts = text.split("_")
        rule = parts[1] if len(parts) > 1 else "rule"
        return f"阀门·{rule.upper()}"
    if not text:
        return "未知"
    return f"策略·{strat}"


def decision_label(key: str) -> str:
    """决策 key（symbol|side|code）-> 可读中文，保留币种与方向。"""
    parts = key.split("|")
    if len(parts) == 3:
        symbol, side, code = parts
        return f"{symbol} · {SIDE_CN.get(side, side)} · {reason_label(code)}"
    return reason_label(key)


def _reason_cells(code: str) -> str:
    """中文说明 + English + 代码，三行同格，避免宽表挤成一列。"""
    cn = REASON_CN.get(code) or "（未收录说明）"
    en = REASON_EN.get(code) or ""
    en_html = f"<div class='rc-en'>{en}</div>" if en else ""
    return (
        f"<div class='rc-cn'>{cn}</div>{en_html}"
        f"<div class='rc-code'>{code}</div>"
    )


def build_reason_table(data: dict) -> str:
    """平仓原因汇总：按“策略 × 平仓原因”分组，附合计行。"""
    stats: dict[tuple[str, str], list] = {}
    for sym_data in data.values():
        for f in sym_data["fills"]:
            if f[2] != 0:
                continue
            strat = str(f[12]) if len(f) > 12 else "btp1"
            rec = stats.setdefault((strat, str(f[5] or "")), [0, 0.0])
            rec[0] += 1
            rec[1] += float(f[7] or 0.0)
    if not stats:
        return "<p class='note'>（本区间没有平仓成交）</p>"

    total_n = sum(v[0] for v in stats.values())
    total_net = sum(v[1] for v in stats.values())
    rows = []
    for (strat, code), (count, net) in sorted(
        stats.items(), key=lambda kv: (kv[0][0], -kv[1][0], kv[0][1])
    ):
        cls = "pos" if net >= 0 else "neg"
        rows.append(
            f"<tr><td class='strat'><span class='tag tag-{strat}'>{strat.upper()}</span></td>"
            f"<td class='wrap'>{_reason_cells(code)}</td>"
            f"<td class='num'>{count}</td>"
            f"<td class='num {cls}'>{net:+,.2f}</td>"
            f"<td class='num'>{net / count:+,.2f}</td></tr>"
        )
    tcls = "pos" if total_net >= 0 else "neg"
    rows.append(
        f"<tr class='total'><td>合计</td><td>全部平仓</td>"
        f"<td class='num'>{total_n}</td>"
        f"<td class='num {tcls}'>{total_net:+,.2f}</td>"
        f"<td class='num'>{total_net / total_n:+,.2f}</td></tr>"
    )
    return (
        "<table class='tbl tbl-reason'><thead><tr>"
        "<th>策略</th><th>平仓原因（中文 / English / code）</th>"
        "<th class='num'>笔数</th><th class='num'>净盈亏 USDT</th>"
        "<th class='num'>单笔均值</th></tr></thead><tbody>"
        + "".join(rows)
        + "</tbody></table>"
    )


def build_rule_table(decision_counts: dict) -> str:
    """规则触发汇总：按模块分组，逐条给出中文 + 英文 + code + 方向 + 次数。"""
    stats: dict[str, dict] = {}
    for key, count in (decision_counts or {}).items():
        parts = str(key).split("|")
        code = parts[-1] if parts else str(key)
        side = parts[-2] if len(parts) >= 3 else "-"
        rec = stats.setdefault(code, {"sides": set(), "count": 0})
        rec["count"] += int(count or 0)
        if side in ("long", "short"):
            rec["sides"].add(side)
    if not stats:
        return "<p class='note'>（本区间没有决策记录）</p>"

    top = max(v["count"] for v in stats.values()) or 1
    ordered: list[str] = []
    for codes in REASON_GROUPS.values():
        ordered.extend(codes)
    ordered.extend(sorted(set(stats) - set(ordered)))
    rows = []
    for group in list(REASON_GROUPS) + ["其他 / 未收录"]:
        codes = [c for c in ordered if reason_group(c) == group and c in stats]
        if not codes:
            continue
        subtotal = sum(stats[c]["count"] for c in codes)
        rows.append(
            f"<tr class='grp'><td colspan='5'>{group}"
            f"<span class='grp-sum'>小计 {subtotal} 次</span></td></tr>"
        )
        for code in sorted(codes, key=lambda c: (-stats[c]["count"], c)):
            sides = stats[code]["sides"]
            if sides == {"long", "short"}:
                side_txt = "多 / 空"
            elif sides:
                side_txt = SIDE_CN[next(iter(sides))]
            else:
                side_txt = "—"
            count = stats[code]["count"]
            width = max(2.0, count / top * 100.0)
            rows.append(
                f"<tr><td class='wrap'>{_reason_cells(code)}</td>"
                f"<td class='side'>{side_txt}</td>"
                f"<td class='num'>{count}</td>"
                f"<td class='barcell'><span class='mbar' style='width:{width:.1f}%'></span></td></tr>"
            )
    triggered = set(stats)
    missing = [c for c in ordered if c not in triggered and c in REASON_CN]
    note = ""
    if missing:
        note = (
            "<p class='note'>本区间未触发的规则（"
            + str(len(missing))
            + " 条）："
            + "、".join(REASON_CN[c] for c in missing)
            + "</p>"
        )
    return (
        "<table class='tbl tbl-rule'><thead><tr>"
        "<th>规则（中文 / English / code）</th><th>方向</th>"
        "<th class='num'>触发次数</th><th class='barcell'>占比</th>"
        "</tr></thead><tbody>"
        + "".join(rows)
        + "</tbody></table>"
        + note
    )


def build_strategy_table(data: dict) -> str:
    """按策略汇总开平仓笔数、胜负与净盈亏（策略归属看开仓 reason 前缀）。"""
    merged: dict[str, list] = {}
    for sym_data in data.values():
        for strat, rec in (sym_data.get("strategyStats") or {}).items():
            agg = merged.setdefault(strat, [0, 0, 0, 0.0])
            for i in range(4):
                agg[i] += rec[i]
    if not merged:
        return "<p class='note'>（本区间没有成交）</p>"
    rows = []
    for strat in ("btp1", "btp2"):
        rec = merged.get(strat)
        if rec is None:
            continue
        opens, closes, wins, net = rec
        losses = closes - wins
        tag = f"<span class='tag tag-{strat}'>{strat.upper()}</span>"
        if closes:
            avg = net / closes
            wr = f"{wins / closes * 100:.1f}%"
            avg_txt = f"{avg:+,.2f}"
            cls = "pos" if net >= 0 else "neg"
        else:
            wr, avg_txt, cls = "—", "—", ""
        rows.append(
            f"<tr><td>{tag}</td><td class='num'>{opens}</td>"
            f"<td class='num'>{closes}</td>"
            f"<td class='num'>{wins} / {losses}</td>"
            f"<td class='num'>{wr}</td>"
            f"<td class='num {cls}'>{net:+,.2f}</td>"
            f"<td class='num'>{avg_txt}</td></tr>"
        )
    return (
        "<table class='tbl'><thead><tr><th>策略</th><th class='num'>开仓</th>"
        "<th class='num'>平仓</th><th class='num'>胜 / 负</th><th class='num'>胜率</th>"
        "<th class='num'>净盈亏 USDT</th><th class='num'>单笔均值</th>"
        "</tr></thead><tbody>" + "".join(rows) + "</tbody></table>"
    )


def build_hour_table(data: dict) -> str:
    """小时胜率分布（按平仓成交时刻的本地小时分桶）。"""
    hour_stats: dict[int, list] = {}
    for sym_data in data.values():
        for f in sym_data["fills"]:
            if f[2] != 0:
                continue
            hh = datetime.datetime.fromtimestamp(f[0] / 1000).hour
            rec = hour_stats.setdefault(hh, [0, 0.0, 0])
            rec[0] += 1
            net = float(f[7] or 0.0)
            rec[1] += net
            rec[2] += 1 if net > 0 else 0
    if not hour_stats:
        return "<p class='note'>（无平仓成交）</p>"
    rows = []
    for h in sorted(hour_stats):
        count, total, wins = hour_stats[h]
        avg = total / count
        cls = "pos" if avg >= 0 else "neg"
        rows.append(
            f"<tr><td>{h:02d}:00</td><td class='num'>{count}</td>"
            f"<td class='num {cls}'>{avg:+,.2f}</td>"
            f"<td class='num'>{wins}/{count}</td>"
            f"<td class='num'>{wins / count * 100:.1f}%</td></tr>"
        )
    return (
        "<table class='tbl'><thead><tr><th>小时（本地）</th><th class='num'>笔数</th>"
        "<th class='num'>净盈亏 USDT</th><th class='num'>胜/笔</th><th class='num'>胜率</th>"
        "</tr></thead><tbody>" + "".join(rows) + "</tbody></table>"
    )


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


def _edge_flat(a: dict, b: dict, key: str, tol_bps: float = 5.0) -> bool:
    """相邻两箱体的同侧沿（up=上沿 / low=下沿）价差 ≤ 容差 → 走平。"""
    avg = (float(a[key]) + float(b[key])) / 2.0
    return avg > 0 and abs(float(a[key]) - float(b[key])) / avg * 10000.0 <= tol_bps


def _iron_ceiling(b1: dict, b2: dict, tol_bps: float = 5.0) -> bool:
    return _edge_flat(b1, b2, "up", tol_bps)


def _iron_floor(b1: dict, b2: dict, tol_bps: float = 5.0) -> bool:
    return _edge_flat(b1, b2, "low", tol_bps)

def _touches_from_below(bar_high: float, fib: float, tol_bps: float = 5.0) -> bool:
    return bar_high >= fib - tol_bps / 10000.0 * fib

def _touches_from_above(bar_low: float, fib: float, tol_bps: float = 5.0) -> bool:
    return bar_low <= fib + tol_bps / 10000.0 * fib

def _scan_iron_bg_global(known: list[dict], tol_bps: float, max_boxes: int = 5) -> tuple[str, dict | None, dict | None]:
    """全局前置扫描（rev5.3）— 完整复刻 Rust scan_iron_background。

    FIFO 排出：只看最近 max_boxes 个已知箱体，从最旧三元组往最新扫，
    每步排出最旧箱体，保留**最近一次**命中。

    铁顶/铁底只看**相邻箱体的上沿/下沿**价差（≤ tol_bps），不看箱体内部 K 线。

    命中优先级：collapse → super_up（低点抬高+上沿走平）→ super_down（高点降低+下沿走平）
                → bull_cont（低点抬高+上沿继续抬高）→ bear_cont（高点降低+下沿继续降低）
    返回 (kind, b1, b2)：kind ∈ {super_up, super_down, bull_cont, bear_cont, collapse, flat}
    """
    if not known:
        return ("flat", None, None)

    window = known[-max_boxes:]
    hit: tuple[str, dict, dict] | None = None

    for i in range(2, len(window)):
        b0 = window[i - 2]
        b1 = window[i - 1]
        b2 = window[i]

        ceil_flat = _iron_ceiling(b1, b2, tol_bps)
        floor_flat = _iron_floor(b1, b2, tol_bps)

        # 方向：低点连续抬高 / 高点连续降低
        lows_rising = b1["low"] > b0["low"] and b2["low"] > b1["low"]
        highs_falling = b1["up"] < b0["up"] and b2["up"] < b1["up"]

        # 坍缩箱体：b1/b2 上下沿都走平（箱体重叠）
        collapse = ceil_flat and floor_flat

        if collapse:
            hit = ("collapse", b1, b2)
        elif lows_rising and ceil_flat:
            hit = ("super_up", b1, b2)
        elif highs_falling and floor_flat:
            hit = ("super_down", b1, b2)
        elif lows_rising and b2["up"] > b1["up"]:
            hit = ("bull_cont", b1, b2)
        elif highs_falling and b2["low"] < b1["low"]:
            hit = ("bear_cont", b1, b2)

    if hit is not None:
        return hit
    return ("flat", known[-2] if len(known) >= 2 else None, known[-1])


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

        # === 对这个 runbox：用当时已有的 known boxes 做 scan（FIFO，最多 5 个）===
        prefix = known[: i + 2]
        bg_kind, bg_b1, bg_b2 = _scan_iron_bg_global(prefix, tol_bps)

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

        # rev5.2：场景只由前置 b2 结论得出（L1），不做兜底、不看 runbox 形态
        if bg_kind == "collapse":
            kind = KIND_BTP2_SC5
            label = "五·坍缩箱体"
        elif bg_kind == "bull_cont":
            kind = KIND_BTP2_SC1
            label = "一·多延续"
        elif bg_kind == "super_down":
            kind = KIND_BTP2_SC2
            label = "二·空衰竭"
        elif bg_kind == "bear_cont":
            kind = KIND_BTP2_SC3
            label = "三·空延续"
        elif bg_kind == "super_up":
            kind = KIND_BTP2_SC4
            label = "四·多衰竭"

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


def build_sltp_kind(code: str) -> str:
    """止损/止盈/保本委托归类：'' 表示不是 SL/TP 委托。"""
    code = str(code or "")
    if code.endswith("_sl_be"):
        return "be"
    if code.endswith("_sl"):
        return "sl"
    if code.endswith("_tp"):
        return "tp"
    return ""


def decision_window(boxes: list[list], ts: int, strat: str) -> tuple[int, int]:
    """该笔开仓所依据的决策箱体 x 区间 [箱体起, 箱体止 + 7 根]，用于把决策线画回对应箱体。

    优先同策略箱体：BTP2 取 runbox 内部命中的箱体，BTP1 取箱体收盘后监控窗口命中的箱体。
    找不到时退化为开仓时刻起 1 根 K 线的窄区间。
    """
    best = None
    for bx in boxes:
        kind = int(bx[4])
        if kind == KIND_NONE:
            continue
        if (kind >= KIND_BTP2_SC1) != (strat == "btp2"):
            continue
        if strat == "btp2":
            hit = bx[0] <= ts <= bx[1]
        else:
            hit = bx[1] <= ts <= bx[1] + 7 * BAR_MS
        if hit and (best is None or bx[0] > best[0]):
            best = bx
    if best is None:
        return ts, ts + BOX_MS
    return int(best[0]), int(best[1]) + 7 * BAR_MS


def build_order_lines(
    sym_fills: list[dict],
    sym_orders: list[dict] | None,
    chart_end: int,
    boxes: list[list] | None = None,
) -> list[list]:
    """把每笔持仓区间内实际挂出的 SL/TP/保本委托整理成横线段。

    返回 [ts_start, ts_end, price, kind, strategy, reason, t0, win_start, win_end]：
    - 每条 reduce_only 委托只归属一笔持仓（时间区间包含它、且开仓时刻最新的一笔），
      避免同一委托被多笔同向持仓重复计入；
    - 每笔持仓每类（sl/tp/be）只保留决策后**第一次**挂出的价格，移动止损/追价重挂不重复画线；
    - ts_end 取该笔持仓的平仓时刻（未平仓取图表末端）；
    - win_start/win_end 为该决策所依据箱体的 x 区间，图上按该区间截断绘制。
    """
    cycles: list[tuple[dict | None, dict | None]] = []
    opens: dict[str, list[dict]] = {}
    for f in sym_fills:
        side = str(f.get("side") or "")
        if not f.get("reduce_only"):
            opens.setdefault(side, []).append(f)
        else:
            stack = opens.get(side) or []
            cycles.append((stack.pop() if stack else None, f))
    for stack in opens.values():
        for op in stack:
            cycles.append((op, None))

    # 按 side 建持仓区间，t0 升序；归属时从最新开仓往回找。
    by_side: dict[str, list[tuple[int, int, dict, dict | None]]] = {}
    for op, cl in cycles:
        if op is None:
            continue
        t0 = int(op["ts_ms"])
        t1 = int(cl["ts_ms"]) if cl is not None else int(chart_end)
        by_side.setdefault(str(op.get("side") or ""), []).append((t0, t1, op, cl))
    for lst in by_side.values():
        lst.sort(key=lambda c: c[0])

    lines: dict[tuple, list] = {}
    for o in sym_orders or []:
        if bool(o.get("reduce_only")) is False:
            continue
        kind = build_sltp_kind(str(o.get("reason") or ""))
        if not kind:
            continue
        price = float(o.get("price") or 0.0)
        if price <= 0:
            continue
        ts = int(o.get("ts_ms") or 0)
        side = str(o.get("side") or "")
        owner = None
        for t0, t1, op, cl in reversed(by_side.get(side) or []):
            if t0 - BAR_MS <= ts <= t1:
                owner = (t0, t1, op)
                break
        if owner is None:
            continue
        t0, t1, op = owner
        strat = strategy_of_reason(str(op.get("reason") or ""))
        key = (t0, side, kind)  # 每笔持仓每类委托只留第一次挂出
        rec = lines.get(key)
        reason = str(o.get("reason") or "")
        if rec is None:
            win = decision_window(boxes or [], t0, strat)
            lines[key] = [ts, t1, price, kind, strat, reason, t0, win[0], win[1]]
        elif ts < rec[0]:
            rec[0] = ts
            rec[2] = price
            rec[5] = reason
    return sorted(lines.values(), key=lambda r: (r[0], r[2]))


def build_symbol_data(
    symbol: str,
    raw_bars: list[dict],
    fills: list[dict],
    start_ms: int,
    end_ms: int,
    params: dict,
    orders: list[dict] | None = None,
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
    sym_orders = [o for o in (orders or []) if o.get("symbol") == symbol]
    entry_fills = [f for f in sym_fills if not f.get("reduce_only")]
    boxes = build_boxes(bars, params, entry_fills)
    # BTP2 候选箱体（Python 侧独立实现，用于可视化核对趋势判定）
    try:
        btp2_boxes = build_btp2_boxes(bars)
        boxes.extend(btp2_boxes)
    except Exception:
        pass

    def entry_kind(ts: int) -> int:
        """开仓归属箱体 kind：BTP1 命中箱体收盘后的监控窗口，BTP2 命中 runbox 内部。"""
        best = None
        for bx in boxes:
            kind = int(bx[4])
            if kind == KIND_NONE:
                continue
            if kind >= KIND_BTP2_SC1:
                hit = bx[0] <= ts <= bx[1]
            else:
                hit = bx[1] <= ts <= bx[1] + 7 * BAR_MS
            if hit and (best is None or bx[0] > best[0]):
                best = bx
        return int(best[4]) if best is not None else KIND_NONE

    # 按 (symbol, side) 配对开平仓：多空可同时持仓，不能只用一个 opened 变量。
    cycles: list[tuple[dict, dict | None]] = []
    opens: dict[str, list[dict]] = {}
    for f in sym_fills:
        side = str(f.get("side") or "")
        if not f.get("reduce_only"):
            opens.setdefault(side, []).append(f)
        else:
            stack = opens.get(side) or []
            cycles.append((stack.pop() if stack else None, f))
    chart_end = int(bars[-1]["ts_ms"]) if bars else end_ms
    for stack in opens.values():
        for op in stack:
            cycles.append((op, None))

    links = []
    close_net: dict[int, float] = {}
    for op, cl in cycles:
        if op is None:
            continue
        if cl is None:
            end_ts = chart_end
            net = 0.0
        else:
            end_ts = int(cl["ts_ms"])
            net = (
                float(cl.get("pnl") or 0.0)
                - float(op.get("fee") or 0.0)
                - float(cl.get("fee") or 0.0)
            )
            close_net[int(cl["ts_ms"])] = net
        links.append(
            [int(op["ts_ms"]), end_ts, float(op.get("price") or 0.0), net]
        )

    # 每笔持仓的实际委托线（止损 / 止盈 / 保本），来自回测的 orders 明细。
    order_lines = build_order_lines(sym_fills, sym_orders, chart_end, boxes)

    # 策略归属：按开仓 reason 前缀判定，平仓继承其开仓策略。
    strategy_stats: dict[str, list] = {}
    last_open: dict[str, dict] = {}
    for f in sym_fills:
        side = str(f.get("side") or "")
        is_open = not f.get("reduce_only")
        if is_open:
            strat = strategy_of_reason(str(f.get("reason") or ""))
            last_open[side] = f
        else:
            op = last_open.get(side)
            strat = strategy_of_reason(
                str((op or {}).get("reason") or f.get("reason") or "")
            )
        rec = strategy_stats.setdefault(strat, [0, 0, 0, 0.0])
        if is_open:
            rec[0] += 1
        else:
            rec[1] += 1
            net = close_net.get(int(f["ts_ms"]), 0.0)
            rec[3] += net
            if net > 0:
                rec[2] += 1

    fill_rows = []
    last_open = {}
    for f in sym_fills:
        is_open = not f.get("reduce_only")
        side = str(f.get("side") or "")
        reason = str(f.get("reason") or "")
        if is_open:
            strat = strategy_of_reason(reason)
            last_open[side] = f
        else:
            op = last_open.get(side)
            strat = strategy_of_reason(str((op or {}).get("reason") or reason))
        raw_ts = int(f["ts_ms"])
        # 开仓标记用入场 K 线开盘时刻，避免报告视觉上晚 1 分钟。
        ts = int(f.get("opened_ms") or raw_ts) if is_open else raw_ts
        size = float(f.get("size") or 0.0)
        price = float(f.get("price") or 0.0)
        lev = float(f.get("leverage") or 100.0)
        notional = size * price
        margin = notional / lev if lev > 0 else 0
        signals = str(f.get("signals") or "")
        # [13] 该笔开仓所依据的决策箱体区间（图上把入场价线画回该箱体）
        win = decision_window(boxes, ts, strat) if is_open else None
        fill_rows.append(
            [
                ts,
                side,
                1 if is_open else 0,
                price,
                float(f.get("pnl") or 0.0),
                reason,
                entry_kind(raw_ts) if is_open else -1,
                close_net.get(raw_ts, 0.0) if not is_open else 0.0,
                size,       # [8] 合约张数/币数量
                notional,   # [9] 名义金额 USDT
                margin,     # [10] 保证金 USDT
                signals,    # [11] 触发信号 id 列表
                strat,      # [12] 策略归属 btp1 / btp2
                list(win) if win else None,  # [13] 决策箱体区间 [起, 止]
                "" if is_open else exit_source_label(reason, strat),  # [14] 离场来源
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
        "orderLines": order_lines,
        "strategyStats": strategy_stats,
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
<title>回测报告 · 箱体分类 + 重力箱体 + RSI/KDJ</title>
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
/* ---- 汇总表：可换行 + 悬停高亮 + 分组行 ---- */
.tbl tbody tr:hover{background:#f8fbff}
.tbl .num{text-align:right;font-variant-numeric:tabular-nums}
.tbl .wrap{text-align:left;white-space:normal;min-width:340px;line-height:1.45}
.tbl .rc-cn{color:#0f172a;font-weight:600}
.tbl .rc-en{color:#94a3b8;font-size:11px;margin-top:1px}
.tbl .rc-code{color:#64748b;font-size:10.5px;font-family:ui-monospace,Consolas,monospace;margin-top:1px}
.tbl tr.grp td{background:#f1f5f9;color:#334155;font-weight:700;text-align:left;border-top:1px solid #e2e8f0}
.tbl tr.grp .grp-sum{float:right;font-weight:500;color:#64748b;font-size:11px}
.tbl tr.total td{background:#f8fafc;font-weight:700;border-top:2px solid #e2e8f0}
.tbl .side{color:#475569;text-align:center}
.tbl .barcell{width:130px;padding-right:12px}
.tbl .mbar{display:block;height:7px;border-radius:4px;background:linear-gradient(90deg,#93c5fd,#2563eb)}
.tbl-reason .strat{white-space:nowrap}
.tag{display:inline-block;font-size:10.5px;font-weight:700;padding:1px 7px;border-radius:999px;letter-spacing:.3px}
.tag-btp1{background:#e0f2fe;color:#0369a1}.tag-btp2{background:#fce7f3;color:#be185d}
.strat-chips{display:inline-flex;gap:6px;align-items:center}
.strat-chip{font-size:11px;padding:2px 8px;border-radius:999px;border:1px solid #e2e8f0;background:#f8fafc;color:#475569}
</style></head><body>
<h1>回测报告 · __TITLE__</h1>
<div class='sub'>__SUBTITLE__</div>
<div class='stats'>__STATS__</div>
<section class='panel'><div class='head'><h2>权益曲线</h2><span class='stat-line'>逐根 1m 结算（含未实现盈亏）· 虚线=起始权益</span></div>__EQUITY__</section>
<div class='legend'>
  <b>5m 箱体</b>
  <span><i class='sq' style='border-color:#0ea5e9;background:rgba(14,165,233,.08)'></i>严格突破（BTP1）</span>
  <span><i class='sq' style='border-color:#f59e0b;background:rgba(245,158,11,.08)'></i>近突破（BTP1）</span>
  <span><i class='sq' style='border-color:#0d9488;background:rgba(13,148,136,.08)'></i>末根破沿（BTP1）</span>
  <span><i class='sq' style='border-color:#94a3b8;background:rgba(148,163,184,.06)'></i>无信号（底层永远显示）</span>
  <span><i class='sq' style='border-color:#22c55e;background:rgba(34,197,94,.10)'></i>BTP2·一·多延续（三箱体抬高、无铁顶 → 多）</span>
  <span><i class='sq' style='border-color:#e11d48;background:rgba(225,29,72,.10)'></i>BTP2·二·空衰竭（三箱体下跌 + 铁底 → 多）</span>
  <span><i class='sq' style='border-color:#64748b;background:rgba(100,116,139,.10)'></i>BTP2·三·空延续（三箱体下跌、无铁底 → 空）</span>
  <span><i class='sq' style='border-color:#0891b2;background:rgba(8,145,178,.10)'></i>BTP2·四·多衰竭（三箱体抬高 + 铁顶 → 空）</span>
  <b>重力节点</b>
  <span><i class='sq' style='border-color:#db2777;background:rgba(219,39,119,.06)'></i>前两根已收盘 15m 合并大箱体</span>
  <b>标记</b>
  <span><i class='tri'></i>开仓（按箱体类型着色）</span>
  <span><i class='sq' style='border-color:#16a34a;border-style:dashed'></i>开仓委托价（多绿/空红虚线）</span>
  <span><i class='sq' style='border-color:#ef4444;border-style:dashed'></i>止损委托线</span>
  <span><i class='sq' style='border-color:#10b981;border-style:dashed'></i>止盈委托线</span>
  <span><i class='sq' style='border-color:#3b82f6;border-style:dashed'></i>保本止损线</span>
  <span><i class='sq' style='border-color:#2563eb;border-style:solid'></i>决策修正离场线（彩色实线）</span>
  <span><i class='dot' style='background:#16a34a'></i>止盈</span>
  <span><i class='dot' style='background:#dc2626'></i>止损</span>
  <span><i class='dot' style='background:#2563eb'></i>保本</span>
  <span><i class='dot' style='background:#f59e0b'></i>指标离场</span>
</div>
__PANELS__
<section class='panel'><div class='head'><h2>策略汇总</h2><span class='stat-line'>策略归属按开仓 reason 前缀判定；净盈亏 = 毛盈亏 − 开/平手续费</span></div>__STRATEGY_TABLE__</section>
<section class='panel'><div class='head'><h2>平仓原因汇总</h2><span class='stat-line'>按“策略 × 平仓原因”分组，净盈亏 = 毛盈亏 − 开/平手续费</span></div>__REASON_TABLE__</section>
<section class='panel'><div class='head'><h2>规则触发汇总</h2><span class='stat-line'>全部决策规则（中文 / English / code），按模块分组，未触发的规则列在表尾</span></div>__SUMMARY_TABLE__</section>
<section class='panel'><div class='head'><h2>小时胜率分布</h2><span class='stat-line'>按平仓成交时刻的本地小时分桶，净盈亏 = 毛盈亏 − 平仓手续费</span></div>__HOUR_TABLE__</section>
<div class='note'>5m 箱体=5 根已收盘 1m；严格/近突破/末根破沿按 Rust btp1 同口径分类。BTP2 只按 L1 前置情景着色（一·多延续 / 二·空衰竭 / 三·空延续 / 四·多衰竭）。5m 底层箱体永远显示，不受策略开关影响。重力节点大箱体=节点前两根已收盘 15m 的合并上下沿。RSI(6/12/24)/KDJ(9,3,3) 为 1m 决策口径（120 根预热）。平仓圆点旁数字 = 该笔净盈亏（毛盈亏 − 开/平手续费），绿盈红亏。开仓价线=多绿/空红虚线；红/绿/蓝虚线分别是该笔持仓实际挂出的止损/止盈/保本委托价。所有决策线（开仓价 + 止损/止盈/保本）只画在做出该决策的箱体范围内（箱体起 → 箱体收盘后 7 根）；每笔持仓每类委托只显示决策后第一次挂出的价格，移动止损/追价重挂不重复画线，悬停可看首次挂出时刻与持仓结束时刻。勾选 BTP1 / BTP2 开关后，只显示该策略的箱体、开平仓标记与止损止盈委托线。悬停可看 OHLC 与振幅。滚轮缩放、拖拽平移、周期按钮切换 1m/5m/15m、窗口按钮切换时间跨度。</div>
<script>
const DATA=__DATA__;
const STATE={};
const TF={'1m':60000,'5m':300000,'15m':900000};
const KIND_NONE=3;
const KIND_COLORS=['#0ea5e9','#f59e0b','','#94a3b8','#0d9488','','','','','',
  '#22c55e','#e11d48','#64748b','#0891b2'];
const KIND_CN=['严格突破','近突破','','无信号','末根破沿','','','','','',
  '一·多延续','二·空衰竭','三·空延续','四·多衰竭'];
const SLTP_COLORS={sl:'#ef4444',tp:'#10b981',be:'#3b82f6'};
const SLTP_DASH={sl:'5 3',tp:'5 3',be:'2 4'};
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
  for(const ol of (d.orderLines||[])){if(ol[1]>=ws0&&ol[0]<we0){lo=Math.min(lo,ol[2]);hi=Math.max(hi,ol[2])}}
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
  // ====== 策略级筛选：勾选 BTP1 / BTP2 决定该策略的开平仓与委托线是否显示 ======
  const stratOn=f=>!!(f&&(f[12]==='btp2'?s.btp2:s.btp1));
  // 决策线统一画在“做出该决策的箱体”范围内：ol[7]/ol[8] = 箱体起 / 箱体止+7 根。
  // 不再按整段持仓铺线，避免多条线横穿全图分不清归属。
  const winX=(a,b)=>{const x1=Math.max(tx(a),L),x2=Math.min(tx(b),L+PW);return [x1,x2]};
  const sltpLast={};
  for(const ol of (d.orderLines||[])){
    const key=ol[6]+'|'+ol[3];
    if(!sltpLast[key]||ol[0]>sltpLast[key][0])sltpLast[key]=ol;
  }
  for(const ol of (d.orderLines||[])){
    const t0=ol[0],t1=ol[1],px=ol[2],kind=ol[3],strat=ol[4],code=ol[5];
    const wa=ol[7]==null?t0:ol[7],wb=ol[8]==null?t1:ol[8];
    if(strat==='btp2'?!s.btp2:!s.btp1)continue;
    if(wb<ws0||wa>=we0)continue;
    const [x1,x2]=winX(wa,wb);
    if(x2<=x1)continue;
    const isLast=sltpLast[ol[6]+'|'+kind]===ol;
    const col=SLTP_COLORS[kind]||'#64748b',tag=kind==='sl'?'SL':kind==='tp'?'TP':'BE';
    const kindCn=kind==='sl'?'止损':kind==='tp'?'止盈':'保本';
    parts.push('<g><title>'+kindCn+'（决策后首次挂出）'+fmtP(px)+' · 决策箱体 '+fmtTime(wa)+'~'+fmtTime(wb)+' · 挂出 '+fmtTime(t0)+'，持仓至 '+fmtTime(t1)+' · '+code+'</title>');
    line(parts,x1,y(px),x2,y(px),col,isLast?2.2:1.4,SLTP_DASH[kind]||'5 3',isLast?0.95:0.7);
    if(x2-x1>14)parts.push('<text x="'+(x2-1)+'" y="'+(y(px)+(kind==='sl'?-3:10))+'" text-anchor="end" font-size="8.5" font-weight="700" fill="'+col+'" stroke="#fff" stroke-width="2" paint-order="stroke">'+tag+'</text>');
    parts.push('</g>');
  }
  for(const lk of d.links){
    const ot=lk[0],ct=lk[1],pr=lk[2];
    if(ct<ws0||ot>=we0)continue;
    const cf0=d.fills.find(f=>f[0]===ct&&f[2]===0);
    // 开仓 fill 的时间戳可能是该根开盘，链接里存的是成交时刻，允许 1 根内的偏移。
    const of0=d.fills.find(f=>f[2]===1&&f[0]<=ot&&ot-f[0]<=180000&&Math.abs(f[3]-pr)<1e-6);
    if(!stratOn(cf0||of0))continue;
    const side=cf0?cf0[1]:(of0?of0[1]:'long');
    const cf=cf0;
    // 止盈/止损成交已有委托线，不重复画决策修正线。
    if(cf&&cf[5]&&!cf[5].endsWith('_tp')&&!cf[5].endsWith('_sl')){
      const mcol=EXIT_COLORS[cf[5]]||'#64748b';
      let start=modStartTs(d,ct),mpx=cf[3];
      if(cf[5]==='btp1_sl_be'||cf[5]==='btp1_be_exit'){
        mpx=side==='long'?pr*1.003:pr*0.997;
      }
      const mx1=Math.max(tx(start),L),mx2=Math.min(tx(ct),L+PW);
      if(mx2>mx1)line(parts,mx1,y(mpx),mx2,y(mpx),mcol,2.6,null,0.95);
    }
  }
  // 每笔开仓的委托价线：同样只画在做出该决策的箱体上（f[13] = [箱体起, 箱体止+7 根]）。
  for(const f of d.fills){
    if(f[2]!==1||!stratOn(f))continue;
    const ot=f[0],side=f[1],pr=f[3],win=f[13]||[ot,ot+300000];
    if(win[1]<ws0||win[0]>=we0)continue;
    const [x1,x2]=winX(win[0],win[1]);
    if(x2<=x1)continue;
    const ecol=side==='long'?'#16a34a':'#dc2626';
    parts.push('<g><title>'+fmtTime(ot)+' 开仓 '+fmtP(pr)+' · '+(side==='long'?'多':'空')+' · 决策箱体 '+fmtTime(win[0])+'~'+fmtTime(win[1])+'</title>');
    line(parts,x1,y(pr),x2,y(pr),ecol,2.2,'6 3',0.95);
    parts.push('</g>');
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
    const size=f[8]||0,notional=f[9]||0,margin=f[10]||0,src=f[11]||'',strat=f[12]||'btp1';
    const exitSrc=f[14]||'';
    if(ts<ws0||ts>=we0)continue;
    if(!stratOn(f))continue;
    const xc=tx(ts+30000),yy=y(price);
    const stratTag=' ['+strat.toUpperCase()+']';
    const srcTag=src?(' 信号='+src):'';
    const moneyTag=open?(' 名义='+notional.toFixed(0)+'U 保证金='+margin.toFixed(0)+'U 数量='+size.toFixed(2)):'';
    const tip=fmtTime(ts)+' '+(open?'开仓':'平仓')+' '+side+stratTag+srcTag+' 价'+fmtP(price)+moneyTag+(open?'':' 毛盈亏'+pnl.toFixed(2)+' 净盈亏'+Number(net||0).toFixed(2))+(open?'':' 离场来源='+exitSrc)+' '+reason;
    if(open){const up=side==='long';const col=KIND_COLORS[kind>=0?kind:3];const ay=y(price)+(up?12:-12);
      const pts=up?[(xc)+','+(ay-7),(xc-7)+','+(ay+7),(xc+7)+','+(ay+7)]:[(xc)+','+(ay+7),(xc-7)+','+(ay-7),(xc+7)+','+(ay-7)];
      parts.push('<g><title>'+tip+'</title><polygon points="'+pts.join(' ')+'" fill="'+col+'" stroke="#fff" stroke-width="1"/>');
      // marker 旁边标保证金（如 "100U"），便于一眼看出委托金额
      const mTag=margin>=1000?(margin/1000).toFixed(1)+'kU':margin.toFixed(0)+'U';
      const mx=xc+9, my=up?ay-10:ay+16;
      parts.push('<text x="'+mx+'" y="'+my+'" font-size="9" font-weight="700" fill="'+col+'" stroke="#fff" stroke-width="2" paint-order="stroke">'+mTag+'</text>');
      // 策略来源标签：BTP1 蓝 / BTP2 粉
      const sx=mx, sy=my+(up?9:-9);
      parts.push('<text x="'+sx+'" y="'+sy+'" font-size="7" font-weight="700" fill="'+(strat==='btp2'?'#be185d':'#0369a1')+'">'+strat.toUpperCase()+'</text>');
      parts.push('</g>');
    }else{
      const col=EXIT_COLORS[reason]||EXIT_COLORS[reason.replace(/^btp2/,'btp1')]||'#64748b';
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
    else if(pKey==='btp2')cb.checked=s.btp2;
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
        strat_stats = data[sym].get("strategyStats") or {}
        chips = []
        for strat in ("btp1", "btp2"):
            rec = strat_stats.get(strat)
            if not rec:
                chips.append(
                    f"<span class='strat-chip'>{strat.upper()} · 无成交</span>"
                )
                continue
            opens, closes, wins_s, net_s = rec
            scls = "pos" if net_s >= 0 else "neg"
            chips.append(
                f"<span class='strat-chip'>{strat.upper()} · 开 {opens} / 平 {closes} · "
                f"<b class='{scls}'>{net_s:+,.2f}</b></span>"
            )
        strat_chips = "".join(chips)
        panels.append(
            f"""<section class='panel' data-sym='{sym}'>
  <div class='head'><h2>{sym}</h2>
    <span class='stat-line'>平仓 {len(close_fills)} 笔 · 胜 {wins} / 负 {losses} · <b class='{cls}'>{net:,.2f} USDT</b></span>
    <span class='strat-chips'>{strat_chips}</span>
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
    <span class='lbl'>策略显隐 <label class='parent-cb'><input type='checkbox' data-parent='btp1' checked><b>BTP1</b></label></span>
    <button class='chip on' data-kind='0' data-parent='btp1'><i style='background:#0ea5e9'></i>严格突破</button>
    <button class='chip on' data-kind='1' data-parent='btp1'><i style='background:#f59e0b'></i>近突破</button>
    <button class='chip on' data-kind='4' data-parent='btp1'><i style='background:#0d9488'></i>末根破沿</button>
    <button class='chip' data-kind='3' data-parent='btp1'><i style='background:#94a3b8'></i>无信号</button>
    <span class='sep'></span>
    <label class='parent-cb'><input type='checkbox' data-parent='btp2' checked><b>BTP2</b></label>
    <button class='chip on' data-kind='10' data-parent='btp2'><i style='background:#22c55e'></i>一·多延续</button>
    <button class='chip on' data-kind='11' data-parent='btp2'><i style='background:#e11d48'></i>二·空衰竭</button>
    <button class='chip on' data-kind='12' data-parent='btp2'><i style='background:#64748b'></i>三·空延续</button>
    <button class='chip on' data-kind='13' data-parent='btp2'><i style='background:#0891b2'></i>四·多衰竭</button>
    <span class='sep'></span>
    <label class='parent-cb'><input type='checkbox' data-parent='grav' checked><b>重力节点</b></label>
    <span class='sep'></span>
    <label class='parent-cb'><input type='checkbox' data-parent='fib' checked><b>斐波那契</b></label>
    <span class='hint'>勾选策略 = 该策略的箱体 + 开平仓标记 + 止损/止盈委托线；5m 底层箱体永远显示</span>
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
            sym,
            bars,
            result.get("fills", []),
            start_ms,
            end_ms,
            param_map.get(sym, {}),
            result.get("orders"),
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

    # ---- 策略 / 原因 / 规则 / 小时汇总 ----
    strategy_table = build_strategy_table(data)
    reason_table = build_reason_table(data)
    rule_table = build_rule_table(result.get("decision_counts") or {})
    hour_table = build_hour_table(data)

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
        .replace("__STRATEGY_TABLE__", strategy_table) \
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
            sym,
            bars,
            result.get("fills", []),
            start_ms,
            end_ms,
            param_map.get(sym, {}),
            result.get("orders"),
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

    strategy_table = build_strategy_table(data)
    reason_table = build_reason_table(data)
    summary_table = build_rule_table(result.get("decision_counts") or {})
    hour_table = build_hour_table(data)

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
        .replace("__STRATEGY_TABLE__", strategy_table)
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
