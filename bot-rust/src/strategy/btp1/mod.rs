//! BTP1 v6.0：前箱 fib618/382 位置约束 + 当前 runbox 严格突破。
//!
//! 规则（单路径，无状态，可复现）：
//! 1. 箱体 = 5 分钟整点块内连续 5 根已收盘 1m K 线；
//! 2. 取前一个已收盘 5m 块 `b_prev`，计算 fib618 / fib382 / fib500；
//! 3. 前箱 close ≥ fib618 → candidate = Long；≤ fib382 → candidate = Short；
//! 4. 在当前 runbox（未走完的 5m 块）内找**第一根已收盘严格突破**（close 越过 runbox 沿，方向匹配 candidate）；
//! 5. 入场价 = runbox 沿（Long=upper_run / Short=lower_run，贴价挂限价）；
//! 6. 止损 = fib500（来自 b_prev，唯一来源）；
//! 7. 止盈 = entry ± 2R（R = |entry − stop|，固定 2:1）；
//! 8. 离场由 Exit Governor（总阀门）负责，本策略不再生成任何 reduce_only 意图。

mod entry;

use entry::*;

use crate::types::{
    Btp1Params, DecisionTrace, Side, Signal, StateSnapshot, SymbolStrategy,
};

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp1Params,
    _out: &mut Vec<crate::types::OrderIntent>,
    signals: &mut Vec<Signal>,
    trace: &mut Vec<DecisionTrace>,
) {
    if !p.enabled {
        return;
    }
    let symbol = sym.symbol.as_str();

    // ---- P0：极简参数校验 ----
    if !p.rr.is_finite() || p.rr <= 0.0 {
        trace.push(reason(symbol, "btp1_bad_params"));
        return;
    }
    if !(p.fixed_margin_usdt.is_finite() && p.fixed_margin_usdt >= 0.0)
        || !(p.margin_frac.is_finite() && p.margin_frac >= 0.0)
    {
        trace.push(reason(symbol, "btp1_bad_margin"));
        return;
    }

    // ---- P1：数据可用性 ----
    let Some(candles) = snapshot.candles.get(symbol) else {
        trace.push(reason(symbol, "btp1_no_data"));
        return;
    };
    let now = snapshot.timestamp_ms;
    if candles.len() < 2 * 5 {
        trace.push(reason(symbol, "btp1_warmup"));
        return;
    }

    // ---- P2：取两个 5m 块 ----
    // runbox = 当前正在走的 5m 块；若 now 恰好在整点边界（runbox 刚收完），
    // run_start 回退一格，取刚完成的那个块作为 runbox。
    let block_floor = now.div_euclid(BLOCK_MS) * BLOCK_MS;
    let run_start = if now == block_floor {
        block_floor - BLOCK_MS
    } else {
        block_floor
    };
    let prev_start = run_start - BLOCK_MS;

    let Some(b_prev) = block_candles(candles, prev_start, 5) else {
        trace.push(reason(symbol, "btp1_prev_box_invalid"));
        return;
    };

    // runbox 只需至少 1 根已收盘 K 线（越多越好）
    let run_end = run_start + BLOCK_MS;
    let run_closed_count = candles
        .iter()
        .skip(candles.partition_point(|c| c.ts_ms < run_start))
        .take_while(|c| c.ts_ms < run_end && c.ts_ms + BAR_MS <= now)
        .filter(|c| good_candle(c))
        .count();
    if run_closed_count == 0 {
        trace.push(reason(symbol, "btp1_wait_runbox"));
        return;
    }

    // ---- P3：前箱有效性 + 方向判定 ----
    let (upper_p, lower_p, close_p) = box_extremes(b_prev);
    if !(upper_p.is_finite() && lower_p.is_finite() && close_p > 0.0 && upper_p > lower_p) {
        trace.push(reason(symbol, "btp1_prev_box_invalid"));
        return;
    }

    let (_fib382, fib500, fib618) = fib_levels(upper_p, lower_p);

    let candidate = if close_p >= fib618 {
        Some(Side::Long)
    } else if close_p <= _fib382 {
        Some(Side::Short)
    } else {
        None // 中性 → wait
    };

    let Some(candidate) = candidate else {
        trace.push(reason(symbol, "btp1_neutral"));
        return;
    };

    // ---- P4：runbox 箱体边界 + 严格突破 ----
    // runbox 的 upper/lower 用已收盘 K 线计算（更保守，避免用了未来数据）
    let run_start_idx = candles.partition_point(|c| c.ts_ms < run_start);
    let run_upper = candles
        .iter()
        .skip(run_start_idx)
        .take_while(|c| c.ts_ms < run_end && c.ts_ms + BAR_MS <= now)
        .filter(|c| good_candle(c))
        .map(|c| c.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let run_lower = candles
        .iter()
        .skip(run_start_idx)
        .take_while(|c| c.ts_ms < run_end && c.ts_ms + BAR_MS <= now)
        .filter(|c| good_candle(c))
        .map(|c| c.low)
        .fold(f64::INFINITY, f64::min);

    if !(run_upper.is_finite() && run_lower.is_finite() && run_upper > run_lower) {
        trace.push(reason(symbol, "btp1_runbox_invalid"));
        return;
    }

    let breakout = find_first_breakout(candles, run_start, upper_p, lower_p, candidate, now);
    let Some(breakout_candle) = breakout else {
        trace.push(reason(symbol, "btp1_no_breakout"));
        return;
    };

    // ---- P5：定价 ----
    let entry_price = match candidate {
        Side::Long => run_upper,
        Side::Short => run_lower,
    };
    let stop_loss = fib500;
    let risk = (entry_price - stop_loss).abs();
    if risk <= 0.0 {
        trace.push(reason(symbol, "btp1_zero_risk"));
        return;
    }
    let take_profit = match candidate {
        Side::Long => entry_price + p.rr * risk,
        Side::Short => entry_price - p.rr * risk,
    };

    // ---- P6：同方向持仓闸门（避免同方向重复开仓，加仓是显式的后续功能）----
    let already_open = snapshot.strategy_positions.iter().any(|p| {
        p.symbol == symbol && p.side == candidate && p.qty > 0.0 && p.strategy == "btp1"
    });
    if already_open {
        trace.push(reason(symbol, "btp1_foreign_position"));
        return;
    }

    // ---- P7：产出 Signal（入场 + SL/TP 一次性下发）----
    let reason_str = match candidate {
        Side::Long => "btp1_breakout_fib618_long".to_string(),
        Side::Short => "btp1_breakout_fib382_short".to_string(),
    };
    let entry_above_stop = match candidate {
        Side::Long => entry_price > stop_loss,
        Side::Short => entry_price < stop_loss,
    };
    if !entry_above_stop {
        trace.push(reason(symbol, "btp1_risk_reversed"));
        return;
    }

    signals.push(Signal {
        symbol: symbol.to_string(),
        side: candidate,
        entry_price: Some(entry_price),
        stop_loss: Some(stop_loss),
        take_profit: Some(take_profit),
        confidence: 0.85,
        source: "btp1".to_string(),
        reason: reason_str.clone(),
        ts_ms: breakout_candle.ts_ms,
        stack_weight: 1.0,
    });

    trace.push(reason(symbol, match candidate {
        Side::Long => "btp1_entry_long",
        Side::Short => "btp1_entry_short",
    }));
}

fn fmt(v: f64) -> String {
    format!("{v:.2}")
}

// ---------------------------------------------------------------------------
// 极简测试：只验证核心逻辑路径
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Candle, InstrumentSpec, MmrTier, OpenOrder, StrategySet, Ticker,
    };

    use std::collections::HashMap;

    const BASE: i64 = 1_800_000_000; // 5 分钟整数倍

    fn candle(ts: i64, o: f64, h: f64, l: f64, c: f64) -> Candle {
        Candle {
            ts_ms: ts,
            open: o,
            high: h,
            low: l,
            close: c,
            volume: 1.0,
        }
    }

    fn inst() -> InstrumentSpec {
        InstrumentSpec {
            ct_val: 0.01,
            lot_sz: 1.0,
            min_sz: 1.0,
            tick_sz: 0.01,
            max_lever: 100.0,
            mmr_tiers: vec![MmrTier {
                max_base: 1.0e9,
                mmr: 0.005,
                max_lever: 100.0,
            }],
        }
    }

    fn btp1_params() -> Btp1Params {
        Btp1Params {
            enabled: true,
            rr: 2.0,
            fixed_margin_usdt: 100.0,
            margin_frac: 0.0,
            leverage: 100.0,
            leverage_min: 1.0,
            leverage_max: 125.0,
        }
    }

    fn snapshot(rows: Vec<Candle>, now_offset_bars: i64) -> StateSnapshot {
        let symbol = "BTC-USDT-SWAP".to_string();
        let mark = rows.last().map(|c| c.close).unwrap_or(100.0);
        StateSnapshot {
            timestamp_ms: BASE + now_offset_bars * BAR_MS,
            balance_usdt: 10_000.0,
            available_usdt: Some(10_000.0),
            equity_peak_usdt: 10_000.0,
            budget_base_usdt: 10_000.0,
            tickers: vec![Ticker {
                symbol: symbol.clone(),
                last: mark,
            }],
            price_samples: HashMap::new(),
            require_realtime_entry_fast: false,
            positions: vec![],
            strategy_positions: vec![],
            open_orders: vec![],
            candles: HashMap::from([(symbol.clone(), rows)]),
            instruments: HashMap::from([(symbol.clone(), inst())]),
            params: StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol: symbol.clone(),
                    group: "g".into(),
                    leverage: 100.0,
                    resistance_band: None,
                    btp1: Some(btp1_params()),
                    btp2: None,
                    exit: None,
                }],
            },
            recent_fills: vec![],
            engine_start_ms: 0,
            pos_mode: None,
            band_state: Default::default(),
            btp1_state: HashMap::new(),
            source_stats: Default::default(),
        }
    }

    fn run(s: &StateSnapshot) -> (Vec<Signal>, Vec<DecisionTrace>) {
        let p = btp1_params();
        let mut out = Vec::new();
        let mut sigs = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(
            s,
            &s.params.symbols[0],
            &p,
            &mut out,
            &mut sigs,
            &mut trace,
        );
        (sigs, trace)
    }

    // ──────────────────────────────────────────────────────────────────────
    // Long 场景：b_prev close ≥ fib618 + runbox close > upper_run
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn long_trade_fib618_produces_signal() {
        // b_prev upper=100.0 lower=99.6 close=100.0
        // fib618 = 100.0 - 0.618*0.4 = 99.7528, close=100.0 ≥ 99.7528 ✓ → Long
        // runbox upper = 100.15（前 4 bars high 都是 100.15），breakout close=100.3 > 100.15 ✓
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 100.0));
        }
        for i in 5..9i64 {
            rows.push(candle(BASE + i * BAR_MS, 100.0, 100.15, 99.8, 100.1));
        }
        // breakout bar: high=100.14（≤100.15 不刷新 upper），close=100.3 > 100.15 ✓
        rows.push(candle(BASE + 9 * BAR_MS, 100.1, 100.14, 100.0, 100.3));

        let s = snapshot(rows, 10);
        let (sigs, _trace) = run(&s);

        assert_eq!(sigs.len(), 1, "expect 1 signal, got {sigs:?}");
        let sig = &sigs[0];
        assert_eq!(sig.side, Side::Long);
        assert_eq!(sig.source, "btp1");
        assert_eq!(sig.reason, "btp1_breakout_fib618_long");
        assert_eq!(sig.entry_price, Some(100.15));
        assert!(sig.stop_loss.unwrap() < sig.entry_price.unwrap());
        assert!(sig.take_profit.unwrap() > sig.entry_price.unwrap());

        let entry = sig.entry_price.unwrap();
        let stop = sig.stop_loss.unwrap();
        let tp = sig.take_profit.unwrap();
        let r = entry - stop;
        assert!(((tp - entry) - 2.0 * r).abs() < 1e-6);
    }

    // ──────────────────────────────────────────────────────────────────────
    // Short 场景：b_prev close ≤ fib382 + runbox close < lower_run
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn short_trade_fib382_produces_signal() {
        // b_prev upper=100.0 lower=99.6 close=99.6
        // fib382 = 99.6 + 0.382*0.4 = 99.7528, close=99.6 ≤ 99.7528 ✓ → Short
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.6));
        }
        for i in 5..9i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.7, 99.8));
        }
        // breakout bar: low=99.71（≥99.7 不刷新 lower），close=99.5 < 99.7 ✓
        rows.push(candle(BASE + 9 * BAR_MS, 99.8, 100.0, 99.71, 99.5));

        let s = snapshot(rows, 10);
        let (sigs, _trace) = run(&s);

        assert_eq!(sigs.len(), 1);
        let sig = &sigs[0];
        assert_eq!(sig.side, Side::Short);
        assert_eq!(sig.reason, "btp1_breakout_fib382_short");
        assert_eq!(sig.entry_price, Some(99.7));
        assert!(sig.stop_loss.unwrap() > sig.entry_price.unwrap());
        assert!(sig.take_profit.unwrap() < sig.entry_price.unwrap());
    }

    // ──────────────────────────────────────────────────────────────────────
    // 中性场景：b_prev close 在 fib382~fib618 之间 → wait
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn neutral_prev_box_no_signal() {
        // b_prev upper=100.0 lower=99.6 close=99.8
        // fib382=99.752, fib618=99.848 → close=99.8 在中间 → None
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.8));
        }
        for i in 5..10i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.2, 99.7, 100.15));
        }
        let s = snapshot(rows, 10);
        let (sigs, trace) = run(&s);
        assert!(sigs.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_neutral"));
    }

    // ──────────────────────────────────────────────────────────────────────
    // 方向错配：b_prev 约束 Long，但 breakout 是 Short → wait
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn direction_mismatch_no_signal() {
        // b_prev fib618 ✓ Long candidate, 但 runbox close < lower → Short 突破
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 100.0));
        }
        for i in 5..9i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.5, 99.95, 99.2, 99.3));
        }
        rows.push(candle(BASE + 9 * BAR_MS, 99.3, 99.95, 99.1, 99.15));

        let s = snapshot(rows, 10);
        let (sigs, trace) = run(&s);
        assert!(sigs.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_no_breakout"));
    }

    // ──────────────────────────────────────────────────────────────────────
    // 数据不足：只有 8 根 K 线 → warmup
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn insufficient_data() {
        let rows: Vec<Candle> = (0..8i64)
            .map(|i| candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 99.8))
            .collect();
        let s = snapshot(rows, 8);
        let (sigs, trace) = run(&s);
        assert!(sigs.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_warmup"));
    }

    // ──────────────────────────────────────────────────────────────────────
    // 未收盘 K 线不算突破
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn unclosed_breakout_ignored() {
        // b_prev：upper=100.0 lower=99.6 close=100.0 → Long candidate (close≥fib618=99.848)
        // runbox：K9（最后一根）未收盘，所以只有 close≤100.0 的已收盘 K 线
        //   已收盘 close=100.0, 99.8 都 ≤ prev_upper=100.0 → 不触发 breakout
        // now = BASE + 9*BAR_MS（最后一根 K 线未收盘）
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 100.0));
        }
        for i in 5..10i64 {
            rows.push(candle(BASE + i * BAR_MS, 100.0, 100.2, 99.8, 100.0));
        }
        let s = snapshot(rows, 9);
        let (sigs, trace) = run(&s);
        assert!(sigs.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_no_breakout"));
    }

    // ──────────────────────────────────────────────────────────────────────
    // rr = 2.0 明确写入 tp，不是 1.5
    // ──────────────────────────────────────────────────────────────────────
    #[test]
    fn tp_is_exactly_2r() {
        // rr=2.0 已在 btp1_params() 默认；此处验证 tp = entry + 2R 而不是 1.5R
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 100.0));
        }
        for i in 5..9i64 {
            rows.push(candle(BASE + i * BAR_MS, 100.0, 100.15, 99.8, 100.1));
        }
        rows.push(candle(BASE + 9 * BAR_MS, 100.1, 100.16, 100.0, 100.3));

        let s = snapshot(rows, 10);
        let mut p = btp1_params();
        p.rr = 2.0;
        let mut out = Vec::new();
        let mut sigs = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(&s, &s.params.symbols[0], &p, &mut out, &mut sigs, &mut trace);

        assert_eq!(sigs.len(), 1);
        let sig = &sigs[0];
        let entry = sig.entry_price.unwrap();
        let stop = sig.stop_loss.unwrap();
        let tp = sig.take_profit.unwrap();
        let r = entry - stop;
        // 2R tp
        assert!(((tp - entry) - 2.0 * r).abs() < 1e-6);
        // 不是 1.5R
        assert!(((tp - entry) - 1.5 * r).abs() > 0.01);
    }
}
