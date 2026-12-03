"""range_watch 私有账户查询层。

薄封装 bigbi.okx_rest.OkxRest：负责从 OKX 私有接口取可用权益 + 当前持仓，
供 runner 刷新预算 + 持仓闸门（max_positions）。绝不发起委托。
"""

from __future__ import annotations

from dataclasses import dataclass
from datetime import datetime, timezone
from typing import TYPE_CHECKING

from bigbi.config.keys import load_api_keys
from bigbi.okx_rest import OkxRest, OkxApiError

if TYPE_CHECKING:
    from .config import RangeWatchConfig


@dataclass
class AccountSnapshot:
    """账户快照（单次 REST 调用口径）。"""

    avail_usdt: float       # detail.availEq — 已扣持仓/挂单冻结
    eq_usdt: float           # detail.eq — 账户总权益（含持仓浮动盈亏）
    positions: list[dict]    # OkxRest.positions() 原始数据
    pending_orders: list[dict]  # OkxRest.pending_orders() 原始数据
    ts_iso: str
    account: str
    demo: bool

    @property
    def n_positions(self) -> int:
        """当前持仓数量（OKX 可能返回零仓位，过滤一下）。"""
        return sum(
            1 for p in self.positions
            if float(p.get("pos", "0") or "0") != 0
        )


def create_rest(cfg: "RangeWatchConfig") -> OkxRest:
    """从配置 + api-keys.json 构建 OkxRest 实例。"""
    # OkxRest 需要的 live 对象只访问 .demo / .proxy / .api_keys_ref / .account_name，
    # 用简单对象桥接即可。
    class _LiveProxy:
        __slots__ = ("demo", "proxy", "api_keys_ref", "account_name")

        def __init__(self, cfg: "RangeWatchConfig"):
            self.demo = cfg.live.demo
            self.proxy = cfg.live.proxy
            self.api_keys_ref = cfg.live.api_keys_ref
            self.account_name = cfg.account_name

    live_proxy = _LiveProxy(cfg)
    keys = load_api_keys(live_proxy)
    return OkxRest(live_proxy, keys.api_key, keys.secret, keys.passphrase)


def refresh_account(rest: OkxRest, account_name: str, demo: bool) -> AccountSnapshot | None:
    """读一次账户。任何失败返回 None（fail closed，不用旧快照做预算）。"""
    try:
        eq, avail = rest.usdt_equity_and_available()
        positions = rest.positions()
        pending = rest.pending_orders()
    except (OkxApiError, Exception) as e:
        print(f"[range_watch] 账户刷新失败: {e}")
        return None

    return AccountSnapshot(
        avail_usdt=avail,
        eq_usdt=eq,
        positions=positions,
        pending_orders=pending,
        ts_iso=datetime.now(timezone.utc).isoformat(),
        account=account_name,
        demo=demo,
    )
