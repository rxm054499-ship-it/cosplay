//! Ladder 层：只负责把“锚点 / σ / 区间 / 预算”变成正态分布价位。
//!
//! 不关心指标、方向判断或风控；未来替换价位算法只需实现新的 ladder 函数。

use crate::types::Side;

#[derive(Debug, Clone, PartialEq)]
pub struct PriceLevel {
    pub price: f64,
    pub notional_usdt: f64,
    pub weight: f64,
}

pub fn build_normal_ladder(
    anchor: f64,
    sigma: f64,
    zone_lo: f64,
    zone_hi: f64,
    levels: usize,
    budget_usdt: f64,
    side: Side,
) -> Vec<PriceLevel> {
    if levels == 0
        || budget_usdt <= 0.0
        || sigma <= 0.0
        || !anchor.is_finite()
        || !(zone_lo < zone_hi)
    {
        return Vec::new();
    }

    let z_lo = (zone_lo - anchor) / sigma;
    let z_hi = (zone_hi - anchor) / sigma;
    let p_lo = normal_cdf(z_lo).clamp(1e-6, 1.0 - 1e-6);
    let p_hi = normal_cdf(z_hi).clamp(1e-6, 1.0 - 1e-6);
    if !(p_hi > p_lo) {
        return Vec::new();
    }

    let mut raw: Vec<(f64, f64)> = Vec::with_capacity(levels);
    for i in 0..levels {
        let p = p_lo + (i as f64 + 0.5) / levels as f64 * (p_hi - p_lo);
        let z = inv_normal_cdf(p);
        let price = (anchor + sigma * z).clamp(zone_lo, zone_hi);
        let weight = normal_pdf(z);
        raw.push((price, weight));
    }

    let total: f64 = raw.iter().map(|(_, w)| *w).sum();
    if total <= 0.0 || !total.is_finite() {
        return Vec::new();
    }

    let mut out: Vec<PriceLevel> = raw
        .into_iter()
        .map(|(price, w)| PriceLevel {
            price,
            notional_usdt: budget_usdt * w / total,
            weight: w / total,
        })
        .filter(|l| l.price.is_finite() && l.notional_usdt > 0.0)
        .collect();

    // 买单：价格从高到低（先接浅回踩）；卖单：从低到高。
    match side {
        Side::Long => out.sort_by(|a, b| b.price.partial_cmp(&a.price).unwrap_or(std::cmp::Ordering::Equal)),
        Side::Short => out.sort_by(|a, b| a.price.partial_cmp(&b.price).unwrap_or(std::cmp::Ordering::Equal)),
    }
    out
}

/// 标准正态 CDF，使用 Abramowitz-Stegun 7.1.26 误差函数近似。
pub fn normal_cdf(z: f64) -> f64 {
    0.5 * (1.0 + erf(z / std::f64::consts::SQRT_2))
}

pub fn normal_pdf(z: f64) -> f64 {
    (-0.5 * z * z).exp() / (2.0 * std::f64::consts::PI).sqrt()
}

/// 标准正态逆 CDF（Acklam 近似，绝对误差约 1e-9）。
pub fn inv_normal_cdf(p: f64) -> f64 {
    if p <= 0.0 {
        return f64::NEG_INFINITY;
    }
    if p >= 1.0 {
        return f64::INFINITY;
    }
    let a = [
        -3.969683028665376e+01,
        2.209460984245205e+02,
        -2.759285104469687e+02,
        1.383577518672690e+02,
        -3.066479806614716e+01,
        2.506628277459239e+00,
    ];
    let b = [
        -5.447609879822406e+01,
        1.615858368580409e+02,
        -1.556989798598866e+02,
        6.680131188771972e+01,
        -1.328068155288572e+01,
    ];
    let c = [
        -7.784894002430293e-03,
        -3.223964580411365e-01,
        -2.400758277161838e+00,
        -2.549732539343734e+00,
        4.374664141464968e+00,
        2.938163982698783e+00,
    ];
    let d = [
        7.784695709041462e-03,
        3.224671290700398e-01,
        2.445134137142996e+00,
        3.754408661907416e+00,
    ];
    let p_low = 0.02425;
    let p_high = 1.0 - p_low;

    if p < p_low {
        let q = (-2.0 * p.ln()).sqrt();
        (((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5])
            / ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
    } else if p <= p_high {
        let q = p - 0.5;
        let r = q * q;
        (((((a[0] * r + a[1]) * r + a[2]) * r + a[3]) * r + a[4]) * r + a[5]) * q
            / (((((b[0] * r + b[1]) * r + b[2]) * r + b[3]) * r + b[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - p).ln()).sqrt();
        -(((((c[0] * q + c[1]) * q + c[2]) * q + c[3]) * q + c[4]) * q + c[5])
            / ((((d[0] * q + d[1]) * q + d[2]) * q + d[3]) * q + 1.0)
    }
}

fn erf(x: f64) -> f64 {
    // Abramowitz-Stegun 7.1.26
    let sign = if x < 0.0 { -1.0 } else { 1.0 };
    let x = x.abs();
    let t = 1.0 / (1.0 + 0.3275911 * x);
    let y = 1.0
        - (((((1.061405429 * t - 1.453152027) * t) + 1.421413741) * t - 0.284496736) * t
            + 0.254829592)
            * t
            * (-x * x).exp();
    sign * y
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inv_cdf_key_points() {
        assert!(inv_normal_cdf(0.5).abs() < 1e-6);
        assert!((inv_normal_cdf(0.975) - 1.959964).abs() < 1e-3);
        assert!((inv_normal_cdf(0.025) + 1.959964).abs() < 1e-3);
    }

    #[test]
    fn ladder_prices_in_zone_and_weights_sum_to_one() {
        let levels = build_normal_ladder(98.0, 0.36, 97.3, 98.4, 5, 5.0, Side::Long);
        assert_eq!(levels.len(), 5);
        assert!(levels.iter().all(|l| l.price >= 97.3 && l.price <= 98.4));
        assert!((levels.iter().map(|l| l.weight).sum::<f64>() - 1.0).abs() < 1e-9);
        assert!((levels.iter().map(|l| l.notional_usdt).sum::<f64>() - 5.0).abs() < 1e-6);
        // 买单按价格降序
        assert!(levels.windows(2).all(|w| w[0].price >= w[1].price));
    }

    #[test]
    fn empty_on_bad_input() {
        assert!(build_normal_ladder(98.0, 0.0, 97.3, 98.4, 5, 5.0, Side::Long).is_empty());
        assert!(build_normal_ladder(98.0, 0.36, 98.4, 97.3, 5, 5.0, Side::Long).is_empty());
    }
}
