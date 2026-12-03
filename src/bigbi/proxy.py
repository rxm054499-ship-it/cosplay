"""代理解析与连通性自检（D5/D10）。

支持 http:// https:// socks5:// socks5h://，按 scheme 自动识别。
自检失败 fail fast：不通即拒绝启动，不静默直连。
"""

from __future__ import annotations

import asyncio
from urllib.parse import urlparse

import aiohttp

SUPPORTED_SCHEMES = {"http", "https", "socks5", "socks5h"}
# 自检目标：OKX 公共时间接口（无需签名，demo 同地址）
_SELF_CHECK_URL = "https://www.okx.com/api/v5/public/time"
_TIMEOUT_S = 10


class ProxyError(Exception):
    pass


def parse_proxy(proxy_url: str) -> str:
    """校验代理 URL 合法性，返回原 URL（供 aiohttp 使用）。"""
    parsed = urlparse(proxy_url)
    if parsed.scheme not in SUPPORTED_SCHEMES:
        raise ProxyError(
            f"代理 scheme 不支持: {parsed.scheme!r}，支持: {sorted(SUPPORTED_SCHEMES)}"
        )
    if not parsed.hostname or not parsed.port:
        raise ProxyError(f"代理 URL 缺少 host/port: {proxy_url!r}")
    return proxy_url


def _make_connector(proxy_url: str):
    """socks5 需要 aiohttp_socks 的连接器；http(s) 用 aiohttp 原生 proxy 参数。"""
    scheme = urlparse(proxy_url).scheme
    if scheme in ("socks5", "socks5h"):
        from aiohttp_socks import ProxyConnector

        return ProxyConnector.from_url(proxy_url), None
    return None, proxy_url


async def _check(proxy_url: str) -> None:
    connector, proxy_param = _make_connector(proxy_url)
    timeout = aiohttp.ClientTimeout(total=_TIMEOUT_S)
    try:
        async with aiohttp.ClientSession(connector=connector, timeout=timeout) as s:
            async with s.get(_SELF_CHECK_URL, proxy=proxy_param) as r:
                if r.status != 200:
                    raise ProxyError(f"代理自检返回 HTTP {r.status}")
    except ProxyError:
        raise
    except Exception as e:
        raise ProxyError(f"代理自检失败（{proxy_url} -> {_SELF_CHECK_URL}）: {e}") from e


def check_proxy(proxy_url: str, demo: bool) -> None:
    """同步入口：校验格式 + 实际连通性。不通即 raise ProxyError。"""
    _ = demo  # demo 与实盘同公共端点；保留参数以备未来分端点自检
    parse_proxy(proxy_url)
    asyncio.run(_check(proxy_url))
