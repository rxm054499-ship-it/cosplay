//! Management 层：持仓后的生命周期（软减仓、锁仓、解套、退出）。
//!
//! 本层只产出动作，不直接拼订单；orchestrator 负责把动作转成 OrderIntent。

use crate::features::FeatureSet;
use crate::structure::MarketStructure;
use crate::types::{BandRuntimeState, ResistanceBandParams, Side};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PositionView {
    pub side: Side,
    pub size: f64,
    pub entry: f64,
    pub margin: f64,
    pub opened_ms: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ManagementAction {
    SoftReduce { fraction: f64 },
    CancelEntries,
}

pub struct ManagementInput<'a> {
    pub primary: &'a PositionView,
    pub state: &'a BandRuntimeState,
    pub features: &'a FeatureSet,
    pub structure: &'a MarketStructure,
    pub params: &'a ResistanceBandParams,
    pub mark: f64,
    pub leverage: f64,
}

/// trend_mode：突破切轨后的顺势仓不再软减仓。
pub fn manage(input: &ManagementInput<'_>, trend_mode: bool) -> Vec<ManagementAction> {
    let p = input.params;
    let roe = position_roe(input.primary.side, input.primary.entry, input.mark, input.leverage);

    if !trend_mode && !input.state.soft_reduce_done && roe <= -p.soft_reduce_roe {
        return vec![
            ManagementAction::CancelEntries,
            ManagementAction::SoftReduce {
                fraction: p.soft_reduce_frac.clamp(0.0, 1.0),
            },
        ];
    }

    Vec::new()
}

fn position_roe(side: Side, entry: f64, mark: f64, leverage: f64) -> f64 {
    if entry <= 0.0 || !leverage.is_finite() {
        return 0.0;
    }
    let move_pct = match side {
        Side::Long => (mark - entry) / entry,
        Side::Short => (entry - mark) / entry,
    };
    move_pct * leverage * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tests_support::params;

    fn features() -> FeatureSet {
        FeatureSet {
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
            range_1m_pct: 0.0,
            vol_ratio: 1.0,
            vwap: 100.0,
            obv_slope: -0.2,
            sigma_upper_shadow: 0.2,
            sigma_lower_shadow: 0.2,
            sigma_body: 0.1,
        }
    }

    fn structure() -> MarketStructure {
        MarketStructure {
            center: 100.0,
            width: 2.0,
            w_up: 2.0,
            w_down: 2.0,
            lo: 98.0,
            hi: 102.0,
            extreme_lo: 97.8,
            extreme_hi: 102.2,
            extreme_lo_valid: true,
            extreme_hi_valid: true,
            center_next: 100.0,
            hi_next: 102.0,
            lo_next: 98.0,
            forecast_confidence: 0.0,
            forecast_active: false,
            trend_strength: 1.0,
            trend_er: 0.0,
            gradient_active: false,
            swing_hi: 103.0,
            swing_lo: 97.0,
            containment: 0.8,
            touches_lo: 3,
            touches_hi: 3,
            valid: true,
            invalid_reason: None,
        }
    }

    fn primary() -> PositionView {
        PositionView {
            side: Side::Long,
            size: 1.0,
            entry: 100.0,
            margin: 10.0,
            opened_ms: 0,
        }
    }

    fn state() -> BandRuntimeState {
        BandRuntimeState {
            cycle_id: "c1".into(),
            lock_used: false,
            soft_reduce_done: true,
            lock_started_ms: 0,
            unlock_stage: 0,
        }
    }

    fn input<'a>(
        p: &'a ResistanceBandParams,
        f: &'a FeatureSet,
        s: &'a MarketStructure,
        pos: &'a PositionView,
        st: &'a BandRuntimeState,
    ) -> ManagementInput<'a> {
        ManagementInput {
            primary: pos,
            state: st,
            features: f,
            structure: s,
            params: p,
            mark: 97.5,
            leverage: 10.0,
        }
    }

    #[test]
    fn soft_reduce_runs_once() {
        let mut p = params();
        p.hard_stop_roe = 40.0;
        let f = features();
        let s = structure();
        let pos = PositionView {
            entry: 100.0,
            ..primary()
        };
        let mut st = state();
        st.soft_reduce_done = false;
        let actions = manage(&input(&p, &f, &s, &pos, &st), false);
        assert!(actions
            .iter()
            .any(|a| matches!(a, ManagementAction::SoftReduce { .. })));
    }

    #[test]
    fn trend_mode_skips_soft_reduce() {
        let mut p = params();
        p.hard_stop_roe = 40.0;
        let f = features();
        let s = structure();
        let pos = primary();
        let mut st = state();
        st.soft_reduce_done = false;
        let actions = manage(&input(&p, &f, &s, &pos, &st), true);
        assert!(!actions
            .iter()
            .any(|a| matches!(a, ManagementAction::SoftReduce { .. })));
    }

    #[test]
    fn breakdown_never_full_closes() {
        let p = params();
        let f = features();
        let mut s = structure();
        s.valid = false;
        let pos = primary();
        let st = state(); // soft_reduce_done = true
        let actions = manage(&input(&p, &f, &s, &pos, &st), false);
        // 不再有任何全平/止损退出：结构失效也只抗单。
        assert!(actions.is_empty());
    }
}
