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
const REASON_SL_BE: &str = "btp1_sl_be";
const REASON_BE_EXIT: &str = "btp1_be_exit";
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
        || !p.fixed_margin_usdt.is_finite()
        || p.fixed_margin_usdt < 0.0
        || !p.leverage_min.is_finite()
        || !p.leverage_max.is_finite()
        || p.leverage_min <= 0.0
        || p.leverage_max < p.leverage_min
        || !p.be_trigger_r.is_finite()
        || p.be_trigger_r < 0.0
        || !p.be_buffer_bps.is_finite()
        || p.be_buffer_bps < 0.0
        || !p.near_breakout_bps.is_finite()
        || p.near_breakout_bps < 0.0
        || !p.near_min_body_frac.is_finite()
        || p.near_min_body_frac < 0.0
        || p.near_min_body_frac > 1.0
        || p.spin_trend_bars == 0
        || !p.spin_trend_move_pct.is_finite()
        || p.spin_trend_move_pct < 0.0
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

        // 箱体内出现“逆势纺锤线”时，只否决顺势那一侧；反向突破仍可执行。
        let veto_side = match spin_veto_side(candles, &box_rows, p) {
            SpinVeto::None => None,
            SpinVeto::MissingHistory => {
                trace.push(reason(symbol, "btp1_spin_no_history"));
                None
            }
            SpinVeto::Veto(side) => {
                trace.push(reason(symbol, "btp1_spin_veto"));
                Some(side)
            }
        };

        let near_tol = p.near_breakout_bps / 10_000.0;
        let Some(breakout) = first_breakout(
            candles,
            mon_start,
            mon_end,
            upper,
            lower,
            now,
            near_tol,
            p.near_min_body_frac,
            veto_side,
            symbol,
            trace,
        ) else {
            continue;
        };
        let side = breakout.side;

        // 入场窗口 = 突破 K 线收盘后的下一根（[C.ts+1m, C.ts+2m)）。
        let entry_open = breakout.candle.ts_ms + BAR_MS;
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
        let Some(stop) = entry_stop(candles, breakout.candle.ts_ms, planned, side) else {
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
        let margin = if p.fixed_margin_usdt > 0.0 {
            p.fixed_margin_usdt
        } else {
            available * p.margin_frac
        };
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

    let Some(stop) = derive_stop(candles, pos, p) else {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage, REASON_FORCE_EXIT));
        return;
    };
    let r = (pos.entry_price - stop).abs();
    if !(r.is_finite() && r > 0.0) {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage, REASON_FORCE_EXIT));
        return;
    }
    let tp = match pos.side {
        Side::Long => pos.entry_price + p.rr * r,
        Side::Short => pos.entry_price - p.rr * r,
    };
    if !(tp.is_finite() && tp > 0.0) {
        trace.push(reason(symbol, "btp1_bad_tp_force_exit"));
        out.push(force_exit(symbol, pos, sym.leverage, REASON_FORCE_EXIT));
        return;
    }

    let tol = inst.tick_sz.max(1e-12) * 1.5;

    // 阀门①：浮盈达到 be_trigger_r 后把止损移到保本价（入场价 ± 缓冲），
    // 避免“差一点打不到止盈又回撤成亏损”。止盈始终按原始 R 计算，不随保本变。
    let be_stop = if p.be_trigger_r > 0.0 {
        match mfe_r(candles, pos, snapshot.timestamp_ms, r) {
            None => {
                trace.push(reason(symbol, "btp1_be_no_history"));
                None
            }
            Some(mfe) if mfe >= p.be_trigger_r => {
                let be = breakeven_stop(pos, inst, p);
                // 保本价必须严格位于原止损与止盈之间，并与止盈拉开一个 tick 容差，
                // 避免把止盈单误认成保本止损。
                let guard = match pos.side {
                    Side::Long => stop < be && be + tol < tp,
                    Side::Short => stop > be && be - tol > tp,
                };
                if guard {
                    Some(be)
                } else {
                    trace.push(reason(symbol, "btp1_be_skip_cross_tp"));
                    None
                }
            }
            Some(_) => None,
        }
    } else {
        None
    };

    if let Some(be) = be_stop {
        // 现价已经越过保本价：直接市价平掉，避免挂单前继续扩大亏损。
        if let Some(mark) = latest_mark(snapshot, symbol, candles) {
            let crossed = match pos.side {
                Side::Long => mark <= be,
                Side::Short => mark >= be,
            };
            if crossed {
                for order in snapshot.open_orders.iter().filter(|o| {
                    o.symbol == symbol && o.side == pos.side && o.reduce_only
                }) {
                    out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
                }
                out.push(force_exit(symbol, pos, sym.leverage, REASON_BE_EXIT));
                trace.push(reason(symbol, "btp1_be_exit"));
                return;
            }
        }
        if !has_reduce_near(snapshot, symbol, pos.side, be, tol) {
            // 先挂新保本止损；旧止损等确认新单已在交易所回显后再撤，
            // 避免“先撤后挂”失败时出现裸仓。
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: pos.side,
                action: "place".into(),
                order_type: "algo_sl".into(),
                price: be,
                size: pos.size,
                reduce_only: true,
                reason: REASON_SL_BE.into(),
                leverage: sym.leverage,
            });
            trace.push(reason(symbol, "btp1_sl_be"));
        } else if let Some(old) = find_reduce_near(snapshot, symbol, pos.side, stop, tol) {
            out.push(cancel_intent(symbol, old, REASON_CANCEL_STALE));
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
        return;
    }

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

fn force_exit(symbol: &str, pos: &Position, leverage: f64, reason: &str) -> OrderIntent {
    OrderIntent {
        symbol: symbol.to_string(),
        side: pos.side,
        action: "place".into(),
        order_type: "market".into(),
        price: pos.entry_price,
        size: pos.size,
        reduce_only: true,
        reason: reason.to_string(),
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
        reduce_only: order.reduce_only,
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

fn find_reduce_near<'a>(
    snapshot: &'a StateSnapshot,
    symbol: &str,
    side: Side,
    price: f64,
    tol: f64,
) -> Option<&'a OpenOrder> {
    snapshot.open_orders.iter().find(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && (o.price - price).abs() <= tol
    })
}

/// 由持仓反推止损：入场 K 线的前一根是突破 K 线；若入场价已越过默认止损，
/// 改用突破 K 线前一根极值。为容忍限价晚一根成交，最多向前回看 3 根并校验真实突破。
fn derive_stop(candles: &[Candle], pos: &Position, p: &Btp1Params) -> Option<f64> {
    if pos.opened_ms <= 0 || !(pos.entry_price.is_finite() && pos.entry_price > 0.0) {
        return None;
    }
    let entry_ts = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
    let block = block_ms(p);
    for back in 1..=3i64 {
        let breakout_ts = entry_ts - back * BAR_MS;
        let Some(breakout) = candle_at(candles, breakout_ts) else {
            continue;
        };
        if !good_candle(breakout) {
            continue;
        }
        // 箱体 = 突破 K 线所在监控块的前一个 5 分钟块；
        // 不能简单用 `breakout_ts - 5m`，否则突破落在监控块中后段时会取错窗口。
        let monitor_start = breakout_ts.div_euclid(block) * block;
        let box_start = monitor_start - block;
        let Some(box_rows) = block_candles(candles, box_start, p.box_bars) else {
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
        let near_tol = p.near_breakout_bps / 10_000.0;
        let Some(breakout_side) = breakout_side_for_candle(
            candles,
            breakout_ts,
            upper,
            lower,
            monitor_start,
            near_tol,
            p.near_min_body_frac,
        ) else {
            continue;
        };
        if breakout_side != pos.side {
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakoutKind {
    Strict,
    Near,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BreakoutSignal {
    None,
    Ambiguous,
    Hit(Side, BreakoutKind),
}

struct BreakoutHit<'a> {
    candle: &'a Candle,
    side: Side,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpinVeto {
    None,
    Veto(Side),
    MissingHistory,
}

/// 单根 K 线的突破信号：严格收盘突破优先；否则看“近突破”候选（盘中刺破 + 收盘距沿在容差内 + 实体占比达标）。
fn candle_breakout(
    candle: &Candle,
    upper: f64,
    lower: f64,
    near_tol: f64,
    min_body_frac: f64,
) -> BreakoutSignal {
    if candle.close > upper {
        return BreakoutSignal::Hit(Side::Long, BreakoutKind::Strict);
    }
    if candle.close < lower {
        return BreakoutSignal::Hit(Side::Short, BreakoutKind::Strict);
    }
    let range = candle.high - candle.low;
    let body = (candle.close - candle.open).abs();
    let body_ok = range > 0.0 && (min_body_frac <= 0.0 || body / range >= min_body_frac);
    let long_near = body_ok
        && near_tol > 0.0
        && candle.high >= upper
        && (upper - candle.close) / upper <= near_tol;
    let short_near = body_ok
        && near_tol > 0.0
        && candle.low <= lower
        && (candle.close - lower) / lower <= near_tol;
    match (long_near, short_near) {
        (true, true) => BreakoutSignal::Ambiguous,
        (true, false) => BreakoutSignal::Hit(Side::Long, BreakoutKind::Near),
        (false, true) => BreakoutSignal::Hit(Side::Short, BreakoutKind::Near),
        (false, false) => BreakoutSignal::None,
    }
}

/// 同一监控块内、当前 K 线之前是否已有 K 线极值接近同一边沿（允许差容差不刺破）。
fn prior_edge_touch(
    candles: &[Candle],
    start: i64,
    before_ts: i64,
    side: Side,
    upper: f64,
    lower: f64,
    near_tol: f64,
) -> bool {
    if near_tol <= 0.0 || !(upper > 0.0 && lower > 0.0) {
        return false;
    }
    let mut idx = candles.partition_point(|c| c.ts_ms < start);
    while idx < candles.len() {
        let candle = &candles[idx];
        if candle.ts_ms >= before_ts {
            break;
        }
        if good_candle(candle) {
            let touched = match side {
                Side::Long => candle.high >= upper * (1.0 - near_tol),
                Side::Short => candle.low <= lower * (1.0 + near_tol),
            };
            if touched {
                return true;
            }
        }
        idx += 1;
    }
    false
}

/// 指定 K 线本身是否构成某方向的突破（含近突破的前序极值条件）。
fn breakout_side_for_candle(
    candles: &[Candle],
    breakout_ts: i64,
    upper: f64,
    lower: f64,
    monitor_start: i64,
    near_tol: f64,
    min_body_frac: f64,
) -> Option<Side> {
    let candle = candle_at(candles, breakout_ts)?;
    if !good_candle(candle) {
        return None;
    }
    match candle_breakout(candle, upper, lower, near_tol, min_body_frac) {
        BreakoutSignal::Hit(side, BreakoutKind::Strict) => Some(side),
        BreakoutSignal::Hit(side, BreakoutKind::Near) => {
            if prior_edge_touch(
                candles,
                monitor_start,
                breakout_ts,
                side,
                upper,
                lower,
                near_tol,
            ) {
                Some(side)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn first_breakout<'a>(
    candles: &'a [Candle],
    start: i64,
    end: i64,
    upper: f64,
    lower: f64,
    now: i64,
    near_tol: f64,
    min_body_frac: f64,
    veto_side: Option<Side>,
    symbol: &str,
    trace: &mut Vec<DecisionTrace>,
) -> Option<BreakoutHit<'a>> {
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
        match candle_breakout(candle, upper, lower, near_tol, min_body_frac) {
            BreakoutSignal::None => {
                // 监控块内、突破前出现纺锤线：本箱体直接放弃（双向都不做）。
                if is_spinning_top(candle).is_some() {
                    trace.push(reason(symbol, "btp1_monitor_spin_veto"));
                    return None;
                }
            }
            BreakoutSignal::Ambiguous => {
                trace.push(reason(symbol, "btp1_breakout_ambiguous"));
            }
            BreakoutSignal::Hit(side, kind) => {
                if kind == BreakoutKind::Near
                    && !prior_edge_touch(
                        candles,
                        start,
                        candle.ts_ms,
                        side,
                        upper,
                        lower,
                        near_tol,
                    )
                {
                    continue;
                }
                // 顺势侧被纺锤线否决时跳过该次突破，继续扫描反向突破。
                if veto_side == Some(side) {
                    continue;
                }
                return Some(BreakoutHit { candle, side });
            }
        }
    }
    None
}

/// 纺锤线：实体 ≤ 全幅 10%，上下影各 ≥ 30%；返回 Some(true)=阳、Some(false)=阴、None=非纺锤/平收。
fn is_spinning_top(candle: &Candle) -> Option<bool> {
    if !good_candle(candle) {
        return None;
    }
    let range = candle.high - candle.low;
    if !(range > 0.0) {
        return None;
    }
    let body = (candle.close - candle.open).abs();
    if body <= f64::EPSILON {
        return None;
    }
    let upper_shadow = candle.high - candle.open.max(candle.close);
    let lower_shadow = candle.open.min(candle.close) - candle.low;
    if body / range > 0.10 || upper_shadow / range < 0.30 || lower_shadow / range < 0.30 {
        return None;
    }
    Some(candle.close > candle.open)
}

/// 箱体内最后一根纺锤线 + 其之前累计明显涨/跌 → 否决顺势侧（抄底阳纺锤不打空、追高阴纺锤不打多）。
fn spin_veto_side(candles: &[Candle], box_rows: &[&Candle], p: &Btp1Params) -> SpinVeto {
    let Some((spin, bullish)) = box_rows
        .iter()
        .rev()
        .find_map(|c| is_spinning_top(c).map(|bull| (*c, bull)))
    else {
        return SpinVeto::None;
    };
    let prev_ts = spin.ts_ms - p.spin_trend_bars as i64 * BAR_MS;
    let Some(prev) = candle_at(candles, prev_ts) else {
        return SpinVeto::MissingHistory;
    };
    if !good_candle(prev) {
        return SpinVeto::MissingHistory;
    }
    let pct = (spin.close / prev.close - 1.0) * 100.0;
    if !pct.is_finite() {
        return SpinVeto::MissingHistory;
    }
    if pct <= -p.spin_trend_move_pct && bullish {
        return SpinVeto::Veto(Side::Short);
    }
    if pct >= p.spin_trend_move_pct && !bullish {
        return SpinVeto::Veto(Side::Long);
    }
    SpinVeto::None
}

/// 持仓以来的最大浮盈（R 倍数）；只扫已收盘 K 线，入场 K 线本身不计入。
/// 区间内出现缺 K 线或坏 K 线时返回 None（不移动止损，保留原止损）。
fn mfe_r(candles: &[Candle], pos: &Position, now_ms: i64, r_orig: f64) -> Option<f64> {
    if !(r_orig.is_finite() && r_orig > 0.0) {
        return None;
    }
    let entry_bar = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
    let mut expected = entry_bar + BAR_MS;
    let mut idx = candles.partition_point(|c| c.ts_ms <= entry_bar);
    let mut best = 0.0f64;
    while idx < candles.len() {
        let candle = &candles[idx];
        if candle.ts_ms + BAR_MS > now_ms {
            break;
        }
        if candle.ts_ms != expected {
            return None;
        }
        if !good_candle(candle) {
            return None;
        }
        let r = match pos.side {
            Side::Long => (candle.high - pos.entry_price) / r_orig,
            Side::Short => (pos.entry_price - candle.low) / r_orig,
        };
        if r.is_finite() {
            best = best.max(r);
        }
        expected += BAR_MS;
        idx += 1;
    }
    Some(best)
}

/// 保本止损价：入场价 ± be_buffer_bps，按 tick 向“锁定利润”方向取整。
fn breakeven_stop(pos: &Position, inst: &InstrumentSpec, p: &Btp1Params) -> f64 {
    let buffer = p.be_buffer_bps / 10_000.0;
    let raw = match pos.side {
        Side::Long => pos.entry_price * (1.0 + buffer),
        Side::Short => pos.entry_price * (1.0 - buffer),
    };
    let tick = inst.tick_sz;
    if !(tick.is_finite() && tick > 0.0) || !raw.is_finite() {
        return raw;
    }
    let ticks = raw / tick;
    let aligned = match pos.side {
        Side::Long => ticks.ceil(),
        Side::Short => ticks.floor(),
    } * tick;
    if aligned.is_finite() && aligned > 0.0 {
        aligned
    } else {
        raw
    }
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
    fn fixed_margin_overrides_equity_fraction() {
        let s = snapshot(box_and_breakout(Side::Long), vec![], vec![]);
        let mut p = crate::types::tests_support::btp1_params();
        p.fixed_margin_usdt = 100.0;
        let (out, _) = run_with_params(&s, &p);
        let intent = out.iter().find(|i| i.reason == "btp1_entry").unwrap();
        let margin_used = intent.price * intent.size / intent.leverage;
        assert!((margin_used - 100.0).abs() <= 0.05);
    }

    #[test]
    fn missing_mmr_fails_closed() {        let mut s = snapshot(box_and_breakout(Side::Long), vec![], vec![]);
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
    fn stop_reconstruction_uses_monitor_block_box_not_prev_five_bars() {
        // 突破发生在监控块最后一根（9m），箱体应取 [0m,5m)，而不是 [4m,9m)。
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.8, 100.0, 99.6, 99.9));
        }
        for i in 5..9i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.7, 99.9));
        }
        rows.push(candle(BASE + 9 * BAR_MS, 99.9, 100.15, 99.85, 100.08));
        rows.push(candle(BASE + 10 * BAR_MS, 100.10, 100.20, 100.0, 100.15));
        let mut s = snapshot(
            rows,
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 10 * BAR_MS,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 11 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, _) = run(&s);
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        assert!((sl.price - 99.85).abs() < 1e-9);
        let tp = out.iter().find(|i| i.reduce_only && i.order_type == "limit").unwrap();
        assert!((tp.price - 100.475).abs() < 1e-9);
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

    // ---------- 阀门①：MFE 保本 ----------

    fn long_in_position(rows: Vec<Candle>, orders: Vec<OpenOrder>) -> StateSnapshot {
        let mut s = snapshot(
            rows,
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            orders,
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        s
    }

    fn reduce_order(side: Side, price: f64, reason: &str) -> OpenOrder {
        OpenOrder {
            symbol: "BTC-USDT-SWAP".into(),
            side,
            price,
            size: 3.0,
            reduce_only: true,
            reason: reason.into(),
            ts_ms: 0,
        }
    }

    fn rows_with_mfe(high: f64, close: f64) -> Vec<Candle> {
        let mut rows = box_and_breakout(Side::Long);
        rows.push(candle(BASE + 6 * BAR_MS, 100.10, 100.20, 100.05, 100.15));
        rows.push(candle(BASE + 7 * BAR_MS, 100.15, high, 100.10, close));
        rows
    }

    #[test]
    fn mfe_reaching_trigger_places_breakeven_stop() {
        let mut s = long_in_position(
            rows_with_mfe(100.50, 100.45),
            vec![
                reduce_order(Side::Long, 99.85, "btp1_sl"),
                reduce_order(Side::Long, 100.475, "btp1_tp"),
            ],
        );
        s.timestamp_ms = BASE + 8 * BAR_MS;
        let (out, _) = run(&s);
        let be = out
            .iter()
            .find(|i| i.reason == "btp1_sl_be")
            .expect("保本止损");
        assert_eq!(be.order_type, "algo_sl");
        assert!(be.reduce_only);
        assert!((be.price - 100.23).abs() < 1e-9);
        assert!(!out.iter().any(|i| i.action == "cancel"));
    }

    #[test]
    fn breakeven_stop_replaces_old_stop_only_after_new_one_is_visible() {
        let mut s = long_in_position(
            rows_with_mfe(100.50, 100.45),
            vec![
                reduce_order(Side::Long, 99.85, "btp1_sl"),
                reduce_order(Side::Long, 100.23, "btp1_sl_be"),
                reduce_order(Side::Long, 100.475, "btp1_tp"),
            ],
        );
        s.timestamp_ms = BASE + 8 * BAR_MS;
        let (out, _) = run(&s);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].action, "cancel");
        assert!(out[0].reduce_only);
        assert!((out[0].price - 99.85).abs() < 1e-9);
    }

    #[test]
    fn mfe_history_gap_keeps_original_stop() {
        let mut rows = box_and_breakout(Side::Long);
        rows.push(candle(BASE + 6 * BAR_MS, 100.10, 100.20, 100.05, 100.15));
        // 缺 BASE+7m，MFE 无法计算。
        rows.push(candle(BASE + 8 * BAR_MS, 100.15, 100.50, 100.10, 100.45));
        let mut s = long_in_position(rows, vec![]);
        s.timestamp_ms = BASE + 9 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(trace.iter().any(|t| t.reason == "btp1_be_no_history"));
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        assert_eq!(sl.reason, "btp1_sl");
        assert!((sl.price - 99.85).abs() < 1e-9);
    }

    #[test]
    fn mark_crossing_breakeven_exits_at_market() {
        let mut s = long_in_position(
            rows_with_mfe(100.50, 100.15),
            vec![
                reduce_order(Side::Long, 99.85, "btp1_sl"),
                reduce_order(Side::Long, 100.475, "btp1_tp"),
            ],
        );
        s.timestamp_ms = BASE + 8 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(trace.iter().any(|t| t.reason == "btp1_be_exit"));
        assert!(out.iter().any(|i| i.reason == "btp1_be_exit" && i.order_type == "market"));
        assert!(out.iter().filter(|i| i.action == "cancel").count() >= 2);
    }

    #[test]
    fn breakeven_above_take_profit_is_skipped() {
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 99.9));
        }
        rows.push(candle(BASE + 5 * BAR_MS, 100.02, 100.09, 100.0, 100.08));
        rows.push(candle(BASE + 6 * BAR_MS, 100.08, 100.10, 100.05, 100.09));
        rows.push(candle(BASE + 7 * BAR_MS, 100.09, 100.19, 100.06, 100.16));
        let mut s = snapshot(
            rows,
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.08,
                opened_ms: BASE + 6 * BAR_MS,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 8 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, trace) = run(&s);
        assert!(trace.iter().any(|t| t.reason == "btp1_be_skip_cross_tp"));
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        assert_eq!(sl.reason, "btp1_sl");
        assert!((sl.price - 100.0).abs() < 1e-9);
    }

    // ---------- 阀门②：近突破 ----------

    fn flat_box() -> Vec<Candle> {
        (0..5i64)
            .map(|i| candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 99.9))
            .collect()
    }

    fn run_with_params(s: &StateSnapshot, p: &Btp1Params) -> (Vec<OrderIntent>, Vec<DecisionTrace>) {
        let mut out = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(s, &s.params.symbols[0], p, &mut out, &mut trace);
        (out, trace)
    }

    fn near_long_rows(prior_high: f64) -> Vec<Candle> {
        let mut rows = flat_box();
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, prior_high, 99.8, 99.9));
        rows.push(candle(BASE + 6 * BAR_MS, 99.9, 100.005, 99.85, 99.99));
        rows
    }

    #[test]
    fn near_breakout_requires_min_body_ratio() {
        // 长上影小实体：刺破上沿、收盘距上沿 1bp，但实体 / 全幅 = 42.6%，不足 50%。
        let mut rows = flat_box();
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 99.998, 99.8, 99.9));
        rows.push(candle(BASE + 6 * BAR_MS, 99.86, 100.005, 99.70, 99.99));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, _) = run(&s);
        assert!(out.is_empty());

        let mut p = crate::types::tests_support::btp1_params();
        p.near_min_body_frac = 0.4;
        let (out2, _) = run_with_params(&s, &p);
        assert_eq!(out2.len(), 1);
        assert_eq!(out2[0].side, Side::Long);
    }

    #[test]
    fn monitor_spin_before_breakout_vetoes_box() {
        let mut rows = flat_box();
        // 监控第 1 根：纺锤线，未突破。
        rows.push(candle(BASE + 5 * BAR_MS, 99.78, 100.0, 99.6, 99.82));
        // 监控第 2 根：严格向上突破。
        rows.push(candle(BASE + 6 * BAR_MS, 99.9, 100.15, 99.85, 100.1));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_monitor_spin_veto"));
    }

    #[test]
    fn near_breakout_with_prior_edge_touch_enters() {
        let mut s = snapshot(near_long_rows(99.998), vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, _) = run(&s);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, Side::Long);
    }

    #[test]
    fn near_breakout_without_prior_edge_touch_is_ignored() {
        // 前序极值距上沿 3bps，超过 2bps 容差。
        let mut s = snapshot(near_long_rows(99.97), vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, _) = run(&s);
        assert!(out.is_empty());
    }

    #[test]
    fn near_breakout_can_be_disabled() {
        let mut s = snapshot(near_long_rows(99.998), vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.near_breakout_bps = 0.0;
        let (out, _) = run_with_params(&s, &p);
        assert!(out.is_empty());
    }

    #[test]
    fn near_short_breakout_is_symmetric() {
        let mut rows = flat_box();
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.0, 99.61, 99.9));
        rows.push(candle(BASE + 6 * BAR_MS, 99.9, 99.95, 99.598, 99.605));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let (out, _) = run(&s);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, Side::Short);
    }

    #[test]
    fn ambiguous_near_breakout_is_not_traded() {
        let mut rows: Vec<Candle> = (0..5i64)
            .map(|i| candle(BASE + i * BAR_MS, 99.995, 100.0, 99.99, 99.995))
            .collect();
        rows.push(candle(BASE + 5 * BAR_MS, 99.985, 100.005, 99.985, 99.999));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 6 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_breakout_ambiguous"));
    }

    #[test]
    fn derive_stop_reconstructs_near_breakout() {
        let mut s = snapshot(
            near_long_rows(99.998),
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 99.99,
                opened_ms: BASE + 7 * BAR_MS,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 7 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
            },
        );
        let (out, trace) = run(&s);
        assert!(!trace.iter().any(|t| t.reason == "btp1_no_stop_force_exit"));
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        assert!((sl.price - 99.85).abs() < 1e-9);
    }

    // ---------- 阀门③：箱体内纺锤线 ----------

    /// 箱体 0..4m，4m 为阳纺锤；返回完整 K 线序列。
    fn spin_box_rows(include_trend_prev: bool) -> Vec<Candle> {
        let mut rows = Vec::new();
        if include_trend_prev {
            // 纺锤前 10 根：收盘 100.5 → 此前下跌 0.68%。
            rows.push(candle(BASE - 6 * BAR_MS, 100.5, 100.6, 100.4, 100.5));
        }
        for i in -5..5i64 {
            if i < 0 {
                rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 99.9));
            } else if i < 4 {
                rows.push(candle(BASE + i * BAR_MS, 99.9, 100.0, 99.6, 99.9));
            } else {
                // 阳纺锤：实体 10%，上下影各 45%。
                rows.push(candle(BASE + i * BAR_MS, 99.78, 100.0, 99.6, 99.82));
            }
        }
        rows
    }

    #[test]
    fn bullish_spindle_after_drop_vetoes_short_breakout() {
        let mut rows = spin_box_rows(true);
        // 监控块向下严格突破，但下破侧被纺锤否决。
        rows.push(candle(BASE + 5 * BAR_MS, 99.8, 99.85, 99.45, 99.5));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 6 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_spin_veto"));
    }

    #[test]
    fn spinning_top_only_vetoes_its_side_not_the_reverse() {
        let mut rows = spin_box_rows(true);
        // 同一箱体向上突破仍允许做多。
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.15, 99.85, 100.1));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 6 * BAR_MS;
        let (out, trace) = run(&s);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, Side::Long);
        assert!(trace.iter().any(|t| t.reason == "btp1_spin_veto"));
    }

    #[test]
    fn missing_spin_history_does_not_veto() {
        let mut rows = spin_box_rows(false);
        rows.push(candle(BASE + 5 * BAR_MS, 99.8, 99.85, 99.45, 99.5));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 6 * BAR_MS;
        let (out, trace) = run(&s);
        assert!(trace.iter().any(|t| t.reason == "btp1_spin_no_history"));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].side, Side::Short);
    }
}
