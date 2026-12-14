//! 仓位计算器：Signal → OrderIntent。
//!
//! 凯利联合胜率只在信号层做「仓位增幅」（见 `signal/kelly.rs`，写进 `Signal.stack_weight`），
//! 本模块只负责把增幅后的保证金换算成张数与杠杆，不再重复实现凯利公式。

use crate::types::{InstrumentSpec, OrderIntent, Signal, StateSnapshot};

pub trait PositionSizer {
    fn size(
        &self,
        signal: &Signal,
        snapshot: &StateSnapshot,
        spec: &InstrumentSpec,
    ) -> Option<SizedIntent>;
}

/// 一笔 Signal 算出来的完整挂单组合（入场 + SL + TP + 对冲）。
#[derive(Debug, Clone)]
pub struct SizedIntent {
    pub entry: OrderIntent,
    pub sl: Option<OrderIntent>,
    pub tp: Option<OrderIntent>,
    pub hedge: Option<OrderIntent>,
}

/// 固定比例/固定金额仓位计算器。
/// - fixed_margin_usdt > 0 → 固定金额（X USDT 保证金）
/// - 否则 → available * margin_frac（固定比例）
#[derive(Debug, Clone)]
pub struct FixedFracSizer {
    pub margin_frac: f64,
    pub fixed_margin_usdt: f64,
    pub leverage: f64,
    pub leverage_min: f64,
    pub leverage_max: f64,
}

impl Default for FixedFracSizer {
    fn default() -> Self {
        Self {
            margin_frac: 0.01,
            fixed_margin_usdt: 100.0,
            leverage: 100.0,
            leverage_min: 1.0,
            leverage_max: 125.0,
        }
    }
}

impl PositionSizer for FixedFracSizer {
    fn size(
        &self,
        signal: &Signal,
        snapshot: &StateSnapshot,
        spec: &InstrumentSpec,
    ) -> Option<SizedIntent> {
        let available = snapshot.available_usdt.unwrap_or(snapshot.balance_usdt).max(0.0);
        let base = if self.fixed_margin_usdt > 0.0 {
            self.fixed_margin_usdt
        } else {
            available * self.margin_frac
        };
        // `stack_weight` 是信号层给的仓位增幅（重力 buff × 多信号联合凯利）；
        // 只放大不缩小，且不超过当前可用权益。
        let margin = (base * signal.stack_weight.max(1.0)).min(available);
        if margin <= 0.0 {
            return None;
        }
        self._make(signal, snapshot, spec, margin)
    }
}

impl FixedFracSizer {
    fn _make(
        &self,
        signal: &Signal,
        _snapshot: &StateSnapshot,
        spec: &InstrumentSpec,
        margin: f64,
    ) -> Option<SizedIntent> {
        let entry_price = signal.entry_price?;
        if margin <= 0.0 {
            return None;
        }

        // 杠杆：优先用固定 leverage 字段，否则按止损距离反推
        let leverage = if self.leverage > 1.0 {
            self.leverage.min(self.leverage_max).max(self.leverage_min).floor()
        } else {
            match signal.stop_loss {
                Some(sl) => {
                    let sl_distance = (entry_price - sl).abs();
                    if sl_distance <= 0.0 {
                        self.leverage_min
                    } else {
                        let max_lev_by_risk = margin / sl_distance;
                        (max_lev_by_risk * 0.5)
                            .min(self.leverage_max)
                            .max(self.leverage_min)
                            .floor()
                    }
                }
                None => self.leverage_min,
            }
        };

        // 名义价值 → 基础币数量 → OKX 张数（sz 单位 = 张，lot_sz 是张数步长）。
        let notional = margin * leverage;
        let raw_size = notional / entry_price;
        let ct_val = spec.ct_val.max(1e-8);
        let lot = spec.lot_sz.max(1e-8);
        let min_contracts = spec.min_sz.max(lot);
        let raw_contracts = raw_size / ct_val;
        let mut contracts = (raw_contracts / lot).floor() * lot;
        if contracts < min_contracts {
            contracts = min_contracts;
        }
        // OrderIntent.size 是基础币数量（执行层再换算成张数）。
        let size = contracts * ct_val;
        if size <= 0.0 {
            return None;
        }

        // 入场挂单方向：
        // - BTP1 breakout entry = "trigger"（Z 单：多单挂现价上方等涨 hi≥px；空单挂下方等跌 lo≤px）
        //   entry_price 来自 runbox 边界，等突破触发。
        // - 其余信号（回踩、预测、触碰）= "limit"（RB 单：多等价格回踩 lo≤px；空等反弹 hi≥px）
        let is_btp1_breakout = signal.source == "btp1"
            && (signal.reason.starts_with("btp1_breakout_fib618_")
                || signal.reason.starts_with("btp1_breakout_fib382_"));
        let order_type = if is_btp1_breakout { "trigger" } else { "limit" };

        let entry = OrderIntent {
            symbol: signal.symbol.clone(),
            side: signal.side,
            action: "place".into(),
            order_type: order_type.into(),
            price: entry_price,
            size,
            reduce_only: false,
            reason: signal.reason.clone(),
            leverage,
            signals: vec![signal.source.clone()],
        };

        // reduce_only 意图的 side 表示「被减仓的持仓方向」（executor 再换算成 buy/sell）：
        // 平多必须填 Long、平空必须填 Short，与 BTP1 的止损/止盈同一口径。
        // 止损/止盈由策略自己给（strategy/*/exit.rs），sizer 只负责数量与杠杆。
        let (sl, tp) = crate::strategy::initial_exit_orders(signal, size, leverage);

        Some(SizedIntent { entry, sl, tp, hedge: None })
    }
}

// ===== 测试：stack_weight 增幅 =====
#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Side, StateSnapshot};

    fn signal(stack_weight: f64) -> Signal {
        Signal {
            symbol: "BTC".into(),
            side: Side::Long,
            entry_price: Some(100.0),
            stop_loss: None,
            take_profit: None,
            confidence: 0.7,
            source: "btp1".into(),
            reason: "test".into(),
            ts_ms: 0,
            stack_weight,
        }
    }

    fn snapshot() -> StateSnapshot {
        StateSnapshot {
            timestamp_ms: 0,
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
            candles: Default::default(),
            instruments: Default::default(),
            params: crate::types::StrategySet { symbols: vec![] },
            recent_fills: vec![],
            engine_start_ms: 0,
            pos_mode: None,
            band_state: Default::default(),
            btp1_state: Default::default(),
            source_stats: Default::default(),
        }
    }

    fn spec() -> InstrumentSpec {
        InstrumentSpec {
            ct_val: 1.0,
            lot_sz: 1.0,
            min_sz: 1.0,
            tick_sz: 0.01,
            max_lever: 100.0,
            mmr_tiers: vec![],
        }
    }

    #[test]
    fn stack_weight_scales_fixed_margin() {
        let sizer = FixedFracSizer {
            margin_frac: 0.01,
            fixed_margin_usdt: 100.0,
            leverage: 10.0,
            leverage_min: 1.0,
            leverage_max: 10.0,
        };
        let plain = sizer.size(&signal(1.0), &snapshot(), &spec()).unwrap();
        let boosted = sizer.size(&signal(1.5), &snapshot(), &spec()).unwrap();
        // 100 USDT × 10x / 100 = 10 张；1.5 倍 → 15 张。
        assert!((plain.entry.size - 10.0).abs() < 1e-9);
        assert!((boosted.entry.size - 15.0).abs() < 1e-9);
    }

    #[test]
    fn margin_never_exceeds_available() {
        let sizer = FixedFracSizer {
            margin_frac: 0.01,
            fixed_margin_usdt: 900.0,
            leverage: 10.0,
            leverage_min: 1.0,
            leverage_max: 10.0,
        };
        let mut snap = snapshot();
        snap.available_usdt = Some(500.0);
        let sized = sizer.size(&signal(2.0), &snap, &spec()).unwrap();
        // 保证金被夹到 500 → 500×10/100 = 50 张。
        assert!((sized.entry.size - 50.0).abs() < 1e-9);
    }
}
