"""K 线缓存增量补齐测试。"""

import time
from pathlib import Path

import pytest

from bigbi.data import candles


class FakeLog:
    def __init__(self):
        self.lines = []

    def info(self, _channel, message):
        self.lines.append(message)


class FakeLive:
    account_name = "test_acc"
    proxy = "http://127.0.0.1:7890"


def bar(ts_ms: int) -> dict:
    return {"ts_ms": ts_ms, "open": 1.0, "high": 1.0, "low": 1.0, "close": 1.0, "volume": 1.0}


@pytest.fixture
def fake_cache(tmp_path, monkeypatch):
    monkeypatch.setattr(candles, "cache_dir", lambda _name: tmp_path)
    return tmp_path


def test_stale_cache_backfills_only_the_gap(fake_cache, monkeypatch):
    needed = 100
    now_ms = int(time.time() * 1000)
    last_ms = now_ms - 40 * 60 * 1000  # 40 分钟没跑过
    cached = [bar(last_ms - i * 60_000) for i in range(needed - 1, -1, -1)]
    candles.save_cache("test_acc", "BTC-USDT-SWAP", cached)

    calls = {"recent": [], "full": 0}

    def fake_recent(_symbol, limit, _proxy):
        calls["recent"].append(limit)
        return [bar(last_ms + i * 60_000) for i in range(1, limit + 1)]

    def fake_full(_symbol, _needed, _proxy):
        calls["full"] += 1
        return []

    monkeypatch.setattr("bigbi.okx_rest.fetch_recent", fake_recent)
    monkeypatch.setattr("bigbi.okx_rest.fetch_candles", fake_full)

    result = candles.get_bars(FakeLive(), "BTC-USDT-SWAP", needed, FakeLog())

    assert calls["full"] == 0, "缓存够长时不应全量重拉"
    assert calls["recent"] == [45], "只补 40 分钟缺口 + 5 根余量"
    assert result[-1]["ts_ms"] == last_ms + 45 * 60_000


def test_discontinuous_gap_falls_back_to_full_fetch(fake_cache, monkeypatch):
    needed = 100
    last_ms = 1_700_000_000_000
    cached = [bar(last_ms - i * 60_000) for i in range(needed - 1, -1, -1)]
    candles.save_cache("test_acc", "BTC-USDT-SWAP", cached)

    calls = {"full": 0}

    def fake_recent(_symbol, _limit, _proxy):
        # 与缓存断开 3 小时（中间有洞），不能直接用增量结果
        return [bar(last_ms + 10 * 60 * 60 * 1000)]

    def fake_full(_symbol, _needed, _proxy):
        calls["full"] += 1
        return [bar(last_ms + i * 60_000) for i in range(1, needed + 1)]

    monkeypatch.setattr("bigbi.okx_rest.fetch_recent", fake_recent)
    monkeypatch.setattr("bigbi.okx_rest.fetch_candles", fake_full)

    candles.get_bars(FakeLive(), "BTC-USDT-SWAP", needed, FakeLog())

    assert calls["full"] == 1, "缺口不连续时必须退回全量拉取"
