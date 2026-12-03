//! 默认入场策略：阻力带 + 极值轨。
//!
//! 未来重构只需新增一个 `EntryPolicy` 实现，不改 ladder / risk / 执行层。

use crate::entry::{primary_side, EntryContext, EntryDecision, EntryPolicy};
use crate::features::FeatureSet;
use crate::regime::Regime;
use crate::structure::MarketStructure;
use crate::types::{ResistanceBandParams, Side};

#[derive(Debug, Default, Clone, Copy)]
pub struct BandV1Policy;

impl EntryPolicy for BandV1Policy {
    fn evaluate_side(
        &self,
        side: Side,
        f: &FeatureSet,
        s: &MarketStructure,
        ctx: &EntryContext,
        p: &ResistanceBandParams,
    ) -> Option<EntryDecision> {
        if !s.valid || !f.atr.is_finite() || f.atr <= 0.0 || s.width <= 0.0 {
            return None;
        }
        if ctx.regime != Regime::Range {
            return breakout_decision(side, f, s, ctx, p);
        }
        if f.atr_rank > 0.95 {
            return None;
        }

        let primary = primary_side(f);
        let is_secondary = matches!(primary, Some(p) if p != side);

        let (mut anchor, sigma, mut zone_lo, mut zone_hi) =
            if p.anchor_mode == "extreme" && s.forecast_active {
                // 预测轨优先：在窗口尾部方向已明朗时，用外推的下一轨提前挂单。
                match side {
                    Side::Long => {
                        let anchor = s.lo_next;
                        let sigma = p.entry_sigma_frac * s.width;
                        let lo = anchor - p.entry_ext_depth_atr * f.atr;
                        let hi = anchor + p.entry_ext_inside_atr * f.atr;
                        (anchor, sigma, lo, hi)
                    }
                    Side::Short => {
                        let anchor = s.hi_next;
                        let sigma = p.entry_sigma_frac * s.width;
                        let lo = anchor - p.entry_ext_inside_atr * f.atr;
                        let hi = anchor + p.entry_ext_depth_atr * f.atr;
                        (anchor, sigma, lo, hi)
                    }
                }
            } else if p.anchor_mode == "extreme" {
                match side {
                    Side::Long => {
                        if !s.extreme_lo_valid {
                            return None;
                        }
                        let anchor = s.extreme_lo;
                        let sigma = p.entry_sigma_frac * s.width;
                        let lo = anchor - p.entry_ext_depth_atr * f.atr;
                        let hi = anchor + p.entry_ext_inside_atr * f.atr;
                        (anchor, sigma, lo, hi)
                    }
                    Side::Short => {
                        if !s.extreme_hi_valid {
                            return None;
                        }
                        let anchor = s.extreme_hi;
                        let sigma = p.entry_sigma_frac * s.width;
                        let lo = anchor - p.entry_ext_inside_atr * f.atr;
                        let hi = anchor + p.entry_ext_depth_atr * f.atr;
                        (anchor, sigma, lo, hi)
                    }
                }
            } else {
            match side {
                Side::Long => {
                    let anchor = s.center - p.entry_center_z * s.width;
                    let lo = s.center - p.entry_zone_hi * s.width;
                    let hi = s.center - p.entry_zone_lo * s.width;
                    (anchor, p.entry_sigma_frac * s.width, lo, hi)
                }
                Side::Short => {
                    let anchor = s.center + p.entry_center_z * s.width;
                    let lo = s.center + p.entry_zone_lo * s.width;
                    let hi = s.center + p.entry_zone_hi * s.width;
                    (anchor, p.entry_sigma_frac * s.width, lo, hi)
                }
            }
        };

        apply_micro(&mut anchor, &mut zone_lo, &mut zone_hi, ctx, p);

        if !(zone_lo < zone_hi) || !anchor.is_finite() || anchor <= 0.0 {
            return None;
        }

        // 趋势/动量强反向否决。
        match side {
            Side::Long => {
                if f.ema_fast < f.ema_slow && f.slope_ema < -0.5 {
                    return None;
                }
                if f.macd_hist < 0.0 && f.macd_hist.abs() > 0.5 * f.atr {
                    return None;
                }
                if f.close < s.center - p.fail_z * s.width {
                    return None;
                }
            }
            Side::Short => {
                if f.ema_fast > f.ema_slow && f.slope_ema > 0.5 {
                    return None;
                }
                if f.macd_hist > 0.0 && f.macd_hist.abs() > 0.5 * f.atr {
                    return None;
                }
                if f.close > s.center + p.fail_z * s.width {
                    return None;
                }
            }
        }

        let edge_bps = (zone_hi - zone_lo) / anchor * 10000.0;
        if edge_bps < p.min_edge_bps + ctx.fee_bps {
            return None;
        }

        let score = score_for(side, f, s, ctx.mark, anchor);

        let required = p.min_entry_score + if is_secondary { 0.05 } else { 0.0 };
        if score < required {
            return None;
        }

        let budget = if is_secondary {
            ctx.budget_margin_usdt * p.secondary_size_frac
        } else {
            ctx.budget_margin_usdt
        };
        if budget <= 0.0 {
            return None;
        }

        Some(EntryDecision {
            side,
            anchor,
            sigma,
            zone_lo,
            zone_hi,
            score,
            budget_margin_usdt: budget,
            is_secondary,
            reason: format!(
                "band_entry_{}{}",
                match side {
                    Side::Long => "long",
                    Side::Short => "short",
                },
                if is_secondary { "_secondary" } else { "" }
            ),
        })
    }

    fn evaluate_add(
        &self,
        side: Side,
        rung_index: usize,
        f: &FeatureSet,
        s: &MarketStructure,
        ctx: &EntryContext,
        p: &ResistanceBandParams,
    ) -> Option<EntryDecision> {
        if rung_index < 2 || rung_index > p.rung_count {
            return None;
        }
        if !s.valid || f.atr_rank > 0.90 || s.width <= 0.0 || f.atr <= 0.0 {
            return None;
        }
        if let Some(primary) = primary_side(f) {
            if primary != side {
                return None;
            }
        }
        match side {
            Side::Long => {
                if !s.extreme_lo_valid
                    || (f.ema_fast < f.ema_slow && f.slope_ema < -0.5)
                    || (f.macd_hist < 0.0 && f.macd_hist.abs() > 0.5 * f.atr)
                {
                    return None;
                }
            }
            Side::Short => {
                if !s.extreme_hi_valid
                    || (f.ema_fast > f.ema_slow && f.slope_ema > 0.5)
                    || (f.macd_hist > 0.0 && f.macd_hist.abs() > 0.5 * f.atr)
                {
                    return None;
                }
            }
        }

        let gap = (rung_index - 1) as f64 * p.rung_gap_atr * f.atr;
        let (anchor, zone_lo, zone_hi) = match side {
            Side::Long => {
                let anchor = s.extreme_lo - gap;
                let half = p.rung_zone_half_atr * f.atr;
                (anchor, anchor - half, anchor + half)
            }
            Side::Short => {
                let anchor = s.extreme_hi + gap;
                let half = p.rung_zone_half_atr * f.atr;
                (anchor, anchor - half, anchor + half)
            }
        };
        if !(zone_lo < zone_hi) || anchor <= 0.0 {
            return None;
        }
        let score = score_for(side, f, s, ctx.mark, anchor);
        if score < p.min_entry_score - 0.05 {
            return None;
        }

        Some(EntryDecision {
            side,
            anchor,
            sigma: p.rung_sigma_frac * s.width,
            zone_lo,
            zone_hi,
            score,
            budget_margin_usdt: ctx.budget_margin_usdt,
            is_secondary: false,
            reason: format!(
                "band_rung_{}_{}",
                rung_index,
                match side {
                    Side::Long => "long",
                    Side::Short => "short",
                }
            ),
        })
    }
}

/// 突破确认后的顺势回踩入场：只允许顺势侧，评分固定 0.75。
fn breakout_decision(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    ctx: &EntryContext,
    p: &ResistanceBandParams,
) -> Option<EntryDecision> {
    let (base_anchor, reason) = match ctx.regime {
        Regime::BreakoutUp => {
            if side != Side::Long || !s.extreme_hi_valid {
                return None;
            }
            (
                s.extreme_hi - p.breakout_retest_depth_atr * f.atr,
                "band_breakout_long",
            )
        }
        Regime::BreakoutDown => {
            if side != Side::Short || !s.extreme_lo_valid {
                return None;
            }
            (
                s.extreme_lo + p.breakout_retest_depth_atr * f.atr,
                "band_breakout_short",
            )
        }
        Regime::Range => return None,
    };

    let mut anchor = base_anchor;
    let half = p.rung_zone_half_atr * f.atr;
    let mut zone_lo = anchor - half;
    let mut zone_hi = anchor + half;
    apply_micro(&mut anchor, &mut zone_lo, &mut zone_hi, ctx, p);
    if !(zone_lo < zone_hi) || !anchor.is_finite() || anchor <= 0.0 {
        return None;
    }

    let quality_ok = ctx.breakout_quality.map(|q| q.ok).unwrap_or(false);
    let mut budget = ctx.budget_margin_usdt;
    if !quality_ok {
        // 1m 质量不达标（或数据缺失）：降仓而不是伪造信号。
        budget *= p.breakout_quality_size_frac;
    }
    if !budget.is_finite() || budget <= 0.0 {
        return None;
    }
    let reason = if quality_ok {
        reason.to_string()
    } else {
        format!("{reason}_lowq")
    };

    Some(EntryDecision {
        side,
        anchor,
        sigma: p.entry_sigma_frac * f.atr,
        zone_lo,
        zone_hi,
        score: 0.75,
        budget_margin_usdt: budget,
        is_secondary: false,
        reason,
    })
}

/// 按 1m 微结构平移锚点与区间（多头/空头同号修正，钳制在配置的 ATR 范围内）。
fn apply_micro(
    anchor: &mut f64,
    zone_lo: &mut f64,
    zone_hi: &mut f64,
    ctx: &EntryContext,
    p: &ResistanceBandParams,
) {
    if !p.micro_enabled {
        return;
    }
    let Some(m) = ctx.micro else {
        return;
    };
    if !m.atr.is_finite() || m.atr <= 0.0 {
        return;
    }
    let lo_bound = -p.micro_clamp_lo_atr * m.atr;
    let hi_bound = p.micro_clamp_hi_atr * m.atr;
    let delta = (m.bias * p.micro_shift_atr * m.atr)
        .clamp(lo_bound.min(hi_bound), lo_bound.max(hi_bound));
    *anchor += delta;
    *zone_lo += delta;
    *zone_hi += delta;
}

fn score_for(side: Side, f: &FeatureSet, s: &MarketStructure, mark: f64, anchor: f64) -> f64 {
    let s_trend = match side {
        Side::Long => clamp01((f.ema_fast - f.ema_slow) / (0.5 * f.atr) + f.slope_ema),
        Side::Short => clamp01((f.ema_slow - f.ema_fast) / (0.5 * f.atr) - f.slope_ema),
    };
    let s_mom = match side {
        Side::Long => clamp01(f.macd_hist / (0.3 * f.atr) + f.macd_hist_slope),
        Side::Short => clamp01(-f.macd_hist / (0.3 * f.atr) - f.macd_hist_slope),
    };
    let s_osc = match side {
        Side::Long => {
            clamp01((30.0 - f.kdj_j) / 30.0 + if f.kdj_k > f.kdj_d { 0.2 } else { 0.0 })
        }
        Side::Short => {
            clamp01((f.kdj_j - 70.0) / 30.0 + if f.kdj_k < f.kdj_d { 0.2 } else { 0.0 })
        }
    };
    let vol_dry = clamp01((0.8 - f.vol_ratio) / 0.5);
    let s_vol = match side {
        Side::Long => vol_dry * if f.obv_slope >= 0.0 { 1.0 } else { 0.5 },
        Side::Short => vol_dry * if f.obv_slope <= 0.0 { 1.0 } else { 0.5 },
    };
    let s_regime = 1.0 - clamp01((f.atr_rank - 0.5).abs() / 0.5);
    let s_pos = clamp01(1.0 - (mark - anchor).abs() / (0.5 * s.width));

    0.25 * s_trend
        + 0.20 * s_mom
        + 0.15 * s_osc
        + 0.15 * s_vol
        + 0.10 * s_regime
        + 0.15 * s_pos
}

fn clamp01(x: f64) -> f64 {
    x.clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn features() -> FeatureSet {
        FeatureSet {
            close: 99.0,
            ema_fast: 100.5,
            ema_slow: 99.5,
            slope_ema: 0.2,
            macd_dif: 0.5,
            macd_dea: 0.3,
            macd_hist: 0.2,
            macd_hist_slope: 0.3,
            kdj_k: 35.0,
            kdj_d: 30.0,
            kdj_j: 18.0,
            kdj_cross: 1,
            atr: 1.0,
            atr_rank: 0.5,
            vol_ratio: 0.6,
            vwap: 100.0,
            obv_slope: 0.1,
        }
    }

    fn structure() -> MarketStructure {
        MarketStructure {
            center: 100.0,
            width: 2.0,
            w_up: 2.0,
            w_down: 2.0,
            lo: 98.0,
            hi: 102.0,
            extreme_lo: 97.8,
            extreme_hi: 102.2,
            extreme_lo_valid: true,
            extreme_hi_valid: true,
            center_next: 100.0,
            hi_next: 102.0,
            lo_next: 98.0,
            forecast_confidence: 0.0,
            forecast_active: false,
            trend_strength: 1.0,
            containment: 0.8,
            touches_lo: 3,
            touches_hi: 3,
            valid: true,
            invalid_reason: None,
        }
    }

    fn params() -> ResistanceBandParams {
        crate::types::tests_support::params()
    }

    #[test]
    fn buy_decision_near_extreme() {
        let f = features();
        let s = structure();
        let ctx = EntryContext {
            mark: 97.9,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let d = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .expect("long decision");
        assert_eq!(d.side, Side::Long);
        assert!(d.zone_lo < d.zone_hi);
        assert!(d.score >= params().min_entry_score);
    }

    #[test]
    fn high_atr_rank_vetoes() {
        let mut f = features();
        f.atr_rank = 0.99;
        let s = structure();
        let ctx = EntryContext {
            mark: 97.9,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        assert!(BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .is_none());
    }

    #[test]
    fn add_rung_anchors_below_extreme() {
        let f = features();
        let s = structure();
        let p = params();
        let ctx = EntryContext {
            mark: 97.4,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let d = BandV1Policy
            .evaluate_add(Side::Long, 2, &f, &s, &ctx, &p)
            .expect("add decision");
        assert!(d.anchor < s.extreme_lo);
        assert!(d.zone_lo < d.zone_hi);
        assert_eq!(d.reason, "band_rung_2_long");
    }

    #[test]
    fn add_rung_rejects_counter_trend_side() {
        let f = features(); // 多头结构
        let s = structure();
        let ctx = EntryContext {
            mark: 102.2,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        assert!(BandV1Policy
            .evaluate_add(Side::Short, 2, &f, &s, &ctx, &params())
            .is_none());
    }

    #[test]
    fn breakout_up_only_long_with_reason() {
        let f = features();
        let s = structure();
        let ctx = EntryContext {
            mark: 103.0,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::BreakoutUp,
            breakout_quality: Some(crate::regime::BreakoutQuality {
                efficiency: 0.5,
                max_bar_atr: 1.0,
                ok: true,
            }),
        };
        let d = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .expect("breakout long");
        assert_eq!(d.side, Side::Long);
        assert_eq!(d.reason, "band_breakout_long");
        assert!((d.score - 0.75).abs() < 1e-9);
        assert!(!d.is_secondary);
        assert!(d.anchor < s.extreme_hi);
        assert!(d.zone_lo < d.zone_hi);
        assert!(BandV1Policy
            .evaluate_side(Side::Short, &f, &s, &ctx, &params())
            .is_none());
    }

    #[test]
    fn breakout_down_only_short_with_reason() {
        let f = features();
        let s = structure();
        let ctx = EntryContext {
            mark: 96.0,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::BreakoutDown,
            breakout_quality: Some(crate::regime::BreakoutQuality {
                efficiency: 0.5,
                max_bar_atr: 1.0,
                ok: true,
            }),
        };
        let d = BandV1Policy
            .evaluate_side(Side::Short, &f, &s, &ctx, &params())
            .expect("breakout short");
        assert_eq!(d.side, Side::Short);
        assert_eq!(d.reason, "band_breakout_short");
        assert!(d.anchor > s.extreme_lo);
        assert!(BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .is_none());
    }

    #[test]
    fn low_quality_breakout_halves_budget() {
        let f = features();
        let s = structure();
        let ctx = EntryContext {
            mark: 103.0,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::BreakoutUp,
            breakout_quality: Some(crate::regime::BreakoutQuality {
                efficiency: 0.1,
                max_bar_atr: 5.0,
                ok: false,
            }),
        };
        let d = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .expect("degraded breakout");
        assert!((d.budget_margin_usdt - 2.5).abs() < 1e-9);
        assert_eq!(d.reason, "band_breakout_long_lowq");
    }

    #[test]
    fn range_uses_forecast_rail_when_active() {
        let f = features();
        let mut s = structure();
        s.forecast_active = true;
        s.lo_next = 98.6;
        s.hi_next = 101.4;
        let ctx = EntryContext {
            mark: 98.5,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let d = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .expect("forecast long");
        assert!((d.anchor - 98.6).abs() < 1e-9);
    }

    #[test]
    fn micro_positive_bias_raises_anchor() {
        let f = features();
        let s = structure();
        let base_ctx = EntryContext {
            mark: 97.9,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let base = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &base_ctx, &params())
            .expect("base long");

        let micro_ctx = EntryContext {
            micro: Some(crate::micro::MicroView {
                ema_fast: 100.5,
                ema_slow: 100.0,
                atr: 1.0,
                bias: 0.5,
            }),
            ..base_ctx
        };
        let shifted = BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &micro_ctx, &params())
            .expect("shifted long");
        assert!(shifted.anchor > base.anchor);
        assert!(shifted.zone_lo > base.zone_lo);
        assert!(shifted.zone_hi > base.zone_hi);
        // delta = 0.5 * 0.25 * 1.0 = 0.125
        assert!((shifted.anchor - base.anchor - 0.125).abs() < 1e-9);
    }
}
