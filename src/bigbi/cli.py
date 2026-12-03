"""bigbi CLI：live / backtest / check-config / show。

live 在 demo 账户执行 Rust 决策意图；非 demo 账户只记录意图，绝不委托。
安全红线（AGENTS.md §0）：非 demo 账户禁止 AI/自动化执行任何委托操作。
"""

from __future__ import annotations

import argparse
import json
import sys
import time

from bigbi.config.loader import ConfigError, load_config
from bigbi.config.schema import WARMUP_BARS
from bigbi.config.whitelist import WhitelistError, load_whitelist, validate_symbols
from bigbi.data.candles import first_3m_bar, get_bars, ts_to_str
from bigbi.log import Logger, fmt_price
from bigbi.proxy import ProxyError, check_proxy


def _cmd_show(args: argparse.Namespace) -> int:
    """只读：取行情并打印窗口摘要。绝不下单、不做决策。"""
    try:
        cfg = load_config(args.config)
        validate_symbols(cfg, load_whitelist())
    except (ConfigError, WhitelistError) as e:
        print(f"[show] FAIL: {e}", file=sys.stderr)
        return 1

    live = cfg.live
    log = Logger(live.account_name, live.log_level)
    symbols = args.symbols or cfg.whitelisted_symbols()
    unknown = [s for s in symbols if s not in cfg.whitelisted_symbols()]
    if unknown:
        log.error("show", f"币种不在配置中: {unknown}")
        return 1

    log.info(
        "boot",
        f"bigbi v0.1.0 | account={live.account_name} | exchange={live.exchange} "
        f"| demo={str(live.demo).upper()} | mode=show(只读)",
    )
    if not args.skip_proxy_check:
        try:
            check_proxy(live.proxy, live.demo)
            log.info("boot", f"proxy self-check ................ OK ({live.proxy})")
        except ProxyError as e:
            log.error("boot", f"proxy self-check FAILED: {e}")
            return 1

    last_bar_ts: dict[str, int] = {}
    for symbol in symbols:
        needed = args.bars or WARMUP_BARS
        bars = get_bars(live, symbol, needed, log)
        last_bar_ts[symbol] = bars[-1]["ts_ms"]

        head = first_3m_bar(bars)
        if head is None:
            log.warn("market", f"{symbol} 首 3 根 1m 不连续，无法聚合首根 3m K 线")
        else:
            log.info(
                "market",
                f"{symbol} first 3m bar ts={ts_to_str(head['ts_ms'])} "
                f"O={fmt_price(head['open'])} H={fmt_price(head['high'])} "
                f"L={fmt_price(head['low'])} C={fmt_price(head['close'])} "
                f"V={head['volume']:.2f}",
            )
        log.info(
            "market",
            f"{symbol} loaded={len(bars)} bars warmup_target={needed} "
            f"span={ts_to_str(bars[0]['ts_ms'])} -> {ts_to_str(bars[-1]['ts_ms'])} "
            f"last_close={fmt_price(bars[-1]['close'])}",
        )

    if args.watch and args.watch > 0:
        log.info("show", f"连续观察 {args.watch}s，每 {args.interval}s 刷新一次（Ctrl+C 退出）")
        deadline = time.time() + args.watch
        try:
            while time.time() < deadline:
                time.sleep(max(0.5, args.interval))
                from bigbi.okx_rest import fetch_recent

                for symbol in symbols:
                    recent = fetch_recent(symbol, 10, live.proxy)
                    fresh = [b for b in recent if b["ts_ms"] > last_bar_ts[symbol]]
                    if fresh:
                        last_bar_ts[symbol] = fresh[-1]["ts_ms"]
                    if recent:
                        log.info(
                            "market",
                            f"{symbol} last={fmt_price(recent[-1]['close'])} "
                            f"bars+={len(fresh)}",
                        )
        except KeyboardInterrupt:
            log.info("show", "用户中断，退出")
    log.close()
    return 0


def _cmd_check_config(args: argparse.Namespace) -> int:
    """校验配置 + 白名单 + 代理连通性。不连任何交易接口，绝不下单。"""
    try:
        cfg = load_config(args.config)
        wl = load_whitelist()
        validate_symbols(cfg, wl)
    except (ConfigError, WhitelistError) as e:
        print(f"[check-config] FAIL: {e}", file=sys.stderr)
        return 1

    live = cfg.live
    print(f"[check-config] config OK: {args.config}")
    print(f"[check-config] account: {live.account_name} "
          f"(exchange={live.exchange}, demo={live.demo})")
    print(f"[check-config] whitelist OK: {len(cfg.whitelisted_symbols())} symbol(s) checked")
    if not live.demo:
        print("[check-config] WARNING: 非 demo 账户！安全红线：AI/自动化禁止任何委托操作。")

    if args.skip_proxy_check:
        print("[check-config] proxy check skipped")
        return 0
    try:
        check_proxy(live.proxy, live.demo)
        print(f"[check-config] proxy OK: {live.proxy}")
    except ProxyError as e:
        print(f"[check-config] FAIL: {e}", file=sys.stderr)
        return 1
    return 0


def _cmd_live(args: argparse.Namespace) -> int:
    """WebSocket 行情与每秒 Rust 决策；demo 执行，非 demo 只记录意图。"""
    try:
        cfg = load_config(args.config)
        wl = load_whitelist()
        validate_symbols(cfg, wl)
    except (ConfigError, WhitelistError) as e:
        print(f"[live] FAIL: {e}", file=sys.stderr)
        return 1

    symbols = args.symbols or cfg.whitelisted_symbols()
    unknown = [s for s in symbols if s not in cfg.whitelisted_symbols()]
    if unknown:
        print(f"[live] FAIL: 币种不在配置中: {unknown}", file=sys.stderr)
        return 1

    from bigbi.live.engine import Engine

    engine = Engine(cfg, interval_s=args.interval, symbols=symbols)
    return engine.run()


def _cmd_backtest(args: argparse.Namespace) -> int:
    """历史回测：Python 取数/编排，Rust 决策与撮合。"""
    try:
        cfg = load_config(args.config)
        validate_symbols(cfg, load_whitelist())
    except (ConfigError, WhitelistError) as e:
        print(f"[backtest] FAIL: {e}", file=sys.stderr)
        return 1
    symbols = args.symbols or cfg.whitelisted_symbols()
    unknown = [s for s in symbols if s not in cfg.whitelisted_symbols()]
    if unknown:
        print(f"[backtest] FAIL: 币种不在配置中: {unknown}", file=sys.stderr)
        return 1

    from bigbi.backtest import runner

    try:
        start_text = args.start or (cfg.backtest.start_date if cfg.backtest else None)
        end_text = args.end or (cfg.backtest.end_date if cfg.backtest else None)
        if not start_text or not end_text:
            raise runner.BacktestError(
                "缺少回测区间：配置 backtest.start_date/end_date 或用 --start/--end 指定"
            )
        start_ms = runner.parse_date_ms(start_text)
        # end 日按整日计：结束时刻 = 次日 00:00 前最后一根 1m
        end_ms = runner.parse_date_ms(end_text) + 24 * 3600 * 1000 - 60_000
    except runner.BacktestError as e:
        print(f"[backtest] FAIL: {e}", file=sys.stderr)
        return 1

    live = cfg.live
    log = Logger(live.account_name, live.log_level)
    log.info(
        "boot",
        f"bigbi backtest | account={live.account_name} | symbols={symbols} "
        f"| range={start_text}..{end_text}",
    )
    try:
        if args.report:
            out, context = runner.run(cfg, symbols, start_ms, end_ms, log, with_context=True)
        else:
            out = runner.run(cfg, symbols, start_ms, end_ms, log)
    except runner.BacktestError as e:
        log.error("backtest", f"FAIL: {e}")
        log.close()
        return 1
    except Exception as e:  # 数据/网络故障向上抛，绝不静默（AGENTS.md §4）
        log.error("backtest", f"数据准备失败: {e}")
        log.close()
        return 1

    for line in runner.render_report(out):
        print(line)
    if args.out:
        with open(args.out, "w", encoding="utf-8") as f:
            json.dump(out, f, ensure_ascii=False, indent=1)
        print(f"结果已写入: {args.out}")
    if args.report:
        from pathlib import Path

        from bigbi.backtest import report

        path = Path(args.report)
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(report.render_html(out, context), encoding="utf-8")
        print(f"可视化报告已写入: {args.report}")
    log.close()
    return 0


def _cmd_range_watch(args: argparse.Namespace) -> int:
    """P2 独立进程骨架：定时扫描 → Rust 分类 → 排名 → 预算。

    AGENTS.md §0：
    - live.demo=True  → 正常扫描（当前版本仍不委托）
    - live.demo=False → 只扫描+打印排名，绝不执行任何委托操作
    """
    from bigbi.proxy import ProxyError, check_proxy
    from bigbi.range_watch.config import ConfigError as RwConfigError, load_config as rw_load_config
    from bigbi.range_watch.runner import Runner

    try:
        cfg = rw_load_config(args.config)
    except RwConfigError as e:
        print(f"[range-watch] FAIL: {e}", file=sys.stderr)
        return 1

    if not args.skip_proxy_check:
        try:
            check_proxy(cfg.live.proxy, cfg.live.demo)
            print(f"[range-watch] proxy self-check ... OK ({cfg.live.proxy})")
        except ProxyError as e:
            print(f"[range-watch] proxy self-check FAILED: {e}", file=sys.stderr)
            return 1

    runner = Runner(cfg)
    return runner.run()


def _cmd_range_watch_scan(args: argparse.Namespace) -> int:
    """P0 横盘扫描：只读，扫描 → 分类 → 排名 → 输出 CSV，绝不下单。"""
    from bigbi.range_watch.params import ScanParams
    from bigbi.range_watch.scan import run_scan

    overrides = {}
    for k in (
        "range_bars",
        "impulse_max_bars",
        "max_box_pct",
        "pump_min_pct",
        "min_quote_volume_24h",
        "max_spread_pct",
        "ema_max_band_pct",
        "ema_trend_min_band_pct",
        "require_sun_moon",
        "sun_moon_min_body_pct",
        "sun_moon_min_body_ratio",
        "sun_moon_lookback",
        "sun_moon_max_bars",
        "sm_max_age_hours",
        "contrast_ratio",
        "contrast_pre_bars",
    ):
        v = getattr(args, k, None)
        if v is not None:
            overrides[k] = v
    params = ScanParams(**overrides)
    run_scan(
        proxy=args.proxy,
        symbols=args.symbols,
        demo=args.demo,
        params=params,
        out=args.out,
        concurrency=args.concurrency,
        verbose=args.verbose,
    )
    return 0


def main() -> None:
    parser = argparse.ArgumentParser(prog="bigbi")
    sub = parser.add_subparsers(dest="command", required=True)

    p_live = sub.add_parser("live", help="WebSocket 行情与每秒 Rust 决策（demo 执行，非 demo 只记录）")
    p_live.add_argument("-c", "--config", required=True)
    p_live.add_argument("--interval", type=float, default=1.0, help="决策间隔秒数（默认 1，最小 1）")
    p_live.add_argument("--symbols", nargs="+", default=None, help="只运行指定币种")
    p_live.set_defaults(func=_cmd_live)

    p_bt = sub.add_parser("backtest", help="历史回测（真实秒级输入或显式 legacy_5m 降级）")
    p_bt.add_argument("-c", "--config", required=True)
    p_bt.add_argument("--symbols", nargs="+", default=None,
                    help="只回测指定币种（须在配置 coin_groups 中），缺省为全部")
    p_bt.add_argument("--start", default=None,
                    help="开始日期 YYYY-MM-DD（缺省取配置 backtest.start_date）")
    p_bt.add_argument("--end", default=None,
                    help="结束日期 YYYY-MM-DD（缺省取配置 backtest.end_date）")
    p_bt.add_argument("--out", default=None, help="把完整结果 JSON 写入该文件")
    p_bt.add_argument(
        "--report",
        default=None,
        help="生成单文件 HTML 可视化报告（权益曲线、价格与委托位置、原因分析）",
    )
    p_bt.set_defaults(func=_cmd_backtest)

    p_ck = sub.add_parser("check-config", help="校验配置+白名单+代理（不下单）")
    p_ck.add_argument("-c", "--config", required=True)
    p_ck.add_argument("--skip-proxy-check", action="store_true")
    p_ck.set_defaults(func=_cmd_check_config)

    p_show = sub.add_parser("show", help="只读行情摘要（不做决策、不委托）")
    p_show.add_argument("-c", "--config", required=True)
    p_show.add_argument("--symbols", nargs="+", default=None, help="只看指定币种")
    p_show.add_argument("--bars", type=int, default=None,
                        help=f"预热根数，缺省 {WARMUP_BARS}")
    p_show.add_argument("--watch", type=int, default=0, help="连续观察秒数（0=只看一次）")
    p_show.add_argument("--interval", type=float, default=3.0, help="刷新间隔秒")
    p_show.add_argument("--skip-proxy-check", action="store_true")
    p_show.set_defaults(func=_cmd_show)

    p_rw = sub.add_parser("range-watch-scan", help="横盘扫描 MVP（只读，输出 CSV，不下单）")
    p_rw.add_argument("--proxy", default="http://127.0.0.1:7890", help="代理地址")
    p_rw.add_argument("--demo", action="store_true", help="拉取 demo 行情")
    p_rw.add_argument("--symbols", nargs="+", default=None,
                      help="只扫描指定 instId（如 UNITREE-USDT-SWAP），缺省=全市场")
    p_rw.add_argument("--out", default=None,
                      help="CSV 输出路径，缺省 reports/range_watch_scan_<时间戳>.csv")
    p_rw.add_argument("--concurrency", type=int, default=5)
    p_rw.add_argument("--verbose", action="store_true", help="打印未入选原因分布（调参用）")
    p_rw.add_argument("--range-bars", type=int, default=None, help="横盘窗口 K（默认 4）")
    p_rw.add_argument("--impulse-max-bars", type=int, default=None, help="脉冲最长回溯小时（默认 72）")
    p_rw.add_argument("--max-box-pct", type=float, default=None, help="箱体高度上限 %%（默认 7.0）")
    p_rw.add_argument("--pump-min-pct", type=float, default=None, help="脉冲幅度下限 %%（默认 5.0）")
    p_rw.add_argument("--min-quote-volume-24h", type=float, default=None,
                      help="24h 成交额下限（默认 1000000）")
    p_rw.add_argument("--max-spread-pct", type=float, default=None, help="价差上限 %%（默认 0.10）")
    p_rw.add_argument("--ema-max-band-pct", type=float, default=None,
                      help="EMA 快慢线带宽硬门槛 %%（0=关闭；默认关闭，只做评分加分）")
    p_rw.add_argument("--ema-trend-min-band-pct", type=float, default=None,
                      help="EMA 趋势兜底：快慢线偏离下限 %%（默认 1.0；0=关闭兜底）")
    g_sm = p_rw.add_mutually_exclusive_group()
    g_sm.add_argument("--require-sun-moon", action="store_true", dest="require_sun_moon", default=None,
                      help="只保留有太阳太阴前驱的横盘（默认开启）")
    g_sm.add_argument("--no-require-sun-moon", action="store_false", dest="require_sun_moon", default=None,
                      help="关闭太阳太阴硬门槛，退回广义横盘")
    p_rw.add_argument("--sun-moon-min-body-pct", type=float, default=None,
                      help="太阳太阴段实体幅度下限 %%（默认 4.0）")
    p_rw.add_argument("--sun-moon-min-body-ratio", type=float, default=None,
                      help="太阳太阴段实体占整段高低幅度下限（默认 0.60）")
    p_rw.add_argument("--sun-moon-lookback", type=int, default=None,
                      help="太阳太阴段结束距横盘起点的最大间隔（1H 根数，默认 6）")
    p_rw.add_argument("--sun-moon-max-bars", type=int, default=None,
                      help="太阳太阴段最大根数（默认 3）")
    p_rw.add_argument("--sm-max-age-hours", type=int, default=None,
                      help="太阳太阴段结束距今上限（小时，默认 8；0=只做评分加分不硬过滤）")
    p_rw.add_argument("--contrast-ratio", type=float, default=None,
                      help="状态切换对比度：箱体 B%% 须 ≤ 该值 × 前驱窗口振幅%%（默认 0.5）")
    p_rw.add_argument("--contrast-pre-bars", type=int, default=None,
                      help="前驱窗口：太阳太阴段之前 N 根的振幅参考（默认 24）")
    p_rw.set_defaults(func=_cmd_range_watch_scan)

    p_rw_run = sub.add_parser(
        "range-watch",
        help="range_watch 独立实盘进程骨架（定时扫描+Rust分类+排名+预算；当前只扫描不委托）",
    )
    p_rw_run.add_argument("-c", "--config", required=True,
                          help="range_watch 独立配置（strategy=range_watch）")
    p_rw_run.add_argument("--skip-proxy-check", action="store_true")
    p_rw_run.set_defaults(func=_cmd_range_watch)

    args = parser.parse_args()
    sys.exit(args.func(args))


if __name__ == "__main__":
    main()
