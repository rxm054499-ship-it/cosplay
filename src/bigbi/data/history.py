"""回测专用：日期区间 1m K 线拉取与长缓存。

与 `data/candles.py` 的区别：回测窗口远超 7200 根，本模块缓存不截断；
缓存只是性能优化，丢失可重建（AGENTS.md §3）。缺行情即报错（fail closed，§4）。
"""

from __future__ import annotations

import asyncio
import csv
import threading
import time
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[3]
_FIELDS = ["ts_ms", "open", "high", "low", "close", "volume"]
_PAGE_LIMIT = "100"
# OKX market/history-candles 单 URL 每秒 5 次；留安全余量
_RATE_LIMIT_S = 0.35        # 币内翻页间隔（asyncio.sleep，同一币内生效）
_REQUEST_MIN_INTERVAL = 0.25  # 全局请求最小间隔（秒）——线程安全，跨币生效
# 缓存命中率低于该比例时重拉整段（防止合并缓存内部存在空洞）
_COVER_MIN_RATIO = 0.9


class _GlobalRateLimiter:
    """线程安全的全局节流器：所有 OKX 请求至少间隔 min_interval。"""

    def __init__(self, min_interval: float = _REQUEST_MIN_INTERVAL):
        self._min_interval = min_interval
        self._lock = threading.Lock()
        self._last: float = 0.0

    def acquire(self) -> None:
        """阻塞直到距上次调用 >= min_interval。"""
        with self._lock:
            now = time.monotonic()
            wait = self._last + self._min_interval - now
            if wait > 0:
                time.sleep(wait)
            self._last = time.monotonic()


_global_limiter = _GlobalRateLimiter()


async def _okx_throttle() -> None:
    """线程安全节流：让当前线程（asyncio.run 所在）阻塞到 OKX 请求放行时刻。"""
    await asyncio.to_thread(_global_limiter.acquire)


class HistoryError(Exception):
    pass


def _cache_dir(account_name: str) -> Path:
    path = _REPO_ROOT / "caches" / "backtest" / account_name
    path.mkdir(parents=True, exist_ok=True)
    return path


def _cache_path(account_name: str, symbol: str) -> Path:
    return _cache_dir(account_name) / f"{symbol}-1m.csv"


def _load_cache(account_name: str, symbol: str) -> list[dict]:
    path = _cache_path(account_name, symbol)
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


def _save_cache(account_name: str, symbol: str, bars: list[dict]) -> None:
    path = _cache_path(account_name, symbol)
    with path.open("w", encoding="utf-8", newline="") as f:
        writer = csv.DictWriter(f, fieldnames=_FIELDS)
        writer.writeheader()
        for bar in bars:
            writer.writerow({k: bar[k] for k in _FIELDS})


def _slice(bars: list[dict], start_ms: int, end_ms: int) -> list[dict]:
    return [b for b in bars if start_ms <= b["ts_ms"] <= end_ms]


def _covers(bars: list[dict], start_ms: int, end_ms: int) -> bool:
    """缓存是否覆盖 [start_ms, end_ms]：边界到位且内部无大段空洞。"""
    part = _slice(bars, start_ms, end_ms)
    if not part:
        return False
    if part[0]["ts_ms"] > start_ms + 5 * 60_000:
        return False
    if part[-1]["ts_ms"] < end_ms - 5 * 60_000:
        return False
    expected = (end_ms - start_ms) // 60_000 + 1
    return len(part) >= expected * _COVER_MIN_RATIO


async def _fetch_range_async(symbol: str, start_ms: int, end_ms: int, proxy: str) -> list[dict]:
    """history-candles 向前翻页拉全 [start_ms, end_ms]；最近段用 market/candles 补齐。

    通过全局线程安全节流器限制所有 OKX 请求最小间隔，避免多线程并发时触发 429。
    """
    import aiohttp

    from bigbi.okx_rest import _get_json, _proxy_parts, _row_to_bar

    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=30)
    collected: dict[int, dict] = {}

    def absorb(rows: list) -> int:
        before = len(collected)
        for row in rows:
            bar = _row_to_bar(row)
            if bar is not None and start_ms <= bar["ts_ms"] <= end_ms:
                collected[bar["ts_ms"]] = bar
        return len(collected) - before

    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        # 最近若干根 history-candles 可能未归档，先用 market/candles 兜底
        await _okx_throttle()
        rows = await _get_json(
            session,
            "/api/v5/market/candles",
            {"instId": symbol, "bar": "1m", "limit": "300"},
            proxy_param,
        )
        absorb(rows)

        cursor = end_ms + 60_000  # after 语义：返回 ts < cursor 的记录
        while True:
            oldest_known = min(collected) if collected else cursor
            if oldest_known <= start_ms:
                break
            await _okx_throttle()
            rows = await _get_json(
                session,
                "/api/v5/market/history-candles",
                {
                    "instId": symbol,
                    "bar": "1m",
                    "after": str(min(cursor, oldest_known)),
                    "limit": _PAGE_LIMIT,
                },
                proxy_param,
            )
            if not rows:
                break
            page_oldest = min(int(r[0]) for r in rows)
            if absorb(rows) == 0 and page_oldest >= oldest_known:
                break  # 翻不动了，防止死循环
            cursor = page_oldest
            await asyncio.sleep(_RATE_LIMIT_S)

    return [collected[ts] for ts in sorted(collected)]


def fetch_range(symbol: str, start_ms: int, end_ms: int, proxy: str) -> list[dict]:
    """同步入口：拉取 [start_ms, end_ms] 的已收盘 1m K 线（升序）。"""
    return asyncio.run(_fetch_range_async(symbol, start_ms, end_ms, proxy))


def get_range(
    account_name: str, symbol: str, start_ms: int, end_ms: int, proxy: str, log
) -> list[dict]:
    """缓存优先；不覆盖才访问 OKX。返回 [start_ms, end_ms] 升序 K 线。"""
    cached = _load_cache(account_name, symbol)
    if _covers(cached, start_ms, end_ms):
        part = _slice(cached, start_ms, end_ms)
        log.info("market", f"{symbol} 回测缓存命中 {len(part)} 根")
        return part

    fetched = fetch_range(symbol, start_ms, end_ms, proxy)
    if not fetched:
        raise HistoryError(f"{symbol} 区间内拉不到 K 线: {start_ms}..{end_ms}")
    merged: dict[int, dict] = {b["ts_ms"]: b for b in cached}
    for b in fetched:
        merged[b["ts_ms"]] = b
    all_bars = [merged[ts] for ts in sorted(merged)]
    _save_cache(account_name, symbol, all_bars)
    log.info(
        "market",
        f"{symbol} 从 OKX 拉取 {len(fetched)} 根（缓存合并后 {len(all_bars)} 根）",
    )
    return _slice(all_bars, start_ms, end_ms)
