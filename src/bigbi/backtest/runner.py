"""回测编排：Python 只做取数与报表，决策与撮合在 Rust。"""

from __future__ import annotations

import datetime
import json
from pathlib import Path

from bigbi.backtest.report import reason_label
from bigbi.config.schema import Config
from bigbi.data.candles import ts_to_str
from bigbi.data.history import get_range
from bigbi.log import Logger


class BacktestError(Exception):
    pass


def parse_date_ms(text: str) -> int:
    """YYYY-MM-DD 按本地时区解析为该日 00:00 的 epoch 毫秒。"""
    try:
        dt = datetime.datetime.strptime(text.strip(), "%Y-%m-%d")
    except ValueError as e:
        raise BacktestError(f"日期格式非法（需要 YYYY-MM-DD）: {text!r}") from e
    return int(dt.astimezone().timestamp() * 1000)


def _load_symbol_range(
    cfg: Config, account_name: str, symbol: str, start_ms: int, end_ms: int, log: Logger
) -> tuple[str, list[dict]]:
    """单币数据加载（缓存优先，不命中则同步走 OKX）。"""
    import time

    t0 = time.time()
    bars = get_range(account_name, symbol, start_ms, end_ms, cfg.live.proxy, log)
    log.info("market", f"{symbol} 加载完成 ({len(bars)} 根, {time.time() - t0:.1f}s)")
    return symbol, bars


def _load_price_samples(
    cfg: Config, symbols: list[str], start_ms: int, end_ms: int, log: Logger
) -> dict[str, list[dict]]:
    directory = (cfg.backtest.price_samples_dir if cfg.backtest else "").strip()
    if not directory:
        log.warn("backtest", "未配置 price_samples_dir：按 legacy_5m 口径运行（无真实秒级样本）")
        return {}
    from bigbi.data.price_samples import read_samples

    root = Path(directory).expanduser().resolve()
    out: dict[str, list[dict]] = {}
    for symbol in symbols:
        path = root / f"{symbol}-1s.csv"
        try:
            # 额外读取起点前 15 分钟，供区间/标记价预热；均为文件中的真实样本。
            rows = read_samples(path, start_ms=start_ms - 900_000, end_ms=end_ms)
        except (OSError, ValueError) as e:
            raise BacktestError(f"{symbol} 真实秒级数据加载失败: {e}") from e
        if not any(start_ms <= row["ts_ms"] <= end_ms for row in rows):
            raise BacktestError(f"{symbol} 真实秒级数据在回测区间为空: {path}")
        out[symbol] = rows
        log.info("backtest", f"{symbol} 真实 1s 样本 {len(rows)} 条: {path}")
    return out


def build_input(cfg: Config, symbols: list[str], start_ms: int, end_ms: int, log: Logger) -> dict:
    bt = cfg.backtest
    if bt is None:
        raise BacktestError("配置缺少 backtest 段（starting_balance_usdt 等）")

    candles: dict[str, list[dict]] = {}
    from concurrent.futures import ThreadPoolExecutor, as_completed

    with ThreadPoolExecutor(max_workers=max(1, len(symbols))) as ex:
        futures = {
            ex.submit(_load_symbol_range, cfg, cfg.live.account_name, s, start_ms, end_ms, log): s
            for s in symbols
        }
        for fut in as_completed(futures):
            symbol, bars = fut.result()
            candles[symbol] = bars
            if bars:
                log.info(
                    "market",
                    f"{symbol} 区间 {ts_to_str(bars[0]['ts_ms'])} -> {ts_to_str(bars[-1]['ts_ms'])} "
                    f"共 {len(bars)} 根",
                )
            else:
                log.warn("market", f"{symbol} 区间内无 K 线")

    price_samples = _load_price_samples(cfg, symbols, start_ms, end_ms, log)

    return {
        "start_ms": start_ms,
        "end_ms": end_ms,
        "starting_balance_usdt": bt.starting_balance_usdt,
        "candles": candles,
        "price_samples": price_samples,
        "instruments": _load_instruments(cfg, symbols),
        "params": cfg.strategy_set(symbols),
        "maker_fee": bt.maker_fee,
        "taker_fee": bt.taker_fee,
        "slippage_pct": bt.slippage_pct,
        "pos_mode": bt.pos_mode,
    }


def _load_instruments(cfg: Config, symbols: list[str]) -> dict[str, dict]:
    """合约规格：缺任一即 fail closed（Rust 侧无法计算张数）。"""
    from bigbi.data.instruments import InstrumentError, load_instruments

    try:
        insts = load_instruments(symbols, cfg.live.proxy, demo=cfg.live.demo)
    except InstrumentError as e:
        raise BacktestError(f"合约规格不可用: {e}") from e
    tiers = _load_mmr_tiers(cfg, symbols, insts)
    return {
        sym: {
            "ct_val": float(inst.ct_val),
            "lot_sz": float(inst.lot_sz),
            "min_sz": float(inst.min_sz),
            "tick_sz": float(inst.tick_sz),
            "max_lever": float(inst.max_lever),
            "mmr_tiers": tiers.get(sym, []),
        }
        for sym, inst in insts.items()
    }


def _load_mmr_tiers(cfg: Config, symbols: list[str], insts: dict) -> dict[str, list[dict]]:
    """BTP1 需要的仓位档位：取不到即回测失败（fail closed，绝不猜默认 MMR）。"""
    from decimal import Decimal

    from bigbi.okx_rest import fetch_position_tiers

    out: dict[str, list[dict]] = {}
    for symbol in symbols:
        group = cfg.group_of(symbol)
        if group is None or group.btp1 is None or not group.btp1.enabled:
            continue
        inst = insts.get(symbol)
        if inst is None:
            continue
        try:
            rows = fetch_position_tiers(
                symbol,
                cfg.live.margin_mode,
                cfg.live.proxy,
                demo=cfg.live.demo,
            )
        except Exception as e:  # noqa: BLE001 - 档位不可用即失败
            raise BacktestError(f"{symbol} 仓位档位不可用: {e}") from e
        tiers: list[dict] = []
        for row in rows:
            try:
                max_sz = Decimal(str(row["maxSz"]))
                mmr = float(row["mmr"])
                max_lever = float(row["maxLever"])
            except (KeyError, TypeError, ValueError):
                continue
            if not max_sz.is_finite() or max_sz <= 0:
                continue
            if not (mmr >= 0.0 and max_lever >= 1.0):
                continue
            tiers.append(
                {
                    "max_base": float(max_sz * inst.ct_val),
                    "mmr": mmr,
                    "max_lever": max_lever,
                }
            )
        if not tiers:
            raise BacktestError(f"{symbol} 仓位档位为空")
        tiers.sort(key=lambda t: t["max_base"])
        out[symbol] = tiers
    return out


def run(
    cfg: Config,
    symbols: list[str],
    start_ms: int,
    end_ms: int,
    log: Logger,
    *,
    with_context: bool = False,
    source_stats: dict | None = None,
):
    """跑回测。`with_context=True` 时额外返回输入数据（K 线等），供可视化报告使用。

    `source_stats` 为空/None 时读启动统计缓存，保证回测与实盘的信号增幅口径一致；
    统计脚本自己回放时须显式传入 `{}`，避免用上一轮统计影响本轮。
    """
    try:
        from bigbi import bigbi_rust
    except ImportError as e:
        raise BacktestError(f"Rust 扩展未构建，请先执行 maturin develop: {e}") from e

    payload = build_input(cfg, symbols, start_ms, end_ms, log)
    if source_stats is None:
        from bigbi.signal_stats import load_cached

        source_stats = load_cached(log)
    payload["source_stats"] = source_stats
    log.info(
        "backtest",
        f"调用 Rust 引擎: {ts_to_str(start_ms)} -> {ts_to_str(end_ms)} symbols={symbols}",
    )
    try:
        out = json.loads(bigbi_rust.run_backtest(json.dumps(payload)))
    except Exception as e:
        raise BacktestError(f"Rust 回测引擎失败: {e}") from e
    if with_context:
        return out, payload
    return out


_SPARK = "▁▂▃▄▅▆▇█"


def _sparkline(values: list[float], width: int = 60) -> str:
    """把权益序列压成一行 Unicode 块状曲线（控制台可读，不依赖图形终端）。"""
    if len(values) < 2:
        return ""
    stride = max(1, len(values) // width)
    sample = values[::stride][:width]
    lo, hi = min(sample), max(sample)
    if hi <= lo:
        return _SPARK[0] * len(sample)
    span = hi - lo
    return "".join(_SPARK[min(7, int((v - lo) / span * 7))] for v in sample)


def _top_reasons(counts: dict[str, int], n: int = 5) -> list[tuple[str, int]]:
    totals: dict[str, int] = {}
    for key, value in counts.items():
        parts = key.split("|", 2)
        reason = parts[2] if len(parts) == 3 else key
        totals[reason] = totals.get(reason, 0) + int(value)
    return sorted(totals.items(), key=lambda kv: (-kv[1], kv[0]))[:n]


def render_report(out: dict) -> list[str]:
    """控制台文本报表（展示层，不影响引擎结果）。"""
    lines = [
        "=" * 64,
        f"回测区间: {ts_to_str(out['start_ms'])} -> {ts_to_str(out['end_ms'])}",
        f"初始权益: {out['starting_balance_usdt']:.2f} USDT -> 期末: {out['final_equity']:.2f} USDT",
        f"净盈亏:   {out['net_pnl']:+.2f} USDT ({out['return_pct']:+.2f}%)",
        f"  已实现: {out['realized_pnl']:+.2f}  未实现: {out['unrealized_pnl']:+.2f}  "
        f"手续费: {out['fees_paid']:.2f}",
        f"最大回撤: {out['max_drawdown_pct']:.2f}%",
        f"秒级样本模式: {out.get('entry_fast_mode', 'unknown')}",
        f"行情行数: {out['ticks']}  成交: {out['fill_count']} 笔"
        f"（开 {out['open_fills']} / 平 {out['close_fills']}）",
        f"强平: {out['liquidation_count']} 次",
    ]
    curve = out.get("equity_curve") or []
    if len(curve) >= 2:
        lines.append(f"权益曲线: {_sparkline([eq for _, eq in curve])}")
    reasons = _top_reasons(out.get("decision_counts") or {})
    if reasons:
        lines.append(
            "决策原因 Top: " + "  ".join(f"{reason_label(r)}={c}" for r, c in reasons)
        )
    if out["open_positions"]:
        lines.append("期末持仓:")
        for pos in out["open_positions"]:
            lines.append(
                f"  {pos['symbol']} {pos['side']} size={pos['size']} avg={pos['entry_price']}"
            )
    if out["open_orders"]:
        lines.append(f"期末挂单: {len(out['open_orders'])} 笔")
    lines.extend(_render_leverage_and_liq(out))
    lines.append("引擎：Rust 决策 + 撮合；整点区间突破，止盈/止损按保证金收益率。")
    lines.append("=" * 64)
    return lines


def _render_leverage_and_liq(out: dict) -> list[str]:
    """爆仓与杠杆分层统计（由 fills/liquidations 在 Python 层聚合，报表属 I/O）。"""
    lines: list[str] = []
    liqs = out.get("liquidations") or []
    if liqs:
        lines.append(
            f"强平爆仓: {len(liqs)} 次（累计亏损保证金 {sum(l['margin_lost'] for l in liqs):.2f} USDT）"
        )
        for l in liqs[-3:]:
            lines.append(
                f"  {ts_to_str(l['ts_ms'])} {l['symbol']} {l['side']} "
                f"lev={l['leverage']:.1f}x @ {l['price']:.4f} 亏 {l['margin_lost']:.2f}"
            )
    closes = [f for f in (out.get("fills") or []) if f.get("reduce_only")]
    if closes:
        buckets: dict[str, list[int]] = {}
        for f in closes:
            lev = float(f.get("leverage") or 1.0)
            bucket = "1~5x" if lev < 5 else "5~15x" if lev < 15 else "15x+"
            win = 1 if (float(f["pnl"]) - float(f["fee"])) > 0 else 0
            b = buckets.setdefault(bucket, [0, 0])
            b[0] += win
            b[1] += 1
        parts = []
        for name in ("1~5x", "5~15x", "15x+"):
            if name in buckets:
                w, n = buckets[name]
                parts.append(f"{name}: {w}/{n} ({w / n * 100:.0f}%)")
        if parts:
            lines.append("杠杆分层胜率: " + "  ".join(parts))
    return lines
