"""OKX v5 公共 trades WebSocket：心跳、重连、重订阅与断线 fail-closed 信号。"""

from __future__ import annotations

import asyncio
import json
import math
import threading
from collections.abc import Callable

import aiohttp

from bigbi.config.schema import LiveConfig
from bigbi.proxy import _make_connector, parse_proxy

WS_PUBLIC = "wss://ws.okx.com:8443/ws/v5/public"
WS_PUBLIC_DEMO = "wss://wspap.okx.com:8443/ws/v5/public"

TradeCallback = Callable[[str, float, int], None]
StatusCallback = Callable[[str, str], None]


class OkxWs:
    def __init__(
        self,
        live: LiveConfig,
        on_trade: TradeCallback,
        on_status: StatusCallback | None = None,
    ):
        self.live = live
        self.public_url = WS_PUBLIC_DEMO if live.demo else WS_PUBLIC
        self.on_trade = on_trade
        self.on_status = on_status or (lambda _level, _message: None)
        self.entries_paused = True
        self._stop = threading.Event()
        self._thread: threading.Thread | None = None
        self._loop: asyncio.AbstractEventLoop | None = None
        self._socket: aiohttp.ClientWebSocketResponse | None = None

    def start(self, symbols: list[str]) -> None:
        if self._thread is not None:
            raise RuntimeError("WebSocket 已启动")
        self._thread = threading.Thread(
            target=self._thread_main,
            args=(list(symbols),),
            name="okx-public-trades",
            daemon=True,
        )
        self._thread.start()

    def _thread_main(self, symbols: list[str]) -> None:
        try:
            asyncio.run(self.run(symbols))
        except Exception as e:
            self.entries_paused = True
            self.on_status("error", f"WebSocket 线程退出: {e}")

    def stop(self) -> None:
        self._stop.set()
        self.entries_paused = True
        loop = self._loop
        socket = self._socket
        if loop is not None and socket is not None and not loop.is_closed():
            loop.call_soon_threadsafe(lambda: asyncio.create_task(socket.close()))
        if self._thread is not None:
            self._thread.join(timeout=10)
            self._thread = None

    async def run(self, symbols: list[str]) -> None:
        parse_proxy(self.live.proxy)
        self._loop = asyncio.get_running_loop()
        delay = 1.0
        while not self._stop.is_set():
            self.entries_paused = True
            try:
                await self._connect_once(symbols)
                delay = 1.0
            except asyncio.CancelledError:
                raise
            except Exception as e:
                self.on_status("error", f"WebSocket 断开: {e}")
            finally:
                self.entries_paused = True
                self._socket = None
            if not self._stop.is_set():
                self.on_status("warn", f"WebSocket {delay:.0f}s 后重连")
                await asyncio.sleep(delay)
                delay = min(30.0, delay * 2)

    async def _connect_once(self, symbols: list[str]) -> None:
        connector, proxy = _make_connector(self.live.proxy)
        timeout = aiohttp.ClientTimeout(total=30, sock_read=None)
        async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
            async with session.ws_connect(
                self.public_url,
                proxy=proxy,
                autoping=True,
                max_msg_size=4 * 1024 * 1024,
            ) as ws:
                self._socket = ws
                await ws.send_json(
                    {
                        "op": "subscribe",
                        "args": [{"channel": "trades", "instId": s} for s in symbols],
                    }
                )
                heartbeat = asyncio.create_task(self._heartbeat(ws))
                try:
                    async for msg in ws:
                        if self._stop.is_set():
                            break
                        if msg.type == aiohttp.WSMsgType.TEXT:
                            self._dispatch(msg.data)
                        elif msg.type in (
                            aiohttp.WSMsgType.CLOSE,
                            aiohttp.WSMsgType.CLOSING,
                            aiohttp.WSMsgType.CLOSED,
                        ):
                            break
                        elif msg.type == aiohttp.WSMsgType.ERROR:
                            raise ConnectionError(f"WebSocket 错误: {ws.exception()}")
                finally:
                    heartbeat.cancel()
                    try:
                        await heartbeat
                    except asyncio.CancelledError:
                        pass
        if not self._stop.is_set():
            raise ConnectionError("WebSocket 连接已关闭")

    async def _heartbeat(self, ws: aiohttp.ClientWebSocketResponse) -> None:
        while True:
            await asyncio.sleep(25)
            await ws.send_str("ping")

    def _dispatch(self, raw: str) -> None:
        if raw == "pong":
            return
        payload = json.loads(raw)
        if payload.get("event") == "error":
            raise ConnectionError(f"OKX WS: {payload}")
        if payload.get("event") == "subscribe":
            self.entries_paused = False
            self.on_status("info", f"WebSocket 已订阅: {payload.get('arg')}")
            return
        arg = payload.get("arg") or {}
        if arg.get("channel") != "trades":
            return
        symbol = str(arg.get("instId", ""))
        for row in payload.get("data") or []:
            try:
                if str(row.get("instId", symbol)) != symbol:
                    continue
                price = float(row["px"])
                ts_ms = int(row["ts"])
                if not symbol or not math.isfinite(price) or price <= 0 or ts_ms <= 0:
                    raise ValueError("symbol/price/ts 非法")
                self.on_trade(symbol, price, ts_ms)
            except (KeyError, TypeError, ValueError) as e:
                self.entries_paused = True
                self.on_status("error", f"非法成交推送，暂停新开仓: {row!r}: {e}")
