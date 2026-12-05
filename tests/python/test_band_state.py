from bigbi.live.band_state import BandStateStore


def pos(symbol="BTC-USDT-SWAP", size=1.0, opened_ms=1000):
    return {
        "symbol": symbol,
        "side": "long",
        "size": size,
        "entry_price": 100.0,
        "opened_ms": opened_ms,
    }


def test_new_position_after_flat_is_fresh(tmp_path):
    store = BandStateStore(tmp_path)
    store.sync([], ["BTC-USDT-SWAP"], 1)
    store.sync([pos()], ["BTC-USDT-SWAP"], 2)
    st = store.snapshot()["BTC-USDT-SWAP"]
    assert st["loss_reduce_stage_long"] == 0
    assert st["loss_reduce_stage_short"] == 0
    assert st["profit_take_stage_long"] == 0
    assert st["profit_take_stage_short"] == 0
    assert st["lock_used"] is False


def test_existing_position_without_state_fails_closed(tmp_path):
    store = BandStateStore(tmp_path)
    store.sync([pos()], ["BTC-USDT-SWAP"], 1)
    st = store.snapshot()["BTC-USDT-SWAP"]
    assert st["loss_reduce_stage_long"] == 3
    assert st["loss_reduce_stage_short"] == 3
    assert st["profit_take_stage_long"] == 3
    assert st["profit_take_stage_short"] == 3
    assert st["lock_used"] is True


def test_events_mark_loss_reduce_and_lock(tmp_path):
    store = BandStateStore(tmp_path)
    store.sync([], ["BTC-USDT-SWAP"], 1)
    store.sync([pos(opened_ms=10)], ["BTC-USDT-SWAP"], 2)
    store.apply_events(
        [
            {"symbol": "BTC-USDT-SWAP", "side": "long", "reason": "band_loss_reduce_t2"},
            {"symbol": "BTC-USDT-SWAP", "side": "short", "reason": "band_profit_take_t1"},
            {"symbol": "BTC-USDT-SWAP", "reason": "band_hedge_1"},
        ],
        now_ms=1234,
    )
    st = store.snapshot()["BTC-USDT-SWAP"]
    assert st["loss_reduce_stage_long"] == 2
    assert st["loss_reduce_stage_short"] == 0
    assert st["profit_take_stage_short"] == 1
    assert st["profit_take_stage_long"] == 0
    assert st["lock_used"] is True
    assert st["lock_started_ms"] == 1234
    assert st["unlock_stage"] == 0


def test_unlock_stage_advances(tmp_path):
    store = BandStateStore(tmp_path)
    store.sync([], ["BTC-USDT-SWAP"], 1)
    store.sync([pos()], ["BTC-USDT-SWAP"], 2)
    store.apply_events(
        [{"symbol": "BTC-USDT-SWAP", "reason": "band_unlock_1"}], now_ms=3
    )
    assert store.snapshot()["BTC-USDT-SWAP"]["unlock_stage"] == 1
    store.apply_events(
        [{"symbol": "BTC-USDT-SWAP", "reason": "band_unlock_2"}], now_ms=4
    )
    assert store.snapshot()["BTC-USDT-SWAP"]["unlock_stage"] == 2


def test_flat_clears_state_and_persists(tmp_path):
    store = BandStateStore(tmp_path)
    store.sync([], ["BTC-USDT-SWAP"], 1)
    store.sync([pos()], ["BTC-USDT-SWAP"], 2)
    store.sync([], ["BTC-USDT-SWAP"], 3)
    assert "BTC-USDT-SWAP" not in store.snapshot()
    reloaded = BandStateStore(tmp_path)
    reloaded.sync([pos(opened_ms=9)], ["BTC-USDT-SWAP"], 4)
    assert reloaded.snapshot()["BTC-USDT-SWAP"]["loss_reduce_stage_long"] == 0
