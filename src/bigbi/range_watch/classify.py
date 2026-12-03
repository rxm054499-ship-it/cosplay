"""range_watch 分类 / 评分 / 触发价（P0 纯函数参考实现，无 I/O）。

对齐 docs/strategy/range_scan_breakout.md §4、§5.1。
本模块只做计算：输入是已收盘 1H K 线列表（时间升序，每根含 o/h/l/c/v），
输出一个带全部特征与判定理由的 dict。失败/不入选一律 fail closed：qualified=False
并写明 reject_reasons，绝不填默认值糊弄（AGENTS.md §4）。

P1 将 1:1 移植到 bot-rust/src/range_watch.rs 经 PyO3 暴露；这里的函数签名、
字段命名保持稳定，便于移植与 parity 测试。
"""

from __future__ import annotations

import math

from .params import ScanParams


def _linreg_slope(xs: list[float], ys: list[float]) -> float:
    n = len(xs)
    if n < 2:
        return 0.0
    mx = sum(xs) / n
    my = sum(ys) / n
    den = sum((x - mx) ** 2 for x in xs)
    if den == 0:
        return 0.0
    return sum((xs[i] - mx) * (ys[i] - my) for i in range(n)) / den


def _ema(values: list[float], period: int) -> list[float]:
    """返回与 values 等长的 EMA 序列；前 period-1 个为 0.0（预热不足，不可用）。"""
    out = [0.0] * len(values)
    if period <= 0 or len(values) < period:
        return out
    k = 2.0 / (period + 1)
    prev = sum(values[:period]) / period  # 用 SMA 播种
    out[period - 1] = prev
    for i in range(period, len(values)):
        prev = values[i] * k + prev * (1.0 - k)
        out[i] = prev
    return out


def analyze(
    bars: list[dict],
    params: ScanParams,
    lever: float,
    last_price: float | None = None,
) -> dict:
    """分析单个币种。返回 dict（含 qualified/state/score/特征/reject_reasons）。"""
    n = len(bars)
    res: dict = {
        "n_bars": n,
        "qualified": False,
        "state": None,
        "reject_reasons": [],
    }
    K = params.range_bars
    need = K + params.impulse_max_bars + 1
    if n < need:
        res["reject_reasons"].append(f"bars不足({n}<{need})")
        return res

    closes = [float(b["c"]) for b in bars]
    p0 = float(last_price) if last_price is not None and last_price > 0 else closes[-1]

    # ---------- 横盘窗口：最后 K 根 ----------
    win = bars[n - K :]
    box_high = max(float(b["h"]) for b in win)
    box_low = min(float(b["l"]) for b in win)
    mid = (box_high + box_low) / 2.0
    B = (box_high - box_low) / mid if mid > 0 else 0.0
    half = box_high - box_low

    # ER_K：K+1 根收盘价的 |净位移| / Σ|逐根变化|
    c_ext = closes[n - K - 1 : n]
    er = abs(c_ext[-1] - c_ext[0]) / max(
        1e-12, sum(abs(c_ext[i] - c_ext[i - 1]) for i in range(1, len(c_ext)))
    )
    # contain：收盘价落在箱体中部 [lo+0.2half, hi-0.2half] 的占比
    contain = (
        sum(1 for b in win if box_low + 0.2 * half <= float(b["c"]) <= box_high - 0.2 * half)
        / K
    )
    # 斜率：log(close) 对序号线性回归 → 每小时 %
    slope = _linreg_slope(list(range(K)), [math.log(c) for c in [float(b["c"]) for b in win]])
    slope_pct = (math.exp(slope) - 1.0) * 100.0

    res.update(
        {
            "box_high": box_high,
            "box_low": box_low,
            "mid": mid,
            "B_pct": B * 100.0,
            "ER": er,
            "contain": contain,
            "slope_pct": slope_pct,
            "p0": p0,
            "last_close": closes[-1],
        }
    )

    # ---------- EMA 辅助判断（横盘确认）----------
    ema_fast_all = _ema(closes, params.ema_fast)
    ema_slow_all = _ema(closes, params.ema_slow)
    ef_win = ema_fast_all[n - K : n]
    es_win = ema_slow_all[n - K : n]
    ema_ready = bool(ef_win and ef_win[-1] > 0 and es_win and es_win[-1] > 0)
    ef_last = ef_win[-1] if ema_ready else 0.0
    es_last = es_win[-1] if ema_ready else 0.0
    if ema_ready and mid > 0:
        ema_band_pct = abs(ef_last - es_last) / mid * 100.0
        ema_fast_slope_pct = (
            (ef_last / ef_win[0] - 1.0) / K * 100.0 if ef_win[0] > 0 else 0.0
        )
    else:
        ema_band_pct = 0.0
        ema_fast_slope_pct = 0.0
    res.update(
        {
            "ema_band_pct": ema_band_pct,
            "ema_fast_slope_pct": ema_fast_slope_pct,
            "ema_fast_last": ef_last,
            "ema_slow_last": es_last,
            "ema_ready": ema_ready,
        }
    )

    # ---------- 横盘硬门槛（任一不满足即 fail closed）----------
    reasons: list[str] = []
    if B * 100.0 > params.max_box_pct:
        reasons.append(f"B={B*100:.2f}%>{params.max_box_pct}%")
    if er > params.max_er:
        reasons.append(f"ER={er:.3f}>{params.max_er}")
    if contain < params.min_containment:
        reasons.append(f"contain={contain:.2f}<{params.min_containment}")
    if abs(slope_pct) > params.max_slope_pct_per_hour:
        reasons.append(f"|slope|={abs(slope_pct):.3f}%>{params.max_slope_pct_per_hour}%")
    if K < params.min_range_bars:
        reasons.append(f"range_bars={K}<{params.min_range_bars}")
    inner_lo = box_low + params.min_price_pos_in_box * half
    inner_hi = box_high - params.min_price_pos_in_box * half
    if not (inner_lo <= p0 <= inner_hi):
        reasons.append(f"price {p0:.4f} 不在箱体内 [{inner_lo:.4f},{inner_hi:.4f}]")
    if ema_ready and params.ema_max_band_pct > 0 and ema_band_pct > params.ema_max_band_pct:
        reasons.append(f"ema_band={ema_band_pct:.2f}%>{params.ema_max_band_pct}%")
    if reasons:
        res["reject_reasons"] = reasons
        return res

    # ---------- 前置脉冲：横盘之前 [impulse_min, impulse_max] 小时内扫所有子窗口 ----------
    pre_end = n - K  # 横盘窗口起点（脉冲窗口只能在此之前结束）
    best: tuple | None = None  # (abs_ret, ret, er, start_idx, hours)
    for back in range(params.impulse_min_bars, params.impulse_max_bars + 1):
        start = pre_end - back
        if start < 0:
            break
        seg = closes[start:pre_end]  # length = back
        if len(seg) < 2:
            continue
        ret = seg[-1] / seg[0] - 1.0
        # ER 定义与 ER_K 一致：|净位移| / Σ|逐根变化|（均为绝对价差，非收益率）
        denom = sum(abs(seg[i] - seg[i - 1]) for i in range(1, len(seg)))
        w_er = abs(seg[-1] - seg[0]) / max(1e-12, denom)
        if abs(ret) * 100.0 >= params.pump_min_pct and w_er >= params.pump_min_er:
            if best is None or abs(ret) > best[0]:
                best = (abs(ret), ret, w_er, start, back)

    if best is None:
        # 价格脉冲扫描没找到干净脉冲 → 用 EMA 趋势方向兜底判定：
        # 快慢线偏离足够大时，fast>slow 视为拉升后横盘(post_pump)，fast<slow 视为下跌后横盘(post_dump)。
        ema_trend_used = False
        # 0 = 关闭兜底；>0 时快慢线偏离达到阈值才启用
        if params.ema_trend_min_band_pct > 0 and ema_ready and ema_band_pct >= params.ema_trend_min_band_pct:
            if ef_last > es_last:
                state = "post_pump"
            else:
                state = "post_dump"
            ema_trend_used = True
        else:
            state = "flat"
        res.update(
            {
                "impulse_ret_pct": 0.0,
                "impulse_hours": 0,
                "impulse_ER": 0.0,
                "retrace": 0.0,
                "ema_trend_used": ema_trend_used,
            }
        )
    else:
        _, ret, w_er, s, hours = best
        seg_high = max(float(bars[i]["h"]) for i in range(s, pre_end))
        seg_low = min(float(bars[i]["l"]) for i in range(s, pre_end))
        seg_start_close = closes[s]
        if ret >= 0:
            denom_r = seg_high - seg_start_close
            retrace = (seg_high - p0) / denom_r if denom_r > 0 else 0.0
            state = "post_pump" if retrace <= params.retrace_max else "flat"
        else:
            denom_r = seg_start_close - seg_low
            retrace = (p0 - seg_low) / denom_r if denom_r > 0 else 0.0
            state = "post_dump" if retrace <= params.retrace_max else "flat"
        res.update(
            {
                "impulse_ret_pct": ret * 100.0,
                "impulse_hours": hours,
                "impulse_ER": w_er,
                "retrace": retrace,
                "ema_trend_used": False,
            }
        )

    # ---------- 太阳太阴前驱（大阳/大阴：单根 或 1~max_bars 根段，取实体最强）----------
    sm_body_pct = 0.0
    sm_body_ratio = 0.0
    sm_range_pct = 0.0
    sm_dir = 0          # +1 阳(拉升前驱) / -1 阴(下杀前驱) / 0 无
    sm_bars = 0
    sm_idx = -1         # 段结束索引（开区间右端，含义同 pre_end）
    sm_high = 0.0
    sm_low = 0.0
    sm_open = 0.0
    sm_found = False
    best_body = -1.0
    # 段结束点 e ∈ [pre_end - lookback, pre_end]；段长 L ∈ [1, max_bars]
    e_lo = max(0, pre_end - params.sun_moon_lookback)
    for e in range(e_lo, pre_end + 1):
        for L in range(1, params.sun_moon_max_bars + 1):
            s = e - L
            if s < 0:
                continue
            seg_open = float(bars[s]["o"])
            seg_close = float(bars[e - 1]["c"])
            if seg_open <= 0:
                continue
            body = seg_close - seg_open
            body_pct = abs(body) / seg_open * 100.0
            if body_pct < params.sun_moon_min_body_pct:
                continue
            seg_high = max(float(bars[i]["h"]) for i in range(s, e))
            seg_low = min(float(bars[i]["l"]) for i in range(s, e))
            rng = seg_high - seg_low
            body_ratio = abs(body) / rng if rng > 0 else 0.0
            if body_ratio < params.sun_moon_min_body_ratio:
                continue
            # 取实体最强；平手取更短段、再取更靠近横盘者
            better = (
                body_pct > best_body
                or (body_pct == best_body and L < sm_bars)
                or (body_pct == best_body and L == sm_bars and e > sm_idx)
            )
            if better:
                best_body = body_pct
                sm_body_pct = body_pct
                sm_body_ratio = body_ratio
                sm_range_pct = rng / seg_open * 100.0 if seg_open > 0 else 0.0
                sm_dir = 1 if body > 0 else -1
                sm_bars = L
                sm_idx = e
                sm_high = seg_high
                sm_low = seg_low
                sm_open = seg_open
                sm_found = True

    # 状态切换对比度：箱体 B% 须明显小于"前驱窗口"（太阳太阴段前 contrast_pre_bars 根 ~ 段结束）的振幅，
    # 这样在小时图上才是"一眼就能和之前不同"的剧烈→安静切换。
    # 注意：前驱窗口截止到 sm_idx（太阳太阴段结束），不含段后的间隙/横盘，
    # 否则横盘自身会抬高峰值、虚假放大前驱振幅。
    contrast_ok = False
    pre_range_pct = 0.0
    if sm_found:
        cs = max(0, sm_idx - sm_bars - params.contrast_pre_bars)
        pre_win_bars = bars[cs:sm_idx]
        if pre_win_bars:
            ph = max(float(b["h"]) for b in pre_win_bars)
            pl = min(float(b["l"]) for b in pre_win_bars)
            pmid = (ph + pl) / 2.0
            pre_range_pct = (ph - pl) / pmid * 100.0 if pmid > 0 else 0.0
            if pre_range_pct > 0:
                contrast_ok = (B * 100.0) <= params.contrast_ratio * pre_range_pct

    # 回吐比例（相对太阳太阴段），仅作展示，不参与硬门槛
    if sm_found and sm_dir > 0:
        denom = sm_high - sm_open
        sm_retrace = (sm_high - p0) / denom if denom > 0 else 0.0
    elif sm_found and sm_dir < 0:
        denom = sm_open - sm_low
        sm_retrace = (p0 - sm_low) / denom if denom > 0 else 0.0
    else:
        sm_retrace = 0.0

    # 新鲜度：太阳太阴段结束点距今的小时数（sm_idx 是段结束的开区间右端）
    sm_age_hours = (n - sm_idx) if sm_found else 0
    res.update(
        {
            "sm_found": sm_found,
            "sm_body_pct": sm_body_pct,
            "sm_body_ratio": sm_body_ratio,
            "sm_range_pct": sm_range_pct,
            "sm_dir": sm_dir,
            "sm_bars": sm_bars,
            "sm_idx": sm_idx,
            "sm_age_hours": sm_age_hours,
            "sm_retrace": sm_retrace,
            "pre_range_pct": pre_range_pct,
            "contrast_ok": contrast_ok,
        }
    )

    # 硬门槛：默认只保留有太阳太阴前驱、对比度足够、且太阳太阴足够新鲜的横盘（fail closed）
    if params.require_sun_moon:
        sm_reasons: list[str] = []
        if not sm_found:
            sm_reasons.append("无太阳太阴前驱")
        elif not contrast_ok:
            sm_reasons.append(
                f"contrast不足 B={B*100:.2f}% > {params.contrast_ratio}×前驱{pre_range_pct:.2f}%"
            )
        elif params.sm_max_age_hours > 0 and sm_age_hours > params.sm_max_age_hours:
            sm_reasons.append(
                f"太阳太阴太旧 {sm_age_hours}h>{params.sm_max_age_hours}h"
            )
        if sm_reasons:
            res["reject_reasons"] = sm_reasons
            return res

    # 有太阳太阴时，方向覆盖状态判定（阳→post_pump，阴→post_dump）
    if sm_found:
        state = "post_pump" if sm_dir > 0 else "post_dump"

    # ---------- 成交量萎缩（横盘均量 / 脉冲窗口均量）----------
    box_vol = sum(float(b["v"]) for b in win) / K
    pre_win = bars[max(0, pre_end - params.impulse_max_bars) : pre_end]
    pre_vol = (sum(float(b["v"]) for b in pre_win) / len(pre_win)) if pre_win else box_vol
    vol_shrink = 1.0 - min(1.0, box_vol / pre_vol) if pre_vol > 0 else 0.0
    res["vol_shrink"] = vol_shrink

    # ---------- 评分 ----------
    score = (
        params.w_box * (1.0 - min(1.0, (B * 100.0) / params.max_box_pct))
        + params.w_time * min(1.0, K / params.time_ref_bars)
        + params.w_er * (1.0 - er)
        + params.w_sym * contain
        + params.w_vol * vol_shrink
        - params.w_slope_penalty * (abs(slope_pct) / params.max_slope_pct_per_hour)
    )
    # EMA 粘合度加分：快慢线越贴合，横盘越"干净"（ema_ready=False 时不加分不惩罚）
    if ema_ready:
        ema_term = max(0.0, 1.0 - ema_band_pct / params.ema_band_ref)
        score += params.w_ema * ema_term
    # 太阳太阴实体强度加分：实体越大、前驱动作越剧烈，信号越锐利（达 2× 阈值得满分）
    if sm_found:
        sm_ref = max(1e-9, params.sun_moon_min_body_pct * 2.0)
        score += params.w_sun_moon * min(1.0, sm_body_pct / sm_ref)
    # 新鲜度加分：太阳太阴越近越好（sm_age=0 满分，=sm_max_age 得 0 分）
    if sm_found and params.sm_max_age_hours > 0:
        freshness = max(0.0, 1.0 - sm_age_hours / params.sm_max_age_hours)
        score += params.w_freshness * freshness
    res["score"] = score

    # ---------- 触发价（A 路径）----------
    L = lever if lever and lever > 0 else 1.0
    D = max(params.move_ratio / L, params.min_move_pct / 100.0)
    buf = params.breakout_buffer_pct / 100.0
    trigger_up = max(p0 * (1.0 + D), box_high * (1.0 + buf))
    trigger_down = min(p0 * (1.0 - D), box_low * (1.0 - buf))
    direction = "long" if state == "post_pump" else ("short" if state == "post_dump" else "both")
    res.update(
        {
            "lever": L,
            "D_entry_pct": D * 100.0,
            "trigger_up": trigger_up,
            "trigger_down": trigger_down,
            "direction": direction,
            "state": state,
            "qualified": True,
        }
    )
    return res
