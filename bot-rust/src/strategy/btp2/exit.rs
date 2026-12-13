//! BTP2 离场：入场当 tick 一次性给定止损 / 止盈，之后只判断是否提前离场。
//!
//! - 止损：路径 A（贴价入场）用 vf50；路径 B（50% 挂单）用箱体沿外扩 `vbox_stop_ext × R`；
//! - 止盈：入场价 ± `tp_r_multiple × R`；
//! - 数量与入场一致、reduce_only，只平本策略自己的仓位。

use crate::types::{OrderIntent, Signal};

/// 入场同时下发的止损/止盈（reason = `<source>_sl` / `<source>_tp`）。
pub(crate) fn initial_orders(
    signal: &Signal,
    size: f64,
    leverage: f64,
) -> (Option<OrderIntent>, Option<OrderIntent>) {
    crate::strategy::default_exit_orders(signal, size, leverage)
}
