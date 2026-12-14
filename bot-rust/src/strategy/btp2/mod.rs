//! BTP2：斐波那契箱体趋势入场（rev5.2，三层分离）。
//!
//! 三层严格分离（详见 docs/strategy/btp2_rev2_design.md）：
//!   L1 前置情景：已收盘箱体扫描 → 只定方向（多延续/空衰竭=多，空延续/多衰竭=空）
//!   L2 runbox 情景：k1/k2 + 实时价 → 只定路径（越界/中位回归/斜向上/斜向下）
//!   L3 决策：L1 方向 × L2 路径 查决策矩阵 → 贴价（越界）或 50% 分位挂单
//!
//! 辅助：振幅统计（最近 N 根已收盘 5m 的加权平均振幅）→ 虚拟箱体 V(t) 的尺寸来源。
//!
//! 纯决策模块，不产生 I/O。

mod entry;
pub(crate) mod exit;

use entry::*;
use crate::types::{
    Btp2Params, Candle, DecisionTrace, Side, StateSnapshot, SymbolStrategy,
};

const BAR_MS: i64 = 60_000;
const BOX_BARS: usize = 5;
const BOX_MS: i64 = (BOX_BARS as i64) * BAR_MS;

const REASON_WAIT: &str = "btp2_wait";
const REASON_BAD_PARAMS: &str = "btp2_bad_params";
const REASON_NO_DATA: &str = "btp2_no_data";
const REASON_WARMUP: &str = "btp2_warmup";
const REASON_NO_BOXES: &str = "btp2_no_boxes";
const REASON_BOX_ATR: &str = "btp2_box_atr_fail";
const REASON_NO_RUNBOX: &str = "btp2_no_runbox";
const REASON_RUNBOX_SHORT: &str = "btp2_runbox_short";
const REASON_AMP_INSUFFICIENT: &str = "btp2_amp_insufficient";
const REASON_BAD_VBOX: &str = "btp2_bad_vbox";
const REASON_BAD_RISK: &str = "btp2_bad_risk";
const REASON_BAD_TP: &str = "btp2_bad_tp";

// L1 前置情景（只定方向）
const REASON_SC1: &str = "btp2_sc1_long_cont";     // 一·多延续 → 多
const REASON_SC2: &str = "btp2_sc2_short_exh";     // 二·空衰竭 → 多
const REASON_SC3: &str = "btp2_sc3_short_cont";    // 三·空延续 → 空
const REASON_SC4: &str = "btp2_sc4_long_exh";      // 四·多衰竭 → 空

// L2 runbox 情景（只定路径，标注用）
const REASON_FORM_BREAK_UP: &str = "btp2_form_breakout_up";
const REASON_FORM_BREAK_DN: &str = "btp2_form_breakout_down";
const REASON_FORM_MID_YY: &str = "btp2_form_mid_return_yin_yang";
const REASON_FORM_MID_YYANG: &str = "btp2_form_mid_return_yang_yin";
const REASON_FORM_SLOPE_UP: &str = "btp2_form_slope_up";
const REASON_FORM_SLOPE_DN: &str = "btp2_form_slope_down";
const REASON_FORM_UNDEF: &str = "btp2_sc0_undefined";

// 决策
const REASON_DEC_LONG: &str = "btp2_dec_long";
const REASON_DEC_SHORT: &str = "btp2_dec_short";

/// 前置扫描最多回看的已知箱体数（数据不足时按实际数量）。
const SCAN_MAX_BOXES: usize = 5;

pub fn calc_symbol(
    snapshot: &StateSnapshot,
    sym: &SymbolStrategy,
    p: &Btp2Params,
    _out: &mut Vec<crate::types::OrderIntent>,
    signals: &mut Vec<crate::types::Signal>,
    trace: &mut Vec<DecisionTrace>,
) {
    if !p.enabled {
        return;
    }
    let symbol = sym.symbol.as_str();

    // ---- P0 参数校验 ----
    if p.min_atr_ratio < 1.0
        || p.atr_n == 0
        || p.amp_n == 0
        || p.tolerance_bps < 0.0
        || p.tp_r_multiple <= 0.0
        || p.vbox_min_ratio <= 0.0
        || p.vbox_stop_ext < 0.0
        || p.max_risk_ratio <= 0.0
        || p.warmup_boxes.max(2) < 2
    {
        trace.push(reason(symbol, REASON_BAD_PARAMS));
        return;
    }

    let Some(candles) = snapshot.candles.get(symbol) else {
        trace.push(reason(symbol, REASON_NO_DATA));
        return;
    };
    let need = BOX_BARS * (p.warmup_boxes.max(2)) + p.atr_n;
    if candles.len() < need {
        trace.push(reason(symbol, REASON_WARMUP));
        return;
    }

    let now = snapshot.timestamp_ms;

    let atr = calc_atr(candles, p.atr_n);
    if atr <= 0.0 {
        return;
    }

    let boxes = collect_known_boxes(candles, now);
    if boxes.len() < 2 {
        trace.push(reason(symbol, REASON_NO_BOXES));
        return;
    }

    // ---- L1：前置情景（已知，只定方向）----
    let bg = scan_iron_background(&boxes, p.tolerance_bps);
    if bg.kind == IronBgKind::Collapse {
        trace.push(reason(symbol, REASON_WAIT));
        return;
    }
    let l1_side = l1_side(&bg.kind);

    // ---- b2 振幅门槛（fib 基准箱体必须够大）----
    let b2 = bg.b2.as_ref().unwrap_or(&boxes[boxes.len() - 1]);
    let b2_range = b2.up - b2.low;
    if b2_range < p.min_atr_ratio * atr {
        trace.push(reason(symbol, REASON_BOX_ATR));
        return;
    }

    // ---- runbox：k1 / k2 ----
    let Some(runbox) = get_running_box(candles, now) else {
        trace.push(reason(symbol, REASON_NO_RUNBOX));
        return;
    };
    if runbox.bars.len() < 2 {
        trace.push(reason(symbol, REASON_RUNBOX_SHORT));
        return;
    }
    let k1 = &runbox.bars[0];
    let k2 = &runbox.bars[1];
    let last_bar = runbox.bars.last().unwrap();
    let last = last_bar.close;
    let trigger_ts = last_bar.ts_ms;

    // ---- 振幅统计（最近 N 根已收盘 5m，周期加权）----
    let Some(amp) = amp_stats_5m(&boxes, p.amp_n) else {
        trace.push(reason(symbol, REASON_AMP_INSUFFICIENT));
        return;
    };

    // ---- 虚拟箱体 V(t)：初始化 + 最小高度校正 ----
    let mut vbox = build_vbox(k1, k2, amp.mean, p.vbox_min_ratio);
    if vbox.range() <= 0.0 {
        trace.push(reason(symbol, REASON_BAD_VBOX));
        return;
    }

    // ---- L2：runbox 情景（实时，只定路径）----
    let mut form = detect_breakout(k1, k2, &vbox, bg.kind != IronBgKind::Flat, b2);
    if form != RunForm::Undefined {
        // 越界：只扩不缩，边界随实时极值刷新（未收盘不定型）
        vbox.expand_to(k1.high, k1.low);
        vbox.expand_to(k2.high, k2.low);
        vbox.expand_to(last, last);
    } else {
        // 未越界：近侧重算，保持 ref 尺度
        vbox.recenter_near_side(last, amp.mean);
        // 重算后价格落到新边界外 → 转为越界定型
        if last > vbox.up {
            form = RunForm::BreakoutUp;
            vbox.expand_to(last, last);
        } else if last < vbox.low {
            form = RunForm::BreakoutDown;
            vbox.expand_to(last, last);
        }
    }

    let r = vbox.range();
    if r <= 0.0 {
        trace.push(reason(symbol, REASON_BAD_VBOX));
        return;
    }
    let vf50 = vbox.at(0.5);

    if form == RunForm::Undefined {
        form = classify_runbox_form(k1, k2, last, vf50, p.sc2_mid_tol * r);
        if form == RunForm::Undefined {
            trace.push(reason(symbol, REASON_FORM_UNDEF));
            return;
        }
    }

    // ---- L3：决策矩阵（L1 方向 × L2 路径）----
    // 越界路径的触发 K 线：k2 也越界则取 k2，否则 k1
    let breakout_trigger = breakout_bar_for(form, k1, k2, &vbox);
    let Some((side, is_market)) = decide(l1_side, form, breakout_trigger) else {
        trace.push(reason(symbol, REASON_WAIT));
        return;
    };

    // ---- 长影回收过滤 ----
    let trigger_bar = if is_market { breakout_trigger } else { last_bar };
    if is_shadow_rejected(trigger_bar, vbox.at(0.5), side, p.shadow_body_ratio) {
        trace.push(reason(symbol, REASON_WAIT));
        return;
    }

    // ---- 定价（路径 A 贴价 / 路径 B 挂 50%）----
    let entry = if is_market { last } else { vf50 };
    let stop = match (is_market, side) {
        (true, _) => vf50,
        (false, Side::Long) => vbox.low - p.vbox_stop_ext * r,
        (false, Side::Short) => vbox.up + p.vbox_stop_ext * r,
    };
    let risk = (entry - stop).abs();
    if risk <= 0.0 || risk > p.max_risk_ratio * r {
        trace.push(reason(symbol, REASON_BAD_RISK));
        return;
    }

    let Some(tp) = take_profit(side, entry, stop, p.tp_r_multiple) else {
        trace.push(reason(symbol, REASON_BAD_TP));
        return;
    };

    signals.push(crate::types::Signal {
        symbol: symbol.to_string(),
        side,
        entry_price: Some(entry),
        stop_loss: Some(stop),
        take_profit: Some(tp),
        confidence: 0.8,
        source: "btp2".into(),
        reason: if side == Side::Long { REASON_DEC_LONG } else { REASON_DEC_SHORT }.to_string(),
        ts_ms: trigger_ts,
        stack_weight: 1.0,
    });

    // ---- 标签 = 实际决策：L1 情景 + L2 形态 ----
    if let Some(sc) = l1_reason(&bg.kind) {
        trace.push(reason(symbol, sc));
    }
    trace.push(reason(symbol, form_reason(form)));
}

// ====================================================================
// 振幅统计 + 虚拟箱体
// ====================================================================

#[derive(Debug, Clone, Copy)]
struct AmpStats {
    mean: f64,
    sigma: f64,
}

/// 虚拟箱体 V(t)：由 k1/k2 极值初始化，最小高度按 ref 校正。
#[derive(Debug, Clone, Copy)]
struct VBox {
    up: f64,
    low: f64,
}

impl VBox {
    fn range(&self) -> f64 {
        self.up - self.low
    }

    fn at(&self, ratio: f64) -> f64 {
        self.low + self.range() * ratio
    }

    /// 只扩不缩：实时极值刷新边界。
    fn expand_to(&mut self, high: f64, low: f64) {
        if high > self.up {
            self.up = high;
        }
        if low < self.low {
            self.low = low;
        }
    }

    /// 未越界时按靠近侧用 ref 重算近侧（远侧作参考）。
    fn recenter_near_side(&mut self, last: f64, ref_amp: f64) {
        let dist_dn = (last - self.low).abs();
        let dist_up = (self.up - last).abs();
        if dist_dn <= dist_up {
            self.low = self.up - ref_amp;
        } else {
            self.up = self.low + ref_amp;
        }
        if self.up <= self.low {
            let mid = (self.up + self.low) / 2.0;
            self.up = mid + ref_amp / 2.0;
            self.low = mid - ref_amp / 2.0;
        }
    }
}

// ====================================================================
// L2：runbox 情景
// ====================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
enum RunForm {
    BreakoutUp,
    BreakoutDown,
    MidReturnYinYang, // 先阴后阳 → 多
    MidReturnYangYin, // 先阳后阴 → 空
    SlopeUp,
    SlopeDown,
    Undefined,
}

// ====================================================================
// 箱体数据结构
// ====================================================================

#[derive(Debug, Clone)]
struct Box {
    low: f64,
    up: f64,
    start_ms: i64,
    end_ms: i64,
    bars: Vec<Candle>,
}

// ====================================================================
// ATR
// ====================================================================

// ====================================================================
// 箱体收集
// ====================================================================

// ====================================================================
// 容差工具
// ====================================================================

// ====================================================================
// 铁顶 / 铁底（按箱体的上沿/下沿比较，不看箱体内部 K 线）
// ====================================================================

// ====================================================================
// 前置扫描：铁顶/铁底背景
// ====================================================================

#[derive(Debug, Clone, PartialEq)]
enum IronBgKind {
    SuperUp,    // 低点连续抬高 + 上沿走平（铁顶）→ 多衰竭
    SuperDown,  // 高点连续降低 + 下沿走平（铁底）→ 空衰竭
    BullCont,   // 低点抬高 + 上沿继续抬高 → 多延续
    BearCont,   // 高点降低 + 下沿继续降低 → 空延续
    Collapse,   // b1/b2 上下沿都走平 → 坍缩箱体（多空决胜）
    Flat,       // 停停停 / 无匹配
}

#[derive(Debug, Clone)]
struct IronBg {
    kind: IronBgKind,
    /// 命中组的中间箱体（贯穿通道判铁顶/铁底用）
    b1: Option<Box>,
    /// 作为 fib 计算基准的 b2 箱体
    b2: Option<Box>,
}

// ====================================================================
// 工具
// ====================================================================

// ====================================================================
// 单测：前置扫描（涨跌势判定 / FIFO / 坍缩）与急转判定
// ====================================================================

#[cfg(test)]
mod tests {
    use super::*;

    /// 造一个箱体：上沿 = up，下沿 = low（铁顶/铁底只比较箱体沿，不看内部 K 线）。
    fn mk_box(start_ms: i64, low: f64, up: f64) -> Box {
        let mut bars = Vec::new();
        let mid = (low + up) / 2.0;
        for i in 0..BOX_BARS {
            bars.push(Candle {
                ts_ms: start_ms + i as i64 * BAR_MS,
                open: mid,
                high: up,
                low,
                close: mid,
                volume: 1.0,
            });
        }
        Box { low, up, start_ms, end_ms: start_ms + BOX_MS, bars }
    }

    fn bars_of(points: &[(f64, f64, f64, f64)], start_ms: i64) -> Vec<Candle> {
        points
            .iter()
            .enumerate()
            .map(|(i, &(o, h, l, c))| Candle {
                ts_ms: start_ms + i as i64 * BAR_MS,
                open: o,
                high: h,
                low: l,
                close: c,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn scan_detects_super_up() {
        // 低点连续抬高 + 上沿走平（铁顶）→ 多衰竭
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 105.0, 118.0),
            mk_box(2 * BOX_MS, 110.0, 118.02),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::SuperUp);
        assert_eq!(bg.b2.unwrap().up, 118.02);
    }

    #[test]
    fn scan_detects_super_down() {
        // 高点连续降低 + 下沿走平（铁底）→ 空衰竭
        let boxes = vec![
            mk_box(0, 110.0, 125.0),
            mk_box(BOX_MS, 105.0, 115.0),
            mk_box(2 * BOX_MS, 105.0, 114.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::SuperDown);
    }

    #[test]
    fn scan_detects_bull_cont() {
        // 低点抬高 + 上沿继续抬高（无铁顶）→ 多延续
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 105.0, 115.0),
            mk_box(2 * BOX_MS, 108.0, 120.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::BullCont);
    }

    #[test]
    fn scan_detects_bear_cont() {
        // 高点降低 + 下沿继续降低（无铁底）→ 空延续
        let boxes = vec![
            mk_box(0, 110.0, 120.0),
            mk_box(BOX_MS, 105.0, 115.0),
            mk_box(2 * BOX_MS, 100.0, 112.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::BearCont);
    }

    #[test]
    fn scan_detects_collapse() {
        // b1/b2 上下沿都走平 → 坍缩箱体
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 105.0, 115.0),
            mk_box(2 * BOX_MS, 105.0, 115.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::Collapse);
    }

    #[test]
    fn scan_flat_when_lows_rise_but_ceiling_falls() {
        // 低点抬高但上沿掉头（既不走平也不继续抬高）→ 不构成任何情景
        let boxes = vec![
            mk_box(0, 100.0, 115.0),
            mk_box(BOX_MS, 104.0, 112.0),
            mk_box(2 * BOX_MS, 108.0, 110.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::Flat);
    }

    #[test]
    fn scan_ignores_boxes_beyond_five() {
        // 最早的 (b0,b1,b2) 组是多延续，但只看最近 5 个箱体 → 滚出窗口，判 Flat
        // 窗口内三个三元组都刻意做成"既不连续抬升也不连续下跌"
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 105.0, 115.0),
            mk_box(2 * BOX_MS, 108.0, 120.0),
            mk_box(3 * BOX_MS, 100.0, 118.0),
            mk_box(4 * BOX_MS, 102.0, 125.0),
            mk_box(5 * BOX_MS, 101.0, 126.0),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::Flat);
    }

    #[test]
    fn scan_keeps_latest_hit_when_older_group_also_matches() {
        // 前后两组都命中 → 取最近一组（b2 是最后一箱）
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 105.0, 118.0),
            mk_box(2 * BOX_MS, 110.0, 118.02),
            mk_box(3 * BOX_MS, 112.0, 118.03),
        ];
        let bg = scan_iron_background(&boxes, 5.0);
        assert_eq!(bg.kind, IronBgKind::SuperUp);
        assert_eq!(bg.b2.unwrap().up, 118.03);
    }

    // ---------------- rev5.2 新增：振幅统计 / 虚拟箱体 / L2 形态 / 决策矩阵 ----------------

    #[test]
    fn amp_stats_weights_recent_more() {
        // 三箱体振幅 10 / 20 / 30，权重 1/2/3 → mean = (10+40+90)/6 = 23.333
        let boxes = vec![
            mk_box(0, 100.0, 110.0),
            mk_box(BOX_MS, 100.0, 120.0),
            mk_box(2 * BOX_MS, 100.0, 130.0),
        ];
        let amp = amp_stats_5m(&boxes, 3).unwrap();
        assert!((amp.mean - 140.0 / 6.0).abs() < 1e-9);
        assert!(amp.sigma > 0.0);
    }

    #[test]
    fn amp_stats_requires_enough_boxes() {
        let boxes = vec![mk_box(0, 100.0, 110.0)];
        assert!(amp_stats_5m(&boxes, 5).is_none());
    }

    #[test]
    fn vbox_pads_to_ref_when_k1k2_too_thin() {
        let bars = bars_of(&[(100.0, 100.2, 99.8, 100.0), (100.0, 100.1, 99.9, 100.0)], 0);
        let v = build_vbox(&bars[0], &bars[1], 10.0, 0.382);
        assert!((v.range() - 10.0).abs() < 1e-9);
    }

    #[test]
    fn vbox_keeps_raw_extremes_when_tall_enough() {
        let bars = bars_of(&[(100.0, 105.0, 95.0, 100.0), (100.0, 106.0, 94.0, 100.0)], 0);
        let v = build_vbox(&bars[0], &bars[1], 10.0, 0.382);
        assert_eq!(v.up, 106.0);
        assert_eq!(v.low, 94.0);
    }

    #[test]
    fn vbox_expand_only_grows() {
        let mut v = VBox { up: 105.0, low: 95.0 };
        v.expand_to(100.0, 100.0);
        assert_eq!((v.up, v.low), (105.0, 95.0));
        v.expand_to(110.0, 90.0);
        assert_eq!((v.up, v.low), (110.0, 90.0));
    }

    #[test]
    fn detect_breakout_up_and_down() {
        let bars = bars_of(&[(100.0, 101.0, 99.0, 100.0), (100.0, 102.0, 98.0, 100.0)], 0);
        let b2 = mk_box(0, 90.0, 110.0);
        let v = VBox { up: 101.5, low: 98.5 };
        assert_eq!(detect_breakout(&bars[0], &bars[1], &v, true, &b2), RunForm::BreakoutUp);
        let v = VBox { up: 102.5, low: 97.5 };
        assert_eq!(detect_breakout(&bars[0], &bars[1], &v, true, &b2), RunForm::Undefined);
    }

    #[test]
    fn classify_forms() {
        // 斜向上：c2 > open1、last >= vf50、低点抬高
        let bars = bars_of(&[(100.0, 101.0, 99.5, 100.5), (100.5, 103.0, 100.2, 102.5)], 0);
        assert_eq!(
            classify_runbox_form(&bars[0], &bars[1], 102.5, 100.0, 0.5),
            RunForm::SlopeUp
        );
        // 中位回归·先阴后阳：open1 与 last 都贴 vf50，先跌后涨
        let bars = bars_of(&[(100.0, 100.2, 99.0, 99.2), (99.2, 100.3, 99.0, 100.1)], 0);
        assert_eq!(
            classify_runbox_form(&bars[0], &bars[1], 100.1, 100.0, 0.3),
            RunForm::MidReturnYinYang
        );
    }

    #[test]
    fn decision_matrix_respects_l1_direction() {
        let up = bars_of(&[(100.0, 103.0, 99.5, 102.5)], 0).remove(0);
        let dn = bars_of(&[(102.0, 102.5, 99.0, 99.5)], 0).remove(0);

        // L1=多：上破 → 贴价多；下破 → 不做
        assert_eq!(decide(Some(Side::Long), RunForm::BreakoutUp, &up), Some((Side::Long, true)));
        assert_eq!(decide(Some(Side::Long), RunForm::BreakoutDown, &dn), None);
        // L1=空：下破 → 贴价空；中位·先阴后阳（多形态）→ 不做
        assert_eq!(decide(Some(Side::Short), RunForm::BreakoutDown, &dn), Some((Side::Short, true)));
        assert_eq!(decide(Some(Side::Short), RunForm::MidReturnYinYang, &up), None);
        // 无前置：只认越界 + 阴阳一致
        assert_eq!(decide(None, RunForm::BreakoutUp, &up), Some((Side::Long, true)));
        assert_eq!(decide(None, RunForm::BreakoutUp, &dn), None);
        assert_eq!(decide(None, RunForm::SlopeUp, &up), None);
    }

    #[test]
    fn shadow_rejection_blocks_false_breakout() {
        // 阳线但长影、收盘回落到 vf50 下方 → 拒绝
        let bar = bars_of(&[(100.0, 110.0, 99.0, 100.5)], 0).remove(0);
        assert!(is_shadow_rejected(&bar, 105.0, Side::Long, 1.0));
        // 实体饱满的阳线 → 不拒绝
        let bar = bars_of(&[(100.0, 106.0, 99.5, 105.5)], 0).remove(0);
        assert!(!is_shadow_rejected(&bar, 105.0, Side::Long, 1.0));
    }

    #[test]
    fn take_profit_is_2r_both_sides() {
        assert_eq!(take_profit(Side::Long, 100.0, 90.0, 2.0), Some(120.0));
        assert_eq!(take_profit(Side::Short, 100.0, 110.0, 2.0), Some(80.0));
        assert_eq!(take_profit(Side::Long, 100.0, 100.0, 2.0), None);
    }
}
