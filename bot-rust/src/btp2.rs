//! BTP2：斐波那契箱体趋势入场（完整重构版）。
//!
//! 三箱体模型：b0（更早已知箱）· b1（最近已知箱）· runbox（运行中箱）
//! 在 runbox 的 K0、K1 收完、K2 即将开盘时做决策。
//!
//! 四种场景（优先判定反转 → 延续）：
//!   1. 多头延续 · iron_floor + 触 fib23.6%           → 多 fib50% / TP fib78.6% / SL 1:2R
//!   2. 多头衰减反转 · is_super_up + 破底 + 破 fib50%  → 空 fib38.2% / SL(50%+61.8%)/2 / TP 1:2R + 硬保护 fib61.8%
//!   3. 空头延续 · iron_ceiling + 触 fib78.6%         → 空 fib50% / TP fib23.6% / SL 1:2R
//!   4. 空头衰减反转 · is_super_down + 破顶 + 破 fib50% → 多 fib61.8% / SL(38.2%+50%)/2 / TP 1:2R + 硬保护 fib38.2%
//!
//! 纯决策模块，不产生 I/O。输出 Signal（含 hard_protect 可选硬保护位）。

use crate::types::{
    Btp2Params, Candle, DecisionTrace, Side, StateSnapshot, SymbolStrategy,
};

const BAR_MS: i64 = 60_000;
const BOX_BARS: usize = 5;
const REASON_ENTRY: &str = "btp2";
const REASON_WAIT: &str = "btp2_wait";
const REASON_BAD_PARAMS: &str = "btp2_bad_params";
const REASON_NO_DATA: &str = "btp2_no_data";
const REASON_WARMUP: &str = "btp2_warmup";
const REASON_NO_BOXES: &str = "btp2_no_boxes";
const REASON_BOX_ATR: &str = "btp2_box_atr_fail";
const REASON_NO_RUNBOX: &str = "btp2_no_runbox";
const REASON_RUNBOX_SHORT: &str = "btp2_runbox_short";
const REASON_A: &str = "btp2_sc1_long_cont";
const REASON_B: &str = "btp2_sc2_long_exhaust";
const REASON_C: &str = "btp2_sc3_short_cont";
const REASON_D: &str = "btp2_sc4_short_exhaust";

/// 硬编码的 fib 比率（不做参数）。
const FIB_236: f64 = 0.236;
const FIB_382: f64 = 0.382;
const FIB_500: f64 = 0.500;
const FIB_618: f64 = 0.618;
const FIB_786: f64 = 0.786;

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp2Params,
    _out: &mut Vec<crate::types::OrderIntent>,
    signals: &mut Vec<crate::types::Signal>,
    trace: &mut Vec<DecisionTrace>,
) {
    if !p.enabled {
        return;
    }
    let symbol = sym.symbol.as_str();

    // ---- 参数校验 ----
    if p.min_atr_ratio < 1.0
        || p.atr_n == 0
        || p.tolerance_bps < 0.0
        || p.tp_r_multiple <= 0.0
        || p.warmup_boxes.max(2) < 2
    {
        trace.push(reason(symbol, REASON_BAD_PARAMS));
        return;
    }

    // ---- 数据检查 ----
    let Some(candles) = snapshot.candles.get(symbol) else {
        trace.push(reason(symbol, REASON_NO_DATA));
        return;
    };
    let need = BOX_BARS * (p.warmup_boxes.max(2)) + p.atr_n;
    if candles.len() < need {
        trace.push(reason(symbol, REASON_WARMUP));
        return;
    }

    let now = snapshot.timestamp_ms;

    // ---- ATR ----
    let atr = calc_atr(candles, p.atr_n);
    if atr <= 0.0 {
        return;
    }

    // ---- 收集已知箱体（完整收完的 5m 桶）----
    let boxes = collect_known_boxes(candles, now);
    if boxes.len() < 2 {
        trace.push(reason(symbol, REASON_NO_BOXES));
        return;
    }
    let b0 = &boxes[boxes.len() - 2];
    let b1 = &boxes[boxes.len() - 1];

    // ---- ATR 合格 ----
    if b1.up - b1.low < p.min_atr_ratio * atr {
        trace.push(reason(symbol, REASON_BOX_ATR));
        return;
    }

    // ---- 运行中箱体 ----
    let Some(runbox) = get_running_box(candles, now) else {
        trace.push(reason(symbol, REASON_NO_RUNBOX));
        return;
    };
    // 需要至少 K0、K1 两根
    if runbox.bars.len() < 2 {
        trace.push(reason(symbol, REASON_RUNBOX_SHORT));
        return;
    }

    // ---- detect_entry：四种场景 ----
    match detect_entry(b0, b1, &runbox, p) {
        Some(EntrySignal { side, entry, stop, tp, hard_protect, trace_reason }) => {
            // 额外把 hard_protect 塞进 reason 里（用 ; 分隔，供回测渲染用）
            let reason_str = match hard_protect {
                Some(hp) => format!("{};hp={}", trace_reason, hp),
                None => trace_reason.to_string(),
            };
            signals.push(crate::types::Signal {
                symbol: symbol.to_string(),
                side,
                entry_price: Some(entry),
                stop_loss: Some(stop),
                take_profit: Some(tp),
                confidence: 0.8,
                source: "btp2".into(),
                reason: reason_str,
                ts_ms: snapshot.timestamp_ms,
                stack_weight: 1.0,
            });
            trace.push(reason(symbol, REASON_ENTRY));
        }
        None => {
            trace.push(reason(symbol, REASON_WAIT));
        }
    }
}

// ====================================================================
// 箱体数据结构
// ====================================================================

#[derive(Debug, Clone)]
struct Box {
    low: f64,
    up: f64,
    start_ms: i64,
    end_ms: i64,
    bars: Vec<Candle>,
}

// ====================================================================
// ATR
// ====================================================================

fn calc_atr(candles: &[Candle], n: usize) -> f64 {
    let n = n.min(candles.len());
    let start = candles.len() - n;
    let mut sum = 0.0;
    for c in &candles[start..] {
        sum += c.high - c.low;
    }
    sum / n as f64
}

// ====================================================================
// 箱体收集
// ====================================================================

fn collect_known_boxes(candles: &[Candle], now_ms: i64) -> Vec<Box> {
    let block = (BOX_BARS as i64) * BAR_MS;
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

fn get_running_box(candles: &[Candle], now_ms: i64) -> Option<Box> {
    let block = (BOX_BARS as i64) * BAR_MS;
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

// ====================================================================
// 斐波那契 + 容差工具
// ====================================================================

fn fib(low: f64, up: f64, ratio: f64) -> f64 {
    low + (up - low) * ratio
}

fn bps_diff(a: f64, b: f64) -> f64 {
    let avg = (a + b) / 2.0;
    if avg <= 0.0 { f64::INFINITY } else { (a - b).abs() / avg * 10000.0 }
}

fn touches_from_below(bar_high: f64, fib_level: f64, tol_bps: f64) -> bool {
    bar_high >= fib_level - tol_bps / 10000.0 * fib_level
}

fn touches_from_above(bar_low: f64, fib_level: f64, tol_bps: f64) -> bool {
    bar_low <= fib_level + tol_bps / 10000.0 * fib_level
}

// ====================================================================
// 超级趋势判定（固定 fib 公式，不做参数）
// ====================================================================

/// 超级上涨：b1 箱体整体位置抬升到 b0 的高位区域
/// b1.low > b0.up - (b0.up - b0.low) * 0.786
fn is_super_up(b0: &Box, b1: &Box) -> bool {
    let r = b0.up - b0.low;
    b1.low > b0.up - r * FIB_786
}

/// 超级下跌：b1.up 精准落在 b0 的 fib23.6% ~ fib38.2% 之间
/// b0.low + 0.236×range ≤ b1.up < b0.low + 0.382×range
fn is_super_down(b0: &Box, b1: &Box) -> bool {
    let r = b0.up - b0.low;
    let lo = b0.low + r * FIB_236;
    let hi = b0.low + r * FIB_382;
    b1.up >= lo && b1.up < hi
}

// ====================================================================
// 铁底 / 铁顶
// ====================================================================

fn is_iron_floor(k0: &Candle, k1: &Candle, tol_bps: f64) -> bool {
    bps_diff(k0.low, k1.low) <= tol_bps
}

fn is_iron_ceiling(k0: &Candle, k1: &Candle, tol_bps: f64) -> bool {
    bps_diff(k0.high, k1.high) <= tol_bps
}

// ====================================================================
// 入场信号
// ====================================================================

#[derive(Debug, Clone)]
struct EntrySignal {
    side: Side,
    entry: f64,
    stop: f64,
    tp: f64,
    /// 反转场景入场后硬保护 fib 位（price 反向触此线 → 强制平）
    hard_protect: Option<f64>,
    trace_reason: &'static str,
}

// ====================================================================
// 核心：四种场景 detect_entry
// ====================================================================

fn detect_entry(b0: &Box, b1: &Box, runbox: &Box, p: &Btp2Params) -> Option<EntrySignal> {
    let k0 = &runbox.bars[0];
    let k1 = &runbox.bars[1];
    let tol = p.tolerance_bps;

    let range = b1.up - b1.low;
    let fib236 = fib(b1.low, b1.up, FIB_236);
    let fib382 = fib(b1.low, b1.up, FIB_382);
    let fib500 = fib(b1.low, b1.up, FIB_500);
    let fib618 = fib(b1.low, b1.up, FIB_618);
    let fib786 = fib(b1.low, b1.up, FIB_786);

    // ===== 反转场景（优先判定，需要 b0→b1 超级趋势 + runbox 破 b1 极值）=====

    // 场景二：多头衰减反转 → 空
    if is_super_up(b0, b1)
        && runbox.low < b1.low                                    // 破底
        && (k0.open < fib500 || runbox.low < fib500) {            // 自上而下破 fib50%
        let entry = fib382;
        let stop = (fib500 + fib618) / 2.0;
        let r = stop - entry;
        if r > 0.0 {
            let tp = entry - p.tp_r_multiple * r;
            return Some(EntrySignal {
                side: Side::Short,
                entry, stop, tp,
                hard_protect: Some(fib618),
                trace_reason: REASON_B,
            });
        }
    }

    // 场景四：空头衰减反转 → 多
    if is_super_down(b0, b1)
        && runbox.up > b1.up                                      // 破顶
        && (k0.open > fib500 || runbox.up > fib500) {              // 自下而上破 fib50%
        let entry = fib618;
        let stop = (fib382 + fib500) / 2.0;
        let r = entry - stop;
        if r > 0.0 {
            let tp = entry + p.tp_r_multiple * r;
            return Some(EntrySignal {
                side: Side::Long,
                entry, stop, tp,
                hard_protect: Some(fib382),
                trace_reason: REASON_D,
            });
        }
    }

    // ===== 延续场景 =====

    // 场景一：多头延续（铁底 + 自下而上触 fib23.6% + 未破 b1.low）
    if is_iron_floor(k0, k1, tol)
        && (touches_from_below(k0.high, fib236, tol) || touches_from_below(k1.high, fib236, tol))
        && runbox.low >= b1.low {
        let entry = fib500;
        let tp = fib786;
        let r = tp - entry;
        let stop = if r > 0.0 { entry - 2.0 * r } else { entry };
        return Some(EntrySignal {
            side: Side::Long,
            entry, stop, tp,
            hard_protect: None,
            trace_reason: REASON_A,
        });
    }

    // 场景三：空头延续（铁顶 + 自上而下触 fib78.6% + 未破 b1.up）
    if is_iron_ceiling(k0, k1, tol)
        && (touches_from_above(k0.low, fib786, tol) || touches_from_above(k1.low, fib786, tol))
        && runbox.up <= b1.up {
        let entry = fib500;
        let tp = fib236;
        let r = entry - tp;
        let stop = if r > 0.0 { entry + 2.0 * r } else { entry };
        return Some(EntrySignal {
            side: Side::Short,
            entry, stop, tp,
            hard_protect: None,
            trace_reason: REASON_C,
        });
    }

    // 兜底：range 未使用（避免编译器警告）
    let _ = range;
    None
}

// ====================================================================
// 工具
// ====================================================================

fn reason(symbol: &str, msg: &str) -> DecisionTrace {
    DecisionTrace { symbol: symbol.into(), reason: msg.into() }
}
