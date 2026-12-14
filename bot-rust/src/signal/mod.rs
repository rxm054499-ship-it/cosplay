//! 信号层：与入场策略解耦的「方向信号」。
//!
//! 一条方向信号给出 **symbol + 方向 + 置信度 + 仓位增幅**，用途：
//! 1. 给同向入场单增幅（写进 `Signal.stack_weight`）；
//! 2. 后续可扩展为独立入场、方向过滤、反向对冲。
//!
//! 新增信号（例如资金费率、持仓量、买卖比）只需：
//! 1. 在本目录新建 `xxx.rs`，实现 [`SignalSource`]；
//! 2. 在 [`sources`] 里注册；
//! 3. 决策侧统一读 [`collect`] 的结果，不要直接读某个指标的原始数据。
//!
//! 信号源只读快照、只给建议，不产生订单（下单仍归策略与总阀门）。

pub mod gravity;
pub mod kelly;

use crate::types::{Side, StateSnapshot};

/// 一条方向信号。
#[derive(Debug, Clone)]
pub struct DirectionSignal {
    /// 信号源标识：gravity / funding / oi / ...
    pub source: &'static str,
    pub symbol: String,
    pub side: Side,
    /// 0.0~1.0；用于同向信号之间排序，以及未来的过滤阈值。
    pub confidence: f64,
    /// 仓位增幅：1.0 = 不加，1.5 / 2.0 = 放大。
    pub size_mult: f64,
    /// 有效期（含两端）。
    pub start_ms: i64,
    pub end_ms: i64,
    /// 写进 trace 的人类可读原因。
    pub reason: String,
}

/// 信号源接口：只读快照，不产生订单。
pub trait SignalSource {
    fn id(&self) -> &'static str;
    fn scan(&self, snapshot: &StateSnapshot) -> Vec<DirectionSignal>;
}

/// 已注册的信号源；新增指标在这里注册一次即可。
pub fn sources() -> Vec<&'static dyn SignalSource> {
    vec![&gravity::GravitySource]
}

/// 汇总当前 tick 的全部方向信号。
///
/// S5 起由聚合器按 `(symbol, side)` 命中后乘 `size_mult`；当前仅重力源在用。
#[allow(dead_code)]
pub fn collect(snapshot: &StateSnapshot) -> Vec<DirectionSignal> {
    sources()
        .into_iter()
        .flat_map(|source| source.scan(snapshot))
        .collect()
}
