"""P2 range_watch 独立配置 + 预算单元测试。"""

from __future__ import annotations

import json

import pytest

from bigbi.range_watch.budget import compute_budget
from bigbi.range_watch.config import (
    ClassifyConfig,
    ConfigError,
    RangeWatchConfig,
    classify_params_to_rust_json,
    load_config,
)


# ---------------------------------------------------------------------------
# Config 默认值 + 校验
# ---------------------------------------------------------------------------

def test_default_config_validates():
    cfg = RangeWatchConfig()
    assert cfg.strategy == "range_watch"
    assert cfg.account_name == "range_watch_demo"
    assert cfg.live.demo is True
    assert cfg.capital.strategy_budget_pct == 60.0
    assert cfg.scan.lookback_hours == 72
    assert cfg.classify.range_bars == 8


def test_strategy_mismatch_rejected():
    with pytest.raises(Exception) as ei:
        RangeWatchConfig(strategy="range_breakout")
    assert "range_watch" in str(ei.value)


def test_budget_ratio_rejected_when_too_high():
    with pytest.raises(Exception) as ei:
        RangeWatchConfig(
            capital={
                "strategy_budget_pct": 100,
                "per_trade_pct": 50,
                "max_positions": 4,
            }
        )
    # 50 * 4 = 200 > 100 → 应抛校验错误
    assert "100" in str(ei.value)


# ---------------------------------------------------------------------------
# classify → Rust JSON 对齐
# ---------------------------------------------------------------------------

def test_classify_params_json_roundtrip():
    cfg = ClassifyConfig()
    j = classify_params_to_rust_json(cfg)
    d = json.loads(j)
    # 关键字段必须在 JSON 里
    assert d["range_bars"] == 8
    assert d["max_box_pct"] == 2.0
    assert d["max_er"] == 0.30
    assert d["move_ratio"] == 1.30
    assert d["breakout_buffer_pct"] == 0.05
    assert d["require_sun_moon"] is True
    # 能被 Rust 端成功接收（不做真实调用，只检查 key 覆盖）
    rust_expected_keys = {
        "range_bars", "min_range_bars", "max_box_pct", "max_er",
        "min_containment", "max_slope_pct_per_hour", "min_price_pos_in_box",
        "ema_fast", "ema_slow", "ema_max_band_pct", "ema_band_ref",
        "w_ema", "ema_trend_min_band_pct",
        "impulse_min_bars", "impulse_max_bars", "pump_min_pct",
        "pump_min_er", "retrace_max", "require_sun_moon",
        "sun_moon_min_body_pct", "sun_moon_min_body_ratio",
        "sun_moon_lookback", "sun_moon_max_bars", "sm_max_age_hours",
        "contrast_ratio", "contrast_pre_bars", "w_sun_moon", "w_freshness",
        "w_box", "w_time", "w_er", "w_sym", "w_vol", "w_slope_penalty",
        "time_ref_bars", "move_ratio", "min_move_pct", "breakout_buffer_pct",
    }
    assert set(d.keys()) == rust_expected_keys, (
        f"Rust 参数不匹配，多了 {set(d.keys()) - rust_expected_keys}, "
        f"少了 {rust_expected_keys - set(d.keys())}"
    )


# ---------------------------------------------------------------------------
# Budget 纯函数
# ---------------------------------------------------------------------------

def test_budget_demo_10k():
    b = compute_budget(10000, 60, 15, 0.5, "demo", True)
    assert b.avail_usdt == 10000
    assert b.total_strategy_usdt == 6000.0
    assert b.per_trade_usdt == 900.0
    assert b.reserve_usdt == pytest.approx(4.5, rel=1e-6)
    assert b.safe_per_trade_usdt == pytest.approx(895.5, rel=1e-6)
    assert b.account == "demo"
    assert b.demo is True


def test_budget_zero_avail_fail_closed():
    b = compute_budget(0.0, 60, 15, 0.5, "x", False)
    assert b.total_strategy_usdt == 0.0
    assert b.per_trade_usdt == 0.0
    assert b.safe_per_trade_usdt == 0.0


def test_budget_non_demo_snapshot_marks_demo_false():
    b = compute_budget(5000, 60, 15, 0.5, "real", False)
    assert b.demo is False


def test_budget_to_dict_roundtrip():
    b = compute_budget(10000, 60, 15, 0.5, "demo", True)
    d = b.to_dict()
    assert d["avail_usdt"] == 10000
    assert d["per_trade_usdt"] == 900.0
    assert "ts_iso" in d


# ---------------------------------------------------------------------------
# load_config 边界
# ---------------------------------------------------------------------------

def test_load_config_nonexistent(tmp_path):
    with pytest.raises(ConfigError):
        load_config(tmp_path / "no_such_file.json")


def test_load_config_invalid_json(tmp_path):
    p = tmp_path / "bad.json"
    p.write_text("not json{{", encoding="utf-8")
    with pytest.raises(ConfigError):
        load_config(p)


def test_load_config_accepts_minimal(tmp_path):
    p = tmp_path / "min.json"
    p.write_text(
        json.dumps(
            {
                "strategy": "range_watch",
                "account_name": "rw_test",
                "live": {"demo": True, "proxy": "http://127.0.0.1:7890"},
            }
        ),
        encoding="utf-8",
    )
    cfg = load_config(p)
    assert cfg.account_name == "rw_test"
    assert cfg.live.demo is True
    # 没传的字段从默认值来
    assert cfg.capital.strategy_budget_pct == 60.0
    assert cfg.classify.range_bars == 8


# ---------------------------------------------------------------------------
# CLI help 不崩
# ---------------------------------------------------------------------------

def test_range_watch_cli_importable():
    """Sanity: runner 能被导入（不需要真实 OKX 行情）。"""
    from bigbi.range_watch.runner import Runner, RANK_FIELDS
    assert "symbol" in RANK_FIELDS
    assert "qualified" in RANK_FIELDS
    assert "trigger_up" in RANK_FIELDS
    assert "reject_reasons" in RANK_FIELDS
