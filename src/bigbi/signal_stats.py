"""信号胜率统计（S5）：启动时回放历史行情，统计各信号源的胜率与盈亏比。

Python 只做取数 / 调 Rust 回测 / 汇总（编排与 I/O）；信号何时触发、如何离场
全部由 Rust 回测引擎产生，绝不在 Python 复刻策略逻辑（AGENTS.md §1/§2）。

结果写入 `logs/<account>/signal_stats.json` 缓存（默认 24 小时），
样本不足（< MIN_SAMPLES）的源不写入统计 —— Rust 侧据此不增幅，绝不填默认胜率。
"""

from __future__ import annotations

import json
import time
from pathlib import Path

from bigbi.log import Logger

LOOKBACK_DAYS = 0.5
CACHE_TTL_S = 24 * 3600
MIN_SAMPLES = 20
_CACHE_NAME = "signal_stats.json"

# {source: (win_rate, payoff_ratio, samples)}
Stats = dict[str, list[float]]


def _source_of(reason: str) -> str | None:
    """按 reason 前缀判定信号源；总阀门离场 `exit_<tag>_<strategy>` 看最后一段。"""
    key = reason.strip().lower()
    if key.startswith("exit_"):
        key = key.rsplit("_", 1)[-1]
    if key.startswith("btp1"):
        return "btp1"
    if key.startswith("btp2"):
        return "btp2"
    if key.startswith("band") or key.startswith("resistance"):
        return "band"
    return None


def summarize(fills: list[dict]) -> Stats:
    """平仓成交 → 每源胜率 / 盈亏比 / 样本数（净盈亏 = pnl − fee）。"""
    buckets: dict[str, dict[str, float]] = {}
    for fill in fills:
        if not fill.get("reduce_only"):
            continue
        source = _source_of(str(fill.get("reason") or ""))
        if source is None:
            continue
        net = float(fill.get("pnl") or 0.0) - float(fill.get("fee") or 0.0)
        row = buckets.setdefault(
            source, {"wins": 0.0, "n": 0.0, "gross_win": 0.0, "gross_loss": 0.0}
        )
        row["n"] += 1.0
        if net > 0.0:
            row["wins"] += 1.0
            row["gross_win"] += net
        else:
            row["gross_loss"] += -net

    out: Stats = {}
    for source, row in buckets.items():
        n = int(row["n"])
        wins = int(row["wins"])
        losses = n - wins
        if n < MIN_SAMPLES or wins == 0 or losses == 0:
            continue
        avg_win = row["gross_win"] / wins
        avg_loss = row["gross_loss"] / losses
        if not (avg_win > 0.0 and avg_loss > 0.0):
            continue
        out[source] = [round(wins / n, 4), round(avg_win / avg_loss, 4), n]
    return out


def _cache_path(log: Logger) -> Path:
    return Path(log.base) / _CACHE_NAME


def load_cached(log: Logger) -> Stats:
    """只读缓存（回测/诊断用）；缺失或损坏时返回空统计（= 不增幅）。"""
    try:
        payload = json.loads(_cache_path(log).read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    sources = payload.get("sources") or {}
    return {
        str(key): [float(row[0]), float(row[1]), int(row[2])]
        for key, row in sources.items()
        if isinstance(row, (list, tuple)) and len(row) == 3
    }


def _read_cache(path: Path, symbols: list[str], days: int) -> Stats | None:
    if not path.exists():
        return None
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    if sorted(payload.get("symbols") or []) != sorted(symbols):
        return None
    if float(payload.get("days") or 0) != days:
        return None
    if time.time() * 1000 - int(payload.get("generated_ms") or 0) > CACHE_TTL_S * 1000:
        return None
    sources = payload.get("sources") or {}
    return {
        str(key): [float(row[0]), float(row[1]), int(row[2])]
        for key, row in sources.items()
        if isinstance(row, (list, tuple)) and len(row) == 3
    }


def _write_cache(path: Path, symbols: list[str], days: int, stats: Stats) -> None:
    payload = {
        "generated_ms": int(time.time() * 1000),
        "symbols": sorted(symbols),
        "days": days,
        "sources": stats,
    }
    try:
        path.write_text(
            json.dumps(payload, ensure_ascii=False, indent=2, sort_keys=True),
            encoding="utf-8",
        )
    except OSError:
        pass


def compute(config, symbols: list[str], log: Logger, *, days: int = LOOKBACK_DAYS) -> Stats:
    """回放最近 `days` 天 → 各信号源统计（Rust 回测产生全部成交）。"""
    from bigbi.backtest import runner
    from bigbi.config.schema import BacktestConfig

    cfg = config
    if cfg.backtest is None:
        # 缺 backtest 段时只用最小启动资金跑统计，不影响实盘参数。
        cfg = cfg.model_copy(
            update={
                "backtest": BacktestConfig(
                    start_date="", end_date="", starting_balance_usdt=1000.0
                )
            }
        )
    end_ms = int(time.time() * 1000)
    start_ms = end_ms - days * 86_400_000
    finished = time.time()
    out = runner.run(cfg, symbols, start_ms, end_ms, log, source_stats={})
    stats = summarize(out.get("fills") or [])
    log.info(
        "signal",
        f"信号胜率回放完成（{days} 天, {time.time() - finished:.1f}s）: "
        + (
            "  ".join(
                f"{key}={row[0] * 100:.1f}%/{row[1]:.2f}x n={row[2]}"
                for key, row in sorted(stats.items())
            )
            or "无达标样本"
        ),
    )
    return stats


def load_or_compute(
    config,
    symbols: list[str],
    log: Logger,
    *,
    days: int = LOOKBACK_DAYS,
    force: bool = False,
) -> Stats:
    """缓存未过期就直接用；否则回放历史行情重算并落盘。"""
    path = _cache_path(log)
    if not force:
        cached = _read_cache(path, symbols, days)
        if cached is not None:
            log.info(
                "signal",
                f"信号胜率缓存命中（{path.name}）: "
                + (
                    "  ".join(
                        f"{key}={row[0] * 100:.1f}%/{row[1]:.2f}x n={row[2]}"
                        for key, row in sorted(cached.items())
                    )
                    or "无达标样本"
                ),
            )
            return cached
    stats = compute(config, symbols, log, days=days)
    _write_cache(path, symbols, days, stats)
    return stats
