//! BTP1 离场：入场那一刻一次性下发 SL/TP，此后交给 Exit Governor 跟踪。
//!
//! 职责分工（AGENTS.md §1 分层）：
//!
//! - **本模块只负责入场时的 SL/TP 拼单**（`btp1_sl` / `btp1_tp`），
//!   不生成加仓、减仓、反手等任何其它意图。
//! - **止损唯一来源**：前箱 fib500（见 `entry.rs` 的 `fib_levels`）。
//! - **止盈唯一**：2R（`entry ± 2 × |entry − stop|`）。
//! - **入场后的止损跟踪**（保本锁 R2、只收紧不放开 R1、孤儿清理 R8）
//!   统一在 `crate::exit`，本模块不重复实现，也不跨策略接管别人仓位。
//!
//! 单类型说明：
//! - `btp1_sl` = `algo_sl`，`price` 是**触发价**，执行层令 `slOrdPx = -1`，
//!   即**触发后按市价止损**（浮亏单必须保证离场，不能挂在盘口等成交）。
//! - `btp1_tp` = `algo_tp_limit`，`price` 同时是触发价与限价（`tpOrdPx = 触发价`），
//!   **触发后按限价止盈**，不吃滑点。
//!
//! R 的基准是**箱沿**，不是成交价：`R = |箱沿 − fib500|`，止盈价 = `箱沿 ± rr × R`。
//! 该值由策略层（`mod.rs` 的 P5）在发信号时算好（`Signal.entry_price` = 箱沿、
//! `Signal.stop_loss` = fib500），与实际成交价无关，贴价单成交得更好时止盈线不会漂移。

use crate::types::{OrderIntent, Signal};

/// 入场时随单下发的一对保护单。
///
/// `reduce_only = true`，`side` 表示「被减仓的持仓方向」
/// （平多填 Long、平空填 Short，执行层再换算成 buy/sell）。
pub(crate) fn initial_orders(
    signal: &Signal,
    size: f64,
    leverage: f64,
) -> (Option<OrderIntent>, Option<OrderIntent>) {
    let sl = signal.stop_loss.map(|price| OrderIntent {
        symbol: signal.symbol.clone(),
        side: signal.side,
        action: "place".into(),
        order_type: "algo_sl".into(),
        price,
        size,
        reduce_only: true,
        reason: "btp1_sl".into(),
        leverage,
        signals: Vec::new(),
    });
    let tp = signal.take_profit.map(|price| OrderIntent {
        symbol: signal.symbol.clone(),
        side: signal.side,
        action: "place".into(),
        order_type: "algo_tp_limit".into(),
        price,
        size,
        reduce_only: true,
        reason: "btp1_tp".into(),
        leverage,
        signals: Vec::new(),
    });
    (sl, tp)
}
