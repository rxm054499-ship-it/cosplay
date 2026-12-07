"""每轮对账：把交易所原始持仓/挂单转换成决策快照结构，并做一致性校验。

异常不伪造数据：无法解释的字段直接 fail closed（本轮跳过）；可解释但可疑的状态则
暂停新开仓（仍允许减仓/平仓），并写告警日志（error_contract.md）。

白名单原则：本系统只操作配置内的 symbol。账户里其他标的的持仓/挂单（用户手动交易）
不计入决策快照，也不触发暂停，仅记入 `ignored` 供上层低频提示。
"""

from __future__ import annotations

import math
from dataclasses import dataclass, field
from decimal import Decimal, InvalidOperation

from bigbi.data.instruments import Instrument, contracts_to_base
from bigbi.live.executor import OpenOrderView


class ReconciliationError(Exception):
    pass


@dataclass
class ReconResult:
    balance_usdt: float
    positions: list[dict]
    open_orders: list[dict]
    order_views: list[OpenOrderView]
    entries_paused: bool
    anomalies: list[str] = field(default_factory=list)
    ignored: list[str] = field(default_factory=list)


def _decimal(value, label: str) -> Decimal:
    try:
        d = Decimal(str(value))
    except (InvalidOperation, TypeError, ValueError) as e:
        raise ReconciliationError(f"{label} 非法: {value!r}") from e
    if not d.is_finite():
        raise ReconciliationError(f"{label} 非法: {value!r}")
    return d


def _flag(value) -> bool:
    if isinstance(value, bool):
        return value
    text = str(value).strip().lower()
    if text in ("true", "1"):
        return True
    if text in ("false", "0", ""):
        return False
    raise ReconciliationError(f"reduceOnly 非法: {value!r}")


def _position_side(row: dict, pos_mode: str, contracts: Decimal) -> str:
    if pos_mode == "long_short_mode":
        pos_side = str(row.get("posSide", ""))
        if pos_side not in ("long", "short"):
            raise ReconciliationError(f"持仓 posSide 非法: {pos_side!r}")
        return pos_side
    if contracts > 0:
        return "long"
    if contracts < 0:
        return "short"
    raise ReconciliationError("net_mode 持仓数量为 0")


def _order_side_net(row: dict, reduce_only: bool) -> str:
    side = str(row.get("side", ""))
    if side not in ("buy", "sell"):
        raise ReconciliationError(f"挂单 side 非法: {side!r}")
    if side == "buy":
        return "short" if reduce_only else "long"
    return "long" if reduce_only else "short"


def reconcile(
    balance_usdt: float,
    positions_raw: list[dict],
    orders_raw: list[dict],
    *,
    symbols: list[str],
    instruments: dict[str, Instrument],
    pos_mode: str,
    algo_orders_raw: list[dict] | None = None,
) -> ReconResult:
    if not math.isfinite(balance_usdt) or balance_usdt <= 0:
        raise ReconciliationError(f"账户权益非法: {balance_usdt}")
    if pos_mode not in ("long_short_mode", "net_mode"):
        raise ReconciliationError(f"不支持的 posMode: {pos_mode!r}")

    anomalies: list[str] = []
    ignored: list[str] = []
    positions: list[dict] = []
    for row in positions_raw:
        symbol = str(row.get("instId", ""))
        contracts = _decimal(row.get("pos"), f"{symbol} 持仓 pos")
        if contracts == 0:
            continue
        inst = instruments.get(symbol)
        if inst is None:
            ignored.append(f"持仓不在配置/无规格: {symbol}")
            continue
        side = _position_side(row, pos_mode, contracts)
        entry = _decimal(row.get("avgPx"), f"{symbol} avgPx")
        if entry <= 0:
            raise ReconciliationError(f"{symbol} 持仓均价必须 > 0: {entry}")
        size = contracts_to_base(abs(contracts), inst)
        if size <= 0:
            raise ReconciliationError(f"{symbol} 持仓换算后数量为 0")
        positions.append(
            {
                "symbol": symbol,
                "side": side,
                "size": float(size),
                "entry_price": float(entry),
                # 开仓时间：Rust 用它回看峰值 ROE 做首档止盈判定与回撤保护（0=未知则关闭）。
                "opened_ms": int(row.get("cTime") or 0),
                # 实际开仓杠杆：Runner 的 ROE 峰值依赖它；缺失时 Rust 侧 fail closed。
                "leverage": float(row.get("lever") or 0),
            }
        )

    open_orders: list[dict] = []
    views: list[OpenOrderView] = []
    for row in orders_raw:
        state = str(row.get("state", ""))
        if state not in ("live", "partially_filled"):
            continue
        symbol = str(row.get("instId", ""))
        ord_id = str(row.get("ordId", ""))
        if not ord_id:
            raise ReconciliationError(f"{symbol} 挂单缺少 ordId")
        inst = instruments.get(symbol)
        if inst is None:
            ignored.append(f"挂单不在配置/无规格: {symbol}")
            continue
        contracts = _decimal(row.get("sz"), f"{symbol} 挂单 sz")
        if contracts <= 0:
            raise ReconciliationError(f"{symbol} 挂单张数必须 > 0: {contracts}")
        price = _decimal(row.get("px"), f"{symbol} 挂单 px")
        if price <= 0:
            raise ReconciliationError(f"{symbol} 挂单价必须 > 0: {price}")
        if pos_mode == "long_short_mode":
            # long/short 模式下 OKX 不接受（也可能不返回）reduceOnly：
            # 方向与持仓相反即为平仓单，必须在这里推导，否则会被当成加仓单。
            pos_side = str(row.get("posSide", ""))
            if pos_side not in ("long", "short"):
                raise ReconciliationError(f"挂单 posSide 非法: {pos_side!r}")
            exch_side = str(row.get("side", ""))
            if exch_side not in ("buy", "sell"):
                raise ReconciliationError(f"挂单 side 非法: {exch_side!r}")
            side = pos_side
            reduce_only = exch_side == ("sell" if pos_side == "long" else "buy")
        else:
            reduce_only = _flag(row.get("reduceOnly", "false"))
            side = _order_side_net(row, reduce_only)

        size = contracts_to_base(contracts, inst)
        if size <= 0:
            raise ReconciliationError(f"{symbol} 挂单换算后数量为 0")

        created_ms = int(row.get("cTime") or 0)
        cl_ord_id = str(row.get("clOrdId", ""))
        reason = cl_ord_id[5:] if cl_ord_id.startswith("bigbi") else ""
        open_orders.append(
            {
                "symbol": symbol,
                "side": side,
                "price": float(price),
                "size": float(size),
                "reduce_only": reduce_only,
                # 执行器把策略 reason 编码进 clOrdId；旧单/手工单为空。
                "reason": reason,
                "ts_ms": created_ms,
            }
        )
        views.append(
            OpenOrderView(
                ord_id=ord_id,
                symbol=symbol,
                side=side,
                reduce_only=reduce_only,
                price=price,
                contracts=contracts,
            )
        )

    # 未触发的条件止盈/止损单（algo）：与普通挂单一起进入决策快照，
    # 让 Rust 的 TP/SL 对账能看到交易所真实状态（避免重复补挂）。
    for row in algo_orders_raw or []:
        state = str(row.get("state", "live"))
        if state in ("canceled", "order_failed"):
            continue
        symbol = str(row.get("instId", ""))
        algo_id = str(row.get("algoId", ""))
        if not algo_id:
            raise ReconciliationError(f"{symbol} 条件单缺少 algoId")
        inst = instruments.get(symbol)
        if inst is None:
            ignored.append(f"条件单不在配置/无规格: {symbol}")
            continue
        contracts = _decimal(row.get("sz"), f"{symbol} 条件单 sz")
        if contracts <= 0:
            raise ReconciliationError(f"{symbol} 条件单张数必须 > 0: {contracts}")
        # conditional 用 tp/slTriggerPx；trigger 突破单用 triggerPx。
        trigger = (
            row.get("triggerPx")
            or row.get("tpTriggerPx")
            or row.get("slTriggerPx")
        )
        price = _decimal(trigger, f"{symbol} 条件单触发价")
        if price <= 0:
            raise ReconciliationError(f"{symbol} 条件单触发价必须 > 0: {price}")
        exch_side = str(row.get("side", ""))
        if exch_side not in ("buy", "sell"):
            raise ReconciliationError(f"条件单 side 非法: {exch_side!r}")
        if pos_mode == "long_short_mode":
            pos_side = str(row.get("posSide", ""))
            if pos_side not in ("long", "short"):
                raise ReconciliationError(f"条件单 posSide 非法: {pos_side!r}")
            side = pos_side
            reduce_only = exch_side == ("sell" if pos_side == "long" else "buy")
        else:
            reduce_only = _flag(row.get("reduceOnly", "true"))
            side = _order_side_net(row, reduce_only)

        size = contracts_to_base(contracts, inst)
        if size <= 0:
            raise ReconciliationError(f"{symbol} 条件单换算后数量为 0")

        created_ms = int(row.get("cTime") or 0)
        open_orders.append(
            {
                "symbol": symbol,
                "side": side,
                "price": float(price),
                "size": float(size),
                "reduce_only": reduce_only,
                "reason": "",
                "ts_ms": created_ms,
            }
        )
        views.append(
            OpenOrderView(
                ord_id=algo_id,
                symbol=symbol,
                side=side,
                reduce_only=reduce_only,
                price=price,
                contracts=contracts,
                algo=True,
            )
        )

    configured = set(symbols)
    for pos in positions:
        if pos["symbol"] not in configured:
            anomalies.append(f"持仓 symbol 未在配置中: {pos['symbol']}")

    return ReconResult(
        balance_usdt=balance_usdt,
        positions=positions,
        open_orders=open_orders,
        order_views=views,
        entries_paused=bool(anomalies),
        anomalies=anomalies,
        ignored=ignored,
    )
