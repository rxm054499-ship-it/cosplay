//! 策略层：一策略一目录（入场 / 离场 / 状态各自成文件）。
//!
//! 跨目录只经 `ExitPolicy` / `Signal` 交互；
//! 任何策略都不直接生成 reduce_only 意图，离场统一走 `crate::exit`。

pub mod btp1;
pub mod btp2;

use crate::types::{OrderIntent, Signal};

/// 入场同时下发的止损/止盈（sizer 只算数量，不再拼 `_sl` / `_tp`）。
pub(crate) fn initial_exit_orders(
    signal: &Signal,
    size: f64,
    leverage: f64,
) -> (Option<OrderIntent>, Option<OrderIntent>) {
    match signal.source.as_str() {
        "btp1" => btp1::exit::initial_orders(signal, size, leverage),
        "btp2" => btp2::exit::initial_orders(signal, size, leverage),
        _ => default_exit_orders(signal, size, leverage),
    }
}

/// 通用口径：`<source>_sl` / `<source>_tp`，数量与入场一致、reduce_only。
///
/// reduce_only 的 side 表示「被减仓的持仓方向」：平多填 Long、平空填 Short，
/// 由执行层再换算成 buy/sell（与 BTP1 的止损/止盈同一口径）。
pub(crate) fn default_exit_orders(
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
        reason: format!("{}_sl", signal.source),
        leverage,
        signals: vec![],
    });
    let tp = signal.take_profit.map(|price| OrderIntent {
        symbol: signal.symbol.clone(),
        side: signal.side,
        action: "place".into(),
        order_type: "algo_tp".into(),
        price,
        size,
        reduce_only: true,
        reason: format!("{}_tp", signal.source),
        leverage,
        signals: vec![],
    });
    (sl, tp)
}
