"""range_watch 预算管理。

AGENTS.md §0 约束：非 demo 账户下仍由调用方自行禁止任何委托操作；
本模块只负责计算保证金上限，不做委托决策。
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from datetime import datetime, timezone


@dataclass
class Budget:
    """当前周期的预算快照（只读计算结果）。"""

    avail_usdt: float           # /account/balance 的 availEq
    total_strategy_usdt: float  # = avail_usdt × strategy_budget_pct%
    per_trade_usdt: float       # = total_strategy_usdt × per_trade_pct%
    reserve_usdt: float         # = per_trade_usdt × reserve_fee_pct%
    safe_per_trade_usdt: float  # = per_trade_usdt − reserve_usdt（真正可用的保证金）
    account: str
    demo: bool
    ts_iso: str

    def to_dict(self) -> dict:
        return {
            "avail_usdt": self.avail_usdt,
            "total_strategy_usdt": self.total_strategy_usdt,
            "per_trade_usdt": self.per_trade_usdt,
            "reserve_usdt": self.reserve_usdt,
            "safe_per_trade_usdt": self.safe_per_trade_usdt,
            "account": self.account,
            "demo": self.demo,
            "ts_iso": self.ts_iso,
        }

    def __str__(self) -> str:
        return (
            f"Budget({self.account}, demo={str(self.demo).upper()}) "
            f"avail={self.avail_usdt:.2f} "
            f"strategy={self.total_strategy_usdt:.2f} "
            f"per_trade={self.per_trade_usdt:.2f} "
            f"safe={self.safe_per_trade_usdt:.2f}"
        )


def compute_budget(
    avail_usdt: float,
    strategy_budget_pct: float,
    per_trade_pct: float,
    reserve_fee_pct: float,
    account_name: str,
    demo: bool,
) -> Budget:
    """纯函数：给定可用权益 + 参数 → Budget 快照。

    可用权益 ≤ 0 时 fail closed：per_trade 也返回 0，由调用方决定是否跳过开仓。
    """
    if avail_usdt <= 0:
        return Budget(
            avail_usdt=0.0,
            total_strategy_usdt=0.0,
            per_trade_usdt=0.0,
            reserve_usdt=0.0,
            safe_per_trade_usdt=0.0,
            account=account_name,
            demo=demo,
            ts_iso=datetime.now(timezone.utc).isoformat(),
        )
    total = avail_usdt * (strategy_budget_pct / 100.0)
    per_trade = total * (per_trade_pct / 100.0)
    reserve = per_trade * (reserve_fee_pct / 100.0)
    return Budget(
        avail_usdt=avail_usdt,
        total_strategy_usdt=total,
        per_trade_usdt=per_trade,
        reserve_usdt=reserve,
        safe_per_trade_usdt=max(0.0, per_trade - reserve),
        account=account_name,
        demo=demo,
        ts_iso=datetime.now(timezone.utc).isoformat(),
    )


def budget_to_json(b: Budget) -> str:
    return json.dumps(b.to_dict(), ensure_ascii=False)
