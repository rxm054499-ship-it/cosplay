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
    Btp1Params, Btp1RuntimeState, Btp1SignalStat, Candle, DecisionTrace, InstrumentSpec, MmrTier,
    OpenOrder, OrderIntent, Position, Side, StateSnapshot, SymbolStrategy,
};

const BAR_MS: i64 = 60_000;
const REASON_ENTRY: &str = "btp1_entry";
const REASON_TP: &str = "btp1_tp";
const REASON_SL: &str = "btp1_sl";
const REASON_SL_BE: &str = "btp1_sl_be";
const REASON_BE_EXIT: &str = "btp1_be_exit";
const REASON_FORCE_EXIT: &str = "btp1_force_exit";
const REASON_CANCEL_STALE: &str = "btp1_cancel_stale";
const REASON_ENTRY_FIB: &str = "btp1_entry_fib";
const REASON_INDICATOR_EXIT: &str = "btp1_indicator_exit";
const REASON_RUNNER_EXTREME_EXIT: &str = "btp1_runner_extreme_exit";
const REASON_RUNNER_STALL_EXIT: &str = "btp1_runner_stall_exit";
const REASON_PRED_ENTRY: &str = "btp1_pred_entry";
const REASON_TIME_STOP: &str = "btp1_time_stop";
const REASON_RSI_SPIKE_EXIT: &str = "btp1_rsi_spike_exit";
const REASON_DIVERGENCE_EXIT: &str = "btp1_divergence_exit";
const INDICATOR_WARMUP_BARS: usize = 120;
const FAILED_BOX_MAX_LOOKBACK: i64 = 288; // 24h 的 5m 块，避免重启后无限回扫

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp1Params,
    out: &mut Vec<OrderIntent>,
    decoy_signals: &mut Vec<crate::types::Signal>,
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
        || !matches!(p.r_mode.as_str(), "entry_stop" | "avg_open_extreme")
        || !p.min_tp_bps.is_finite()
        || p.min_tp_bps < 0.0
        || !p.fib_ratio.is_finite()
        || p.fib_ratio <= 0.0
        || p.fib_ratio >= 1.0
        || p.rsi_periods.is_empty()
        || p.rsi_periods.iter().any(|period| *period < 2)
        || p.rsi_extreme_min_count == 0
        || p.rsi_extreme_min_count > p.rsi_periods.len()
        || !p.rsi_overbought.is_finite()
        || !p.rsi_oversold.is_finite()
        || p.rsi_oversold >= p.rsi_overbought
        || p.kdj_n == 0
        || p.kdj_k_smooth == 0
        || p.kdj_d_smooth == 0
        || p.kdj_warmup_bars < p.kdj_n + 2
        || !p.kdj_over.is_finite()
        || !p.kdj_under.is_finite()
        || p.kdj_under >= p.kdj_over
        || !p.indicator_exit_offset_bps.is_finite()
        || p.indicator_exit_offset_bps < 0.0
        || p.indicator_exit_cancel_bars == 0
        || p.rsi_pattern_n < 2
        || p.rsi_pattern_min_reversals == 0
        || p.rsi_pattern_min_reversals > p.rsi_pattern_n
        || p.rsi_spike_lookback < 3
        || p.div_lookback < 3
        || p.div_confirm_bars == 0
        || p.div_cancel_bars == 0
        || !p.div_exit_offset_bps.is_finite()
        || p.div_exit_offset_bps < 0.0
        || !p.runner_trigger_r.is_finite()
        || (p.runner_enabled && !(p.runner_trigger_r > 0.0 && p.runner_trigger_r < p.rr))
        || p.runner_trigger_bars == 0
        || !p.runner_trigger_roe_pct.is_finite()
        || p.runner_trigger_roe_pct <= 0.0
        || !p.runner_stall_tol_pct.is_finite()
        || p.runner_stall_tol_pct < 0.0
        || !p.pred_min_progress.is_finite()
        || !(0.0..=1.0).contains(&p.pred_min_progress)
        || !p.pred_min_break_bps.is_finite()
        || p.pred_min_break_bps < 0.0
        || !p.pred_min_move_bps.is_finite()
        || p.pred_min_move_bps < 0.0
        || !p.pred_high_frac.is_finite()
        || !(0.0..=1.0).contains(&p.pred_high_frac)
        || p.pred_max_sample_age_ms < 0
        || p.pred_entry_ttl_ms <= 0
        || p.gravity_nodes_min.iter().any(|m| *m >= 60)
        || !p.gravity_boost_mult.is_finite()
        || p.gravity_boost_mult < 1.0
        || !p.gravity_boost_min_ratio.is_finite()
        || p.gravity_boost_min_ratio < 1.0
        || p.entry_quote_interval_ms <= 0
        || p.entry_max_replaces_per_bar == 0
        || !p.entry_quote_offset_bps.is_finite()
        || p.entry_quote_offset_bps < 0.0
        || p.exit_quote_interval_ms <= 0
        || !p.exit_quote_offset_bps.is_finite()
        || p.exit_quote_offset_bps < 0.0
        || p.time_stop_bars == 0
        || p.time_stop_runner_bars < p.time_stop_bars
        || !p.time_stop_exit_offset_bps.is_finite()
        || p.time_stop_exit_offset_bps < 0.0
        || !p.kelly_fraction.is_finite()
        || p.kelly_fraction <= 0.0
        || p.kelly_fraction > 1.0
        || !p.kelly_min_mult.is_finite()
        || !p.kelly_max_mult.is_finite()
        || p.kelly_min_mult < 0.0
        || p.kelly_max_mult < p.kelly_min_mult
        || !p.stack_corr_lambda.is_finite()
        || !(0.0..=1.0).contains(&p.stack_corr_lambda)
        || !p.signal_prior_alpha.is_finite()
        || !p.signal_prior_beta.is_finite()
        || p.max_stack_entries == 0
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
    // 持仓时继续管理，但不阻断新箱体扫描：同向信号可在原净仓上叠加。
    let mut held: Option<&Position> = None;
    if has_position {
        let ours = state.active_side.and_then(|side| {
            snapshot
                .positions
                .iter()
                .find(|pos| pos.symbol == symbol && pos.side == side && pos.size > 0.0)
        });
        match ours {
            Some(pos) => {
                manage_position(snapshot, sym, p, inst, candles, pos, out, trace);
                held = Some(pos);
            }
            None => {
                trace.push(reason(symbol, "btp1_foreign_position"));
                return;
            }
        }
    }

    let now = snapshot.timestamp_ms;
    cancel_stale_entries(snapshot, symbol, p, now, out);
    // 空仓时保留 1s 挂撤重挂；持仓叠加时同一根 K 线只挂一次，避免重复加仓。
    if has_live_entry(snapshot, symbol) && (!p.entry_quote_enabled || held.is_some()) {
        trace.push(reason(symbol, "btp1_entry_pending"));
        return;
    }
    if let Some(pos) = held {
        if !stack_entry_allowed(snapshot, symbol, pos, p, now) {
            trace.push(reason(symbol, "btp1_stack_limit"));
            return;
        }
    }

    // 平仓后跳过离场所属的那一整箱，从下一个 5m 块重新扫描，避免同一箱体反复进出。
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
        let breakout = match first_breakout(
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
        ) {
            Some(hit) => hit,
            None => {
                // 预测入场：当前 1m 尚未收盘，但已强势越沿且接近收线。
                if p.pred_entry_enabled && mon_end > now && now >= mon_start {
                    if let Some((side, price, size, leverage, signals)) = try_pred_entry(
                        snapshot, symbol, p, inst, candles, &state, box_start, mon_start, mon_end,
                        upper, lower, veto_side, now, trace,
                    ) {
                        if let Some(pos) = held {
                            if pos.side != side {
                                trace.push(reason(symbol, "btp1_stack_opposite_ignored"));
                                continue;
                            }
                        }
                        let order_type = if p.entry_quote_enabled {
                            "limit"
                        } else {
                            "market"
                        };
                        place_entry_quoted(
                            snapshot,
                            symbol,
                            side,
                            price,
                            size,
                            leverage,
                            REASON_PRED_ENTRY,
                            signals,
                            order_type,
                            p,
                            now,
                            out,
                            decoy_signals,
                            trace,
                        );
                        return;
                    }
                }
                continue;
            }
        };
        let side = breakout.side;
        // 净仓叠加只接受同向；反向突破不反手，等原仓位离场后重新扫描。
        if let Some(pos) = held {
            if pos.side != side {
                trace.push(reason(symbol, "btp1_stack_opposite_ignored"));
                continue;
            }
        }

        // 弱突破（严格突破，但实体在箱外占比 < 箱内）→ 斐波那契回撤分支：
        // 先触达 Fib 位，再收盘突破，然后在 Fib 位挂限价；本箱体不再走下一根开盘入场。
        if p.fib_enabled
            && breakout.kind == BreakoutKind::Strict
            && weak_breakout_body(breakout.candle, upper, lower, side)
        {
            let monitor_end = mon_start + p.monitor_bars as i64 * BAR_MS;
            if now >= monitor_end {
                continue;
            }
            let Some(hit) =
                fib_entry_signal(candles, &breakout, upper, lower, p, now, monitor_end)
            else {
                trace.push(reason(symbol, "btp1_fib_wait"));
                return;
            };
            let planned = hit.level;
            let stop = hit.stop;
            let r = match side {
                Side::Long => planned - stop,
                Side::Short => stop - planned,
            };
            if !(r.is_finite() && r > 0.0) {
                trace.push(reason(symbol, "btp1_no_stop"));
                return;
            }
            if !cost_gate_ok(p, planned, stop, side) {
                trace.push(reason(symbol, "btp1_cost_gate"));
                return;
            }
            let r_pct = r / planned;
            let available = snapshot
                .available_usdt
                .unwrap_or(snapshot.balance_usdt)
                .max(0.0);
            let signals = entry_signal_ids(
                candles,
                p,
                now,
                &state,
                side,
                Some(BreakoutKind::Strict),
                veto_side,
                true,
            );
            let margin = entry_margin(snapshot, p, side, now, candles)
                * kelly_margin_mult(&state, &signals, p);
            if margin > base_margin(snapshot, p) + 1e-9 {
                trace.push(reason(symbol, "btp1_gravity_boost"));
            }
            if !(margin.is_finite() && margin > 0.0)
                || margin > available * p.max_gross_margin_frac
            {
                trace.push(reason(symbol, "btp1_no_budget"));
                return;
            }
            let Some((leverage, size)) = size_position(inst, p, planned, r_pct, margin) else {
                trace.push(reason(symbol, "btp1_leverage_or_size_rejected"));
                return;
            };
            place_entry_quoted(
                snapshot,
                symbol,
                side,
                planned,
                size,
                leverage,
                REASON_ENTRY_FIB,
                signals,
                "limit",
                p,
                now,
                out,
                decoy_signals,
                trace,
            );
            trace.push(reason(symbol, "btp1_fib_entry"));
            return;
        }

        // 入场窗口 = 突破 K 线收盘后的下一根（[C.ts+1m, C.ts+2m)）。
        let entry_open = breakout.candle.ts_ms + BAR_MS;
        let entry_close = entry_open + BAR_MS;
        if now < entry_open || now >= entry_close {
            trace.push(reason(symbol, "btp1_entry_window_missed"));
            // 旧箱体的入场窗口已过，不能阻断当前箱体的扫描（箱体轮换）。
            continue;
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
        let Some(stop) = entry_stop(
            candles,
            breakout.candle.ts_ms,
            planned,
            side,
            p.r_mode.as_str(),
        ) else {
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
        if !cost_gate_ok(p, planned, stop, side) {
            trace.push(reason(symbol, "btp1_cost_gate"));
            return;
        }
        let r_pct = r / planned;
        let available = snapshot
            .available_usdt
            .unwrap_or(snapshot.balance_usdt)
            .max(0.0);
        let signals = entry_signal_ids(
            candles,
            p,
            now,
            &state,
            side,
            Some(breakout.kind),
            veto_side,
            false,
        );
        let margin =
            entry_margin(snapshot, p, side, now, candles) * kelly_margin_mult(&state, &signals, p);
        if margin > base_margin(snapshot, p) + 1e-9 {
            trace.push(reason(symbol, "btp1_gravity_boost"));
        }
        if !(margin.is_finite() && margin > 0.0) || margin > available * p.max_gross_margin_frac
        {
            trace.push(reason(symbol, "btp1_no_budget"));
            return;
        }
        let Some((leverage, size)) = size_position(inst, p, planned, r_pct, margin) else {
            trace.push(reason(symbol, "btp1_leverage_or_size_rejected"));
            return;
        };
        place_entry_quoted(
            snapshot,
            symbol,
            side,
            planned,
            size,
            leverage,
            REASON_ENTRY,
            signals,
            "limit",
            p,
            now,
            out,
            decoy_signals,
            trace,
        );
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
            for order in snapshot.open_orders.iter().filter(|o| {
                o.symbol == symbol && o.side == pos.side && o.reduce_only
            }) {
                out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
            }
            out.push(force_exit(symbol, pos, sym.leverage, REASON_TIME_STOP));
            trace.push(reason(symbol, "btp1_time_stop"));
            return;
        }
    }

    ensure_stop_orders(
        snapshot, symbol, pos, stop, be_stop, tol, sym.leverage, out, trace,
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
                        let size_mismatch = (order.size - pos.size).abs() > 1e-9;
                        // 条件切换、数量与持仓不符、或按秒重挂：先撤旧单再挂新单。
                        if !same || size_mismatch || (p.exit_quote_enabled && stale) {
                            out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
                            out.push(limit_exit_intent(
                                symbol,
                                pos,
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
            size: pos.size,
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
        signals: Vec::new(),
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
        if order.ts_ms <= 0 {
            out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
            continue;
        }
        let normalized = order.reason.replace('_', "");
        let is_fib = normalized.contains("fib");
        let is_pred = normalized.contains("predentry");
        let expired = if is_fib {
            // 斐波那契回撤单只属于当前 5 分钟监控块，块结束即撤。
            now >= block_floor(order.ts_ms, p) + block_ms(p)
        } else if p.entry_quote_enabled
            && p.entry_quote_until_bar_close
            && order.ts_ms > 0
            && now >= order.ts_ms.div_euclid(BAR_MS) * BAR_MS + BAR_MS
        {
            // 1s 挂撤不允许跨 K 线保留：挂单所在的 1m 收盘即撤。
            true
        } else if is_pred {
            now.saturating_sub(order.ts_ms) >= p.pred_entry_ttl_ms
        } else {
            now.saturating_sub(order.ts_ms) >= p.entry_ttl_ms
        };
        if expired {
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
        signals: Vec::new(),
    }
}

fn is_entry_order(order: &OpenOrder) -> bool {
    // 交易所回显的 clOrdId 会去掉下划线（btp1_entry -> btp1entry），两种都要认。
    let reason = order.reason.replace('_', "");
    !order.reduce_only && reason.starts_with("btp1") && reason.contains("entry")
}

fn has_live_entry(snapshot: &StateSnapshot, symbol: &str) -> bool {
    snapshot
        .open_orders
        .iter()
        .any(|o| o.symbol == symbol && is_entry_order(o))
}

/// 持仓期间的同向叠加闸门：最多 max_stack_entries 笔（含首笔），同一 5m 块只加一次。
/// 笔数从交易所开仓成交（recent_fills，最近一小时）重建，重启后可复原。
fn stack_entry_allowed(
    snapshot: &StateSnapshot,
    symbol: &str,
    pos: &Position,
    p: &Btp1Params,
    now: i64,
) -> bool {
    if p.max_stack_entries <= 1 {
        return false;
    }
    let block = block_ms(p);
    if block <= 0 {
        return false;
    }
    let since = block_floor(pos.opened_ms, p);
    let block_start = block_floor(now, p);
    let mut count = 0usize;
    let mut this_block = false;
    for fill in &snapshot.recent_fills {
        if fill.symbol != symbol || fill.side != pos.side || fill.ts_ms < since {
            continue;
        }
        count += 1;
        if fill.ts_ms >= block_start && fill.ts_ms < block_start + block {
            this_block = true;
        }
    }
    !this_block && count < p.max_stack_entries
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
/// 改用突破 K 线前一根极值。为容忍限价晚成交，最多回看 3 根；Fib 入场可回看整个监控块。
#[cfg(test)]
fn derive_stop(
    candles: &[Candle],
    pos: &Position,
    p: &Btp1Params,
    inst: &InstrumentSpec,
) -> Option<f64> {
    derive_stop_inner(candles, pos, p, inst, None)
}

fn derive_stop_with_snapshot(
    snapshot: &StateSnapshot,
    candles: &[Candle],
    pos: &Position,
    p: &Btp1Params,
    inst: &InstrumentSpec,
) -> Option<f64> {
    derive_stop_inner(candles, pos, p, inst, Some(snapshot))
}

fn derive_stop_inner(
    candles: &[Candle],
    pos: &Position,
    p: &Btp1Params,
    inst: &InstrumentSpec,
    snapshot: Option<&StateSnapshot>,
) -> Option<f64> {
    if pos.opened_ms <= 0 || !(pos.entry_price.is_finite() && pos.entry_price > 0.0) {
        return None;
    }
    let entry_ts = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
    let block = block_ms(p);
    let max_back = if p.fib_enabled {
        p.monitor_bars.max(1) as i64
    } else {
        3
    };
    for back in 1..=max_back {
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
        let kind = match candle_breakout(
            breakout,
            upper,
            lower,
            near_tol,
            p.near_min_body_frac,
        ) {
            BreakoutSignal::Hit(_, kind) => kind,
            _ => continue,
        };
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
        // 斐波那契入场：入场价等于 Fib 位，止损用箱体另一端（可由 K 线重建）。
        let fib = fib_level(upper, lower, pos.side, p.fib_ratio);
        let tol = inst.tick_sz.max(1e-12) * 2.0;
        let is_fib = p.fib_enabled
            && kind == BreakoutKind::Strict
            && weak_breakout_body(breakout, upper, lower, pos.side)
            && (pos.entry_price - fib).abs() <= tol;
        if is_fib {
            stop = match pos.side {
                Side::Long => lower,
                Side::Short => upper,
            };
        } else {
            stop = match p.r_mode.as_str() {
                "avg_open_extreme" => (breakout.open + stop) / 2.0,
                _ => stop,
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

    // 预测入场：入场 K 线本身即突破 K 线，且该监控块此前没有已收盘突破。
    // 止损用入场 K 线的 low/high（未收盘时用实时样本还原）。
    let monitor_start = entry_ts.div_euclid(block) * block;
    let box_start = monitor_start - block;
    let box_rows = block_candles(candles, box_start, p.box_bars)?;
    let mut upper = f64::NEG_INFINITY;
    let mut lower = f64::INFINITY;
    for candle in &box_rows {
        if !good_candle(candle) {
            return None;
        }
        upper = upper.max(candle.high);
        lower = lower.min(candle.low);
    }
    if !(upper.is_finite() && lower.is_finite() && upper > lower) {
        return None;
    }
    let near_tol = p.near_breakout_bps / 10_000.0;
    let idx = candles.partition_point(|c| c.ts_ms < monitor_start);
    for candle in &candles[idx..] {
        if candle.ts_ms >= entry_ts {
            break;
        }
        if matches!(
            candle_breakout(candle, upper, lower, near_tol, p.near_min_body_frac),
            BreakoutSignal::Hit(_, _)
        ) {
            // 监控块内此前已有收盘突破 → 普通下一根开盘入场，不是预测入场。
            return None;
        }
    }
    let bar = match candle_at(candles, entry_ts) {
        Some(candle) if good_candle(candle) => (candle.high, candle.low),
        _ => {
            let forming = forming_bar(
                snapshot?,
                &pos.symbol,
                snapshot?.timestamp_ms,
                i64::MAX,
            )?;
            (forming.high, forming.low)
        }
    };
    let stop = match pos.side {
        Side::Long
            if bar.0 > upper && pos.entry_price > upper =>
        {
            bar.1
        }
        Side::Short
            if bar.1 < lower && pos.entry_price < lower =>
        {
            bar.0
        }
        _ => return None,
    };
    let r = match pos.side {
        Side::Long => pos.entry_price - stop,
        Side::Short => stop - pos.entry_price,
    };
    if r.is_finite() && r > 0.0 {
        Some(stop)
    } else {
        None
    }
}

fn entry_stop(
    candles: &[Candle],
    breakout_ts: i64,
    entry: f64,
    side: Side,
    mode: &str,
) -> Option<f64> {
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
    // R 口径：只改止损参考，入场价不变。
    stop = match mode {
        "avg_open_extreme" => (breakout.open + stop) / 2.0,
        _ => stop,
    };
    if !(stop.is_finite() && stop > 0.0) {
        return None;
    }
    let r = match side {
        Side::Long => entry - stop,
        Side::Short => stop - entry,
    };
    if !(r.is_finite() && r > 0.0) {
        return None;
    }
    Some(stop)
}

/// 弱突破：严格收盘突破，但实体在箱外占比小于箱内占比。
fn weak_breakout_body(candle: &Candle, upper: f64, lower: f64, side: Side) -> bool {
    match side {
        Side::Long => {
            candle.open < upper
                && candle.close > upper
                && (candle.close - upper) < (upper - candle.open)
        }
        Side::Short => {
            candle.open > lower
                && candle.close < lower
                && (lower - candle.close) < (candle.open - lower)
        }
    }
}

fn fib_level(upper: f64, lower: f64, side: Side, ratio: f64) -> f64 {
    match side {
        Side::Long => upper - ratio * (upper - lower),
        Side::Short => lower + ratio * (upper - lower),
    }
}

struct FibHit {
    level: f64,
    stop: f64,
}

/// 在监控块内寻找“弱突破 → 触达 Fib 位 → 再次收盘突破”的完整序列。
fn fib_entry_signal(
    candles: &[Candle],
    breakout: &BreakoutHit<'_>,
    upper: f64,
    lower: f64,
    p: &Btp1Params,
    now: i64,
    monitor_end: i64,
) -> Option<FibHit> {
    let side = breakout.side;
    let level = fib_level(upper, lower, side, p.fib_ratio);
    let start = breakout.candle.ts_ms + BAR_MS;
    let idx = candles.partition_point(|c| c.ts_ms < start);
    let mut touched = false;
    for candle in &candles[idx..] {
        if candle.ts_ms >= monitor_end || candle.ts_ms + BAR_MS > now {
            break;
        }
        if !good_candle(candle) {
            return None;
        }
        if !touched {
            let hit = match side {
                Side::Long => candle.low <= level,
                Side::Short => candle.high >= level,
            };
            if hit {
                touched = true;
            }
            continue;
        }
        let rebreak = match side {
            Side::Long => candle.close > upper,
            Side::Short => candle.close < lower,
        };
        if rebreak {
            let stop = match side {
                Side::Long => lower,
                Side::Short => upper,
            };
            return Some(FibHit { level, stop });
        }
    }
    None
}

fn cost_gate_ok(p: &Btp1Params, entry: f64, stop: f64, side: Side) -> bool {
    if p.min_tp_bps <= 0.0 {
        return true;
    }
    let r = match side {
        Side::Long => entry - stop,
        Side::Short => stop - entry,
    };
    if !(r.is_finite() && r > 0.0) {
        return false;
    }
    p.rr * r / entry * 10_000.0 + 1e-9 >= p.min_tp_bps
}

#[derive(Debug, Clone, Copy)]
struct FormingBar {
    bar_start: i64,
    open: f64,
    high: f64,
    low: f64,
    mark: f64,
}

/// 用 1 秒成交样本还原当前未收盘 1m；缺样本或样本过旧时返回 None。
fn forming_bar(
    snapshot: &StateSnapshot,
    symbol: &str,
    now_ms: i64,
    max_age_ms: i64,
) -> Option<FormingBar> {
    let bar_start = now_ms.div_euclid(BAR_MS) * BAR_MS;
    let rows = snapshot.price_samples.get(symbol)?;
    let idx = rows.partition_point(|s| s.ts_ms < bar_start);
    let mut open = None;
    let mut high = f64::NEG_INFINITY;
    let mut low = f64::INFINITY;
    let mut mark = 0.0;
    let mut last_ts = 0;
    for sample in &rows[idx..] {
        if sample.ts_ms > now_ms {
            break;
        }
        if !(sample.price.is_finite() && sample.price > 0.0) {
            continue;
        }
        if open.is_none() {
            open = Some(sample.price);
        }
        high = high.max(sample.price);
        low = low.min(sample.price);
        mark = sample.price;
        last_ts = sample.ts_ms;
    }
    let open = open?;
    if !(high.is_finite() && low.is_finite() && mark > 0.0) {
        return None;
    }
    if max_age_ms >= 0 && now_ms.saturating_sub(last_ts) > max_age_ms {
        return None;
    }
    Some(FormingBar {
        bar_start,
        open,
        high,
        low,
        mark,
    })
}

fn base_margin(snapshot: &StateSnapshot, p: &Btp1Params) -> f64 {
    let available = snapshot
        .available_usdt
        .unwrap_or(snapshot.balance_usdt)
        .max(0.0);
    if p.fixed_margin_usdt > 0.0 {
        p.fixed_margin_usdt
    } else {
        available * p.margin_frac
    }
}

fn entry_margin(
    snapshot: &StateSnapshot,
    p: &Btp1Params,
    side: Side,
    now: i64,
    candles: &[Candle],
) -> f64 {
    let available = snapshot
        .available_usdt
        .unwrap_or(snapshot.balance_usdt)
        .max(0.0);
    let base = base_margin(snapshot, p);
    if !p.gravity_enabled {
        return base;
    }
    let Some((signal_side, _)) = gravity_signal(candles, now, p) else {
        return base;
    };
    if signal_side != side {
        return base;
    }
    let boosted = base * p.gravity_boost_mult;
    let cap = available * p.max_gross_margin_frac;
    let margin = boosted.min(cap);
    if margin >= base * p.gravity_boost_min_ratio {
        margin
    } else {
        base
    }
}

/// 开仓信号登记：s1/s2/s3/s4/s5/s6/s7/s8/s9(+s9u/s9d)。
fn entry_signal_ids(
    candles: &[Candle],
    p: &Btp1Params,
    now: i64,
    state: &Btp1RuntimeState,
    side: Side,
    kind: Option<BreakoutKind>,
    veto_side: Option<Side>,
    is_fib: bool,
) -> Vec<String> {
    let mut out = Vec::new();
    match kind {
        Some(BreakoutKind::Strict) => out.push("s1".into()),
        Some(BreakoutKind::Near) => out.push("s2".into()),
        None => {}
    }
    if indicator_aligned(candles, side, p, now) == Some(true) {
        out.push("s3".into());
    }
    if p.gravity_enabled
        && gravity_signal(candles, now, p)
            .map(|(gravity_side, _)| gravity_side == side)
            .unwrap_or(false)
    {
        out.push("s4".into());
    }
    if p.entry_quote_enabled {
        out.push("s5".into());
    }
    if rsi_room(candles, side, p, now) == Some(true) {
        out.push("s6".into());
    }
    // 走到入场说明箱体有效、高度达标，且该方向未被纺锤否决。
    if veto_side != Some(side) {
        out.push("s7".into());
    }
    if is_fib {
        out.push("s8".into());
    }
    if let Some(stats) = failed_boxes(candles, p, now, state.last_tp_ms) {
        let threshold = p.failed_box_threshold;
        if stats.total >= threshold {
            out.push("s9".into());
        }
        if stats.up >= threshold {
            out.push("s9u".into());
        }
        if stats.down >= threshold {
            out.push("s9d".into());
        }
    }
    out
}

/// 多周期 RSI 与 KDJ 同向；数据不足返回 None（fail closed）。
fn indicator_aligned(candles: &[Candle], side: Side, p: &Btp1Params, now: i64) -> Option<bool> {
    let short = rsi_last(candles, now, *p.rsi_periods.first()?)?;
    let mid_period = p.rsi_periods.get(1).copied().unwrap_or(*p.rsi_periods.first()?);
    let mid = rsi_last(candles, now, mid_period)?;
    let (k, d, _) = kdj_last(
        candles,
        now,
        p.kdj_n,
        p.kdj_k_smooth,
        p.kdj_d_smooth,
        p.kdj_warmup_bars,
    )?;
    Some(match side {
        Side::Long => short >= mid && k >= d && rsi_room(candles, side, p, now)?,
        Side::Short => short <= mid && k <= d && rsi_room(candles, side, p, now)?,
    })
}

/// S6：至少 N-1 条 RSI 不在反向极值区（3 条时即至少 2 条有空间）。
fn rsi_room(candles: &[Candle], side: Side, p: &Btp1Params, now: i64) -> Option<bool> {
    let mut total = 0usize;
    let mut room = 0usize;
    for period in &p.rsi_periods {
        let rsi = rsi_last(candles, now, *period)?;
        total += 1;
        let blocked = match side {
            Side::Long => rsi >= p.rsi_overbought,
            Side::Short => rsi <= p.rsi_oversold,
        };
        if !blocked {
            room += 1;
        }
    }
    if total == 0 {
        return None;
    }
    Some(room >= total.saturating_sub(1).max(1))
}

#[derive(Debug, Clone, Copy, Default)]
struct FailedBoxStats {
    total: usize,
    up: usize,
    down: usize,
}

/// 自上次止盈以来、已收盘完成的 5m 箱体中，“监控块没有产生有效突破”的计数。
fn failed_boxes(
    candles: &[Candle],
    p: &Btp1Params,
    now: i64,
    last_tp_ms: i64,
) -> Option<FailedBoxStats> {
    if candles.is_empty() || p.box_bars == 0 || p.monitor_bars == 0 {
        return None;
    }
    let block = block_ms(p);
    let first = candles.first()?.ts_ms;
    let mut start = last_tp_ms.max(first).max(now - FAILED_BOX_MAX_LOOKBACK * block);
    start = start.div_euclid(block) * block;
    if start < first {
        start += block;
    }
    // 监控块必须已经收完：b + 2*block <= now。
    let latest = now - 2 * block;
    let near_tol = p.near_breakout_bps / 10_000.0;
    let mut stats = FailedBoxStats::default();
    let mut b = start;
    while b <= latest {
        let Some(box_rows) = block_candles(candles, b, p.box_bars) else {
            b += block;
            continue;
        };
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
            b += block;
            continue;
        }
        let height_pct = (upper - lower) / close_last;
        if p.min_box_pct > 0.0 && height_pct < p.min_box_pct {
            b += block;
            continue;
        }
        let veto_side = match spin_veto_side(candles, &box_rows, p) {
            SpinVeto::Veto(side) => Some(side),
            _ => None,
        };
        let mon_start = b + block;
        let mon_end = mon_start + block;
        let hit = monitor_breakout_side(
            candles,
            mon_start,
            mon_end,
            upper,
            lower,
            near_tol,
            p.near_min_body_frac,
            veto_side,
            now,
        );
        if hit.is_none() {
            stats.total += 1;
            let mut touched_up = false;
            let mut touched_down = false;
            let idx = candles.partition_point(|c| c.ts_ms < mon_start);
            for candle in &candles[idx..] {
                if candle.ts_ms >= mon_end {
                    break;
                }
                if candle.high >= upper {
                    touched_up = true;
                }
                if candle.low <= lower {
                    touched_down = true;
                }
            }
            if touched_up && !touched_down {
                stats.up += 1;
            } else if touched_down && !touched_up {
                stats.down += 1;
            }
        }
        b += block;
    }
    Some(stats)
}

/// 监控块内第一笔有效突破（严格/近突破，含前序触沿与纺锤否决），只返回方向。
fn monitor_breakout_side(
    candles: &[Candle],
    start: i64,
    end: i64,
    upper: f64,
    lower: f64,
    near_tol: f64,
    min_body_frac: f64,
    veto_side: Option<Side>,
    now: i64,
) -> Option<Side> {
    let idx = candles.partition_point(|c| c.ts_ms < start);
    for candle in &candles[idx..] {
        if candle.ts_ms >= end || candle.ts_ms + BAR_MS > now {
            break;
        }
        if !good_candle(candle) {
            return None;
        }
        match candle_breakout(candle, upper, lower, near_tol, min_body_frac) {
            BreakoutSignal::None => {
                if is_spinning_top(candle).is_some() {
                    return None;
                }
            }
            BreakoutSignal::Ambiguous => {}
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
                if veto_side == Some(side) {
                    continue;
                }
                return Some(side);
            }
        }
    }
    None
}

/// 分数凯莉：以 p=0.5、b=rr 的凯莉值为 1 倍基准；样本不足直接返回 1（不放大）。
fn kelly_margin_mult(state: &Btp1RuntimeState, signals: &[String], p: &Btp1Params) -> f64 {
    if !p.signal_sizing_enabled || signals.is_empty() {
        return 1.0;
    }
    let mut used = 0usize;
    let mut miss = 1.0f64;
    let mut wins = 0u64;
    let mut n = 0u64;
    let mut gross_win = 0.0f64;
    let mut gross_loss = 0.0f64;
    for id in signals {
        let Some(stat) = state.signal_stats.get(id) else {
            continue;
        };
        let (n_i, wins_i) = if p.signal_stat_window > 0 {
            let start = stat.recent.len().saturating_sub(p.signal_stat_window);
            let tail = &stat.recent[start..];
            (tail.len(), tail.iter().filter(|win| **win).count())
        } else {
            (stat.n as usize, stat.wins as usize)
        };
        if n_i < p.signal_min_samples as usize {
            continue;
        }
        let p_i = (wins_i as f64 + p.signal_prior_alpha)
            / (n_i as f64 + p.signal_prior_alpha + p.signal_prior_beta);
        if !p_i.is_finite() {
            continue;
        }
        miss *= 1.0 - p.stack_corr_lambda * p_i;
        used += 1;
        wins += stat.wins as u64;
        n += stat.n as u64;
        gross_win += stat.gross_win;
        gross_loss += stat.gross_loss;
    }
    if used == 0 {
        return 1.0;
    }
    let p_eff = (1.0 - miss).clamp(0.0, 1.0);
    if p_eff < p.kelly_min_p_eff {
        return 1.0;
    }
    let losses = n.saturating_sub(wins);
    let b = if losses > 0 && gross_loss > 0.0 {
        (gross_win / wins.max(1) as f64) / (gross_loss / losses as f64)
    } else {
        p.rr
    };
    if !(b.is_finite() && b > 0.0) {
        return 1.0;
    }
    let f_star = p_eff - (1.0 - p_eff) / b;
    if f_star <= 0.0 {
        return 1.0;
    }
    let f_ref = 0.5 - 0.5 / b;
    if !(f_ref.is_finite() && f_ref > 0.0) {
        return 1.0;
    }
    let mult = f_star / f_ref;
    if !mult.is_finite() {
        return 1.0;
    }
    mult.clamp(p.kelly_min_mult, p.kelly_max_mult)
}

/// 开仓统一入口：非挂撤模式直接挂单；挂撤模式按“已成交 + 未成交 = 目标”每秒撤旧挂新。
#[allow(clippy::too_many_arguments)]
fn place_entry_quoted(
    snapshot: &StateSnapshot,
    symbol: &str,
    side: Side,
    price: f64,
    size: f64,
    leverage: f64,
    reason_text: &str,
    sig_labels: Vec<String>,
    order_type: &str,
    p: &Btp1Params,
    now: i64,
    out: &mut Vec<OrderIntent>,
    signals_out: &mut Vec<crate::types::Signal>,
    trace: &mut Vec<DecisionTrace>,
) {
    // 架构切换：入场只走 Signal → orchestrator Sizer 统一管理仓位
    let emit_entry_to_out = false;
    // 渐进式迁移：同时输出 Signal（不含仓位，只给方向/价格/置信度）
    signals_out.push(crate::types::Signal {
        symbol: symbol.to_string(),
        side,
        entry_price: Some(price),
        stop_loss: None,
        take_profit: None,
        confidence: 0.7,
        source: "btp1".into(),
        reason: reason_text.to_string(),
        ts_ms: now,
        stack_weight: 1.0,
    });
    let make = |size: f64| OrderIntent {
        symbol: symbol.to_string(),
        side,
        action: "place".into(),
        order_type: order_type.to_string(),
        price,
        size,
        reduce_only: false,
        reason: reason_text.to_string(),
        leverage,
        signals: sig_labels.clone(),
    };
    // 🔴 切架构 emit_entry_to_out = false 时：入场只走 Signal → 直接返回
    if !emit_entry_to_out {
        return;
    }
    // ===== 以下为旧 out.push 入场路径（暂保留，emit_entry_to_out=true 时启用）=====
    if !p.entry_quote_enabled || order_type != "limit" {
        out.push(make(size));
        return;
    }
    let existing: Vec<&OpenOrder> = snapshot
        .open_orders
        .iter()
        .filter(|o| o.symbol == symbol && is_entry_order(o))
        .filter(|o| {
            !(p.entry_quote_enabled
                && p.entry_quote_until_bar_close
                && o.ts_ms > 0
                && now >= o.ts_ms.div_euclid(BAR_MS) * BAR_MS + BAR_MS)
        })
        .collect();
    if existing.is_empty() {
        out.push(make(size));
        return;
    }
    let filled = snapshot
        .positions
        .iter()
        .find(|q| q.symbol == symbol && q.side == side && q.size > 0.0)
        .map(|q| q.size)
        .unwrap_or(0.0);
    let target = filled
        + existing
            .iter()
            .filter(|o| o.side == side)
            .map(|o| o.size)
            .sum::<f64>();
    let last_ts = existing.iter().map(|o| o.ts_ms).max().unwrap_or(0);
    if now.saturating_sub(last_ts) < p.entry_quote_interval_ms {
        return;
    }
    let bar_start = now.div_euclid(BAR_MS) * BAR_MS;
    let replaces = (now - bar_start).div_euclid(p.entry_quote_interval_ms.max(1));
    if replaces > p.entry_max_replaces_per_bar as i64 {
        return;
    }
    for order in existing {
        out.push(cancel_intent(symbol, order, REASON_CANCEL_STALE));
    }
    let remaining = (target - filled).max(0.0);
    if remaining <= 1e-12 {
        return;
    }
    out.push(make(remaining));
    trace.push(reason(symbol, "btp1_entry_requote"));
}

/// 整点重力信号：节点后 15m 块内，任一已收盘 1m 刺破前两根 15m 的上下沿。
fn gravity_signal(candles: &[Candle], now: i64, p: &Btp1Params) -> Option<(Side, i64)> {
    if !p.gravity_enabled || p.gravity_nodes_min.is_empty() {
        return None;
    }
    let block15 = 15 * BAR_MS;
    let now_min = now.div_euclid(BAR_MS);
    let mut node = None;
    for back in 0..=120i64 {
        let minute = now_min - back;
        let minute_of_hour = minute.rem_euclid(60) as usize;
        if !p.gravity_nodes_min.contains(&minute_of_hour) {
            continue;
        }
        let t = minute * BAR_MS;
        if now >= t && now < t + block15 {
            node = Some(t);
            break;
        }
    }
    let t = node?;
    // 节点前最近两根已收盘 15m。
    let t15 = t.div_euclid(block15) * block15;
    let first = block_candles(candles, t15 - 2 * block15, 15)?;
    let second = block_candles(candles, t15 - block15, 15)?;
    let mut upper = f64::NEG_INFINITY;
    let mut lower = f64::INFINITY;
    for candle in first.iter().chain(second.iter()) {
        if !good_candle(candle) {
            return None;
        }
        upper = upper.max(candle.high);
        lower = lower.min(candle.low);
    }
    if !(upper.is_finite() && lower.is_finite() && upper > lower) {
        return None;
    }
    let scan_end = (t + block15).min(now);
    let idx = candles.partition_point(|c| c.ts_ms < t);
    for candle in &candles[idx..] {
        if candle.ts_ms + BAR_MS > scan_end {
            break;
        }
        if !good_candle(candle) {
            return None;
        }
        let long = candle.high > upper;
        let short = candle.low < lower;
        match (long, short) {
            (true, false) => return Some((Side::Long, candle.ts_ms)),
            (false, true) => return Some((Side::Short, candle.ts_ms)),
            (true, true) => return None,
            _ => {}
        }
    }
    None
}

fn closed_candles(candles: &[Candle], now_ms: i64) -> &[Candle] {
    let end = candles.partition_point(|c| c.ts_ms + BAR_MS <= now_ms);
    &candles[..end]
}

fn rsi_last(candles: &[Candle], now_ms: i64, period: usize) -> Option<f64> {
    rsi_series(candles, now_ms, period, 1)?.last().copied()
}

/// Wilder RSI 序列（与已收盘 1m 对齐），返回最后 `count` 根；数据不足返回 None。
fn rsi_series(
    candles: &[Candle],
    now_ms: i64,
    period: usize,
    count: usize,
) -> Option<Vec<f64>> {
    if period < 2 || count == 0 {
        return None;
    }
    let closed = closed_candles(candles, now_ms);
    let need = INDICATOR_WARMUP_BARS.max(period + count + 1);
    if closed.len() < need {
        return None;
    }
    let slice = &closed[closed.len() - need..];
    let n = period;
    let mut out: Vec<f64> = Vec::with_capacity(slice.len());
    out.push(f64::NAN);
    let mut gain = 0.0;
    let mut loss = 0.0;
    let mut avg_gain = 0.0;
    let mut avg_loss = 0.0;
    for i in 1..slice.len() {
        let diff = slice[i].close - slice[i - 1].close;
        let g = diff.max(0.0);
        let l = (-diff).max(0.0);
        if i <= n {
            gain += g;
            loss += l;
            if i == n {
                avg_gain = gain / n as f64;
                avg_loss = loss / n as f64;
                out.push(rsi_from_averages(avg_gain, avg_loss));
            } else {
                out.push(f64::NAN);
            }
        } else {
            avg_gain = (avg_gain * (n as f64 - 1.0) + g) / n as f64;
            avg_loss = (avg_loss * (n as f64 - 1.0) + l) / n as f64;
            out.push(rsi_from_averages(avg_gain, avg_loss));
        }
    }
    let values = out.into_iter().rev().take(count).collect::<Vec<_>>();
    if values.len() < count || values.iter().any(|v| !v.is_finite()) {
        return None;
    }
    let mut values = values;
    values.reverse();
    Some(values)
}

fn rsi_from_averages(avg_gain: f64, avg_loss: f64) -> f64 {
    if !(avg_gain.is_finite() && avg_loss.is_finite()) {
        return f64::NAN;
    }
    if avg_loss == 0.0 {
        return 100.0;
    }
    if avg_gain == 0.0 {
        return 0.0;
    }
    100.0 - 100.0 / (1.0 + avg_gain / avg_loss)
}

fn kdj_last(
    candles: &[Candle],
    now_ms: i64,
    n: usize,
    k_smooth: usize,
    d_smooth: usize,
    warmup: usize,
) -> Option<(f64, f64, f64)> {
    let (k, d, j) = kdj_series(candles, now_ms, n, k_smooth, d_smooth, warmup, 1)?;
    Some((
        *k.last()?,
        *d.last()?,
        *j.last()?,
    ))
}

/// KDJ(9,3,3) 序列：K/D/J 与已收盘 1m 对齐，返回最后 `count` 根。
fn kdj_series(
    candles: &[Candle],
    now_ms: i64,
    n: usize,
    k_smooth: usize,
    d_smooth: usize,
    warmup: usize,
    count: usize,
) -> Option<(Vec<f64>, Vec<f64>, Vec<f64>)> {
    if count == 0 || n == 0 || k_smooth == 0 || d_smooth == 0 {
        return None;
    }
    let closed = closed_candles(candles, now_ms);
    let need = warmup.max(n + 1);
    if closed.len() < need {
        return None;
    }
    let slice = &closed[closed.len() - need..];
    let mut k = 50.0;
    let mut d = 50.0;
    let mut ks: Vec<f64> = Vec::with_capacity(slice.len());
    let mut ds: Vec<f64> = Vec::with_capacity(slice.len());
    let mut js: Vec<f64> = Vec::with_capacity(slice.len());
    for i in 0..slice.len() {
        if i + 1 < n {
            ks.push(f64::NAN);
            ds.push(f64::NAN);
            js.push(f64::NAN);
            continue;
        }
        let mut hh = f64::NEG_INFINITY;
        let mut ll = f64::INFINITY;
        for candle in &slice[i + 1 - n..=i] {
            if !good_candle(candle) {
                return None;
            }
            hh = hh.max(candle.high);
            ll = ll.min(candle.low);
        }
        let rsv = if hh > ll {
            (slice[i].close - ll) / (hh - ll) * 100.0
        } else {
            50.0
        };
        k = (k_smooth as f64 - 1.0) / k_smooth as f64 * k + rsv / k_smooth as f64;
        d = (d_smooth as f64 - 1.0) / d_smooth as f64 * d + k / d_smooth as f64;
        ks.push(k);
        ds.push(d);
        js.push(3.0 * k - 2.0 * d);
    }
    let tail = |rows: &[f64]| -> Option<Vec<f64>> {
        if rows.len() < count {
            return None;
        }
        let out = rows[rows.len() - count..].to_vec();
        if out.iter().any(|v| !v.is_finite()) {
            return None;
        }
        Some(out)
    };
    Some((tail(&ks)?, tail(&ds)?, tail(&js)?))
}

/// RSI 与 KDJ 共振极值；数据不足返回 None（fail closed，不触发离场）。
fn indicator_extreme(
    candles: &[Candle],
    side: Side,
    p: &Btp1Params,
    now_ms: i64,
) -> Option<bool> {
    let mut hits = 0usize;
    for period in &p.rsi_periods {
        let rsi = rsi_last(candles, now_ms, *period)?;
        let hit = match side {
            Side::Long => rsi >= p.rsi_overbought,
            Side::Short => rsi <= p.rsi_oversold,
        };
        if hit {
            hits += 1;
        }
    }
    let (k, d, _) = kdj_last(
        candles,
        now_ms,
        p.kdj_n,
        p.kdj_k_smooth,
        p.kdj_d_smooth,
        p.kdj_warmup_bars,
    )?;
    let kdj_hit = match side {
        Side::Long => k >= p.kdj_over && d >= p.kdj_over,
        Side::Short => k <= p.kdj_under && d <= p.kdj_under,
    };
    Some(hits >= p.rsi_extreme_min_count && kdj_hit)
}

/// 最近 bars 根已收盘 1m 是否都未出现共振极值（用于撤掉指标离场单）。
fn indicator_neutral_for_bars(
    candles: &[Candle],
    side: Side,
    p: &Btp1Params,
    now_ms: i64,
    bars: usize,
) -> bool {
    if bars == 0 {
        return true;
    }
    let closed = closed_candles(candles, now_ms);
    if closed.len() < bars {
        return false;
    }
    for offset in 1..=bars {
        let bar_end = closed[closed.len() - offset].ts_ms + BAR_MS;
        match indicator_extreme(candles, side, p, bar_end) {
            Some(false) => {}
            _ => return false,
        }
    }
    true
}

/// RSI 尖峰后的反向根数序列（4.2）：尖顶/尖底 + 其后 n 根中反向 ≥ 阈值。
fn rsi_spike_reversal(
    candles: &[Candle],
    side: Side,
    p: &Btp1Params,
    now_ms: i64,
) -> Option<bool> {
    let period = *p.rsi_periods.first()?;
    let pn = p.rsi_pattern_n.max(1);
    let count = p.rsi_spike_lookback + pn + 2;
    let rsi = rsi_series(candles, now_ms, period, count)?;
    let n = rsi.len();
    if n < pn + 3 {
        return None;
    }
    let eligible_end = n.saturating_sub(1 + pn);
    let eligible_start = eligible_end.saturating_sub(p.rsi_spike_lookback.saturating_sub(1));
    for i in (eligible_start..=eligible_end).rev() {
        if i == 0 {
            continue;
        }
        let (is_spike, delta) = match side {
            Side::Long => {
                let peak = rsi[i] > rsi[i - 1] && rsi[i] >= rsi[i + 1];
                (peak, rsi[i] - rsi[i - 1].min(rsi[i + 1]))
            }
            Side::Short => {
                let trough = rsi[i] < rsi[i - 1] && rsi[i] <= rsi[i + 1];
                (trough, rsi[i - 1].max(rsi[i + 1]) - rsi[i])
            }
        };
        if !is_spike || delta < p.rsi_spike_min_delta {
            continue;
        }
        let mut reversals = 0usize;
        for j in (i + 1)..=(i + pn) {
            let diff = rsi[j] - rsi[j - 1];
            let reversed = match side {
                Side::Long => diff < 0.0,
                Side::Short => diff > 0.0,
            };
            if reversed {
                reversals += 1;
            }
        }
        if reversals >= p.rsi_pattern_min_reversals {
            return Some(true);
        }
    }
    Some(false)
}

/// 价格/RSI 背离（4.3）：价格创新高/新低，RSI6 不创新高/低；RSI12 做确认。
fn price_rsi_divergence(
    candles: &[Candle],
    side: Side,
    p: &Btp1Params,
    now_ms: i64,
) -> Option<bool> {
    let lb = p.div_lookback.max(3);
    let short_period = *p.rsi_periods.first()?;
    let rsi = rsi_series(candles, now_ms, short_period, lb + 1)?;
    let mid_period = p.rsi_periods.get(1).copied().unwrap_or(short_period);
    let rsi_mid = rsi_series(candles, now_ms, mid_period, lb + 1)?;
    let closed = closed_candles(candles, now_ms);
    if closed.len() < lb + 1 {
        return None;
    }
    let bars = &closed[closed.len() - (lb + 1)..];
    let current = bars.last()?;
    let prior = &bars[..lb];
    if prior.is_empty() {
        return None;
    }
    let result = match side {
        Side::Long => {
            let prior_high = prior
                .iter()
                .fold(f64::NEG_INFINITY, |acc, c| acc.max(c.high));
            let prior_rsi_max = rsi[..lb].iter().fold(f64::NEG_INFINITY, |a, v| a.max(*v));
            let prior_mid_max = rsi_mid[..lb].iter().fold(f64::NEG_INFINITY, |a, v| a.max(*v));
            let price_new_high = current.high > prior_high
                && (current.high / prior_high - 1.0) * 10_000.0 >= p.div_min_price_bps;
            let rsi_lag = rsi[lb] <= prior_rsi_max - p.div_min_rsi_delta;
            let mid_lag = rsi_mid[lb] <= prior_mid_max;
            price_new_high && rsi_lag && mid_lag
        }
        Side::Short => {
            let prior_low = prior.iter().fold(f64::INFINITY, |acc, c| acc.min(c.low));
            let prior_rsi_min = rsi[..lb].iter().fold(f64::INFINITY, |a, v| a.min(*v));
            let prior_mid_min = rsi_mid[..lb].iter().fold(f64::INFINITY, |a, v| a.min(*v));
            let price_new_low = current.low < prior_low
                && (1.0 - current.low / prior_low) * 10_000.0 >= p.div_min_price_bps;
            let rsi_lag = rsi[lb] >= prior_rsi_min + p.div_min_rsi_delta;
            let mid_lag = rsi_mid[lb] >= prior_mid_min;
            price_new_low && rsi_lag && mid_lag
        }
    };
    Some(result)
}

/// 最近 bars 根内是否仍存在 RSI 尖峰/背离（用于撤掉离场限价单）。
fn rsi_exit_active_recent(
    candles: &[Candle],
    side: Side,
    p: &Btp1Params,
    now_ms: i64,
    bars: usize,
) -> bool {
    if bars == 0 {
        return false;
    }
    let closed = closed_candles(candles, now_ms);
    if closed.len() < bars + 1 {
        return false;
    }
    for offset in 1..=bars {
        let bar_end = closed[closed.len() - offset].ts_ms + BAR_MS;
        if rsi_spike_reversal(candles, side, p, bar_end) == Some(true)
            || price_rsi_divergence(candles, side, p, bar_end) == Some(true)
        {
            return true;
        }
    }
    false
}

fn mfe_r_first_bars(
    candles: &[Candle],
    pos: &Position,
    now_ms: i64,
    r_orig: f64,
    max_bars: usize,
) -> Option<f64> {
    if !(r_orig.is_finite() && r_orig > 0.0) || max_bars == 0 {
        return None;
    }
    let entry_bar = pos.opened_ms.div_euclid(BAR_MS) * BAR_MS;
    let mut expected = entry_bar + BAR_MS;
    let mut idx = candles.partition_point(|c| c.ts_ms <= entry_bar);
    let mut best = 0.0f64;
    let mut used = 0usize;
    while idx < candles.len() && used < max_bars {
        let candle = &candles[idx];
        if candle.ts_ms + BAR_MS > now_ms {
            break;
        }
        if candle.ts_ms != expected || !good_candle(candle) {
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
        used += 1;
    }
    Some(best)
}

fn runner_active(
    candles: &[Candle],
    pos: &Position,
    p: &Btp1Params,
    now_ms: i64,
    r_orig: f64,
) -> bool {
    if !p.runner_enabled || !(pos.leverage.is_finite() && pos.leverage > 0.0) {
        return false;
    }
    let Some(mfe) = mfe_r_first_bars(
        candles,
        pos,
        now_ms,
        r_orig,
        p.runner_trigger_bars,
    ) else {
        return false;
    };
    if mfe >= p.runner_trigger_r {
        return true;
    }
    let roe = mfe * r_orig / pos.entry_price * pos.leverage * 100.0;
    roe >= p.runner_trigger_roe_pct
}

fn box_roe_peak(
    candles: &[Candle],
    pos: &Position,
    box_start: i64,
    now_ms: i64,
    block: i64,
    leverage: f64,
) -> Option<f64> {
    if !(leverage.is_finite() && leverage > 0.0) || block <= 0 {
        return None;
    }
    let box_end = box_start + block;
    if now_ms < box_end {
        return None;
    }
    let mut expected = box_start;
    let mut idx = candles.partition_point(|c| c.ts_ms < box_start);
    let mut best = match pos.side {
        Side::Long => f64::NEG_INFINITY,
        Side::Short => f64::INFINITY,
    };
    let mut count = 0i64;
    while idx < candles.len() {
        let candle = &candles[idx];
        if candle.ts_ms >= box_end {
            break;
        }
        if candle.ts_ms != expected || !good_candle(candle) {
            return None;
        }
        best = match pos.side {
            Side::Long => best.max(candle.high),
            Side::Short => best.min(candle.low),
        };
        expected += BAR_MS;
        idx += 1;
        count += 1;
    }
    if count != block.div_euclid(BAR_MS) {
        return None;
    }
    let move_pct = match pos.side {
        Side::Long => best / pos.entry_price - 1.0,
        Side::Short => 1.0 - best / pos.entry_price,
    };
    Some(move_pct * leverage * 100.0)
}

/// 入场后第 2 个完整 5m 箱体起，任一相邻箱体的 ROE 峰值不再创新高即离场。
fn runner_stall(candles: &[Candle], pos: &Position, p: &Btp1Params, now_ms: i64) -> bool {
    if !(pos.leverage.is_finite() && pos.leverage > 0.0) {
        return false;
    }
    let block = block_ms(p);
    let entry_block_end = block_floor(pos.opened_ms, p) + block;
    if block <= 0 || now_ms < entry_block_end + 2 * block {
        return false;
    }
    let completed = (now_ms - entry_block_end).div_euclid(block);
    let mut prev: Option<f64> = None;
    for k in 1..=completed {
        let start = entry_block_end + (k - 1) * block;
        let Some(peak) = box_roe_peak(
            candles,
            pos,
            start,
            now_ms,
            block,
            pos.leverage,
        ) else {
            continue;
        };
        if let Some(prev_peak) = prev {
            if peak <= prev_peak + p.runner_stall_tol_pct {
                return true;
            }
        }
        prev = Some(peak);
    }
    false
}

fn normalized_reason(reason: &str) -> String {
    reason
        .chars()
        .filter(|c| c.is_alphanumeric())
        .collect::<String>()
        .to_lowercase()
}

fn find_reduce_reason<'a>(
    snapshot: &'a StateSnapshot,
    symbol: &str,
    side: Side,
    prefixes: &[&str],
) -> Option<&'a OpenOrder> {
    snapshot.open_orders.iter().find(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && prefixes
                .iter()
                .any(|p| normalized_reason(&o.reason).starts_with(p))
    })
}

fn limit_exit_price(mark: f64, side: Side, offset_bps: f64) -> f64 {
    let offset = offset_bps / 10_000.0;
    match side {
        Side::Long => mark * (1.0 - offset),
        Side::Short => mark * (1.0 + offset),
    }
}

fn limit_exit_intent(
    symbol: &str,
    pos: &Position,
    price: f64,
    reason: &str,
    leverage: f64,
) -> OrderIntent {
    OrderIntent {
        symbol: symbol.to_string(),
        side: pos.side,
        action: "place".into(),
        order_type: "limit".into(),
        price,
        size: pos.size,
        reduce_only: true,
        reason: reason.to_string(),
        leverage,
        signals: Vec::new(),
    }
}

fn ensure_stop_orders(
    snapshot: &StateSnapshot,
    symbol: &str,
    pos: &Position,
    stop: f64,
    be_stop: Option<f64>,
    tol: f64,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
    trace: &mut Vec<DecisionTrace>,
) {
    if let Some(be) = be_stop {
        if !has_reduce_near(snapshot, symbol, pos.side, be, tol) {
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: pos.side,
                action: "place".into(),
                order_type: "algo_sl".into(),
                price: be,
                size: pos.size,
                reduce_only: true,
                reason: REASON_SL_BE.into(),
                leverage,
                signals: Vec::new(),
            });
            trace.push(reason(symbol, "btp1_sl_be"));
        } else if let Some(old) = find_reduce_near(snapshot, symbol, pos.side, stop, tol) {
            out.push(cancel_intent(symbol, old, REASON_CANCEL_STALE));
        }
    } else if !has_reduce_near(snapshot, symbol, pos.side, stop, tol) {
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side: pos.side,
            action: "place".into(),
            order_type: "algo_sl".into(),
            price: stop,
            size: pos.size,
            reduce_only: true,
            reason: REASON_SL.into(),
            leverage,
            signals: Vec::new(),
        });
    }
}

fn try_pred_entry(
    snapshot: &StateSnapshot,
    symbol: &str,
    p: &Btp1Params,
    inst: &InstrumentSpec,
    candles: &[Candle],
    state: &Btp1RuntimeState,
    _box_start: i64,
    mon_start: i64,
    mon_end: i64,
    upper: f64,
    lower: f64,
    veto_side: Option<Side>,
    now: i64,
    trace: &mut Vec<DecisionTrace>,
) -> Option<(Side, f64, f64, f64, Vec<String>)> {
    let bar = forming_bar(snapshot, symbol, now, p.pred_max_sample_age_ms)?;
    if bar.bar_start < mon_start || bar.bar_start >= mon_end {
        return None;
    }
    let progress = (now - bar.bar_start) as f64 / BAR_MS as f64;
    if progress < p.pred_min_progress {
        return None;
    }
    let range = (bar.high - bar.low).max(inst.tick_sz.max(1e-12));
    let long = bar.mark > upper
        && (bar.mark - upper) / upper * 10_000.0 >= p.pred_min_break_bps
        && (bar.mark - bar.open) / bar.open * 10_000.0 >= p.pred_min_move_bps
        && (bar.high - bar.mark) / range <= p.pred_high_frac;
    let short = bar.mark < lower
        && (lower - bar.mark) / lower * 10_000.0 >= p.pred_min_break_bps
        && (bar.open - bar.mark) / bar.open * 10_000.0 >= p.pred_min_move_bps
        && (bar.mark - bar.low) / range <= p.pred_high_frac;
    let side = match (long, short) {
        (true, false) => Side::Long,
        (false, true) => Side::Short,
        _ => return None,
    };
    if veto_side == Some(side) {
        return None;
    }
    let stop = match side {
        Side::Long => bar.low,
        Side::Short => bar.high,
    };
    let r = match side {
        Side::Long => bar.mark - stop,
        Side::Short => stop - bar.mark,
    };
    if !(r.is_finite() && r > 0.0) {
        return None;
    }
    if !cost_gate_ok(p, bar.mark, stop, side) {
        trace.push(reason(symbol, "btp1_cost_gate"));
        return None;
    }
    let available = snapshot
        .available_usdt
        .unwrap_or(snapshot.balance_usdt)
        .max(0.0);
    let signals = entry_signal_ids(candles, p, now, state, side, None, veto_side, false);
    let margin = entry_margin(snapshot, p, side, now, candles)
        * kelly_margin_mult(state, &signals, p);
    if margin > base_margin(snapshot, p) + 1e-9 {
        trace.push(reason(symbol, "btp1_gravity_boost"));
    }
    if !(margin.is_finite() && margin > 0.0) || margin > available * p.max_gross_margin_frac {
        trace.push(reason(symbol, "btp1_no_budget"));
        return None;
    }
    let r_pct = r / bar.mark;
    let (leverage, size) = size_position(inst, p, bar.mark, r_pct, margin)?;
    trace.push(reason(symbol, "btp1_pred_entry"));
    Some((side, bar.mark, size, leverage, signals))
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
    kind: BreakoutKind,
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
                return Some(BreakoutHit { candle, side, kind });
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
    use crate::types::{FillRecord, MmrTier, OpenOrder, Position, StrategySet, Ticker};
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
                    btp2: None,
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

    fn run(s: &StateSnapshot) -> (Vec<OrderIntent>, Vec<DecisionTrace>) {
        let p = crate::types::tests_support::btp1_params();
        let mut out = Vec::new();
        let mut signals = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(s, &s.params.symbols[0], &p, &mut out, &mut signals, &mut trace);
        // 测试走旧 out 路径即可（emit_entry_to_out=true），不需要 Sizer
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
                leverage: 100.0,
            }],
            vec![],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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
                leverage: 100.0,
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
                last_tp_ms: 0,
                signal_stats: Default::default(),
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
                leverage: 100.0,
            }],
            vec![],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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
                leverage: 100.0,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 11 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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
                leverage: 100.0,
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
                leverage: 100.0,
            }],
            orders,
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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

    fn stack_rows(side: Side) -> Vec<Candle> {
        let mut rows = box_and_breakout(Side::Long);
        for i in 6..10i64 {
            rows.push(candle(
                BASE + i * BAR_MS,
                100.05,
                100.20,
                100.00,
                100.10,
            ));
        }
        rows.push(match side {
            Side::Long => candle(BASE + 10 * BAR_MS, 100.10, 100.35, 100.15, 100.30),
            Side::Short => candle(BASE + 10 * BAR_MS, 100.05, 100.10, 99.70, 99.80),
        });
        rows
    }

    fn held_long_with_entry_fill(rows: Vec<Candle>) -> StateSnapshot {
        let mut s = snapshot(
            rows,
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
                leverage: 100.0,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 11 * BAR_MS;
        s.recent_fills = vec![FillRecord {
            symbol: "BTC-USDT-SWAP".into(),
            ts_ms: BASE + 6 * BAR_MS,
            price: 100.10,
            side: Side::Long,
        }];
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
            },
        );
        s
    }

    #[test]
    fn same_side_breakout_stacks_while_holding() {
        let mut p = crate::types::tests_support::btp1_params();
        p.max_stack_entries = 3;
        let (out, _) = run_with_params(&held_long_with_entry_fill(stack_rows(Side::Long)), &p);
        let add = out
            .iter()
            .find(|i| !i.reduce_only && i.reason == "btp1_entry")
            .expect("持仓期间同向突破应可叠加");
        assert_eq!(add.side, Side::Long);
    }

    #[test]
    fn opposite_breakout_is_ignored_while_holding() {
        let mut p = crate::types::tests_support::btp1_params();
        p.max_stack_entries = 3;
        let (out, trace) = run_with_params(&held_long_with_entry_fill(stack_rows(Side::Short)), &p);
        assert!(!out.iter().any(|i| !i.reduce_only && i.reason == "btp1_entry"));
        assert!(trace
            .iter()
            .any(|t| t.reason == "btp1_stack_opposite_ignored"));
    }

    #[test]
    fn stack_limit_blocks_extra_entries() {
        let p = crate::types::tests_support::btp1_params();
        let (out, trace) = run_with_params(&held_long_with_entry_fill(stack_rows(Side::Long)), &p);
        assert!(!out.iter().any(|i| !i.reduce_only && i.reason == "btp1_entry"));
        assert!(trace.iter().any(|t| t.reason == "btp1_stack_limit"));
    }

    #[test]
    fn runner_keeps_fixed_take_profit_as_fallback() {
        let mut rows = box_and_breakout(Side::Long);
        rows.push(candle(BASE + 6 * BAR_MS, 100.10, 100.20, 100.05, 100.15));
        rows.push(candle(BASE + 7 * BAR_MS, 100.15, 100.50, 100.10, 100.45));
        rows.push(candle(BASE + 8 * BAR_MS, 100.45, 100.50, 100.40, 100.45));
        rows.push(candle(BASE + 9 * BAR_MS, 100.45, 100.50, 100.40, 100.45));
        let mut s = long_in_position(rows, vec![reduce_order(Side::Long, 99.85, "btp1_sl")]);
        s.timestamp_ms = BASE + 10 * BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.runner_enabled = true;
        let (out, _) = run_with_params(&s, &p);
        assert!(out
            .iter()
            .any(|i| i.action == "place" && i.reason == "btp1_tp"));
    }

    #[test]
    fn mark_crossing_breakeven_exits_at_market() {        let mut s = long_in_position(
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
                leverage: 100.0,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 8 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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
        let mut signals = Vec::new();
        let mut trace = Vec::new();
        calc_symbol(s, &s.params.symbols[0], p, &mut out, &mut signals, &mut trace);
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
                leverage: 100.0,
            }],
            vec![],
        );
        s.timestamp_ms = BASE + 7 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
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

    #[test]
    fn r_mode_avg_open_extreme_moves_stop_and_tp() {
        let mut s = snapshot(
            box_and_breakout(Side::Long),
            vec![Position {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                size: 3.0,
                entry_price: 100.10,
                opened_ms: BASE + 6 * BAR_MS,
                leverage: 100.0,
            }],
            vec![],
        );
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
            },
        );
        let mut p = crate::types::tests_support::btp1_params();
        p.r_mode = "avg_open_extreme".into();
        let (out, _) = run_with_params(&s, &p);
        let sl = out.iter().find(|i| i.order_type == "algo_sl").unwrap();
        let tp = out
            .iter()
            .find(|i| i.order_type == "limit" && i.reduce_only)
            .unwrap();
        assert!((sl.price - 99.875).abs() < 1e-9);
        assert!((tp.price - 100.4375).abs() < 1e-9);
    }

    #[test]
    fn cost_gate_skips_when_1_5r_cannot_cover_costs() {
        let s = snapshot(box_and_breakout(Side::Long), vec![], vec![]);
        let mut p = crate::types::tests_support::btp1_params();
        p.min_tp_bps = 40.0;
        let (out, trace) = run_with_params(&s, &p);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_cost_gate"));
    }

    fn weak_fib_rows() -> Vec<Candle> {
        let mut rows = flat_box();
        // 弱突破：实体在箱外 0.08 < 箱内 0.10。
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.15, 99.85, 100.08));
        // 回撤触达 0.5 Fib 位 99.80。
        rows.push(candle(BASE + 6 * BAR_MS, 100.0, 100.02, 99.78, 99.85));
        // 再次收盘突破 100.00。
        rows.push(candle(BASE + 7 * BAR_MS, 99.85, 100.12, 99.82, 100.05));
        rows
    }

    #[test]
    fn fib_entry_places_limit_at_retracement_after_touch_and_rebreak() {
        let mut s = snapshot(weak_fib_rows(), vec![], vec![]);
        s.timestamp_ms = BASE + 8 * BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.fib_enabled = true;
        p.fib_ratio = 0.5;
        let (out, trace) = run_with_params(&s, &p);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].reason, "btp1_entry_fib");
        assert_eq!(out[0].side, Side::Long);
        assert!((out[0].price - 99.80).abs() < 1e-9);
        assert!(trace.iter().any(|t| t.reason == "btp1_fib_entry"));
    }

    #[test]
    fn fib_entry_waits_without_touch() {
        let mut rows = flat_box();
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.15, 99.85, 100.08));
        // 没有再回踩 99.80，直接重新突破。
        rows.push(candle(BASE + 6 * BAR_MS, 99.9, 100.12, 99.85, 100.05));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 7 * BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.fib_enabled = true;
        p.fib_ratio = 0.5;
        let (out, trace) = run_with_params(&s, &p);
        assert!(out.is_empty());
        assert!(trace.iter().any(|t| t.reason == "btp1_fib_wait"));
    }

    #[test]
    fn fib_strong_breakout_keeps_normal_entry() {
        let mut rows = flat_box();
        // 强突破：实体在箱外 0.15 > 箱内 0.10。
        rows.push(candle(BASE + 5 * BAR_MS, 99.9, 100.16, 99.85, 100.15));
        let mut s = snapshot(rows, vec![], vec![]);
        s.timestamp_ms = BASE + 6 * BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.fib_enabled = true;
        let (out, _) = run_with_params(&s, &p);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].reason, "btp1_entry");
    }

    #[test]
    fn fib_position_stop_is_box_edge() {
        let rows = weak_fib_rows();
        let pos = Position {
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            size: 3.0,
            entry_price: 99.80,
            opened_ms: BASE + 9 * BAR_MS,
            leverage: 100.0,
        };
        let mut p = crate::types::tests_support::btp1_params();
        p.fib_enabled = true;
        p.fib_ratio = 0.5;
        let stop = derive_stop(&rows, &pos, &p, &inst()).unwrap();
        assert!((stop - 99.6).abs() < 1e-9);
    }

    fn uptrend_rows(n: usize, start: f64, step: f64) -> Vec<Candle> {
        (0..n)
            .map(|i| {
                let close = start + i as f64 * step;
                candle(
                    BASE + i as i64 * BAR_MS,
                    close - step * 0.5,
                    close + step * 0.1,
                    close - step * 0.9,
                    close,
                )
            })
            .collect()
    }

    #[test]
    fn rsi_kdj_resonance_detects_uptrend_exhaustion() {
        let rows = uptrend_rows(140, 90.0, 0.08);
        let now = BASE + 140 * BAR_MS;
        let p = crate::types::tests_support::btp1_params();
        assert_eq!(indicator_extreme(&rows, Side::Long, &p, now), Some(true));
        assert_eq!(indicator_extreme(&rows, Side::Short, &p, now), Some(false));
    }

    #[test]
    fn gravity_signal_pierces_two_previous_15m_bars() {
        let t = BASE + 60 * BAR_MS; // 节点 :00
        let mut rows = Vec::new();
        for i in 0..30i64 {
            rows.push(candle(
                t - 30 * BAR_MS + i * BAR_MS,
                99.5,
                100.0,
                99.0,
                99.6,
            ));
        }
        rows.push(candle(t, 99.8, 100.5, 99.8, 100.2));
        let now = t + BAR_MS;
        let mut p = crate::types::tests_support::btp1_params();
        p.gravity_enabled = true;
        assert_eq!(gravity_signal(&rows, now, &p).map(|s| s.0), Some(Side::Long));
        rows.pop();
        rows.push(candle(t, 99.8, 99.8, 98.5, 99.0));
        assert_eq!(gravity_signal(&rows, now, &p).map(|s| s.0), Some(Side::Short));
    }

    #[test]
    fn gravity_boost_raises_entry_margin() {
        let t = BASE + 60 * BAR_MS;
        let mut rows = Vec::new();
        for i in 0..30i64 {
            rows.push(candle(
                t - 30 * BAR_MS + i * BAR_MS,
                99.5,
                100.0,
                99.0,
                99.6,
            ));
        }
        rows.push(candle(t, 99.8, 100.5, 99.8, 100.2));
        let now = t + BAR_MS;
        let s = snapshot(rows.clone(), vec![], vec![]);
        let mut p = crate::types::tests_support::btp1_params();
        p.gravity_enabled = true;
        p.fixed_margin_usdt = 100.0;
        p.gravity_boost_mult = 1.5;
        let margin = entry_margin(&s, &p, Side::Long, now, &rows);
        assert!((margin - 150.0).abs() < 1e-9);
    }

    #[test]
    fn pred_entry_uses_market_when_breakout_bar_is_late() {
        let mut s = snapshot(flat_box(), vec![], vec![]);
        let bar_start = BASE + 5 * BAR_MS;
        s.timestamp_ms = bar_start + 48_000; // 当前 1m 已走 80%
        let mut samples = Vec::new();
        for (i, price) in [99.9, 99.95, 100.05, 100.12, 100.2].iter().enumerate() {
            samples.push(crate::types::PriceSample {
                ts_ms: bar_start + i as i64 * 12_000,
                price: *price,
            });
        }
        s.price_samples
            .insert("BTC-USDT-SWAP".into(), samples);
        let mut p = crate::types::tests_support::btp1_params();
        p.pred_entry_enabled = true;
        let (out, trace) = run_with_params(&s, &p);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].order_type, "market");
        assert_eq!(out[0].side, Side::Long);
        assert_eq!(out[0].reason, "btp1_pred_entry");
        assert!(trace.iter().any(|t| t.reason == "btp1_pred_entry"));
    }

    #[test]
    fn runner_stall_detects_second_box_peak_not_higher() {
        let pos = Position {
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            size: 3.0,
            entry_price: 100.0,
            opened_ms: BASE,
            leverage: 100.0,
        };
        let mut rows = Vec::new();
        for i in 0..5i64 {
            rows.push(candle(
                BASE + 5 * BAR_MS + i * BAR_MS,
                100.0,
                106.0,
                99.9,
                105.0,
            ));
        }
        for i in 0..5i64 {
            rows.push(candle(
                BASE + 10 * BAR_MS + i * BAR_MS,
                105.0,
                105.5,
                104.0,
                105.0,
            ));
        }
        let p = crate::types::tests_support::btp1_params();
        let now = BASE + 15 * BAR_MS;
        assert!(runner_stall(&rows, &pos, &p, now));
        rows[9].high = 108.0;
        assert!(!runner_stall(&rows, &pos, &p, now));
    }

    #[test]
    fn limit_exit_price_pays_one_bp_toward_fill() {
        let p = crate::types::tests_support::btp1_params();
        assert!((limit_exit_price(100.0, Side::Long, p.indicator_exit_offset_bps) - 99.99).abs() < 1e-9);
        assert!((limit_exit_price(100.0, Side::Short, p.indicator_exit_offset_bps) - 100.01).abs() < 1e-9);
    }

    #[test]
    fn time_stop_fires_at_entry_plus_eight_bars_open() {
        let mut p = crate::types::tests_support::btp1_params();
        p.time_stop_enabled = true;
        let pos = Position {
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            size: 3.0,
            entry_price: 100.0,
            opened_ms: BASE + 6 * BAR_MS,
            leverage: 100.0,
        };
        let mut s = snapshot(box_and_breakout(Side::Long), vec![pos], vec![]);
        s.timestamp_ms = BASE + 14 * BAR_MS;
        s.btp1_state.insert(
            "BTC-USDT-SWAP".into(),
            Btp1RuntimeState {
                last_exit_ms: 0,
                active_side: Some(Side::Long),
                last_tp_ms: 0,
                signal_stats: Default::default(),
            },
        );
        let (out, _) = run_with_params(&s, &p);
        let exit = out
            .iter()
            .find(|i| i.reason == "btp1_time_stop")
            .expect("time stop must fire");
        assert_eq!(exit.order_type, "market");
        assert!(exit.reduce_only);

        s.timestamp_ms = BASE + 13 * BAR_MS;
        let (out, _) = run_with_params(&s, &p);
        assert!(!out.iter().any(|i| i.reason == "btp1_time_stop"));
    }

    #[test]
    fn entry_quote_requotes_remaining_size_only() {
        let mut p = crate::types::tests_support::btp1_params();
        p.entry_quote_enabled = true;
        let rows = box_and_breakout(Side::Long);
        let placed = BASE + 6 * BAR_MS;
        let existing = OpenOrder {
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            price: 100.0,
            size: 2.0,
            reduce_only: false,
            reason: "btp1_entry".into(),
            ts_ms: placed,
        };
        let mut s = snapshot(rows, vec![], vec![existing]);
        s.timestamp_ms = placed + 1_000;
        let (out, _) = run_with_params(&s, &p);
        assert!(out.iter().any(|i| i.action == "cancel"));
        let place = out
            .iter()
            .find(|i| i.action == "place" && i.reason == "btp1_entry")
            .expect("requote must keep an entry order");
        // 已成交 0 + 未成交 2 = 目标 2，重挂数量必须等于剩余量，不能叠加。
        assert!((place.size - 2.0).abs() < 1e-9);
    }

    #[test]
    fn rsi_spike_after_long_run_up_flags_top_reversal() {
        let mut rows = Vec::new();
        let mut ts = BASE;
        for i in 0..120i64 {
            let price = if i % 2 == 0 { 100.0 } else { 99.5 };
            rows.push(candle(ts, price, price, price, price));
            ts += BAR_MS;
        }
        let mut price = 100.0;
        for _ in 0..5 {
            price += 1.0;
            rows.push(candle(ts, price - 0.5, price, price - 1.0, price));
            ts += BAR_MS;
        }
        for _ in 0..4 {
            price -= 1.0;
            rows.push(candle(ts, price + 0.5, price + 1.0, price, price));
            ts += BAR_MS;
        }
        let mut p = crate::types::tests_support::btp1_params();
        p.rsi_spike_min_delta = 3.0;
        assert_eq!(
            rsi_spike_reversal(&rows, Side::Long, &p, ts),
            Some(true)
        );
    }

    #[test]
    fn failed_boxes_counts_completed_monitor_block_without_breakout() {
        let mut rows = Vec::new();
        for i in 0..14i64 {
            rows.push(candle(
                BASE + i * BAR_MS,
                99.8,
                100.0,
                99.6,
                99.9,
            ));
        }
        let p = crate::types::tests_support::btp1_params();
        let now = BASE + 14 * BAR_MS;
        let stats = failed_boxes(&rows, &p, now, 0).expect("enough candles");
        assert_eq!(stats.total, 1);
        assert_eq!(stats.up + stats.down, 0);
    }

    #[test]
    fn kelly_boost_is_capped_by_max_mult() {
        let mut p = crate::types::tests_support::btp1_params();
        p.signal_sizing_enabled = true;
        let mut state = Btp1RuntimeState::default();
        state.signal_stats.insert(
            "s1".into(),
            Btp1SignalStat {
                wins: 39,
                n: 40,
                gross_win: 780.0,
                gross_loss: 10.0,
                recent: Vec::new(),
            },
        );
        let mult = kelly_margin_mult(&state, &["s1".to_string()], &p);
        assert!((mult - p.kelly_max_mult).abs() < 1e-9);

        let cold = kelly_margin_mult(&Btp1RuntimeState::default(), &["s1".to_string()], &p);
        assert!((cold - 1.0).abs() < 1e-9);
    }
}
