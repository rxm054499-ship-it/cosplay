//! `strategy_of_exit_reason`：孤儿清理用的 reason → strategy 解析。
//!
//! （其他账本方法如 `pending_reduce` / `own_stop_orders` 等
//! 随保本锁 / R5 一起下线，已在 v6.0 删除。）

/// `exit_<tag>_<strategy>` → strategy 名（孤儿清理用）。
///
/// 示例：`"exit_be_btp1"` → `"btp1"`，`"exit_sweep_orphan_btp2"` → `"btp2"`。
pub fn strategy_of_exit_reason(reason: &str) -> Option<&str> {
    reason.strip_prefix("exit_")?.rsplit_once('_').map(|(_, s)| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_strategy_from_exit_reason() {
        assert_eq!(strategy_of_exit_reason("exit_be_btp1"), Some("btp1"));
        assert_eq!(strategy_of_exit_reason("exit_sweep_orphan_btp2"), Some("btp2"));
        assert_eq!(strategy_of_exit_reason("btp1_sl"), None); // 不是 exit_ 前缀
        assert_eq!(strategy_of_exit_reason("exit_"), None);   // 格式不全
    }
}
