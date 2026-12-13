//! 止盈止损总阀门（唯一离场出口）。
//!
//! 调用链（见 docs/strategy/exit_governor_architecture.md §4.1）：
//! ```text
//! orchestrator::calc_orders
//!    ├─ 各策略 entry()        → Signal（入场，独立算仓）
//!    └─ exit::plan_exits()    → 离场意图（唯一出口）
//! ```
//!
//! S1 阶段为占位：策略的 `ExitPolicy` 还没接入，`plan_exits` 恒返回空，
//! 行为与改造前完全一致（golden test 逐条对齐）；S2 起由它接管 btp1 / btp2 的离场。

pub mod governor;
pub mod policy;
pub mod position;
pub mod registry;

use crate::types::{DecisionTrace, OrderIntent, StateSnapshot};

/// 离场唯一出口：返回本 tick 全部离场意图。
pub fn plan_exits(snapshot: &StateSnapshot, _trace: &mut Vec<DecisionTrace>) -> Vec<OrderIntent> {
    for slice in snapshot.strategy_positions.iter().filter(|s| s.qty > 0.0) {
        let Some(policy) = registry::policy_for(&slice.strategy) else {
            continue;
        };
        // S2 起在这里把请求翻译成 OrderIntent（reason = `exit_<tag>_<strategy>`）。
        let _req = governor::gate(policy.manage(slice, snapshot.timestamp_ms), slice);
    }
    Vec::new()
}
