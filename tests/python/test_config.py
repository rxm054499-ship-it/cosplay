"""配置加载与白名单硬校验测试。"""

import json
from pathlib import Path

import pytest

from bigbi.config.loader import ConfigError, load_config
from bigbi.config.whitelist import WhitelistError, load_whitelist, validate_symbols

REPO_ROOT = Path(__file__).resolve().parents[2]
EXAMPLE = REPO_ROOT / "configs" / "okx_demo_main.json"


def test_example_config_loads():
    cfg = load_config(EXAMPLE)
    assert cfg.live.account_name == "okx_demo_main"
    assert cfg.live.exchange == "okx"
    assert cfg.live.demo is True
    assert cfg.live.proxy.startswith("http://")
    assert set(cfg.coin_groups) == {"majors", "alt"}
    majors = cfg.coin_groups["majors"]
    assert majors.leverage == 100
    assert "BTC-USDT-SWAP" in majors.symbols


def test_filename_must_match_account_name(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    p = tmp_path / "wrong_name.json"  # 文件名 != account_name
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="按账户命名"):
        load_config(p)


def test_example_config_passes_whitelist():
    cfg = load_config(EXAMPLE)
    wl = load_whitelist()
    validate_symbols(cfg, wl)  # 不抛错即通过


def test_unknown_symbol_rejected(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["symbols"].append("FAKE-USDT-SWAP")
    p = tmp_path / "okx_demo_main.json"  # 文件名须与 account_name 一致才能走到白名单校验
    p.write_text(json.dumps(raw), encoding="utf-8")
    cfg = load_config(p)
    with pytest.raises(WhitelistError):
        validate_symbols(cfg, load_whitelist())


def test_missing_file_raises():
    with pytest.raises(ConfigError):
        load_config("nonexistent.json")


def test_strategy_set_matches_rust_contract():
    cfg = load_config(EXAMPLE)
    symbols = cfg.whitelisted_symbols()
    s = cfg.strategy_set(symbols)
    assert set(s) == {"symbols"}
    assert [x["symbol"] for x in s["symbols"]] == symbols
    for item in s["symbols"]:
        assert set(item) == {"symbol", "group", "leverage", "resistance_band", "btp1"}
        assert item["group"] == cfg.group_name_of(item["symbol"])
        assert item["leverage"] == cfg.group_of(item["symbol"]).leverage
        assert item["resistance_band"] is None
        assert item["btp1"] is None


def test_strategy_set_includes_resistance_band_when_configured(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["resistance_band"] = {"enabled": True}
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    cfg = load_config(p)
    s = cfg.strategy_set(["BTC-USDT-SWAP"])
    rb = s["symbols"][0]["resistance_band"]
    assert rb["enabled"] is True
    assert rb["anchor_mode"] == "extreme"
    assert rb["rung_count"] == 4


def test_strategy_set_includes_btp1_when_configured(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["btp1"] = {"enabled": True}
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    cfg = load_config(p)
    bt = cfg.strategy_set(["BTC-USDT-SWAP"])["symbols"][0]["btp1"]
    assert bt["enabled"] is True
    assert bt["rr"] == 1.5
    assert bt["margin_frac"] == 0.30
    assert bt["fixed_margin_usdt"] == 0.0
    assert bt["leverage_min"] == 50
    assert bt["leverage_max"] == 100
    assert bt["be_trigger_r"] == 1.2
    assert bt["be_buffer_bps"] == 12.0
    assert bt["near_breakout_bps"] == 2.0
    assert bt["near_min_body_frac"] == 0.5
    assert bt["r_mode"] == "entry_stop"
    assert bt["min_tp_bps"] == 14.0
    assert bt["fib_enabled"] is False
    assert bt["fib_ratio"] == 0.5
    assert bt["spin_trend_bars"] == 10
    assert bt["spin_trend_move_pct"] == 0.5
    assert bt["indicator_exit_enabled"] is False
    assert bt["rsi_periods"] == [6, 12, 24]
    assert bt["rsi_extreme_min_count"] == 2
    assert bt["kdj_k_smooth"] == 3
    assert bt["kdj_d_smooth"] == 3
    assert bt["entry_quote_enabled"] is False
    assert bt["time_stop_bars"] == 8
    assert bt["signal_sizing_enabled"] is False
    assert bt["rsi_overbought"] == 70.0
    assert bt["rsi_oversold"] == 30.0
    assert bt["kdj_n"] == 9
    assert bt["kdj_warmup_bars"] == 60
    assert bt["indicator_exit_cancel_bars"] == 2
    assert bt["runner_enabled"] is False
    assert bt["runner_trigger_r"] == 1.0
    assert bt["runner_trigger_bars"] == 3
    assert bt["pred_entry_enabled"] is False
    assert bt["gravity_enabled"] is False
    assert bt["gravity_nodes_min"] == [0, 30, 45]
    assert bt["gravity_boost_mult"] == 1.5


def test_btp1_rejects_runner_trigger_at_or_beyond_take_profit(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["btp1"] = {
        "enabled": True,
        "runner_enabled": True,
        "runner_trigger_r": 1.5,
    }
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="runner_trigger_r"):
        load_config(p)


def test_btp1_rejects_invalid_gravity_nodes(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["btp1"] = {
        "enabled": True,
        "gravity_enabled": True,
        "gravity_nodes_min": [0, 60],
    }
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="gravity_nodes_min"):
        load_config(p)


def test_btp1_rejects_breakeven_at_or_beyond_take_profit(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["btp1"] = {"enabled": True, "be_trigger_r": 1.5}
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="be_trigger_r"):
        load_config(p)


def test_group_rejects_two_strategies(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["resistance_band"] = {"enabled": True}
    raw["coin_groups"]["majors"]["btp1"] = {"enabled": True}
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="不能同时配置"):
        load_config(p)
