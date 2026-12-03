//! Entry 层：只消费特征与结构，产出“是否入场、方向、锚点、区间、评分”。
//!
//! 不读 K 线、不算指标、不下单；具体策略实现见 `band_v1`。

use crate::features::FeatureSet;
use crate::micro::MicroView;
use crate::regime::{BreakoutQuality, Regime};
use crate::structure::MarketStructure;
use crate::types::{ResistanceBandParams, Side};

pub mod band_v1;

#[derive(Debug, Clone)]
pub struct EntryContext {
    pub mark: f64,
    pub leverage: f64,
    /// 首档可用保证金（USDT）。
    pub budget_margin_usdt: f64,
    /// 双边手续费（bp，单边 ×2）。
    pub fee_bps: f64,
    /// 1m 微结构视图；None 表示不修正价位。
    pub micro: Option<MicroView>,
    /// 当前 15m 市场状态；Range 保持原有入场逻辑。
    pub regime: Regime,
    /// 突破当根 1m 走势质量；Range 下为 None。
    pub breakout_quality: Option<BreakoutQuality>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct EntryDecision {
    pub side: Side,
    pub anchor: f64,
    pub sigma: f64,
    pub zone_lo: f64,
    pub zone_hi: f64,
    pub score: f64,
    pub budget_margin_usdt: f64,
    pub is_secondary: bool,
    pub reason: String,
}

pub trait EntryPolicy {
    fn evaluate_side(
        &self,
        side: Side,
        features: &FeatureSet,
        structure: &MarketStructure,
        ctx: &EntryContext,
        params: &ResistanceBandParams,
    ) -> Option<EntryDecision>;

    /// 已持仓后的下一档加仓。默认不支持；具体策略可覆盖。
    fn evaluate_add(
        &self,
        _side: Side,
        _rung_index: usize,
        _features: &FeatureSet,
        _structure: &MarketStructure,
        _ctx: &EntryContext,
        _params: &ResistanceBandParams,
    ) -> Option<EntryDecision> {
        None
    }
}

/// 主方向：EMA 与 MACD 同向时确定；否则返回 None（震荡，两侧同级）。
pub fn primary_side(f: &FeatureSet) -> Option<Side> {
    if f.ema_fast > f.ema_slow && f.macd_hist > 0.0 {
        Some(Side::Long)
    } else if f.ema_fast < f.ema_slow && f.macd_hist < 0.0 {
        Some(Side::Short)
    } else {
        None
    }
}
