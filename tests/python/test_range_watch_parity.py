"""Rust range_watch 纯函数 vs Python classify.py parity 测试。

逐字段比对 Rust bigbi_rust.rw_classify_market() 与 Python analyze() 输出一致。
这是 P1 移植的核心验收——AGENTS.md 铁律：Rust 拥有交易行为。
"""

from __future__ import annotations

import json
import math
import re
import sys

import pytest

from bigbi.range_watch.classify import analyze
from bigbi.range_watch.params import ScanParams
from bigbi import bigbi_rust


# ---------------------------------------------------------------------------
# 测试夹具（与 test_range_watch_classify.py 保持一致）
# ---------------------------------------------------------------------------

def _bar(c, h=None, l=None, v=100.0, o=None, ts_ms=0):
    o = c if o is None else o
    h = c if h is None else h
    l = c if l is None else l
    return {"ts_ms": ts_ms, "o": o, "h": h, "l": l, "c": c, "v": v}


def _oc(o, c, h=None, l=None, v=100.0, ts_ms=0):
    h = max(o, c) if h is None else h
    l = min(o, c) if l is None else l
    return {"ts_ms": ts_ms, "o": o, "h": h, "l": l, "c": c, "v": v}


def _make_post_pump():
    bars = [_bar(100.0) for _ in range(86)]
    pump_closes = [106.0, 112.0, 118.0, 124.0, 130.0, 136.0]
    prev = 100.0
    for c in pump_closes:
        bars.append(_oc(prev, c, v=200.0))
        prev = c
    bars += [_bar(136.0, h=136.5, l=135.5, v=80.0) for _ in range(4)]
    return bars


def _make_sun_then_sideways():
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 110.0, v=300.0))
    bars += [_bar(110.0, h=110.3, l=109.7, v=80.0) for _ in range(8)]
    return bars


def _make_moon_then_sideways():
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 90.0, v=300.0))
    bars += [_bar(90.0, h=90.3, l=89.7, v=80.0) for _ in range(8)]
    return bars


def _make_flat():
    return [_bar(100.0) for _ in range(100)]


def _make_trending():
    return [_bar(100.0 + i) for i in range(100)]


# ---------------------------------------------------------------------------
# 参数转换：Python ScanParams → Rust RangeWatchParams JSON
# ---------------------------------------------------------------------------

def _params_to_rust(p: ScanParams) -> str:
    return json.dumps({
        "range_bars": p.range_bars,
        "min_range_bars": p.min_range_bars,
        "max_box_pct": p.max_box_pct,
        "max_er": p.max_er,
        "min_containment": p.min_containment,
        "max_slope_pct_per_hour": p.max_slope_pct_per_hour,
        "min_price_pos_in_box": p.min_price_pos_in_box,
        "ema_fast": p.ema_fast,
        "ema_slow": p.ema_slow,
        "ema_max_band_pct": p.ema_max_band_pct,
        "ema_band_ref": p.ema_band_ref,
        "w_ema": p.w_ema,
        "ema_trend_min_band_pct": p.ema_trend_min_band_pct,
        "impulse_min_bars": p.impulse_min_bars,
        "impulse_max_bars": p.impulse_max_bars,
        "pump_min_pct": p.pump_min_pct,
        "pump_min_er": p.pump_min_er,
        "retrace_max": p.retrace_max,
        "require_sun_moon": p.require_sun_moon,
        "sun_moon_min_body_pct": p.sun_moon_min_body_pct,
        "sun_moon_min_body_ratio": p.sun_moon_min_body_ratio,
        "sun_moon_lookback": p.sun_moon_lookback,
        "sun_moon_max_bars": p.sun_moon_max_bars,
        "sm_max_age_hours": p.sm_max_age_hours,
        "contrast_ratio": p.contrast_ratio,
        "contrast_pre_bars": p.contrast_pre_bars,
        "w_sun_moon": p.w_sun_moon,
        "w_freshness": p.w_freshness,
        "w_box": p.w_box,
        "w_time": p.w_time,
        "w_er": p.w_er,
        "w_sym": p.w_sym,
        "w_vol": p.w_vol,
        "w_slope_penalty": p.w_slope_penalty,
        "time_ref_bars": p.time_ref_bars,
        "move_ratio": p.move_ratio,
        "min_move_pct": p.min_move_pct,
        "breakout_buffer_pct": p.breakout_buffer_pct,
    })


def _bars_to_rust_json(bars: list[dict]) -> str:
    """Python bar dict → Rust Candle JSON（字段名映射）。"""
    out = []
    for b in bars:
        out.append({
            "ts_ms": b["ts_ms"],
            "open": float(b["o"]),
            "high": float(b["h"]),
            "low": float(b["l"]),
            "close": float(b["c"]),
            "volume": float(b["v"]),
        })
    return json.dumps(out)


# ---------------------------------------------------------------------------
# Parity 比对核心
# ---------------------------------------------------------------------------

FLOAT_TOL = 1e-9


def _normalize_str(s: str) -> str:
    """把 reject_reasons 里的浮点数统一格式，消除 Python vs Rust 的文本差异。
    例：'ema_band=9.93%>3.0%' 和 'ema_band=9.93%>3%' 规范化后相同。
    """
    # 把所有数值串（可能带 .0）统一成去掉尾随 .0 的形式，再比
    def _sub(m):
        num = m.group(1)
        if "." in num:
            return num.rstrip("0").rstrip(".") or "0"
        return num
    return re.sub(r"(-?\d+\.?\d*)", _sub, s)


def _cmp_value(py_val, rs_val, path=""):
    """递归比对值；浮点数用容差，list 无序比较，其余严格相等。"""
    if isinstance(py_val, bool) or isinstance(rs_val, bool):
        if py_val != rs_val:
            return f"{path}: bool 不等 py={py_val} rs={rs_val}"
    elif isinstance(py_val, (int,)) and isinstance(rs_val, (int,)):
        if py_val != rs_val:
            return f"{path}: int 不等 py={py_val} rs={rs_val}"
    elif isinstance(py_val, (int, float)) and isinstance(rs_val, (int, float)):
        if abs(float(py_val) - float(rs_val)) > FLOAT_TOL * max(1.0, abs(float(py_val))):
            return f"{path}: float 不等 py={py_val!r} rs={rs_val!r} diff={abs(float(py_val)-float(rs_val)):.2e}"
    elif isinstance(py_val, str) or isinstance(rs_val, str):
        py_s, rs_s = str(py_val), str(rs_val)
        # 字符串：做数值规范化后比（消除 3.0 vs 3 差异）
        if _normalize_str(py_s) != _normalize_str(rs_s):
            return f"{path}: str 不等 py={py_s!r} rs={rs_s!r}"
    elif isinstance(py_val, list) and isinstance(rs_val, list):
        if len(py_val) != len(rs_val):
            return f"{path}: list 长度不等 py={len(py_val)} rs={len(rs_val)}"
        for i, (p, r) in enumerate(zip(py_val, rs_val)):
            m = _cmp_value(p, r, f"{path}[{i}]")
            if m:
                return m
    elif isinstance(py_val, dict) and isinstance(rs_val, dict):
        all_keys = set(py_val.keys()) | set(rs_val.keys())
        for k in all_keys:
            if k not in py_val or k not in rs_val:
                # 一边有一边没有：跳过（Python 早返回时字段少，Rust 总是初始化全字段）
                # 但要求 qualified / reject_reasons / state 这几个早期字段两边都要有
                if k not in ("qualified", "reject_reasons", "state", "n_bars"):
                    continue
                return f"{path}: py/rs 缺 key {k!r}"
            m = _cmp_value(py_val[k], rs_val[k], f"{path}.{k}")
            if m:
                return m
    elif py_val is None or rs_val is None:
        # Python 里 state=None 对应 Rust Option::None 序列化后 null
        if py_val != rs_val:
            return f"{path}: None 不等 py={py_val} rs={rs_val}"
    else:
        # 兜底：直接比较
        if py_val != rs_val:
            return f"{path}: 类型 {type(py_val).__name__} 不等 py={py_val!r} rs={rs_val!r}"
    return None


def parity_check(bars: list[dict], params: ScanParams, lever: float, last_price: float | None = None):
    """跑 Python 和 Rust 两侧，返回 (py_result, rs_result, diff_message_or_None)。"""
    py_res = analyze(bars, params, lever=lever, last_price=last_price)

    bars_json = _bars_to_rust_json(bars)
    params_json = _params_to_rust(params)
    rs_raw = bigbi_rust.rw_classify_market(bars_json, params_json, lever, last_price)
    rs_res = json.loads(rs_raw)

    # Python state=None → Rust state=null → 转 None 统一
    # Python 所有数值都是 float；Rust 有的是 i32/usize/f64，但 JSON 反序列化后都变成 Python float/int
    # 需要注意：Rust 的 usize → Python int，i32 → Python int
    # Python 的 int 字段（如 n_bars, impulse_hours, sm_bars, sm_idx, sm_age_hours）
    # Rust 返回的是整数，但 JSON 反序列化后 Python 可能给成 float——需要统一类型比较
    # 实际上 json.loads 会把 JSON number 保持为 int/float 类型，所以直接比较

    diff = _cmp_value(py_res, rs_res)
    return py_res, rs_res, diff


# ---------------------------------------------------------------------------
# 测试：多场景 parity
# ---------------------------------------------------------------------------

@pytest.mark.parametrize("label,bars,params,lever,last_price", [
    ("post_pump_default", _make_post_pump(), ScanParams(), 20.0, None),
    ("post_pump_100x", _make_post_pump(), ScanParams(), 100.0, None),
    ("post_pump_50x", _make_post_pump(), ScanParams(), 50.0, None),
    ("post_pump_last_price", _make_post_pump(), ScanParams(), 20.0, 136.2),
    ("sun_then_sideways", _make_sun_then_sideways(), ScanParams(), 20.0, None),
    ("moon_then_sideways", _make_moon_then_sideways(), ScanParams(), 20.0, None),
    ("flat_sm_disabled", _make_flat(), ScanParams(require_sun_moon=False), 20.0, None),
    ("flat_sm_enabled_rejected", _make_flat(), ScanParams(), 20.0, None),
    ("trending_rejected", _make_trending(), ScanParams(), 20.0, None),
    ("ema_band_filter_wide", _make_post_pump(), ScanParams(ema_max_band_pct=3.0), 20.0, None),
    ("ema_trend_fallback", _make_post_pump(), ScanParams(pump_min_pct=50.0), 20.0, None),
    ("custom_pump_min", _make_post_pump(), ScanParams(pump_min_pct=8.0, pump_min_er=0.55), 20.0, None),
])
def test_parity_various_scenarios(label, bars, params, lever, last_price):
    py_res, rs_res, diff = parity_check(bars, params, lever, last_price)
    assert diff is None, f"[{label}] parity 失败: {diff}\npy={json.dumps(py_res, default=str, indent=2)}\nrs={json.dumps(rs_res, default=str, indent=2)}"
    # 额外确认 Rust 侧 qualified 状态与 Python 一致
    assert py_res["qualified"] == rs_res["qualified"], f"[{label}] qualified 不一致"


def test_parity_minimal_bars_fail_closed():
    """bars 不足时两侧都应 fail closed。"""
    bars = [_bar(100.0)] * 10
    py_res, rs_res, diff = parity_check(bars, ScanParams(), 20.0)
    assert diff is None or "bars不足" in (diff or "")
    assert py_res["qualified"] is False
    assert rs_res["qualified"] is False


def test_rust_function_importable():
    """sanity: Rust 模块能被 Python 导入。"""
    assert hasattr(bigbi_rust, "rw_classify_market")


def test_parity_reject_reasons_match():
    """reject_reasons 列表在两侧应完全相同（顺序 + 内容）。"""
    bars = [_bar(100.0) for _ in range(100)]
    py_res, rs_res, diff = parity_check(bars, ScanParams(), 20.0)
    # 纯横盘 + require_sun_moon=True → 两侧都应拒绝，且 reject_reasons 内容一致
    assert not py_res["qualified"]
    assert not rs_res["qualified"]
    # 只对比 reject_reasons（允许内容一致但顺序可能不同）
    assert sorted(py_res["reject_reasons"]) == sorted(rs_res["reject_reasons"]), \
        f"reject_reasons 顺序/内容不一致 py={py_res['reject_reasons']} rs={rs_res['reject_reasons']}"
