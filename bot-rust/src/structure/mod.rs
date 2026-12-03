//! Structure 层：把特征 + K 线变成阻力带、极值轨与趋势状态。
//!
//! 本层只回答“结构是否有效”，不决定方向、不下单。

use crate::features::FeatureSet;
use crate::types::{Candle, ResistanceBandParams};

#[derive(Debug, Clone, PartialEq)]
pub struct MarketStructure {
    pub center: f64,
    pub width: f64,
    pub w_up: f64,
    pub w_down: f64,
    pub lo: f64,
    pub hi: f64,
    pub extreme_lo: f64,
    pub extreme_hi: f64,
    pub extreme_lo_valid: bool,
    pub extreme_hi_valid: bool,
    /// 预测轨：用最近尾部窗口的方向外推下一轨（尚未被市场确认）。
    pub center_next: f64,
    pub hi_next: f64,
    pub lo_next: f64,
    pub forecast_confidence: f64,
    pub forecast_active: bool,
    pub trend_strength: f64,
    pub containment: f64,
    pub touches_lo: usize,
    pub touches_hi: usize,
    pub valid: bool,
    pub invalid_reason: Option<String>,
}

pub fn build(
    candles: &[Candle],
    f: &FeatureSet,
    p: &ResistanceBandParams,
) -> MarketStructure {
    let mut out = MarketStructure {
        center: f64::NAN,
        width: f64::NAN,
        w_up: f64::NAN,
        w_down: f64::NAN,
        lo: f64::NAN,
        hi: f64::NAN,
        extreme_lo: f64::NAN,
        extreme_hi: f64::NAN,
        extreme_lo_valid: false,
        extreme_hi_valid: false,
        center_next: f64::NAN,
        hi_next: f64::NAN,
        lo_next: f64::NAN,
        forecast_confidence: 0.0,
        forecast_active: false,
        trend_strength: f64::NAN,
        containment: 0.0,
        touches_lo: 0,
        touches_hi: 0,
        valid: false,
        invalid_reason: None,
    };

    if candles.len() < p.vwap_n || !f.atr.is_finite() || f.atr <= 0.0 {
        out.invalid_reason = Some("band_no_data".into());
        return out;
    }
    if p.skew_norm <= 0.0 {
        out.invalid_reason = Some("band_bad_params".into());
        return out;
    }

    let recent = &candles[candles.len() - p.vwap_n..];
    // 阻力带中枢 = EMA 快慢均线中值；上下轨围绕它对展开。
    let center = (f.ema_fast + f.ema_slow) / 2.0;
    let closes: Vec<f64> = recent.iter().map(|c| c.close).collect();
    let mean = closes.iter().sum::<f64>() / closes.len() as f64;
    let variance = closes.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>()
        / closes.len() as f64;
    let std = variance.sqrt();

    let width_raw = (p.k_atr * f.atr).max(p.k_sigma * std);
    let min_w = p.band_min_bps * center / 20000.0;
    let max_w = p.band_max_bps * center / 20000.0;
    let width = width_raw.clamp(min_w, max_w);
    if !width.is_finite() || width <= 0.0 {
        out.invalid_reason = Some("band_bad_width".into());
        return out;
    }

    // 上轨（空头阻力）与下轨（多头支撑）严格对称，不再按斜率偏斜。
    let w_up = width;
    let w_down = width;
    let hi = center + w_up;
    let lo = center - w_down;

    let containment = closes.iter().filter(|&&c| c >= lo && c <= hi).count() as f64
        / closes.len() as f64;
    let touch_band = 0.05 * width;
    let touches_lo = recent.iter().filter(|c| c.low <= lo + touch_band).count();
    let touches_hi = recent.iter().filter(|c| c.high >= hi - touch_band).count();

    let trend_strength = (f.ema_fast - f.ema_slow).abs() / f.atr
        + f.macd_hist.abs() / f.atr;

    let ext_n = p.extreme_lookback_bars;
    if ext_n == 0 || candles.len() < ext_n {
        out.invalid_reason = Some("band_no_extreme".into());
        return out;
    }
    let ext_slice = &candles[candles.len() - ext_n..];
    let lows: Vec<f64> = ext_slice.iter().map(|c| c.low).collect();
    let highs: Vec<f64> = ext_slice.iter().map(|c| c.high).collect();
    let extreme_lo_raw = weighted_quantile(
        &lows,
        p.extreme_quantile.clamp(0.0, 1.0),
        p.extreme_decay_halflife,
    );
    let extreme_hi_raw = weighted_quantile(
        &highs,
        1.0 - p.extreme_quantile.clamp(0.0, 1.0),
        p.extreme_decay_halflife,
    );
    let extreme_lo = extreme_lo_raw - p.ext_buffer_atr * f.atr;
    let extreme_hi = extreme_hi_raw + p.ext_buffer_atr * f.atr;

    let tol = 0.05 * (extreme_hi_raw - extreme_lo_raw).abs().max(f.atr);
    let confirmed_lo = has_confirmed_low(ext_slice, extreme_lo_raw, tol, p.extreme_confirm_bars);
    let confirmed_hi = has_confirmed_high(ext_slice, extreme_hi_raw, tol, p.extreme_confirm_bars);

    let d_lo = (center - extreme_lo) / width;
    let d_hi = (extreme_hi - center) / width;
    let extreme_lo_valid = confirmed_lo
        && d_lo >= p.ext_min_dist_w
        && d_lo <= p.ext_max_dist_w;
    let extreme_hi_valid = confirmed_hi
        && d_hi >= p.ext_min_dist_w
        && d_hi <= p.ext_max_dist_w;

    // 预测轨：用窗口首/尾各 forecast_frac 段定方向，ATR 限定偏移幅度。
    // 只向下一段外推，避免用短周期斜率做长距离外推导致轨道漂移。
    let n = recent.len();
    let h = ((p.forecast_frac * n as f64).round() as usize)
        .max(1)
        .min((n / 2).max(1));
    let early_mean = closes[..h].iter().sum::<f64>() / h as f64;
    let late_mean = closes[n - h..].iter().sum::<f64>() / h as f64;
    let drift = late_mean - early_mean;
    // 段中心相距 n-h 根；下一段中心再远 h 根。
    let raw_shift = drift * (h as f64 / (n - h).max(1) as f64);
    let max_shift = p.forecast_max_shift_atr.max(0.0) * f.atr;
    let center_next = center + raw_shift.clamp(-max_shift, max_shift);
    // 带宽只随首尾漂移轻微扩张，并受既有 bps 上限约束。
    let widen = 1.0 + p.forecast_widen_k * (drift.abs() / f.atr).min(1.0);
    let width_next = (width * widen).min(max_w);
    let hi_next = center_next + width_next;
    let lo_next = center_next - width_next;

    let tail = &recent[n - h..];
    let containment_tail = tail
        .iter()
        .filter(|c| c.close >= lo && c.close <= hi)
        .count() as f64
        / h as f64;
    let path: f64 = tail
        .windows(2)
        .map(|w| (w[1].close - w[0].close).abs())
        .sum();
    let efficiency = if h >= 2 && path > 1e-12 {
        ((tail[h - 1].close - tail[0].close).abs() / path).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let forecast_confidence = 0.5 * (containment_tail + efficiency);
    let forecast_active = h >= 2
        && forecast_confidence >= p.forecast_min_confidence
        && center_next.is_finite()
        && hi_next.is_finite()
        && lo_next.is_finite()
        && lo_next > 0.0;

    let width_bps = 2.0 * width / center * 10000.0;
    let mut invalid_reason = None;
    if containment < p.band_containment_min {
        invalid_reason = Some("band_low_containment".into());
    } else if touches_lo < p.touch_min || touches_hi < p.touch_min {
        invalid_reason = Some("band_not_touched".into());
    } else if width_bps < p.band_min_bps || width_bps > p.band_max_bps {
        invalid_reason = Some("band_bad_width_bps".into());
    } else if trend_strength > p.trend_max {
        invalid_reason = Some("band_trend_too_strong".into());
    }

    out.center = center;
    out.width = width;
    out.w_up = w_up;
    out.w_down = w_down;
    out.lo = lo;
    out.hi = hi;
    out.extreme_lo = extreme_lo;
    out.extreme_hi = extreme_hi;
    out.extreme_lo_valid = extreme_lo_valid;
    out.extreme_hi_valid = extreme_hi_valid;
    out.center_next = center_next;
    out.hi_next = hi_next;
    out.lo_next = lo_next;
    out.forecast_confidence = forecast_confidence;
    out.forecast_active = forecast_active;
    // 置信度不足时不输出预测轨，避免报告里画出未定型的偏离曲线。
    if !forecast_active {
        out.center_next = f64::NAN;
        out.hi_next = f64::NAN;
        out.lo_next = f64::NAN;
    }
    out.trend_strength = trend_strength;
    out.containment = containment;
    out.touches_lo = touches_lo;
    out.touches_hi = touches_hi;
    out.valid = invalid_reason.is_none();
    out.invalid_reason = invalid_reason;
    out
}

pub fn quantile(values: &[f64], q: f64) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    let mut sorted = values.to_vec();
    sorted.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let pos = (q.clamp(0.0, 1.0) * (sorted.len() - 1) as f64).round() as usize;
    sorted[pos.min(sorted.len() - 1)]
}

/// 指数衰减加权分位：`values` 按时间升序（最后一个是新数据），
/// 权重 `w = 0.5^(age/halflife)`，越新权重越高。
pub fn weighted_quantile(values: &[f64], q: f64, halflife_bars: usize) -> f64 {
    if values.is_empty() {
        return f64::NAN;
    }
    let halflife = halflife_bars.max(1) as f64;
    let n = values.len();
    let mut pairs: Vec<(f64, f64)> = values
        .iter()
        .enumerate()
        .map(|(i, &v)| {
            let age = (n - 1 - i) as f64;
            (v, 0.5f64.powf(age / halflife))
        })
        .collect();
    pairs.sort_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
    let total: f64 = pairs.iter().map(|p| p.1).sum();
    if !total.is_finite() || total <= 0.0 {
        return quantile(values, q);
    }
    let target = q.clamp(0.0, 1.0) * total;
    let mut acc = 0.0;
    for (v, w) in &pairs {
        acc += w;
        if acc >= target {
            return *v;
        }
    }
    pairs.last().map(|p| p.0).unwrap_or(f64::NAN)
}

fn has_confirmed_low(bars: &[Candle], target: f64, tol: f64, confirm: usize) -> bool {
    if confirm == 0 || bars.len() <= confirm * 2 {
        return false;
    }
    for i in confirm..bars.len() - confirm {
        if bars[i].low > target + tol {
            continue;
        }
        let window = &bars[i - confirm..=i + confirm];
        if window.iter().all(|b| bars[i].low <= b.low) {
            return true;
        }
    }
    false
}

fn has_confirmed_high(bars: &[Candle], target: f64, tol: f64, confirm: usize) -> bool {
    if confirm == 0 || bars.len() <= confirm * 2 {
        return false;
    }
    for i in confirm..bars.len() - confirm {
        if bars[i].high < target - tol {
            continue;
        }
        let window = &bars[i - confirm..=i + confirm];
        if window.iter().all(|b| bars[i].high >= b.high) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quantile_basic() {
        let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        assert!((quantile(&v, 0.0) - 1.0).abs() < 1e-9);
        assert!((quantile(&v, 0.5) - 3.0).abs() < 1e-9);
        assert!((quantile(&v, 1.0) - 5.0).abs() < 1e-9);
    }

    #[test]
    fn weighted_quantile_favors_recent_bars() {
        let v = vec![1.0, 2.0, 3.0, 4.0, 5.0];
        // 半衰期极短：最新一根 5 的权重压倒性，中位数被拉向 5。
        let decayed = weighted_quantile(&v, 0.5, 1);
        assert!((decayed - 5.0).abs() < 1e-9);
        // 半衰期极长（近似等权）时回到 3。
        let flat = weighted_quantile(&v, 0.5, 10_000);
        assert!((flat - 3.0).abs() < 1e-9);
    }

    #[test]
    fn forecast_shift_is_damped_and_gated() {
        let mut p = crate::types::tests_support::params();
        p.vwap_n = 20;
        p.extreme_lookback_bars = 20;
        p.extreme_confirm_bars = 1;
        p.band_containment_min = 0.0;
        p.touch_min = 0;
        p.band_max_bps = 100_000.0;
        p.trend_max = 100.0;
        p.forecast_min_confidence = 0.0;
        let candles: Vec<crate::types::Candle> = (0..40)
            .map(|i| {
                let close = 100.0 + i as f64 * 0.2;
                Candle {
                    ts_ms: i * 60_000,
                    open: close,
                    high: close + 0.3,
                    low: close - 0.3,
                    close,
                    volume: 10.0,
                }
            })
            .collect();
        let f = crate::features::compute(&candles, &p).expect("features");
        let s = build(&candles, &f, &p);
        let max_shift = p.forecast_max_shift_atr * f.atr;
        assert!(s.forecast_active);
        assert!(s.center_next.is_finite());
        assert!((s.center_next - s.center).abs() <= max_shift + 1e-9);
        assert!(s.center_next > s.center);
        assert!(s.hi_next > s.center_next);
        assert!(s.lo_next < s.center_next);

        // 置信度门槛抬高后不输出预测轨。
        p.forecast_min_confidence = 2.0;
        let gated = build(&candles, &f, &p);
        assert!(!gated.forecast_active);
        assert!(gated.center_next.is_nan());
    }
}
