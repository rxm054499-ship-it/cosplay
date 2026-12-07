"""BTP1 运行态持久化。

只保存“上次平仓时刻 / 上次止盈时刻 / 当前仓位归属”，交易决策仍在 Rust：
- `last_exit_ms` 用于平仓后对齐到下一个 5 分钟整点；
- `last_tp_ms` 用于失败箱体计数从最近一次成功止盈重新起算；
- `active_side` 用于确认当前仓位是否由 BTP1 建立（避免管理其它策略/手工仓位）；
- `signal_stats` 仅保存在进程内（设计稿要求统计重启归零），由本模块按成交更新。

文件丢失或损坏时按“从未持仓”处理（last_exit_ms=0）；重启后若已有持仓，
由 `sync` 依据交易所快照重建 active_side，不会重放历史平仓。
"""

from __future__ import annotations

import json
import time
from pathlib import Path
from typing import Any, Iterable


class Btp1StateStore:
    def __init__(self, base: Path):
        self.path = Path(base) / "btp1_state.json"
        self.states: dict[str, dict[str, Any]] = {}
        # 信号在线统计与待结算开仓：进程内，重启归零。
        self.signal_stats: dict[str, dict[str, float]] = {}
        self.pending_entry: dict[str, list[str]] = {}
        self._last_saved = ""
        self._load()

    def _load(self) -> None:
        try:
            raw = json.loads(self.path.read_text(encoding="utf-8"))
        except (OSError, ValueError, TypeError):
            self.states = {}
            return
        states = raw.get("states") if isinstance(raw, dict) else None
        self.states = {
            str(k): dict(v) for k, v in (states or {}).items() if isinstance(v, dict)
        }
        for state in self.states.values():
            state.setdefault("last_exit_ms", 0)
            state.setdefault("last_tp_ms", 0)
            state.setdefault("active_side", None)
            state.setdefault("had_position", False)

    def sync(
        self,
        positions: Iterable[dict[str, Any]],
        symbols: Iterable[str],
        now_ms: int,
    ) -> None:
        active: dict[str, list[dict[str, Any]]] = {}
        for row in positions:
            symbol = str(row.get("symbol", ""))
            try:
                size = float(row.get("size", 0) or 0)
            except (TypeError, ValueError):
                size = 0.0
            if symbol and size > 0:
                active.setdefault(symbol, []).append(row)

        changed = False
        wanted = list(symbols)
        for symbol in wanted:
            state = self.states.get(symbol)
            if state is None:
                state = {
                    "last_exit_ms": 0,
                    "last_tp_ms": 0,
                    "active_side": None,
                    "had_position": False,
                }
                self.states[symbol] = state
                changed = True
            rows = active.get(symbol, [])
            if rows:
                # 已有归属方向且仍然持仓则保持；否则取仓位最大的一侧。
                current = state.get("active_side")
                sides = {str(r.get("side", "")) for r in rows}
                if current not in sides:
                    best = max(rows, key=lambda r: float(r.get("size", 0) or 0))
                    state["active_side"] = str(best.get("side", "")) or None
                    changed = True
                if not state.get("had_position"):
                    state["had_position"] = True
                    changed = True
            else:
                if state.get("had_position"):
                    state["last_exit_ms"] = int(now_ms)
                    state["had_position"] = False
                    state["active_side"] = None
                    changed = True
                elif state.get("active_side") is not None:
                    state["active_side"] = None
                    changed = True
        if changed:
            self._save()

    def snapshot(self) -> dict[str, dict[str, Any]]:
        return {
            symbol: {
                "last_exit_ms": int(state.get("last_exit_ms", 0) or 0),
                "active_side": state.get("active_side"),
                "last_tp_ms": int(state.get("last_tp_ms", 0) or 0),
                "signal_stats": {
                    key: dict(value) for key, value in self.signal_stats.items()
                },
            }
            for symbol, state in self.states.items()
        }

    def record_entry(self, symbol: str, signals: Iterable[str]) -> None:
        """记录实际成交开仓命中的信号，等待平仓后结算胜率。"""
        ids = [str(s) for s in signals if s]
        if ids:
            current = self.pending_entry.get(symbol, [])
            self.pending_entry[symbol] = list(dict.fromkeys([*current, *ids]))

    def record_close(self, symbol: str, net_pnl: float, reason: str, now_ms: int) -> None:
        """按平仓结果更新在线胜率；止盈成交会重置失败箱体计数锚点。"""
        key = reason.replace("_", "")
        signals = self.pending_entry.pop(symbol, [])
        if signals:
            for signal in signals:
                stat = self.signal_stats.setdefault(
                    signal,
                    {
                        "wins": 0,
                        "n": 0,
                        "gross_win": 0.0,
                        "gross_loss": 0.0,
                        "recent": [],
                    },
                )
                stat["n"] = int(stat["n"]) + 1
                win = net_pnl > 0
                if win:
                    stat["wins"] = int(stat["wins"]) + 1
                    stat["gross_win"] = float(stat["gross_win"]) + net_pnl
                else:
                    stat["gross_loss"] = float(stat["gross_loss"]) + (-net_pnl)
                recent = list(stat.get("recent") or [])
                recent.append(win)
                stat["recent"] = recent[-1024:]
        if key.startswith("btp1tp"):
            state = self.states.setdefault(
                symbol,
                {
                    "last_exit_ms": 0,
                    "last_tp_ms": 0,
                    "active_side": None,
                    "had_position": False,
                },
            )
            state["last_tp_ms"] = int(now_ms)
            self._save()

    def _save(self) -> None:
        payload = {
            "states": self.states,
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
            # 落盘失败不阻断交易；Rust 侧缺失状态按从未持仓处理。
            return
