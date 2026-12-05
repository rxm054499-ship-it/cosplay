//! Management 层：持仓后的生命周期（亏损分档减仓）。
//!
//! 本层只产出动作，不直接拼订单；orchestrator 负责把动作转成 OrderIntent。

use crate::types::{ResistanceBandParams, Side};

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
    /// 亏损分档减仓：`tier` 为第几档（1~3），`fraction` 为剩余仓位的减仓比例。
    LossReduce { tier: u8, fraction: f64 },
    /// 盈利总阀门：`tier` 为第几档（1~3），`fraction` 为剩余仓位的平仓比例。
    ProfitTake { tier: u8, fraction: f64 },
}

pub struct ManagementInput<'a> {
    pub primary: &'a PositionView,
    pub params: &'a ResistanceBandParams,
    pub mark: f64,
    pub leverage: f64,
}

/// 每 tick 最多推进一档：目标档位高于已执行档位时，返回下一档减仓动作。
pub fn manage(input: &ManagementInput<'_>, stage: u8) -> Vec<ManagementAction> {
    let p = input.params;
    let roe = position_roe(input.primary.side, input.primary.entry, input.mark, input.leverage);
    let target = if roe <= -p.loss_reduce_roe_3.max(0.0) {
        3
    } else if roe <= -p.loss_reduce_roe_2.max(0.0) {
        2
    } else if roe <= -p.loss_reduce_roe_1.max(0.0) {
        1
    } else {
        0
    };
    if target > stage {
        return vec![ManagementAction::LossReduce {
            tier: stage + 1,
            fraction: p.loss_reduce_frac.clamp(0.0, 1.0),
        }];
    }
    Vec::new()
}

/// 盈利总阀门：ROE 达到阈值后全平剩余仓位（一次性）。
pub fn manage_profit(input: &ManagementInput<'_>, stage: u8) -> Vec<ManagementAction> {
    let roe = position_roe(input.primary.side, input.primary.entry, input.mark, input.leverage);
    if stage == 0 && roe >= input.params.profit_take_roe {
        return vec![ManagementAction::ProfitTake {
            tier: 1,
            fraction: 1.0,
        }];
    }
    Vec::new()
}

/// 保证金收益率（%）：价格不利变动 × 杠杆。
pub(crate) fn position_roe(side: Side, entry: f64, mark: f64, leverage: f64) -> f64 {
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

    fn primary(side: Side, entry: f64, mark: f64) -> PositionView {
        PositionView {
            side,
            size: 1.0,
            entry,
            margin: 10.0,
            opened_ms: 0,
        }
    }

    fn run(side: Side, entry: f64, mark: f64, stage: u8) -> Vec<ManagementAction> {
        let p = params();
        let pos = primary(side, entry, mark);
        let input = ManagementInput {
            primary: &pos,
            params: &p,
            mark,
            leverage: 10.0,
        };
        manage(&input, stage)
    }

    #[test]
    fn first_tier_emits_once() {
        // 10x、-2% 价格逆行 = -20% ROE，命中第一档。
        let actions = run(Side::Long, 100.0, 98.0, 0);
        assert!(matches!(
            actions.as_slice(),
            [ManagementAction::LossReduce { tier: 1, .. }]
        ));
        assert!(run(Side::Long, 100.0, 98.0, 1).is_empty());
    }

    #[test]
    fn deeper_roe_advances_one_tier_per_call() {
        // -65% ROE 时应先执行第 1 档，而不是直接跳到第 3 档。
        let actions = run(Side::Short, 100.0, 106.5, 0);
        assert!(matches!(
            actions.as_slice(),
            [ManagementAction::LossReduce { tier: 1, .. }]
        ));
        let third = run(Side::Short, 100.0, 106.5, 2);
        assert!(matches!(
            third.as_slice(),
            [ManagementAction::LossReduce { tier: 3, .. }]
        ));
    }

    #[test]
    fn above_threshold_does_nothing() {
        // -19% ROE 未到第一档。
        assert!(run(Side::Long, 100.0, 98.1, 0).is_empty());
    }

    #[test]
    fn profit_valve_takes_once() {
        // 10x、+8.5% 价格顺行 = +85% ROE，命中 80% 全平阀。
        let actions = manage_profit(
            &ManagementInput {
                primary: &primary(Side::Long, 100.0, 108.5),
                params: &params(),
                mark: 108.5,
                leverage: 10.0,
            },
            0,
        );
        assert!(matches!(
            actions.as_slice(),
            [ManagementAction::ProfitTake { tier: 1, .. }]
        ));
        // 已触发后不再重复。
        assert!(manage_profit(
            &ManagementInput {
                primary: &primary(Side::Long, 100.0, 108.5),
                params: &params(),
                mark: 108.5,
                leverage: 10.0,
            },
            1,
        )
        .is_empty());
    }
}
