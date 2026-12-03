//! 全市场横盘扫描（range_watch）的纯计算层：分类、评分、触发价。
//!
//! 文档：`docs/strategy/range_scan_breakout.md` §4、§5.1。
//! 本模块无 I/O、无订单、无交易判定；只把已收盘 1H K 线 + 参数换算成
//! 完整的分类结果（含特征、评分、触发价、拒绝理由）。
//!
//! Python 端 P0 参考实现：`src/bigbi/range_watch/classify.py`。
//! 这里 1:1 移植，字段命名、计算口径保持一致，便于 parity 测试。

use crate::types::Candle;
use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// 参数结构体（与 Python ScanParams 对齐）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeWatchParams {
    // ---- 横盘窗口 ----
    pub range_bars: usize,
    pub min_range_bars: usize,
    pub max_box_pct: f64,
    pub max_er: f64,
    pub min_containment: f64,
    pub max_slope_pct_per_hour: f64,
    pub min_price_pos_in_box: f64,

    // ---- EMA 辅助 ----
    pub ema_fast: usize,
    pub ema_slow: usize,
    pub ema_max_band_pct: f64,
    pub ema_band_ref: f64,
    pub w_ema: f64,
    pub ema_trend_min_band_pct: f64,

    // ---- 前置脉冲 ----
    pub impulse_min_bars: usize,
    pub impulse_max_bars: usize,
    pub pump_min_pct: f64,
    pub pump_min_er: f64,
    pub retrace_max: f64,

    // ---- 太阳太阴前驱 ----
    pub require_sun_moon: bool,
    pub sun_moon_min_body_pct: f64,
    pub sun_moon_min_body_ratio: f64,
    pub sun_moon_lookback: usize,
    pub sun_moon_max_bars: usize,
    pub sm_max_age_hours: usize,
    pub contrast_ratio: f64,
    pub contrast_pre_bars: usize,
    pub w_sun_moon: f64,
    pub w_freshness: f64,

    // ---- 评分权重 ----
    pub w_box: f64,
    pub w_time: f64,
    pub w_er: f64,
    pub w_sym: f64,
    pub w_vol: f64,
    pub w_slope_penalty: f64,
    pub time_ref_bars: usize,

    // ---- 触发价 ----
    pub move_ratio: f64,
    pub min_move_pct: f64,
    pub breakout_buffer_pct: f64,
}

impl Default for RangeWatchParams {
    fn default() -> Self {
        Self {
            range_bars: 4,
            min_range_bars: 3,
            max_box_pct: 7.0,
            max_er: 0.35,
            min_containment: 0.70,
            max_slope_pct_per_hour: 0.30,
            min_price_pos_in_box: 0.15,
            ema_fast: 10,
            ema_slow: 30,
            ema_max_band_pct: 0.0,
            ema_band_ref: 2.0,
            w_ema: 0.15,
            ema_trend_min_band_pct: 1.0,
            impulse_min_bars: 3,
            impulse_max_bars: 72,
            pump_min_pct: 5.0,
            pump_min_er: 0.40,
            retrace_max: 0.60,
            require_sun_moon: true,
            sun_moon_min_body_pct: 4.0,
            sun_moon_min_body_ratio: 0.60,
            sun_moon_lookback: 6,
            sun_moon_max_bars: 3,
            sm_max_age_hours: 8,
            contrast_ratio: 0.5,
            contrast_pre_bars: 24,
            w_sun_moon: 0.15,
            w_freshness: 0.20,
            w_box: 0.35,
            w_time: 0.20,
            w_er: 0.20,
            w_sym: 0.15,
            w_vol: 0.10,
            w_slope_penalty: 0.50,
            time_ref_bars: 24,
            move_ratio: 1.30,
            min_move_pct: 0.30,
            breakout_buffer_pct: 0.05,
        }
    }
}

// ---------------------------------------------------------------------------
// 结果结构体（与 Python analyze() 返回 dict 字段对齐）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RangeWatchResult {
    pub n_bars: usize,
    pub qualified: bool,
    pub state: Option<String>,
    pub direction: String,
    pub reject_reasons: Vec<String>,

    pub box_high: f64,
    pub box_low: f64,
    pub mid: f64,
    pub B_pct: f64,
    pub ER: f64,
    pub contain: f64,
    pub slope_pct: f64,
    pub p0: f64,
    pub last_close: f64,

    pub ema_band_pct: f64,
    pub ema_fast_slope_pct: f64,
    pub ema_fast_last: f64,
    pub ema_slow_last: f64,
    pub ema_ready: bool,

    pub impulse_ret_pct: f64,
    pub impulse_hours: usize,
    pub impulse_ER: f64,
    pub retrace: f64,
    pub ema_trend_used: bool,

    pub sm_found: bool,
    pub sm_body_pct: f64,
    pub sm_body_ratio: f64,
    pub sm_range_pct: f64,
    pub sm_dir: i32,
    pub sm_bars: usize,
    pub sm_idx: i32,
    pub sm_age_hours: usize,
    pub sm_retrace: f64,
    pub pre_range_pct: f64,
    pub contrast_ok: bool,

    pub vol_shrink: f64,
    pub score: f64,

    pub lever: f64,
    pub D_entry_pct: f64,
    pub trigger_up: f64,
    pub trigger_down: f64,
}

// ---------------------------------------------------------------------------
// 辅助函数
// ---------------------------------------------------------------------------

fn linreg_slope(xs: &[f64], ys: &[f64]) -> f64 {
    let n = xs.len();
    if n < 2 {
        return 0.0;
    }
    let mx: f64 = xs.iter().sum::<f64>() / n as f64;
    let my: f64 = ys.iter().sum::<f64>() / n as f64;
    let den: f64 = xs.iter().map(|x| (x - mx).powi(2)).sum();
    if den == 0.0 {
        return 0.0;
    }
    xs.iter()
        .zip(ys.iter())
        .map(|(x, y)| (x - mx) * (y - my))
        .sum::<f64>()
        / den
}

fn ema(values: &[f64], period: usize) -> Vec<f64> {
    let n = values.len();
    let mut out = vec![0.0; n];
    if period == 0 || n < period {
        return out;
    }
    let k = 2.0 / (period as f64 + 1.0);
    let prev = values[..period].iter().sum::<f64>() / period as f64;
    out[period - 1] = prev;
    for i in period..n {
        out[i] = values[i] * k + out[i - 1] * (1.0 - k);
    }
    out
}

// ---------------------------------------------------------------------------
// 主分类函数
// ---------------------------------------------------------------------------

/// 分析单个币种的 1H K 线，返回完整分类结果。
///
/// `bars` 必须是已收盘的 1H K 线，按时间升序排列。
/// `lever` 是该币种的最大交易所杠杆；<=0 时退化为 1.0。
/// `last_price` 是锚定现价 P0；None 或 <=0 时用最后一根 K 线收盘价。
pub fn classify_market(
    bars: &[Candle],
    params: &RangeWatchParams,
    lever: f64,
    last_price: Option<f64>,
) -> RangeWatchResult {
    let n = bars.len();
    let mut result = RangeWatchResult {
        n_bars: n,
        qualified: false,
        state: None,
        direction: "both".to_string(),
        reject_reasons: Vec::new(),
        box_high: 0.0,
        box_low: 0.0,
        mid: 0.0,
        B_pct: 0.0,
        ER: 0.0,
        contain: 0.0,
        slope_pct: 0.0,
        p0: 0.0,
        last_close: 0.0,
        ema_band_pct: 0.0,
        ema_fast_slope_pct: 0.0,
        ema_fast_last: 0.0,
        ema_slow_last: 0.0,
        ema_ready: false,
        impulse_ret_pct: 0.0,
        impulse_hours: 0,
        impulse_ER: 0.0,
        retrace: 0.0,
        ema_trend_used: false,
        sm_found: false,
        sm_body_pct: 0.0,
        sm_body_ratio: 0.0,
        sm_range_pct: 0.0,
        sm_dir: 0,
        sm_bars: 0,
        sm_idx: -1,
        sm_age_hours: 0,
        sm_retrace: 0.0,
        pre_range_pct: 0.0,
        contrast_ok: false,
        vol_shrink: 0.0,
        score: 0.0,
        lever: 0.0,
        D_entry_pct: 0.0,
        trigger_up: 0.0,
        trigger_down: 0.0,
    };

    let k = params.range_bars;
    let need = k + params.impulse_max_bars + 1;
    if n < need {
        result.reject_reasons.push(format!("bars不足({n}<{need})"));
        return result;
    }

    let closes: Vec<f64> = bars.iter().map(|b| b.close).collect();
    let p0 = match last_price {
        Some(p) if p > 0.0 => p,
        _ => closes[n - 1],
    };

    // ---------- 横盘窗口 ----------
    let win = &bars[n - k..n];
    let box_high = win.iter().map(|b| b.high).fold(f64::NEG_INFINITY, f64::max);
    let box_low = win.iter().map(|b| b.low).fold(f64::INFINITY, f64::min);
    let mid = (box_high + box_low) / 2.0;
    let b_val = if mid > 0.0 {
        (box_high - box_low) / mid
    } else {
        0.0
    };
    let half = box_high - box_low;

    // ER_K
    let c_ext = &closes[n - k - 1..n];
    let er = if c_ext.len() >= 2 {
        let denom: f64 = (1..c_ext.len())
            .map(|i| (c_ext[i] - c_ext[i - 1]).abs())
            .sum();
        (c_ext[c_ext.len() - 1] - c_ext[0]).abs() / denom.max(1e-12)
    } else {
        0.0
    };

    // contain
    let contain_count = win
        .iter()
        .filter(|b| {
            let c = b.close;
            c >= box_low + 0.2 * half && c <= box_high - 0.2 * half
        })
        .count();
    let contain = contain_count as f64 / k as f64;

    // slope
    let xs: Vec<f64> = (0..k).map(|i| i as f64).collect();
    let ys: Vec<f64> = win.iter().map(|b| b.close.ln()).collect();
    let slope = linreg_slope(&xs, &ys);
    let slope_pct = (slope.exp() - 1.0) * 100.0;

    result.box_high = box_high;
    result.box_low = box_low;
    result.mid = mid;
    result.B_pct = b_val * 100.0;
    result.ER = er;
    result.contain = contain;
    result.slope_pct = slope_pct;
    result.p0 = p0;
    result.last_close = closes[n - 1];

    // ---------- EMA ----------
    let ema_fast_all = ema(&closes, params.ema_fast);
    let ema_slow_all = ema(&closes, params.ema_slow);
    let ef_win = &ema_fast_all[n - k..n];
    let es_win = &ema_slow_all[n - k..n];
    let ema_ready = !ef_win.is_empty()
        && ef_win[ef_win.len() - 1] > 0.0
        && !es_win.is_empty()
        && es_win[es_win.len() - 1] > 0.0;
    let ef_last = if ema_ready {
        ef_win[ef_win.len() - 1]
    } else {
        0.0
    };
    let es_last = if ema_ready {
        es_win[es_win.len() - 1]
    } else {
        0.0
    };

    let (ema_band_pct, ema_fast_slope_pct) = if ema_ready && mid > 0.0 {
        let band = (ef_last - es_last).abs() / mid * 100.0;
        let slope = if ef_win[0] > 0.0 {
            (ef_last / ef_win[0] - 1.0) / k as f64 * 100.0
        } else {
            0.0
        };
        (band, slope)
    } else {
        (0.0, 0.0)
    };

    result.ema_band_pct = ema_band_pct;
    result.ema_fast_slope_pct = ema_fast_slope_pct;
    result.ema_fast_last = ef_last;
    result.ema_slow_last = es_last;
    result.ema_ready = ema_ready;

    // ---------- 横盘硬门槛 ----------
    let mut reasons: Vec<String> = Vec::new();
    if b_val * 100.0 > params.max_box_pct {
        reasons.push(format!("B={:.2}%>{}%", b_val * 100.0, params.max_box_pct));
    }
    if er > params.max_er {
        reasons.push(format!("ER={:.3}>{}", er, params.max_er));
    }
    if contain < params.min_containment {
        reasons.push(format!("contain={:.2}<{}", contain, params.min_containment));
    }
    if slope_pct.abs() > params.max_slope_pct_per_hour {
        reasons.push(format!(
            "|slope|={:.3}%>{}%",
            slope_pct.abs(),
            params.max_slope_pct_per_hour
        ));
    }
    if k < params.min_range_bars {
        reasons.push(format!("range_bars={k}<{}", params.min_range_bars));
    }
    let inner_lo = box_low + params.min_price_pos_in_box * half;
    let inner_hi = box_high - params.min_price_pos_in_box * half;
    if !(inner_lo..=inner_hi).contains(&p0) {
        reasons.push(format!(
            "price {p0:.4} 不在箱体内 [{inner_lo:.4},{inner_hi:.4}]"
        ));
    }
    if ema_ready && params.ema_max_band_pct > 0.0 && ema_band_pct > params.ema_max_band_pct {
        reasons.push(format!(
            "ema_band={ema_band_pct:.2}%>{}%",
            params.ema_max_band_pct
        ));
    }
    if !reasons.is_empty() {
        result.reject_reasons = reasons;
        return result;
    }

    // ---------- 前置脉冲 ----------
    let pre_end = n - k;
    let mut best: Option<(f64, f64, f64, usize, usize)> = None;
    for back in params.impulse_min_bars..=params.impulse_max_bars {
        let start = pre_end.saturating_sub(back);
        if start >= pre_end {
            break;
        }
        let seg = &closes[start..pre_end];
        if seg.len() < 2 {
            continue;
        }
        let ret = seg[seg.len() - 1] / seg[0] - 1.0;
        let denom: f64 = (1..seg.len()).map(|i| (seg[i] - seg[i - 1]).abs()).sum();
        let w_er = (seg[seg.len() - 1] - seg[0]).abs() / denom.max(1e-12);
        if ret.abs() * 100.0 >= params.pump_min_pct && w_er >= params.pump_min_er {
            match best {
                None => best = Some((ret.abs(), ret, w_er, start, back)),
                Some((prev_abs, _, _, _, _)) if ret.abs() > prev_abs => {
                    best = Some((ret.abs(), ret, w_er, start, back));
                }
                _ => {}
            }
        }
    }

    let state: String;
    if let Some((_, ret, w_er, s, hours)) = best {
        let seg_high = bars[s..pre_end]
            .iter()
            .map(|b| b.high)
            .fold(f64::NEG_INFINITY, f64::max);
        let seg_low = bars[s..pre_end]
            .iter()
            .map(|b| b.low)
            .fold(f64::INFINITY, f64::min);
        let seg_start_close = closes[s];
        let retrace: f64;
        if ret >= 0.0 {
            let denom_r = seg_high - seg_start_close;
            retrace = if denom_r > 0.0 {
                (seg_high - p0) / denom_r
            } else {
                0.0
            };
            state = if retrace <= params.retrace_max {
                "post_pump".to_string()
            } else {
                "flat".to_string()
            };
        } else {
            let denom_r = seg_start_close - seg_low;
            retrace = if denom_r > 0.0 {
                (p0 - seg_low) / denom_r
            } else {
                0.0
            };
            state = if retrace <= params.retrace_max {
                "post_dump".to_string()
            } else {
                "flat".to_string()
            };
        }
        result.impulse_ret_pct = ret * 100.0;
        result.impulse_hours = hours;
        result.impulse_ER = w_er;
        result.retrace = retrace;
        result.ema_trend_used = false;
    } else {
        let ema_trend_used;
        if params.ema_trend_min_band_pct > 0.0
            && ema_ready
            && ema_band_pct >= params.ema_trend_min_band_pct
        {
            state = if ef_last > es_last {
                "post_pump".to_string()
            } else {
                "post_dump".to_string()
            };
            ema_trend_used = true;
        } else {
            state = "flat".to_string();
            ema_trend_used = false;
        }
        result.impulse_ret_pct = 0.0;
        result.impulse_hours = 0;
        result.impulse_ER = 0.0;
        result.retrace = 0.0;
        result.ema_trend_used = ema_trend_used;
    }

    // ---------- 太阳太阴 ----------
    let mut sm_found = false;
    let mut sm_body_pct = 0.0;
    let mut sm_body_ratio = 0.0;
    let mut sm_range_pct = 0.0;
    let mut sm_dir: i32 = 0;
    let mut sm_bars = 0usize;
    let mut sm_idx: i32 = -1;
    let mut sm_high = 0.0;
    let mut sm_low = 0.0;
    let mut sm_open = 0.0;
    let mut best_body = -1.0f64;

    let e_lo = (pre_end as i32 - params.sun_moon_lookback as i32).max(0) as usize;
    for e in e_lo..=pre_end {
        for l in 1..=params.sun_moon_max_bars {
            let s = e.saturating_sub(l);
            if s >= e {
                continue;
            }
            let seg_open = bars[s].open;
            let seg_close = bars[e - 1].close;
            if seg_open <= 0.0 {
                continue;
            }
            let body = seg_close - seg_open;
            let body_pct = body.abs() / seg_open * 100.0;
            if body_pct < params.sun_moon_min_body_pct {
                continue;
            }
            let seg_high = bars[s..e]
                .iter()
                .map(|b| b.high)
                .fold(f64::NEG_INFINITY, f64::max);
            let seg_low = bars[s..e]
                .iter()
                .map(|b| b.low)
                .fold(f64::INFINITY, f64::min);
            let rng = seg_high - seg_low;
            let body_ratio = if rng > 0.0 { body.abs() / rng } else { 0.0 };
            if body_ratio < params.sun_moon_min_body_ratio {
                continue;
            }
            let better = body_pct > best_body
                || (body_pct == best_body && l < sm_bars)
                || (body_pct == best_body && l == sm_bars && (e as i32) > sm_idx);
            if better {
                best_body = body_pct;
                sm_body_pct = body_pct;
                sm_body_ratio = body_ratio;
                sm_range_pct = if seg_open > 0.0 {
                    rng / seg_open * 100.0
                } else {
                    0.0
                };
                sm_dir = if body > 0.0 { 1 } else { -1 };
                sm_bars = l;
                sm_idx = e as i32;
                sm_high = seg_high;
                sm_low = seg_low;
                sm_open = seg_open;
                sm_found = true;
            }
        }
    }

    // 对比度
    let (contrast_ok, pre_range_pct) = if sm_found {
        let cs = ((sm_idx as usize).saturating_sub(sm_bars + params.contrast_pre_bars)).max(0);
        let pre_win_bars = &bars[cs..sm_idx as usize];
        if !pre_win_bars.is_empty() {
            let ph = pre_win_bars
                .iter()
                .map(|b| b.high)
                .fold(f64::NEG_INFINITY, f64::max);
            let pl = pre_win_bars
                .iter()
                .map(|b| b.low)
                .fold(f64::INFINITY, f64::min);
            let pmid = (ph + pl) / 2.0;
            let pct = if pmid > 0.0 {
                (ph - pl) / pmid * 100.0
            } else {
                0.0
            };
            let ok = pct > 0.0 && b_val * 100.0 <= params.contrast_ratio * pct;
            (ok, pct)
        } else {
            (false, 0.0)
        }
    } else {
        (false, 0.0)
    };

    let sm_retrace = if sm_found {
        if sm_dir > 0 {
            let denom = sm_high - sm_open;
            if denom > 0.0 {
                (sm_high - p0) / denom
            } else {
                0.0
            }
        } else if sm_dir < 0 {
            let denom = sm_open - sm_low;
            if denom > 0.0 {
                (p0 - sm_low) / denom
            } else {
                0.0
            }
        } else {
            0.0
        }
    } else {
        0.0
    };

    let sm_age_hours = if sm_found {
        n.saturating_sub(sm_idx as usize)
    } else {
        0
    };

    result.sm_found = sm_found;
    result.sm_body_pct = sm_body_pct;
    result.sm_body_ratio = sm_body_ratio;
    result.sm_range_pct = sm_range_pct;
    result.sm_dir = sm_dir;
    result.sm_bars = sm_bars;
    result.sm_idx = sm_idx;
    result.sm_age_hours = sm_age_hours;
    result.sm_retrace = sm_retrace;
    result.pre_range_pct = pre_range_pct;
    result.contrast_ok = contrast_ok;

    // 太阳太阴硬门槛
    if params.require_sun_moon {
        let mut sm_reasons: Vec<String> = Vec::new();
        if !sm_found {
            sm_reasons.push("无太阳太阴前驱".to_string());
        } else if !contrast_ok {
            sm_reasons.push(format!(
                "contrast不足 B={:.2}% > {}×前驱{pre_range_pct:.2}%",
                b_val * 100.0,
                params.contrast_ratio
            ));
        } else if params.sm_max_age_hours > 0 && sm_age_hours > params.sm_max_age_hours {
            sm_reasons.push(format!(
                "太阳太阴太旧 {sm_age_hours}h>{}h",
                params.sm_max_age_hours
            ));
        }
        if !sm_reasons.is_empty() {
            result.reject_reasons = sm_reasons;
            return result;
        }
    }

    // 太阳太阴方向覆盖
    let state = if sm_found {
        if sm_dir > 0 {
            "post_pump".to_string()
        } else {
            "post_dump".to_string()
        }
    } else {
        state
    };

    // ---------- 成交量萎缩 ----------
    let box_vol: f64 = win.iter().map(|b| b.volume).sum::<f64>() / k as f64;
    let pre_pre =
        bars[(pre_end as i32 - params.impulse_max_bars as i32).max(0) as usize..pre_end].to_vec();
    let pre_vol: f64 = if !pre_pre.is_empty() {
        pre_pre.iter().map(|b| b.volume).sum::<f64>() / pre_pre.len() as f64
    } else {
        box_vol
    };
    let vol_shrink = if pre_vol > 0.0 {
        1.0 - 1.0_f64.min(box_vol / pre_vol)
    } else {
        0.0
    };
    result.vol_shrink = vol_shrink;

    // ---------- 评分 ----------
    let mut score = params.w_box * (1.0 - 1.0_f64.min((b_val * 100.0) / params.max_box_pct))
        + params.w_time * 1.0_f64.min(k as f64 / params.time_ref_bars as f64)
        + params.w_er * (1.0 - er)
        + params.w_sym * contain
        + params.w_vol * vol_shrink
        - params.w_slope_penalty * (slope_pct.abs() / params.max_slope_pct_per_hour);

    if ema_ready {
        let ema_term = 0.0_f64.max(1.0 - ema_band_pct / params.ema_band_ref);
        score += params.w_ema * ema_term;
    }
    if sm_found {
        let sm_ref = 1e-9_f64.max(params.sun_moon_min_body_pct * 2.0);
        score += params.w_sun_moon * 1.0_f64.min(sm_body_pct / sm_ref);
    }
    if sm_found && params.sm_max_age_hours > 0 {
        let freshness = 0.0_f64.max(1.0 - sm_age_hours as f64 / params.sm_max_age_hours as f64);
        score += params.w_freshness * freshness;
    }
    result.score = score;

    // ---------- 触发价 ----------
    let l = if lever > 0.0 { lever } else { 1.0 };
    let d_entry = ((params.move_ratio / l).max(params.min_move_pct / 100.0)) as f64;
    let buf = params.breakout_buffer_pct / 100.0;
    let trigger_up = (p0 * (1.0 + d_entry)).max(box_high * (1.0 + buf));
    let trigger_down = (p0 * (1.0 - d_entry)).min(box_low * (1.0 - buf));
    let direction = if state == "post_pump" {
        "long".to_string()
    } else if state == "post_dump" {
        "short".to_string()
    } else {
        "both".to_string()
    };

    result.state = Some(state);
    result.lever = l;
    result.D_entry_pct = d_entry * 100.0;
    result.trigger_up = trigger_up;
    result.trigger_down = trigger_down;
    result.direction = direction;
    result.qualified = true;
    result
}
