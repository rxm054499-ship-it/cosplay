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
        if !(s.valid || s.gradient_active)
            || !f.atr.is_finite()
            || f.atr <= 0.0
            || s.width <= 0.0
        {
            return None;
        }
        if ctx.regime != Regime::Range {
            return breakout_decision(side, f, s, ctx, p);
        }
        // 单根 1m 振幅超过阈值时只暂停逆势侧；顺势侧仍可挂单。
        if f.range_1m_pct >= p.vol_spike_1m_pct
            && !matches!(primary_side(f), Some(primary) if primary == side)
        {
            return None;
        }

        let primary = primary_side(f);
        let is_secondary = matches!(primary, Some(p) if p != side);

        // 趋势中的逆势单必须等动量真正反转，避免大逆势刚启动就进场。
        if s.gradient_active && is_secondary {
            let reversed = match side {
                Side::Long => f.kdj_k > f.kdj_d,
                Side::Short => f.kdj_k < f.kdj_d,
            };
            if !reversed {
                return None;
            }
        }

        let (mut anchor, sigma, mut zone_lo, mut zone_hi) =
            if p.anchor_mode == "extreme" {
                let (anchor, lo, hi) = imagined_zone(side, f, s, p)?;
                (anchor, (hi - lo) / 2.5, lo, hi)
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

        // 不再用趋势/动量/价差/评分否决：结构可用就提前在极值-预测区间挂限价单。
        // 唯一保留的阀门是波动骤增时暂停逆势侧（见函数开头）。
        let score = score_for(side, f, s, ctx.mark, anchor);

        let mut budget = if is_secondary {
            ctx.budget_margin_usdt * p.secondary_size_frac
        } else {
            ctx.budget_margin_usdt
        };
        // 逆势侧在明确趋势里缩仓，但不阻止挂单。
        if is_secondary && s.trend_er >= p.counter_min_er {
            budget *= (1.0 - trend_bias(f, s).abs()).clamp(0.2, 1.0);
        }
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
        let max_rungs = if s.gradient_active {
            p.rung_count + p.grad_add_rungs
        } else {
            p.rung_count
        };
        if rung_index < 2 || rung_index > max_rungs {
            return None;
        }
        if !(s.valid || s.gradient_active) || s.width <= 0.0 || f.atr <= 0.0 {
            return None;
        }
        if let Some(primary) = primary_side(f) {
            if primary != side {
                return None;
            }
        }
        // 梯度模式：顺势仓按当前摆动高/低点的 1/8、1/4 档挂**限价**加仓。
        // 摆动极值上移后加仓价自然跟随，不需要 trigger/市价。
        if s.gradient_active && primary_side(f) == Some(side) {
            if let Some((anchor, zone_lo, zone_hi)) = gradient_zone(side, f, s, p) {
                return Some(EntryDecision {
                    side,
                    anchor,
                    sigma: p.rung_sigma_frac * s.width,
                    zone_lo,
                    zone_hi,
                    score: 0.75,
                    budget_margin_usdt: ctx.budget_margin_usdt,
                    is_secondary: false,
                    reason: format!(
                        "band_trend_add_{}",
                        match side {
                            Side::Long => "long",
                            Side::Short => "short",
                        }
                    ),
                });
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

/// 仅按结构轨给出的“想象委托带”：不评分、不看成交量/风控，
/// 只回答模型会把委托铺在哪一段。供入场与诊断共用。
pub fn imagined_zone(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
) -> Option<(f64, f64, f64)> {
    if !(s.valid || s.gradient_active) || s.width <= 0.0 || !f.atr.is_finite() || f.atr <= 0.0 {
        return None;
    }
    // 梯度模式：顺势侧改用摆动区间回撤阶梯（1/8、1/4 …），
    // 不再死等深极值，解决“优势方完全没有入场条件”。
    if s.gradient_active {
        if primary_side(f) == Some(side) {
            if let Some(zone) = gradient_zone(side, f, s, p) {
                return Some(zone);
            }
        } else if let Some(zone) = counter_gradient_zone(side, f, s, p) {
            // 逆势侧挂在大摆动极值之外，等趋势真正走完再反向。
            return Some(zone);
        }
    }
    let (mut anchor, mut lo, mut hi) = base_zone(side, f, s, p, true)?;
    apply_trend(side, f, s, p, &mut anchor, &mut lo, &mut hi);
    Some((anchor, lo, hi))
}

/// 预览用想象带：不要求结构/极值“确认有效”，只要求轨道数值可用，
/// 用于报告连续展示模型心里的委托带；不参与下单决策。
pub fn imagined_zone_preview(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
) -> Option<(f64, f64, f64)> {
    if !(s.width > 0.0) || !f.atr.is_finite() || f.atr <= 0.0 {
        return None;
    }
    if s.gradient_active {
        if primary_side(f) == Some(side) {
            if let Some(zone) = gradient_zone(side, f, s, p) {
                return Some(zone);
            }
        } else if let Some(zone) = counter_gradient_zone(side, f, s, p) {
            return Some(zone);
        }
    }
    let (mut anchor, mut lo, mut hi) = base_zone(side, f, s, p, false)?;
    apply_trend(side, f, s, p, &mut anchor, &mut lo, &mut hi);
    Some((anchor, lo, hi))
}

/// 基础想象带：预测轨生效时取 [极值, 预测轨]；否则极值 ± ATR 深度。
/// `strict` = true 时要求极值已确认有效（下单），false 仅要求数值可用（报告）。
fn base_zone(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
    strict: bool,
) -> Option<(f64, f64, f64)> {
    // 入场带 = 极值轨与预测轨之间的区间；只要有预测轨就直接使用，
    // 不再依赖 forecast_active 置信度（那只是报告标记）。
    let rail_ok = s.hi_next.is_finite()
        && s.lo_next.is_finite()
        && s.lo_next > 0.0
        && s.hi_next > s.lo_next;
    if rail_ok {
        let (lo, hi) = match side {
            Side::Long => (s.extreme_lo.min(s.lo_next), s.extreme_lo.max(s.lo_next)),
            Side::Short => (s.extreme_hi.min(s.hi_next), s.extreme_hi.max(s.hi_next)),
        };
        if lo.is_finite() && hi.is_finite() && hi > lo && lo > 0.0 {
            return Some(((lo + hi) / 2.0, lo, hi));
        }
    }
    let sd_depth = match side {
        Side::Long => p.shadow_sigma_mult * f.sigma_lower_shadow,
        Side::Short => p.shadow_sigma_mult * f.sigma_upper_shadow,
    }
    .max(p.ext_buffer_atr * f.atr);
    let sd_inside = (p.shadow_sigma_mult * f.sigma_body).max(p.ext_buffer_atr * f.atr);
    match side {
        Side::Long => {
            if strict && !s.extreme_lo_valid {
                return None;
            }
            if !s.extreme_lo.is_finite() || s.extreme_lo <= 0.0 {
                return None;
            }
            Some((
                s.extreme_lo,
                s.extreme_lo - sd_depth,
                s.extreme_lo + sd_inside,
            ))
        }
        Side::Short => {
            if strict && !s.extreme_hi_valid {
                return None;
            }
            if !s.extreme_hi.is_finite() || s.extreme_hi <= 0.0 {
                return None;
            }
            Some((
                s.extreme_hi,
                s.extreme_hi - sd_inside,
                s.extreme_hi + sd_depth,
            ))
        }
    }
}

/// 趋势偏斜：slope_ema（方向）× ER（持续性）。
/// 只平移整条带的方向，不改变锚点相对极值的位置。
fn trend_bias(f: &FeatureSet, s: &MarketStructure) -> f64 {
    f.slope_ema.clamp(-1.0, 1.0) * s.trend_er.clamp(0.0, 1.0)
}

/// 按趋势偏斜修正想象带：
/// - 整条带沿趋势方向平移：优势方更靠近价格（更早成交），逆势方更远（更晚成交）；
/// - 顺势侧回踩深度收窄，逆势侧加深。
fn apply_trend(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
    anchor: &mut f64,
    lo: &mut f64,
    hi: &mut f64,
) {
    let bias = trend_bias(f, s);
    if bias.abs() <= 1e-12 {
        return;
    }
    let favorable = primary_side(f) == Some(side);
    let depth_scale = if favorable {
        (1.0 - 0.5 * bias.abs()).max(0.3)
    } else {
        1.0 + bias.abs()
    };
    match side {
        Side::Long => {
            let d = *anchor - *lo;
            *lo = *anchor - d * depth_scale;
        }
        Side::Short => {
            let d = *hi - *anchor;
            *hi = *anchor + d * depth_scale;
        }
    }
    let shift = bias * p.skew_atr.max(0.0) * f.atr;
    *anchor += shift;
    *lo += shift;
    *hi += shift;
    // 逆势侧再额外推远半档，避免在趋势启动时被过早打进去。
    if !favorable {
        let extra = 0.5 * bias.abs() * p.skew_atr.max(0.0) * f.atr;
        match side {
            Side::Long => *lo -= extra,
            Side::Short => *hi += extra,
        }
    }
}

/// 梯度回撤阶梯：从摆动高/低点按 1/8、1/4 … 取档。
/// ER 越强越只允许浅回撤（趋势不会给深回踩），ER 弱时允许更深档。
fn gradient_zone(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
) -> Option<(f64, f64, f64)> {
    let range = s.swing_hi - s.swing_lo;
    if !range.is_finite() || range <= 0.0 || !f.atr.is_finite() || f.atr <= 0.0 {
        return None;
    }
    let (k_lo, k_hi) = if s.trend_er >= p.grad_er_strong {
        (1usize, 2usize)
    } else if s.trend_er >= p.grad_er_weak {
        (2, 3)
    } else {
        (3, 4)
    };
    let step = (p.grad_step_frac * range).max(p.grad_min_depth_atr * f.atr);
    let mut prices: Vec<f64> = Vec::new();
    for k in k_lo..=k_hi {
        let price = match side {
            Side::Long => s.swing_hi - k as f64 * step,
            Side::Short => s.swing_lo + k as f64 * step,
        };
        // 只保留仍在当前价“回踩方向”的档位，避免挂出可立即成交的价。
        let passive = match side {
            Side::Long => price < f.close,
            Side::Short => price > f.close,
        };
        if passive && price.is_finite() && price > 0.0 {
            prices.push(price);
        }
    }
    if prices.is_empty() {
        return None;
    }
    let lo = prices.iter().cloned().fold(f64::INFINITY, f64::min);
    let hi = prices.iter().cloned().fold(f64::NEG_INFINITY, f64::max);
    if hi <= lo {
        let half = 0.5 * p.grad_min_depth_atr * f.atr;
        return Some((lo, lo - half, lo + half));
    }
    Some(((lo + hi) / 2.0, lo, hi))
}

/// 逆势侧在梯度模式下的想象带：必须越过大摆动极值（+-缓冲），
/// 不再贴着已确认极值轨提前反向。
fn counter_gradient_zone(
    side: Side,
    f: &FeatureSet,
    s: &MarketStructure,
    p: &ResistanceBandParams,
) -> Option<(f64, f64, f64)> {
    let buf = p.counter_swing_buffer_atr.max(0.0) * f.atr;
    match side {
        Side::Long => {
            if !s.swing_lo.is_finite() || s.swing_lo <= 0.0 {
                return None;
            }
            let anchor = s.swing_lo - buf;
            if anchor <= 0.0 {
                return None;
            }
            Some((
                anchor,
                anchor - p.entry_ext_depth_atr * f.atr,
                anchor + p.entry_ext_inside_atr * f.atr,
            ))
        }
        Side::Short => {
            if !s.swing_hi.is_finite() || s.swing_hi <= 0.0 {
                return None;
            }
            let anchor = s.swing_hi + buf;
            Some((
                anchor,
                anchor - p.entry_ext_inside_atr * f.atr,
                anchor + p.entry_ext_depth_atr * f.atr,
            ))
        }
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
            range_1m_pct: 0.0,
            vol_ratio: 0.6,
            vwap: 100.0,
            obv_slope: 0.1,
            sigma_upper_shadow: 0.2,
            sigma_lower_shadow: 0.2,
            sigma_body: 0.1,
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
            trend_er: 0.0,
            gradient_active: false,
            swing_hi: 103.0,
            swing_lo: 97.0,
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
        f.range_1m_pct = 1.2;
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
        // 多头是主方向：波动骤增时仍可顺势挂单；逆势空头被暂停。
        assert!(BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .is_some());
        assert!(BandV1Policy
            .evaluate_side(Side::Short, &f, &s, &ctx, &params())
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
        // 委托带铺在 已确认极值轨 97.8 ↔ 预测轨 98.6 之间。
        assert!((d.anchor - 98.2).abs() < 1e-9);
        assert!((d.zone_lo - 97.8).abs() < 1e-9);
        assert!((d.zone_hi - 98.6).abs() < 1e-9);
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

    #[test]
    fn trend_skew_moves_both_sides_with_trend() {
        let f = features(); // slope_ema > 0，主方向 Long
        let base = structure();
        let mut trend = structure();
        trend.trend_er = 1.0;
        let p = params();
        let (a0, _, hi0) = imagined_zone(Side::Long, &f, &base, &p).expect("base long");
        let (a1, _, hi1) = imagined_zone(Side::Long, &f, &trend, &p).expect("trend long");
        // 顺势多头上移：更靠近价格，更早成交。
        assert!(a1 > a0);
        assert!(hi1 > hi0);

        let (s0, _, shi0) = imagined_zone(Side::Short, &f, &base, &p).expect("base short");
        let (s1, _, shi1) = imagined_zone(Side::Short, &f, &trend, &p).expect("trend short");
        // 逆势空头同向平移且被额外推远：更晚成交。
        assert!(s1 > s0);
        assert!(shi1 > shi0);
    }

    #[test]
    fn gradient_zone_uses_shallow_retrace_in_strong_trend() {
        let mut f = features();
        f.close = 103.5;
        let mut s = structure();
        s.valid = false;
        s.gradient_active = true;
        s.trend_er = 0.8; // >= grad_er_strong
        s.swing_hi = 104.0;
        s.swing_lo = 96.0; // R = 8 → 1/8 = 1
        let p = params();
        let (anchor, lo, hi) =
            imagined_zone(Side::Long, &f, &s, &p).expect("gradient long");
        // k = 1,2 → 104−1=103, 104−2=102
        assert!((hi - 103.0).abs() < 1e-9);
        assert!((lo - 102.0).abs() < 1e-9);
        assert!((anchor - 102.5).abs() < 1e-9);
    }

    #[test]
    fn gradient_zone_deepens_when_er_weak() {
        let mut f = features();
        f.close = 103.5;
        let mut s = structure();
        s.gradient_active = true;
        s.trend_er = 0.35; // grad_er_weak ≤ ER < grad_er_strong
        s.swing_hi = 104.0;
        s.swing_lo = 96.0;
        let p = params();
        let (anchor, lo, hi) =
            imagined_zone(Side::Long, &f, &s, &p).expect("gradient long");
        // k = 2,3 → 102, 101
        assert!((hi - 102.0).abs() < 1e-9);
        assert!((lo - 101.0).abs() < 1e-9);
        assert!((anchor - 101.5).abs() < 1e-9);
    }

    #[test]
    fn gradient_mode_allows_entry_when_range_invalid() {
        let f = features();
        let mut s = structure();
        s.valid = false;
        s.gradient_active = true;
        s.trend_er = 0.8;
        let ctx = EntryContext {
            mark: 97.9,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        // 回落不到摆动区间时退回极值轨，仍可挂单。
        assert!(BandV1Policy
            .evaluate_side(Side::Long, &f, &s, &ctx, &params())
            .is_some());
    }

    #[test]
    fn counter_side_shrinks_budget_in_trend() {
        let f = features(); // 主方向 Long，空头为逆势
        let base = structure();
        let mut trend = structure();
        trend.trend_er = 0.8; // >= counter_min_er
        let mut p = params();
        p.min_entry_score = 0.0; // 只验证预算，不验证评分
        let ctx = EntryContext {
            mark: 102.0,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let d0 = BandV1Policy
            .evaluate_side(Side::Short, &f, &base, &ctx, &p)
            .expect("base short");
        let d1 = BandV1Policy
            .evaluate_side(Side::Short, &f, &trend, &ctx, &p)
            .expect("trend short");
        assert!(d1.budget_margin_usdt < d0.budget_margin_usdt);
    }

    #[test]
    fn gradient_add_uses_shallow_limit_retrace() {
        let mut f = features();
        f.close = 103.5;
        let mut s = structure();
        s.valid = false;
        s.gradient_active = true;
        s.trend_er = 0.8; // >= grad_er_strong
        s.swing_hi = 104.0;
        s.swing_lo = 96.0; // R = 8 → 1/8 = 1
        let ctx = EntryContext {
            mark: 103.5,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        let d = BandV1Policy
            .evaluate_add(Side::Long, 2, &f, &s, &ctx, &params())
            .expect("trend add");
        assert!(d.reason.starts_with("band_trend_add"));
        // k = 1,2 → 限价 103、102，仍是回撤限价单，不越过现价。
        assert!((d.zone_hi - 103.0).abs() < 1e-9);
        assert!((d.zone_lo - 102.0).abs() < 1e-9);
        assert!(d.zone_hi < ctx.mark);
    }

    #[test]
    fn counter_side_in_trend_waits_beyond_swing_and_reversal() {
        let mut f = features(); // 主方向 Long
        let mut s = structure();
        s.gradient_active = true;
        s.trend_er = 0.8;
        let p = params();
        // 逆势空头带必须越过大摆动高点：103 + 0.25 = 103.25。
        let (anchor, _, _) = imagined_zone(Side::Short, &f, &s, &p).expect("counter zone");
        assert!((anchor - 103.25).abs() < 1e-9);

        let ctx = EntryContext {
            mark: 103.0,
            leverage: 10.0,
            budget_margin_usdt: 5.0,
            fee_bps: 4.0,
            micro: None,
            regime: Regime::Range,
            breakout_quality: None,
        };
        // 未出现 KDJ 死叉：不挂逆势空。
        assert!(BandV1Policy
            .evaluate_side(Side::Short, &f, &s, &ctx, &p)
            .is_none());

        // 死叉出现后允许（降低评分门槛只验证通道）。
        f.kdj_k = 20.0;
        f.kdj_d = 30.0;
        let mut p2 = params();
        p2.min_entry_score = 0.0;
        assert!(BandV1Policy
            .evaluate_side(Side::Short, &f, &s, &ctx, &p2)
            .is_some());
    }
}
