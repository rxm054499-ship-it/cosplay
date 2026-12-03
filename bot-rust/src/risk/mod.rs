//! Risk 层：独立的保证金/名义价值闸门。
//!
//! 任何策略产出的价位都必须过这一层；本层不关心指标和方向。

#[derive(Debug, Clone)]
pub struct RiskContext {
    pub leverage: f64,
    pub remaining_symbol_margin_usdt: f64,
    pub remaining_gross_margin_usdt: f64,
    pub remaining_available_usdt: f64,
    pub max_level_notional_usdt: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RiskReject {
    BadLeverage,
    LevelNotional,
    SymbolMargin,
    GrossMargin,
    AvailableMargin,
}

impl RiskReject {
    pub fn reason(self) -> &'static str {
        match self {
            RiskReject::BadLeverage => "risk_bad_leverage",
            RiskReject::LevelNotional => "risk_level_notional",
            RiskReject::SymbolMargin => "risk_symbol_margin",
            RiskReject::GrossMargin => "risk_gross_margin",
            RiskReject::AvailableMargin => "risk_available_margin",
        }
    }
}

/// 检查某个价位的名义价值是否放得下；不改状态。
pub fn check_level(notional_usdt: f64, ctx: &RiskContext) -> Result<f64, RiskReject> {
    if !ctx.leverage.is_finite() || ctx.leverage <= 0.0 {
        return Err(RiskReject::BadLeverage);
    }
    if !notional_usdt.is_finite() || notional_usdt <= 0.0 {
        return Err(RiskReject::LevelNotional);
    }
    if notional_usdt > ctx.max_level_notional_usdt {
        return Err(RiskReject::LevelNotional);
    }
    let margin = notional_usdt / ctx.leverage;
    if margin > ctx.remaining_symbol_margin_usdt {
        return Err(RiskReject::SymbolMargin);
    }
    if margin > ctx.remaining_gross_margin_usdt {
        return Err(RiskReject::GrossMargin);
    }
    if margin > ctx.remaining_available_usdt {
        return Err(RiskReject::AvailableMargin);
    }
    Ok(margin)
}

/// 检查通过后扣减剩余额度。
pub fn commit_level(notional_usdt: f64, margin_usdt: f64, ctx: &mut RiskContext) {
    ctx.remaining_symbol_margin_usdt =
        (ctx.remaining_symbol_margin_usdt - margin_usdt).max(0.0);
    ctx.remaining_gross_margin_usdt =
        (ctx.remaining_gross_margin_usdt - margin_usdt).max(0.0);
    ctx.remaining_available_usdt =
        (ctx.remaining_available_usdt - margin_usdt).max(0.0);
    let _ = notional_usdt;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> RiskContext {
        RiskContext {
            leverage: 10.0,
            remaining_symbol_margin_usdt: 20.0,
            remaining_gross_margin_usdt: 30.0,
            remaining_available_usdt: 100.0,
            max_level_notional_usdt: 10.0,
        }
    }

    #[test]
    fn accepts_within_limits() {
        let c = ctx();
        let margin = check_level(5.0, &c).expect("ok");
        assert!((margin - 0.5).abs() < 1e-9);
    }

    #[test]
    fn rejects_level_notional() {
        let c = ctx();
        assert_eq!(check_level(20.0, &c), Err(RiskReject::LevelNotional));
    }

    #[test]
    fn rejects_symbol_margin() {
        let c = ctx();
        // 250 USDT 名义 / 10x = 25U > 20U
        let mut c2 = c;
        c2.max_level_notional_usdt = 1000.0;
        assert_eq!(check_level(250.0, &c2), Err(RiskReject::SymbolMargin));
    }
}
