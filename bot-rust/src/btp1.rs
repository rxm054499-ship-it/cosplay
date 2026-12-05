//! BTP1：1 分钟箱体突破剥头皮。
//!
//! 规则（详见 docs/strategy/btp1_scalping.md）：
//! - 箱体 = 5 分钟整点开始连续 5 根已收盘 1m 的最高/最低；
//! - 箱体后最多监控 5 根，只用收盘价确认突破；未突破的监控块直接成为下一箱体；
//! - 突破后下一根开盘限价入场（限价相对现价让步 `entry_offset_bps`，TTL 超时撤单）；
//! - 止损放在突破 K 线另一端；若入场价已越过原止损，改用突破 K 线前一根极值；
//! - 止盈 = 入场价 ± 1.5R（R = |入场价 − 止损价|）；
//! - 保证金 = 可用权益 × 30%，杠杆在 50–100x 内自适应，保证止损先于强平；
//! - 持仓期间不数箱；平仓后等下一个 5 分钟整点。
//!
//! 本模块只做纯决策，不产生任何 I/O。

use crate::types::{
    Btp1Params, Btp1RuntimeState, Candle, DecisionTrace, InstrumentSpec, MmrTier, OpenOrder,
    OrderIntent, Position, Side, StateSnapshot, SymbolStrategy,
};

const BAR_MS: i64 = 60_000;
const REASON_ENTRY: &str = "btp1_entry";
const REASON_TP: &str = "btp1_tp";
const REASON_SL: &str = "btp1_sl";
const REASON_FORCE_EXIT: &str = "btp1_force_exit";
const REASON_CANCEL_STALE: &str = "btp1_cancel_stale";

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp1Params,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    if !p.enabled {
        return;
    }
    let symbol = sym.symbol.as_str();
    if p.box_bars == 0
        || p.monitor_bars == 0
        || !p.rr.is_finite()
        || p.rr <= 0.0
        || !p.margin_frac.is_finite()
        || p.margin_frac <= 0.0
        || !p.leverage_min.is_finite()
        || !p.leverage_max.is_finite()
        || p.leverage_min <= 0.0
        || p.leverage_max < p.leverage_min
    {
        trace.push(reason(symbol, "btp1_bad_params"));
        return;
    }

    let Some(candles) = snapshot.candles.get(symbol) else {
        trace.push(reason(symbol, "btp1_no_data"));
        return;
    };
    if candles.is_empty() {
        trace.push(reason(symbol, "btp1_no_data"));
        return;
    }
    if !candles_ascending(candles) {
        trace.push(reason(symbol, "btp1_bad_data"));
        return;
    }
    let Some(inst) = snapshot.instruments.get(symbol) else {
        trace.push(reason(symbol, "btp1_no_instrument"));
        return;
    };
    if inst.ct_val <= 0.0
        || inst.lot_sz <= 0.0
        || inst.tick_sz <= 0.0
        || inst.min_sz < 0.0
    {
        trace.push(reason(symbol, "btp1_bad_instrument"));
        return;
    }

    let state = snapshot
        .btp1_state
        .get(symbol)
        .cloned()
        .unwrap_or_else(Btp1RuntimeState::default);
    let has_position = snapshot
        .positions
        .iter()
        .any(|pos| pos.symbol == symbol && pos.size > 0.0);
    if has_position {
        let ours = state.active_side.and_then(|side| {
            snapshot
                .positions
                .iter()
                .find(|pos| pos.symbol == symbol && pos.side == side && pos.size > 0.0)
        });
        match ours {
            Some(pos) => manage_position(snapshot, sym, p, inst, candles, pos, out, trace),
            None => trace.push(reason(symbol, "btp1_foreign_position")),
        }
        return;
    }

    let now = snapshot.timestamp_ms;
    cancel_stale_entries(snapshot, symbol, p, now, out);
    if has_live_entry(snapshot, symbol) {
        trace.push(reason(symbol, "btp1_entry_pending"));
        return;
    }

    let scan_start = if state.last_exit_ms > 0 {
        block_floor(state.last_exit_ms, p) + block_ms(p)
    } else {
        i64::MIN
    };

    let t = block_floor(now, p);
    let bm = block_ms(p);
    // 两个候选：① 已收完的“箱体+监控块”；② 当前块作为监控块的“上一块箱体”。
    // ① 覆盖上一监控块最后一根突破、下一块开盘入场的窗口。
    let pairs = [
        (t - 2 * bm, t - bm, t),
        (t - bm, t, now.saturating_add(1)),
    ];

    for (box_start, mon_start, mon_end) in pairs {
        if box_start < scan_start {
            continue;
        }
        let Some(box_rows) = block_candles(candles, box_start, p.box_bars) else {
            continue;
        };
        if box_rows
            .last()
            .map(|c| c.ts_ms + BAR_MS > now)
            .unwrap_or(true)
        {
            continue;
        }
        let mut upper = f64::NEG_INFINITY;
        let mut lower = f64::INFINITY;
        let mut close_last = 0.0;
        let mut valid = true;
        for candle in &box_rows {
            if !good_candle(candle) {
                valid = false;
                break;
            }
            upper = upper.max(candle.high);
            lower = lower.min(candle.low);
            close_last = candle.close;
        }
        if !valid || !(upper > lower) || close_last <= 0.0 {
            continue;
        }
        let height_pct = (upper - lower) / close_last;
        if p.min_box_pct > 0.0 && height_pct < p.min_box_pct {
            continue;
        }

        let Some(breakout) = first_breakout(candles, mon_start, mon_end, upper, lower, now) else {
            continue;
        };
        let side = if breakout.close > upper {
            Side::Long
        } else {
            Side::Short
        };

        // 入场窗口 = 突破 K 线收盘后的下一根（[C.ts+1m, C.ts+2m)）。
        let entry_open = breakout.ts_ms + BAR_MS;
        let entry_close = entry_open + BAR_MS;
        if now < entry_open || now >= entry_close {
            trace.push(reason(symbol, "btp1_entry_window_missed"));
            return;
        }

        let Some(mark) = latest_mark(snapshot, symbol, candles) else {
            trace.push(reason(symbol, "btp1_no_mark"));
            return;
        };
        let offset = p.entry_offset_bps / 10_000.0;
        let planned = match side {
            Side::Long => mark * (1.0 - offset),
            Side::Short => mark * (1.0 + offset),
        };
        if !(planned.is_finite() && planned > 0.0) {
            trace.push(reason(symbol, "btp1_bad_mark"));
            return;
        }
        let Some(stop) = entry_stop(candles, breakout.ts_ms, planned, side) else {
            trace.push(reason(symbol, "btp1_no_stop"));
            return;
        };
        let r = match side {
            Side::Long => planned - stop,
            Side::Short => stop - planned,
        };
        if !(r.is_finite() && r > 0.0) {
            trace.push(reason(symbol, "btp1_no_stop"));
            return;
        }
        let r_pct = r / planned;
        let available = snapshot
            .available_usdt
            .unwrap_or(snapshot.balance_usdt)
            .max(0.0);
        let margin = available * p.margin_frac;
        if !(margin.is_finite() && margin > 0.0) || margin > available * p.max_gross_margin_frac
        {
            trace.push(reason(symbol, "btp1_no_budget"));
            return;
        }
        let Some((leverage, size)) = size_position(inst, p, planned, r_pct, margin) else {
            trace.push(reason(symbol, "btp1_leverage_or_size_rejected"));
            return;
        };
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side,
            action: "place".into(),
            order_type: "limit".into(),
            price: planned,
            size,
            reduce_only: false,
            reason: REASON_ENTRY.into(),
            leverage,
        });
        trace.push(reason(symbol, "btp1_entry"));
        return;
    }
}

fn manage_position(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp1Params,
    inst: &InstrumentSpec,
    candles: &[Candle],
    pos: &Position,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    let symbol = sym.symbol.as_str();
    // 成交后若仍有残留入场单（部分成交），撤掉，避免同币种叠加出第二笔。
    for order in snapshot
        .open_orders
        .iter()
        .filter(|o| o.symbol == symbol && is_entry_order(o))
    {
        out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
    }

    let state = snapshot
        .btp1_state
        .get(symbol)
        .cloned()
        .unwrap_or_else(Btp1RuntimeState::default);
    if state.active_side != Some(pos.side) {
        trace.push(reason(symbol, "btp1_foreign_position"));
        return;
    }

    let Some(stop) = derive_stop(candles, pos) else {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage));
        return;
    };
    let r = (pos.entry_price - stop).abs();
    if !(r.is_finite() && r > 0.0) {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage));
        return;
    }
    let tp = match pos.side {
        Side::Long => pos.entry_price + p.rr * r,
        Side::Short => pos.entry_price - p.rr * r,
    };
    if !(tp.is_finite() && tp > 0.0) {
        trace.push(reason(symbol, "btp1_bad_tp_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage));
        return;
    }

    let tol = inst.tick_sz.max(1e-12) * 1.5;
    if !has_reduce_near(snapshot, symbol, pos.side, stop, tol) {
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side: pos.side,
            action: "place".into(),
            order_type: "algo_sl".into(),
            price: stop,
            size: pos.size,
            reduce_only: true,
            reason: REASON_SL.into(),
            leverage: sym.leverage,
        });
    }
    if !has_reduce_near(snapshot, symbol, pos.side, tp, tol) {
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side: pos.side,
            action: "place".into(),
            // 止盈用 reduce-only 限价单，赚 maker 费率。
            order_type: "limit".into(),
            price: tp,
            size: pos.size,
            reduce_only: true,
            reason: REASON_TP.into(),
            leverage: sym.leverage,
        });
    }
    if !out.is_empty() {
        trace.push(reason(symbol, "btp1_manage_exits"));
    }
}

fn force_exit(symbol: &str, pos: &Position, leverage: f64) -> OrderIntent {
    OrderIntent {
        symbol: symbol.to_string(),
        side: pos.side,
        action: "place".into(),
        order_type: "market".into(),
        price: pos.entry_price,
        size: pos.size,
        reduce_only: true,
        reason: REASON_FORCE_EXIT.into(),
        leverage,
    }
}

fn cancel_stale_entries(
    snapshot: &StateSnapshot,
    symbol: &str,
    p: &Btp1Params,
    now: i64,
    out: &mut Vec<OrderIntent>,
) {
    for order in snapshot
        .open_orders
        .iter()
        .filter(|o| o.symbol == symbol && is_entry_order(o))
    {
        if order.ts_ms <= 0 || now.saturating_sub(order.ts_ms) >= p.entry_ttl_ms {
            out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
        }
    }
}

fn cancel_intent(symbol: &str, order: &OpenOrder, reason: &str) -> OrderIntent {
    OrderIntent {
        symbol: symbol.to_string(),
        side: order.side,
        action: "cancel".into(),
        order_type: "limit".into(),
        price: order.price,
        size: order.size,
        reduce_only: false,
        reason: reason.to_string(),
        leverage: 0.0,
    }
}

fn is_entry_order(order: &OpenOrder) -> bool {
    // 交易所回显的 clOrdId 会去掉下划线（btp1_entry -> btp1entry），两种都要认。
    !order.reduce_only && order.reason.replace('_', "").starts_with("btp1entry")
}

fn has_live_entry(snapshot: &StateSnapshot, symbol: &str) -> bool {
    snapshot
        .open_orders
        .iter()
        .any(|o| o.symbol == symbol && is_entry_order(o))
}

fn has_reduce_near(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    price: f64,
    tol: f64,
) -> bool {
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && (o.price - price).abs() <= tol
    })
}

/// 由持仓反推止损：入场 K 线的前一根是突破 K 线；若入场价已越过默认止损，
/// 改用突破 K 线前一根极值。为容忍限价晚一根成交，最多向前回看 3 根并校验真实突破。
fn derive_stop(candles: &[Candle], pos: &Position) -> Option<f64> {
    if pos.opened_ms <= 0 || !(pos.entry_price.is_finite() && pos.entry_price > 0.0) {
        return None;
    }
    let entry_ts = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
    let box_len = 5;
    for back in 1..=3i64 {
        let breakout_ts = entry_ts - back * BAR_MS;
        let Some(breakout) = candle_at(candles, breakout_ts) else {
            continue;
        };
        if !good_candle(breakout) {
            continue;
        }
        let Some(box_rows) =
            block_candles(candles, breakout_ts - box_len * BAR_MS, box_len as usize)
        else {
            continue;
        };
        let mut upper = f64::NEG_INFINITY;
        let mut lower = f64::INFINITY;
        let mut valid = true;
        for candle in &box_rows {
            if !good_candle(candle) {
                valid = false;
                break;
            }
            upper = upper.max(candle.high);
            lower = lower.min(candle.low);
        }
        if !valid {
            continue;
        }
        let long_break = breakout.close > upper;
        let short_break = breakout.close < lower;
        let matches = match pos.side {
            Side::Long => long_break,
            Side::Short => short_break,
        };
        if !matches {
            continue;
        }
        let mut stop = match pos.side {
            Side::Long => breakout.low,
            Side::Short => breakout.high,
        };
        let crossed = match pos.side {
            Side::Long => pos.entry_price <= stop,
            Side::Short => pos.entry_price >= stop,
        };
        if crossed {
            let Some(prev) = candle_at(candles, breakout_ts - BAR_MS) else {
                continue;
            };
            if !good_candle(prev) {
                continue;
            }
            stop = match pos.side {
                Side::Long => prev.low,
                Side::Short => prev.high,
            };
        }
        let r = match pos.side {
            Side::Long => pos.entry_price - stop,
            Side::Short => stop - pos.entry_price,
        };
        if r.is_finite() && r > 0.0 {
            return Some(stop);
        }
    }
    None
}

fn entry_stop(candles: &[Candle], breakout_ts: i64, entry: f64, side: Side) -> Option<f64> {
    let breakout = candle_at(candles, breakout_ts)?;
    if !good_candle(breakout) {
        return None;
    }
    let mut stop = match side {
        Side::Long => breakout.low,
        Side::Short => breakout.high,
    };
    let crossed = match side {
        Side::Long => entry <= stop,
        Side::Short => entry >= stop,
    };
    if crossed {
        let prev = candle_at(candles, breakout_ts - BAR_MS)?;
        if !good_candle(prev) {
            return None;
        }
        stop = match side {
            Side::Long => prev.low,
            Side::Short => prev.high,
        };
    }
    if !(stop.is_finite() && stop > 0.0) {
        return None;
    }
    Some(stop)
}

fn size_position(
    inst: &InstrumentSpec,
    p: &Btp1Params,
    entry: f64,
    r_pct: f64,
    margin: f64,
) -> Option<(f64, f64)> {
    if !(r_pct.is_finite() && r_pct > 0.0) {
        return None;
    }
    let qty_max = margin * p.leverage_max / entry;
    if !(qty_max.is_finite() && qty_max > 0.0) {
        return None;
    }
    let mut tiers: Vec<&MmrTier> = inst
        .mmr_tiers
        .iter()
        .filter(|t| {
            t.max_base.is_finite()
                && t.max_base > 0.0
                && t.mmr.is_finite()
                && t.mmr >= 0.0
                && t.max_lever.is_finite()
                && t.max_lever >= 1.0
        })
        .collect();
    if tiers.is_empty() {
        return None;
    }
    tiers.sort_by(|a, b| a.max_base.total_cmp(&b.max_base));
    let tier = tiers
        .iter()
        .find(|t| qty_max <= t.max_base)
        .copied()
        .unwrap_or(*tiers.last().expect("tiers non-empty"));

    let mut max_lever = p.leverage_max.min(tier.max_lever);
    if inst.max_lever.is_finite() && inst.max_lever > 0.0 {
        max_lever = max_lever.min(inst.max_lever);
    }
    if max_lever < 1.0 {
        return None;
    }
    let safe = (1.0 / (r_pct + tier.mmr + p.buffer_pct.max(0.0))).floor();
    if !(safe.is_finite() && safe >= 1.0) {
        return None;
    }
    let leverage = safe.min(max_lever).floor();
    if leverage < p.leverage_min {
        return None;
    }

    let step = inst.lot_sz * inst.ct_val;
    if !(step.is_finite() && step > 0.0) {
        return None;
    }
    let raw = margin * leverage / entry;
    let lots = (raw / step).floor();
    let size = lots * step;
    let min_base = inst.min_sz * inst.ct_val;
    if !(size.is_finite() && size > 0.0) || size + 1e-12 < min_base {
        return None;
    }
    Some((leverage, size))
}

fn latest_mark(
    snapshot: &StateSnapshot,
    symbol: &str,
    candles: &[Candle],
) -> Option<f64> {
    if let Some(sample) = snapshot
        .price_samples
        .get(symbol)
        .and_then(|rows| rows.last())
    {
        if sample.price.is_finite() && sample.price > 0.0 {
            let fresh = snapshot.timestamp_ms.saturating_sub(sample.ts_ms) <= 3_000;
            if fresh || !snapshot.require_realtime_entry_fast {
                return Some(sample.price);
            }
        }
    }
    if !snapshot.require_realtime_entry_fast {
        if let Some(ticker) = snapshot.tickers.iter().find(|t| t.symbol == symbol) {
            if ticker.last.is_finite() && ticker.last > 0.0 {
                return Some(ticker.last);
            }
        }
        return candles
            .last()
            .map(|c| c.close)
            .filter(|v| v.is_finite() && *v > 0.0);
    }
    // 实盘要求实时价格：ticker 也来自 1s 成交，若上面样本不新鲜则视为缺失。
    None
}

fn first_breakout<'a>(
    candles: &'a [Candle],
    start: i64,
    end: i64,
    upper: f64,
    lower: f64,
    now: i64,
) -> Option<&'a Candle> {
    let idx = candles.partition_point(|c| c.ts_ms < start);
    for candle in &candles[idx..] {
        if candle.ts_ms >= end {
            break;
        }
        if candle.ts_ms + BAR_MS > now {
            break;
        }
        if !good_candle(candle) {
            return None;
        }
        if candle.close > upper || candle.close < lower {
            return Some(candle);
        }
    }
    None
}

fn block_candles(candles: &[Candle], start: i64, count: usize) -> Option<Vec<&Candle>> {
    let mut out = Vec::with_capacity(count);
    for i in 0..count {
        let candle = candle_at(candles, start + i as i64 * BAR_MS)?;
        out.push(candle);
    }
    Some(out)
}

fn candle_at(candles: &[Candle], ts_ms: i64) -> Option<&Candle> {
    let idx = candles.partition_point(|c| c.ts_ms < ts_ms);
    candles.get(idx).filter(|c| c.ts_ms == ts_ms)
}

fn good_candle(candle: &Candle) -> bool {
    candle.open.is_finite()
        && candle.high.is_finite()
        && candle.low.is_finite()
        && candle.close.is_finite()
        && candle.open > 0.0
        && candle.high > 0.0
        && candle.low > 0.0
        && candle.close > 0.0
        && candle.high >= candle.low
}

fn candles_ascending(candles: &[Candle]) -> bool {
    candles.windows(2).all(|w| w[0].ts_ms < w[1].ts_ms)
}

fn block_ms(p: &Btp1Params) -> i64 {
    p.box_bars as i64 * BAR_MS
}

fn block_floor(ts_ms: i64, p: &Btp1Params) -> i64 {
    ts_ms.div_euclid(block_ms(p)) * block_ms(p)
}

fn reason(symbol: &str, code: &str) -> DecisionTrace {
    DecisionTrace {
        symbol: symbol.to_string(),
        reason: code.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{MmrTier, OpenOrder, Position, StrategySet, Ticker};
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

    fn box_and_breakout(side: Side) -> Vec<Candle> {
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(
                BASE + i * BAR_MS,
                99.8,
                100.0,
                99.6,
                99.9,
            ));
        }
        match side {
            Side::Long => rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.15, 99.85, 100.08)),
            Side::Short => rows.push(candle(BASE + 5 * BAR_MS, 99.9, 99.75, 99.45, 99.5)),
        }
        rows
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

    fn snapshot(
        rows: Vec<Candle>,
        positions: Vec<Position>,
        open_orders: Vec<OpenOrder>,
    ) -> StateSnapshot {
        let symbol = "BTC-USDT-SWAP".to_string();
        let mark = rows.last().map(|c| c.close).unwrap_or(100.0);
        StateSnapshot {
            timestamp_ms: BASE + 6 * BAR_MS,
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
            positions,
            open_orders,
            candles: HashMap::from([(symbol.clone(), rows)]),
            instruments: HashMap::from([(symbol.clone(), inst())]),
            params: StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol: symbol.clone(),
                    group: "g".into(),
                    leverage: 100.0,
                    resistance_band: None,
                    btp1: Some(crate::types::tests_support::btp1_params()),
                }],
            },
            recent_fills: vec![],
            engine_start_ms: 0,
            pos_mode: None,
            band_state: Default::default(),
            btp1_state: HashMap::new(),
        }
    }

    fn run(s: &StateSnapshot) -> (Vec<OrderIntent>, Vec<DecisionTrace>) {
        let p = crate::types::tests_support::btp1_params();
        let mut out = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(s, &s.params.symbols[0], &p, &mut out, &mut trace);
        (out, trace)
    }

    #[test]
    fn long_breakout_places_limit_entry_below_mark() {
        let (out, _) = run(&snapshot(box_and_breakout(Side::Long), vec![], vec![]));
        assert_eq!(out.len(), 1);
        let intent = &out[0];
        assert_eq!(intent.side, Side::Long);
        assert_eq!(intent.order_type, "limit");
        assert!(!intent.reduce_only);
        assert_eq!(intent.reason, "btp1_entry");
        assert!(intent.price < 100.08);
        assert_eq!(intent.leverage, 100.0);
        assert!(intent.size > 0.0);
    }

    #[test]
    fn short_breakout_places_limit_entry_above_mark() {
        let (out, _) = run(&snapshot(box_and_breakout(Side::Short), vec![], vec![]));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, Side::Short);
        assert!(out[0].price > 99.5);
    }

    #[test]
    fn no_breakout_emits_nothing() {
        let mut rows = Vec::new();
        for i in 0..6i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.9));
        }
        let (out, trace) = run(&snapshot(rows, vec![], vec![]));
        assert!(out.is_empty());
        assert!(!trace.iter().any(|t| t.reason == "btp1_entry"));
    }

    #[test]
    fn wide_stop_drops_below_min_leverage() {
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.9));
        }
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.15, 90.0, 100.08));
        let (out, trace) = run(&snapshot(rows, vec![], vec![]));
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_leverage_or_size_rejected"));
    }

    #[test]
    fn missing_mmr_fails_closed() {
        let mut s = snapshot(box_and_breakout(Side::Long), vec![], vec![]);
        s.instruments.get_mut("BTC-USDT-SWAP").unwrap().mmr_tiers.clear();
        let (out, trace) = run(&s);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_leverage_or_size_rejected"));
    }

    #[test]
    fn position_places_stop_and_limit_take_profit() {
        let mut s = snapshot(
            box_and_breakout(Side::Long),
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            vec![],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, _) = run(&s);
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        let tp = out
            .iter()
            .find(|i| i.order_type == "limit" && i.reduce_only)
            .unwrap();
        assert!((sl.price - 99.85).abs() < 1e-9);
        assert!((tp.price - (100.10 + 1.5 * (100.10 - 99.85))).abs() < 1e-9);
        assert!(sl.reduce_only && tp.reduce_only);
    }

    #[test]
    fn existing_stop_and_tp_are_not_duplicated() {
        let mut s = snapshot(
            box_and_breakout(Side::Long),
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            vec![
                OpenOrder {
                    symbol: "BTC-USDT-SWAP".into(),
                    side: Side::Long,
                    price: 99.85,
                    size: 3.0,
                    reduce_only: true,
                    reason: String::new(),
                    ts_ms: 0,
                },
                OpenOrder {
                    symbol: "BTC-USDT-SWAP".into(),
                    side: Side::Long,
                    price: 100.475,
                    size: 3.0,
                    reduce_only: true,
                    reason: "btp1_tp".into(),
                    ts_ms: 0,
                },
            ],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, _) = run(&s);
        assert!(out.is_empty());
    }

    #[test]
    fn fallback_stop_uses_previous_candle_extreme() {
        // 突破 K 线低点 99.99，限价入场 99.98 已越过它 → 用前一根低点 99.80。
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.9));
        }
        rows[4] = candle(BASE + 4 * BAR_MS, 99.8, 100.0, 99.80, 99.9);
        rows.push(candle(BASE + 5 * BAR_MS, 99.99, 100.02, 99.99, 100.01));
        let mut s = snapshot(
            rows,
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 99.98,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            vec![],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, _) = run(&s);
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        assert!((sl.price - 99.80).abs() < 1e-9);
    }

    #[test]
    fn foreign_position_is_not_managed() {
        let s = snapshot(
            box_and_breakout(Side::Long),
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            vec![],
        );
        let (out, trace) = run(&s);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_foreign_position"));
    }

    #[test]
    fn stale_entry_is_cancelled() {
        let mut s = snapshot(
            box_and_breakout(Side::Long),
            vec![],
            vec![OpenOrder {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                price: 100.0,
                size: 3.0,
                reduce_only: false,
                reason: "btp1_entry".into(),
                ts_ms: BASE,
            }],
        );
        // now = BASE+6m，挂单已存活 > 60s。
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, _) = run(&s);
        assert!(out.iter().any(|i| i.action == "cancel" && i.reason == "btp1_cancel_stale"));
    }
}
