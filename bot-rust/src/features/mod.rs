//! Feature 层：只负责把已收盘 K 线变成指标特征。
//!
//! 本层不产生任何交易决策，也不读取账户/仓位；纯函数、无 I/O。

use crate::types::{Candle, ResistanceBandParams};

#[derive(Debug, Clone, PartialEq)]
pub struct FeatureSet {
    pub close: f64,
    pub ema_fast: f64,
    pub ema_slow: f64,
    pub slope_ema: f64,
    pub macd_dif: f64,
    pub macd_dea: f64,
    pub macd_hist: f64,
    pub macd_hist_slope: f64,
    pub kdj_k: f64,
    pub kdj_d: f64,
    pub kdj_j: f64,
    pub kdj_cross: i8,
    pub atr: f64,
    pub atr_rank: f64,
    /// 最近一根 1m K 线的振幅百分比；由 orchestrator 在 15m 特征之后补入。
    pub range_1m_pct: f64,
    pub vol_ratio: f64,
    pub vwap: f64,
    pub obv_slope: f64,
    /// 最近 `shadow_sigma_n` 根的上影线/下影线/实体标准差。
    pub sigma_upper_shadow: f64,
    pub sigma_lower_shadow: f64,
    pub sigma_body: f64,
}

pub fn compute(candles: &[Candle], p: &ResistanceBandParams) -> Option<FeatureSet> {
    if candles.is_empty() {
        return None;
    }
    if p.ema_fast == 0
        || p.ema_slow == 0
        || p.macd_fast == 0
        || p.macd_slow == 0
        || p.macd_signal == 0
        || p.kdj_n == 0
        || p.atr_n == 0
        || p.atr_rank_n == 0
        || p.vol_ma_n == 0
        || p.vwap_n == 0
    {
        return None;
    }

    let min_bars = p
        .ema_slow
        .max(p.macd_slow + p.macd_signal)
        .max(p.kdj_n)
        .max(p.atr_rank_n)
        .max(p.vwap_n)
        + 5;
    if candles.len() < min_bars {
        return None;
    }

    let closes: Vec<f64> = candles.iter().map(|c| c.close).collect();
    let highs: Vec<f64> = candles.iter().map(|c| c.high).collect();
    let lows: Vec<f64> = candles.iter().map(|c| c.low).collect();
    let volumes: Vec<f64> = candles.iter().map(|c| c.volume).collect();

    let ema_fast_series = ema_series(&closes, p.ema_fast)?;
    let ema_slow_series = ema_series(&closes, p.ema_slow)?;
    let ema_fast = *ema_fast_series.last()?;
    let ema_slow = *ema_slow_series.last()?;

    let atr_series = atr_series(&highs, &lows, &closes, p.atr_n)?;
    let atr = *atr_series.last()?;
    if !atr.is_finite() || atr <= 0.0 {
        return None;
    }

    let macd_fast = ema_series(&closes, p.macd_fast)?;
    let macd_slow = ema_series(&closes, p.macd_slow)?;
    let dif_series: Vec<f64> = macd_fast
        .iter()
        .zip(macd_slow.iter())
        .map(|(a, b)| a - b)
        .collect();
    let dea_series = ema_series(&dif_series, p.macd_signal)?;
    let dif = *dif_series.last()?;
    let dea = *dea_series.last()?;
    let hist_series: Vec<f64> = dif_series
        .iter()
        .zip(dea_series.iter())
        .map(|(a, b)| a - b)
        .collect();
    let hist = *hist_series.last()?;

    let (kdj_k, kdj_d, kdj_j, kdj_cross) = kdj_last(&highs, &lows, &closes, p.kdj_n)?;

    let slope_ema = if closes.len() >= 4 {
        let prev = ema_fast_series[ema_fast_series.len() - 4];
        (ema_fast - prev) / (3.0 * atr)
    } else {
        0.0
    };
    let macd_hist_slope = if hist_series.len() >= 4 {
        let prev = hist_series[hist_series.len() - 4];
        ((hist - prev) / (0.1 * atr)).clamp(-1.0, 1.0)
    } else {
        0.0
    };

    // ATR 用 z-score 衡量"当前波动相对窗口均值偏了多少个标准差"，
    // 再映射到 0~1（logistic 近似正态 CDF），保留原有 0.95/0.60 阈值语义。
    let atr_z = z_score(&atr_series, *atr_series.last()?, p.atr_rank_n);
    let atr_rank = 1.0 / (1.0 + (-1.702 * atr_z).exp());
    let vol_ratio = {
        let n = p.vol_ma_n.min(volumes.len());
        let mean = volumes[volumes.len() - n..].iter().sum::<f64>() / n as f64;
        if mean > 0.0 {
            volumes[volumes.len() - 1] / mean
        } else {
            0.0
        }
    };
    let vwap = vwap_last(&candles[candles.len() - p.vwap_n..])?;
    let obv_slope = obv_slope(&closes, &volumes, 20);

    let sigma_n = p.shadow_sigma_n.max(2).min(candles.len());
    let slice = &candles[candles.len() - sigma_n..];
    let upper: Vec<f64> = slice
        .iter()
        .map(|c| (c.high - c.open.max(c.close)).max(0.0))
        .collect();
    let lower: Vec<f64> = slice
        .iter()
        .map(|c| (c.open.min(c.close) - c.low).max(0.0))
        .collect();
    let body: Vec<f64> = slice.iter().map(|c| (c.close - c.open).abs()).collect();

    Some(FeatureSet {
        close: closes[closes.len() - 1],
        ema_fast,
        ema_slow,
        slope_ema,
        macd_dif: dif,
        macd_dea: dea,
        macd_hist: hist,
        macd_hist_slope,
        kdj_k,
        kdj_d,
        kdj_j,
        kdj_cross,
        atr,
        atr_rank,
        range_1m_pct: 0.0,
        vol_ratio,
        vwap,
        obv_slope,
        sigma_upper_shadow: weighted_std(&upper, p.shadow_sigma_halflife),
        sigma_lower_shadow: weighted_std(&lower, p.shadow_sigma_halflife),
        sigma_body: weighted_std(&body, p.shadow_sigma_halflife),
    })
}

/// 指数加权标准差：越新的样本权重越高（半衰期按 K 线根数）。
fn weighted_std(values: &[f64], halflife: usize) -> f64 {
    let n = values.len();
    if n == 0 {
        return 0.0;
    }
    let hl = halflife.max(1) as f64;
    let weights: Vec<f64> = (0..n)
        .map(|i| 0.5f64.powf((n - 1 - i) as f64 / hl))
        .collect();
    let sw: f64 = weights.iter().sum();
    if sw <= 0.0 {
        return 0.0;
    }
    let mean = values
        .iter()
        .zip(&weights)
        .map(|(v, w)| v * w)
        .sum::<f64>()
        / sw;
    let var = values
        .iter()
        .zip(&weights)
        .map(|(v, w)| w * (v - mean) * (v - mean))
        .sum::<f64>()
        / sw;
    var.sqrt()
}

pub(crate) fn ema_series(values: &[f64], period: usize) -> Option<Vec<f64>> {
    if values.is_empty() || period == 0 || values.len() < period {
        return None;
    }
    let alpha = 2.0 / (period as f64 + 1.0);
    let mut out = Vec::with_capacity(values.len());
    let mut prev = values[0];
    out.push(prev);
    for v in values.iter().skip(1) {
        prev = alpha * v + (1.0 - alpha) * prev;
        out.push(prev);
    }
    Some(out)
}

fn atr_series(highs: &[f64], lows: &[f64], closes: &[f64], period: usize) -> Option<Vec<f64>> {
    let n = highs.len();
    if n == 0 || period == 0 || lows.len() != n || closes.len() != n {
        return None;
    }
    let mut tr = Vec::with_capacity(n);
    tr.push(highs[0] - lows[0]);
    for i in 1..n {
        let a = highs[i] - lows[i];
        let b = (highs[i] - closes[i - 1]).abs();
        let c = (lows[i] - closes[i - 1]).abs();
        tr.push(a.max(b).max(c));
    }
    let mut out = Vec::with_capacity(n);
    let mut prev = tr[0];
    out.push(prev);
    for value in tr.iter().skip(1) {
        prev = (prev * (period as f64 - 1.0) + value) / period as f64;
        out.push(prev);
    }
    Some(out)
}

fn kdj_last(highs: &[f64], lows: &[f64], closes: &[f64], n: usize) -> Option<(f64, f64, f64, i8)> {
    let len = closes.len();
    if len < n || highs.len() != len || lows.len() != len {
        return None;
    }
    let mut k = 50.0;
    let mut d = 50.0;
    let mut prev_k = k;
    let mut prev_d = d;
    let mut j = 50.0;
    for i in (n - 1)..len {
        let hh = highs[i + 1 - n..=i]
            .iter()
            .cloned()
            .fold(f64::NEG_INFINITY, f64::max);
        let ll = lows[i + 1 - n..=i]
            .iter()
            .cloned()
            .fold(f64::INFINITY, f64::min);
        let rsv = if hh > ll {
            (closes[i] - ll) / (hh - ll) * 100.0
        } else {
            50.0
        };
        prev_k = k;
        prev_d = d;
        k = 2.0 / 3.0 * k + 1.0 / 3.0 * rsv;
        d = 2.0 / 3.0 * d + 1.0 / 3.0 * k;
        j = 3.0 * k - 2.0 * d;
    }
    let cross = if k > d && prev_k <= prev_d {
        1
    } else if k < d && prev_k >= prev_d {
        -1
    } else {
        0
    };
    Some((k, d, j, cross))
}

fn z_score(series: &[f64], value: f64, window: usize) -> f64 {
    let n = window.min(series.len());
    if n < 2 {
        return 0.0;
    }
    let slice = &series[series.len() - n..];
    let mean = slice.iter().sum::<f64>() / n as f64;
    let var = slice.iter().map(|x| (x - mean) * (x - mean)).sum::<f64>() / n as f64;
    let std = var.sqrt();
    if !std.is_finite() || std <= 1e-12 {
        return 0.0;
    }
    (value - mean) / std
}

fn vwap_last(candles: &[Candle]) -> Option<f64> {
    let mut pv = 0.0;
    let mut vol = 0.0;
    for c in candles {
        let typical = (c.high + c.low + c.close) / 3.0;
        pv += typical * c.volume;
        vol += c.volume;
    }
    if vol > 0.0 {
        Some(pv / vol)
    } else {
        None
    }
}

fn obv_slope(closes: &[f64], volumes: &[f64], window: usize) -> f64 {
    let n = closes.len().min(volumes.len());
    if n < 2 {
        return 0.0;
    }
    let mut obv = Vec::with_capacity(n);
    let mut acc = 0.0;
    obv.push(acc);
    for i in 1..n {
        if closes[i] > closes[i - 1] {
            acc += volumes[i];
        } else if closes[i] < closes[i - 1] {
            acc -= volumes[i];
        }
        obv.push(acc);
    }
    let look = window.min(n - 1);
    if look == 0 {
        return 0.0;
    }
    let mean_vol = volumes[n - look..].iter().sum::<f64>() / look as f64;
    if mean_vol <= 0.0 {
        return 0.0;
    }
    (obv[n - 1] - obv[n - 1 - look]) / (mean_vol * look as f64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candle(close: f64) -> Candle {
        Candle {
            ts_ms: 0,
            open: close,
            high: close + 1.0,
            low: close - 1.0,
            close,
            volume: 10.0,
        }
    }

    fn params() -> ResistanceBandParams {
        ResistanceBandParams {
            enabled: true,
            ema_fast: 3,
            ema_slow: 5,
            macd_fast: 3,
            macd_slow: 5,
            macd_signal: 2,
            kdj_n: 3,
            atr_n: 3,
            atr_rank_n: 5,
            vol_spike_1m_pct: 1.0,
            vol_ma_n: 3,
            vwap_n: 5,
            k_atr: 1.0,
            k_sigma: 1.0,
            band_min_bps: 1.0,
            band_max_bps: 10000.0,
            band_center_follow: 0.0,
            band_containment_min: 0.5,
            touch_min: 1,
            skew_norm: 1.0,
            trend_max: 10.0,
            anchor_mode: "extreme".into(),
            extreme_lookback_bars: 5,
            extreme_quantile: 0.05,
            extreme_confirm_bars: 1,
            extreme_decay_halflife: 32,
            ext_buffer_atr: 0.05,
            ext_min_dist_w: 0.1,
            ext_max_dist_w: 10.0,
            ext_min_gap_atr: 0.1,
            ext_trend_asym: 0.0,
            shadow_sigma_n: 32,
            shadow_sigma_halflife: 16,
            shadow_sigma_mult: 1.0,
            forecast_frac: 0.25,
            forecast_max_shift_atr: 0.6,
            forecast_min_confidence: 0.55,
            forecast_tail_n: 8,
            skew_atr: 0.5,
            counter_min_er: 0.4,
            grad_step_frac: 0.125,
            grad_min_depth_atr: 0.15,
            grad_er_strong: 0.5,
            grad_er_weak: 0.3,
            trend_er_n: 32,
            counter_swing_buffer_atr: 0.25,
            grad_add_rungs: 2,
            tp_levels: 3,
            tp_min_profit_bps: 12.0,
            tp_step_atr: 0.5,
            tp_requote_ms: 30_000,
            tp_requote_bps: 5.0,
            entry_ext_depth_atr: 0.35,
            entry_ext_inside_atr: 0.15,
            entry_center_z: 1.0,
            entry_zone_lo: 0.8,
            entry_zone_hi: 1.15,
            entry_sigma_frac: 0.18,
            min_entry_score: 0.6,
            fail_z: 2.1,
            secondary_size_frac: 0.3,
            levels_per_rung: 3,
            rung_gap_atr: 0.45,
            rung_sigma_frac: 0.12,
            rung_zone_half_atr: 0.18,
            rung_count: 4,
            rung_base_margin_usdt: 5.0,
            rung_budget_multiple: 1.0,
            max_symbol_margin_usdt: 30.0,
            max_gross_margin_usdt: 45.0,
            max_level_notional_usdt: 10.0,
            max_spread_bps: 8.0,
            loss_reduce_roe_1: 20.0,
            loss_reduce_roe_2: 40.0,
            loss_reduce_roe_3: 60.0,
            loss_reduce_frac: 0.3333,
            profit_take_roe: 80.0,
            lock_trigger_roe: 12.0,
            hedge_ratio: 0.5,
            max_hedge_ratio: 0.6,
            lock_slices: 2,
            lock_slice_1_frac: 0.6,
            lock_add_atr: 0.25,
            lock_cost_multiple: 2.0,
            lock_fee_bps: 8.0,
            lock_funding_bps: 2.0,
            max_lock_slippage_bps: 15.0,
            unlock_confirm_bars: 2,
            unlock_1_frac: 0.5,
            lock_max_bars: 60,
            hard_stop_roe: 18.0,
            reentry_cooldown_s: 900,
            micro_enabled: true,
            micro_ema_fast: 8,
            micro_ema_slow: 21,
            micro_atr_n: 14,
            micro_shift_atr: 0.25,
            micro_clamp_lo_atr: 0.20,
            micro_clamp_hi_atr: 0.50,
            micro_requote_atr: 0.05,
            breakout_confirm_bars: 2,
            breakout_buffer_atr: 0.25,
            breakout_vol_ratio: 1.5,
            breakout_retest_depth_atr: 0.20,
            breakout_fail_atr: 0.80,
            breakout_quality_min_eff: 0.20,
            breakout_quality_max_bar_atr: 3.0,
            breakout_quality_size_frac: 0.5,
            time_stall_enabled: true,
            time_stall_minutes: 30.0,
        }
    }

    #[test]
    fn computes_features_on_flat_series() {
        let candles: Vec<Candle> = (0..30).map(|_| candle(100.0)).collect();
        let f = compute(&candles, &params()).expect("features");
        assert!((f.ema_fast - 100.0).abs() < 1e-9);
        assert!((f.ema_slow - 100.0).abs() < 1e-9);
        assert!(f.atr > 0.0);
        assert!((f.vwap - 100.0).abs() < 1e-9);
    }

    #[test]
    fn computes_shadow_and_body_sigma() {
        let mut candles = Vec::new();
        for i in 0..40 {
            candles.push(if i % 2 == 0 {
                Candle {
                    ts_ms: i as i64,
                    open: 100.0,
                    high: 104.0,
                    low: 97.0,
                    close: 101.0,
                    volume: 10.0,
                }
            } else {
                Candle {
                    ts_ms: i as i64,
                    open: 100.0,
                    high: 101.0,
                    low: 99.0,
                    close: 100.0,
                    volume: 10.0,
                }
            });
        }
        let f = compute(&candles, &params()).expect("features");
        // 时间加权后 [3,1] 交替的 σ 仍在 1.0 附近，实体 σ 在 0.5 附近。
        assert!((f.sigma_upper_shadow - 1.0).abs() < 0.15);
        assert!((f.sigma_lower_shadow - 1.0).abs() < 0.15);
        assert!((f.sigma_body - 0.5).abs() < 0.1);
    }

    #[test]
    fn sigma_weights_recent_candles_more() {
        // 前 31 根无影线，最后一根上影线 10 → 加权后应明显高于等权 σ（≈1.74）。
        let mut candles = Vec::new();
        for i in 0..32 {
            candles.push(Candle {
                ts_ms: i as i64,
                open: 100.0,
                high: if i == 31 { 110.0 } else { 100.0 },
                low: 100.0,
                close: 100.0,
                volume: 10.0,
            });
        }
        let f = compute(&candles, &params()).expect("features");
        assert!(f.sigma_upper_shadow > 1.9);
        assert!((f.sigma_lower_shadow).abs() < 1e-9);
    }

    #[test]
    fn returns_none_with_few_candles() {
        let candles: Vec<Candle> = (0..3).map(|_| candle(100.0)).collect();
        assert!(compute(&candles, &params()).is_none());
    }
}
