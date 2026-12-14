//! BTP1 v6.0 入场辅助：5m 箱体 + 斐波那契严格突破。
//!
//! 所有辅助函数无状态、纯函数。

use crate::types::Candle;

pub(super) const BAR_MS: i64 = 60_000;
pub(super) const BLOCK_MS: i64 = 5 * BAR_MS;

/// 将时间戳对齐到 5 分钟块起点。
pub(super) fn block_start(now_ms: i64) -> i64 {
    now_ms.div_euclid(BLOCK_MS) * BLOCK_MS
}

/// 从升序 K 线数组中提取一个已收盘 5m 块的 N 根 1m K 线。
pub(super) fn block_candles<'a>(
    candles: &'a [Candle],
    start: i64,
    bars: usize,
) -> Option<&'a [Candle]> {
    if bars == 0 {
        return None;
    }
    let idx = candles.partition_point(|c| c.ts_ms < start);
    let end_ts = start + bars as i64 * BAR_MS;
    let mut count = 0usize;
    for c in candles.iter().skip(idx) {
        if c.ts_ms + BAR_MS > end_ts {
            break;
        }
        if !good_candle(c) {
            return None;
        }
        count += 1;
        if count == bars {
            break;
        }
    }
    if count != bars {
        return None;
    }
    Some(&candles[idx..idx + bars])
}

/// 计算一个箱体的 upper / lower / 最后一根 close。
pub(super) fn box_extremes(rows: &[Candle]) -> (f64, f64, f64) {
    let mut upper = f64::NEG_INFINITY;
    let mut lower = f64::INFINITY;
    let mut close_last = 0.0;
    for c in rows {
        upper = upper.max(c.high);
        lower = lower.min(c.low);
        close_last = c.close;
    }
    (upper, lower, close_last)
}

/// 计算斐波那契 382 / 500 / 618 分位（相对下沿，即上涨区间比例）。
pub(super) fn fib_levels(upper: f64, lower: f64) -> (f64, f64, f64) {
    let range = upper - lower;
    (
        lower + 0.382 * range,
        lower + 0.500 * range,
        lower + 0.618 * range,
    )
}

/// 在 runbox（当前未走完的 5m 块）内，从前往后找第一根严格突破已收盘 K 线。
///
/// - 只检查 `candidate` 方向的突破（Long → close > upper；Short → close < lower）。
/// - 只看已收盘 K 线（`c.ts_ms + BAR_MS <= now_ms`），未收盘 K 线不算。
/// - 返回第一根命中的 Candle 引用；无命中返回 None。
pub(super) fn find_first_breakout<'a>(
    candles: &'a [Candle],
    run_start: i64,
    upper_run: f64,
    lower_run: f64,
    candidate: crate::types::Side,
    now_ms: i64,
) -> Option<&'a Candle> {
    let idx = candles.partition_point(|c| c.ts_ms < run_start);
    let run_end = run_start + BLOCK_MS;
    for c in &candles[idx..] {
        if c.ts_ms >= run_end {
            break;
        }
        if c.ts_ms + BAR_MS > now_ms {
            break; // 未收盘
        }
        if !good_candle(c) {
            continue;
        }
        let hit = match candidate {
            crate::types::Side::Long => c.close > upper_run,
            crate::types::Side::Short => c.close < lower_run,
        };
        if hit {
            return Some(c);
        }
    }
    None
}

/// 一根 1m K 线是否有效。
pub(super) fn good_candle(c: &Candle) -> bool {
    c.open.is_finite()
        && c.high.is_finite()
        && c.low.is_finite()
        && c.close.is_finite()
        && c.open > 0.0
        && c.high > 0.0
        && c.low > 0.0
        && c.close > 0.0
        && c.high >= c.low
}

/// 构造一条 trace 条目。
pub(super) fn reason(symbol: &str, code: &str) -> crate::types::DecisionTrace {
    crate::types::DecisionTrace {
        symbol: symbol.to_string(),
        reason: code.to_string(),
    }
}
