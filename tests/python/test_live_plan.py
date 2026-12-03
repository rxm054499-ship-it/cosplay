"""执行计划（纯函数）与对账解析测试。"""

from decimal import Decimal

import pytest

from bigbi.data.instruments import Instrument
from bigbi.live.executor import ExecutorError, OpenOrderView, build_plan
from bigbi.live.reconciler import ReconciliationError, reconcile

INST = Instrument(
    inst_id="BTC-USDT-SWAP",
    ct_val=Decimal("0.01"),
    lot_sz=Decimal("1"),
    min_sz=Decimal("1"),
    tick_sz=Decimal("0.1"),
    state="live",
)
INSTRUMENTS = {"BTC-USDT-SWAP": INST}


def intent(side: str, price: float, size: float, reduce_only: bool) -> dict:
    return {
        "symbol": "BTC-USDT-SWAP",
        "side": side,
        "action": "place",
        "order_type": "limit",
        "price": price,
        "size": size,
        "reduce_only": reduce_only,
        "reason": "test",
    }


def test_long_open_uses_buy_and_rounds_up():
    plan = build_plan(
        [intent("long", 50000.05, 0.03, False)], [], INSTRUMENTS, "long_short_mode"
    )
    assert plan.cancels == []
    place = plan.places[0]
    assert place.ord_side == "buy"
    assert place.pos_side == "long"
    assert place.price == Decimal("50000.1")
    assert place.contracts == Decimal("3")


def test_short_open_uses_sell_and_rounds_down():
    plan = build_plan(
        [intent("short", 50000.05, 0.03, False)], [], INSTRUMENTS, "long_short_mode"
    )
    place = plan.places[0]
    assert place.ord_side == "sell"
    assert place.price == Decimal("50000.0")


def test_limit_price_already_on_tick_is_unchanged():
    plan = build_plan(
        [intent("long", 50000.0, 0.03, False)], [], INSTRUMENTS, "long_short_mode"
    )
    assert plan.places[0].price == Decimal("50000.0")


def test_market_close_keeps_unaligned_reference_price():
    market_intent = {**intent("short", 50000.05, 0.02, True), "order_type": "market"}
    plan = build_plan([market_intent], [], INSTRUMENTS, "long_short_mode")
    assert plan.places[0].ord_side == "buy"
    assert plan.places[0].price == Decimal("50000.05")


def test_net_mode_omits_pos_side_and_close_uses_reduce_only():
    plan = build_plan(
        [intent("short", 50000.0, 0.02, True)], [], INSTRUMENTS, "net_mode"
    )
    place = plan.places[0]
    assert place.ord_side == "buy"  # 空头买平
    assert place.pos_side is None
    assert place.reduce_only is True


def test_place_intents_never_auto_cancel_existing_orders():
    orders = [
        OpenOrderView("1", "BTC-USDT-SWAP", "long", False, Decimal("49990"), Decimal("1")),
        OpenOrderView("2", "BTC-USDT-SWAP", "long", True, Decimal("50500"), Decimal("1")),
        OpenOrderView("3", "BTC-USDT-SWAP", "short", False, Decimal("51000"), Decimal("1")),
    ]
    open_plan = build_plan(
        [intent("long", 49990.0, 0.02, False)], orders, INSTRUMENTS, "long_short_mode"
    )
    close_plan = build_plan(
        [intent("long", 50500.0, 0.02, True)], orders, INSTRUMENTS, "long_short_mode"
    )
    assert open_plan.cancels == []
    assert close_plan.cancels == []
    assert len(open_plan.places) == 1
    assert len(close_plan.places) == 1


def test_other_side_orders_are_not_cancelled():
    orders = [
        OpenOrderView("1", "BTC-USDT-SWAP", "short", False, Decimal("51000"), Decimal("1")),
    ]
    plan = build_plan(
        [intent("long", 50000.0, 0.02, False)], orders, INSTRUMENTS, "long_short_mode"
    )
    assert plan.cancels == []


def test_below_min_size_is_skipped_not_placed():
    plan = build_plan(
        [intent("long", 50000.0, 0.001, False)], [], INSTRUMENTS, "long_short_mode"
    )
    assert plan.places == []
    assert plan.skipped[0]["reason"] == "below_min_size"


def test_missing_instrument_is_isolated_not_placed():
    plan = build_plan([intent("long", 50000.0, 0.02, False)], [], {}, "long_short_mode")
    assert plan.places == []
    assert "缺少合约规格" in plan.errors[0]["error"]


def test_bad_intent_does_not_block_rest_of_batch():
    good = intent("long", 50000.0, 0.02, False)
    bad = {**intent("short", 50000.0, 0.02, False), "action": "amend"}
    plan = build_plan([bad, good], [], INSTRUMENTS, "long_short_mode")
    assert [p.side for p in plan.places] == ["long"]
    assert len(plan.errors) == 1
    assert plan.errors[0]["error_type"] == "ExecutorError"


def test_market_open_rejected_without_strategy_permission():
    market_intent = {
        **intent("long", 50000.0, 0.02, False),
        "order_type": "market",
        "reason": "any_reason",
    }
    plan = build_plan([market_intent], [], INSTRUMENTS, "long_short_mode")
    assert plan.places == []
    assert "未获策略许可" in plan.errors[0]["error"]


def test_unknown_pos_mode_rejected():
    with pytest.raises(ExecutorError):
        build_plan([], [], INSTRUMENTS, "margin_mode")


def test_cancel_intent_only_cancels_entries_and_places_nothing():
    orders = [
        OpenOrderView("1", "BTC-USDT-SWAP", "short", False, Decimal("51000"), Decimal("1")),
        OpenOrderView("2", "BTC-USDT-SWAP", "short", True, Decimal("49000"), Decimal("1")),
        OpenOrderView("3", "BTC-USDT-SWAP", "long", False, Decimal("49900"), Decimal("1")),
    ]
    cancel_intent = {
        "symbol": "BTC-USDT-SWAP",
        "side": "short",
        "action": "cancel",
        "order_type": "limit",
        "price": 51000.0,
        "size": 0.01,
        "reduce_only": False,
        "reason": "cancel_stale_opposite",
    }
    plan = build_plan([cancel_intent], orders, INSTRUMENTS, "long_short_mode")
    assert [c.ord_id for c in plan.cancels] == ["1"]
    assert plan.places == []


def test_unknown_action_is_isolated():
    plan = build_plan(
        [{**intent("long", 50000.0, 0.02, False), "action": "amend"}],
        [],
        INSTRUMENTS,
        "long_short_mode",
    )
    assert plan.places == []
    assert "意图违反契约" in plan.errors[0]["error"]


def test_algo_tp_place_uses_trigger_price_and_reduce_only():
    algo = {
        **intent("long", 50500.05, 0.02, True),
        "order_type": "algo_tp",
        "reason": "exit_take_profit",
    }
    plan = build_plan([algo], [], INSTRUMENTS, "long_short_mode")
    assert plan.errors == []
    place = plan.places[0]
    assert place.order_type == "algo_tp"
    assert place.ord_side == "sell"  # 平多 = 卖
    assert place.pos_side == "long"
    assert place.price == Decimal("50500.0")  # 卖方向向下对齐 tick
    assert place.reduce_only is True


def test_algo_open_intent_is_rejected():
    algo = {
        **intent("long", 50000.0, 0.02, False),
        "order_type": "algo_tp",
    }
    plan = build_plan([algo], [], INSTRUMENTS, "long_short_mode")
    assert plan.places == []
    assert "只允许 reduce_only" in plan.errors[0]["error"]


def test_cancel_intent_matches_price_size_and_routing():
    orders = [
        OpenOrderView("1", "BTC-USDT-SWAP", "short", True, Decimal("50500"), Decimal("2")),
        OpenOrderView(
            "2", "BTC-USDT-SWAP", "short", True, Decimal("50500"), Decimal("2"), algo=True
        ),
        OpenOrderView("3", "BTC-USDT-SWAP", "short", True, Decimal("49000"), Decimal("2")),
    ]
    cancel = {
        "symbol": "BTC-USDT-SWAP",
        "side": "short",
        "action": "cancel",
        "order_type": "limit",
        "price": 50500.0,
        "size": 0.02,  # 2 张 × 0.01 = 0.02 基础币
        "reduce_only": True,
        "reason": "cancel_stop_loss",
    }
    plan = build_plan([cancel], orders, INSTRUMENTS, "long_short_mode")
    assert [c.ord_id for c in plan.cancels] == ["1", "2"]
    assert [c.algo for c in plan.cancels] == [False, True]
    assert plan.places == []


# ---------------------------------------------------------------------------
# 对账
# ---------------------------------------------------------------------------

POS_LONG = {
    "instId": "BTC-USDT-SWAP",
    "posSide": "long",
    "pos": "3",
    "avgPx": "50000",
}
ORDER_LONG = {
    "instId": "BTC-USDT-SWAP",
    "posSide": "long",
    "side": "buy",
    "px": "49900",
    "sz": "2",
    "reduceOnly": "false",
    "state": "live",
    "ordId": "1001",
}


def test_reconcile_long_short_mode_converts_contracts():
    out = reconcile(
        10_000.0,
        [POS_LONG],
        [ORDER_LONG],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
    )
    assert out.positions[0]["size"] == pytest.approx(0.03)
    assert out.open_orders[0]["size"] == pytest.approx(0.02)
    assert out.order_views[0].ord_id == "1001"
    assert not out.entries_paused


def test_long_short_mode_infers_reduce_only_from_side():
    # 多头止盈单：sell + posSide=long，即使报文里 reduceOnly 为空也必须识别为平仓单
    take_profit = {
        "instId": "BTC-USDT-SWAP",
        "posSide": "long",
        "side": "sell",
        "px": "50500",
        "sz": "3",
        "reduceOnly": "",
        "state": "live",
        "ordId": "1003",
    }
    out = reconcile(
        10_000.0,
        [],
        [take_profit],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
    )
    assert out.open_orders[0]["side"] == "long"
    assert out.open_orders[0]["reduce_only"] is True


def test_reconcile_net_mode_derives_side_from_sign():
    out = reconcile(
        10_000.0,
        [{"instId": "BTC-USDT-SWAP", "pos": "-3", "avgPx": "50000"}],
        [],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="net_mode",
    )
    assert out.positions[0]["side"] == "short"


def test_duplicate_same_side_orders_coexist_without_pausing_entries():
    out = reconcile(
        10_000.0,
        [],
        [ORDER_LONG, {**ORDER_LONG, "ordId": "1002"}],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
    )
    assert len(out.open_orders) == 2
    assert not out.entries_paused
    assert out.anomalies == []


def test_unconfigured_position_is_ignored_without_pausing_entries():
    # 白名单原则：用户手动开的其他标的持仓不进快照，也不暂停决策
    out = reconcile(
        10_000.0,
        [{"instId": "ETH-USDT-SWAP", "posSide": "long", "pos": "1", "avgPx": "3000"}],
        [],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
    )
    assert not out.entries_paused
    assert out.positions == []
    assert out.ignored == ["持仓不在配置/无规格: ETH-USDT-SWAP"]


def test_unconfigured_order_is_ignored_without_pausing_entries():
    out = reconcile(
        10_000.0,
        [],
        [{**ORDER_LONG, "instId": "ETH-USDT-SWAP"}],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
    )
    assert not out.entries_paused
    assert out.open_orders == []
    assert out.ignored == ["挂单不在配置/无规格: ETH-USDT-SWAP"]


def test_zero_balance_fails_closed():
    with pytest.raises(ReconciliationError, match="权益"):
        reconcile(
            0.0,
            [],
            [],
            symbols=["BTC-USDT-SWAP"],
            instruments=INSTRUMENTS,
            pos_mode="long_short_mode",
        )


def test_reconcile_includes_pending_algo_orders():
    algo = {
        "instId": "BTC-USDT-SWAP",
        "algoId": "algo-1",
        "posSide": "long",
        "side": "sell",
        "sz": "2",
        "tpTriggerPx": "50500",
        "state": "live",
        "cTime": "1700000000000",
    }
    out = reconcile(
        10_000.0,
        [POS_LONG],
        [],
        symbols=["BTC-USDT-SWAP"],
        instruments=INSTRUMENTS,
        pos_mode="long_short_mode",
        algo_orders_raw=[algo],
    )
    assert out.open_orders[0]["reduce_only"] is True
    assert out.open_orders[0]["price"] == 50500.0
    assert out.open_orders[0]["size"] == pytest.approx(0.02)
    view = out.order_views[0]
    assert view.ord_id == "algo-1"
    assert view.algo is True


def test_bad_pos_side_fails_closed():
    with pytest.raises(ReconciliationError):
        reconcile(
            10_000.0,
            [{**POS_LONG, "posSide": "net"}],
            [],
            symbols=["BTC-USDT-SWAP"],
            instruments=INSTRUMENTS,
            pos_mode="long_short_mode",
        )
