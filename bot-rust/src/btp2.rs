//! BTP2：斐波那契箱体趋势入场（rev2 重构版）。
//!
//! 核心改动（相比旧版）：
//!   1. 前置条件从两箱体 is_super_up/down 改为铁顶/铁底扫描（b1/b2 连续同价位）
//!   2. 决策先于定性：runbox 内 fib50% 穿越方向是硬决策，前置只是参考
//!   3. 翻转箱体：同一个 runbox 内 fib50% 可被反复穿越，每次独立触发决策
//!   4. 场景名称改为 "谁衰竭"（一·多延续 / 二·多衰竭 / 三·空延续 / 四·空衰竭）
//!
//! 四层流程：
//!   ① 前置扫描：从最近已收完的 5m 箱体往前找涨停停 / 跌停停
//!   ② 决策生成：runbox 内各 bar 与 fib50% 的穿越方向 → 多信号
//!   ③ 场景定性：事后给 runbox 贴四种场景标签（给报告看）
//!   ④ 输出：Vec<Signal>（一个 runbox 可多个）
//!
//! 纯决策模块，不产生 I/O。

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

// 场景（事后定性标签，供报告渲染）
const REASON_SC1: &str = "btp2_sc1_long_cont";    // 一·多延续
const REASON_SC2: &str = "btp2_sc2_long_exh";      // 二·多衰竭（空头入场）
const REASON_SC3: &str = "btp2_sc3_short_cont";    // 三·空延续
const REASON_SC4: &str = "btp2_sc4_short_exh";     // 四·空衰竭（多头入场）

// 决策（价格行为优先，每次 fib50 穿越一个）
const REASON_DEC_LONG: &str = "btp2_dec_long";
const REASON_DEC_SHORT: &str = "btp2_dec_short";

/// 硬编码 fib 比率。
const FIB_236: f64 = 0.236;
const FIB_382: f64 = 0.382;
const FIB_500: f64 = 0.500;
const FIB_618: f64 = 0.618;
const FIB_786: f64 = 0.786;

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

    // ---- 参数校验 ----
    if p.min_atr_ratio < 1.0
        || p.atr_n == 0
        || p.tolerance_bps < 0.0
        || p.tp_r_multiple <= 0.0
        || p.warmup_boxes.max(2) < 2
    {
        trace.push(reason(symbol, REASON_BAD_PARAMS));
        return;
    }

    // ---- 数据检查 ----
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

    // ---- ATR ----
    let atr = calc_atr(candles, p.atr_n);
    if atr <= 0.0 {
        return;
    }

    // ---- 已知箱体 ----
    let boxes = collect_known_boxes(candles, now);
    if boxes.len() < 2 {
        trace.push(reason(symbol, REASON_NO_BOXES));
        return;
    }

    // ---- 前置扫描：铁顶/铁底 ----
    // 从最近已知箱体往前找，直到找到涨停停 / 跌停停 / 停停停
    // 输出背景：super_up / super_down / flat
    let bg = scan_iron_background(&boxes, p.tolerance_bps);

    // ---- 运行中箱体 ----
    let Some(runbox) = get_running_box(candles, now) else {
        trace.push(reason(symbol, REASON_NO_RUNBOX));
        return;
    };
    if runbox.bars.is_empty() {
        trace.push(reason(symbol, REASON_RUNBOX_SHORT));
        return;
    }

    // ---- 以 b2（最近已知箱体）为 fib 基准 ----
    // 注意：旧版用 b1，新版用 b2（因为前置扫描已经用到 b2）
    let b2 = bg.b2.as_ref().unwrap_or(&boxes[boxes.len() - 1]);
    let b2_range = b2.up - b2.low;
    if b2_range < p.min_atr_ratio * atr {
        trace.push(reason(symbol, REASON_BOX_ATR));
        return;
    }
    let fib50 = fib(b2.low, b2.up, FIB_500);
    let fib236 = fib(b2.low, b2.up, FIB_236);
    let fib382 = fib(b2.low, b2.up, FIB_382);
    let fib618 = fib(b2.low, b2.up, FIB_618);
    let fib786 = fib(b2.low, b2.up, FIB_786);

    // ===== ② 决策生成：runbox 内 fib50 穿越 =====
    // 入场价/止损根据前置背景（bg.kind）+ 穿越方向（场景）定
    let crosses = detect_fib50_crosses(&runbox.bars, fib50);

    for (cross_bar, direction) in &crosses {
        let (entry, stop, tp) = match direction {
            CrossDir::Down => {
                // 空决策
                match &bg.kind {
                    IronBgKind::SuperUp => {
                        // 二·多衰竭：fib50 入，fib61.8 损
                        let entry = fib50;
                        let stop = fib618;
                        let r = stop - entry;
                        let tp = if r > 0.0 { entry - p.tp_r_multiple * r } else { entry };
                        (entry, stop, tp)
                    }
                    _ => {
                        // 三·空延续 或 其他：fib38.2 入，fib50 损
                        let entry = fib382;
                        let stop = fib50;
                        let r = stop - entry;
                        let tp = if r > 0.0 { entry - p.tp_r_multiple * r } else { entry };
                        (entry, stop, tp)
                    }
                }
            }
            CrossDir::Up => {
                // 多决策
                match &bg.kind {
                    IronBgKind::SuperDown => {
                        // 四·空衰竭：fib50 入，fib23.6 损
                        let entry = fib50;
                        let stop = fib236;
                        let r = entry - stop;
                        let tp = if r > 0.0 { entry + p.tp_r_multiple * r } else { entry };
                        (entry, stop, tp)
                    }
                    _ => {
                        // 一·多延续 或 其他：fib61.8 入，fib50 损
                        let entry = fib618;
                        let stop = fib50;
                        let r = entry - stop;
                        let tp = if r > 0.0 { entry + p.tp_r_multiple * r } else { entry };
                        (entry, stop, tp)
                    }
                }
            }
        };
        let side = match direction {
            CrossDir::Down => Side::Short,
            CrossDir::Up => Side::Long,
        };
        let reason_code = match direction {
            CrossDir::Down => REASON_DEC_SHORT,
            CrossDir::Up => REASON_DEC_LONG,
        };
        let trigger_ts = cross_bar.ts_ms;
        signals.push(crate::types::Signal {
            symbol: symbol.to_string(),
            side,
            entry_price: Some(entry),
            stop_loss: Some(stop),
            take_profit: Some(tp),
            confidence: 0.8,
            source: "btp2".into(),
            reason: reason_code.to_string(),
            ts_ms: trigger_ts,
            stack_weight: 1.0,
        });
    }

    // ===== ③ 场景定性（k0/k1 视角，不泄露 future data）=====
    if runbox.bars.len() >= 2 {
        let k0 = &runbox.bars[0];
        let k1 = &runbox.bars[1];
        let tol = p.tolerance_bps;

        let rb_low = k0.low.min(k1.low);
        let rb_up = k0.high.max(k1.high);

        let scenario_reason = classify_scenario(&bg, k0, k1, rb_low, rb_up, fib236, fib382, fib50, fib618, fib786, tol);
        trace.push(reason(symbol, scenario_reason));
    }

    if crosses.is_empty() {
        trace.push(reason(symbol, REASON_WAIT));
    }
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

fn calc_atr(candles: &[Candle], n: usize) -> f64 {
    let n = n.min(candles.len());
    let start = candles.len() - n;
    let mut sum = 0.0;
    for c in &candles[start..] {
        sum += c.high - c.low;
    }
    sum / n as f64
}

// ====================================================================
// 箱体收集
// ====================================================================

fn collect_known_boxes(candles: &[Candle], now_ms: i64) -> Vec<Box> {
    let block = BOX_MS;
    let mut result = Vec::new();

    let last_complete = now_ms.div_euclid(block) * block;
    let first = candles[0].ts_ms.div_euclid(block) * block;

    let mut cur_start = first;
    while cur_start + block <= last_complete {
        let idx = candles.partition_point(|c| c.ts_ms < cur_start);
        let end_idx = candles.partition_point(|c| c.ts_ms < cur_start + block);
        if end_idx - idx >= BOX_BARS {
            let bars = candles[idx..end_idx].to_vec();
            let mut low = f64::INFINITY;
            let mut up = f64::NEG_INFINITY;
            for c in &bars {
                low = low.min(c.low);
                up = up.max(c.high);
            }
            result.push(Box { low, up, start_ms: cur_start, end_ms: cur_start + block, bars });
        }
        cur_start += block;
    }
    result
}

fn get_running_box(candles: &[Candle], now_ms: i64) -> Option<Box> {
    let block = BOX_MS;
    let start = now_ms.div_euclid(block) * block;
    let idx = candles.partition_point(|c| c.ts_ms < start);
    let end_idx = candles.partition_point(|c| c.ts_ms < start + block);
    let bars = candles[idx..end_idx].to_vec();
    if bars.is_empty() {
        return None;
    }
    let mut low = f64::INFINITY;
    let mut up = f64::NEG_INFINITY;
    for c in &bars {
        low = low.min(c.low);
        up = up.max(c.high);
    }
    Some(Box { low, up, start_ms: start, end_ms: start + block, bars })
}

// ====================================================================
// 斐波那契 + 容差工具
// ====================================================================

fn fib(low: f64, up: f64, ratio: f64) -> f64 {
    low + (up - low) * ratio
}

fn bps_diff(a: f64, b: f64) -> f64 {
    let avg = (a + b) / 2.0;
    if avg <= 0.0 { f64::INFINITY } else { (a - b).abs() / avg * 10000.0 }
}

fn touches_from_below(bar_high: f64, fib_level: f64, tol_bps: f64) -> bool {
    bar_high >= fib_level - tol_bps / 10000.0 * fib_level
}

fn touches_from_above(bar_low: f64, fib_level: f64, tol_bps: f64) -> bool {
    bar_low <= fib_level + tol_bps / 10000.0 * fib_level
}

// ====================================================================
// 铁顶 / 铁底（函数本身不改，判定位置移到箱体内部扫描）
// ====================================================================

fn is_iron_floor(k0: &Candle, k1: &Candle, tol_bps: f64) -> bool {
    bps_diff(k0.low, k1.low) <= tol_bps
}

fn is_iron_ceiling(k0: &Candle, k1: &Candle, tol_bps: f64) -> bool {
    bps_diff(k0.high, k1.high) <= tol_bps
}

/// 扫描一个箱体内部是否存在铁底（任一对相邻 K 线 low 接近）
fn box_has_iron_floor(bx: &Box, tol_bps: f64) -> bool {
    for pair in bx.bars.windows(2) {
        if is_iron_floor(&pair[0], &pair[1], tol_bps) {
            return true;
        }
    }
    false
}

/// 扫描一个箱体内部是否存在铁顶
fn box_has_iron_ceiling(bx: &Box, tol_bps: f64) -> bool {
    for pair in bx.bars.windows(2) {
        if is_iron_ceiling(&pair[0], &pair[1], tol_bps) {
            return true;
        }
    }
    false
}

// ====================================================================
// 前置扫描：铁顶/铁底背景
// ====================================================================

#[derive(Debug, Clone, PartialEq)]
enum IronBgKind {
    SuperUp,    // 涨停停：b1 铁顶 + b2 铁顶
    SuperDown,  // 跌停停：b1 铁底 + b2 铁底
    Flat,       // 停停停：横盘
}

#[derive(Debug, Clone)]
struct IronBg {
    kind: IronBgKind,
    /// 作为 fib 计算基准的 b2 箱体
    b2: Option<Box>,
}

/// 从最近已知箱体往前扫，找到背景模式。
/// 扫描顺序：boxes 按时间升序（旧→新），所以 boxes[i-2]=b0, boxes[i-1]=b1, boxes[i]=b2
///
/// 关键修正：涨停停/跌停停必须**先有方向**再有衰竭。
///   涨停停 = (b0→b1→b2 整体上涨: low/up 连续抬升) + b1 铁顶 + b2 铁顶
///   跌停停 = (b0→b1→b2 整体下跌: low/up 连续下降) + b1 铁底 + b2 铁底
fn scan_iron_background(boxes: &[Box], tol_bps: f64) -> IronBg {
    for i in (2..boxes.len()).rev() {
        let b0 = &boxes[i - 2];
        let b1 = &boxes[i - 1];
        let b2 = &boxes[i];

        let b1_floor = box_has_iron_floor(b1, tol_bps);
        let b1_ceil = box_has_iron_ceiling(b1, tol_bps);
        let b2_floor = box_has_iron_floor(b2, tol_bps);
        let b2_ceil = box_has_iron_ceiling(b2, tol_bps);

        // 方向判定：三箱体连续方向
        let rising = b1.low > b0.low && b1.up > b0.up
                  && b2.low > b1.low && b2.up > b1.up;
        let falling = b1.low < b0.low && b1.up < b0.up
                   && b2.low < b1.low && b2.up < b1.up;

        // 衰竭判定：最后两个箱体的铁顶/铁底
        let super_up = rising && b1_ceil && b2_ceil;
        let super_down = falling && b1_floor && b2_floor;
        let flat = (b1_floor && b1_ceil) && (b2_floor && b2_ceil); // 停停停

        if flat {
            continue;
        }

        if super_up {
            return IronBg { kind: IronBgKind::SuperUp, b2: Some(b2.clone()) };
        }
        if super_down {
            return IronBg { kind: IronBgKind::SuperDown, b2: Some(b2.clone()) };
        }
    }

    IronBg { kind: IronBgKind::Flat, b2: boxes.last().cloned() }
}

// ====================================================================
// fib50 穿越检测（决策层）
// ====================================================================

#[derive(Debug, Clone, Copy, PartialEq)]
enum CrossDir { Up, Down }

/// 检测 runbox 内各 bar 对 fib50 的穿越事件。
/// 规则：从上一根 bar 的 close 到当前 bar 的 open/close，若跨越 fib50 则记一次穿越。
/// 同一 bar 自身 straddle（low<fib50<high）也视为潜在穿越，但我们只用 bar 边界来判定，
/// 避免未来数据泄露——bar close 收盘后，下一根 bar 的 open 才是新的决策时点。
fn detect_fib50_crosses(bars: &[Candle], fib50: f64) -> Vec<(&Candle, CrossDir)> {
    let mut result = Vec::new();
    if bars.is_empty() {
        return result;
    }

    // 当前 bar 是我们检测的目标，prev_close 是状态记忆
    let mut prev_close: f64 = bars[0].open; // 用 runbox 起始 bar 的 open 作为起始状态
    for bar in bars {
        let bar_open = bar.open;
        let bar_close = bar.close;

        // 检查从 prev_close → bar_open 是否穿越
        let prev_state = prev_close > fib50;
        let open_state = bar_open > fib50;
        if prev_state != open_state {
            let dir = if bar_open < fib50 { CrossDir::Down } else { CrossDir::Up };
            result.push((bar, dir));
        }

        // 检查从 bar_open → bar_close 是否穿越（bar 自身 straddle）
        let close_state = bar_close > fib50;
        if open_state != close_state {
            let dir = if bar_close < fib50 { CrossDir::Down } else { CrossDir::Up };
            result.push((bar, dir));
        }

        prev_close = bar_close;
    }

    result
}

// ====================================================================
// 场景定性（分类层，给报告看）
// ====================================================================

fn classify_scenario(
    bg: &IronBg,
    k0: &Candle,
    k1: &Candle,
    rb_low: f64,
    rb_up: f64,
    fib236: f64,
    _fib382: f64,
    fib50: f64,
    _fib618: f64,
    fib786: f64,
    tol_bps: f64,
) -> &'static str {
    let tol_frac = tol_bps / 10000.0;

    // === 场景二·多衰竭（空头入场）===
    // 前置：涨停停（b1/b2 铁顶）
    // runbox: fib50 向下穿 或 连 fib78.6 都没摸到
    if bg.kind == IronBgKind::SuperUp {
        let rb_down_fib50 = rb_low < fib50;
        let never_touch_786 = rb_up < fib786 - tol_frac * fib786;
        if rb_down_fib50 || never_touch_786 {
            return REASON_SC2;
        }
    }

    // === 场景四·空衰竭（多头入场）===
    // 前置：跌停停（b1/b2 铁底）
    // runbox: 自上而下走但 fib78.6 没能突破
    if bg.kind == IronBgKind::SuperDown {
        let top_blocked = rb_up < fib786 - tol_frac * fib786;
        // "自上而下走" = k0.open > k1.close（价格在下跌）或 rb_low < k0.open
        let going_down = k1.close < k0.open || rb_low < k0.low;
        if top_blocked && going_down {
            return REASON_SC4;
        }
    }

    // === 场景一·多延续 ===
    // 触碰 fib78.6% 向上 + k0/k1 回调没跌破 fib50~61.8 区间
    let touch_786 = touches_from_below(rb_up, fib786, tol_bps);
    let cb_ok = rb_low >= fib50; // 没跌破 fib50（守住中位偏上）
    if touch_786 && cb_ok {
        return REASON_SC1;
    }

    // === 场景三·空延续 ===
    // 触碰 fib23.6% 向下 + k0/k1 反弹没上破 fib38.2~50 区间
    let touch_236 = touches_from_above(rb_low, fib236, tol_bps);
    let rb_ok = rb_up <= fib50; // 没上破 fib50（守住中位偏下）
    if touch_236 && rb_ok {
        return REASON_SC3;
    }

    // 都不匹配 → 默认贴一个等待标签（不是四种正式场景之一）
    REASON_WAIT
}

// ====================================================================
// 工具
// ====================================================================

fn reason(symbol: &str, msg: &str) -> DecisionTrace {
    DecisionTrace { symbol: symbol.into(), reason: msg.into() }
}
