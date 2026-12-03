//! Micro 层：1m 微结构，仅用于修正入场价位与重挂阈值。
//!
//! 纯函数、无状态；不产生任何交易决策，也不读取账户/仓位。

use crate::types::{Candle, ResistanceBandParams};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MicroView {
    pub ema_fast: f64,
    pub ema_slow: f64,
    pub atr: f64,
    /// (ema_fast - ema_slow) / atr，钳制到 [-1, 1]。
    pub bias: f64,
}

/// 用已收盘的 1m K 线计算微结构视图；数据不足或 ATR 非正时返回 None。
pub fn compute(candles_1m: &[Candle], p: &ResistanceBandParams) -> Option<MicroView> {
    let min_bars = p.micro_ema_slow.max(p.micro_atr_n) + 1;
    if candles_1m.len() < min_bars {
        return None;
    }
    let closes: Vec<f64> = candles_1m.iter().map(|c| c.close).collect();
    let ema_fast = ema_last(&closes, p.micro_ema_fast)?;
    let ema_slow = ema_last(&closes, p.micro_ema_slow)?;
    let atr = atr_mean(candles_1m, p.micro_atr_n)?;
    if !atr.is_finite() || atr <= 0.0 {
        return None;
    }
    let bias = ((ema_fast - ema_slow) / atr).clamp(-1.0, 1.0);
    Some(MicroView {
        ema_fast,
        ema_slow,
        atr,
        bias,
    })
}

fn ema_last(values: &[f64], period: usize) -> Option<f64> {
    if values.is_empty() || period == 0 || values.len() < period {
        return None;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut prev = values[0];
    for v in values.iter().skip(1) {
        prev = alpha * v + (1.0 - alpha) * prev;
    }
    Some(prev)
}

/// 最近 n 根 1m 的 TR 简单均值（每根 TR 需要前一根收盘价）。
fn atr_mean(candles: &[Candle], n: usize) -> Option<f64> {
    if n == 0 || candles.len() < n + 1 {
        return None;
    }
    let start = candles.len() - n;
    let mut sum = 0.0;
    for i in start..candles.len() {
        let prev_close = candles[i - 1].close;
        let tr = (candles[i].high - candles[i].low)
            .max((candles[i].high - prev_close).abs())
            .max((candles[i].low - prev_close).abs());
        sum += tr;
    }
    Some(sum / n as f64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tests_support::params;

    fn candle(ts: i64, close: f64) -> Candle {
        Candle {
            ts_ms: ts,
            open: close,
            high: close + 0.5,
            low: close - 0.5,
            close,
            volume: 10.0,
        }
    }

    #[test]
    fn rising_series_has_positive_bias() {
        let candles: Vec<Candle> = (0..40).map(|i| candle(i, 100.0 + i as f64)).collect();
        let m = compute(&candles, &params()).expect("micro view");
        assert!(m.ema_fast > m.ema_slow);
        assert!(m.bias > 0.0);
    }

    #[test]
    fn falling_series_has_negative_bias() {
        let candles: Vec<Candle> = (0..40).map(|i| candle(i, 140.0 - i as f64)).collect();
        let m = compute(&candles, &params()).expect("micro view");
        assert!(m.ema_fast < m.ema_slow);
        assert!(m.bias < 0.0);
    }

    #[test]
    fn bias_is_clamped_to_unit_range() {
        let candles: Vec<Candle> = (0..40).map(|i| candle(i, 100.0 + i as f64 * 10.0)).collect();
        let m = compute(&candles, &params()).expect("micro view");
        assert!(m.bias <= 1.0);
        assert!((m.bias - 1.0).abs() < 1e-9);
    }

    #[test]
    fn insufficient_bars_returns_none() {
        let candles: Vec<Candle> = (0..10).map(|i| candle(i, 100.0)).collect();
        assert!(compute(&candles, &params()).is_none());
    }

    #[test]
    fn flat_series_has_zero_bias() {
        let candles: Vec<Candle> = (0..40).map(|i| candle(i, 100.0)).collect();
        let m = compute(&candles, &params()).expect("micro view");
        assert!(m.bias.abs() < 1e-9);
        assert!(m.atr > 0.0);
    }
}
