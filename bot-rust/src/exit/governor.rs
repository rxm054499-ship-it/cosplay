//! 总阀门 —— 仅保留 R8 孤儿清理。
//!
//! 历史规则（已全部下线）：
//! - R1 只收紧：多单止损只能抬高，空单只能下移；放宽动作直接丢弃；
//! - R5 数量上限：市价减仓比例夹到 0~1（相对该 slice 未平数量）；
//! - R6 同 tick 唯一：同一类动作只保留最后一个（先撤后挂，只留最终态）；
//! - R7 优先级：强平 > 硬止损 > 保本锁 > 时间止损 > 策略止盈 > 移动止损。
//!
//! 当前唯一保留：R8 孤儿清理（见 `sweep_orphans`）。

use crate::types::StateSnapshot;

use super::position::strategy_of_exit_reason;

/// R8：清理总阀门自己留下的孤儿止损单。
///
/// 只处理 `exit_*` 前缀的挂单，绝不动策略自己的 `<strategy>_sl` / `<strategy>_tp`：
/// 账本不完整时（归属未知）这些单是最后的兜底，不能替策略撤。
pub fn sweep_orphans(snapshot: &StateSnapshot) -> Vec<crate::types::OrderIntent> {
    let mut out = Vec::new();
    for order in &snapshot.open_orders {
        if !order.reduce_only || !order.reason.starts_with("exit_") {
            continue;
        }
        let Some(strategy) = strategy_of_exit_reason(&order.reason) else {
            continue;
        };
        let alive = snapshot.strategy_positions.iter().any(|slice| {
            slice.strategy == strategy
                && slice.symbol == order.symbol
                && slice.side == order.side
                && slice.qty > 0.0
        });
        if alive {
            continue;
        }
        out.push(crate::types::OrderIntent {
            symbol: order.symbol.clone(),
            side: order.side,
            action: "cancel".into(),
            order_type: "limit".into(),
            price: order.price,
            size: order.size,
            reduce_only: true,
            reason: "exit_sweep_orphan".into(),
            leverage: 0.0,
            signals: Vec::new(),
        });
    }
    out
}
