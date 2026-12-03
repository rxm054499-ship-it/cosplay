"""range_watch 数据 I/O：合约池、全量 tickers、1H K 线（带磁盘缓存）、流动性过滤。

只做 I/O，不做任何决策（AGENTS.md §1：网络 I/O 不得进入决策层）。
"""

from __future__ import annotations

import asyncio
import csv
import time
from pathlib import Path

import aiohttp

from bigbi.okx_rest import _get_json, _proxy_parts, _row_to_bar, OkxApiError  # 同包复用

_REPO = Path(__file__).resolve().parents[3]
CACHE_DIR = _REPO / "caches" / "range_watch"
_FIELDS = ["ts_ms", "open", "high", "low", "close", "volume"]

# 稳定币 / 锚定币作为 base 时排除（它们不会有"拉升横盘"语义）
_STABLE_BASES = {
    "USDT", "USDC", "BUSD", "DAI", "FRAX", "TUSD", "USDP", "EURT", "USDD", "FDUSD",
    "PYUSD", "USDE", "MXNT", "BGBP", "EURI",
}


def _make_session(proxy: str):
    connector, proxy_param = _proxy_parts(proxy)
    return (
        aiohttp.ClientSession(
            connector=connector, timeout=aiohttp.ClientTimeout(total=30)
        ),
        proxy_param,
    )


# ---------------------------------------------------------------- 合约池 / tickers

def fetch_swap_instruments(proxy: str, demo: bool = False) -> list[dict]:
    from bigbi.okx_rest import fetch_instruments

    return fetch_instruments("SWAP", proxy, demo=demo)


def fetch_all_tickers(proxy: str, demo: bool = False) -> dict[str, dict]:
    async def _go():
        session, pp = _make_session(proxy)
        headers = {"x-simulated-trading": "1"} if demo else None
        try:
            return await _get_json(
                session, "/api/v5/market/tickers", {"instType": "SWAP"}, pp, headers=headers
            )
        finally:
            await session.close()

    rows = asyncio.run(_go())
    return {r["instId"]: r for r in rows if r.get("instId")}


# ---------------------------------------------------------------- 1H K 线（带缓存）

def _load_cache(path: Path) -> list[dict]:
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


def _save_cache(path: Path, bars: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with path.open("w", encoding="utf-8", newline="") as f:
        w = csv.DictWriter(f, fieldnames=_FIELDS)
        w.writeheader()
        for b in bars:
            w.writerow({k: b[k] for k in _FIELDS})


async def _fetch_1h_async(symbol: str, proxy: str, limit: int) -> list[dict]:
    session, pp = _make_session(proxy)
    try:
        rows = await _get_json(
            session,
            "/api/v5/market/candles",
            {"instId": symbol, "bar": "1H", "limit": str(min(limit, 300))},
            pp,
        )
    finally:
        await session.close()
    bars = []
    for r in rows:
        b = _row_to_bar(r)
        if b is not None:
            bars.append(b)
    bars.sort(key=lambda b: b["ts_ms"])
    return bars[-limit:]


def fetch_1h(
    symbol: str, proxy: str, limit: int = 100, use_cache: bool = True
) -> list[dict]:
    """拉取最近 limit 根已收盘 1H K 线（时间升序）。缓存 2 小时内有效。"""
    now_ms = int(time.time() * 1000)
    path = CACHE_DIR / f"{symbol}-1h.csv"
    if use_cache and path.exists():
        cached = _load_cache(path)
        if cached and len(cached) >= limit:
            gap = now_ms - cached[-1]["ts_ms"]
            if gap < 2 * 3600 * 1000:
                return cached[-limit:]
    bars = asyncio.run(_fetch_1h_async(symbol, proxy, limit))
    if use_cache:
        _save_cache(path, bars)
    return bars


async def _fetch_1h_many_async(
    symbols: list[str], proxy: str, limit: int, concurrency: int
) -> tuple[dict[str, list[dict]], list[str]]:
    sem = asyncio.Semaphore(concurrency)

    async def one(sym: str):
        async with sem:
            try:
                bars = await _fetch_1h_async(sym, proxy, limit)
            except (OkxApiError, aiohttp.ClientError, asyncio.TimeoutError) as e:
                return sym, [], str(e)
            await asyncio.sleep(0.08)  # 限速，避免触发 OKX 频控
            return sym, bars, None

    results = await asyncio.gather(*(one(s) for s in symbols))
    out: dict[str, list[dict]] = {}
    errors: list[str] = []
    for sym, bars, err in results:
        if err:
            errors.append(f"{sym}: {err}")
        else:
            out[sym] = bars
    return out, errors


def fetch_1h_many(
    symbols: list[str], proxy: str, limit: int = 100, concurrency: int = 5
) -> tuple[dict[str, list[dict]], list[str]]:
    """并发拉取多个币种的 1H K 线。返回 (bars_map, errors)；部分失败不打死整轮。"""
    return asyncio.run(_fetch_1h_many_async(symbols, proxy, limit, concurrency))


# ---------------------------------------------------------------- 流动性过滤

def _base_of(inst_id: str) -> str:
    return inst_id.split("-", 1)[0]


def liquidity_filter(
    insts: list[dict], tickers: dict[str, dict], params, now_ms: int
) -> list[dict]:
    """返回通过流动性过滤的候选：[{inst_id, lever, last, spread_pct, vol24h}]。"""
    out: list[dict] = []
    for r in insts:
        inst_id = r.get("instId")
        if not inst_id:
            continue
        if r.get("settleCcy") != "USDT" or r.get("ctType") != "linear" or r.get("state") != "live":
            continue
        if _base_of(inst_id) in _STABLE_BASES:
            continue
        try:
            list_time = int(r.get("listTime") or 0)
        except (TypeError, ValueError):
            list_time = 0
        if list_time and now_ms - list_time < params.min_listing_days * 86400 * 1000:
            continue
        t = tickers.get(inst_id)
        if not t:
            continue
        try:
            last = float(t.get("last") or 0)
            bid = float(t.get("bidPx") or 0)
            ask = float(t.get("askPx") or 0)
            lever = float(r.get("lever") or 0)
            ct_val = float(r.get("ctVal") or 0)
            # OKX 的 volCcy24h 对部分币种返回异常小（实为张数），
            # USDT 成交额用 张数 × ctVal × 现价 估算，与 volCcy24h 取较大值更稳健。
            vol24_cnt = float(t.get("vol24h") or 0)
            vol24 = max(float(t.get("volCcy24h") or 0), vol24_cnt * ct_val * last)
        except (TypeError, ValueError):
            continue
        if last <= 0 or bid <= 0 or ask <= 0 or ct_val <= 0:
            continue
        spread = (ask - bid) / last * 100.0
        if spread > params.max_spread_pct:
            continue
        if vol24 < params.min_quote_volume_24h:
            continue
        out.append(
            {
                "inst_id": inst_id,
                "lever": lever,
                "last": last,
                "spread_pct": spread,
                "vol24h": vol24,
            }
        )
    return out
