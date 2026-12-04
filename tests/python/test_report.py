"""回测可视化报告测试（纯展示层，不依赖 Rust 引擎）。"""

from bigbi.backtest import report, runner


def _out() -> dict:
    return {
        "start_ms": 1_760_000_000_000,
        "end_ms": 1_760_086_400_000,
        "starting_balance_usdt": 10_000.0,
        "final_equity": 10_123.4,
        "net_pnl": 123.4,
        "return_pct": 1.234,
        "max_drawdown_pct": 0.5,
        "ticks": 1440,
        "fill_count": 2,
        "open_fills": 1,
        "close_fills": 1,
        "close_wins": 1,
        "close_losses": 0,
        "win_rate_pct": 100.0,
        "skipped_below_min": 0,
        "fees_paid": 0.12,
        "equity_curve": [
            [1_760_000_000_000, 10_000.0],
            [1_760_043_200_000, 10_050.0],
            [1_760_086_400_000, 10_123.4],
        ],
        "decision_counts": {
            "BTC-USDT-SWAP|long|first_entry": 2,
            "BTC-USDT-SWAP|short|direction_locked": 3,
            "BTC-USDT-SWAP|short|band_tp_l1": 4,
            "BTC-USDT-SWAP|short|band_rung_2_short_l0": 6,
            "BTC-USDT-SWAP|long|band_unlock_1": 2,
            "BTC-USDT-SWAP|short|band_hedge_1": 1,
        },
        "fills": [
            {
                "ts_ms": 1_760_001_200_000,
                "symbol": "BTC-USDT-SWAP",
                "side": "long",
                "reduce_only": False,
                "price": 100.0,
                "size": 1.0,
                "pnl": 0.0,
                "fee": 0.05,
                "reason": "first_entry",
            },
            {
                "ts_ms": 1_760_043_200_000,
                "symbol": "BTC-USDT-SWAP",
                "side": "long",
                "reduce_only": True,
                "price": 101.0,
                "size": 1.0,
                "pnl": 1.0,
                "fee": 0.05,
                "reason": "take_profit",
            },
        ],
        "open_positions": [],
        "open_orders": [],
    }


def _payload() -> dict:
    candles = [
        {"ts_ms": 1_760_000_000_000 + i * 60_000, "open": 100.0, "high": 101.0,
         "low": 99.0, "close": 100.0 + (i % 10) * 0.1, "volume": 1.0}
        for i in range(1440)
    ]
    return {
        "candles": {"BTC-USDT-SWAP": candles},
        "params": {"symbols": [{"symbol": "BTC-USDT-SWAP"}]},
    }


def test_render_html_contains_curve_orders_and_reasons():
    html = report.render_html(_out(), _payload())

    assert "<svg" in html
    assert "权益曲线" in html
    assert "BTC-USDT-SWAP" in html
    assert "委托/成交明细" not in html    # 详细列表已移除
    assert "direction_locked" in html     # 未收录的原因码原样显示
    assert "止盈档位" in html              # 原因码显示中文说明
    assert "band_tp_l1" not in html        # 决策表不再显示原始代码
    assert "加仓档位" not in html          # rung 家族已隐藏
    assert "解锁第一档" not in html        # unlock 家族已隐藏
    assert "锁仓对冲" not in html          # hedge 家族已隐藏
    assert "原因（中文说明）" in html
    assert "平仓 take_profit" in html     # 图上成交点仍有悬停说明
    assert "开仓 first_entry" in html
    assert "决策原因分析" in html


def test_render_html_is_self_contained():
    html = report.render_html(_out(), _payload())
    assert "http://" not in html
    assert "https://" not in html


def test_sparkline_handles_flat_and_empty_series():
    assert runner._sparkline([]) == ""
    assert runner._sparkline([1.0, 1.0, 1.0])


def test_top_reasons_aggregates_by_reason_code():
    reasons = runner._top_reasons(
        {"A|long|first_entry": 2, "B|short|first_entry": 1, "A|long|holding": 5}
    )
    assert reasons[0] == ("holding", 5)
    assert ("first_entry", 3) in reasons
