"""paper 本地撮合账户测试：成交、平仓、撤单、重复撮合。"""

import time
from decimal import Decimal

import pytest

from bigbi.data.instruments import Instrument
from bigbi.live.paper import PaperBroker

INST = Instrument(
    inst_id="BTC-USDT-SWAP",
    ct_val=Decimal("0.01"),
    lot_sz=Decimal("1"),
    min_sz=Decimal("1"),
    tick_sz=Decimal("0.1"),
    state="live",
)
INSTRUMENTS = {"BTC-USDT-SWAP": INST}


def make_broker(balance: float = 10_000.0) -> PaperBroker:
    return PaperBroker(INSTRUMENTS, balance, maker_fee=0.0002)


def bar(ts_ms: int, high: float, low: float) -> dict:
    return {
        "ts_ms": ts_ms,
        "open": (high + low) / 2,
        "high": high,
        "low": low,
        "close": (high + low) / 2,
        "volume": 1.0,
    }


def test_limit_buy_fills_on_ticker_and_opens_position():
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})

    rows = broker.positions()
    assert rows == [
        {
            "instId": "BTC-USDT-SWAP",
            "posSide": "long",
            "pos": "1",
            "avgPx": "50000",
        }
    ]
    # 手续费 500 USDT × 0.0002 = 0.1；浮亏 (49999-50000)×0.01 = -0.01
    assert broker.usdt_equity() == pytest.approx(10_000.0 - 0.1 - 0.01)


def test_reduce_only_close_realizes_pnl_and_flattens():
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50100",
        reduce_only=True, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_101.0})

    assert broker.positions() == []
    # 10000 - 0.1(开) + 1.0(价差) - 0.1002(平) 
    assert broker.usdt_equity() == pytest.approx(10_000.0 - 0.1 + 1.0 - 0.1002)


def test_canceled_order_never_fills():
    broker = make_broker()
    resp = broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="49990",
        reduce_only=False, pos_side="long",
    )
    broker.cancel_order("BTC-USDT-SWAP", resp["ordId"])
    broker.mark({}, {"BTC-USDT-SWAP": 49_000.0})

    assert broker.positions() == []
    assert broker.order_status("BTC-USDT-SWAP", resp["ordId"])["state"] == "canceled"


def test_filled_order_is_not_filled_twice():
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})
    broker.mark({}, {"BTC-USDT-SWAP": 49_990.0})

    assert broker.positions()[0]["pos"] == "1"


def test_bar_after_order_fills_when_ticker_untouched():
    broker = make_broker()
    created = int(time.time() * 1000)
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark(
        {"BTC-USDT-SWAP": [bar(created + 60_000, high=50_500, low=49_900)]},
        {"BTC-USDT-SWAP": 50_200.0},
    )

    assert broker.positions()[0]["pos"] == "1"


def test_reduce_only_without_position_is_canceled():
    broker = make_broker()
    resp = broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50100",
        reduce_only=True, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_200.0})

    assert broker.positions() == []
    assert broker.order_status("BTC-USDT-SWAP", resp["ordId"])["state"] == "canceled"


def test_summary_reports_realized_unrealized_and_fees():
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="2", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50100",
        reduce_only=True, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_101.0})
    broker.mark({}, {"BTC-USDT-SWAP": 50_500.0})

    s = broker.summary()
    assert s["initial_balance"] == pytest.approx(10_000.0)
    assert s["fill_count"] == 2
    assert s["realized_pnl"] == pytest.approx(1.0)
    assert s["fees_paid"] == pytest.approx(0.2 + 0.1002)
    assert s["positions"][0]["contracts"] == "1"
    assert s["positions"][0]["unrealized_pnl"] == pytest.approx(5.0)
    # 净盈亏 = 已实现 - 手续费 + 浮盈
    assert s["equity"] - s["initial_balance"] == pytest.approx(1.0 - 0.3002 + 5.0)


def test_close_without_reduce_only_flag_still_closes():
    """回归 Bug 1：long_short_mode 下 executor 会剥离 reduce_only 标志，
    平仓必须按 posSide+买卖方向识别，不得记成加仓。"""
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})
    resp = broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50100",
        reduce_only=False, pos_side="long",  # 标志被 executor 剥离后的形态
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_101.0})

    assert broker.positions() == []  # 平仓归零，而不是加成 2 张
    assert broker.realized_pnl == pytest.approx(Decimal("1.0"))
    row = broker.order_status("BTC-USDT-SWAP", resp["ordId"])
    assert row["state"] == "filled"
    assert float(row["pnl"]) == pytest.approx(1.0)


def test_short_close_without_reduce_only_flag_still_closes():
    """Bug 1 对称场景：short+buy 平空，标志被剥离时同样按平仓记账。"""
    broker = make_broker()
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50000",
        reduce_only=False, pos_side="short",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_001.0})
    broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="49900",
        reduce_only=False, pos_side="short",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_899.0})

    assert broker.positions() == []
    assert broker.realized_pnl == pytest.approx(Decimal("1.0"))


def test_close_fill_reports_pnl_but_open_fill_does_not():
    broker = make_broker()
    open_resp = broker.place_order(
        inst_id="BTC-USDT-SWAP", side="buy", sz="1", px="50000",
        reduce_only=False, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 49_999.0})
    assert "pnl" not in broker.order_status("BTC-USDT-SWAP", open_resp["ordId"])

    close_resp = broker.place_order(
        inst_id="BTC-USDT-SWAP", side="sell", sz="1", px="50100",
        reduce_only=True, pos_side="long",
    )
    broker.mark({}, {"BTC-USDT-SWAP": 50_101.0})
    assert float(broker.order_status("BTC-USDT-SWAP", close_resp["ordId"])["pnl"]) == pytest.approx(1.0)
