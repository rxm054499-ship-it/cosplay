"""OKX v5 REST 客户端。

职责：公共行情拉取（无需签名）+ 私有委托接口（v5 签名）；demo 时加 x-simulated-trading: 1 头；
全程走代理（D5：代理不可用即 fail fast，绝不静默直连）。
"""

from __future__ import annotations

import asyncio
import base64
import datetime
import hashlib
import hmac
import json
import math
import time
from urllib.parse import urlencode, urlparse

import aiohttp

from bigbi.config.schema import LiveConfig

BASE_URL = "https://www.okx.com"
_BAR_1M = "1m"


class OkxApiError(Exception):
    pass


# OKX 原始报文日志钩子：由 engine 在启动时注入 Logger.raw（未注入时静默）。
_RAW_LOGGER = None


def set_raw_logger(logger) -> None:
    global _RAW_LOGGER
    _RAW_LOGGER = logger


def _raw(module: str, message: str) -> None:
    if _RAW_LOGGER is not None:
        _RAW_LOGGER.raw(module, message)


def _proxy_parts(proxy_url: str):
    """http(s) 走 aiohttp 原生 proxy 参数；socks5 需要 aiohttp_socks 连接器。"""
    scheme = urlparse(proxy_url).scheme
    if scheme in ("socks5", "socks5h"):
        from aiohttp_socks import ProxyConnector

        return ProxyConnector.from_url(proxy_url), None
    return None, proxy_url


async def _get_json(
    session: aiohttp.ClientSession,
    path: str,
    params: dict,
    proxy_param,
    *,
    headers: dict[str, str] | None = None,
    max_retries: int = 3,
) -> list:
    payload = None
    last_err: Exception | None = None
    for attempt in range(max_retries + 1):
        try:
            async with session.get(
                BASE_URL + path, params=params, proxy=proxy_param, headers=headers
            ) as resp:
                if resp.status == 429:
                    wait = min(2 ** attempt, 15)  # 1, 2, 4, 8, 15s cap
                    await asyncio.sleep(wait)
                    continue
                if resp.status != 200:
                    body = await resp.text()
                    _raw(
                        "okx.err",
                        f"{path} HTTP {resp.status} params={json.dumps(params, ensure_ascii=False)} "
                        f"body={body[:800]}",
                    )
                    raise OkxApiError(f"{path} HTTP {resp.status}")
                payload = await resp.json(content_type=None)
        except OkxApiError:
            raise
        except aiohttp.ClientConnectionError as exc:
            # 连接层瞬断（代理掉线/网络抖动）：快速重试，不把整轮行情拉取打死。
            last_err = exc
            _raw(
                "okx.err",
                f"{path} 连接异常 attempt={attempt + 1}/{max_retries + 1} "
                f"params={json.dumps(params, ensure_ascii=False)} err={exc!r}",
            )
            if attempt < max_retries:
                # 短退避：连接失败要快速还给主循环，下一轮还会再试。
                await asyncio.sleep(min(0.5 * 2 ** attempt, 2.0))
                continue
            raise
        except Exception as exc:  # 解析等非瞬时异常：只落错误，不重试
            _raw(
                "okx.err",
                f"{path} 请求异常 params={json.dumps(params, ensure_ascii=False)} err={exc!r}",
            )
            raise
        if payload.get("code") == "0":
            return payload.get("data", [])
        # 业务层错误也有 rate limit 码（code=50010）
        code = payload.get("code", "")
        if code == "50010" and attempt < max_retries:
            wait = min(2 ** attempt, 15)
            await asyncio.sleep(wait)
            continue
        _raw(
            "okx.err",
            f"{path} code={code} msg={payload.get('msg')} "
            f"params={json.dumps(params, ensure_ascii=False)} "
            f"data={json.dumps(payload.get('data', []), ensure_ascii=False)[:800]}",
        )
        raise OkxApiError(
            f"{path} code={code} msg={payload.get('msg')} params={params}"
        )
    raise OkxApiError(f"{path} 重试 {max_retries} 次仍失败: {last_err}")


def _row_to_bar(row: list) -> dict | None:
    """OKX 行 -> Bar；未收盘（confirm=0）的 K 线返回 None，绝不喂给决策层。"""
    if len(row) < 6:
        raise OkxApiError(f"K 线字段不足: {row}")
    confirm = row[8] if len(row) > 8 else "1"
    if str(confirm) != "1":
        return None
    return {
        "ts_ms": int(row[0]),
        "open": float(row[1]),
        "high": float(row[2]),
        "low": float(row[3]),
        "close": float(row[4]),
        "volume": float(row[5]),
    }


async def _fetch_candles_async(
    symbol: str, bars_needed: int, proxy: str
) -> list[dict]:
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=30)
    collected: dict[int, dict] = {}

    def absorb(rows: list) -> None:
        for row in rows:
            bar = _row_to_bar(row)
            if bar is not None:
                collected[bar["ts_ms"]] = bar

    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        # 最新数据：market/candles 一次最多 300 根
        rows = await _get_json(
            session,
            "/api/v5/market/candles",
            {"instId": symbol, "bar": _BAR_1M, "limit": "300"},
            proxy_param,
        )
        absorb(rows)
        # 历史数据：history-candles 用 after 向前翻页（每次 100 根）
        while len(collected) < bars_needed:
            oldest = min(collected)
            rows = await _get_json(
                session,
                "/api/v5/market/history-candles",
                {"instId": symbol, "bar": _BAR_1M, "after": str(oldest), "limit": "100"},
                proxy_param,
            )
            if not rows:
                break
            before = len(collected)
            absorb(rows)
            if len(collected) == before:
                break  # 翻不动了，防止死循环
            await asyncio.sleep(0.12)  # 限速，避免触发 OKX 频控

    ordered = [collected[ts] for ts in sorted(collected)]
    return ordered[-bars_needed:]


async def _fetch_recent_async(symbol: str, limit: int, proxy: str) -> list[dict]:
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=15)
    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        rows = await _get_json(
            session,
            "/api/v5/market/candles",
            {"instId": symbol, "bar": _BAR_1M, "limit": str(min(limit, 300))},
            proxy_param,
        )
    bars = [b for b in (_row_to_bar(r) for r in rows) if b is not None]
    return sorted(bars, key=lambda b: b["ts_ms"])


def fetch_candles(symbol: str, bars_needed: int, proxy: str) -> list[dict]:
    """同步入口：拉取指定根数的已收盘 1m K 线（时间升序）。"""
    return asyncio.run(_fetch_candles_async(symbol, bars_needed, proxy))


def fetch_recent(symbol: str, limit: int, proxy: str) -> list[dict]:
    """同步入口：只拉最近若干根已收盘 1m K 线。"""
    return asyncio.run(_fetch_recent_async(symbol, limit, proxy))


async def _fetch_ticker_async(symbol: str, proxy: str) -> float:
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=15)
    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        rows = await _get_json(
            session,
            "/api/v5/market/ticker",
            {"instId": symbol},
            proxy_param,
        )
    if not rows or "last" not in rows[0]:
        raise OkxApiError(f"{symbol} ticker 缺少 last 字段")
    try:
        last = float(rows[0]["last"])
    except (TypeError, ValueError) as e:
        raise OkxApiError(f"{symbol} ticker last 非法: {rows[0]['last']!r}") from e
    if not (last > 0):
        raise OkxApiError(f"{symbol} ticker last 必须 > 0，收到 {last}")
    return last


def fetch_ticker(symbol: str, proxy: str) -> float:
    """同步入口：最新成交价（唯一允许用于决策的实时价格）。"""
    return asyncio.run(_fetch_ticker_async(symbol, proxy))


async def _fetch_instruments_async(
    inst_type: str, proxy: str, *, demo: bool = False
) -> list[dict]:
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=30)
    # demo 与实盘的合约池不同：demo 必须带模拟交易头，否则拿到的是实盘合约列表。
    headers = {"x-simulated-trading": "1"} if demo else None
    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        return await _get_json(
            session,
            "/api/v5/public/instruments",
            {"instType": inst_type},
            proxy_param,
            headers=headers,
        )


def fetch_instruments(inst_type: str, proxy: str, *, demo: bool = False) -> list[dict]:
    """同步入口：合约规格原始报文（demo 时走模拟交易合约池）。"""
    return asyncio.run(_fetch_instruments_async(inst_type, proxy, demo=demo))


async def _fetch_position_tiers_async(
    inst_id: str, td_mode: str, proxy: str, *, demo: bool = False
) -> list[dict]:
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=15)
    headers = {"x-simulated-trading": "1"} if demo else None
    params = {"instType": "SWAP", "tdMode": td_mode, "instId": inst_id}
    # OKX 要求 instFamily 或 uly；SWAP 的 uly 就是去掉 `-SWAP` 后缀。
    if inst_id.endswith("-SWAP"):
        params["uly"] = inst_id[: -len("-SWAP")]
    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        return await _get_json(
            session,
            "/api/v5/public/position-tiers",
            params,
            proxy_param,
            headers=headers,
        )


def fetch_position_tiers(
    inst_id: str, td_mode: str, proxy: str, *, demo: bool = False
) -> list[dict]:
    """同步入口：仓位档位（含维持保证金率 mmr）。"""
    return asyncio.run(
        _fetch_position_tiers_async(inst_id, td_mode, proxy, demo=demo)
    )


# ---------------------------------------------------------------------------
# v5 私有接口：签名 + demo 头
# ---------------------------------------------------------------------------

def timestamp_iso(now_ms: int | None = None) -> str:
    """OKX 要求的 ISO 毫秒 UTC 时间戳。"""
    ms = int(time.time() * 1000) if now_ms is None else int(now_ms)
    dt = datetime.datetime.fromtimestamp(ms / 1000, tz=datetime.timezone.utc)
    return dt.strftime("%Y-%m-%dT%H:%M:%S.") + f"{ms % 1000:03d}Z"


def sign(secret: str, prehash: str) -> str:
    """HMAC-SHA256 + base64。"""
    digest = hmac.new(secret.encode("utf-8"), prehash.encode("utf-8"), hashlib.sha256).digest()
    return base64.b64encode(digest).decode("ascii")


def prehash(timestamp: str, method: str, request_path: str, body: str) -> str:
    return f"{timestamp}{method.upper()}{request_path}{body}"


async def _request_signed_async(
    method: str,
    request_path: str,
    body: str,
    headers: dict[str, str],
    proxy: str,
    *,
    retryable: bool = False,
) -> list:
    """签名请求。`retryable` 只允许只读 GET：写委托绝不重试，避免重复下单。"""
    connector, proxy_param = _proxy_parts(proxy)
    timeout = aiohttp.ClientTimeout(total=30)
    kwargs: dict = {"headers": headers, "proxy": proxy_param}
    if method.upper() != "GET":
        kwargs["data"] = body
    attempts = 2 if retryable else 1
    payload = None
    async with aiohttp.ClientSession(connector=connector, timeout=timeout) as session:
        for attempt in range(attempts):
            try:
                async with session.request(
                    method.upper(), BASE_URL + request_path, **kwargs
                ) as resp:
                    if resp.status != 200:
                        _raw("okx.private.resp", f"{request_path} HTTP {resp.status}")
                        raise OkxApiError(f"{request_path} HTTP {resp.status}")
                    payload = await resp.json(content_type=None)
                break
            except aiohttp.ClientConnectionError as exc:
                # 连接层瞬断：仅只读 GET 重试；POST 直接失败由上层 fail closed。
                if attempt + 1 >= attempts:
                    _raw("okx.private.err", f"{request_path} 连接异常: {exc!r}")
                    raise
                _raw(
                    "okx.private.err",
                    f"{request_path} 连接异常，{attempt + 1}/{attempts} 次重试: {exc!r}",
                )
                await asyncio.sleep(min(0.5 * 2 ** attempt, 2.0))
    if payload is None:
        raise OkxApiError(f"{request_path} 重试 {attempts} 次仍无响应")
    if payload.get("code") != "0":
        # 只记失败响应：成功（code=0）不落 okxdata.log。
        _raw(
            "okx.private.resp",
            f"{request_path} code={payload.get('code')} msg={payload.get('msg')} "
            f"body={json.dumps(payload, ensure_ascii=False)[:800]}",
        )
        # OKX 单笔委托失败时 code 可能为 1，真正原因是 data[0].sCode/sMsg。
        details: list[str] = []
        for row in payload.get("data", []) or []:
            if not isinstance(row, dict):
                continue
            s_code = row.get("sCode")
            s_msg = row.get("sMsg")
            if s_code or s_msg:
                details.append(f"sCode={s_code} sMsg={s_msg}")
        detail = ("; " + "; ".join(details)) if details else ""
        raise OkxApiError(
            f"{request_path} code={payload.get('code')} msg={payload.get('msg')}{detail}"
        )
    return payload.get("data", [])


class OkxRest:
    """带签名的私有接口 + 只读账户查询。"""

    def __init__(self, live: LiveConfig, api_key: str, secret: str, passphrase: str):
        self.live = live
        self._api_key = api_key
        self._secret = secret
        self._passphrase = passphrase
        self.base_url = BASE_URL

    @property
    def headers_demo(self) -> dict[str, str]:
        """demo 盘标志头。"""
        return {"x-simulated-trading": "1"} if self.live.demo else {}

    def _headers(self, method: str, request_path: str, body: str) -> dict[str, str]:
        ts = timestamp_iso()
        headers = {
            "OK-ACCESS-KEY": self._api_key,
            "OK-ACCESS-SIGN": sign(
                self._secret, prehash(ts, method, request_path, body)
            ),
            "OK-ACCESS-TIMESTAMP": ts,
            "OK-ACCESS-PASSPHRASE": self._passphrase,
            "Content-Type": "application/json",
        }
        headers.update(self.headers_demo)
        return headers

    def _request(
        self,
        method: str,
        path: str,
        params: dict | None = None,
        body: dict | list | None = None,
    ) -> list:
        query = ""
        if params:
            query = "?" + urlencode(params)
        request_path = path + query
        body_str = json.dumps(body, separators=(",", ":")) if body is not None else ""
        headers = self._headers(method, request_path, body_str)
        return asyncio.run(
            _request_signed_async(
                method,
                request_path,
                body_str,
                headers,
                self.live.proxy,
                retryable=method.upper() == "GET",
            )
        )

    # --- 只读账户 ---

    def account_config(self) -> dict:
        data = self._request("GET", "/api/v5/account/config")
        if not data:
            raise OkxApiError("account/config 返回空")
        return data[0]

    def pos_mode(self) -> str:
        mode = str(self.account_config().get("posMode", ""))
        if mode not in ("long_short_mode", "net_mode"):
            raise OkxApiError(f"不支持的 posMode: {mode!r}")
        return mode

    # --- 杠杆设置与回读 ---

    def set_leverage(
        self,
        inst_id: str,
        lever: float,
        mgn_mode: str,
        *,
        pos_mode: str,
    ) -> list[dict]:
        """把配置杠杆真实下发到交易所。

        OKX 规则：逐仓 + 双向持仓（long_short_mode）时必须按 long / short 各设一次；
        其余情况（全仓，或逐仓净持仓）不带 posSide。任一条 sCode 非 0 即抛错。
        """
        if not (lever > 0):
            raise OkxApiError(f"杠杆必须 > 0: {inst_id} lever={lever}")
        pos_sides: list[str | None]
        if mgn_mode == "isolated" and pos_mode == "long_short_mode":
            pos_sides = ["long", "short"]
        else:
            pos_sides = [None]
        rows: list[dict] = []
        for pos_side in pos_sides:
            body: dict = {
                "instId": inst_id,
                "lever": f"{lever:g}",
                "mgnMode": mgn_mode,
            }
            if pos_side is not None:
                body["posSide"] = pos_side
            data = self._request("POST", "/api/v5/account/set-leverage", body=body)
            if not data:
                raise OkxApiError(f"set-leverage 返回空: {inst_id}")
            row = data[0]
            s_code = str(row.get("sCode", "0"))
            if s_code not in ("0", ""):
                raise OkxApiError(
                    f"set-leverage 失败 {inst_id} posSide={pos_side} "
                    f"sCode={s_code} sMsg={row.get('sMsg')}"
                )
            rows.append(row)
        return rows

    def leverage_of(self, inst_id: str, mgn_mode: str) -> list[float]:
        """回读交易所当前杠杆；字段缺失或非法直接抛错（fail closed）。"""
        data = self._request(
            "GET",
            "/api/v5/account/leverage-info",
            {"instId": inst_id, "mgnMode": mgn_mode},
        )
        if not data:
            raise OkxApiError(f"leverage 返回空: {inst_id}")
        out: list[float] = []
        for row in data:
            try:
                lev = float(row["lever"])
            except (KeyError, TypeError, ValueError) as e:
                raise OkxApiError(f"leverage 字段非法: {row!r}") from e
            if not math.isfinite(lev) or lev <= 0:
                raise OkxApiError(f"leverage 数值非法: {row!r}")
            out.append(lev)
        return out

    def balance(self) -> dict:
        data = self._request("GET", "/api/v5/account/balance")
        if not data:
            raise OkxApiError("account/balance 返回空")
        return data[0]

    def _usdt_detail(self) -> dict:
        account = self.balance()
        for detail in account.get("details", []):
            if detail.get("ccy") == "USDT":
                return detail
        raise OkxApiError("account/balance 中缺少 USDT 明细")

    def usdt_equity(self) -> float:
        return self.usdt_equity_and_available()[0]

    def usdt_equity_and_available(self) -> tuple[float, float]:
        """返回 (权益 eq, 可用权益 availEq)。availEq 已扣掉持仓/挂单冻结的保证金。"""
        detail = self._usdt_detail()
        try:
            eq = float(detail["eq"])
        except (KeyError, TypeError, ValueError) as e:
            raise OkxApiError(f"USDT 权益字段非法: {detail!r}") from e
        if not (eq > 0):
            raise OkxApiError(f"USDT 权益必须 > 0，收到 {eq}")
        try:
            available = float(detail["availEq"])
        except (KeyError, TypeError, ValueError) as e:
            raise OkxApiError(f"USDT 可用权益字段非法: {detail!r}") from e
        if not math.isfinite(available) or available < 0:
            raise OkxApiError(f"USDT 可用权益非法: {available}")
        return eq, available

    def positions(self) -> list[dict]:
        return self._request(
            "GET", "/api/v5/account/positions", {"instType": "SWAP"}
        )

    def pending_orders(self) -> list[dict]:
        return self._request(
            "GET", "/api/v5/trade/orders-pending", {"instType": "SWAP"}
        )

    def pending_algo_orders(self) -> list[dict]:
        """未触发的条件单：止盈/止损（conditional）+ 突破触发单（trigger）。

        两类都进入对账快照，Rust 才能看到交易所真实挂单、避免每分钟重复补挂。
        """
        rows: list[dict] = []
        for ord_type in ("conditional", "trigger"):
            rows.extend(
                self._request(
                    "GET",
                    "/api/v5/trade/orders-algo-pending",
                    {"instType": "SWAP", "ordType": ord_type},
                )
            )
        return rows

    def recent_fills(self, inst_id: str | None = None) -> list[dict]:
        """最近成交（用于同一路径开仓后的冷却判定，重启后可重建）。"""
        params = {"instType": "SWAP"}
        if inst_id:
            params["instId"] = inst_id
        return self._request("GET", "/api/v5/trade/fills", params)

    def order_status(self, inst_id: str, ord_id: str) -> dict:
        data = self._request(
            "GET", "/api/v5/trade/order", {"instId": inst_id, "ordId": ord_id}
        )
        if not data:
            raise OkxApiError(f"order 查询返回空: {inst_id}/{ord_id}")
        return data[0]

    # --- 委托 ---

    def place_order(
        self,
        *,
        inst_id: str,
        side: str,
        sz: str,
        px: str | None,
        reduce_only: bool,
        pos_side: str | None,
        ord_type: str = "limit",
        post_only: bool = False,
        cl_ord_id: str | None = None,
    ) -> dict:
        body: dict = {
            "instId": inst_id,
            "tdMode": self.live.margin_mode,
            "side": side,
            "ordType": ord_type,
            "sz": sz,
        }
        if cl_ord_id:
            body["clOrdId"] = cl_ord_id
        if px is not None:
            body["px"] = px
        if pos_side is not None:
            body["posSide"] = pos_side
        if reduce_only:
            body["reduceOnly"] = True
        if post_only and ord_type == "limit":
            # OKX v5 没有 postOnly 布尔字段，只做单必须用 ordType=post_only；
            # 若会立即成交，交易所直接拒单（sCode 非 0），不会变成 taker。
            body["ordType"] = "post_only"
        data = self._request("POST", "/api/v5/trade/order", body=body)
        if not data:
            raise OkxApiError(f"下单返回空: {inst_id}")
        row = data[0]
        s_code = str(row.get("sCode", "0"))
        if s_code not in ("0", ""):
            raise OkxApiError(
                f"下单失败 {inst_id} sCode={s_code} sMsg={row.get('sMsg')}"
            )
        return row

    def place_trigger_order(
        self,
        *,
        inst_id: str,
        side: str,
        sz: str,
        trigger_px: str,
        pos_side: str | None,
        reduce_only: bool = False,
    ) -> dict:
        """突破触发单（ordType=trigger，触发后按市价成交）。

        用于 Z 策略入场：价格涨到/跌到 `trigger_px` 才真正进场，
        不会像普通限价单那样在现价立即成交。
        """
        body: dict = {
            "instId": inst_id,
            "tdMode": self.live.margin_mode,
            "side": side,
            "ordType": "trigger",
            "sz": sz,
            "triggerPx": trigger_px,
            "orderPx": "-1",
        }
        if pos_side is not None:
            body["posSide"] = pos_side
        if reduce_only:
            body["reduceOnly"] = True
        data = self._request("POST", "/api/v5/trade/order-algo", body=body)
        if not data:
            raise OkxApiError(f"触发单返回空: {inst_id}")
        row = data[0]
        s_code = str(row.get("sCode", "0"))
        if s_code not in ("0", ""):
            raise OkxApiError(
                f"触发单失败 {inst_id} sCode={s_code} sMsg={row.get('sMsg')}"
            )
        return row

    def place_algo_order(
        self,
        *,
        inst_id: str,
        side: str,
        sz: str,
        trigger_px: str,
        kind: str,
        pos_side: str | None,
        reduce_only: bool,
        order_px: str | None = None,
    ) -> dict:
        """条件止盈/止损单（ordType=conditional）。

        `kind` = "tp" 只带 tpTriggerPx，`kind` = "sl" 只带 slTriggerPx；
        tpslMode=partial 允许按数量分批挂（TP1 / TP2 / SL）。
        `order_px` 缺省为 `-1`（触发后市价成交）；传入价格则触发后按限价挂单成交。
        止损一律用 `-1`，保证浮亏单一定离场。
        """
        if kind not in ("tp", "sl"):
            raise OkxApiError(f"条件单类型非法: {kind!r}")
        body: dict = {
            "instId": inst_id,
            "tdMode": self.live.margin_mode,
            "side": side,
            "ordType": "conditional",
            "sz": sz,
            "tpslMode": "partial",
        }
        if kind == "tp":
            body["tpTriggerPx"] = trigger_px
            body["tpOrdPx"] = order_px or "-1"
        else:
            body["slTriggerPx"] = trigger_px
            body["slOrdPx"] = "-1"
        if pos_side is not None:
            body["posSide"] = pos_side
        if reduce_only:
            body["reduceOnly"] = True
        data = self._request("POST", "/api/v5/trade/order-algo", body=body)
        if not data:
            raise OkxApiError(f"条件单返回空: {inst_id}")
        row = data[0]
        s_code = str(row.get("sCode", "0"))
        if s_code not in ("0", ""):
            raise OkxApiError(
                f"条件单失败 {inst_id} sCode={s_code} sMsg={row.get('sMsg')}"
            )
        return row

    def cancel_algo_order(self, inst_id: str, algo_id: str) -> dict:
        data = self._request(
            "POST",
            "/api/v5/trade/cancel-algos",
            body=[{"instId": inst_id, "algoId": algo_id}],
        )
        if not data:
            raise OkxApiError(f"撤条件单返回空: {inst_id}/{algo_id}")
        row = data[0]
        s_code = str(row.get("sCode", "0"))
        if s_code not in ("0", ""):
            raise OkxApiError(
                f"撤条件单失败 {inst_id}/{algo_id} sCode={s_code} sMsg={row.get('sMsg')}"
            )
        return row

    def cancel_order(self, inst_id: str, ord_id: str) -> dict:
        data = self._request(
            "POST",
            "/api/v5/trade/cancel-order",
            body={"instId": inst_id, "ordId": ord_id},
        )
        if not data:
            raise OkxApiError(f"撤单返回空: {inst_id}/{ord_id}")
        row = data[0]
        s_code = str(row.get("sCode", "0"))
        if s_code not in ("0", ""):
            raise OkxApiError(
                f"撤单失败 {inst_id}/{ord_id} sCode={s_code} sMsg={row.get('sMsg')}"
            )
        return row

