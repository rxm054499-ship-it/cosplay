//! Regime 层：突破确认后的市场状态判定（无状态，重启可重现）。
//!
//! 只回答“当前处于震荡还是向上/向下突破”，不产生任何委托。

use crate::features::FeatureSet;
use crate::structure::MarketStructure;
use crate::types::{Candle, ResistanceBandParams};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Regime {
    Range,
    BreakoutUp,
    BreakoutDown,
}

impl Regime {
    pub fn as_str(self) -> &'static str {
        match self {
            Regime::Range => "range",
            Regime::BreakoutUp => "breakout_up",
            Regime::BreakoutDown => "breakout_down",
        }
    }
}

/// 突破当根 15m 内部的 1m 走势质量：方向效率 + 最大单根冲击。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BreakoutQuality {
    /// |净位移| / 路径长度，越大说明方向越平滑。
    pub efficiency: f64,
    /// 最大单根 1m 收盘变动 / ATR15m。
    pub max_bar_atr: f64,
    /// 两项闸门是否同时满足；缺数据时为 false（降仓处理）。
    pub ok: bool,
}

/// 统计 `bucket_start_ms` 这根 15m 内部的 1m 走势质量。
pub fn breakout_quality(
    candles_1m: &[Candle],
    bucket_start_ms: i64,
    atr_15m: f64,
    p: &ResistanceBandParams,
) -> BreakoutQuality {
    let bucket_end = bucket_start_ms + 15 * 60 * 1000;
    let bars: Vec<&Candle> = candles_1m
        .iter()
        .filter(|c| c.ts_ms >= bucket_start_ms && c.ts_ms < bucket_end)
        .collect();
    if bars.len() < 2 || !atr_15m.is_finite() || atr_15m <= 0.0 {
        return BreakoutQuality {
            efficiency: 0.0,
            max_bar_atr: f64::INFINITY,
            ok: false,
        };
    }
    let mut path = 0.0;
    let mut max_delta: f64 = 0.0;
    for w in bars.windows(2) {
        let delta = (w[1].close - w[0].close).abs();
        path += delta;
        max_delta = max_delta.max(delta);
    }
    let net = (bars[bars.len() - 1].close - bars[0].close).abs();
    let efficiency = if path > 1e-12 {
        (net / path).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let max_bar_atr = max_delta / atr_15m;
    let ok = efficiency >= p.breakout_quality_min_eff
        && max_bar_atr <= p.breakout_quality_max_bar_atr;
    BreakoutQuality {
        efficiency,
        max_bar_atr,
        ok,
    }
}

/// 用完整 15m K 线与结构判定状态。
pub fn detect(
    candles_15m: &[Candle],
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
) -> Regime {
    let n = p.breakout_confirm_bars.max(1);
    if candles_15m.len() < n {
        return Regime::Range;
    }
    let buf = p.breakout_buffer_atr * f.atr;
    let recent = &candles_15m[candles_15m.len() - n..];

    let up = s.extreme_hi_valid
        && f.vol_ratio >= p.breakout_vol_ratio
        && f.macd_hist > 0.0
        && recent.iter().all(|c| c.close > s.extreme_hi + buf);
    if up {
        return Regime::BreakoutUp;
    }

    let down = s.extreme_lo_valid
        && f.vol_ratio >= p.breakout_vol_ratio
        && f.macd_hist < 0.0
        && recent.iter().all(|c| c.close < s.extreme_lo - buf);
    if down {
        return Regime::BreakoutDown;
    }

    Regime::Range
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::tests_support::params;

    fn candle(close: f64) -> Candle {
        Candle {
            ts_ms: 0,
            open: close,
            high: close + 0.5,
            low: close - 0.5,
            close,
            volume: 10.0,
        }
    }

    fn features(vol_ratio: f64, macd_hist: f64) -> FeatureSet {
        FeatureSet {
            close: 100.0,
            ema_fast: 100.5,
            ema_slow: 99.5,
            slope_ema: 0.2,
            macd_dif: 0.5,
            macd_dea: 0.3,
            macd_hist,
            macd_hist_slope: 0.3,
            kdj_k: 35.0,
            kdj_d: 30.0,
            kdj_j: 18.0,
            kdj_cross: 1,
            atr: 1.0,
            atr_rank: 0.5,
            range_1m_pct: 0.0,
            vol_ratio,
            vwap: 100.0,
            obv_slope: 0.1,
            sigma_upper_shadow: 0.2,
            sigma_lower_shadow: 0.2,
            sigma_body: 0.1,
        }
    }

    fn structure(extreme_lo: f64, extreme_hi: f64) -> MarketStructure {
        MarketStructure {
            center: 100.0,
            width: 2.0,
            w_up: 2.0,
            w_down: 2.0,
            lo: 98.0,
            hi: 102.0,
            extreme_lo,
            extreme_hi,
            extreme_lo_valid: true,
            extreme_hi_valid: true,
            center_next: 100.0,
            hi_next: 102.0,
            lo_next: 98.0,
            forecast_confidence: 0.0,
            forecast_active: false,
            trend_strength: 1.0,
            trend_er: 0.0,
            gradient_active: false,
            swing_hi: 102.2,
            swing_lo: 97.8,
            containment: 0.8,
            touches_lo: 3,
            touches_hi: 3,
            valid: true,
            invalid_reason: None,
        }
    }

    #[test]
    fn detects_breakout_up() {
        let p = params();
        let candles = vec![candle(101.0), candle(103.0), candle(103.5)];
        let f = features(2.0, 0.5);
        let s = structure(97.8, 102.2);
        assert_eq!(detect(&candles, &f, &s, &p), Regime::BreakoutUp);
    }

    #[test]
    fn detects_breakout_down() {
        let p = params();
        let candles = vec![candle(98.0), candle(97.0), candle(96.0)];
        let f = features(2.0, -0.5);
        let s = structure(97.8, 102.2);
        assert_eq!(detect(&candles, &f, &s, &p), Regime::BreakoutDown);
    }

    #[test]
    fn stays_range_without_confirmation() {
        let p = params();
        // 最后一根回到带内，未满足连续 n 根确认。
        let candles = vec![candle(103.0), candle(100.5)];
        let f = features(2.0, 0.5);
        let s = structure(97.8, 102.2);
        assert_eq!(detect(&candles, &f, &s, &p), Regime::Range);
    }

    #[test]
    fn low_volume_is_range() {
        let p = params();
        let candles = vec![candle(103.0), candle(103.5)];
        let f = features(1.0, 0.5);
        let s = structure(97.8, 102.2);
        assert_eq!(detect(&candles, &f, &s, &p), Regime::Range);
    }

    #[test]
    fn insufficient_bars_is_range() {
        let p = params();
        let candles = vec![candle(103.0)];
        let f = features(2.0, 0.5);
        let s = structure(97.8, 102.2);
        assert_eq!(detect(&candles, &f, &s, &p), Regime::Range);
    }

    #[test]
    fn as_str_matches_contract() {
        assert_eq!(Regime::Range.as_str(), "range");
        assert_eq!(Regime::BreakoutUp.as_str(), "breakout_up");
        assert_eq!(Regime::BreakoutDown.as_str(), "breakout_down");
    }

    fn candle_at(ts: i64, close: f64) -> Candle {
        Candle {
            ts_ms: ts,
            open: close,
            high: close + 0.1,
            low: close - 0.1,
            close,
            volume: 10.0,
        }
    }

    #[test]
    fn quality_rewards_smooth_direction() {
        let p = params();
        let bars: Vec<Candle> = (0..15)
            .map(|i| candle_at(i as i64 * 60_000, 100.0 + i as f64 * 0.1))
            .collect();
        let q = breakout_quality(&bars, 0, 1.0, &p);
        assert!(q.ok);
        assert!(q.efficiency > 0.9);
    }

    #[test]
    fn quality_rejects_erratic_path() {
        let p = params();
        // 来回摆动：净位移小、单根冲击大。
        let closes = [100.0, 105.0, 100.0, 105.0, 100.0, 105.0];
        let bars: Vec<Candle> = closes
            .iter()
            .enumerate()
            .map(|(i, &c)| candle_at(i as i64 * 60_000, c))
            .collect();
        let q = breakout_quality(&bars, 0, 1.0, &p);
        assert!(!q.ok);
        assert!(q.max_bar_atr > p.breakout_quality_max_bar_atr);
    }

    #[test]
    fn quality_without_data_is_degraded() {
        let p = params();
        let q = breakout_quality(&[], 0, 1.0, &p);
        assert!(!q.ok);
    }
}
