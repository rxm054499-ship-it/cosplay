"""A 近侧沿分批入场回测对照：基线 / 三档 / 三档+量能影线。"""
import json

from bigbi.backtest import runner
from bigbi.config.loader import load_config
from bigbi.log import Logger

SYMBOLS = ["BTC-USDT-SWAP", "ETH-USDT-SWAP"]
START = "2026-11-01"
END = "2026-11-27"

SCENARIOS = {
    "base": {},
    "ladder": {"a_ladder_enabled": True, "a_pullback_touch_min": 1},
    "ladder_wick": {
        "a_ladder_enabled": True,
        "a_pullback_touch_min": 1,
        "a_wick_confirm": True,
    },
    "ladder_shallow": {
        "a_ladder_enabled": True,
        "a_pullback_touch_min": 1,
        "a_ladder_depth_frac": (0.05, 0.10, 0.15),
    },
    "ladder_shallow_wick": {
        "a_ladder_enabled": True,
        "a_pullback_touch_min": 1,
        "a_ladder_depth_frac": (0.05, 0.10, 0.15),
        "a_wick_confirm": True,
    },
}

KEYS = [
    "final_equity",
    "net_pnl",
    "return_pct",
    "max_drawdown_pct",
    "fill_count",
    "open_fills",
    "close_fills",
    "liquidation_count",
]


def main() -> None:
    cfg0 = load_config("configs/okx_02.json")
    start_ms = runner.parse_date_ms(START)
    end_ms = runner.parse_date_ms(END) + 24 * 3600 * 1000 - 60_000
    results = {}
    for name, overrides in SCENARIOS.items():
        cfg = cfg0.model_copy(deep=True)
        for group in cfg.coin_groups.values():
            rb = group.strategies.range_breakout
            for key, value in overrides.items():
                setattr(rb, key, value)
        log = Logger(cfg.live.account_name, cfg.live.log_level)
        print(f"\n########## {name} ##########", flush=True)
        try:
            out = runner.run(cfg, SYMBOLS, start_ms, end_ms, log)
        finally:
            log.close()
        for line in runner.render_report(out):
            print(line)
        results[name] = {k: out.get(k) for k in KEYS}
        results[name]["decision_counts"] = out.get("decision_counts")
    with open(".tmp/bt_ladder_compare_nov.json", "w", encoding="utf-8") as f:
        json.dump(results, f, ensure_ascii=False, indent=1)
    print("\n===== 对照汇总 =====")
    for name, row in results.items():
        print(
            f"{name:12s} 收益 {row['return_pct']:+.2f}%  回撤 {row['max_drawdown_pct']:.2f}%  "
            f"成交 {row['fill_count']}（开 {row['open_fills']}）  强平 {row['liquidation_count']}"
        )


if __name__ == "__main__":
    main()
