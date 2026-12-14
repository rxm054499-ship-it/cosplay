"""策略归属账本（StrategyPosition / slice）。

交易所只有一个净仓，成交本身没有策略标签；本模块把成交按 `clOrdId` 前缀
归到具体策略，形成「谁成交多少、谁就该离多少」的账本，供 Rust 做离场归属。

- 只做记账与对账，不做任何交易决策（决策仍在 Rust）；
- 均价 `entry` 只由该策略自己的成交写入，绝不复用净仓均价；
- `qty` 只减不增（除本策略新成交），扣到 0 即移除；
- 与净仓不一致时按 fail-closed：该 symbol 的账本清空（归属未知 = 只能减、不能加）。

文件丢失/损坏按空账本处理；重启后由后续成交重新积累。
"""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any, Callable, Iterable

# clOrdId 前缀 → 策略归属。`bigbi` 由执行层统一添加，reason 去掉分隔符后拼接。
_PREFIXES: tuple[tuple[str, str], ...] = (
    ("bigbibpt1", "btp1"),
    ("bigbibpt2", "btp2"),
    ("bigbiband", "band"),
    ("bigbiresistance", "band"),
)

# 离场类 reason 关键词（用于区分开仓/平仓成交）。
_EXIT_HINTS = ("sl", "tp", "exit", "reduce", "close", "profit", "stall", "lock")


def _position_side(row: dict[str, Any], is_close: bool) -> str:
    """成交对应的「持仓方向」：long / short。"""
    pos_side = str(row.get("posSide") or "")
    if pos_side in ("long", "short"):
        return pos_side
    side = str(row.get("side") or "")
    if is_close:
        # 平多 = sell，平空 = buy。
        return "long" if side == "sell" else "short"
    return "long" if side == "buy" else "short"


def _open_fill(row: dict[str, Any]) -> bool:
    """成交是否属于开仓：优先看 reason 里的 entry，其次看已实现盈亏。"""
    reason = str(row.get("clOrdId") or "").replace("bigbi", "", 1).lower()
    if "entry" in reason:
        return True
    if any(hint in reason for hint in _EXIT_HINTS):
        return False
    try:
        return abs(float(row.get("fillPnl") or 0.0)) <= 1e-12
    except (TypeError, ValueError):
        return True


class StrategyPositionStore:
    def __init__(self, base: Path):
        self.path = Path(base) / "strategy_positions.json"
        self.slices: list[dict[str, Any]] = []
        self._seen: set[str] = set()
        self._last_saved = ""
        self._load()

    # ------------------------------------------------------------------
    # 持久化
    # ------------------------------------------------------------------
    def _load(self) -> None:
        try:
            raw = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, ValueError, TypeError):
            self.slices = []
            return
        rows = raw.get("slices") if isinstance(raw, dict) else None
        self.slices = [dict(row) for row in (rows or []) if isinstance(row, dict)]

    def _save(self) -> None:
        payload = {
            "slices": self.slices,
            "saved_ms": int(time.time() * 1000),
        }
        encoded = json.dumps(payload, ensure_ascii=False, sort_keys=True)
        if encoded == self._last_saved:
            return
        try:
            self.path.parent.mkdir(parents=True, exist_ok=True)
            tmp = self.path.with_suffix(".json.tmp")
            tmp.write_text(encoded, encoding="utf-8")
            tmp.replace(self.path)
            self._last_saved = encoded
        except OSError:
            # 落盘失败不阻断交易；重启后按空账本 fail-closed。
            return

    # ------------------------------------------------------------------
    # 记账
    # ------------------------------------------------------------------
    @staticmethod
    def strategy_of(row: dict[str, Any]) -> str | None:
        cl_ord_id = str(row.get("clOrdId") or "")
        # 总阀门出场：reason = exit_<tag>_<strategy> → clOrdId = bigbiexit<tag><strategy>。
        if cl_ord_id.startswith("bigbiexit"):
            tail = cl_ord_id[len("bigbiexit") :]
            for name in ("btp2", "btp1", "band"):
                if tail.endswith(name):
                    return name
            return None
        for prefix, name in _PREFIXES:
            if cl_ord_id.startswith(prefix):
                return name
        return None

    def ingest_fills(
        self,
        rows: Iterable[dict[str, Any]],
        ct_val: Callable[[str], float],
    ) -> None:
        """把一批成交并入账本；重复成交按 fillId 去重。"""
        changed = False
        for row in rows:
            strategy = self.strategy_of(row)
            if strategy is None:
                continue
            symbol = str(row.get("instId") or "")
            if not symbol:
                continue
            fill_id = str(row.get("fillId") or "")
            if not fill_id:
                fill_id = "|".join(
                    str(row.get(key) or "")
                    for key in ("instId", "fillTime", "fillPx", "fillSz", "clOrdId")
                )
            if fill_id in self._seen:
                continue
            self._seen.add(fill_id)
            try:
                contracts = float(row.get("fillSz") or 0.0)
                price = float(row.get("fillPx") or 0.0)
            except (TypeError, ValueError):
                continue
            qty = contracts * ct_val(symbol)
            if qty <= 0.0 or price <= 0.0:
                continue
            is_open = _open_fill(row)
            side = _position_side(row, not is_open)
            if self._apply(strategy, symbol, side, price, qty, is_open, int(row.get("fillTime") or 0)):
                changed = True
        if changed:
            self._save()

    def _apply(
        self,
        strategy: str,
        symbol: str,
        side: str,
        price: float,
        qty: float,
        is_open: bool,
        ts_ms: int,
    ) -> bool:
        slice_row = self._find(strategy, symbol, side)
        if is_open:
            if slice_row is None:
                self.slices.append(
                    {
                        "strategy": strategy,
                        "symbol": symbol,
                        "side": side,
                        "qty": qty,
                        "entry": price,
                        "opened_ms": ts_ms,
                        "stop": None,
                        "target": None,
                        "realized_qty": 0.0,
                        "stage": 0,
                        "peak_r": 0.0,
                        "guard_hold_ms": 0,
                    }
                )
                return True
            total = float(slice_row["qty"]) + qty
            slice_row["entry"] = (
                float(slice_row["entry"]) * float(slice_row["qty"]) + price * qty
            ) / max(total, 1e-12)
            slice_row["qty"] = total
            slice_row["opened_ms"] = min(int(slice_row.get("opened_ms") or ts_ms), ts_ms)
            return True

        if slice_row is None:
            # 归属未知的平仓：账本不动（后续 reconcile 会把该 symbol 清成未知）。
            return False
        owned = min(qty, float(slice_row["qty"]))
        slice_row["qty"] = float(slice_row["qty"]) - owned
        slice_row["realized_qty"] = float(slice_row.get("realized_qty") or 0.0) + owned
        if float(slice_row["qty"]) <= 1e-12:
            self.slices.remove(slice_row)
        return True

    def _find(self, strategy: str, symbol: str, side: str) -> dict[str, Any] | None:
        for row in self.slices:
            if (
                row.get("strategy") == strategy
                and row.get("symbol") == symbol
                and row.get("side") == side
            ):
                return row
        return None

    # ------------------------------------------------------------------
    # 对账
    # ------------------------------------------------------------------
    def reconcile(self, positions: Iterable[dict[str, Any]]) -> list[str]:
        """校验 Σslice == 净仓；不一致的 symbol 清空账本并返回告警列表。"""
        net: dict[tuple[str, str], float] = {}
        for row in positions:
            symbol = str(row.get("symbol") or "")
            side = str(row.get("side") or "")
            try:
                size = float(row.get("size") or 0.0)
            except (TypeError, ValueError):
                size = 0.0
            if symbol and side in ("long", "short"):
                net[(symbol, side)] = net.get((symbol, side), 0.0) + size

        owned: dict[tuple[str, str], float] = {}
        for row in self.slices:
            key = (str(row.get("symbol") or ""), str(row.get("side") or ""))
            owned[key] = owned.get(key, 0.0) + float(row.get("qty") or 0.0)

        warnings: list[str] = []
        bad: set[tuple[str, str]] = set()
        for key in set(net) | set(owned):
            expected = net.get(key, 0.0)
            got = owned.get(key, 0.0)
            if abs(expected - got) > max(1e-9, 1e-6 * max(abs(expected), abs(got))):
                warnings.append(
                    f"{key[0]} {key[1]} 净仓={expected:.8f} 账本={got:.8f}"
                )
                bad.add(key)
        if bad:
            # fail-closed：归属不可信时清空该 symbol 的账本，只保留净仓事实。
            symbols = {symbol for symbol, _ in bad}
            self.slices = [
                row for row in self.slices if str(row.get("symbol") or "") not in symbols
            ]
            self._save()
        return warnings

    def snapshot(self) -> list[dict[str, Any]]:
        """Rust `StrategyPosition` 字段口径。"""
        return [
            {
                "strategy": str(row.get("strategy") or ""),
                "symbol": str(row.get("symbol") or ""),
                "side": str(row.get("side") or "long"),
                "qty": float(row.get("qty") or 0.0),
                "entry": float(row.get("entry") or 0.0),
                "opened_ms": int(row.get("opened_ms") or 0),
                "stop": row.get("stop"),
                "target": row.get("target"),
                "realized_qty": float(row.get("realized_qty") or 0.0),
                "stage": int(row.get("stage") or 0),
                "peak_r": float(row.get("peak_r") or 0.0),
                "guard_hold_ms": int(row.get("guard_hold_ms") or 0),
            }
            for row in self.slices
            if float(row.get("qty") or 0.0) > 0.0
        ]
