"""Parity 测试：同一快照两次调用 bigbi_rust.calc_orders 输出逐字节一致。

验证 PyO3 决策入口的确定性与非法快照拒绝行为。
需要 `pip install -e .`（maturin 构建 bigbi_rust）后运行。
"""

import json

import pytest

from bigbi.config.schema import ResistanceBandConfig

bigbi_rust = pytest.importorskip("bigbi.bigbi_rust", reason="bigbi_rust 扩展未构建")

SNAPSHOT = {
    "timestamp_ms": 1_700_000_000_000,
    "balance_usdt": 10_000.0,
    "equity_peak_usdt": 10_000.0,
    "budget_base_usdt": 10_000.0,
    "tickers": [{"symbol": "BTC-USDT-SWAP", "last": 50_000.0}],
    "price_samples": {},
    "require_realtime_entry_fast": False,
    "positions": [],
    "open_orders": [],
    "candles": {},
    "instruments": {},
    "params": {"symbols": []},
    "recent_fills": [],
}


def test_calc_orders_deterministic():
    payload = json.dumps(SNAPSHOT)
    out1 = bigbi_rust.calc_orders(payload)
    out2 = bigbi_rust.calc_orders(payload)
    assert out1 == out2
    assert json.loads(out1) == []


def test_invalid_snapshot_rejected():
    with pytest.raises(Exception):
        bigbi_rust.calc_orders('{"timestamp_ms": 1}')


def test_resistance_band_none_is_valid_and_silent():
    snap = dict(SNAPSHOT)
    snap["params"] = {
        "symbols": [
            {
                "symbol": "BTC-USDT-SWAP",
                "group": "majors",
                "leverage": 10,
                "resistance_band": None,
            }
        ]
    }
    assert json.loads(bigbi_rust.calc_orders(json.dumps(snap))) == []


def test_resistance_band_full_contract_accepted():
    snap = dict(SNAPSHOT)
    snap["params"] = {
        "symbols": [
            {
                "symbol": "BTC-USDT-SWAP",
                "group": "majors",
                "leverage": 10,
                "resistance_band": ResistanceBandConfig(enabled=True).model_dump(),
            }
        ]
    }
    # 无 K 线时策略静默跳过，但完整参数必须能被 Rust strict serde 接受。
    assert json.loads(bigbi_rust.calc_orders(json.dumps(snap))) == []
