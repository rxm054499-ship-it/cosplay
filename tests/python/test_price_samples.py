from bigbi.data import price_samples
from bigbi.okx_ws import OkxWs
from bigbi.config.schema import LiveConfig


def test_second_store_keeps_real_gaps_and_restarts(tmp_path, monkeypatch):
    monkeypatch.setattr(
        price_samples,
        "cache_path",
        lambda account, symbol: tmp_path / f"{symbol}-1s.csv",
    )
    store = price_samples.SecondPriceStore("demo", ["BTC-USDT-SWAP"])
    store.on_trade("BTC-USDT-SWAP", 100.0, 1_001)
    store.on_trade("BTC-USDT-SWAP", 101.0, 1_900)
    store.on_trade("BTC-USDT-SWAP", 103.0, 3_000)  # 第 2 秒真实缺采样
    store.flush()

    assert store.snapshot()["BTC-USDT-SWAP"] == [
        {"ts_ms": 1000, "price": 101.0},
        {"ts_ms": 3000, "price": 103.0},
    ]
    restored = price_samples.SecondPriceStore("demo", ["BTC-USDT-SWAP"])
    assert restored.snapshot() == store.snapshot()


def test_ws_dispatch_uses_exchange_trade_timestamp():
    received = []
    live = LiveConfig(account_name="demo", demo=True, proxy="http://127.0.0.1:7890")
    ws = OkxWs(live, lambda symbol, price, ts: received.append((symbol, price, ts)))
    ws._dispatch(
        '{"arg":{"channel":"trades","instId":"BTC-USDT-SWAP"},'
        '"data":[{"instId":"BTC-USDT-SWAP","px":"50000.5","ts":"1700000000123"}]}'
    )
    assert received == [("BTC-USDT-SWAP", 50000.5, 1_700_000_000_123)]
    assert ws.entries_paused is True


def test_ws_subscription_ack_reopens_gate():
    live = LiveConfig(account_name="demo", demo=True, proxy="http://127.0.0.1:7890")
    ws = OkxWs(live, lambda *_: None)
    ws._dispatch('{"event":"subscribe","arg":{"channel":"trades","instId":"BTC-USDT-SWAP"}}')
    assert ws.entries_paused is False


def test_ws_invalid_trade_closes_gate_immediately():
    live = LiveConfig(account_name="demo", demo=True, proxy="http://127.0.0.1:7890")
    received = []
    ws = OkxWs(live, lambda *args: received.append(args))
    ws.entries_paused = False
    ws._dispatch(
        '{"arg":{"channel":"trades","instId":"BTC-USDT-SWAP"},'
        '"data":[{"instId":"BTC-USDT-SWAP","px":"NaN","ts":"1700000000123"}]}'
    )
    assert ws.entries_paused is True
    assert received == []
