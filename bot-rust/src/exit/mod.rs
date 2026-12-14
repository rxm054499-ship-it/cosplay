//! 止盈止损总阀门 —— R8 孤儿清理 + R9 定时保本锁 + R10 跨 slice 半锁盈。
//!
//! 调用链（见 docs/exit_governor_v6.2_design.md）：
//! ```text
//! orchestrator::calc_orders
//!    ├─ 各策略 entry()           → Signal（入场，独立算仓）
//!    └─ exit::plan_exits()       → 唯一离场出口
//!         ├─ R8 sweep_orphans()     ← 保留（v6.1）
//!         └─ R9+R10 lock_profit::tick() ← v6.2+6.3 新增
//! ```
//!
//! 已下线功能：R2 保本锁 / R3 阶梯锁盈 / R4 时间止损 / R1只收紧(已被 v6.3 继承) /
//! R5 数量夹紧 / R6 同 tick 去重 / R7 优先级（随 R2-R4 一起下线）。
//!
//! R1 "只收紧"铁律在 R9/R10 规则内部落实（target 必须比 current_stop 更紧才执行）。

pub mod governor;
pub mod position;
pub mod rules;

use crate::types::{DecisionTrace, OrderIntent, StateSnapshot};

/// 离场唯一出口：返回本 tick 全部离场意图。
///
/// 顺序：R8 孤儿清理 → R9+R10 锁盈规则。两者独立，互不依赖。
pub fn plan_exits(snapshot: &StateSnapshot, _trace: &mut Vec<DecisionTrace>) -> Vec<OrderIntent> {
    let mut out = governor::sweep_orphans(snapshot);  // R8
    out.extend(rules::lock_profit::tick(snapshot));    // R9 + R10
    out
}
