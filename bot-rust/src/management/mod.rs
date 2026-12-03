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
    OpenHedge {
        fraction: f64,
        offset_atr: f64,
        slice: usize,
    },
    CloseHedge {
        fraction: f64,
        stage: u8,
        reason: String,
    },
    CloseAll { reason: String },
    CancelEntries,
}

pub struct ManagementInput<'a> {
    pub pos_mode: Option<&'a str>,
    pub primary: &'a PositionView,
    pub hedge: Option<&'a PositionView>,
    pub state: &'a BandRuntimeState,
    pub features: &'a FeatureSet,
    pub structure: &'a MarketStructure,
    pub params: &'a ResistanceBandParams,
    pub mark: f64,
    pub now_ms: i64,
    pub leverage: f64,
}

/// trend_mode：突破切轨后的顺势仓不再软减仓 / 锁仓，只保留硬止损与结构失效退出。
pub fn manage(input: &ManagementInput<'_>, trend_mode: bool) -> Vec<ManagementAction> {
    let p = input.params;
    let f = input.features;
    let s = input.structure;
    let roe = position_roe(input.primary.side, input.primary.entry, input.mark, input.leverage);
    let z = if s.width > 0.0 {
        (input.mark - s.center) / s.width
    } else {
        f64::INFINITY
    };
    let breakdown = !s.valid || z.abs() > p.fail_z;

    if let Some(hedge) = input.hedge {
        if breakdown || roe <= -p.hard_stop_roe {
            return vec![ManagementAction::CloseAll {
                reason: "band_closeall_invalid".into(),
            }];
        }

        let held_ms = if hedge.opened_ms > 0 {
            input.now_ms.saturating_sub(hedge.opened_ms)
        } else {
            0
        };
        if p.lock_max_bars > 0
            && held_ms > p.lock_max_bars as i64 * 60_000
        {
            if input.state.unlock_stage >= 2 {
                return vec![ManagementAction::CloseAll {
                    reason: "band_lock_timeout".into(),
                }];
            }
            return vec![ManagementAction::CloseHedge {
                fraction: 0.5,
                stage: 2,
                reason: "band_lock_timeout".into(),
            }];
        }

        let near_center = (input.mark - s.center).abs() <= 0.25 * s.width;
        let momentum_ok = match input.primary.side {
            Side::Long => f.macd_hist.abs() < 0.3 * f.atr || f.kdj_k > f.kdj_d,
            Side::Short => f.macd_hist.abs() < 0.3 * f.atr || f.kdj_k < f.kdj_d,
        };
        let target = (input.primary.size
            * p.hedge_ratio.min(p.max_hedge_ratio).clamp(0.0, 1.0))
        .max(1e-12);
        let hedge_remaining = hedge.size / target;

        if input.state.unlock_stage >= 2 {
            // 已发出最后一批解锁；等交易所回显持仓，避免重复市价减仓。
            return Vec::new();
        }
        if roe >= 0.0 || (near_center && momentum_ok) {
            if input.state.unlock_stage == 0 {
                return vec![ManagementAction::CloseHedge {
                    fraction: p.unlock_1_frac.clamp(0.0, 1.0),
                    stage: 1,
                    reason: "band_unlock_1".into(),
                }];
            }
            if hedge_remaining <= 0.75 {
                return vec![ManagementAction::CloseHedge {
                    fraction: 1.0,
                    stage: 2,
                    reason: "band_unlock_2".into(),
                }];
            }
        }
        return Vec::new();
    }

    if breakdown || roe <= -p.hard_stop_roe {
        return vec![ManagementAction::CloseAll {
            reason: "band_closeall_invalid".into(),
        }];
    }

    if !trend_mode && !input.state.soft_reduce_done && roe <= -p.soft_reduce_roe {
        return vec![
            ManagementAction::CancelEntries,
            ManagementAction::SoftReduce {
                fraction: p.soft_reduce_frac.clamp(0.0, 1.0),
            },
        ];
    }

    let long_short = input.pos_mode == Some("long_short_mode");
    let adverse = match input.primary.side {
        Side::Long => {
            (f.macd_hist < 0.0 && f.macd_hist.abs() > 0.5 * f.atr) || f.slope_ema < -0.5
        }
        Side::Short => {
            (f.macd_hist > 0.0 && f.macd_hist.abs() > 0.5 * f.atr) || f.slope_ema > 0.5
        }
    };
    let expected_bps = (input.mark - s.center).abs() / input.mark.max(1e-9) * 10000.0;
    let cost_bps = p.lock_fee_bps + p.max_lock_slippage_bps + p.lock_funding_bps;
    let cost_ok = expected_bps >= cost_bps * p.lock_cost_multiple;

    if !trend_mode
        && long_short
        && !input.state.lock_used
        && roe <= -p.lock_trigger_roe
        && !breakdown
        && f.atr_rank >= 0.60
        && adverse
        && cost_ok
    {
        let total = p.hedge_ratio.min(p.max_hedge_ratio).clamp(0.0, 1.0);
        let mut out = vec![ManagementAction::CancelEntries];
        if total <= 0.0 {
            return out;
        }
        if p.lock_slices >= 2 {
            let first = (total * p.lock_slice_1_frac.clamp(0.0, 1.0)).clamp(0.0, total);
            let second = (total - first).max(0.0);
            out.push(ManagementAction::OpenHedge {
                fraction: first,
                offset_atr: 0.0,
                slice: 1,
            });
            if second > 0.0 {
                out.push(ManagementAction::OpenHedge {
                    fraction: second,
                    offset_atr: p.lock_add_atr,
                    slice: 2,
                });
            }
        } else {
            out.push(ManagementAction::OpenHedge {
                fraction: total,
                offset_atr: 0.0,
                slice: 1,
            });
        }
        return out;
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
            vol_ratio: 1.0,
            vwap: 100.0,
            obv_slope: -0.2,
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
        pos_mode: Option<&'a str>,
    ) -> ManagementInput<'a> {
        ManagementInput {
            pos_mode,
            primary: pos,
            hedge: None,
            state: st,
            features: f,
            structure: s,
            params: p,
            mark: 97.5,
            now_ms: 1_000_000,
            leverage: 10.0,
        }
    }

    #[test]
    fn net_mode_never_locks() {
        let p = params();
        let f = features();
        let s = structure();
        let pos = primary();
        let st = state();
        let actions = manage(&input(&p, &f, &s, &pos, &st, Some("net_mode")), false);
        assert!(!actions
            .iter()
            .any(|a| matches!(a, ManagementAction::OpenHedge { .. })));
    }

    #[test]
    fn long_short_mode_locks_in_two_slices() {
        let mut p = params();
        p.hard_stop_roe = 40.0;
        let f = features();
        let s = structure();
        let pos = primary();
        let st = state();
        let actions = manage(&input(&p, &f, &s, &pos, &st, Some("long_short_mode")), false);
        let hedges: Vec<_> = actions
            .iter()
            .filter_map(|a| match a {
                ManagementAction::OpenHedge { fraction, slice, .. } => Some((*fraction, *slice)),
                _ => None,
            })
            .collect();
        assert_eq!(hedges.len(), 2);
        assert!((hedges.iter().map(|(f, _)| *f).sum::<f64>() - 0.5).abs() < 1e-9);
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
        let actions = manage(&input(&p, &f, &s, &pos, &st, Some("long_short_mode")), false);
        assert!(actions
            .iter()
            .any(|a| matches!(a, ManagementAction::SoftReduce { .. })));
    }

    #[test]
    fn hedge_near_center_unlocks_first_half() {
        let mut p = params();
        p.hard_stop_roe = 40.0;
        let mut f = features();
        f.macd_hist = -0.1;
        f.kdj_k = 80.0;
        f.kdj_d = 70.0;
        let s = structure();
        let pos = primary();
        let hedge = PositionView {
            side: Side::Short,
            size: 0.5,
            entry: 96.0,
            margin: 4.8,
            opened_ms: 1,
        };
        let st = state();
        let input = ManagementInput {
            pos_mode: Some("long_short_mode"),
            primary: &pos,
            hedge: Some(&hedge),
            state: &st,
            features: &f,
            structure: &s,
            params: &p,
            mark: 100.2,
            now_ms: 1_000_000,
            leverage: 10.0,
        };
        let actions = manage(&input, false);
        assert!(actions.iter().any(|a| matches!(
            a,
            ManagementAction::CloseHedge { fraction, stage: 1, .. } if (*fraction - 0.5).abs() < 1e-9
        )));
    }

    #[test]
    fn trend_mode_skips_soft_reduce_and_hedge() {
        let mut p = params();
        p.hard_stop_roe = 40.0;
        let mut f = features();
        f.macd_hist = -0.1;
        let s = structure();
        let pos = primary();
        let mut st = state();
        st.soft_reduce_done = false;
        // 同时满足软减仓与锁仓条件。
        let actions = manage(&input(&p, &f, &s, &pos, &st, Some("long_short_mode")), true);
        assert!(!actions
            .iter()
            .any(|a| matches!(a, ManagementAction::SoftReduce { .. })));
        assert!(!actions
            .iter()
            .any(|a| matches!(a, ManagementAction::OpenHedge { .. })));
    }

    #[test]
    fn trend_mode_keeps_hard_stop_close_all() {
        let mut p = params();
        p.hard_stop_roe = 5.0;
        let f = features();
        let s = structure();
        let pos = primary();
        let st = state();
        let actions = manage(&input(&p, &f, &s, &pos, &st, Some("long_short_mode")), true);
        assert!(actions
            .iter()
            .any(|a| matches!(a, ManagementAction::CloseAll { .. })));
    }
}
