//! 入场：只产出 Signal / 入场意图，不参与持仓管理（离场在 exit.rs）。

use super::*;
use crate::types::OrderIntent;

/// 同向持仓闸门结论。
pub(super) enum GateDecision {
    /// BTP2 自身已有同向 slice：不再加仓，自家残留入场挂单已撤销。
    Blocked,
    /// 自家无持仓，且已有同价位入场挂单在途：不重发（挂单价冻结）。
    Pending,
    /// 允许开仓：过期入场挂单与孤儿平仓挂单已撤（见 `entry_gate` 注释）。
    Allow,
}

/// 同向**同策略**持仓闸门 + 挂单维护（对齐 BTP1 P6 的策略内口径）。
///
/// - 只拦 BTP2 自己的 slice（`strategy == "btp2"`）：BTP1 与 BTP2 同向持仓互不阻塞，
///   各自独立计数（与信号聚合层「同币同向多 Signal 全部保留」一致）。
/// - 闸门生效时只清自家（`btp2_` 前缀）入场挂单，绝不动保护单。
/// - 孤儿 reduce_only 单的判定必须是「既无自家 slice、也无同向净仓」：
///   账本漂移（slice 未记账但净仓存在）时，自家旧 SL/TP 可能是净仓仅存的保护单，
///   保留不撤（reduce_only 语义下多挂无害，成交数量自动夹到净仓）。
pub(super) fn entry_gate(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    entry_price: f64,
    out: &mut Vec<OrderIntent>,
) -> GateDecision {
    let held_self = snapshot.strategy_positions.iter().any(|p| {
        p.strategy == "btp2" && p.symbol == symbol && p.side == side && p.qty > 0.0
    });
    let held_net = snapshot
        .positions
        .iter()
        .any(|p| p.symbol == symbol && p.side == side && p.size > 0.0);

    let mut pending_same = false;
    for o in snapshot
        .open_orders
        .iter()
        .filter(|o| o.symbol == symbol && o.reason.starts_with("btp2_"))
    {
        if held_self {
            if !o.reduce_only {
                push_cancel(out, o, "btp2_entry_cancel", false);
            }
            continue;
        }
        if o.reduce_only {
            if o.side == side && !held_net {
                push_cancel(out, o, "btp2_orphan_exit_cancel", true);
            }
            continue;
        }
        let same_price = (o.price - entry_price).abs() <= entry_price * 1e-4;
        if o.side == side && same_price {
            pending_same = true;
            continue;
        }
        push_cancel(out, o, "btp2_entry_cancel", false);
    }

    if held_self {
        GateDecision::Blocked
    } else if pending_same {
        GateDecision::Pending
    } else {
        GateDecision::Allow
    }
}

/// 产出一条撤单意图（order_type 恒为 limit：执行层按 symbol/side/price/size 匹配目标单）。
fn push_cancel(
    out: &mut Vec<OrderIntent>,
    o: &crate::types::OpenOrder,
    reason: &str,
    reduce_only: bool,
) {
    out.push(OrderIntent {
        symbol: o.symbol.clone(),
        side: o.side,
        action: "cancel".into(),
        order_type: "limit".into(),
        price: o.price,
        size: o.size,
        reduce_only,
        reason: reason.into(),
        leverage: 0.0,
        signals: Vec::new(),
    });
}

/// L1 前置情景 → 方向（只在这里定向）。
pub(super) fn l1_side(kind: &IronBgKind) -> Option<Side> {
    match kind {
        IronBgKind::BullCont | IronBgKind::SuperDown => Some(Side::Long),
        IronBgKind::BearCont | IronBgKind::SuperUp => Some(Side::Short),
        IronBgKind::Flat | IronBgKind::Collapse => None,
    }
}

pub(super) fn l1_reason(kind: &IronBgKind) -> Option<&'static str> {
    match kind {
        IronBgKind::BullCont => Some(REASON_SC1),
        IronBgKind::SuperDown => Some(REASON_SC2),
        IronBgKind::BearCont => Some(REASON_SC3),
        IronBgKind::SuperUp => Some(REASON_SC4),
        _ => None,
    }
}

pub(super) fn form_reason(form: RunForm) -> &'static str {
    match form {
        RunForm::BreakoutUp => REASON_FORM_BREAK_UP,
        RunForm::BreakoutDown => REASON_FORM_BREAK_DN,
        RunForm::MidReturnYinYang => REASON_FORM_MID_YY,
        RunForm::MidReturnYangYin => REASON_FORM_MID_YYANG,
        RunForm::SlopeUp => REASON_FORM_SLOPE_UP,
        RunForm::SlopeDown => REASON_FORM_SLOPE_DN,
        RunForm::Undefined => REASON_FORM_UNDEF,
    }
}

/// L3 决策矩阵：返回 (方向, 是否贴价)。
///
/// | L1 | 越界·上破 | 越界·下破 | 中位·先阴后阳 | 中位·先阳后阴 | 斜向上 | 斜向下 |
/// |----|----------|----------|--------------|--------------|--------|--------|
/// | 多 | 贴价多   | 不做     | 挂多         | 不做         | 挂多   | 不做   |
/// | 空 | 不做     | 贴价空   | 不做         | 挂空         | 不做   | 挂空   |
/// | 无 | 贴价多*  | 贴价空*  | 不做         | 不做         | 不做   | 不做   |
///
/// *无前置情景时越界方向必须与触发 K 线阴阳一致。
pub(super) fn decide(l1: Option<Side>, form: RunForm, trigger: &Candle) -> Option<(Side, bool)> {
    match l1 {
        Some(Side::Long) => match form {
            RunForm::BreakoutUp => Some((Side::Long, true)),
            RunForm::MidReturnYinYang | RunForm::SlopeUp => Some((Side::Long, false)),
            _ => None,
        },
        Some(Side::Short) => match form {
            RunForm::BreakoutDown => Some((Side::Short, true)),
            RunForm::MidReturnYangYin | RunForm::SlopeDown => Some((Side::Short, false)),
            _ => None,
        },
        None => match form {
            RunForm::BreakoutUp if trigger.close > trigger.open => Some((Side::Long, true)),
            RunForm::BreakoutDown if trigger.close < trigger.open => Some((Side::Short, true)),
            _ => None,
        },
    }
}

/// 越界路径的触发 K 线：k2 也越界则取 k2，否则 k1。
pub(super) fn breakout_bar_for<'a>(form: RunForm, k1: &'a Candle, k2: &'a Candle, vbox: &VBox) -> &'a Candle {
    match form {
        RunForm::BreakoutUp => {
            if k2.high > vbox.up {
                k2
            } else {
                k1
            }
        }
        RunForm::BreakoutDown => {
            if k2.low < vbox.low {
                k2
            } else {
                k1
            }
        }
        _ => k2,
    }
}

/// 长影回收：长影 + 收盘回落到 50% 错误一侧 → 假突破，不入场。
pub(super) fn is_shadow_rejected(bar: &Candle, vf50: f64, side: Side, ratio: f64) -> bool {
    let body = (bar.close - bar.open).abs();
    let shadow = (bar.high - bar.low) - body;
    let long_shadow = shadow > ratio * body;
    if !long_shadow {
        return false;
    }
    match side {
        Side::Long => bar.close <= vf50,
        Side::Short => bar.close >= vf50,
    }
}

pub(super) fn take_profit(side: Side, entry: f64, stop: f64, tp_r: f64) -> Option<f64> {
    let risk = (entry - stop).abs();
    if risk <= 0.0 {
        return None;
    }
    let tp = match side {
        Side::Long => entry + tp_r * risk,
        Side::Short => entry - tp_r * risk,
    };
    match side {
        Side::Long if tp > entry => Some(tp),
        Side::Short if tp < entry => Some(tp),
        _ => None,
    }
}

/// 最近 n 根**已收盘** 5m 箱体的周期加权平均振幅。
///
/// 权重 w_i = i + 1（越新权重越大），
/// mean = Σ w_i·A_i / Σ w_i，σ = sqrt(Σ w_i·(A_i − mean)² / Σ w_i)，A_i = up − low。
pub(super) fn amp_stats_5m(boxes: &[Box], n: usize) -> Option<AmpStats> {
    if n == 0 || boxes.len() < n {
        return None;
    }
    let win = &boxes[boxes.len() - n..];
    let mut wsum = 0.0;
    let mut acc = 0.0;
    for (i, b) in win.iter().enumerate() {
        let w = (i + 1) as f64;
        wsum += w;
        acc += w * (b.up - b.low);
    }
    let mean = acc / wsum;
    if !mean.is_finite() || mean <= 0.0 {
        return None;
    }
    let mut var = 0.0;
    for (i, b) in win.iter().enumerate() {
        let w = (i + 1) as f64;
        let d = (b.up - b.low) - mean;
        var += w * d * d;
    }
    Some(AmpStats { mean, sigma: (var / wsum).sqrt() })
}

/// 4.1 初始化：k1/k2 极值；高度不足 vbox_min_ratio × ref 时以中点垫高到 ref。
pub(super) fn build_vbox(k1: &Candle, k2: &Candle, ref_amp: f64, min_ratio: f64) -> VBox {
    let mut up = k1.high.max(k2.high);
    let mut low = k1.low.min(k2.low);
    if up - low < min_ratio * ref_amp {
        let mid = (up + low) / 2.0;
        up = mid + ref_amp / 2.0;
        low = mid - ref_amp / 2.0;
    }
    VBox { up, low }
}

/// 4.2 越界判定：k1、k2 各自独立；有 L1 时再看触发 bar 收盘是否破 b2。
pub(super) fn detect_breakout(
    k1: &Candle,
    k2: &Candle,
    vbox: &VBox,
    has_l1: bool,
    b2: &Box,
) -> RunForm {
    let up_break = k1.high > vbox.up
        || k2.high > vbox.up
        || (has_l1 && (k1.close > b2.up || k2.close > b2.up));
    let dn_break = k1.low < vbox.low
        || k2.low < vbox.low
        || (has_l1 && (k1.close < b2.low || k2.close < b2.low));

    match (up_break, dn_break) {
        (true, true) => {
            // 双向都成立（宽幅 bar）：用收盘位置定向
            if k2.close >= (vbox.up + vbox.low) / 2.0 {
                RunForm::BreakoutUp
            } else {
                RunForm::BreakoutDown
            }
        }
        (true, false) => RunForm::BreakoutUp,
        (false, true) => RunForm::BreakoutDown,
        (false, false) => RunForm::Undefined,
    }
}

/// 6.1 判定顺序：中位回归 → 斜向上 → 斜向下（越界已在 detect_breakout 处理）。
pub(super) fn classify_runbox_form(k1: &Candle, k2: &Candle, last: f64, vf50: f64, tol_mid: f64) -> RunForm {
    let open1 = k1.open;
    let c1 = k1.close;
    let c2 = k2.close;

    let near_open = (open1 - vf50).abs() <= tol_mid;
    let near_last = (last - vf50).abs() <= tol_mid;
    if near_open && near_last {
        if c1 < open1 && c2 > c1 {
            return RunForm::MidReturnYinYang;
        }
        if c1 > open1 && c2 < c1 {
            return RunForm::MidReturnYangYin;
        }
    }
    if c2 > open1 && last >= vf50 && k2.low >= k1.low {
        return RunForm::SlopeUp;
    }
    if c2 < open1 && last <= vf50 && k2.high <= k1.high {
        return RunForm::SlopeDown;
    }
    RunForm::Undefined
}

pub(super) fn calc_atr(candles: &[Candle], n: usize) -> f64 {
    let n = n.min(candles.len());
    let start = candles.len() - n;
    let mut sum = 0.0;
    for c in &candles[start..] {
        sum += c.high - c.low;
    }
    sum / n as f64
}

pub(super) fn collect_known_boxes(candles: &[Candle], now_ms: i64) -> Vec<Box> {
    let block = BOX_MS;
    let mut result = Vec::new();

    let last_complete = now_ms.div_euclid(block) * block;
    let first = candles[0].ts_ms.div_euclid(block) * block;

    let mut cur_start = first;
    while cur_start + block <= last_complete {
        let idx = candles.partition_point(|c| c.ts_ms < cur_start);
        let end_idx = candles.partition_point(|c| c.ts_ms < cur_start + block);
        if end_idx - idx >= BOX_BARS {
            let bars = candles[idx..end_idx].to_vec();
            let mut low = f64::INFINITY;
            let mut up = f64::NEG_INFINITY;
            for c in &bars {
                low = low.min(c.low);
                up = up.max(c.high);
            }
            result.push(Box { low, up, start_ms: cur_start, end_ms: cur_start + block, bars });
        }
        cur_start += block;
    }
    result
}

pub(super) fn get_running_box(candles: &[Candle], now_ms: i64) -> Option<Box> {
    let block = BOX_MS;
    let start = now_ms.div_euclid(block) * block;
    let idx = candles.partition_point(|c| c.ts_ms < start);
    let end_idx = candles.partition_point(|c| c.ts_ms < start + block);
    let bars = candles[idx..end_idx].to_vec();
    if bars.is_empty() {
        return None;
    }
    let mut low = f64::INFINITY;
    let mut up = f64::NEG_INFINITY;
    for c in &bars {
        low = low.min(c.low);
        up = up.max(c.high);
    }
    Some(Box { low, up, start_ms: start, end_ms: start + block, bars })
}

pub(super) fn bps_diff(a: f64, b: f64) -> f64 {
    let avg = (a + b) / 2.0;
    if avg <= 0.0 { f64::INFINITY } else { (a - b).abs() / avg * 10000.0 }
}

/// 相邻两箱体的上沿走平（价差 ≤ 容差）→ 铁顶。
pub(super) fn iron_ceiling(b1: &Box, b2: &Box, tol_bps: f64) -> bool {
    bps_diff(b1.up, b2.up) <= tol_bps
}

/// 相邻两箱体的下沿走平（价差 ≤ 容差）→ 铁底。
pub(super) fn iron_floor(b1: &Box, b2: &Box, tol_bps: f64) -> bool {
    bps_diff(b1.low, b2.low) <= tol_bps
}

/// 前置扫描：涨跌势判定。
///
/// 扫描顺序 = 先进先出排出：只看最近 `SCAN_MAX_BOXES` 个已知箱体，
/// 从最旧的三元组开始，每步排出最旧的箱体（越早的箱体越早排出），
/// 保留**最近一次**命中（较新的形态覆盖较旧的形态）。
///
/// 铁顶 / 铁底只看**相邻箱体的上沿 / 下沿**价差（≤ tolerance_bps），不看箱体内部 K 线。
///
/// 命中优先级（同一组三元体内）：
///   Collapse（b1/b2 上下沿都走平）→ SuperUp（低点抬高 + 上沿走平）
///   → SuperDown（高点降低 + 下沿走平）→ BullCont（低点抬高 + 上沿继续抬高）
///   → BearCont（高点降低 + 下沿继续降低）
pub(super) fn scan_iron_background(boxes: &[Box], tol_bps: f64) -> IronBg {
    let fallback = || IronBg {
        kind: IronBgKind::Flat,
        b1: if boxes.len() >= 2 { Some(boxes[boxes.len() - 2].clone()) } else { None },
        b2: boxes.last().cloned(),
    };
    if boxes.len() < 3 {
        return fallback();
    }

    let start = boxes.len() - SCAN_MAX_BOXES.min(boxes.len());
    let win = &boxes[start..];

    let mut hit: Option<IronBg> = None;
    for i in 2..win.len() {
        let b0 = &win[i - 2];
        let b1 = &win[i - 1];
        let b2 = &win[i];

        let ceil_flat = iron_ceiling(b1, b2, tol_bps);
        let floor_flat = iron_floor(b1, b2, tol_bps);

        // 方向判定：低点连续抬高 / 高点连续降低
        let lows_rising = b1.low > b0.low && b2.low > b1.low;
        let highs_falling = b1.up < b0.up && b2.up < b1.up;

        // 坍缩箱体：b1/b2 上下沿都走平（箱体重叠）
        let collapse = ceil_flat && floor_flat;

        let kind = if collapse {
            Some(IronBgKind::Collapse)
        } else if lows_rising && ceil_flat {
            // 低点抬高 + 上沿走平（铁顶）→ 多头衰竭
            Some(IronBgKind::SuperUp)
        } else if highs_falling && floor_flat {
            // 高点降低 + 下沿走平（铁底）→ 空头衰竭
            Some(IronBgKind::SuperDown)
        } else if lows_rising && b2.up > b1.up {
            // 低点抬高 + 上沿继续抬高 → 多延续
            Some(IronBgKind::BullCont)
        } else if highs_falling && b2.low < b1.low {
            // 高点降低 + 下沿继续降低 → 空延续
            Some(IronBgKind::BearCont)
        } else {
            None
        };

        if let Some(kind) = kind {
            hit = Some(IronBg { kind, b1: Some(b1.clone()), b2: Some(b2.clone()) });
        }
    }

    hit.unwrap_or_else(fallback)
}

pub(super) fn reason(symbol: &str, msg: &str) -> DecisionTrace {
    DecisionTrace { symbol: symbol.into(), reason: msg.into() }
}
