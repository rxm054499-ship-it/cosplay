//! BTP1 离场：持仓管理、止损/止盈推导、保本、时间止损与提前离场。
//!
//! 只认本策略的归属数量（own_size）与自己挂出的单，不接管其它策略的仓位。
//! 任何改动都必须用同一交易日的回测逐条比对 orders/fills（golden test）。

use super::*;

pub(super) fn manage_position(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp1Params,
    inst: &InstrumentSpec,
    candles: &[Candle],
    pos: &Position,
    own_size: f64,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    let symbol = sym.symbol.as_str();
    let state = snapshot
        .btp1_state
        .get(symbol)
        .cloned()
        .unwrap_or_else(Btp1RuntimeState::default);
    if state.active_side != Some(pos.side) {
        trace.push(reason(symbol, "btp1_foreign_position"));
        return;
    }

    let now = snapshot.timestamp_ms;
    let Some(stop) = derive_stop_with_snapshot(snapshot, candles, pos, p, inst) else {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, own_size, sym.leverage, REASON_FORCE_EXIT));
        return;
    };
    let r = (pos.entry_price - stop).abs();
    if !(r.is_finite() && r > 0.0) {
        trace.push(reason(symbol, "btp1_no_stop_force_exit"));
        out.push(force_exit(symbol, pos, own_size, sym.leverage, REASON_FORCE_EXIT));
        return;
    }
    let tp = match pos.side {
        Side::Long => pos.entry_price + p.rr * r,
        Side::Short => pos.entry_price - p.rr * r,
    };
    if !(tp.is_finite() && tp > 0.0) {
        trace.push(reason(symbol, "btp1_bad_tp_force_exit"));
        out.push(force_exit(symbol, pos, own_size, sym.leverage, REASON_FORCE_EXIT));
        return;
    }

    let tol = inst.tick_sz.max(1e-12) * 1.5;
    let mark = latest_mark(snapshot, symbol, candles);

    // 阀门①：浮盈达到 be_trigger_r 后把止损移到保本价（入场价 ± 缓冲），
    // 避免“差一点打不到止盈又回撤成亏损”。止盈始终按原始 R 计算，不随保本变。
    let be_stop = if p.be_trigger_r > 0.0 {
        match mfe_r(candles, pos, now, r) {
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
        if let Some(m) = mark {
            let crossed = match pos.side {
                Side::Long => m <= be,
                Side::Short => m >= be,
            };
            if crossed {
                for order in snapshot
                    .open_orders
                    .iter()
                    .filter(|o| o.symbol == symbol && o.side == pos.side && is_own_reduce(o))
                {
                    out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
                }
                out.push(force_exit(symbol, pos, own_size, sym.leverage, REASON_BE_EXIT));
                trace.push(reason(symbol, "btp1_be_exit"));
                return;
            }
        }
    }

    let runner = runner_active(candles, pos, p, now, r);

    // 优先级 3：入场后第 N 根 1m 开盘时间止损（Runner 用独立上限）。
    // 先于挂止损/止盈执行，避免刚挂出的 reduce-only 单在离场后变成孤儿单。
    if p.time_stop_enabled && pos.opened_ms > 0 {
        let entry_bar = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
        let hold_bars = if runner {
            p.time_stop_runner_bars
        } else {
            p.time_stop_bars
        };
        if now >= entry_bar + hold_bars as i64 * BAR_MS {
            for order in snapshot
                .open_orders
                .iter()
                .filter(|o| o.symbol == symbol && o.side == pos.side && is_own_reduce(o))
            {
                out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
            }
            out.push(force_exit(symbol, pos, own_size, sym.leverage, REASON_TIME_STOP));
            trace.push(reason(symbol, "btp1_time_stop"));
            return;
        }
    }

    ensure_stop_orders(
        snapshot, symbol, pos, own_size, stop, be_stop, tol, sym.leverage, out, trace,
    );

    // 规则一/二：RSI 与 KDJ 共振极值（多超买 / 空超卖）。
    let need_indicator = p.indicator_exit_enabled || runner;
    let extreme = if need_indicator {
        indicator_extreme(candles, pos.side, p, now)
    } else {
        None
    };
    if need_indicator && extreme.is_none() {
        trace.push(reason(symbol, "btp1_indicator_no_history"));
    }
    let in_profit = mark
        .map(|m| match pos.side {
            Side::Long => m > pos.entry_price,
            Side::Short => m < pos.entry_price,
        })
        .unwrap_or(false);
    let profit_bps = mark
        .map(|m| match pos.side {
            Side::Long => (m / pos.entry_price - 1.0) * 10_000.0,
            Side::Short => (1.0 - m / pos.entry_price) * 10_000.0,
        })
        .unwrap_or(f64::NEG_INFINITY);

    // 优先级 3 已在上方（挂止损/止盈前）处理，这里只保留 Runner 与指标/RSI 离场。
    let mut exit_reason: Option<&str> = None;
    let mut exit_offset_bps = p.indicator_exit_offset_bps;
    if runner {
        if extreme == Some(true) {
            exit_reason = Some(REASON_RUNNER_EXTREME_EXIT);
        } else if runner_stall(candles, pos, p, now) {
            exit_reason = Some(REASON_RUNNER_STALL_EXIT);
        }
    } else if p.indicator_exit_enabled && in_profit && extreme == Some(true) {
        exit_reason = Some(REASON_INDICATOR_EXIT);
    }
    if exit_reason.is_none()
        && p.rsi_pattern_enabled
        && in_profit
        && profit_bps >= p.div_min_profit_bps
    {
        if rsi_spike_reversal(candles, pos.side, p, now) == Some(true) {
            exit_reason = Some(REASON_RSI_SPIKE_EXIT);
            exit_offset_bps = p.div_exit_offset_bps;
        } else if price_rsi_divergence(candles, pos.side, p, now) == Some(true) {
            exit_reason = Some(REASON_DIVERGENCE_EXIT);
            exit_offset_bps = p.div_exit_offset_bps;
        }
    }

    let special_prefixes = [
        "btp1indicatorexit",
        "btp1runnerexit",
        "btp1rsispikeexit",
        "btp1divergenceexit",
    ];
    let special = find_reduce_reason(snapshot, symbol, pos.side, &special_prefixes);

    if let Some(reason_text) = exit_reason {
        if let Some(m) = mark {
            let price = limit_exit_price(m, pos.side, exit_offset_bps);
            if price.is_finite() && price > 0.0 {
                match special {
                    None => {
                        out.push(limit_exit_intent(
                            symbol,
                            pos,
                            own_size,
                            price,
                            reason_text,
                            sym.leverage,
                        ));
                        trace.push(reason(symbol, "btp1_indicator_exit_place"));
                    }
                    Some(order) => {
                        let same = normalized_reason(&order.reason)
                            == normalized_reason(reason_text);
                        let stale = now.saturating_sub(order.ts_ms) >= p.exit_quote_interval_ms;
                        let size_mismatch = (order.size - own_size).abs() > 1e-9;
                        // 条件切换、数量与持仓不符、或按秒重挂：先撤旧单再挂新单。
                        if !same || size_mismatch || (p.exit_quote_enabled && stale) {
                            out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
                            out.push(limit_exit_intent(
                                symbol,
                                pos,
                                own_size,
                                price,
                                reason_text,
                                sym.leverage,
                            ));
                            trace.push(reason(symbol, "btp1_exit_requote"));
                        }
                    }
                }
            }
        }
        // Runner 不保留固定止盈；普通模式在特殊离场单已回显后撤掉固定止盈。
        if runner || special.is_some() {
            cancel_tp_orders(snapshot, symbol, pos.side, out);
        }
        if !out.is_empty() {
            trace.push(reason(symbol, "btp1_manage_exits"));
        }
        return;
    }

    // 无特殊离场信号：指标回中性并持续 N 根后，撤掉残留的指标/极值离场单；
    // 箱体峰值停滞单是不可逆的历史判定，不撤。
    if let Some(order) = special {
        let reason_key = normalized_reason(&order.reason);
        let is_stall = reason_key.contains("stall");
        let is_rsi = reason_key.contains("rsispike") || reason_key.contains("divergence");
        let keep = is_stall
            || if is_rsi {
                rsi_exit_active_recent(
                    candles,
                    pos.side,
                    p,
                    now,
                    p.div_cancel_bars,
                )
            } else {
                !indicator_neutral_for_bars(
                    candles,
                    pos.side,
                    p,
                    now,
                    p.indicator_exit_cancel_bars,
                )
            };
        if keep {
            // 保留离场单时，必须同时撤掉固定止盈，避免两张平仓单并存。
            cancel_tp_orders(snapshot, symbol, pos.side, out);
            if !out.is_empty() {
                trace.push(reason(symbol, "btp1_manage_exits"));
            }
            return;
        }
        out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
        if !out.is_empty() {
            trace.push(reason(symbol, "btp1_manage_exits"));
        }
        return;
    }
    // Runner 只负责提前离场，固定 1.5R 止盈继续保留作为兜底，避免“到目标价却没单成交”。
    if !has_reduce_near(snapshot, symbol, pos.side, tp, tol) {
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side: pos.side,
            action: "place".into(),
            // 止盈用 reduce-only 限价单，赚 maker 费率。
            order_type: "limit".into(),
            price: tp,
            size: own_size,
            reduce_only: true,
            reason: REASON_TP.into(),
            leverage: sym.leverage,
            signals: Vec::new(),
        });
    }
    if !out.is_empty() {
        trace.push(reason(symbol, "btp1_manage_exits"));
    }
}

fn cancel_tp_orders(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    out: &mut Vec<OrderIntent>,
) {
    for order in snapshot.open_orders.iter().filter(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && normalized_reason(&o.reason).starts_with("btp1tp")
    }) {
        out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
    }
}

fn force_exit(symbol: &str, pos: &Position, size: f64, leverage: f64, reason: &str) -> OrderIntent {
    OrderIntent {
        symbol: symbol.to_string(),
        side: pos.side,
        action: "place".into(),
        order_type: "market".into(),
        price: pos.entry_price,
        size,
        reduce_only: true,
        reason: reason.to_string(),
        leverage,
        signals: Vec::new(),
    }
}