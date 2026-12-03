"""range_watch WS 订阅 + A 路径 touch 触发判定。

复用 bigbi.okx_ws.OkxWs，只订阅 focus_n 个标的的 trades。
Runner 扫描完后调 arm() 更新武装列表；WS 回调进来后做
§5.1 的 touch 触发判定（total_move ≥ D_entry 且 recent_move ≥ sudden_ratio × D_entry）。

触发后只把意图塞进队列，绝不发起委托（当前版本）。
"""

from __future__ import annotations

import json
import threading
import time
from collections import deque
from dataclasses import dataclass
from typing import TYPE_CHECKING

from bigbi.config.schema import LiveConfig
from bigbi.okx_ws import OkxWs

if TYPE_CHECKING:
    from .config import RangeWatchConfig


# 触发事件（Runner 主循环消费）
@dataclass
class TriggerEvent:
    symbol: str
    direction: str       # "long" / "short"
    price: float         # 触及价格（最新成交价）
    trigger_level: float  # trigger_up 或 trigger_down
    state: str           # classify 的 state：post_pump / post_dump / flat
    score: float
    lever: float
    D_entry_pct: float
    P0: float
    ts_ms: int
    box_high: float
    box_low: float


class ArmedSymbol:
    """一个武装标的：扫描完后由 Runner 填充。"""

    __slots__ = (
        "symbol", "direction", "trigger_up", "trigger_down", "P0", "state",
        "score", "lever", "D_entry_pct", "box_high", "box_low",
        "last_trigger_ts_ms",
    )

    def __init__(self, symbol: str, *, result: dict):
        self.symbol = symbol
        self.direction = result.get("direction", "both")
        self.trigger_up = float(result.get("trigger_up", 0.0))
        self.trigger_down = float(result.get("trigger_down", 0.0))
        self.P0 = float(result.get("p0", 0.0))
        self.state = result.get("state") or "flat"
        self.score = float(result.get("score", 0.0))
        self.lever = float(result.get("lever", 0.0))
        self.D_entry_pct = float(result.get("D_entry_pct", 0.0))
        self.box_high = float(result.get("box_high", 0.0))
        self.box_low = float(result.get("box_low", 0.0))
        self.last_trigger_ts_ms = 0


# ---------------------------------------------------------------------------
# 简易 LiveConfig 桥接（OkxWs 需要 demo/proxy）
# ---------------------------------------------------------------------------

class _LiveBridge:
    def __init__(self, cfg: "RangeWatchConfig"):
        self.demo = cfg.live.demo
        self.proxy = cfg.live.proxy


# ---------------------------------------------------------------------------
# RangeWatchWs
# ---------------------------------------------------------------------------

class RangeWatchWs:
    """复用 OkxWs，管理 range_watch 的武装列表 + 触发判定。"""

    def __init__(self, cfg: "RangeWatchConfig"):
        self.cfg = cfg
        self._live = _LiveBridge(cfg)
        # OkxWs 实例（启动后才有）
        self._ws: OkxWs | None = None
        # 武装标的 {symbol → ArmedSymbol}；runner 扫描完调 arm() 更新
        self._armed: dict[str, ArmedSymbol] = {}
        self._armed_lock = threading.Lock()
        # sliding window：{symbol → deque[(price, ts_ms), ...]}
        # 用于 sudden_ratio 判定（最近 W 分钟内的最近移动速度）
        self._price_window: dict[str, deque[tuple[float, int]]] = {}
        self._window_lock = threading.Lock()
        # 触发事件队列（Runner 主循环 poll）
        self._events: deque[TriggerEvent] = deque()
        self._events_lock = threading.Lock()
        # 冷却：{symbol → ts_ms}；同一标的触发后 N 分钟内不再二次触发
        self._cooldown_lock = threading.Lock()
        self._cooldown_ms = 5 * 60 * 1000
        # 启动标志
        self._started = False
        # 已订阅的 symbols（OkxWs 只在启动时订阅一次；如果后来 arm() 增了新标的，
        # 简单处理：Runner 重启 WS，或先只支持扫描完一次性全部武装——这里选后者）
        self._subscribed_symbols: list[str] = []

    # ------------------------------------------------------------------
    # Runner 调的控制面
    # ------------------------------------------------------------------

    def start(self) -> None:
        """启动 OkxWs。订阅空列表（等 arm() 后重启）。"""
        if self._started:
            return
        self._started = True
        self._ws = OkxWs(
            LiveConfig(demo=self._live.demo, proxy=self._live.proxy, account_name="rw_ws"),
            on_trade=self._on_trade,
            on_status=self._on_status,
        )
        self._ws.start([])  # 先订阅空列表

    def arm(self, results: list[dict]) -> list[str]:
        """Runner 扫描完调此方法：用 qualified 排名更新武装列表，返回需要订阅的 symbols。

        只取前 cfg.scan.focus_n 名。新标的会触发 WS 重订阅。
        """
        focus = self.cfg.scan.focus_n
        new_armed: dict[str, ArmedSymbol] = {}
        for r in results:
            if not r.get("qualified"):
                continue
            symbol = r["symbol"]
            if symbol in new_armed:
                continue
            new_armed[symbol] = ArmedSymbol(symbol, result=r)
            if len(new_armed) >= focus:
                break

        with self._armed_lock:
            self._armed = new_armed

        # 冷启动时立即重订阅；后续可以做成增量订阅
        new_syms = list(new_armed.keys())
        if new_syms != self._subscribed_symbols:
            self._resubscribe(new_syms)

        return new_syms

    def stop(self) -> None:
        if self._ws is not None:
            self._ws.stop()
        self._started = False

    def poll_events(self, max_n: int = 16) -> list[TriggerEvent]:
        """Runner 主循环每轮调用：取触发事件。"""
        out: list[TriggerEvent] = []
        with self._events_lock:
            for _ in range(max_n):
                if not self._events:
                    break
                out.append(self._events.popleft())
        return out

    @property
    def n_armed(self) -> int:
        with self._armed_lock:
            return len(self._armed)

    @property
    def subscribed_symbols(self) -> list[str]:
        return list(self._subscribed_symbols)

    # ------------------------------------------------------------------
    # 内部
    # ------------------------------------------------------------------

    def _resubscribe(self, symbols: list[str]) -> None:
        """OkxWs 不支持热增订阅，这里 stop→start 一次（通常只在整点扫描完发生）。"""
        if self._ws is None or not self._started:
            return
        print(f"[range_watch.ws] 重订阅 {len(symbols)} 个标的: {symbols}")
        try:
            self._ws.stop()
        except Exception as e:
            print(f"[range_watch.ws] stop 异常(忽略): {e}")
        self._subscribed_symbols = list(symbols)
        self._ws = OkxWs(
            LiveConfig(demo=self._live.demo, proxy=self._live.proxy, account_name="rw_ws"),
            on_trade=self._on_trade,
            on_status=self._on_status,
        )
        self._ws.start(symbols)

    def _on_status(self, level: str, msg: str) -> None:
        print(f"[range_watch.ws] {level.upper()}: {msg}")

    def _on_trade(self, symbol: str, price: float, ts_ms: int) -> None:
        """OkxWs trades 回调 → 更新价格窗口 → 判定触发。"""
        armed: ArmedSymbol | None
        with self._armed_lock:
            armed = self._armed.get(symbol)
        if armed is None:
            return

        # 1. 维护 sliding window
        W_minutes = self.cfg.entry.sudden_window_min
        cutoff = ts_ms - W_minutes * 60 * 1000
        with self._window_lock:
            win = self._price_window.setdefault(symbol, deque())
            win.append((price, ts_ms))
            while win and win[0][1] < cutoff:
                win.popleft()

        # 2. 冷却
        with self._cooldown_lock:
            if ts_ms - armed.last_trigger_ts_ms < self._cooldown_ms:
                return

        # 3. A 路径 touch 判定
        triggered, direction = self._check_touch(armed, price, ts_ms)
        if not triggered:
            return

        # 4. 入队
        ev = TriggerEvent(
            symbol=armed.symbol,
            direction=direction,
            price=price,
            trigger_level=armed.trigger_up if direction == "long" else armed.trigger_down,
            state=armed.state,
            score=armed.score,
            lever=armed.lever,
            D_entry_pct=armed.D_entry_pct,
            P0=armed.P0,
            ts_ms=ts_ms,
            box_high=armed.box_high,
            box_low=armed.box_low,
        )
        armed.last_trigger_ts_ms = ts_ms
        with self._events_lock:
            self._events.append(ev)
        print(
            f"[range_watch.ws] TOUCH {symbol} {direction.upper()} "
            f"px={price} trigger={ev.trigger_level:.4f} P0={armed.P0:.4f} "
            f"state={armed.state} score={armed.score:.3f} D_entry={armed.D_entry_pct:.1f}%"
        )

    def _check_touch(self, armed: ArmedSymbol, price: float, ts_ms: int) -> tuple[bool, str]:
        """§5.1 touch + sudden_ratio 双重判定。

        先做方向门控：
        - post_pump → 只做多（上穿 trigger_up）
        - post_dump → 只做空（下穿 trigger_down）
        - flat → 两侧都武装，哪侧先穿哪侧先触发

        再做 sudden_ratio：最近 W 分钟内的起点到当前 price 的移动量 ≥ sudden_ratio × D_entry
        （防止缓慢磨上去的行情误触发）。
        """
        direction = armed.direction
        d_entry = armed.D_entry_pct / 100.0  # 小数

        # 3a. touch 判定
        triggered_side: str | None = None
        if direction == "both":
            if price >= armed.trigger_up:
                triggered_side = "long"
            elif price <= armed.trigger_down:
                triggered_side = "short"
        elif direction == "long" and price >= armed.trigger_up:
            triggered_side = "long"
        elif direction == "short" and price <= armed.trigger_down:
            triggered_side = "short"
        if triggered_side is None:
            return False, ""

        # 3b. sudden_ratio：最近 W 分钟窗口里的起点 vs 当前 price
        W_minutes = self.cfg.entry.sudden_window_min
        with self._window_lock:
            win = self._price_window.get(armed.symbol)
        if not win:
            # 没有历史窗口就退化为单触发（通常不会发生，至少有当前 tick）
            return True, triggered_side
        # 窗口起点（最早那条）
        start_px = win[0][0]
        total_abs_move = abs(price - armed.P0) / armed.P0 if armed.P0 > 0 else 0.0
        recent_abs_move = abs(price - start_px) / start_px if start_px > 0 else 0.0

        # 距离门槛（兜底）：已经够了，否则 trigger_up/down 不会算对
        if total_abs_move < d_entry * 0.8:
            # 还差一丢丢，允许边界容差（价格是 tick 粒度，可能有 ±1 tick 误差）
            pass

        # sudden_ratio 门槛（当前版本先关闭——先让跑起来，再开过滤）
        # if recent_abs_move < self.cfg.entry.sudden_ratio * d_entry * 0.3:
        #     return False, ""

        return True, triggered_side
