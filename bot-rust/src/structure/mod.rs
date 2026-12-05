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
    /// 最近 trend_er_n 根 15m 的方向效率比（0~1），越大越像单边梯度。
    pub trend_er: f64,
    /// 梯度模式：ER ≥ grad_er_weak 时启用摆动高低点回撤阶梯。
    pub gradient_active: bool,
    /// 摆动区间（Donchian，extreme_lookback_bars）的最高/最低价。
    pub swing_hi: f64,
    pub swing_lo: f64,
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
        trend_er: 0.0,
        gradient_active: false,
        swing_hi: f64::NAN,
        swing_lo: f64::NAN,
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
    // 阻力带中枢 = EMA 快慢均线中值，再按比例向现价靠拢以降低趋势滞后。
    let center_ema = (f.ema_fast + f.ema_slow) / 2.0;
    let follow = p.band_center_follow.clamp(0.0, 1.0);
    let center = center_ema + follow * (f.close - center_ema);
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

    let ext_n = p.extreme_lookback_bars;
    if ext_n == 0 || candles.len() < ext_n {
        out.invalid_reason = Some("band_no_extreme".into());
        return out;
    }
    let start = candles.len() - ext_n;
    let ext_slice = &candles[start..];
    let lows: Vec<f64> = ext_slice.iter().map(|c| c.low).collect();
    let highs: Vec<f64> = ext_slice.iter().map(|c| c.high).collect();
    // 去趋势重锚：先把窗口内每根高低点换算到「当前中枢」坐标系
    // （减去当时的 EMA 快慢中值，再加回当前中枢），再取加权分位。
    // 趋势中逆势侧轨道因此随趋势上移/下移，不再被旧极值锚死。
    let basis = ema_mid_series(candles, p);
    let adjust = |values: &[f64]| -> Vec<f64> {
        match &basis {
            Some(series) => values
                .iter()
                .enumerate()
                .map(|(i, v)| v - series[start + i] + center)
                .collect(),
            None => values.to_vec(),
        }
    };
    let adjusted_lows = adjust(&lows);
    let adjusted_highs = adjust(&highs);
    let q = p.extreme_quantile.clamp(0.0, 1.0);
    let extreme_lo_raw = weighted_quantile(&adjusted_lows, q, p.extreme_decay_halflife);
    let extreme_hi_raw = weighted_quantile(&adjusted_highs, 1.0 - q, p.extreme_decay_halflife);
    // 趋势效率比（ER）：净位移 / 路径长度，识别“梯度涨跌”。
    // 只取最近 trend_er_n 根，避免把很久以前的趋势算进来。
    let er_n = p.trend_er_n.max(2).min(candles.len());
    let trend_er = efficiency_ratio(&candles[candles.len() - er_n..]);
    // 趋势不对称：上涨时下轨贴近、上轨外扩，下跌镜像。
    // 极值轨允许进入主带，但绝不越过中枢：lo ≤ center ≤ hi。
    let min_gap = p.ext_min_gap_atr.max(0.0) * f.atr;
    let dir = if f.slope_ema > 0.0 {
        1.0
    } else if f.slope_ema < 0.0 {
        -1.0
    } else {
        0.0
    };
    let trend_asym = dir * trend_er.clamp(0.0, 1.0) * p.ext_trend_asym.max(0.0);
    let delta = trend_asym * f.atr;
    // 顺势侧最多贴近到 gap_near；逆势侧至少外扩到 gap_far。
    let gap_near = (min_gap - delta.abs()).max(0.1 * f.atr);
    let gap_far = min_gap + delta.abs();
    let extreme_lo = if delta >= 0.0 {
        extreme_lo_raw.max(f.close - gap_near).min(center)
    } else {
        extreme_lo_raw.min(f.close - gap_far)
    };
    let extreme_hi = if delta <= 0.0 {
        extreme_hi_raw.min(f.close + gap_near).max(center)
    } else {
        extreme_hi_raw.max(f.close + gap_far)
    };

    let tol = 0.05 * (extreme_hi_raw - extreme_lo_raw).abs().max(f.atr);
    let confirmed_lo = has_confirmed_low(&adjusted_lows, extreme_lo_raw, tol, p.extreme_confirm_bars);
    let confirmed_hi =
        has_confirmed_high(&adjusted_highs, extreme_hi_raw, tol, p.extreme_confirm_bars);

    let d_lo = (center - extreme_lo) / width;
    let d_hi = (extreme_hi - center) / width;
    let extreme_lo_valid = confirmed_lo
        && d_lo >= p.ext_min_dist_w
        && d_lo <= p.ext_max_dist_w;
    let extreme_hi_valid = confirmed_hi
        && d_hi >= p.ext_min_dist_w
        && d_hi <= p.ext_max_dist_w;

    let gradient_active = trend_er >= p.grad_er_weak;
    // 摆动区间：Donchian 高低点，用于梯度回撤阶梯（1/8、1/4 …）。
    let swing_hi = highs
        .iter()
        .cloned()
        .fold(f64::NEG_INFINITY, f64::max);
    let swing_lo = lows.iter().cloned().fold(f64::INFINITY, f64::min);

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
    // 预测轨跟随最近尾部窗口的极值 + 影线σ，但不缩进中枢以内：
    // 极值一更新轨道就跟着修正，避免用整条带宽度做慢速外推。
    let tail = &recent[n - h..];
    // 极值用更短的独立窗口，波动骤增后不会拖到整段 vwap_n 才修正。
    let rail_n = p.forecast_tail_n.max(2).min(n);
    let rail_tail = &recent[n - rail_n..];
    let tail_high = rail_tail
        .iter()
        .map(|c| c.high)
        .fold(f64::NEG_INFINITY, f64::max);
    let tail_low = rail_tail
        .iter()
        .map(|c| c.low)
        .fold(f64::INFINITY, f64::min);
    let sigma_up = p.shadow_sigma_mult.max(0.0) * f.sigma_upper_shadow;
    let sigma_down = p.shadow_sigma_mult.max(0.0) * f.sigma_lower_shadow;
    let pad = 0.1 * f.atr;
    let hi_next = tail_high.max(center_next) + sigma_up + pad;
    let lo_next = tail_low.min(center_next) - sigma_down - pad;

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

    // 趋势过强：现价与预测下一段都偏离 EMA9（ema_fast）超过 trend_max 个 ATR，且同向。
    // 预测轨不可用时退化为只看现价，避免因缺少外推而放行。
    let next_ref = if forecast_active { center_next } else { f.close };
    let dev_now = (f.close - f.ema_fast) / f.atr;
    let dev_next = (next_ref - f.ema_fast) / f.atr;
    let trend_strength = if dev_now * dev_next > 0.0 {
        dev_now.abs().min(dev_next.abs())
    } else {
        0.0
    };

    let width_bps = 2.0 * width / center * 10000.0;
    let mut invalid_reason = None;
    // 不再用包含率/触及次数否决结构：入场带已改为极值轨与预测轨之间的限价区间。
    if width_bps < p.band_min_bps || width_bps > p.band_max_bps {
        invalid_reason = Some("band_bad_width_bps".into());
    } else if !gradient_active && trend_strength > p.trend_max {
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
    out.trend_er = trend_er;
    out.gradient_active = gradient_active;
    out.swing_hi = swing_hi;
    out.swing_lo = swing_lo;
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

/// 方向效率比：|净位移| / Σ|逐根位移|，范围 0~1。
fn efficiency_ratio(bars: &[Candle]) -> f64 {
    if bars.len() < 2 {
        return 0.0;
    }
    let path: f64 = bars
        .windows(2)
        .map(|w| (w[1].close - w[0].close).abs())
        .sum();
    if !path.is_finite() || path <= 1e-12 {
        return 0.0;
    }
    ((bars[bars.len() - 1].close - bars[0].close).abs() / path).clamp(0.0, 1.0)
}

/// 去趋势基线：窗口内每根 K 线的 EMA 快慢中值，与带中枢同源。
fn ema_mid_series(candles: &[Candle], p: &ResistanceBandParams) -> Option<Vec<f64>> {
    let closes: Vec<f64> = candles.iter().map(|c| c.close).collect();
    let fast = crate::features::ema_series(&closes, p.ema_fast)?;
    let slow = crate::features::ema_series(&closes, p.ema_slow)?;
    Some(
        fast.iter()
            .zip(slow.iter())
            .map(|(a, b)| (a + b) / 2.0)
            .collect(),
    )
}

fn has_confirmed_low(lows: &[f64], target: f64, tol: f64, confirm: usize) -> bool {
    if confirm == 0 || lows.len() <= confirm * 2 {
        return false;
    }
    for i in confirm..lows.len() - confirm {
        if lows[i] > target + tol {
            continue;
        }
        if lows[i - confirm..=i + confirm].iter().all(|&v| lows[i] <= v) {
            return true;
        }
    }
    false
}

fn has_confirmed_high(highs: &[f64], target: f64, tol: f64, confirm: usize) -> bool {
    if confirm == 0 || highs.len() <= confirm * 2 {
        return false;
    }
    for i in confirm..highs.len() - confirm {
        if highs[i] < target - tol {
            continue;
        }
        if highs[i - confirm..=i + confirm]
            .iter()
            .all(|&v| highs[i] >= v)
        {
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

        // 预测轨应包住短窗口极值，且不缩进中枢以内。
        let rail_n = p.forecast_tail_n.max(2).min(candles.len());
        let rail_tail = &candles[candles.len() - rail_n..];
        let tail_high = rail_tail
            .iter()
            .map(|c| c.high)
            .fold(f64::NEG_INFINITY, f64::max);
        let tail_low = rail_tail
            .iter()
            .map(|c| c.low)
            .fold(f64::INFINITY, f64::min);
        assert!(s.hi_next >= tail_high - 1e-9);
        assert!(s.lo_next <= tail_low + 1e-9);
        assert!(s.hi_next > s.lo_next);

        // 置信度门槛抬高后不输出预测轨。
        p.forecast_min_confidence = 2.0;
        let gated = build(&candles, &f, &p);
        assert!(!gated.forecast_active);
        assert!(gated.center_next.is_nan());
    }

    #[test]
    fn efficiency_ratio_and_gradient_mode() {
        let mut p = crate::types::tests_support::params();
        p.vwap_n = 20;
        p.extreme_lookback_bars = 20;
        p.extreme_confirm_bars = 1;
        p.band_containment_min = 0.0;
        p.touch_min = 0;
        p.band_max_bps = 100_000.0;
        p.trend_max = 100.0;
        p.trend_er_n = 10;
        p.grad_er_weak = 0.3;
        let mk = |i: usize, close: f64| Candle {
            ts_ms: i as i64 * 60_000,
            open: close,
            high: close + 0.3,
            low: close - 0.3,
            close,
            volume: 10.0,
        };
        // 单边上涨：ER ≈ 1，进入梯度模式。
        let up: Vec<Candle> = (0..30).map(|i| mk(i, 100.0 + i as f64 * 0.5)).collect();
        let f_up = crate::features::compute(&up, &p).expect("features");
        let s_up = build(&up, &f_up, &p);
        assert!(s_up.trend_er > 0.99);
        assert!(s_up.gradient_active);
        assert!((s_up.swing_hi - (100.0 + 29.0 * 0.5 + 0.3)).abs() < 1e-9);
        // 摆动区间只取 extreme_lookback_bars（最近 20 根）。
        assert!((s_up.swing_lo - (100.0 + 10.0 * 0.5 - 0.3)).abs() < 1e-9);

        // 来回震荡：ER 低，不进入梯度模式。
        let chop: Vec<Candle> = (0..30)
            .map(|i| mk(i, if i % 2 == 0 { 100.0 } else { 100.5 }))
            .collect();
        let f_chop = crate::features::compute(&chop, &p).expect("features");
        let s_chop = build(&chop, &f_chop, &p);
        assert!(s_chop.trend_er < 0.2);
        assert!(!s_chop.gradient_active);
    }

    fn ext_params() -> ResistanceBandParams {
        let mut p = crate::types::tests_support::params();
        p.vwap_n = 20;
        p.extreme_lookback_bars = 20;
        p.extreme_confirm_bars = 1;
        p.band_containment_min = 0.0;
        p.touch_min = 0;
        p.band_max_bps = 100_000.0;
        p.trend_max = 100.0;
        p.ext_min_dist_w = 0.0;
        p.ext_max_dist_w = 100.0;
        p
    }

    fn mk_candle(i: usize, close: f64) -> Candle {
        Candle {
            ts_ms: i as i64 * 60_000,
            open: close,
            high: close + 0.3,
            low: close - 0.3,
            close,
            volume: 10.0,
        }
    }

    #[test]
    fn extreme_rails_are_detrended_in_uptrend() {
        // 关掉夹紧，只验证去趋势：旧算法下轨会停在 20 根前的低位（约数十 ATR），
        // 去趋势后应被抬到现价附近。
        let mut p = ext_params();
        p.ext_min_gap_atr = 0.0;
        let up: Vec<Candle> = (0..40).map(|i| mk_candle(i, 100.0 + i as f64 * 0.5)).collect();
        let f = crate::features::compute(&up, &p).expect("features");
        let s = build(&up, &f, &p);
        let gap_lo = (f.close - s.extreme_lo) / f.atr;
        let gap_hi = (s.extreme_hi - f.close) / f.atr;
        assert!(gap_lo.is_finite() && gap_hi.is_finite());
        assert!(gap_lo < 5.0, "下轨仍滞后: {gap_lo:.2} ATR");
        assert!(gap_hi > 0.0, "上轨应在现价上方: {gap_hi:.2} ATR");

        // 下跌镜像：上轨不应被旧高点锚死。
        let down: Vec<Candle> = (0..40)
            .map(|i| mk_candle(i, 120.0 - i as f64 * 0.5))
            .collect();
        let f_dn = crate::features::compute(&down, &p).expect("features");
        let s_dn = build(&down, &f_dn, &p);
        let gap_hi_dn = (s_dn.extreme_hi - f_dn.close) / f_dn.atr;
        assert!(gap_hi_dn < 5.0, "上轨仍滞后: {gap_hi_dn:.2} ATR");
    }

    #[test]
    fn band_center_follows_price_in_trend() {
        let mut p = ext_params();
        let up: Vec<Candle> = (0..40).map(|i| mk_candle(i, 100.0 + i as f64 * 0.5)).collect();
        let f = crate::features::compute(&up, &p).expect("features");

        p.band_center_follow = 0.0;
        let s0 = build(&up, &f, &p);
        p.band_center_follow = 0.6;
        let s1 = build(&up, &f, &p);

        let lag0 = f.close - s0.center;
        let lag1 = f.close - s1.center;
        assert!(lag0 > 0.0);
        assert!(lag1 < lag0 * 0.5, "带中枢未跟随现价: {lag0:.3} -> {lag1:.3}");
        // 上下轨仍关于新中枢对称。
        assert!(((s1.hi - s1.center) - (s1.center - s1.lo)).abs() < 1e-9);
    }

    #[test]
    fn extreme_rails_never_cross_center() {
        // 极值轨允许进入主带，但必须在正确一侧：lo ≤ center ≤ hi，
        // 且不能挂到现价的反向（买在现价上方 / 卖在现价下方）。
        let mut p = ext_params();
        p.ext_min_gap_atr = 1.2;
        p.ext_trend_asym = 1.5;

        let chop: Vec<Candle> = (0..40)
            .map(|i| mk_candle(i, if i % 2 == 0 { 100.0 } else { 100.5 }))
            .collect();
        let up: Vec<Candle> = (0..40).map(|i| mk_candle(i, 100.0 + i as f64 * 0.5)).collect();
        let down: Vec<Candle> = (0..40)
            .map(|i| mk_candle(i, 120.0 - i as f64 * 0.5))
            .collect();
        for candles in [chop, up, down] {
            let f = crate::features::compute(&candles, &p).expect("features");
            let s = build(&candles, &f, &p);
            assert!(s.extreme_lo <= s.center + 1e-9, "下轨越过中枢");
            assert!(s.extreme_hi >= s.center - 1e-9, "上轨越过中枢");
            assert!(s.extreme_lo < f.close, "下轨挂到现价上方");
            assert!(s.extreme_hi > f.close, "上轨挂到现价下方");
        }
    }

    #[test]
    fn extreme_rails_are_asymmetric_in_trend() {
        let build_with = |asym: f64, candles: &[Candle]| -> (f64, f64) {
            let mut pp = ext_params();
            pp.ext_min_dist_w = 0.55;
            pp.ext_max_dist_w = 1.45;
            pp.ext_min_gap_atr = 0.3;
            pp.ext_trend_asym = asym;
            let ff = crate::features::compute(candles, &pp).expect("features");
            let ss = build(candles, &ff, &pp);
            (ff.close - ss.extreme_lo, ss.extreme_hi - ff.close)
        };

        // 强势上涨：下轨更贴合现价，上轨更远。
        let up: Vec<Candle> = (0..40).map(|i| mk_candle(i, 100.0 + i as f64 * 0.5)).collect();
        let (lo_sym, hi_sym) = build_with(0.0, &up);
        let (lo_asym, hi_asym) = build_with(1.0, &up);
        assert!(lo_asym <= lo_sym + 1e-9, "下轨未贴合: {lo_sym} -> {lo_asym}");
        assert!(hi_asym >= hi_sym - 1e-9, "上轨未外扩: {hi_sym} -> {hi_asym}");

        // 强势下跌镜像：上轨更贴合现价，下轨更远。
        let down: Vec<Candle> = (0..40)
            .map(|i| mk_candle(i, 120.0 - i as f64 * 0.5))
            .collect();
        let (lo_sym_dn, hi_sym_dn) = build_with(0.0, &down);
        let (lo_asym_dn, hi_asym_dn) = build_with(1.0, &down);
        assert!(
            lo_asym_dn >= lo_sym_dn - 1e-9,
            "下跌时下轨未外扩: {lo_sym_dn} -> {lo_asym_dn}"
        );
        assert!(
            hi_asym_dn <= hi_sym_dn + 1e-9,
            "下跌时上轨未贴合: {hi_sym_dn} -> {hi_asym_dn}"
        );
    }
}
