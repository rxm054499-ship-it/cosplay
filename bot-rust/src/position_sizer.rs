//! 仓位计算器：凯利公式 / 固定比例 → Signal → OrderIntent。
//!
//! 设计：PositionSizer 是 trait，可插不同策略：
//! - KellySizer：贝叶斯独立联合胜率 → 凯利 f*
//! - FixedFracSizer：固定保证金比例（兜底）

use crate::signal_aggregator::AggregatedSignals;
use crate::types::{InstrumentSpec, OrderIntent, Side, Signal, StateSnapshot};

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
        let available = snapshot.available_usdt.unwrap_or(snapshot.balance_usdt);
        let margin = if self.fixed_margin_usdt > 0.0 {
            self.fixed_margin_usdt
        } else {
            available * self.margin_frac
        };
        self._make(signal, snapshot, spec, margin)
    }
}

// 凯利公式核心
fn kelly_f(p: f64, b: f64, fraction: f64, cap: f64) -> f64 {
    let p = p.clamp(0.0, 1.0);
    let b = b.max(1.0);
    let q = 1.0 - p;
    let f_star = (p * b - q) / b;
    if f_star <= 0.0 {
        return 0.0;
    }
    (f_star * fraction).min(cap)
}

/// 贝叶斯独立联合胜率：p_joint = p₁×p₂ / (p₁×p₂ + (1−p₁)(1−p₂))
///
/// 推广到 n 个独立信号：把 p_list 里的 p 全部代入。
pub fn bayes_joint_win_rate(ps: &[f64]) -> f64 {
    if ps.is_empty() {
        return 0.0;
    }
    let num: f64 = ps.iter().product();
    let den: f64 = ps.iter().map(|p| 1.0 - p).product();
    if num + den <= 0.0 {
        return 0.0;
    }
    num / (num + den)
}

/// 凯利公式仓位计算器（贝叶斯联合）。
#[derive(Debug, Clone)]
pub struct KellySizer {
    /// 各 source 单独胜率（source → win_rate）。
    pub win_rates: std::collections::HashMap<String, f64>,
    /// 各 source 单独盈亏比。
    pub payoff_ratios: std::collections::HashMap<String, f64>,
    /// 默认值（某个 source 没有历史统计时用）。
    pub default_win_rate: f64,
    pub default_payoff_ratio: f64,
    /// 凯利系数乘数（默认 0.5 半凯利）。
    pub fraction: f64,
    /// 凯利上限（单笔保证金占权益的上限，默认 0.05 = 5%）。
    pub cap: f64,
    pub leverage_min: f64,
    pub leverage_max: f64,
}

impl Default for KellySizer {
    fn default() -> Self {
        let mut wr = std::collections::HashMap::new();
        wr.insert("btp1".into(), 0.48);
        wr.insert("btp2".into(), 0.52);
        wr.insert("resistance".into(), 0.50);

        let mut pr = std::collections::HashMap::new();
        pr.insert("btp1".into(), 1.8);
        pr.insert("btp2".into(), 2.2);
        pr.insert("resistance".into(), 2.0);

        Self {
            win_rates: wr,
            payoff_ratios: pr,
            default_win_rate: 0.48,
            default_payoff_ratio: 1.8,
            fraction: 0.5,
            cap: 0.05, // 单笔保证金上限 5% 权益
            leverage_min: 1.0,
            leverage_max: 125.0,
        }
    }
}

impl KellySizer {
    /// 从 snapshot.source_stats 里加载历史胜率和盈亏比（Python 层累计后塞进来的）。
    /// 样本数 < 20 的 source 保持默认值不动。
    pub fn load_from_snapshot(&mut self, snapshot: &crate::types::StateSnapshot) {
        for (key, (wr, pr, samples)) in &snapshot.source_stats {
            if *samples >= 20 {
                self.win_rates.insert(key.clone(), *wr);
                self.payoff_ratios.insert(key.clone(), *pr);
            }
        }
    }

    /// 取一个 source 的胜率（没统计就用默认）。
    pub fn win_rate_for(&self, source: &str) -> f64 {
        self.win_rates
            .get(source)
            .copied()
            .unwrap_or(self.default_win_rate)
    }
    pub fn payoff_for(&self, source: &str) -> f64 {
        self.payoff_ratios
            .get(source)
            .copied()
            .unwrap_or(self.default_payoff_ratio)
    }

    /// 给定一组 source，算联合凯利 f*。
    ///
    /// 如果只有一个 source → 用单独胜率和盈亏比
    /// 如果多个 source → 贝叶斯联合胜率，盈亏比取算术平均（简化）
    pub fn kelly_for_sources(&self, sources: &[String]) -> f64 {
        if sources.is_empty() {
            return 0.0;
        }
        let p_list: Vec<f64> = sources.iter().map(|s| self.win_rate_for(s)).collect();
        let p_joint = if sources.len() == 1 {
            p_list[0]
        } else {
            bayes_joint_win_rate(&p_list)
        };
        let b_avg: f64 = sources.iter().map(|s| self.payoff_for(s)).sum::<f64>() / sources.len() as f64;
        kelly_f(p_joint, b_avg, self.fraction, self.cap)
    }
}

impl PositionSizer for KellySizer {
    fn size(
        &self,
        signal: &Signal,
        snapshot: &StateSnapshot,
        spec: &InstrumentSpec,
    ) -> Option<SizedIntent> {
        let sources = vec![signal.source.clone()];
        let f = self.kelly_for_sources(&sources);
        if f <= 0.0 {
            return None;
        }
        let frac = f * signal.stack_weight;
        let base = FixedFracSizer {
            margin_frac: frac,
            fixed_margin_usdt: 0.0,  // Kelly 用比例模式
            leverage: 0.0,           // Kelly 让 _make 按止损反推
            leverage_min: self.leverage_min,
            leverage_max: self.leverage_max,
        };
        base.size(signal, snapshot, spec)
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

        // size = (margin × leverage) / entry_price，合约规格取整
        let notional = margin * leverage;
        let raw_size = notional / entry_price;
        let lot = spec.lot_sz.max(1e-8);
        let ct_val = spec.ct_val.max(1e-8);
        // 按 OKX sz 参数（张数）取整：张数 = size × ct_val / lot
        let raw_contracts = raw_size * ct_val / lot;
        let contracts = if raw_contracts >= 1.0 { raw_contracts.floor() } else { 1.0 };
        let size = (contracts * lot) / ct_val;
        if size <= 0.0 {
            return None;
        }

        let entry = OrderIntent {
            symbol: signal.symbol.clone(),
            side: signal.side,
            action: "place".into(),
            order_type: "limit".into(),
            price: entry_price,
            size,
            reduce_only: false,
            reason: signal.reason.clone(),
            leverage,
            signals: vec![signal.source.clone()],
        };

        let sl = signal.stop_loss.map(|sl_price| {
            let sl_side = match signal.side {
                Side::Long => Side::Short,
                Side::Short => Side::Long,
            };
            OrderIntent {
                symbol: signal.symbol.clone(),
                side: sl_side,
                action: "place".into(),
                order_type: "trigger".into(),
                price: sl_price,
                size,
                reduce_only: true,
                reason: format!("{}_sl", signal.source),
                leverage,
                signals: vec![],
            }
        });

        let tp = signal.take_profit.map(|tp_price| {
            let tp_side = match signal.side {
                Side::Long => Side::Short,
                Side::Short => Side::Long,
            };
            OrderIntent {
                symbol: signal.symbol.clone(),
                side: tp_side,
                action: "place".into(),
                order_type: "trigger".into(),
                price: tp_price,
                size,
                reduce_only: true,
                reason: format!("{}_tp", signal.source),
                leverage,
                signals: vec![],
            }
        });

        Some(SizedIntent { entry, sl, tp, hedge: None })
    }
}

/// 统一流水线：AggregatedSignals → Vec<OrderIntent>。
pub fn build_intents(
    aggregated: AggregatedSignals,
    sizer: &dyn PositionSizer,
    snapshot: &StateSnapshot,
    instruments: &std::collections::HashMap<String, InstrumentSpec>,
) -> Vec<OrderIntent> {
    let mut out: Vec<OrderIntent> = Vec::new();
    for sig in aggregated.entries {
        let Some(spec) = instruments.get(&sig.symbol) else { continue; };
        let Some(sized) = sizer.size(&sig, snapshot, spec) else { continue; };
        out.push(sized.entry);
        if let Some(sl) = sized.sl { out.push(sl); }
        if let Some(tp) = sized.tp { out.push(tp); }
        if let Some(h) = sized.hedge { out.push(h); }
    }
    out
}

// ===== 测试：贝叶斯联合胜率 =====
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bayes_single_unchanged() {
        assert!((bayes_joint_win_rate(&[0.5]) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn bayes_two_independent() {
        // p1=0.5, p2=0.5 → 0.25 / (0.25 + 0.25) = 0.5
        let j = bayes_joint_win_rate(&[0.5, 0.5]);
        assert!((j - 0.5).abs() < 1e-9);

        // p1=0.6, p2=0.5 → 0.3 / (0.3 + 0.4×0.5) = 0.3 / 0.5 = 0.6
        let j = bayes_joint_win_rate(&[0.6, 0.5]);
        assert!((j - 0.6).abs() < 1e-9);
    }

    #[test]
    fn bayes_three_independent() {
        // 0.5, 0.5, 0.5 → 0.125 / (0.125 + 0.125) = 0.5
        let j = bayes_joint_win_rate(&[0.5, 0.5, 0.5]);
        assert!((j - 0.5).abs() < 1e-9);
    }

    #[test]
    fn kelly_no_upper_cap() {
        let f = kelly_f(0.7, 3.0, 1.0, 1.0); // cap=1.0 即无上限
        assert!(f > 0.0); // 凯利公式正常返回，没有被截断
    }
}
