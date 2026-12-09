//! BTP2：斐波那契箱体趋势入场。
//!
//! 与 BTP1 并行，独立决策：
//! - 已知箱体叠合形态 → 判定趋势（超级/加速/震荡）
//! - 运行中箱体内部寻找企稳 K 线形态 → 预埋 3 笔挂单（主入场 + 主止损 + 对冲保护）
//! - 入场时机比 BTP1 早（运行中箱体内部，不用等监控块）
//!
//! 纯决策模块，不产生 I/O。

use crate::types::{
    Btp2Params, Candle, DecisionTrace, InstrumentSpec, OrderIntent, Side, StateSnapshot,
    SymbolStrategy,
};

const BAR_MS: i64 = 60_000;
const BOX_BARS: usize = 5;
const REASON_ENTRY_FIB2: &str = "btp2_entry_fib";
const REASON_SL_FIB2: &str = "btp2_sl";
const REASON_TP_FIB2: &str = "btp2_tp";
const REASON_HEDGE_FIB2: &str = "btp2_hedge";
const REASON_WAIT_FIB2: &str = "btp2_fib_wait";

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp2Params,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    if !p.enabled {
        return;
    }
    let symbol = sym.symbol.as_str();
    // ---- 参数校验 ----
    if p.min_atr_ratio < 1.0
        || p.atr_n == 0
        || p.super_overlap_ratio < 1.0
        || p.super_min_body_pct < 0.0
        || p.accel_break_pct < 0.0
        || p.entry_tolerance_bps < 0.0
        || p.entry_confirm_bars == 0
        || p.entry_ttl_ms <= 0
        || p.stop_fib <= 0.0
        || p.stop_fib >= 1.0
        || p.tp_r_multiple <= 0.0
        || p.leverage_min <= 0.0
        || p.leverage_max < p.leverage_min
    {
        trace.push(reason(symbol, "btp2_bad_params"));
        return;
    }

    // ---- 持仓检查 ----
    let has_position = snapshot
        .positions
        .iter()
        .any(|pos| pos.symbol == symbol && pos.size > 0.0);
    if has_position {
        trace.push(reason(symbol, "btp2_has_position"));
        return;
    }

    // ---- 数据检查 ----
    let Some(candles) = snapshot.candles.get(symbol) else {
        trace.push(reason(symbol, "btp2_no_data"));
        return;
    };
    let need = BOX_BARS * (p.warmup_boxes.max(2)) + p.atr_n;
    if candles.len() < need {
        trace.push(reason(symbol, "btp2_warmup"));
        return;
    }

    let now = snapshot.timestamp_ms;
    let Some(spec) = snapshot.instruments.get(symbol) else {
        return;
    };

    // ---- ATR ----
    let atr = calc_atr(candles, p.atr_n);
    if atr <= 0.0 {
        return;
    }

    // ---- 收集已知箱体 ----
    let boxes = collect_known_boxes(candles, now);
    if boxes.len() < 2 {
        trace.push(reason(symbol, "btp2_no_boxes"));
        return;
    }

    let (b1, b2) = (&boxes[boxes.len() - 2], &boxes[boxes.len() - 1]);

    // ---- ATR 合格 ----
    let h = b2.up - b2.low;
    if h < p.min_atr_ratio * atr {
        trace.push(reason(symbol, "btp2_box_atr_fail"));
        return;
    }

    // ---- 趋势判定 ----
    let trend = classify_trend(b1, b2, p);
    let Some(trend) = trend else {
        trace.push(reason(symbol, "btp2_no_trend"));
        return;
    };

    // ---- 运行中箱体 ----
    let Some(running) = get_running_box(candles, now) else {
        return;
    };

    // ---- 入场形态 ----
    let Some(entry) = detect_entry(&running, b2, &trend, p) else {
        trace.push(reason(symbol, REASON_WAIT_FIB2));
        return;
    };

    // ---- 仓位计算 ----
    let available = snapshot
        .available_usdt
        .unwrap_or(snapshot.balance_usdt);
    let margin = if p.fixed_margin_usdt > 0.0 {
        p.fixed_margin_usdt
    } else {
        available * p.margin_frac
    };
    if margin <= 0.0 {
        return;
    }
    let qty_base = margin / entry.price;
    let lot = spec.lot_sz.max(1e-8);
    let ct_val = spec.ct_val.max(1e-8);
    let pos_size = ((qty_base * ct_val / lot).floor() * lot) / ct_val;
    if pos_size <= 0.0 {
        return;
    }

    // ---- 杠杆 ----
    let risk = (entry.price - entry.stop).abs() * pos_size;
    let max_risk = available / p.leverage_min;
    let lev = if risk <= 0.0 || risk >= max_risk {
        p.leverage_min
    } else {
        let mut l = (available / risk).min(p.leverage_max).max(p.leverage_min);
        l = l.floor();
        if l < p.leverage_min {
            l = p.leverage_min;
        }
        l
    };

    // ---- 预埋挂单 ----
    submit_entry(out, trace, symbol, entry.price, pos_size, entry.side, lev, p.entry_ttl_ms);
    submit_stop(out, trace, symbol, entry.stop, pos_size, entry.side, lev);
    if p.hedge_enabled {
        let hedge_price = match entry.side {
            Side::Long => fib(b2.low, b2.up, p.hedge_fib_long.min(0.99)),
            Side::Short => fib(b2.low, b2.up, p.hedge_fib_short.max(0.01)),
        };
        submit_hedge(out, trace, symbol, hedge_price, pos_size, entry.side, lev);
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
            result.push(Box {
                low,
                up,
                start_ms: cur_start,
                end_ms: cur_start + block,
                bars,
            });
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
    Some(Box {
        low,
        up,
        start_ms: start,
        end_ms: start + block,
        bars,
    })
}

// ====================================================================
// 趋势判定
// ====================================================================

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrendKind {
    SuperUp,
    SuperDown,
    AccelUp,
    AccelDown,
}

fn classify_trend(b1: &Box, b2: &Box, p: &Btp2Params) -> Option<TrendKind> {
    let overlap = (b1.up.min(b2.up) - b1.low.max(b2.low)).max(0.0);

    // 震荡
    if b2.up <= b1.up && b2.low >= b1.low {
        return None;
    }

    // 必须等 b2 第一根 K 线收齐（b2 必须是"已知箱体"——完整的 5 根都收完）
    if b2.bars.len() < BOX_BARS {
        return None;
    }
    let first_bar = &b2.bars[0];
    let body_pct = (first_bar.close - first_bar.open).abs() / first_bar.open * 100.0;

    // 超级上涨
    if b2.up > b1.up {
        let breakout = b2.up - b1.up;
        let super_cond = p.super_enabled
            && body_pct >= p.super_min_body_pct
            && first_bar.close > first_bar.open
            && (overlap == 0.0 || breakout >= overlap * p.super_overlap_ratio);
        if super_cond {
            return Some(TrendKind::SuperUp);
        }
        // 加速上涨
        if b2.up > b1.up * (1.0 + p.accel_break_pct / 100.0) {
            return Some(TrendKind::AccelUp);
        }
    }
    // 超级下跌
    if b2.low < b1.low {
        let breakdown = b1.low - b2.low;
        let super_cond = p.super_enabled
            && body_pct >= p.super_min_body_pct
            && first_bar.close < first_bar.open
            && (overlap == 0.0 || breakdown >= overlap * p.super_overlap_ratio);
        if super_cond {
            return Some(TrendKind::SuperDown);
        }
        // 加速下跌
        if b2.low < b1.low * (1.0 - p.accel_break_pct / 100.0) {
            return Some(TrendKind::AccelDown);
        }
    }
    None
}

// ====================================================================
// 入场形态
// ====================================================================

#[derive(Debug, Clone)]
struct EntrySignal {
    side: Side,
    price: f64,
    stop: f64,
    tp: f64,
}

fn detect_entry(running: &Box, known: &Box, trend: &TrendKind, p: &Btp2Params) -> Option<EntrySignal> {
    let bars = &running.bars;
    if bars.len() < p.entry_confirm_bars {
        return None;
    }

    match trend {
        TrendKind::SuperUp | TrendKind::AccelUp => {
            // 做多：运行中箱体回调到 known 的 fib 78.6% + 企稳
            let down_count = bars
                .windows(2)
                .filter(|w| w[1].close < w[0].close || w[1].close < w[1].open)
                .count();
            if down_count < p.entry_confirm_bars.saturating_sub(1) {
                return None;
            }
            let fib_target = fib(known.low, known.up, 0.786);
            let fib_protect = fib(known.low, known.up, 0.618);
            let tol = p.entry_tolerance_bps / 10000.0;

            for bar in bars {
                let diff = (bar.close - fib_target).abs() / fib_target;
                if diff > tol {
                    continue;
                }
                if bar.low < fib_protect {
                    continue;
                }
                // 破位否决
                if bar.close < fib_target && bar.close < bar.open {
                    continue;
                }
                let entry_price = bar.close * (1.0 + p.entry_offset_bps / 10000.0);
                let stop = fib(known.low, known.up, p.stop_fib);
                let r = entry_price - stop;
                let tp = entry_price + p.tp_r_multiple * r;
                return Some(EntrySignal {
                    side: Side::Long,
                    price: entry_price,
                    stop,
                    tp,
                });
            }
            None
        }
        TrendKind::SuperDown | TrendKind::AccelDown => {
            let up_count = bars
                .windows(2)
                .filter(|w| w[1].close > w[0].close || w[1].close > w[1].open)
                .count();
            if up_count < p.entry_confirm_bars.saturating_sub(1) {
                return None;
            }
            let fib_target = fib(known.low, known.up, 0.236);
            let fib_protect = fib(known.low, known.up, 0.382);
            let tol = p.entry_tolerance_bps / 10000.0;

            for bar in bars {
                let diff = (bar.close - fib_target).abs() / fib_target;
                if diff > tol {
                    continue;
                }
                if bar.high > fib_protect {
                    continue;
                }
                if bar.close > fib_target && bar.close > bar.open {
                    continue;
                }
                let entry_price = bar.close * (1.0 - p.entry_offset_bps / 10000.0);
                let stop = fib(known.low, known.up, p.stop_fib);
                let r = stop - entry_price;
                let tp = entry_price - p.tp_r_multiple * r;
                return Some(EntrySignal {
                    side: Side::Short,
                    price: entry_price,
                    stop,
                    tp,
                });
            }
            None
        }
    }
}

fn fib(low: f64, up: f64, ratio: f64) -> f64 {
    low + (up - low) * ratio
}

// ====================================================================
// 挂单
// ====================================================================

fn submit_entry(
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
    symbol: &str,
    price: f64,
    size: f64,
    side: Side,
    leverage: f64,
    _ttl_ms: i64,
) {
    out.push(OrderIntent {
        symbol: symbol.into(),
        side,
        action: "place".into(),
        order_type: "limit".into(),
        price,
        size,
        reduce_only: false,
        reason: REASON_ENTRY_FIB2.into(),
        leverage,
        signals: vec!["btp2".into()],
    });
    trace.push(reason(symbol, REASON_ENTRY_FIB2));
}

fn submit_stop(
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
    symbol: &str,
    price: f64,
    size: f64,
    side: Side,
    leverage: f64,
) {
    let stop_side = match side {
        Side::Long => Side::Short,
        Side::Short => Side::Long,
    };
    out.push(OrderIntent {
        symbol: symbol.into(),
        side: stop_side,
        action: "place".into(),
        order_type: "trigger".into(),
        price,
        size,
        reduce_only: true,
        reason: REASON_SL_FIB2.into(),
        leverage,
        signals: vec!["btp2_sl".into()],
    });
    trace.push(reason(symbol, REASON_SL_FIB2));
}

fn submit_hedge(
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
    symbol: &str,
    price: f64,
    size: f64,
    side: Side,
    leverage: f64,
) {
    out.push(OrderIntent {
        symbol: symbol.into(),
        side,
        action: "place".into(),
        order_type: "trigger".into(),
        price,
        size,
        reduce_only: false,
        reason: REASON_HEDGE_FIB2.into(),
        leverage,
        signals: vec!["btp2_hedge".into()],
    });
    trace.push(reason(symbol, REASON_HEDGE_FIB2));
}

fn reason(symbol: &str, msg: &str) -> DecisionTrace {
    DecisionTrace {
        symbol: symbol.into(),
        reason: msg.into(),
    }
}
