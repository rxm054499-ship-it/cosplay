//! 决策入口：组装 Feature → Structure → Entry → Ladder → Risk。
//!
//! 本文件只做编排，不实现指标、评分或价位算法。

use crate::entry::{band_v1::BandV1Policy, EntryContext, EntryPolicy};
use crate::features;
use crate::ladder;
use crate::management::{self, ManagementAction, PositionView};
use crate::micro::{self, MicroView};
use crate::regime::{self, Regime};
use crate::risk::{self, RiskContext};
use crate::structure;
use crate::types::{
    BandRuntimeState, Candle, DecisionTrace, OrderIntent, Side, StateSnapshot, SymbolStrategy,
};

#[derive(Debug, thiserror::Error)]
pub enum OrchestratorError {
    #[error("快照非法: {0}")]
    InvalidInput(String),
}

/// 决策入口：校验快照后返回订单意图。
pub fn calc_orders(snapshot: &StateSnapshot) -> Result<Vec<OrderIntent>, OrchestratorError> {
    let mut trace = Vec::new();
    calc(snapshot, &mut trace)
}

/// 与 `calc_orders` 同一入口；回测通过它收集决策原因码。
pub fn calc_orders_traced(
    snapshot: &StateSnapshot,
    trace: &mut Vec<DecisionTrace>,
) -> Result<Vec<OrderIntent>, OrchestratorError> {
    calc(snapshot, trace)
}

fn calc(
    snapshot: &StateSnapshot,
    trace: &mut Vec<DecisionTrace>,
) -> Result<Vec<OrderIntent>, OrchestratorError> {
    if snapshot.timestamp_ms < 0 {
        return Err(OrchestratorError::InvalidInput(
            "timestamp_ms 不能为负数".into(),
        ));
    }

    let mut out = Vec::new();
    for sym in &snapshot.params.symbols {
        calc_symbol(snapshot, sym, &mut out, trace);
    }
    Ok(out)
}

fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    let Some(p) = &sym.resistance_band else {
        return;
    };
    if !p.enabled {
        return;
    }

    let Some(candles_1m) = snapshot.candles.get(&sym.symbol) else {
        trace.push(reason(&sym.symbol, "band_no_data"));
        return;
    };
    let candles_15m = resample_15m(candles_1m);
    let Some(f) = features::compute(&candles_15m, p) else {
        trace.push(reason(&sym.symbol, "band_no_data"));
        return;
    };
    let s = structure::build(&candles_15m, &f, p);
    let regime = regime::detect(&candles_15m, &f, &s, p);
    let breakout_quality = if regime != Regime::Range {
        candles_15m
            .last()
            .map(|bar| regime::breakout_quality(candles_1m, bar.ts_ms, f.atr, p))
    } else {
        None
    };
    let micro_view = if p.micro_enabled {
        micro::compute(candles_1m, p)
    } else {
        None
    };
    let structure_valid = s.valid;
    if !structure_valid {
        cancel_band_entries(snapshot, &sym.symbol, "band_cancel_invalid", sym.leverage, out);
    }

    let Some(inst) = snapshot.instruments.get(&sym.symbol) else {
        trace.push(reason(&sym.symbol, "band_no_instrument"));
        return;
    };
    if inst.ct_val <= 0.0
        || inst.tick_sz <= 0.0
        || inst.min_sz < 0.0
        || inst.lot_sz < 0.0
        || !sym.leverage.is_finite()
        || sym.leverage <= 0.0
    {
        trace.push(reason(&sym.symbol, "band_bad_instrument"));
        return;
    }

    let mark = candles_1m
        .last()
        .map(|c| c.close)
        .filter(|v| v.is_finite() && *v > 0.0);
    let Some(mark) = mark else {
        trace.push(reason(&sym.symbol, "band_no_mark"));
        return;
    };

    let budget_margin = p.rung_base_margin_usdt * p.rung_budget_multiple;
    if !budget_margin.is_finite() || budget_margin <= 0.0 {
        trace.push(reason(&sym.symbol, "band_bad_budget"));
        return;
    }

    let existing_symbol = symbol_margin(snapshot, &sym.symbol, sym.leverage);
    let existing_gross = gross_margin(snapshot);
    let max_symbol = p.max_symbol_margin_usdt.max(0.0);
    let max_gross = p.max_gross_margin_usdt.max(0.0);
    let available = snapshot.available_usdt.unwrap_or(snapshot.balance_usdt);

    let mut risk_ctx = RiskContext {
        leverage: sym.leverage,
        remaining_symbol_margin_usdt: (max_symbol - existing_symbol).max(0.0),
        remaining_gross_margin_usdt: (max_gross - existing_gross).max(0.0),
        remaining_available_usdt: available.max(0.0),
        max_level_notional_usdt: p.max_level_notional_usdt.max(0.0),
    };

    let policy = BandV1Policy;
    let ctx = EntryContext {
        mark,
        leverage: sym.leverage,
        budget_margin_usdt: budget_margin,
        fee_bps: 0.0,
        micro: micro_view,
        regime,
        breakout_quality,
    };

    let (long_pos, short_pos) = position_views(snapshot, &sym.symbol, sym.leverage);
    let (primary, hedge) = match (long_pos, short_pos) {
        (Some(l), Some(h)) => {
            if l.margin >= h.margin {
                (Some(l), Some(h))
            } else {
                (Some(h), Some(l))
            }
        }
        (Some(l), None) => (Some(l), None),
        (None, Some(h)) => (Some(h), None),
        (None, None) => (None, None),
    };

    let state = snapshot
        .band_state
        .get(&sym.symbol)
        .cloned()
        .unwrap_or_else(BandRuntimeState::fail_closed);

    let before = out.len();
    // 未产生委托时优先暴露结构失效的真实原因，避免全部折叠成 band_no_signal。
    let mut reject_reason = if !structure_valid {
        s.invalid_reason
            .clone()
            .unwrap_or_else(|| "band_invalid".to_string())
    } else {
        "band_no_signal".to_string()
    };
    let vol_spike = f.atr_rank > 0.95;
    if vol_spike {
        cancel_band_entries(snapshot, &sym.symbol, "band_cancel_vol_spike", sym.leverage, out);
        reject_reason = "band_vol_spike".into();
    }

    let mut lifecycle_active = false;
    let mut close_all = false;

    if let Some(primary_pos) = &primary {
        let input = management::ManagementInput {
            pos_mode: snapshot.pos_mode.as_deref(),
            primary: primary_pos,
            hedge: hedge.as_ref(),
            state: &state,
            features: &f,
            structure: &s,
            params: p,
            mark,
            now_ms: snapshot.timestamp_ms,
            leverage: sym.leverage,
        };
        for action in management::manage(&input, regime != Regime::Range) {
            match action {
                ManagementAction::CancelEntries => {
                    cancel_entry_orders(snapshot, &sym.symbol, "band_cancel_mgmt", sym.leverage, out);
                }
                ManagementAction::SoftReduce { fraction } => {
                    lifecycle_active = true;
                    emit_market_reduce(
                        &sym.symbol,
                        inst,
                        primary_pos.side,
                        primary_pos.size * fraction,
                        "band_soft_reduce",
                        sym.leverage,
                        out,
                    );
                }
                ManagementAction::OpenHedge {
                    fraction,
                    offset_atr,
                    slice,
                } => {
                    lifecycle_active = true;
                    emit_hedge(
                        snapshot,
                        &sym.symbol,
                        inst,
                        &f,
                        mark,
                        primary_pos,
                        fraction,
                        offset_atr,
                        slice,
                        sym.leverage,
                        out,
                        &mut risk_ctx,
                        &mut reject_reason,
                    );
                }
                ManagementAction::CloseHedge { fraction, reason, .. } => {
                    lifecycle_active = true;
                    if let Some(h) = &hedge {
                        emit_market_reduce(
                            &sym.symbol,
                            inst,
                            h.side,
                            h.size * fraction,
                            &reason,
                            sym.leverage,
                            out,
                        );
                    }
                }
                ManagementAction::CloseAll { reason } => {
                    lifecycle_active = true;
                    close_all = true;
                    reject_reason = reason;
                    emit_market_reduce(
                        &sym.symbol,
                        inst,
                        primary_pos.side,
                        primary_pos.size,
                        "band_closeall",
                        sym.leverage,
                        out,
                    );
                    if let Some(h) = &hedge {
                        emit_market_reduce(
                            &sym.symbol,
                            inst,
                            h.side,
                            h.size,
                            "band_closeall",
                            sym.leverage,
                            out,
                        );
                    }
                }
            }
        }
    }

    if close_all {
        if out.len() == before {
            trace.push(reason(&sym.symbol, &reject_reason));
        }
        return;
    }

    // 止盈止损独立于状态机；锁仓期间也保留主仓 TP/SL 与对冲仓 SL。
    if let Some(primary_pos) = &primary {
        emit_exits(snapshot, sym, inst, p, &f, &s, mark, primary_pos, regime, out);
    }
    if let Some(h) = &hedge {
        emit_hedge_stop(snapshot, &sym.symbol, inst, &f, h, sym.leverage, out);
    }

    if !lifecycle_active && (regime != Regime::Range || !vol_spike) && structure_valid {
        if let Some(primary_pos) = &primary {
            let filled = ((primary_pos.margin / budget_margin).round() as usize)
                .clamp(1, p.rung_count.max(1));
            let next_rung = filled + 1;
            if next_rung <= p.rung_count {
                if let Some(dec) = policy.evaluate_add(primary_pos.side, next_rung, &f, &s, &ctx, p) {
                    let stop = stop_price(primary_pos.side, &s, &f, p, primary_pos.entry);
                    let zone_ok = match dec.side {
                        Side::Long => dec.zone_lo > stop,
                        Side::Short => dec.zone_hi < stop,
                    };
                    if zone_ok {
                        emit_ladder(
                            snapshot,
                            &sym.symbol,
                            inst,
                            mark,
                            sym.leverage,
                            &dec,
                            p,
                            micro_view.as_ref(),
                            out,
                            &mut risk_ctx,
                            &mut reject_reason,
                        );
                    } else {
                        reject_reason = "band_rung_beyond_stop".into();
                    }
                }
            }
        } else {
            // 空仓：首仓正态梯，主/逆势侧由 EntryPolicy 评分决定。
            for side in [Side::Long, Side::Short] {
                if let Some(dec) = policy.evaluate_side(side, &f, &s, &ctx, p) {
                    emit_ladder(
                        snapshot,
                        &sym.symbol,
                        inst,
                        mark,
                        sym.leverage,
                        &dec,
                        p,
                        micro_view.as_ref(),
                        out,
                        &mut risk_ctx,
                        &mut reject_reason,
                    );
                }
            }
        }
    }

    if out.len() == before {
        trace.push(reason(&sym.symbol, &reject_reason));
    }
}

fn position_views(
    snapshot: &StateSnapshot,
    symbol: &str,
    leverage: f64,
) -> (Option<PositionView>, Option<PositionView>) {
    let mut long_size = 0.0;
    let mut short_size = 0.0;
    let mut long_notional = 0.0;
    let mut short_notional = 0.0;
    let mut long_opened = i64::MAX;
    let mut short_opened = i64::MAX;
    for p in &snapshot.positions {
        if p.symbol != symbol || p.size <= 0.0 {
            continue;
        }
        match p.side {
            Side::Long => {
                long_size += p.size;
                long_notional += p.entry_price * p.size;
                if p.opened_ms > 0 {
                    long_opened = long_opened.min(p.opened_ms);
                }
            }
            Side::Short => {
                short_size += p.size;
                short_notional += p.entry_price * p.size;
                if p.opened_ms > 0 {
                    short_opened = short_opened.min(p.opened_ms);
                }
            }
        }
    }
    let long = if long_size > 0.0 {
        Some(PositionView {
            side: Side::Long,
            size: long_size,
            entry: long_notional / long_size,
            margin: long_notional / leverage,
            opened_ms: if long_opened == i64::MAX { 0 } else { long_opened },
        })
    } else {
        None
    };
    let short = if short_size > 0.0 {
        Some(PositionView {
            side: Side::Short,
            size: short_size,
            entry: short_notional / short_size,
            margin: short_notional / leverage,
            opened_ms: if short_opened == i64::MAX { 0 } else { short_opened },
        })
    } else {
        None
    };
    (long, short)
}

fn emit_market_reduce(
    symbol: &str,
    inst: &crate::types::InstrumentSpec,
    side: Side,
    raw_size: f64,
    reason: &str,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    let base_lot = inst.lot_sz * inst.ct_val;
    let base_min = inst.min_sz * inst.ct_val;
    let size = if base_lot > 0.0 {
        (raw_size / base_lot).floor() * base_lot
    } else {
        raw_size
    };
    if !size.is_finite() || size <= 0.0 || size + 1e-12 < base_min {
        return;
    }
    out.push(OrderIntent {
        symbol: symbol.to_string(),
        side,
        action: "place".into(),
        order_type: "market".into(),
        price: 0.0,
        size,
        reduce_only: true,
        reason: reason.to_string(),
        leverage,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_hedge(
    snapshot: &StateSnapshot,
    symbol: &str,
    inst: &crate::types::InstrumentSpec,
    f: &crate::features::FeatureSet,
    mark: f64,
    primary: &PositionView,
    fraction: f64,
    offset_atr: f64,
    slice: usize,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
    risk_ctx: &mut RiskContext,
    reject_reason: &mut String,
) {
    if fraction <= 0.0 {
        return;
    }
    let hedge_side = match primary.side {
        Side::Long => Side::Short,
        Side::Short => Side::Long,
    };
    let raw_size = primary.size * fraction;
    let base_lot = inst.lot_sz * inst.ct_val;
    let base_min = inst.min_sz * inst.ct_val;
    let size = if base_lot > 0.0 {
        (raw_size / base_lot).floor() * base_lot
    } else {
        raw_size
    };
    if !size.is_finite() || size <= 0.0 || size + 1e-12 < base_min {
        *reject_reason = "band_hedge_min_size".into();
        return;
    }

    let offset = (offset_atr * f.atr).max(inst.tick_sz);
    let raw_price = match hedge_side {
        Side::Short => mark + offset,
        Side::Long => mark - offset,
    };
    let Some(price) = align_price(raw_price, inst.tick_sz, hedge_side) else {
        *reject_reason = "band_hedge_price".into();
        return;
    };
    if !price_is_passive(price, mark, inst.tick_sz, hedge_side) {
        *reject_reason = "band_hedge_price".into();
        return;
    }
    if has_open_order(snapshot, symbol, hedge_side, price, inst.tick_sz) {
        return;
    }

    let notional = size * price;
    let margin = notional / leverage;
    if !margin.is_finite()
        || margin > risk_ctx.remaining_symbol_margin_usdt
        || margin > risk_ctx.remaining_gross_margin_usdt
        || margin > risk_ctx.remaining_available_usdt
    {
        *reject_reason = "risk_symbol_margin".into();
        return;
    }
    risk::commit_level(notional, margin, risk_ctx);
    out.push(OrderIntent {
        symbol: symbol.to_string(),
        side: hedge_side,
        action: "place".into(),
        order_type: "limit".into(),
        price,
        size,
        reduce_only: false,
        reason: format!("band_hedge_{}", slice),
        leverage,
    });
}

fn emit_hedge_stop(
    snapshot: &StateSnapshot,
    symbol: &str,
    inst: &crate::types::InstrumentSpec,
    f: &crate::features::FeatureSet,
    hedge: &PositionView,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    let stop = match hedge.side {
        Side::Short => hedge.entry + 2.0 * f.atr,
        Side::Long => hedge.entry - 2.0 * f.atr,
    };
    let valid = match hedge.side {
        Side::Short => stop > hedge.entry + inst.tick_sz,
        Side::Long => stop < hedge.entry - inst.tick_sz,
    };
    if !valid || has_reduce_order(snapshot, symbol, hedge.side, stop, inst.tick_sz) {
        return;
    }
    let Some(price) = align_price(stop, inst.tick_sz, hedge.side) else {
        return;
    };
    out.push(OrderIntent {
        symbol: symbol.to_string(),
        side: hedge.side,
        action: "place".into(),
        order_type: "algo_sl".into(),
        price,
        size: hedge.size,
        reduce_only: true,
        reason: "band_hedge_sl".into(),
        leverage,
    });
}

#[allow(clippy::too_many_arguments)]
fn emit_ladder(
    snapshot: &StateSnapshot,
    symbol: &str,
    inst: &crate::types::InstrumentSpec,
    mark: f64,
    leverage: f64,
    decision: &crate::entry::EntryDecision,
    p: &crate::types::ResistanceBandParams,
    micro: Option<&MicroView>,
    out: &mut Vec<OrderIntent>,
    risk_ctx: &mut RiskContext,
    reject_reason: &mut String,
) {
    let notional_budget = decision.budget_margin_usdt * leverage;
    let levels = ladder::build_normal_ladder(
        decision.anchor,
        decision.sigma,
        decision.zone_lo,
        decision.zone_hi,
        p.levels_per_rung,
        notional_budget,
        decision.side,
    );
    if levels.is_empty() {
        *reject_reason = "band_no_ladder".into();
        return;
    }

    for (i, level) in levels.iter().enumerate() {
        let Some(price) = align_price(level.price, inst.tick_sz, decision.side) else {
            *reject_reason = "band_price_align".into();
            continue;
        };
        if !price_is_passive(price, mark, inst.tick_sz, decision.side) {
            *reject_reason = "band_price_cross_mark".into();
            continue;
        }
        // 1m 微结构决定的重挂阈值：新旧价差过小时不重复下单，也不撤旧单。
        if let Some(m) = micro {
            if p.micro_requote_atr > 0.0 && m.atr.is_finite() && m.atr > 0.0 {
                let threshold = p.micro_requote_atr * m.atr;
                if has_near_entry_order(
                    snapshot,
                    symbol,
                    decision.side,
                    price,
                    &decision.reason,
                    i,
                    threshold,
                ) {
                    continue;
                }
            }
        }
        if has_open_order(snapshot, symbol, decision.side, price, inst.tick_sz)
            || has_same_intent(out, symbol, decision.side, price, inst.tick_sz)
        {
            continue;
        }

        let margin = match risk::check_level(level.notional_usdt, risk_ctx) {
            Ok(m) => m,
            Err(e) => {
                *reject_reason = e.reason().to_string();
                continue;
            }
        };
        let raw_size = level.notional_usdt / price;
        let base_lot = inst.lot_sz * inst.ct_val;
        let base_min = inst.min_sz * inst.ct_val;
        let size = if base_lot > 0.0 {
            (raw_size / base_lot).floor() * base_lot
        } else {
            raw_size
        };
        if !size.is_finite() || size <= 0.0 || size + 1e-12 < base_min {
            *reject_reason = "band_min_size".into();
            continue;
        }

        risk::commit_level(level.notional_usdt, margin, risk_ctx);
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side: decision.side,
            action: "place".into(),
            order_type: "limit".into(),
            price,
            size,
            reduce_only: false,
            reason: format!("{}_l{}", decision.reason, i),
            leverage,
        });
    }
}

fn emit_exits(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    inst: &crate::types::InstrumentSpec,
    p: &crate::types::ResistanceBandParams,
    f: &crate::features::FeatureSet,
    s: &crate::structure::MarketStructure,
    mark: f64,
    pos: &PositionView,
    regime: Regime,
    out: &mut Vec<OrderIntent>,
) {
    if pos.size <= 0.0 {
        return;
    }
    let tick = inst.tick_sz;
    let (tp, sl) = match (regime, pos.side) {
        (Regime::BreakoutUp, Side::Long) => (
            pos.entry + p.breakout_tp_atr * f.atr,
            s.extreme_hi - p.breakout_fail_atr * f.atr,
        ),
        (Regime::BreakoutDown, Side::Short) => (
            pos.entry - p.breakout_tp_atr * f.atr,
            s.extreme_lo + p.breakout_fail_atr * f.atr,
        ),
        _ => (s.center, stop_price(pos.side, s, f, p, pos.entry)),
    };

    let tp_valid = match pos.side {
        Side::Long => tp > pos.entry + tick && tp > mark + tick,
        Side::Short => tp < pos.entry - tick && tp < mark - tick,
    };
    if tp_valid && !has_reduce_order(snapshot, &sym.symbol, pos.side, tp, tick) {
        if let Some(price) = align_price(tp, tick, pos.side) {
            out.push(OrderIntent {
                symbol: sym.symbol.clone(),
                side: pos.side,
                action: "place".into(),
                order_type: "algo_tp".into(),
                price,
                size: pos.size,
                reduce_only: true,
                reason: "band_tp".into(),
                leverage: sym.leverage,
            });
        }
    }

    let sl_valid = match pos.side {
        Side::Long => sl < pos.entry - tick && sl < mark - tick,
        Side::Short => sl > pos.entry + tick && sl > mark + tick,
    };
    if sl_valid && !has_reduce_order(snapshot, &sym.symbol, pos.side, sl, tick) {
        if let Some(price) = align_price(sl, tick, pos.side) {
            out.push(OrderIntent {
                symbol: sym.symbol.clone(),
                side: pos.side,
                action: "place".into(),
                order_type: "algo_sl".into(),
                price,
                size: pos.size,
                reduce_only: true,
                reason: "band_sl".into(),
                leverage: sym.leverage,
            });
        }
    }
}

fn stop_price(
    side: Side,
    s: &crate::structure::MarketStructure,
    f: &crate::features::FeatureSet,
    p: &crate::types::ResistanceBandParams,
    entry: f64,
) -> f64 {
    match side {
        Side::Long => (s.center - p.fail_z * s.width).min(entry - 0.5 * f.atr),
        Side::Short => (s.center + p.fail_z * s.width).max(entry + 0.5 * f.atr),
    }
}

fn cancel_band_entries(
    snapshot: &StateSnapshot,
    symbol: &str,
    reason: &str,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    for o in &snapshot.open_orders {
        if o.symbol == symbol && !o.reduce_only && o.reason.starts_with("band") {
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: o.side,
                action: "cancel".into(),
                order_type: "limit".into(),
                price: o.price,
                size: o.size,
                reduce_only: false,
                reason: reason.to_string(),
                leverage,
            });
        }
    }
}

fn cancel_entry_orders(
    snapshot: &StateSnapshot,
    symbol: &str,
    reason: &str,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    for o in &snapshot.open_orders {
        let is_entry = o.reason.starts_with("band_entry") || o.reason.starts_with("band_rung");
        if o.symbol == symbol && !o.reduce_only && is_entry {
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: o.side,
                action: "cancel".into(),
                order_type: "limit".into(),
                price: o.price,
                size: o.size,
                reduce_only: false,
                reason: reason.to_string(),
                leverage,
            });
        }
    }
}

fn has_same_intent(out: &[OrderIntent], symbol: &str, side: Side, price: f64, tick: f64) -> bool {
    out.iter().any(|i| {
        i.symbol == symbol
            && i.action == "place"
            && i.side == side
            && !i.reduce_only
            && (i.price - price).abs() <= tick * 0.5
    })
}

fn has_reduce_order(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    price: f64,
    tick: f64,
) -> bool {
    // 交易所条件单对账后 reason 为空，不能用 reason 去重；按 side/price/reduce_only 判断。
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && (o.price - price).abs() <= tick * 0.5
    })
}

fn reason(symbol: &str, reason: &str) -> DecisionTrace {
    let _ = symbol;
    DecisionTrace {
        symbol: symbol.to_string(),
        reason: reason.to_string(),
    }
}

/// 1m K 线 → 完整 15m K 线；丢弃未走完的当前 15m 桶与不完整桶。
fn resample_15m(candles: &[Candle]) -> Vec<Candle> {
    if candles.len() >= 2 {
        let step = candles[1].ts_ms - candles[0].ts_ms;
        if step >= 15 * 60 * 1000 {
            return candles.to_vec();
        }
    }
    const BUCKET: i64 = 15 * 60 * 1000;
    let mut out = Vec::new();
    let mut current_bucket: Option<i64> = None;
    let mut bucket: Vec<&Candle> = Vec::new();

    let flush = |bucket: &mut Vec<&Candle>, out: &mut Vec<Candle>| {
        if bucket.len() == 15 {
            let first = bucket[0];
            let last = *bucket.last().unwrap();
            out.push(Candle {
                ts_ms: first.ts_ms,
                open: first.open,
                high: bucket.iter().map(|c| c.high).fold(f64::NEG_INFINITY, f64::max),
                low: bucket.iter().map(|c| c.low).fold(f64::INFINITY, f64::min),
                close: last.close,
                volume: bucket.iter().map(|c| c.volume).sum(),
            });
        }
        bucket.clear();
    };

    for c in candles {
        let b = c.ts_ms - c.ts_ms.rem_euclid(BUCKET);
        if current_bucket != Some(b) {
            if current_bucket.is_some() {
                flush(&mut bucket, &mut out);
            }
            current_bucket = Some(b);
        }
        bucket.push(c);
    }
    // 最后一个桶可能未走完：只有恰好 15 根才纳入。
    flush(&mut bucket, &mut out);
    out
}

fn align_price(price: f64, tick: f64, side: Side) -> Option<f64> {
    if !price.is_finite() || price <= 0.0 || !tick.is_finite() || tick <= 0.0 {
        return None;
    }
    let aligned = match side {
        Side::Long => (price / tick).floor() * tick,
        Side::Short => (price / tick).ceil() * tick,
    };
    if aligned.is_finite() && aligned > 0.0 {
        Some(aligned)
    } else {
        None
    }
}

fn price_is_passive(price: f64, mark: f64, tick: f64, side: Side) -> bool {
    match side {
        Side::Long => price <= mark - tick * 0.999,
        Side::Short => price >= mark + tick * 0.999,
    }
}

fn has_open_order(snapshot: &StateSnapshot, symbol: &str, side: Side, price: f64, tick: f64) -> bool {
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && !o.reduce_only
            && (o.price - price).abs() <= tick * 0.5
    })
}

/// 同 reason（同档位）、同 symbol、同 side 的入场挂单与目标价差小于阈值时视为已就位。
fn has_near_entry_order(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    price: f64,
    base_reason: &str,
    level_index: usize,
    threshold: f64,
) -> bool {
    let slot_reason = format!("{base_reason}_l{level_index}");
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && !o.reduce_only
            && o.reason == slot_reason
            && (o.price - price).abs() < threshold
    })
}

fn symbol_margin(snapshot: &StateSnapshot, symbol: &str, leverage: f64) -> f64 {
    let mut margin = 0.0;
    for p in &snapshot.positions {
        if p.symbol == symbol {
            margin += p.entry_price * p.size / leverage;
        }
    }
    for o in &snapshot.open_orders {
        if o.symbol == symbol {
            margin += o.price * o.size / leverage;
        }
    }
    margin.max(0.0)
}

fn gross_margin(snapshot: &StateSnapshot) -> f64 {
    let mut margin = 0.0;
    for p in &snapshot.positions {
        let lev = snapshot
            .params
            .symbols
            .iter()
            .find(|s| s.symbol == p.symbol)
            .map(|s| s.leverage)
            .unwrap_or(1.0)
            .max(1e-9);
        margin += p.entry_price * p.size / lev;
    }
    for o in &snapshot.open_orders {
        let lev = snapshot
            .params
            .symbols
            .iter()
            .find(|s| s.symbol == o.symbol)
            .map(|s| s.leverage)
            .unwrap_or(1.0)
            .max(1e-9);
        margin += o.price * o.size / lev;
    }
    margin.max(0.0)
}

/// 只读诊断入口：按 symbol 返回最新一根完整 15m 的结构与入场候选，供回测可视化。
///
/// 复用 `features` / `structure` / `entry`，不产生任何委托，也不改变决策路径。
pub fn diagnostics(snapshot: &StateSnapshot) -> Result<Vec<serde_json::Value>, OrchestratorError> {
    let mut rows = Vec::new();
    for sym in &snapshot.params.symbols {
        let Some(p) = &sym.resistance_band else {
            continue;
        };
        if !p.enabled {
            continue;
        }
        let Some(candles_1m) = snapshot.candles.get(&sym.symbol) else {
            continue;
        };
        let candles_15m = resample_15m(candles_1m);
        let Some(f) = features::compute(&candles_15m, p) else {
            continue;
        };
        let s = structure::build(&candles_15m, &f, p);
        let regime = regime::detect(&candles_15m, &f, &s, p);
        let breakout_quality = if regime != Regime::Range {
            candles_15m
                .last()
                .map(|bar| regime::breakout_quality(candles_1m, bar.ts_ms, f.atr, p))
        } else {
            None
        };
        let micro_view = if p.micro_enabled {
            micro::compute(candles_1m, p)
        } else {
            None
        };
        let mark = candles_1m
            .last()
            .map(|c| c.close)
            .filter(|v| v.is_finite() && *v > 0.0)
            .unwrap_or(f.close);
        let ctx = EntryContext {
            mark,
            leverage: sym.leverage,
            budget_margin_usdt: p.rung_base_margin_usdt * p.rung_budget_multiple,
            fee_bps: 0.0,
            micro: micro_view,
            regime,
            breakout_quality,
        };

        let mut entries = Vec::new();
        for side in [Side::Long, Side::Short] {
            if let Some(d) = BandV1Policy.evaluate_side(side, &f, &s, &ctx, p) {
                let prices: Vec<f64> = ladder::build_normal_ladder(
                    d.anchor,
                    d.sigma,
                    d.zone_lo,
                    d.zone_hi,
                    p.levels_per_rung,
                    d.budget_margin_usdt * sym.leverage,
                    side,
                )
                .into_iter()
                .map(|level| level.price)
                .collect();
                entries.push(serde_json::json!({
                    "side": side.as_str(),
                    "anchor": d.anchor,
                    "zone_lo": d.zone_lo,
                    "zone_hi": d.zone_hi,
                    "score": d.score,
                    "is_secondary": d.is_secondary,
                    "reason": d.reason,
                    "prices": prices,
                }));
            }
        }

        rows.push(serde_json::json!({
            "symbol": sym.symbol,
            "ts_ms": snapshot.timestamp_ms,
            "regime": regime.as_str(),
            "close": f.close,
            "atr": f.atr,
            "atr_rank": f.atr_rank,
            "center": s.center,
            "width": s.width,
            "lo": s.lo,
            "hi": s.hi,
            "extreme_lo": s.extreme_lo,
            "extreme_hi": s.extreme_hi,
            "extreme_lo_valid": s.extreme_lo_valid,
            "extreme_hi_valid": s.extreme_hi_valid,
            "center_next": s.center_next,
            "hi_next": s.hi_next,
            "lo_next": s.lo_next,
            "forecast_confidence": s.forecast_confidence,
            "forecast_active": s.forecast_active,
            "breakout_quality": breakout_quality.map(|q| serde_json::json!({
                "efficiency": q.efficiency,
                "max_bar_atr": q.max_bar_atr,
                "ok": q.ok,
            })),
            "valid": s.valid,
            "invalid_reason": s.invalid_reason,
            "containment": s.containment,
            "trend_strength": s.trend_strength,
            "touches_lo": s.touches_lo,
            "touches_hi": s.touches_hi,
            "entries": entries,
        }));
    }
    Ok(rows)
}

/// 只读周期结算诊断。当前返回空列表。
pub fn settlement_diagnostics(
    _snapshot: &StateSnapshot,
    _anchor_ms: i64,
) -> Result<Vec<serde_json::Value>, OrchestratorError> {
    Ok(Vec::new())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tests_support::params;

    fn c(ts: i64, price: f64) -> Candle {
        Candle {
            ts_ms: ts,
            open: price,
            high: price + 0.5,
            low: price - 0.5,
            close: price,
            volume: 10.0,
        }
    }

    fn snapshot(enabled: bool) -> StateSnapshot {
        let mut candles = Vec::new();
        for i in 0..(15 * 30) {
            let price = 100.0 + ((i % 20) as f64 - 10.0) * 0.1;
            candles.push(c(i as i64 * 60_000, price));
        }
        let mut instruments = std::collections::HashMap::new();
        instruments.insert(
            "BTC-USDT-SWAP".to_string(),
            crate::types::InstrumentSpec {
                ct_val: 0.01,
                lot_sz: 1.0,
                min_sz: 1.0,
                tick_sz: 0.1,
            },
        );
        let mut p = params();
        p.enabled = enabled;
        p.vwap_n = 15;
        p.ema_slow = 5;
        p.atr_rank_n = 5;
        p.extreme_lookback_bars = 15;
        p.extreme_confirm_bars = 1;
        p.band_min_bps = 1.0;
        p.band_max_bps = 100000.0;
        p.band_containment_min = 0.0;
        p.touch_min = 0;
        p.trend_max = 100.0;
        p.levels_per_rung = 2;
        p.max_level_notional_usdt = 10.0;

        StateSnapshot {
            timestamp_ms: 1_000_000,
            balance_usdt: 1000.0,
            available_usdt: Some(1000.0),
            equity_peak_usdt: 1000.0,
            budget_base_usdt: 1000.0,
            tickers: vec![],
            price_samples: Default::default(),
            require_realtime_entry_fast: false,
            positions: vec![],
            open_orders: vec![],
            candles: std::collections::HashMap::from([("BTC-USDT-SWAP".to_string(), candles)]),
            instruments,
            params: crate::types::StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol: "BTC-USDT-SWAP".to_string(),
                    group: "majors".to_string(),
                    leverage: 10.0,
                    resistance_band: Some(p),
                }],
            },
            recent_fills: vec![],
            engine_start_ms: 0,
            pos_mode: None,
            band_state: Default::default(),
        }
    }

    #[test]
    fn disabled_produces_no_orders() {
        let s = snapshot(false);
        assert!(calc_orders(&s).unwrap().is_empty());
    }

    #[test]
    fn enabled_path_runs_without_panic() {
        let s = snapshot(true);
        let intents = calc_orders(&s).unwrap();
        // 具体是否成交取决于合成数据；这里只验证路径可执行且输出结构合法。
        for i in &intents {
            assert_eq!(i.action, "place");
            assert_eq!(i.order_type, "limit");
            assert!(i.price > 0.0 && i.size > 0.0);
        }
    }

    #[test]
    fn position_emits_reduce_only_take_profit() {
        let mut s = snapshot(true);
        s.positions.push(crate::types::Position {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            size: 0.5,
            entry_price: 96.0,
            opened_ms: 0,
        });
        if let Some(rows) = s.candles.get_mut("BTC-USDT-SWAP") {
            if let Some(last) = rows.last_mut() {
                last.close = 97.5;
                last.low = 97.0;
                last.high = 98.0;
            }
        }
        let intents = calc_orders(&s).unwrap();
        assert!(intents
            .iter()
            .any(|i| i.reduce_only && i.order_type == "algo_tp"));
        assert!(intents
            .iter()
            .all(|i| !i.reason.starts_with("band_entry_")));
    }

    #[test]
    fn existing_algo_tp_prevents_duplicate() {
        let mut s = snapshot(true);
        s.positions.push(crate::types::Position {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            size: 0.5,
            entry_price: 96.0,
            opened_ms: 0,
        });
        if let Some(rows) = s.candles.get_mut("BTC-USDT-SWAP") {
            if let Some(last) = rows.last_mut() {
                last.close = 97.5;
                last.low = 97.0;
                last.high = 98.0;
            }
        }
        let first = calc_orders(&s).unwrap();
        let tp = first
            .iter()
            .find(|i| i.order_type == "algo_tp")
            .expect("first take profit");
        // 交易所条件单对账后 reason 为空；用 side/price/reduce_only 去重。
        s.open_orders.push(crate::types::OpenOrder {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: tp.side,
            price: tp.price,
            size: tp.size,
            reduce_only: true,
            reason: "".to_string(),
            ts_ms: 0,
        });
        let second = calc_orders(&s).unwrap();
        assert!(!second.iter().any(|i| i.order_type == "algo_tp"));
    }

    #[test]
    fn emit_hedge_places_passive_limit_order() {
        let s = snapshot(true);
        let inst = s.instruments.get("BTC-USDT-SWAP").unwrap();
        let f = crate::features::FeatureSet {
            close: 97.5,
            ema_fast: 99.0,
            ema_slow: 100.0,
            slope_ema: -0.8,
            macd_dif: -0.6,
            macd_dea: -0.3,
            macd_hist: -0.3,
            macd_hist_slope: -0.4,
            kdj_k: 70.0,
            kdj_d: 75.0,
            kdj_j: 60.0,
            kdj_cross: -1,
            atr: 1.0,
            atr_rank: 0.8,
            vol_ratio: 1.0,
            vwap: 100.0,
            obv_slope: -0.2,
        };
        let primary = PositionView {
            side: Side::Long,
            size: 0.5,
            entry: 100.0,
            margin: 5.0,
            opened_ms: 0,
        };
        let mut risk_ctx = RiskContext {
            leverage: 10.0,
            remaining_symbol_margin_usdt: 30.0,
            remaining_gross_margin_usdt: 50.0,
            remaining_available_usdt: 1000.0,
            max_level_notional_usdt: 10.0,
        };
        let mut out = Vec::new();
        let mut reject = String::new();
        emit_hedge(
            &s,
            "BTC-USDT-SWAP",
            inst,
            &f,
            97.5,
            &primary,
            0.5,
            0.0,
            1,
            10.0,
            &mut out,
            &mut risk_ctx,
            &mut reject,
        );
        let hedge = out.iter().find(|o| o.reason == "band_hedge_1").expect("hedge");
        assert_eq!(hedge.side, Side::Short);
        assert_eq!(hedge.order_type, "limit");
        assert!(hedge.price > 97.5);
        assert!(hedge.size > 0.0);
    }

    #[test]
    fn invalid_structure_cancels_band_entries() {        let mut s = snapshot(true);
        if let Some(p) = s.params.symbols[0].resistance_band.as_mut() {
            p.band_containment_min = 2.0; // 不可能满足 → 结构失效
        }
        s.open_orders.push(crate::types::OpenOrder {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            price: 97.0,
            size: 0.1,
            reduce_only: false,
            reason: "band_entry_long_l0".to_string(),
            ts_ms: 0,
        });
        let intents = calc_orders(&s).unwrap();
        assert!(intents
            .iter()
            .any(|i| i.action == "cancel" && i.reason == "band_cancel_invalid"));
    }
}
