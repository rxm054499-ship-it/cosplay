//! 策略 → 离场策略注册表。
//!
//! S1 阶段策略的 `ExitPolicy` 尚未接入，`policy_for` 一律返回 None：
//! 离场仍由各策略原来的实现完成，总阀门只是唯一出口的占位。

use super::policy::ExitPolicy;

/// 取某策略的离场策略；None = 该策略尚未迁移到 ExitPolicy（沿用原实现）。
pub fn policy_for(strategy: &str) -> Option<&'static dyn ExitPolicy> {
    match strategy {
        "btp1" | "btp2" | "band" => None,
        _ => None,
    }
}
