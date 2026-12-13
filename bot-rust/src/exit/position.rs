//! 策略持仓（slice）的账本方法与数量守恒。
//!
//! `StrategyPosition` 的字段定义在 `types.rs`（跨语言共享），这里只放只读派生量。

use crate::types::{OpenOrder, StrategyPosition};

/// 归一化 reason：去掉分隔符并转小写（`btp1_sl` → `btp1sl`）。
fn normalized(reason: &str) -> String {
    reason
        .chars()
        .filter(|ch| *ch != '_')
        .flat_map(char::to_lowercase)
        .collect()
}

/// 已挂出的本策略减仓挂单数量（R5 的对账口径）。
pub fn pending_reduce(slice: &StrategyPosition, open_orders: &[OpenOrder]) -> f64 {
    let prefix = normalized(&slice.strategy);
    open_orders
        .iter()
        .filter(|order| {
            order.symbol == slice.symbol
                && order.side == slice.side
                && order.reduce_only
                && normalized(&order.reason).starts_with(&prefix)
        })
        .map(|order| order.size)
        .sum()
}

/// 本 tick 还能减的数量 = 归属数量 − 已挂减仓数量。
pub fn reducible(slice: &StrategyPosition, pending: f64) -> f64 {
    (slice.qty - pending).max(0.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Side;

    #[test]
    fn pending_reduce_only_counts_own_prefix() {
        let slice = StrategyPosition {
            strategy: "btp1".into(),
            symbol: "BTC-USDT-SWAP".into(),
            side: Side::Long,
            qty: 2.0,
            entry: 100.0,
            opened_ms: 0,
            stop: None,
            target: None,
            realized_qty: 0.0,
            stage: 0,
            peak_r: 0.0,
            guard_hold_ms: 0,
        };
        let orders = vec![
            OpenOrder {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                price: 99.0,
                size: 0.5,
                reduce_only: true,
                reason: "btp1_sl".into(),
                ts_ms: 0,
            },
            OpenOrder {
                symbol: "BTC-USDT-SWAP".into(),
                side: Side::Long,
                price: 101.0,
                size: 1.0,
                reduce_only: true,
                reason: "btp2_sl".into(),
                ts_ms: 0,
            },
        ];
        assert_eq!(pending_reduce(&slice, &orders), 0.5);
        assert_eq!(reducible(&slice, 0.5), 1.5);
    }
}
