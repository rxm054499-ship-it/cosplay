//! 决策入口：组装 Feature → Structure → Entry → Ladder → Risk。
//!
//! 本文件只做编排，不实现指标、评分或价位算法。

use crate::entry::{band_v1::BandV1Policy, EntryContext, EntryPolicy};
use crate::features;
use crate::ladder;
use crate::management::{self, ManagementAction, PositionView};
use crate::micro::{self, MicroView};
use crate::position_sizer::PositionSizer;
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
    let mut signals: Vec<crate::types::Signal> = Vec::new();
    let mut out: Vec<OrderIntent> = Vec::new();

    // 0. 重力 buff（先算，全局共享给所有币种；零持久化，K 线时间桶自动管理生命周期）
    let gravity_buff = calc_gravity_buff(snapshot);

    // 1. 各策略独立决策，同时收集 Signal 和 OrderIntent（渐进式双路输出）
    for sym in &snapshot.params.symbols {
        calc_symbol(snapshot, sym, &mut out, &mut signals, &mut trace);
    }

    // 2. 新流水线：Signal → Aggregator → Sizer（补漏 + dedup）
    //    BTP1/BTP2 暂时 emit_entry_to_out=true（双路输出），Sizer 新路径做：
    //    a) 补漏旧路径没覆盖到的新策略（如未来重力节点独立信号）
    //    b) 叠加 stack_weight（gravity_buff × 多源联合）
    if !signals.is_empty() {
        let aggregated = crate::signal_aggregator::aggregate(signals, gravity_buff.buff, 2);
        let mut sizer = crate::position_sizer::KellySizer::default();
        sizer.load_from_snapshot(snapshot);
        let extra = crate::position_sizer::build_intents(
            aggregated,
            &sizer,
            snapshot,
            &snapshot.instruments,
        );
        // dedup: 旧路径已有入场 → Sizer 的跳过；Sizer 产出的新入场 → 追加
        for intent in extra {
            let is_dup = out.iter().any(|o| {
                o.symbol == intent.symbol
                    && o.side == intent.side
                    && o.order_type == intent.order_type
                    && o.reduce_only == intent.reduce_only
                    && (o.price - intent.price).abs() / intent.price.max(1e-9) < 0.01
            });
            if !is_dup {
                out.push(intent);
            }
        }
    }

    Ok(out)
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
    let mut signals: Vec<crate::types::Signal> = Vec::new();
    let gravity_buff = calc_gravity_buff(snapshot);
    // 记录重力触发事件（全局，用 "_global" 作为 symbol key）
    if gravity_buff.buff > 1.0 && gravity_buff.start_ms > 0 {
        trace.push(DecisionTrace {
            symbol: "_global".into(),
            reason: format!(
                "gravity_zone{} buff={}x start={} end={} dir={} range=[{},{}]",
                if gravity_buff.buff >= 2.0 { "45" } else { "30" },
                gravity_buff.buff,
                gravity_buff.start_ms,
                gravity_buff.end_ms,
                gravity_buff.breakout_dir,
                gravity_buff.range_low,
                gravity_buff.range_high,
            ),
        });
    }
    for sym in &snapshot.params.symbols {
        calc_symbol(snapshot, sym, &mut out, &mut signals, trace);
    }

    // 离场唯一出口：所有止盈止损都必须从这里出（S1 为占位，行为与改造前一致）。
    out.extend(crate::exit::plan_exits(snapshot, trace));

    // ======== 新架构：Signal → Aggregator → 统一 Sizer 分发 ========
    // 单信号 → FixedFracSizer（fixed_margin_usdt + group leverage）
    // 多信号叠加 → KellySizer（联合胜率算 f*，cap 5%）
    // TP/SL 选 confidence 最高的那个 Signal

    if signals.is_empty() {
        return Ok(out);
    }

    let aggregated = crate::signal_aggregator::aggregate(signals, gravity_buff.buff, 2);

    // 按 symbol + side 分组，每组内决定用哪个 Sizer
    let mut groups: std::collections::HashMap<(String, Side), Vec<crate::types::Signal>> =
        std::collections::HashMap::new();
    for sig in aggregated.entries {
        let key = (sig.symbol.clone(), sig.side);
        groups.entry(key).or_default().push(sig);
    }

    let instruments = &snapshot.instruments;

    for ((sym_name, _side), mut group_sigs) in groups {
        let Some(spec) = instruments.get(&sym_name) else { continue; };

        // 找 symbol 的配置（fixed_margin / leverage 只从 btp1 或全局 group 取，btp2 不再管理）
        let sym_config = snapshot.params.symbols.iter().find(|s| s.symbol == sym_name);
        let group_lev = sym_config.map(|s| s.leverage).unwrap_or(100.0);
        let fixed_margin_usdt = sym_config
            .and_then(|s| s.btp1.as_ref())
            .map(|p| p.fixed_margin_usdt)
            .unwrap_or(100.0);
        let lev_max = sym_config
            .and_then(|s| s.btp1.as_ref())
            .map(|p| p.leverage_max)
            .unwrap_or(100.0);
        let lev_min = sym_config
            .and_then(|s| s.btp1.as_ref())
            .map(|p| p.leverage_min)
            .unwrap_or(1.0);

        // TP/SL 选 confidence 最高的 Signal
        group_sigs.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));
        let _best_tp = group_sigs.first().and_then(|s| s.take_profit);
        let _best_sl = group_sigs.first().and_then(|s| s.stop_loss);

        if group_sigs.len() == 1 {
            // ===== 单信号：FixedFracSizer =====
            let sig = &group_sigs[0];
            let mut sizer = crate::position_sizer::FixedFracSizer::default();
            sizer.fixed_margin_usdt = fixed_margin_usdt;
            sizer.leverage = group_lev;
            sizer.leverage_min = lev_min;
            sizer.leverage_max = lev_max.min(group_lev);
            let Some(sized) = sizer.size(sig, snapshot, spec) else { continue; };
            trace.push(reason(&sym_name, "sizer_fixed"));
            out.push(sized.entry);
            if let Some(sl) = sized.sl { out.push(sl); }
            if let Some(tp) = sized.tp { out.push(tp); }
        } else {
            // ===== 多信号叠加：KellySizer（联合胜率） =====
            let best = &group_sigs[0];
            let sources: Vec<String> = group_sigs.iter().map(|s| s.source.clone()).collect();
            let mut sizer = crate::position_sizer::KellySizer::default();
            sizer.load_from_snapshot(snapshot);
            sizer.leverage_min = group_lev;
            sizer.leverage_max = lev_max.min(group_lev);
            let mut merged = best.clone();
            merged.source = sources.join("+");
            let Some(sized) = sizer.size(&merged, snapshot, spec) else { continue; };
            trace.push(reason(&sym_name, "sizer_kelly"));
            out.push(sized.entry);
            if let Some(sl) = sized.sl { out.push(sl); }
            if let Some(tp) = sized.tp { out.push(tp); }
        }
    }

    Ok(out)
}

fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    out: &mut Vec<OrderIntent>,
    signals: &mut Vec<crate::types::Signal>,
    trace: &mut Vec<DecisionTrace>,
) {
    // BTP1 与阻力带按币种互斥（配置层校验）：配置了 BTP1 就只走 BTP1。
    // BTP2 独立并行——和 BTP1 可同时启用，不互斥。
    if let Some(btp1) = &sym.btp1 {
        crate::strategy::btp1::calc_symbol(snapshot, sym, btp1, out, signals, trace);
    }
    if let Some(btp2) = &sym.btp2 {
        crate::strategy::btp2::calc_symbol(snapshot, sym, btp2, out, signals, trace);
        return;
    }
    // 只有 BTP2 没配置时才考虑阻力带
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
    let Some(mut f) = features::compute(&candles_15m, p) else {
        trace.push(reason(&sym.symbol, "band_no_data"));
        return;
    };
    // 1m 振幅：单根超过阈值即视为超大波动（只暂停逆势侧）。
    f.range_1m_pct = candles_1m
        .last()
        .map(|c| {
            if c.close > 0.0 {
                (c.high - c.low) / c.close * 100.0
            } else {
                0.0
            }
        })
        .unwrap_or(0.0);
    let s = structure::build(&candles_15m, &f, p);
    // 大周期（1h/4h）只提供波动率与摆动区间，不参与 EMA/MACD 判定：
    // 15m 仍是唯一决策周期，避免 4h 超长 EMA 的预热与 NaN 问题。
    let candles_1h = resample_tf(candles_1m, 60 * 60 * 1000, 60);
    let candles_4h = resample_tf(candles_1m, 4 * 60 * 60 * 1000, 240);
    let atr_1h = features::compute(&candles_1h, p)
        .map(|x| x.atr)
        .unwrap_or(f64::NAN);
    let atr_4h = features::compute(&candles_4h, p)
        .map(|x| x.atr)
        .unwrap_or(f64::NAN);
    let vol_scale = htf_vol_scale(f.atr, atr_1h, atr_4h);
    let mut s = s;
    if let (Some((lo1, hi1)), Some((lo4, hi4))) = (
        swing_range(&candles_1h, p.extreme_lookback_bars),
        swing_range(&candles_4h, p.extreme_lookback_bars),
    ) {
        if s.lo.is_finite() && s.hi.is_finite() {
            s.lo = s.lo.min(lo1).min(lo4);
            s.hi = s.hi.max(hi1).max(hi4);
        }
        s.swing_lo = s.swing_lo.min(lo1).min(lo4);
        s.swing_hi = s.swing_hi.max(hi1).max(hi4);
    }
    let regime = regime::detect(&candles_15m, &f, &s, p);
    let primary_dir = crate::entry::primary_side(&f);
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
    // 梯度模式（ER 高）下不再要求区间结构有效：顺势侧走回撤阶梯。
    let structure_valid = s.valid || s.gradient_active;
    if !structure_valid {
        cancel_band_entries(
            snapshot,
            &sym.symbol,
            "band_cancel_invalid",
            None,
            sym.leverage,
            out,
        );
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
    let primary: Option<&PositionView> = match (&long_pos, &short_pos) {
        (Some(l), Some(h)) => Some(if l.margin >= h.margin { l } else { h }),
        (Some(l), None) => Some(l),
        (None, Some(h)) => Some(h),
        (None, None) => None,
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
        // 结构可用时没有新委托，通常只是阶梯已在场（去重），不再叫"无信号"。
        "band_orders_resting".to_string()
    };
    let vol_spike = f.range_1m_pct >= p.vol_spike_1m_pct;
    if vol_spike {
        // 波动骤增只撤逆势侧挂单；顺势侧保留（预测带会顺势放大）。
        cancel_band_entries(
            snapshot,
            &sym.symbol,
            "band_cancel_vol_spike",
            primary_dir,
            sym.leverage,
            out,
        );
        reject_reason = "band_vol_spike".into();
        // 撤掉逆势后补一张顺势回撤限价：价格必须在现价外侧，
        // 不允许追价（emit_ladder 会拒绝已穿越现价的档位）。
        if let Some(side) = primary_dir {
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

    // 亏损分档减仓：多空各自按 ROE 档位推进；只在摆动区间 1/8 回撤点挂 reduce-only 限价。
    let lot = inst.lot_sz * inst.ct_val;
    let min_size = inst.min_sz * inst.ct_val;
    for pos in [long_pos.as_ref(), short_pos.as_ref()].into_iter().flatten() {
        let stage = if pos.side == Side::Long {
            state.loss_reduce_stage_long
        } else {
            state.loss_reduce_stage_short
        };
        let input = management::ManagementInput {
            primary: pos,
            params: p,
            mark,
            leverage: sym.leverage,
        };
        for action in management::manage(&input, stage) {
            let ManagementAction::LossReduce { tier, fraction } = action else {
                continue;
            };
            // 上一档减仓单还没成交前不叠加新档，避免一次性减过头；
            // 一盈一亏的整侧减仓单（band_owol_reduce）同理互斥。
            if has_pending_loss_reduce(snapshot, &sym.symbol, pos.side)
                || has_pending_reason(snapshot, &sym.symbol, pos.side, "band_owol_reduce")
            {
                continue;
            }
            let price = if tier == 1 {
                loss_reduce_price(pos.side, &s, mark, inst.tick_sz, p.grad_step_frac)
            } else {
                // 第二、三档不再等回撤，直接挂被动价，确保深套时能减掉。
                immediate_reduce_price(pos.side, mark, inst.tick_sz)
            };
            let Some(price) = price else {
                continue;
            };
            // 第三档直接清掉剩余仓位，避免残留仓位继续扛到爆仓线。
            let raw_size = if tier >= 3 {
                pos.size
            } else {
                pos.size * fraction
            };
            let size = if tier >= 3 {
                raw_size
            } else {
                round_lot(raw_size, lot)
            };
            // 清仓单允许低于最小下单量（交易所通常允许 reduce-only 全平）。
            let above_min = tier >= 3 || size + 1e-12 >= min_size;
            if !size.is_finite() || size <= 0.0 || !above_min {
                continue;
            }
            if has_reduce_order(snapshot, &sym.symbol, pos.side, price, inst.tick_sz) {
                continue;
            }
            out.push(OrderIntent {
                symbol: sym.symbol.clone(),
                side: pos.side,
                action: "place".into(),
                order_type: "limit".into(),
                price,
                size,
                reduce_only: true,
                reason: format!("band_loss_reduce_t{}", tier),
                leverage: sym.leverage,
                signals: Vec::new(),
            });
        }
    }

    // 盈利总阀门：ROE 跨档后按剩余仓位比例平仓；与 ATR 止盈并存，谁先成交算谁。
    for pos in [long_pos.as_ref(), short_pos.as_ref()].into_iter().flatten() {
        let stage = if pos.side == Side::Long {
            state.profit_take_stage_long
        } else {
            state.profit_take_stage_short
        };
        let input = management::ManagementInput {
            primary: pos,
            params: p,
            mark,
            leverage: sym.leverage,
        };
        for action in management::manage_profit(&input, stage) {
            let ManagementAction::ProfitTake { fraction, .. } = action else {
                continue;
            };
            if has_pending_profit_take(snapshot, &sym.symbol, pos.side) {
                continue;
            }
            let Some(price) = immediate_reduce_price(pos.side, mark, inst.tick_sz) else {
                continue;
            };
            let full_close = fraction >= 1.0;
            let size = if full_close {
                pos.size
            } else {
                round_lot(pos.size * fraction, lot)
            };
            let above_min = full_close || size + 1e-12 >= min_size;
            if !size.is_finite() || size <= 0.0 || !above_min {
                continue;
            }
            if has_reduce_order(snapshot, &sym.symbol, pos.side, price, inst.tick_sz) {
                continue;
            }
            out.push(OrderIntent {
                symbol: sym.symbol.clone(),
                side: pos.side,
                action: "place".into(),
                order_type: "limit".into(),
                price,
                size,
                reduce_only: true,
                reason: "band_profit_take".into(),
                leverage: sym.leverage,
                signals: Vec::new(),
            });
        }
    }

    // 双向持仓状态管理：多空并存时按三状态处理（双盈中轨滚盈 / 一盈一亏穿轨加减仓 / 双亏维持现状）。
    let dual_both_win = match (&long_pos, &short_pos) {
        (Some(l), Some(sh)) => {
            let long_roe = management::position_roe(l.side, l.entry, mark, sym.leverage);
            let short_roe = management::position_roe(sh.side, sh.entry, mark, sym.leverage);
            let both_win = long_roe > 0.0 && short_roe > 0.0;
            dual_position_logic(
                snapshot,
                &sym.symbol,
                l,
                sh,
                both_win,
                long_roe < 0.0 && short_roe < 0.0,
                mark,
                s.center,
                &candles_15m,
                sym.leverage,
                p,
                inst.tick_sz,
                lot,
                min_size,
                &mut risk_ctx,
                out,
            );
            both_win
        }
        _ => {
            cancel_center_tps(snapshot, &sym.symbol, sym.leverage, out);
            false
        }
    };

    // 止盈独立于状态机；不再挂止损，锁仓/解套之外一律抗单。
    // 持仓超时未创新高：整仓市价平掉（等价于从最大仓位开始先平），不再挂阶梯止盈。
    let stall_exit = primary
        .map(|pos| {
            time_stall_exit(
                snapshot,
                &sym.symbol,
                pos,
                mark,
                sym.leverage,
                p,
                candles_1m,
                out,
            )
        })
        .unwrap_or(false);
    if !stall_exit && !dual_both_win {
        // 双盈状态下阶梯止盈让位于中轨滚盈单，避免提前把占优侧平掉。
        if let Some(primary_pos) = primary {
            let mut p_tp = p.clone();
            p_tp.tp_step_atr *= vol_scale;
            emit_exits(snapshot, sym, inst, &p_tp, &f, mark, primary_pos, out);
        }
    }

    if structure_valid && !stall_exit {
        if let Some(primary_pos) = &primary {
            // 梯度模式下允许在基础 rung 之外再追几档，避免首轮阶梯占满预算后无仓可追。
            let max_rungs = if s.gradient_active {
                p.rung_count + p.grad_add_rungs
            } else {
                p.rung_count
            };
            let filled = ((primary_pos.margin / budget_margin).round() as usize)
                .clamp(1, max_rungs.max(1));
            let next_rung = filled + 1;
            if next_rung <= max_rungs {
                if let Some(mut dec) = policy.evaluate_add(primary_pos.side, next_rung, &f, &s, &ctx, p) {
                    scale_decision(&mut dec, vol_scale);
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
            } else {
                // 仓位已达档位上限：这是预算约束，不是"无信号"。
                reject_reason = "band_max_rungs".into();
            }
        } else {
            // 空仓：首仓正态梯，主/逆势侧由 EntryPolicy 评分决定。
            for side in [Side::Long, Side::Short] {
                if let Some(mut dec) = policy.evaluate_side(side, &f, &s, &ctx, p) {
                    scale_decision(&mut dec, vol_scale);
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
            signals: Vec::new(),
        });
    }
}

/// 持仓超时规则：建仓满 `time_stall_minutes` 分钟后，若当前浮盈仍低于建仓以来的
/// 最大浮盈（未创新高），撤下阶梯止盈，改为整仓市价平掉（最大仓位先平）。
///
/// 峰值只从快照内 1m K 线回看：K 线窗口未覆盖建仓时刻时 fail closed，不触发。
/// 返回 true 表示本轮已接管平仓（调用方不再挂止盈/加仓）。
#[allow(clippy::too_many_arguments)]
fn time_stall_exit(
    snapshot: &StateSnapshot,
    symbol: &str,
    pos: &PositionView,
    mark: f64,
    leverage: f64,
    p: &crate::types::ResistanceBandParams,
    candles_1m: &[Candle],
    out: &mut Vec<OrderIntent>,
) -> bool {
    if !p.time_stall_enabled || !p.time_stall_minutes.is_finite() || p.time_stall_minutes <= 0.0 {
        return false;
    }
    if pos.opened_ms <= 0 || pos.size <= 0.0 {
        return false;
    }
    let hold_ms = (p.time_stall_minutes * 60_000.0).round() as i64;
    if snapshot.timestamp_ms.saturating_sub(pos.opened_ms) < hold_ms {
        return false;
    }
    // 窗口必须覆盖建仓时刻，否则峰值不可信，fail closed。
    let Some(first) = candles_1m.first() else {
        return false;
    };
    if first.ts_ms > pos.opened_ms {
        return false;
    }
    let mut favorable = pos.entry;
    for candle in candles_1m
        .iter()
        .filter(|c| c.ts_ms.saturating_add(60_000) > pos.opened_ms)
    {
        // 用收盘价衡量“浮盈峰值”：避免同一根 K 线的最高价天然高于收盘价，
        // 导致任何时刻都被判成“未创新高”。
        match pos.side {
            Side::Long => favorable = favorable.max(candle.close),
            Side::Short => favorable = favorable.min(candle.close),
        }
    }
    let current = management::position_roe(pos.side, pos.entry, mark, leverage);
    let peak = management::position_roe(pos.side, pos.entry, favorable, leverage);
    // 只处理“仍有浮盈但已回撤”的持仓；亏损交给亏损分档减仓。
    if current <= 0.0 || current + 1e-9 >= peak {
        return false;
    }
    // 已有一张超时平仓单在场：视为已接管，不重复发单。
    if snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == pos.side
            && o.reduce_only
            && o.reason.starts_with("band_time_stall")
    }) {
        return true;
    }
    out.push(OrderIntent {
        symbol: symbol.to_string(),
        side: pos.side,
        action: "place".into(),
        order_type: "market".into(),
        price: mark,
        size: pos.size,
        reduce_only: true,
        reason: "band_time_stall_close".into(),
        leverage,
        signals: Vec::new(),
    });
    true
}

/// 双向持仓状态管理（多空并存）：
/// - 双双浮盈：在中轨提前挂 reduce-only 限价单。只挂"未穿越现价"的那一侧（平多需
///   中轨高于现价、平空需中轨低于现价），价格回穿中轨时自动平掉对应侧；占优侧继续
///   持有滚盈，直到价格也回到中轨被平。状态离开双盈时撤销残留滚盈单。
/// - 一盈一亏：仅当本根 15m 收盘价刚穿越中轨时触发一次——上穿加多减空，下穿加空减多。
///   有利侧按半档预算市价加仓（预算不足则放弃加仓）；不利侧整侧被动限价减仓。
/// - 双双浮亏：不新增动作，维持现有亏损分档减仓，等状态自然走到一盈一亏。
///
/// 中轨（center）非有限正值时 fail closed，不做任何动作。
#[allow(clippy::too_many_arguments)]
fn dual_position_logic(
    snapshot: &StateSnapshot,
    symbol: &str,
    long_pos: &PositionView,
    short_pos: &PositionView,
    both_win: bool,
    both_lose: bool,
    mark: f64,
    center: f64,
    candles_15m: &[Candle],
    leverage: f64,
    p: &crate::types::ResistanceBandParams,
    tick: f64,
    lot: f64,
    min_size: f64,
    risk_ctx: &mut RiskContext,
    out: &mut Vec<OrderIntent>,
) {
    if !both_win {
        // 状态离开双盈：残留的中轨滚盈单要么已成交、要么已失效（可能变成亏损平仓），撤销。
        cancel_center_tps(snapshot, symbol, leverage, out);
    }
    if !center.is_finite() || center <= 0.0 || !mark.is_finite() || mark <= 0.0 {
        return;
    }
    if both_win {
        // 只挂能"挂得住"的一侧：平多（sell@center）在现价低于中轨时挂单；
        // 平空（buy@center）在现价高于中轨时挂单。已穿越的会被立即成交，不符合滚盈语义。
        let (side, pos) = if center > mark {
            (Side::Long, long_pos)
        } else if center < mark {
            (Side::Short, short_pos)
        } else {
            return;
        };
        if pos.size <= 0.0 || has_reduce_order(snapshot, symbol, side, center, tick) {
            return;
        }
        out.push(OrderIntent {
            symbol: symbol.to_string(),
            side,
            action: "place".into(),
            order_type: "limit".into(),
            price: center,
            size: pos.size,
            reduce_only: true,
            reason: "band_lock_tp_center".into(),
            leverage,
            signals: Vec::new(),
        });
        return;
    }
    if both_lose {
        return;
    }
    // 一盈一亏：仅在本根 15m 收盘刚穿越中轨时触发一次（无状态、重启可复现）。
    if candles_15m.len() < 2 {
        return;
    }
    let c_prev = candles_15m[candles_15m.len() - 2].close;
    let c_last = candles_15m[candles_15m.len() - 1].close;
    let favorable = if c_prev <= center && c_last > center {
        Side::Long
    } else if c_prev >= center && c_last < center {
        Side::Short
    } else {
        return;
    };
    let adverse = match favorable {
        Side::Long => short_pos,
        Side::Short => long_pos,
    };

    // 有利侧：半档预算市价加仓。
    let add_margin = p.rung_base_margin_usdt * 0.5;
    if add_margin.is_finite()
        && add_margin > 0.0
        && risk_ctx.remaining_symbol_margin_usdt >= add_margin
        && risk_ctx.remaining_gross_margin_usdt >= add_margin
        && risk_ctx.remaining_available_usdt >= add_margin
    {
        let notional = add_margin * leverage;
        let size = round_lot(notional / mark, lot);
        if size.is_finite() && size >= min_size {
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: favorable,
                action: "place".into(),
                order_type: "market".into(),
                price: mark,
                size,
                reduce_only: false,
                reason: format!(
                    "band_owol_add_{}",
                    if favorable == Side::Long { "long" } else { "short" }
                ),
                leverage,
                signals: Vec::new(),
            });
            risk_ctx.remaining_symbol_margin_usdt -= add_margin;
            risk_ctx.remaining_gross_margin_usdt -= add_margin;
            risk_ctx.remaining_available_usdt -= add_margin;
        }
    }

    // 不利侧：整侧被动限价减仓（不追价，可能不成交；成交则彻底解除亏损侧）。
    if adverse.size <= 0.0 {
        return;
    }
    let Some(price) = immediate_reduce_price(adverse.side, mark, tick) else {
        return;
    };
    if has_reduce_order(snapshot, symbol, adverse.side, price, tick)
        || has_pending_loss_reduce(snapshot, symbol, adverse.side)
        || has_pending_reason(snapshot, symbol, adverse.side, "band_owol_reduce")
    {
        return;
    }
    out.push(OrderIntent {
        symbol: symbol.to_string(),
        side: adverse.side,
        action: "place".into(),
        order_type: "limit".into(),
        price,
        size: adverse.size,
        reduce_only: true,
        reason: "band_owol_reduce".into(),
        leverage,
        signals: Vec::new(),
    });
}

/// 撤销残留的中轨滚盈单（该单只为双盈滚盈状态服务）。
fn cancel_center_tps(
    snapshot: &StateSnapshot,
    symbol: &str,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    for o in &snapshot.open_orders {
        if o.symbol == symbol && o.reduce_only && o.reason == "band_lock_tp_center" {
            out.push(OrderIntent {
                symbol: symbol.to_string(),
                side: o.side,
                action: "cancel".into(),
                order_type: "limit".into(),
                price: o.price,
                size: o.size,
                reduce_only: false,
                reason: "band_lock_tp_cancel".into(),
                leverage,
                signals: Vec::new(),
            });
        }
    }
}

/// 同方向已有未成交的指定 reason 前缀的 reduce-only 单时返回 true。
fn has_pending_reason(snapshot: &StateSnapshot, symbol: &str, side: Side, prefix: &str) -> bool {
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol && o.side == side && o.reduce_only && o.reason.starts_with(prefix)
    })
}

/// 梯度限价止盈：
/// - 第一档只要求覆盖手续费+滑点，之后每档间隔 `tp_step_atr × ATR`；
/// - 每档按仓位均分，全部是 reduce-only 限价单（不依赖中枢）；
/// - 单子偏离目标价/目标量且已挂满 `tp_requote_ms` 时，撤旧挂新。
#[allow(clippy::too_many_arguments)]
fn emit_exits(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    inst: &crate::types::InstrumentSpec,
    p: &crate::types::ResistanceBandParams,
    f: &crate::features::FeatureSet,
    mark: f64,
    pos: &PositionView,
    out: &mut Vec<OrderIntent>,
) {
    if pos.size <= 0.0 || !f.atr.is_finite() || f.atr <= 0.0 || mark <= 0.0 {
        return;
    }
    let tick = inst.tick_sz;
    let lot = inst.lot_sz * inst.ct_val;
    let min_size = inst.min_sz * inst.ct_val;
    let n = p.tp_levels.max(1);
    let per = round_lot(pos.size / n as f64, lot);
    let floor = pos.entry * p.tp_min_profit_bps.max(0.0) / 10000.0;
    let step = p.tp_step_atr.max(0.0) * f.atr;

    // 目标梯度：价格在现价之外才挂（限价单必须是被动一侧）。
    // 已被价格越过的档位只补最近的一档：把最远档的份额挪到现价外 1 tick 继续止盈，
    // 其余越过的档位视为已成交，不重复铺量。
    let levels: Vec<(usize, f64, bool)> = (1..=n)
        .filter_map(|k| {
            let raw = match pos.side {
                Side::Long => pos.entry + floor + (k - 1) as f64 * step,
                Side::Short => pos.entry - floor - (k - 1) as f64 * step,
            };
            let price = align_price(raw, tick, pos.side)?;
            let passive = match pos.side {
                Side::Long => price > mark + tick * 0.5,
                Side::Short => price < mark - tick * 0.5,
            };
            Some((k, price, passive))
        })
        .collect();
    let relocate_k = levels
        .iter()
        .filter(|(_, _, passive)| !*passive)
        .map(|(k, _, _)| *k)
        .max();
    let mut desired: Vec<(f64, f64, usize)> = Vec::new();
    for (k, mut price, passive) in levels {
        if !passive {
            if Some(k) != relocate_k {
                continue;
            }
            let near = match pos.side {
                Side::Long => mark + tick * 1.5,
                Side::Short => mark - tick * 1.5,
            };
            let Some(np) = align_price(near, tick, pos.side) else {
                continue;
            };
            // 挪回来也必须仍然覆盖成本+费用，否则不挂。
            let profitable = match pos.side {
                Side::Long => np >= pos.entry + floor,
                Side::Short => np <= pos.entry - floor,
            };
            if !profitable {
                continue;
            }
            price = np;
        }
        let size = if k == n {
            pos.size - per * (n - 1) as f64
        } else {
            per
        };
        let size = round_lot(size, lot);
        if !size.is_finite() || size <= 0.0 || size + 1e-12 < min_size {
            continue;
        }
        desired.push((price, size, k));
    }
    if desired.is_empty() {
        return;
    }

    let now = snapshot.timestamp_ms;
    let tol_px = (mark * p.tp_requote_bps.max(0.0) / 10000.0).max(tick * 2.0);
    let tol_sz = lot * 0.5;
    let mut cancelled: Vec<(f64, f64)> = Vec::new();

    // 撤掉偏离目标价格/数量、且已挂够 30s 的旧止盈单。
    for o in &snapshot.open_orders {
        if o.symbol != sym.symbol || o.side != pos.side || !o.reduce_only {
            continue;
        }
        if !is_band_tp_reason(&o.reason) {
            continue;
        }
        if p.tp_requote_ms > 0
            && (o.ts_ms <= 0 || now.saturating_sub(o.ts_ms) < p.tp_requote_ms)
        {
            continue;
        }
        let matched = desired
            .iter()
            .any(|&(dp, ds, _)| (o.price - dp).abs() <= tol_px && (o.size - ds).abs() <= tol_sz);
        if matched {
            continue;
        }
        out.push(OrderIntent {
            symbol: sym.symbol.clone(),
            side: o.side,
            action: "cancel".into(),
            order_type: "limit".into(),
            price: o.price,
            size: o.size,
            reduce_only: true,
            reason: "band_tp_requote".into(),
            leverage: sym.leverage,
            signals: Vec::new(),
        });
        cancelled.push((o.price, o.size));
    }

    for (price, size, k) in desired {
        let existing = snapshot.open_orders.iter().any(|o| {
            o.symbol == sym.symbol
                && o.side == pos.side
                && o.reduce_only
                && (o.price - price).abs() <= tick * 0.5
                && (o.size - size).abs() <= tol_sz
                && !cancelled.iter().any(|&(cp, cs)| {
                    (cp - o.price).abs() <= tick * 0.5 && (cs - o.size).abs() <= tol_sz
                })
        });
        if existing {
            continue;
        }
        let already = out.iter().any(|i| {
            i.action == "place"
                && i.reduce_only
                && i.reason.starts_with("band_tp")
                && (i.price - price).abs() <= tick * 0.5
                && (i.size - size).abs() <= tol_sz
        });
        if already {
            continue;
        }
        out.push(OrderIntent {
            symbol: sym.symbol.clone(),
            side: pos.side,
            action: "place".into(),
            order_type: "limit".into(),
            price,
            size,
            reduce_only: true,
            reason: format!("band_tp_l{}", k),
            leverage: sym.leverage,
            signals: Vec::new(),
        });
    }
}

fn round_lot(x: f64, lot: f64) -> f64 {
    if lot > 0.0 {
        (x / lot).floor() * lot
    } else {
        x
    }
}

/// 交易所对账后 reason 可能被去掉下划线，统一归一化再判断。
fn is_band_tp_reason(reason: &str) -> bool {
    reason.replace('_', "").starts_with("bandtp")
}

fn cancel_band_entries(
    snapshot: &StateSnapshot,
    symbol: &str,
    reason: &str,
    keep_side: Option<Side>,
    leverage: f64,
    out: &mut Vec<OrderIntent>,
) {
    for o in &snapshot.open_orders {
        if o.symbol == symbol
            && !o.reduce_only
            && o.reason.starts_with("band")
            && Some(o.side) != keep_side
        {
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
                signals: Vec::new(),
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

/// 亏损减仓价：最近摆动区间的有利回撤点（long：低点 + frac×区间；short 对称）。
fn loss_reduce_price(
    side: Side,
    s: &crate::structure::MarketStructure,
    mark: f64,
    tick: f64,
    retrace_frac: f64,
) -> Option<f64> {
    let range = s.swing_hi - s.swing_lo;
    if !range.is_finite() || range <= 0.0 || !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let frac = retrace_frac.clamp(0.0, 1.0);
    let raw = match side {
        Side::Long => s.swing_lo + frac * range,
        Side::Short => s.swing_hi - frac * range,
    };
    let price = align_price(raw, tick, side)?;
    let passive = match side {
        Side::Long => price > mark + tick * 0.5,
        Side::Short => price < mark - tick * 0.5,
    };
    passive.then_some(price)
}

/// 深档减仓价：贴着现价的被动一侧，不等回撤。
fn immediate_reduce_price(side: Side, mark: f64, tick: f64) -> Option<f64> {
    if !mark.is_finite() || mark <= 0.0 {
        return None;
    }
    let off = (mark * 1e-4).max(tick * 2.0);
    let raw = match side {
        Side::Long => mark + off,
        Side::Short => mark - off,
    };
    let price = align_price(raw, tick, side)?;
    let passive = match side {
        Side::Long => price > mark,
        Side::Short => price < mark,
    };
    passive.then_some(price)
}

/// 同方向已有未成交的亏损减仓单时，不再叠加下一档。
fn has_pending_loss_reduce(snapshot: &StateSnapshot, symbol: &str, side: Side) -> bool {
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && o.reason.starts_with("band_loss_reduce")
    })
}

/// 同方向已有未成交的盈利阀平仓单时，不再叠加下一档。
fn has_pending_profit_take(snapshot: &StateSnapshot, symbol: &str, side: Side) -> bool {
    snapshot.open_orders.iter().any(|o| {
        o.symbol == symbol
            && o.side == side
            && o.reduce_only
            && o.reason.starts_with("band_profit_take")
    })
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

/// 1m K 线 → 指定周期 K 线；只保留根数完整的桶。
fn resample_tf(candles: &[Candle], bucket_ms: i64, expected: usize) -> Vec<Candle> {
    if bucket_ms <= 0 || expected == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut current: Option<i64> = None;
    let mut bars: Vec<&Candle> = Vec::new();

    let flush = |bars: &mut Vec<&Candle>, out: &mut Vec<Candle>| {
        if bars.len() == expected {
            let first = bars[0];
            let last = *bars.last().unwrap();
            out.push(Candle {
                ts_ms: first.ts_ms,
                open: first.open,
                high: bars.iter().map(|c| c.high).fold(f64::NEG_INFINITY, f64::max),
                low: bars.iter().map(|c| c.low).fold(f64::INFINITY, f64::min),
                close: last.close,
                volume: bars.iter().map(|c| c.volume).sum(),
            });
        }
        bars.clear();
    };

    for c in candles {
        let b = c.ts_ms - c.ts_ms.rem_euclid(bucket_ms);
        if current != Some(b) {
            if current.is_some() {
                flush(&mut bars, &mut out);
            }
            current = Some(b);
        }
        bars.push(c);
    }
    flush(&mut bars, &mut out);
    out
}

/// 最近 `bars` 根 K 线的摆动高低点。
fn swing_range(candles: &[Candle], bars: usize) -> Option<(f64, f64)> {
    if candles.is_empty() || bars == 0 {
        return None;
    }
    let tail = &candles[candles.len().saturating_sub(bars)..];
    let lo = tail.iter().map(|c| c.low).fold(f64::INFINITY, f64::min);
    let hi = tail.iter().map(|c| c.high).fold(f64::NEG_INFINITY, f64::max);
    (lo.is_finite() && hi.is_finite() && hi > lo).then_some((lo, hi))
}

/// 大周期波动率相对 15m 的归一化倍数：正常波动约 1，夹在 [0.5, 2]。
fn htf_vol_scale(atr_15m: f64, atr_1h: f64, atr_4h: f64) -> f64 {
    if !atr_15m.is_finite() || atr_15m <= 0.0 {
        return 1.0;
    }
    let mut parts = Vec::new();
    if atr_1h.is_finite() && atr_1h > 0.0 {
        parts.push(atr_1h / (atr_15m * 2.0));
    }
    if atr_4h.is_finite() && atr_4h > 0.0 {
        parts.push(atr_4h / (atr_15m * 4.0));
    }
    if parts.is_empty() {
        return 1.0;
    }
    let avg = parts.iter().sum::<f64>() / parts.len() as f64;
    avg.clamp(0.5, 2.0)
}

/// 按大周期波动率缩放 15m 入场阶梯的间距与区间宽度。
fn scale_decision(dec: &mut crate::entry::EntryDecision, scale: f64) {
    if !scale.is_finite() || scale <= 0.0 {
        return;
    }
    dec.sigma *= scale;
    dec.zone_lo = dec.anchor - (dec.anchor - dec.zone_lo) * scale;
    dec.zone_hi = dec.anchor + (dec.zone_hi - dec.anchor) * scale;
}

fn align_price(price: f64, tick: f64, side: Side) -> Option<f64> {    if !price.is_finite() || price <= 0.0 || !tick.is_finite() || tick <= 0.0 {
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

fn diag_entry(
    d: &crate::entry::EntryDecision,
    leverage: f64,
    levels: usize,
    kind: &str,
    rung: Option<usize>,
    paused: bool,
) -> serde_json::Value {
    let raw = ladder::build_normal_ladder(
        d.anchor,
        d.sigma,
        d.zone_lo,
        d.zone_hi,
        levels,
        d.budget_margin_usdt * leverage,
        d.side,
    );
    let prices: Vec<f64> = raw.iter().map(|l| l.price).collect();
    let weights: Vec<f64> = raw.iter().map(|l| l.weight).collect();
    serde_json::json!({
        "side": d.side.as_str(),
        "kind": kind,
        "rung": rung,
        "anchor": d.anchor,
        "band_lo": d.zone_lo,
        "band_hi": d.zone_hi,
        "zone_lo": d.zone_lo,
        "zone_hi": d.zone_hi,
        "score": d.score,
        "is_secondary": d.is_secondary,
        "reason": d.reason,
        "paused": paused,
        "paused_reason": if paused { Some("vol_spike_counter") } else { None },
        "prices": prices,
        "weights": weights,
    })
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
        let Some(mut f) = features::compute(&candles_15m, p) else {
            continue;
        };
        f.range_1m_pct = candles_1m
            .last()
            .map(|c| {
                if c.close > 0.0 {
                    (c.high - c.low) / c.close * 100.0
                } else {
                    0.0
                }
            })
            .unwrap_or(0.0);
        let s = structure::build(&candles_15m, &f, p);
        // 多周期轨道：与决策层同源的 1h/4h 摆动高低点，仅供可视化逐周期展示。
        let candles_1h = resample_tf(candles_1m, 60 * 60 * 1000, 60);
        let candles_4h = resample_tf(candles_1m, 4 * 60 * 60 * 1000, 240);
        let swing_1h = swing_range(&candles_1h, p.extreme_lookback_bars);
        let swing_4h = swing_range(&candles_4h, p.extreme_lookback_bars);
        let atr_1h = features::compute(&candles_1h, p)
            .map(|x| x.atr)
            .unwrap_or(f64::NAN);
        let atr_4h = features::compute(&candles_4h, p)
            .map(|x| x.atr)
            .unwrap_or(f64::NAN);
        let vol_scale = htf_vol_scale(f.atr, atr_1h, atr_4h);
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

        let vol_spike = f.range_1m_pct >= p.vol_spike_1m_pct;
        let primary_dir = crate::entry::primary_side(&f);

        // 想象委托带：只看结构轨，不看是否成交/是否有挂单。
        let mut entries = Vec::new();
        for side in [Side::Long, Side::Short] {
            if let Some((anchor, band_lo, band_hi)) =
                crate::entry::band_v1::imagined_zone_preview(side, &f, &s, p)
            {
                let paused = vol_spike && primary_dir != Some(side);
                let raw = ladder::build_normal_ladder(
                    anchor,
                    (band_hi - band_lo) / 2.5,
                    band_lo,
                    band_hi,
                    p.levels_per_rung,
                    p.rung_base_margin_usdt * sym.leverage,
                    side,
                );
                let prices: Vec<f64> = raw.iter().map(|l| l.price).collect();
                let weights: Vec<f64> = raw.iter().map(|l| l.weight).collect();
                entries.push(serde_json::json!({
                    "side": side.as_str(),
                    "kind": "imagined",
                    "rung": null,
                    "anchor": anchor,
                    "band_lo": band_lo,
                    "band_hi": band_hi,
                    "zone_lo": band_lo,
                    "zone_hi": band_hi,
                    "score": 0.0,
                    "is_secondary": false,
                    "reason": format!("band_imagined_{}", side.as_str()),
                    "paused": paused,
                    "paused_reason": if paused { Some("vol_spike_counter") } else { None },
                    "prices": prices,
                    "weights": weights,
                }));
            }
        }

        // 已持仓时展示下一档加仓带。
        let (long_pos, short_pos) = position_views(snapshot, &sym.symbol, sym.leverage);
        let primary_pos = match (long_pos, short_pos) {
            (Some(l), Some(h)) => Some(if l.margin >= h.margin { l } else { h }),
            (Some(l), None) => Some(l),
            (None, Some(h)) => Some(h),
            (None, None) => None,
        };
        if let Some(pos) = primary_pos {
            let budget_margin = p.rung_base_margin_usdt * p.rung_budget_multiple;
            if budget_margin > 0.0 {
                let filled = ((pos.margin / budget_margin).round() as usize)
                    .clamp(1, p.rung_count.max(1));
                let next_rung = filled + 1;
                if next_rung <= p.rung_count {
                    if let Some(d) = BandV1Policy.evaluate_add(
                        pos.side,
                        next_rung,
                        &f,
                        &s,
                        &ctx,
                        p,
                    ) {
                        let paused = vol_spike && primary_dir != Some(pos.side);
                        entries.push(diag_entry(
                            &d,
                            sym.leverage,
                            p.levels_per_rung,
                            "add",
                            Some(next_rung),
                            paused,
                        ));
                    }
                }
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
            "trend_er": s.trend_er,
            "gradient_active": s.gradient_active,
            "swing_hi": s.swing_hi,
            "swing_lo": s.swing_lo,
            "containment": s.containment,
            "trend_strength": s.trend_strength,
            "touches_lo": s.touches_lo,
            "touches_hi": s.touches_hi,
            // 1h/4h 各自周期的摆动轨道（Donchian 高低点），供报告分面板绘制。
            "track_1h_lo": swing_1h.map(|v| v.0),
            "track_1h_hi": swing_1h.map(|v| v.1),
            "track_4h_lo": swing_4h.map(|v| v.0),
            "track_4h_hi": swing_4h.map(|v| v.1),
            "atr_1h": atr_1h,
            "atr_4h": atr_4h,
            "vol_scale": vol_scale,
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

/// 重力节点 buff 计算。
///
/// 逻辑（按用户需求简化）：
/// 1. 时间窗口：分钟 30-44 → zone-30（buff × 1.5），分钟 45-59 → zone-45（buff × 2.0）
/// 2. 触发条件：当前价格突破了**上两根已收盘 15m K 线**的区间上下沿
/// 3. 生命周期：持续到当前 15m K 线收盘（时间桶自动管理，无需 Python 持久化）
/// 4. 次数上限：由 Aggregator 在同一 tick 内最多 2 笔入场叠 buff
/// 重力 buff 结果（含生效时间窗口）。
/// buff=1.0 表示无 buff，start_ms/end_ms 全 0。
#[derive(Debug, Clone, Default)]
pub struct GravityBuff {
    pub buff: f64,
    pub start_ms: i64,  // 生效开始时间（分钟 30 或 45）
    pub end_ms: i64,    // 生效结束时间（当前 15m K 线收盘时刻）
    pub breakout_dir: &'static str,  // "up" / "down" / "none"
    pub range_high: f64,  // 上两根 15m K 线最高价（突破基准）
    pub range_low: f64,   // 上两根 15m K 线最低价（突破基准）
}

/// 为单个币种计算重力 buff（当前价格突破上两根已收盘 15m K 线区间则返回 buff > 1）。
pub fn calc_gravity_buff_for(
    candles: &[crate::types::Candle],
    now: i64,
) -> GravityBuff {
    let minute_in_hour = (now / 60_000) % 60;
    let default = GravityBuff::default();

    if !(30..60).contains(&minute_in_hour) {
        return default;
    }
    let buff = if minute_in_hour >= 45 { 2.0 } else { 1.5 };

    if candles.len() < 31 {
        return default;
    }
    let last_two_15m = &candles[candles.len().saturating_sub(30)..];
    let high_max = last_two_15m.iter().map(|c| c.high).fold(f64::NEG_INFINITY, f64::max);
    let low_min = last_two_15m.iter().map(|c| c.low).fold(f64::INFINITY, f64::min);
    let cur = candles.last().map(|c| c.close).unwrap_or(0.0);

    let dir: &'static str;
    if cur > high_max {
        dir = "up";
    } else if cur < low_min {
        dir = "down";
    } else {
        return default;
    }

    let minute_start = if minute_in_hour >= 45 { 45 } else { 30 };
    let start_ms = (now / 3_600_000) * 3_600_000 + minute_start * 60_000;
    let next_15m_boundary = ((now / 900_000) + 1) * 900_000;
    let end_ms = next_15m_boundary.min((now / 3_600_000) * 3_600_000 + 60 * 60_000);

    GravityBuff { buff, start_ms, end_ms, breakout_dir: dir, range_high: high_max, range_low: low_min }
}

/// 全局重力 buff（只要任意一个币种触发，就返回 buff > 1）。
pub fn calc_gravity_buff(snapshot: &StateSnapshot) -> GravityBuff {
    let now = snapshot.timestamp_ms;
    let mut result = GravityBuff::default();

    for candles in snapshot.candles.values() {
        let gb = calc_gravity_buff_for(candles, now);
        if gb.buff > result.buff {
            result = gb;
        }
    }
    result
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
                max_lever: 100.0,
                mmr_tiers: vec![],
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
            strategy_positions: vec![],
            open_orders: vec![],
            candles: std::collections::HashMap::from([("BTC-USDT-SWAP".to_string(), candles)]),
            instruments,
            params: crate::types::StrategySet {
                symbols: vec![SymbolStrategy {
                    symbol: "BTC-USDT-SWAP".to_string(),
                    group: "majors".to_string(),
                    leverage: 10.0,
                    resistance_band: Some(p),
                    btp1: None,
                    btp2: None,
                }],
            },
            recent_fills: vec![],
            engine_start_ms: 0,
            pos_mode: None,
            band_state: Default::default(),
            btp1_state: Default::default(),
            source_stats: Default::default(),
        }
    }

    #[test]
    fn passed_tp_level_is_refilled_from_far_level() {
        let mut s = snapshot(true);
        s.positions.push(crate::types::Position {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            size: 0.5,
            entry_price: 96.0,
            opened_ms: 0,
            leverage: 0.0,
        });
        if let Some(rows) = s.candles.get_mut("BTC-USDT-SWAP") {
            if let Some(last) = rows.last_mut() {
                last.close = 97.5;
                last.low = 97.0;
                last.high = 98.0;
            }
        }
        let tick = s
            .instruments
            .get("BTC-USDT-SWAP")
            .unwrap()
            .tick_sz;
        let intents = calc_orders(&s).unwrap();
        let tps: Vec<_> = intents
            .iter()
            .filter(|i| i.action == "place" && i.reduce_only && i.reason.starts_with("band_tp"))
            .collect();
        // 越过的档位只补最近一档，不会把整条梯度都堆到现价附近。
        assert!(!tps.is_empty());
        for t in &tps {
            assert!(t.price > 97.5);
        }
        assert!(tps
            .iter()
            .any(|t| t.price <= 97.5 + tick * 2.0 + 1e-9));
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
            leverage: 0.0,
        });
        if let Some(rows) = s.candles.get_mut("BTC-USDT-SWAP") {
            if let Some(last) = rows.last_mut() {
                last.close = 97.5;
                last.low = 97.0;
                last.high = 98.0;
            }
        }
        let intents = calc_orders(&s).unwrap();
        assert!(intents.iter().any(|i| i.reduce_only
            && i.order_type == "limit"
            && i.reason.starts_with("band_tp")));
        assert!(intents
            .iter()
            .all(|i| !i.reason.starts_with("band_entry_")));
    }

    #[test]
    fn time_stall_closes_position_when_profit_not_at_peak() {
        let mut s = snapshot(true);
        // 建仓 10 分钟后已持仓 50 分钟；现价低于建仓以来最高价，浮盈未创新高。
        s.timestamp_ms = 3_600_000;
        s.positions.push(crate::types::Position {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            size: 0.5,
            entry_price: 96.0,
            opened_ms: 600_000,
            leverage: 0.0,        });
        let intents = calc_orders(&s).unwrap();
        assert!(intents.iter().any(|i| i.reduce_only
            && i.order_type == "market"
            && i.reason == "band_time_stall_close"
            && (i.size - 0.5).abs() < 1e-9));
        // 超时平仓接管后不再挂阶梯止盈。
        assert!(!intents.iter().any(|i| i.reason.starts_with("band_tp")));
    }

    // ---- 双向持仓状态管理（dual_position_logic）----

    use crate::management::PositionView;
    use crate::risk::RiskContext;

    fn pv(side: Side, size: f64, entry: f64) -> PositionView {
        PositionView {
            side,
            size,
            entry,
            margin: 10.0,
            opened_ms: 0,
        }
    }

    fn dual_risk() -> RiskContext {
        RiskContext {
            leverage: 10.0,
            remaining_symbol_margin_usdt: 100.0,
            remaining_gross_margin_usdt: 100.0,
            remaining_available_usdt: 100.0,
            max_level_notional_usdt: 150.0,
        }
    }

    fn resting_order(side: Side, price: f64, reason: &str) -> crate::types::OpenOrder {
        crate::types::OpenOrder {
            symbol: "BTC-USDT-SWAP".to_string(),
            side,
            price,
            size: 2.0,
            reduce_only: true,
            reason: reason.to_string(),
            ts_ms: 0,
        }
    }

    #[test]
    fn dual_both_win_parks_center_tp_below_mark() {
        // mark=98 < center=100：只挂平多单（sell@100）；平空单已穿越现价，不可挂。
        let s = snapshot(true);
        let p = params();
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 105.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, true, false, 98.0, 100.0,
            &[c(0, 99.0), c(60_000, 98.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        let tps: Vec<_> = out
            .iter()
            .filter(|i| i.reason == "band_lock_tp_center")
            .collect();
        assert_eq!(tps.len(), 1);
        assert_eq!(tps[0].side, Side::Long);
        assert!((tps[0].price - 100.0).abs() < 1e-9);
        assert!(tps[0].reduce_only && tps[0].order_type == "limit");
    }

    #[test]
    fn dual_both_win_parks_center_tp_above_mark() {
        // mark=102 > center=100：只挂平空单（buy@100）。
        let s = snapshot(true);
        let p = params();
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 105.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, true, false, 102.0, 100.0,
            &[c(0, 101.0), c(60_000, 102.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        let tps: Vec<_> = out
            .iter()
            .filter(|i| i.reason == "band_lock_tp_center")
            .collect();
        assert_eq!(tps.len(), 1);
        assert_eq!(tps[0].side, Side::Short);
        assert!((tps[0].price - 100.0).abs() < 1e-9);
    }

    #[test]
    fn dual_both_win_does_not_stack_center_tp() {
        let mut s = snapshot(true);
        s.open_orders
            .push(resting_order(Side::Long, 100.0, "band_lock_tp_center"));
        let p = params();
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 105.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, true, false, 98.0, 100.0,
            &[c(0, 99.0), c(60_000, 98.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn dual_leaving_both_win_cancels_leftover_center_tp() {
        let mut s = snapshot(true);
        s.open_orders
            .push(resting_order(Side::Long, 100.0, "band_lock_tp_center"));
        let p = params();
        // 一盈一亏（多 95 赢 / 空 105 亏），收盘无穿轨 → 只撤残留滚盈单，不产生新委托。
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 105.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, false, false, 96.0, 100.0,
            &[c(0, 96.0), c(60_000, 96.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        assert!(out
            .iter()
            .any(|i| i.action == "cancel" && i.reason == "band_lock_tp_cancel"));
        assert!(!out.iter().any(|i| i.action == "place"));
    }

    #[test]
    fn dual_both_lose_only_cancels_center_tp() {
        let mut s = snapshot(true);
        s.open_orders
            .push(resting_order(Side::Long, 100.0, "band_lock_tp_center"));
        let p = params();
        // 双亏：不新增动作。
        let long = pv(Side::Long, 2.0, 105.0);
        let short = pv(Side::Short, 2.0, 95.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, false, true, 98.0, 100.0,
            &[c(0, 98.0), c(60_000, 98.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        assert!(out.iter().any(|i| i.action == "cancel"));
        assert!(!out.iter().any(|i| i.action == "place"));
    }

    #[test]
    fn dual_owol_cross_up_adds_long_reduces_short() {
        let s = snapshot(true);
        let p = params();
        // 收盘 99 -> 101 上穿中轨 100：加多（半档市价）+ 减空（整侧被动限价）。
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 99.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, false, false, 101.0, 100.0,
            &[c(0, 99.0), c(60_000, 101.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        let adds: Vec<_> = out
            .iter()
            .filter(|i| i.reason == "band_owol_add_long")
            .collect();
        assert_eq!(adds.len(), 1);
        assert_eq!(adds[0].order_type, "market");
        assert!(adds[0].size > 0.0 && !adds[0].reduce_only);
        let reduces: Vec<_> = out
            .iter()
            .filter(|i| i.reason == "band_owol_reduce")
            .collect();
        assert_eq!(reduces.len(), 1);
        assert_eq!(reduces[0].side, Side::Short);
        assert!((reduces[0].size - 2.0).abs() < 1e-9);
        assert!(reduces[0].price < 101.0, "平空被动价应低于现价");
        // 半档预算已从风险余量中扣减。
        assert!(risk.remaining_symbol_margin_usdt < 100.0);
    }

    #[test]
    fn dual_owol_requires_fresh_cross() {
        let s = snapshot(true);
        let p = params();
        // 收盘未穿轨：不触发加减仓。
        let long = pv(Side::Long, 2.0, 95.0);
        let short = pv(Side::Short, 2.0, 99.0);
        let mut risk = dual_risk();
        let mut out = Vec::new();
        dual_position_logic(
            &s, "BTC-USDT-SWAP", &long, &short, false, false, 101.0, 100.0,
            &[c(0, 101.0), c(60_000, 101.0)], 10.0, &p, 0.1, 0.01, 0.01,
            &mut risk, &mut out,
        );
        assert!(out.is_empty());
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
            leverage: 0.0,
        });
        if let Some(rows) = s.candles.get_mut("BTC-USDT-SWAP") {
            if let Some(last) = rows.last_mut() {
                last.close = 97.5;
                last.low = 97.0;
                last.high = 98.0;
            }
        }
        let first = calc_orders(&s).unwrap();
        let tps: Vec<_> = first
            .iter()
            .filter(|i| i.reduce_only && i.reason.starts_with("band_tp"))
            .cloned()
            .collect();
        assert!(!tps.is_empty());
        for t in &tps {
            s.open_orders.push(crate::types::OpenOrder {
                symbol: "BTC-USDT-SWAP".to_string(),
                side: t.side,
                price: t.price,
                size: t.size,
                reduce_only: true,
                reason: t.reason.clone(),
                ts_ms: s.timestamp_ms,
            });
        }
        let second = calc_orders(&s).unwrap();
        assert!(!second
            .iter()
            .any(|i| i.action == "place" && i.reason.starts_with("band_tp")));
    }

    #[test]
    fn stale_tp_is_cancelled_and_requoted() {
        let mut s = snapshot(true);
        s.positions.push(crate::types::Position {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: Side::Long,
            size: 0.5,
            entry_price: 96.0,
            opened_ms: 0,
            leverage: 0.0,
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
            .find(|i| i.reason.starts_with("band_tp"))
            .expect("take profit");
        // 旧单价格偏离目标，且已挂满 60s → 应撤旧挂新。
        s.open_orders.push(crate::types::OpenOrder {
            symbol: "BTC-USDT-SWAP".to_string(),
            side: tp.side,
            price: tp.price + 5.0,
            size: tp.size,
            reduce_only: true,
            reason: "band_tp_l1".to_string(),
            ts_ms: s.timestamp_ms - 60_000,
        });
        let second = calc_orders(&s).unwrap();
        assert!(second
            .iter()
            .any(|i| i.action == "cancel" && i.reason == "band_tp_requote"));
        assert!(second
            .iter()
            .any(|i| i.action == "place" && i.reason.starts_with("band_tp")));
    }

    #[test]
    fn invalid_structure_cancels_band_entries() {
        let mut s = snapshot(true);
        if let Some(p) = s.params.symbols[0].resistance_band.as_mut() {
            p.extreme_lookback_bars = 10_000; // 窗口超过数据长度 → 结构失效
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
