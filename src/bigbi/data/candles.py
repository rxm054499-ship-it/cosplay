"""1m K 线本地缓存与聚合工具。

缓存按账户名隔离（`caches/<account>/<symbol>-1m.csv`）。
缓存只是性能优化：丢失可重建，不得改变决策意图（AGENTS.md §3）。
"""

from __future__ import annotations

import csv
import datetime
import time
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[3]
MAX_CACHED_BARS = 7200

_FIELDS = ["ts_ms", "open", "high", "low", "close", "volume"]


def cache_dir(account_name: str) -> Path:
    path = _REPO_ROOT / "caches" / account_name
    path.mkdir(parents=True, exist_ok=True)
    return path


def cache_path(account_name: str, symbol: str) -> Path:
    return cache_dir(account_name) / f"{symbol}-1m.csv"


def load_cache(account_name: str, symbol: str) -> list[dict]:
    path = cache_path(account_name, symbol)
    if not path.exists():
        return []
    bars: list[dict] = []
    with path.open("r", encoding="utf-8", newline="") as f:
        for row in csv.DictReader(f):
            bars.append(
                {
                    "ts_ms": int(row["ts_ms"]),
                    "open": float(row["open"]),
                    "high": float(row["high"]),
                    "low": float(row["low"]),
                    "close": float(row["close"]),
                    "volume": float(row["volume"]),
                }
            )
    return bars


def save_cache(account_name: str, symbol: str, bars: list[dict]) -> None:
    path = cache_path(account_name, symbol)
    kept = bars[-MAX_CACHED_BARS:]
    with path.open("w", encoding="utf-8", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=_FIELDS)
        writer.writeheader()
        for bar in kept:
            writer.writerow({k: bar[k] for k in _FIELDS})


def merge(old: list[dict], new: list[dict]) -> list[dict]:
    """按 ts 去重合并，返回时间升序。新数据覆盖旧数据。"""
    merged: dict[int, dict] = {b["ts_ms"]: b for b in old}
    for b in new:
        merged[b["ts_ms"]] = b
    return [merged[ts] for ts in sorted(merged)]


def first_3m_bar(bars: list[dict]) -> dict | None:
    """把最早的三根连续 1m K 线聚合成最前面那根 3m K 线（用于日志对照）。"""
    if len(bars) < 3:
        return None
    head = bars[:3]
    if head[1]["ts_ms"] - head[0]["ts_ms"] != 60_000 or head[2]["ts_ms"] - head[1]["ts_ms"] != 60_000:
        return None
    return {
        "ts_ms": head[0]["ts_ms"],
        "open": head[0]["open"],
        "high": max(b["high"] for b in head),
        "low": min(b["low"] for b in head),
        "close": head[2]["close"],
        "volume": sum(b["volume"] for b in head),
    }


def ts_to_str(ts_ms: int) -> str:
    return datetime.datetime.fromtimestamp(ts_ms / 1000).strftime("%Y-%m-%d %H:%M")


def _gap_limit(gap_ms: int) -> int:
    """缓存尾部缺口对应的补拉根数（OKX market/candles 单次上限 300）。"""
    return min(300, int(gap_ms // 60_000) + 5)


def get_bars(live, symbol: str, needed: int, log) -> list[dict]:
    """本地缓存优先；不足或过期才访问 OKX（show 与 live 共用）。"""
    from bigbi.okx_rest import fetch_candles, fetch_recent

    cache_name = live.account_name
    cached = load_cache(cache_name, symbol)
    now_ms = int(time.time() * 1000)
    if cached and len(cached) >= needed:
        gap_ms = now_ms - cached[-1]["ts_ms"]
        # 缓存够长时只补缺口（旧版本一律重拉 4320 根，每 symbol 约 20s）
        limit = 30 if gap_ms <= 15 * 60 * 1000 else _gap_limit(gap_ms)
        recent = fetch_recent(symbol, limit, live.proxy)
        if recent and recent[0]["ts_ms"] <= cached[-1]["ts_ms"] + 60_000:
            merged = merge(cached, recent)
            save_cache(cache_name, symbol, merged)
            if gap_ms <= 15 * 60 * 1000:
                log.info("market", f"{symbol} 本地缓存命中 {len(merged)} 根（仅补拉最近 30 根）")
            else:
                log.info(
                    "market",
                    f"{symbol} 本地缓存增量补齐 {len(recent)} 根（合并后 {len(merged)} 根）",
                )
            return merged[-needed:]
        # 缺口超过单次上限或与缓存不连续：退回全量拉取
    fetched = fetch_candles(symbol, needed, live.proxy)
    merged = merge(cached, fetched)
    save_cache(cache_name, symbol, merged)
    log.info("market", f"{symbol} 从 OKX 拉取 {len(fetched)} 根，合并后 {len(merged)} 根")
    return merged[-needed:]

