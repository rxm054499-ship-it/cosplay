"""阻力带运行态持久化。

只保存“锁仓是否用过、是否软减仓、解锁阶段、锁仓开始时间”这类生命周期状态，
不保存任何交易决策。状态文件丢失时 Rust 侧按 fail-closed 处理，不会重新锁仓。
"""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any, Iterable


class BandStateStore:
    def __init__(self, base: Path):
        self.path = Path(base) / "band_state.json"
        self.states: dict[str, dict[str, Any]] = {}
        self.flat: set[str] = set()
        self._last_saved = ""
        self._load()

    def _load(self) -> None:
        try:
            raw = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, ValueError, TypeError):
            self.states = {}
            self.flat = set()
            return
        states = raw.get("states") if isinstance(raw, dict) else None
        flat = raw.get("flat") if isinstance(raw, dict) else None
        self.states = {
            str(k): dict(v)
            for k, v in (states or {}).items()
            if isinstance(v, dict)
        }
        # 旧版状态文件没有分档字段：按 fail-closed 置满，不重放历史减仓。
        for state in self.states.values():
            state.setdefault("loss_reduce_stage_long", 3)
            state.setdefault("loss_reduce_stage_short", 3)
            state.setdefault("profit_take_stage_long", 3)
            state.setdefault("profit_take_stage_short", 3)
        self.flat = {str(s) for s in (flat or [])}

    def _fresh(self, opened_ms: int) -> dict[str, Any]:
        return {
            "cycle_id": str(opened_ms),
            "lock_used": False,
            "loss_reduce_stage_long": 0,
            "loss_reduce_stage_short": 0,
            "profit_take_stage_long": 0,
            "profit_take_stage_short": 0,
            "lock_started_ms": 0,
            "unlock_stage": 0,
        }

    @staticmethod
    def _fail_closed() -> dict[str, Any]:
        return {
            "cycle_id": "",
            "lock_used": True,
            # 状态缺失时视为三档都已减过，避免重启后重复减仓。
            "loss_reduce_stage_long": 3,
            "loss_reduce_stage_short": 3,
            "profit_take_stage_long": 3,
            "profit_take_stage_short": 3,
            "lock_started_ms": 0,
            "unlock_stage": 0,
        }

    def sync(
        self,
        positions: Iterable[dict[str, Any]],
        symbols: Iterable[str],
        now_ms: int,
    ) -> None:
        active: dict[str, dict[str, Any]] = {}
        for p in positions:
            symbol = str(p.get("symbol", ""))
            try:
                size = float(p.get("size", 0) or 0)
            except (TypeError, ValueError):
                size = 0.0
            if symbol and size > 0:
                active[symbol] = p

        changed = False
        for symbol in symbols:
            if symbol in active:
                if symbol not in self.states:
                    if symbol in self.flat:
                        opened = int(active[symbol].get("opened_ms") or now_ms)
                        self.states[symbol] = self._fresh(opened)
                    else:
                        # 启动时已有持仓但状态文件缺失：不重放减仓/锁仓。
                        self.states[symbol] = self._fail_closed()
                    changed = True
                self.flat.discard(symbol)
            else:
                if symbol in self.states:
                    self.states.pop(symbol, None)
                    changed = True
                if symbol not in self.flat:
                    self.flat.add(symbol)
                    changed = True
        if changed:
            self._save()

    def apply_events(self, events: Iterable[dict[str, Any]], now_ms: int) -> None:
        changed = False
        for event in events:
            symbol = str(event.get("symbol", ""))
            reason = str(event.get("reason", ""))
            state = self.states.get(symbol)
            if state is None:
                continue
            if reason.startswith("band_loss_reduce_t"):
                try:
                    tier = min(3, max(0, int(reason.rsplit("t", 1)[1])))
                except (IndexError, ValueError):
                    tier = 0
                side = str(event.get("side", ""))
                key = (
                    "loss_reduce_stage_long"
                    if side == "long"
                    else "loss_reduce_stage_short"
                    if side == "short"
                    else ""
                )
                if key and tier > int(state.get(key, 0)):
                    state[key] = tier
                    changed = True
            if reason.startswith("band_profit_take"):
                side = str(event.get("side", ""))
                key = (
                    "profit_take_stage_long"
                    if side == "long"
                    else "profit_take_stage_short"
                    if side == "short"
                    else ""
                )
                if key and int(state.get(key, 0)) < 1:
                    state[key] = 1
                    changed = True
            if reason.startswith("band_hedge") and not state.get("lock_used"):
                state["lock_used"] = True
                state["lock_started_ms"] = now_ms
                state["unlock_stage"] = 0
                changed = True
            if reason.startswith("band_unlock_1") and int(state.get("unlock_stage", 0)) < 1:
                state["unlock_stage"] = 1
                changed = True
            if reason.startswith("band_unlock_2") and int(state.get("unlock_stage", 0)) < 2:
                state["unlock_stage"] = 2
                changed = True
        if changed:
            self._save()

    def snapshot(self) -> dict[str, dict[str, Any]]:
        return {symbol: dict(state) for symbol, state in self.states.items()}

    def _save(self) -> None:
        payload = {
            "states": self.states,
            "flat": sorted(self.flat),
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
            # 状态落盘失败不阻断交易；Rust 侧缺失状态会 fail closed。
            return
