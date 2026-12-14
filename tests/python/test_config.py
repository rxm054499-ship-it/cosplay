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
        assert set(item) == {"symbol", "group", "leverage", "resistance_band", "btp1", "btp2", "exit"}
        assert item["group"] == cfg.group_name_of(item["symbol"])
        assert item["leverage"] == cfg.group_of(item["symbol"]).leverage
        assert item["resistance_band"] is None
        assert item["btp1"] is None
        assert item["btp2"] is None
        assert item["exit"] == {"enabled": True}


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
    raw["coin_groups"]["majors"]["btp1"] = {
        "enabled": True,
        "rr": 2.0,
        "fixed_margin_usdt": 100.0,
        "leverage_min": 1.0,
        "leverage_max": 125.0,
        # v6.0 已下线的旧离场参数：extra="ignore" 应直接丢弃，不得透传给 Rust
        "be_trigger_r": 1.2,
        "be_buffer_bps": 12.0,
        "near_breakout_bps": 2.0,
        "indicator_exit_enabled": False,
        "time_stop_bars": 8,
        "runner_enabled": False,
        "gravity_enabled": False,
    }
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    cfg = load_config(p)
    bt = cfg.strategy_set(["BTC-USDT-SWAP"])["symbols"][0]["btp1"]
    assert bt["enabled"] is True
    assert bt["rr"] == 2.0
    assert bt["fixed_margin_usdt"] == 100.0
    assert bt["leverage_min"] == 1.0
    assert bt["leverage_max"] == 125.0
    # 旧离场参数不得出现在透传给 Rust 的 params 里
    for legacy in ("be_trigger_r", "be_buffer_bps", "near_breakout_bps",
                   "indicator_exit_enabled", "time_stop_bars", "runner_enabled",
                   "gravity_enabled"):
        assert legacy not in bt


def test_group_rejects_two_strategies(tmp_path):
    raw = json.loads(EXAMPLE.read_text(encoding="utf-8"))
    raw["coin_groups"]["majors"]["resistance_band"] = {"enabled": True}
    raw["coin_groups"]["majors"]["btp1"] = {"enabled": True}
    p = tmp_path / "okx_demo_main.json"
    p.write_text(json.dumps(raw), encoding="utf-8")
    with pytest.raises(ConfigError, match="不能同时配置"):
        load_config(p)
