//! 重力节点信号源：整点后 30/45 分钟节点起 15 分钟窗口内，任一**已收盘** 1m
//! 刺破「节点前最近两根 15m」的上下沿，即给出方向信号与仓位增幅。
//!
//! 规则与 BTP1 原实现（`strategy/btp1::gravity_signal`）同一口径：
//! 1. 节点分钟由 `btp1.gravity_nodes_min` 给定（如 [30, 45]），窗口 = 节点起 15 分钟；
//! 2. 只扫窗口内已收盘的 1m；第一根刺破上沿 → 多，刺破下沿 → 空，同时刺破 → 无效；
//! 3. 增幅倍数取 `btp1.gravity_boost_mult`（1.5 / 2.0），未开启重力则不出信号。

use crate::types::{Candle, Side, StateSnapshot};

use super::{DirectionSignal, SignalSource};

const BAR_MS: i64 = 60_000;
const BLOCK_MS: i64 = 15 * BAR_MS;

/// 重力 buff 结果（含生效时间窗口）。buff=1.0 表示无 buff，start_ms/end_ms 全 0。
#[derive(Debug, Clone)]
pub struct GravityBuff {
    pub buff: f64,
    pub start_ms: i64,
    pub end_ms: i64,
    /// "up" / "down" / "none"。
    pub breakout_dir: &'static str,
    pub range_high: f64,
    pub range_low: f64,
}

impl Default for GravityBuff {
    fn default() -> Self {
        Self {
            buff: 1.0,
            start_ms: 0,
            end_ms: 0,
            breakout_dir: "none",
            range_high: 0.0,
            range_low: 0.0,
        }
    }
}

fn good_candle(candle: &Candle) -> bool {
    candle.open.is_finite()
        && candle.high.is_finite()
        && candle.low.is_finite()
        && candle.close.is_finite()
        && candle.open > 0.0
        && candle.high > 0.0
        && candle.low > 0.0
        && candle.close > 0.0
        && candle.high >= candle.low
}

/// 取 `[start, start + count*1m)` 内时间升序的 K 线；数量不足返回 None。
fn block_candles(candles: &[Candle], start: i64, count: usize) -> Option<&[Candle]> {
    let begin = candles.partition_point(|c| c.ts_ms < start);
    let end = candles.partition_point(|c| c.ts_ms < start + count as i64 * BAR_MS);
    if end.saturating_sub(begin) < count {
        return None;
    }
    Some(&candles[begin..end])
}

/// 单币种重力 buff：`nodes` = 允许的节点分钟，`mult` = 触发后的增幅倍数。
pub fn calc_gravity_buff_for(
    candles: &[Candle],
    now: i64,
    nodes: &[usize],
    mult: f64,
) -> GravityBuff {
    let default = GravityBuff::default();
    if nodes.is_empty() || !(mult > 1.0) {
        return default;
    }

    // 定位当前所在的节点窗口 [t, t + 15m)。
    let now_min = now.div_euclid(BAR_MS);
    let mut node = None;
    for back in 0..=120i64 {
        let minute = now_min - back;
        let minute_of_hour = minute.rem_euclid(60) as usize;
        if !nodes.contains(&minute_of_hour) {
            continue;
        }
        let t = minute * BAR_MS;
        if now >= t && now < t + BLOCK_MS {
            node = Some(t);
            break;
        }
    }
    let Some(t) = node else {
        return default;
    };

    // 节点前最近两根已收盘 15m（与 BTP1 同口径：按 15m 整点对齐）。
    let t15 = t.div_euclid(BLOCK_MS) * BLOCK_MS;
    let (Some(first), Some(second)) = (
        block_candles(candles, t15 - 2 * BLOCK_MS, 15),
        block_candles(candles, t15 - BLOCK_MS, 15),
    ) else {
        return default;
    };
    let mut upper = f64::NEG_INFINITY;
    let mut lower = f64::INFINITY;
    for candle in first.iter().chain(second.iter()) {
        if !good_candle(candle) {
            return default;
        }
        upper = upper.max(candle.high);
        lower = lower.min(candle.low);
    }
    if !(upper.is_finite() && lower.is_finite() && upper > lower) {
        return default;
    }

    let scan_end = (t + BLOCK_MS).min(now);
    let idx = candles.partition_point(|c| c.ts_ms < t);
    let mut side: Option<Side> = None;
    for candle in &candles[idx..] {
        if candle.ts_ms + BAR_MS > scan_end {
            break;
        }
        if !good_candle(candle) {
            return default;
        }
        let long = candle.high > upper;
        let short = candle.low < lower;
        match (long, short) {
            (true, false) => {
                side = Some(Side::Long);
                break;
            }
            (false, true) => {
                side = Some(Side::Short);
                break;
            }
            (true, true) => return default,
            _ => {}
        }
    }
    let Some(side) = side else {
        return default;
    };

    GravityBuff {
        buff: mult,
        start_ms: t,
        end_ms: t + BLOCK_MS,
        breakout_dir: if side == Side::Long { "up" } else { "down" },
        range_high: upper,
        range_low: lower,
    }
}

/// 全局重力 buff：任一币种触发即生效，取最强的一档（供聚合器统一增幅）。
pub fn global_buff(snapshot: &StateSnapshot) -> GravityBuff {
    // BTP1 v6.0 已移除 per-strategy gravity；重力 buff 统一由 orchestrator 在入口计算。
    let _ = snapshot;
    GravityBuff::default()
}

/// 信号层视角：每个币种一条方向信号（供聚合器按 `(symbol, side)` 叠增幅）。
pub struct GravitySource;

impl SignalSource for GravitySource {
    fn id(&self) -> &'static str {
        "gravity"
    }

    fn scan(&self, snapshot: &StateSnapshot) -> Vec<DirectionSignal> {
        // BTP1 v6.0 已移除 per-strategy gravity；此处统一返回空，
        // 重力 buff 由 orchestrator 在入口计算后传给 signal_aggregator。
        let _ = snapshot;
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(ts: i64, high: f64, low: f64) -> Candle {
        Candle {
            ts_ms: ts,
            open: (high + low) / 2.0,
            high,
            low,
            close: (high + low) / 2.0,
            volume: 1.0,
        }
    }

    #[test]
    fn no_buff_outside_zone() {
        let gb = calc_gravity_buff_for(&[], 0, &[30, 45], 1.5);
        assert_eq!(gb.buff, 1.0);
    }

    #[test]
    fn breakout_inside_node_window_gives_direction() {
        // 以前 30 根 1m 铺满 15m×2 的两根箱体：high=100 / low=99。
        let mut rows = Vec::new();
        for i in 0..30i64 {
            rows.push(bar(i * BAR_MS, 100.0, 99.0));
        }
        // 节点 30 分后第一根 1m 刺破上沿。
        rows.push(bar(30 * BAR_MS, 101.0, 99.5));
        let now = 31 * BAR_MS;
        let gb = calc_gravity_buff_for(&rows, now, &[30, 45], 1.5);
        assert_eq!(gb.breakout_dir, "up");
        assert!((gb.buff - 1.5).abs() < 1e-9);
        assert_eq!(gb.start_ms, 30 * BAR_MS);
        assert_eq!(gb.end_ms, 45 * BAR_MS);
    }

    #[test]
    fn unclosed_bar_is_ignored() {
        let mut rows = Vec::new();
        for i in 0..30i64 {
            rows.push(bar(i * BAR_MS, 100.0, 99.0));
        }
        // 30 分这根还没收盘（now = 30 分整 + 30s）。
        rows.push(bar(30 * BAR_MS, 101.0, 99.5));
        let gb = calc_gravity_buff_for(&rows, 30 * BAR_MS + 30_000, &[30, 45], 1.5);
        assert_eq!(gb.buff, 1.0);
    }
}
