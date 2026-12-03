"""range_watch.classify 纯函数单测（合成数据，无网络）。"""

from __future__ import annotations

import math

from bigbi.range_watch.classify import analyze
from bigbi.range_watch.params import ScanParams


def _bar(c, h=None, l=None, v=100.0, o=None):
    o = c if o is None else o
    h = c if h is None else h
    l = c if l is None else l
    return {"ts_ms": 0, "o": o, "h": h, "l": l, "c": c, "v": v}


def _oc(o, c, h=None, l=None, v=100.0):
    """带真实实体的 K 线（open≠close），影线默认不超出实体。"""
    h = max(o, c) if h is None else h
    l = min(o, c) if l is None else l
    return {"ts_ms": 0, "o": o, "h": h, "l": l, "c": c, "v": v}


def _make_post_pump():
    bars = [_bar(100.0) for _ in range(86)]            # 横盘打底
    # 6 根连续阳 K 拉升 100→136，每根实体 +6（真实大实体太阳段）
    pump_closes = [106.0, 112.0, 118.0, 124.0, 130.0, 136.0]
    prev = 100.0
    for c in pump_closes:
        bars.append(_oc(prev, c, v=200.0))
        prev = c
    # 4 根横盘在 136 附近（窄箱体）—— 保持 setup 新鲜（太阳太阴段距今 ~6h）
    bars += [_bar(136.0, h=136.5, l=135.5, v=80.0) for _ in range(4)]
    return bars


def _make_sun_then_sideways():
    """单根大阳（太阳）+ 窄横盘：最典型的状态切换。"""
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 110.0, v=300.0))            # 单根 +10% 大阳
    bars += [_bar(110.0, h=110.3, l=109.7, v=80.0) for _ in range(8)]
    return bars


def _make_burst_then_sideways():
    """1~3 根段取最强：单根实体不够（<4%）但 2 根合并实体达 6%。"""
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 103.0, v=200.0))            # 单根 +3%（不够太阳）
    bars.append(_oc(103.0, 106.0, v=200.0))            # 单根 +2.9%（不够）
    bars += [_bar(106.0, h=106.3, l=105.7, v=80.0) for _ in range(8)]
    return bars


def _make_moon_then_sideways():
    """单根大阴（太阴）+ 窄横盘 → post_dump。"""
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 90.0, v=300.0))             # 单根 -10% 大阴
    bars += [_bar(90.0, h=90.3, l=89.7, v=80.0) for _ in range(8)]
    return bars


def _make_sun_moon_no_contrast():
    """有太阳太阴但箱体与前驱振幅差不多 → 无状态切换感，contrast 应拒绝。"""
    bars = []
    for i in range(90):
        c = 102.0 if i % 2 == 0 else 98.0              # 前置已 ±2% 波动
        bars.append(_bar(c, h=c + 0.1, l=c - 0.1))
    bars.append(_oc(100.0, 108.0, v=300.0))            # 太阳 +8%
    bars += [_bar(108.0, h=111.4, l=104.6, v=80.0) for _ in range(8)]  # 箱体 ±3.15%
    return bars


def _make_flat():
    return [_bar(100.0) for _ in range(100)]


def _make_trending():
    return [_bar(100.0 + i) for i in range(100)]  # 单调上涨 100→199


def test_post_pump_classified():
    res = analyze(_make_post_pump(), ScanParams(), lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "post_pump", res
    assert res["impulse_ret_pct"] > 5.0
    assert res["direction"] == "long"
    assert res["trigger_up"] > res["box_high"]


def test_flat_classified_rejected_without_sun_moon():
    # 默认 require_sun_moon=True：无太阳太阴前驱的纯横盘应被排除
    res = analyze(_make_flat(), ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert any("无太阳太阴前驱" in r for r in res["reject_reasons"])


def test_flat_qualified_when_sun_moon_disabled():
    # 关闭太阳太阴硬门槛后，纯横盘可入选为 flat
    res = analyze(_make_flat(), ScanParams(require_sun_moon=False), lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "flat"
    assert res["impulse_hours"] == 0


def test_trending_rejected():
    res = analyze(_make_trending(), ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert res["reject_reasons"]


def test_too_few_bars_fail_closed():
    res = analyze([_bar(100.0)] * 10, ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert any("不足" in r for r in res["reject_reasons"])


def test_slope_sign_and_trigger_levels():
    res = analyze(_make_post_pump(), ScanParams(), lever=20.0)
    # 斜率几乎为 0（横盘）
    assert abs(res["slope_pct"]) < 0.01
    # post_pump 只做多：trigger_up 应大于现价，trigger_down 仅作记录
    assert res["trigger_up"] > res["p0"]
    assert res["D_entry_pct"] >= ScanParams().min_move_pct


def test_ema_features_populated():
    res = analyze(_make_post_pump(), ScanParams(), lever=20.0)
    assert res["ema_ready"] is True
    assert res["ema_band_pct"] >= 0.0


def test_ema_band_hard_filter_rejects_when_wide():
    # 拉升后横盘初期，EMA 快慢线尚未粘合（fast≈119，slow≈112），带宽 ~5.6%
    params = ScanParams(ema_max_band_pct=3.0)
    res = analyze(_make_post_pump(), params, lever=20.0)
    assert res["qualified"] is False
    assert any("ema_band" in r for r in res["reject_reasons"])


def test_ema_band_filter_off_by_default():
    # 默认 ema_max_band_pct=0：不启用硬过滤，只做评分加分，仍可入选
    res = analyze(_make_post_pump(), ScanParams(), lever=20.0)
    assert res["qualified"] is True
    assert not any("ema_band" in r for r in res["reject_reasons"])


def test_ema_trend_fallback_classifies_post_pump():
    # 抬高脉冲门槛使价格脉冲扫描落空，但 EMA 多头排列应兜底判 post_pump
    params = ScanParams(pump_min_pct=50.0)
    res = analyze(_make_post_pump(), params, lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "post_pump"
    assert res["ema_trend_used"] is True
    assert res["ema_fast_last"] > res["ema_slow_last"]


def test_ema_trend_fallback_keeps_flat_when_band_tight():
    # 真正横盘（EMA 快慢线粘合）时，即使脉冲扫描落空也保持 flat
    params = ScanParams(pump_min_pct=50.0, require_sun_moon=False)
    res = analyze(_make_flat(), params, lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "flat"
    assert res.get("ema_trend_used") is False


def test_ema_trend_fallback_disabled_when_threshold_zero():
    # ema_trend_min_band_pct=0 显式关闭兜底：无太阳太阴、脉冲落空时保持 flat
    params = ScanParams(pump_min_pct=50.0, ema_trend_min_band_pct=0.0, require_sun_moon=False)
    res = analyze(_make_flat(), params, lever=20.0)
    assert res["ema_trend_used"] is False
    assert res["state"] == "flat"


# ---------- 太阳太阴前驱 ----------

def test_sun_single_candle_post_pump():
    res = analyze(_make_sun_then_sideways(), ScanParams(), lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "post_pump"
    assert res["direction"] == "long"
    assert res["sm_found"] is True
    assert res["sm_dir"] == 1
    assert res["sm_bars"] == 1
    assert res["sm_body_pct"] >= 4.0
    assert res["contrast_ok"] is True


def test_sun_moon_direction_overrides_state():
    # 即使脉冲扫描/EMA 给了别的方向，有太阳太阴时以太阳太阴方向为准
    params = ScanParams(pump_min_pct=50.0, ema_trend_min_band_pct=0.0)
    res = analyze(_make_moon_then_sideways(), params, lever=20.0)
    assert res["qualified"] is True
    assert res["state"] == "post_dump"
    assert res["direction"] == "short"
    assert res["sm_dir"] == -1


def test_burst_segment_takes_strongest():
    # 单根实体都 <4%，但 2 根合并实体 6% → 应识别为 sm_bars=2
    res = analyze(_make_burst_then_sideways(), ScanParams(), lever=20.0)
    assert res["qualified"] is True
    assert res["sm_found"] is True
    assert res["sm_bars"] == 2
    assert res["sm_body_pct"] >= 4.0


def test_contrast_rejects_no_regime_change():
    # 有太阳太阴但箱体与前驱振幅差不多 → 对比度不足，fail closed
    res = analyze(_make_sun_moon_no_contrast(), ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert any("contrast" in r for r in res["reject_reasons"])
    assert res["sm_found"] is True  # 太阳太阴是找到的，只是对比度不够
    assert res["contrast_ok"] is False


def test_sun_moon_gap_outside_lookback_not_counted():
    # 大阳在横盘起点 20 根之前（> lookback=12）→ 不作为前驱
    bars = [_bar(100.0) for _ in range(70)]
    bars.append(_oc(100.0, 110.0, v=300.0))          # 大阳在 index 70
    bars += [_bar(110.0) for _ in range(20)]          # 20 根横盘（把大阳推远）
    bars += [_bar(110.0, h=110.3, l=109.7) for _ in range(8)]
    res = analyze(bars, ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert any("无太阳太阴前驱" in r for r in res["reject_reasons"])


def test_body_ratio_filter_rejects_wick_candle():
    # 一根"十字星式"大波动但实体很小的 K 线（影线长、实体小）不应算太阳太阴
    bars = [_bar(100.0) for _ in range(90)]
    # o=100, c=101（实体 1%），但 h=115, l=100（整根振幅 15%）→ body_ratio≈0.067
    bars.append(_oc(100.0, 101.0, h=115.0, l=100.0, v=300.0))
    bars += [_bar(101.0, h=101.3, l=100.7) for _ in range(8)]
    res = analyze(bars, ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert any("无太阳太阴前驱" in r for r in res["reject_reasons"])
    assert res["sm_found"] is False


def _make_sun_with_sideways(n_sideways: int):
    """单根大阳后接 n_sideways 根窄横盘；太阳太阴段结束距今 = n_sideways 小时。"""
    bars = [_bar(100.0) for _ in range(90)]
    bars.append(_oc(100.0, 110.0, v=300.0))            # 大阳在 index 90，sm_idx=91
    bars += [_bar(110.0, h=110.3, l=109.7, v=80.0) for _ in range(n_sideways)]
    return bars


def test_sm_age_hours_computed_correctly():
    # sm_idx 是段结束开区间右端（=91），n=91+n_sideways → age = n - sm_idx = n_sideways
    for n_side in (4, 6, 8, 10):
        res = analyze(_make_sun_with_sideways(n_side), ScanParams(), lever=20.0)
        assert res["sm_found"] is True
        assert res["sm_age_hours"] == n_side, (n_side, res["sm_age_hours"])


def test_freshness_hard_gate_rejects_old_setup():
    # 太阳太阴段距今 10h > 默认上限 8h → fail closed（即使其它条件都满足）
    res = analyze(_make_sun_with_sideways(10), ScanParams(), lever=20.0)
    assert res["qualified"] is False
    assert res["sm_found"] is True
    assert res["sm_age_hours"] == 10
    assert any("太阳太阴太旧" in r for r in res["reject_reasons"])


def test_freshness_boundary_accepted():
    # 恰好 8h（= 上限）应入选；9h 应被拒
    assert analyze(_make_sun_with_sideways(8), ScanParams(), lever=20.0)["qualified"] is True
    assert analyze(_make_sun_with_sideways(9), ScanParams(), lever=20.0)["qualified"] is False


def test_freshness_boost_ranks_fresher_higher():
    # 关闭硬门槛（sm_max_age_hours=0）只保留评分加分：更鲜的 setup 得分更高
    params = ScanParams(sm_max_age_hours=0)
    fresh = analyze(_make_sun_with_sideways(4), params, lever=20.0)
    old = analyze(_make_sun_with_sideways(10), params, lever=20.0)
    assert fresh["qualified"] is True
    assert old["qualified"] is True          # 硬门槛关闭后老 setup 也能入选
    assert fresh["score"] > old["score"]      # 但新鲜度加分让新鲜的排名更靠前


def test_freshness_gate_disabled_when_zero():
    # sm_max_age_hours=0 → 不做硬过滤，只做评分；10h 老 setup 仍可入选
    res = analyze(_make_sun_with_sideways(10), ScanParams(sm_max_age_hours=0), lever=20.0)
    assert res["qualified"] is True
    assert not any("太阳太阴太旧" in r for r in res["reject_reasons"])
