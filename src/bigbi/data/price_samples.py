"""真实成交价的 1 秒聚合与缓存；缺秒不插值、不用旧价格填充。"""

from __future__ import annotations

import csv
import math
import threading
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[3]
_FIELDS = ["ts_ms", "price"]


def cache_path(account_name: str, symbol: str) -> Path:
    return _REPO_ROOT / "caches" / account_name / f"{symbol}-1s.csv"


def read_samples(path: Path, *, start_ms: int | None = None, end_ms: int | None = None) -> list[dict]:
    """读取真实 1 秒价格文件；坏行直接报错，不静默修复交易输入。"""
    if not path.exists():
        raise FileNotFoundError(f"秒级成交数据不存在: {path}")
    rows: list[dict] = []
    with path.open("r", encoding="utf-8", newline="") as f:
        for line_no, row in enumerate(csv.DictReader(f), start=2):
            try:
                ts_ms = int(row["ts_ms"])
                price = float(row["price"])
            except (KeyError, TypeError, ValueError) as e:
                raise ValueError(f"{path}:{line_no} 秒级价格行非法: {row}") from e
            if ts_ms % 1000 != 0 or not math.isfinite(price) or price <= 0:
                raise ValueError(f"{path}:{line_no} 必须是整秒时间戳与正数价格")
            if start_ms is not None and ts_ms < start_ms:
                continue
            if end_ms is not None and ts_ms > end_ms:
                continue
            rows.append({"ts_ms": ts_ms, "price": price})
    if any(b["ts_ms"] <= a["ts_ms"] for a, b in zip(rows, rows[1:])):
        raise ValueError(f"{path} 时间戳必须严格递增且不得重复")
    return rows


class SecondPriceStore:
    """线程安全的短窗口成交聚合；同一秒多笔成交保留最后到达的一笔。"""

    def __init__(self, account_name: str, symbols: list[str], *, keep: int = 5400):
        """keep 默认 5400 秒（约 90 分钟）：保证当前整点周期内（突破可能发生在
        锚点 +34min）仍能回查到秒级成交，用于把「上次突破」精确到秒。"""
        self.account_name = account_name
        self.keep = keep
        self._lock = threading.Lock()
        self._rows: dict[str, dict[int, float]] = {s: {} for s in symbols}
        self._dirty: set[str] = set()
        for symbol in symbols:
            path = cache_path(account_name, symbol)
            if not path.exists():
                continue
            for row in read_samples(path):
                self._rows[symbol][row["ts_ms"]] = row["price"]
            self._prune(symbol)

    def _prune(self, symbol: str) -> None:
        rows = self._rows[symbol]
        if len(rows) > self.keep:
            for ts_ms in sorted(rows)[:-self.keep]:
                del rows[ts_ms]

    def on_trade(self, symbol: str, price: float, ts_ms: int) -> None:
        if symbol not in self._rows or not math.isfinite(price) or price <= 0 or ts_ms <= 0:
            return
        bucket_ms = ts_ms // 1000 * 1000
        with self._lock:
            self._rows[symbol][bucket_ms] = float(price)
            self._prune(symbol)
            self._dirty.add(symbol)

    def snapshot(self) -> dict[str, list[dict]]:
        with self._lock:
            return {
                symbol: [
                    {"ts_ms": ts_ms, "price": rows[ts_ms]} for ts_ms in sorted(rows)
                ]
                for symbol, rows in self._rows.items()
            }

    def tickers(self) -> dict[str, dict]:
        with self._lock:
            return {
                symbol: {"last": rows[max(rows)], "ts_ms": max(rows)}
                for symbol, rows in self._rows.items()
                if rows
            }

    def flush(self) -> None:
        with self._lock:
            dirty = list(self._dirty)
            self._dirty.clear()
            payload = {
                symbol: [(ts, self._rows[symbol][ts]) for ts in sorted(self._rows[symbol])]
                for symbol in dirty
            }
        for symbol, rows in payload.items():
            path = cache_path(self.account_name, symbol)
            path.parent.mkdir(parents=True, exist_ok=True)
            tmp = path.with_suffix(path.suffix + ".tmp")
            with tmp.open("w", encoding="utf-8", newline="") as f:
                writer = csv.DictWriter(f, fieldnames=_FIELDS)
                writer.writeheader()
                for ts_ms, price in rows:
                    writer.writerow({"ts_ms": ts_ms, "price": price})
            tmp.replace(path)
