"""订单执行器：Rust 意图 -> 撤/挂动作 -> 限速下发。

铁律（AGENTS.md §1）：Rust 产出的意图是原子结果，本模块只执行、不修补、不用旧意图替代。
- 只处理 `verdict=="PLACE"` 对应意图；BLOCK 一律不动已有挂单；
- `place` 不自动撤任何旧单；只有 Rust 显式 `cancel` 意图才撤单；
- 限价买价向上、卖价向下对齐 tick，市价单不对齐；缺合约规格即 fail closed。
"""

from __future__ import annotations

import time
from dataclasses import dataclass, field
from decimal import Decimal

from bigbi.data.instruments import Instrument, align_price, base_to_contracts, is_tradable_size, plain
from bigbi.log import Logger


class ExecutorError(Exception):
    pass


def _cl_ord_id(reason: str) -> str | None:
    """把策略 reason 编码进 OKX clOrdId，供对账后识别本策略挂单。

    OKX 只允许字母数字；去掉分隔符后加 `bigbi` 前缀。
    对账时反过来去掉前缀即可恢复 `band...` reason。
    """
    cleaned = "".join(ch for ch in reason if ch.isalnum())
    if not cleaned:
        return None
    return ("bigbi" + cleaned)[:32]


@dataclass(frozen=True)
class OpenOrderView:
    ord_id: str
    symbol: str
    side: str  # long | short（持仓方向）
    reduce_only: bool
    price: Decimal
    contracts: Decimal
    # True = 交易所条件单（algo），撤单要走 cancel-algos。
    algo: bool = False


@dataclass(frozen=True)
class CancelAction:
    ord_id: str
    symbol: str
    algo: bool = False


@dataclass(frozen=True)
class PlaceAction:
    intent: dict
    symbol: str
    side: str  # long | short
    ord_side: str  # buy | sell
    pos_side: str | None  # long_short_mode 必填；net_mode 为 None
    price: Decimal
    contracts: Decimal
    reduce_only: bool
    # limit | market | algo_tp | algo_tp_limit | algo_sl | trigger
    # （条件单/触发单的 price 字段是触发价；algo_tp_limit 触发后按该价限价成交）
    order_type: str = "limit"


@dataclass
class Plan:
    cancels: list[CancelAction] = field(default_factory=list)
    places: list[PlaceAction] = field(default_factory=list)
    skipped: list[dict] = field(default_factory=list)
    # 单条意图被隔离跳过的明细（不影响同批其余意图）
    errors: list[dict] = field(default_factory=list)


# 当前无策略；市价开仓一律拒绝，新策略如需 taker 入场必须显式登记 reason。
_MARKET_ENTRY_REASONS = {"btp1predentry"}


def _order_side(side: str, reduce_only: bool) -> str:
    """持仓方向 + 是否减仓 -> 交易所买卖方向。"""
    if side == "long":
        return "sell" if reduce_only else "buy"
    if side == "short":
        return "buy" if reduce_only else "sell"
    raise ExecutorError(f"未知持仓方向: {side!r}")


def build_plan(
    intents: list[dict],
    open_orders: list[OpenOrderView],
    instruments: dict[str, Instrument],
    pos_mode: str,
) -> Plan:
    if pos_mode not in ("long_short_mode", "net_mode"):
        raise ExecutorError(f"不支持的 posMode: {pos_mode!r}")

    plan = Plan()
    for intent in intents:
        # 单条意图失败只隔离该条，继续执行其余意图（避免一条坏单拖垮整批委托）。
        try:
            _plan_intent(intent, open_orders, instruments, pos_mode, plan)
        except Exception as e:  # noqa: BLE001 - 隔离边界，异常类型需原样记录
            plan.errors.append(
                {
                    "symbol": str(intent.get("symbol", "")),
                    "side": intent.get("side"),
                    "reason": intent.get("reason"),
                    "error_type": type(e).__name__,
                    "error": str(e),
                }
            )

    # 同一张单可能被多个意图命中：按 ord_id 去重，保持出现顺序
    seen: set[str] = set()
    unique: list[CancelAction] = []
    for cancel in plan.cancels:
        if cancel.ord_id in seen:
            continue
        seen.add(cancel.ord_id)
        unique.append(cancel)
    plan.cancels = unique
    return plan


def _plan_intent(
    intent: dict,
    open_orders: list[OpenOrderView],
    instruments: dict[str, Instrument],
    pos_mode: str,
    plan: Plan,
) -> None:
    action = intent.get("action")
    if action == "cancel":
        # 撤单意图携带被撤单的方向 / 触发价 / 数量：Rust 已按这三元组定位目标，
        # 交易所回报不带策略 reason，不能再依赖 reason 匹配。
        if intent.get("order_type") != "limit":
            raise ExecutorError(f"意图违反契约（cancel 只支持 limit）: {intent}")
        symbol = str(intent["symbol"])
        side = str(intent["side"])
        if side not in ("long", "short"):
            raise ExecutorError(f"{symbol} 撤单意图方向非法: {side!r}")
        inst = instruments.get(symbol)
        if inst is None:
            raise ExecutorError(f"{symbol} 缺少合约规格，拒绝撤单（fail closed）")
        ref_price = float(intent.get("price") or 0.0)
        ref_size = float(intent.get("size") or 0.0)
        ref_contracts = (
            base_to_contracts(Decimal(str(ref_size)), inst) if ref_size > 0 else None
        )
        price_tol = max(abs(ref_price) * 1e-9, float(inst.tick_sz) * 1.5)
        for order in open_orders:
            if (
                order.symbol != symbol
                or order.side != side
                or order.reduce_only != bool(intent.get("reduce_only", False))
            ):
                continue
            if ref_price > 0 and abs(float(order.price) - ref_price) > price_tol:
                continue
            if ref_contracts is not None and abs(order.contracts - ref_contracts) > max(
                ref_contracts * Decimal("0.01"), Decimal("0")
            ):
                continue
            plan.cancels.append(
                CancelAction(ord_id=order.ord_id, symbol=symbol, algo=order.algo)
            )
        return
    order_type = str(intent.get("order_type", "limit"))
    if action != "place" or order_type not in (
        "limit",
        "market",
        "algo_tp",
        "algo_tp_limit",
        "algo_sl",
        "trigger",
    ):
        raise ExecutorError(
            f"意图违反契约（只支持 place/cancel + limit/market/algo_tp/algo_tp_limit/algo_sl/trigger）: "
            f"{intent}"
        )
    symbol = str(intent["symbol"])
    side = str(intent["side"])
    reduce_only = bool(intent["reduce_only"])
    if order_type in ("algo_tp", "algo_tp_limit", "algo_sl") and not reduce_only:
        raise ExecutorError(f"条件止盈止损只允许 reduce_only: {intent}")
    if order_type == "trigger" and reduce_only:
        raise ExecutorError(f"突破触发单只用于入场，不允许 reduce_only: {intent}")
    if order_type == "market" and not reduce_only:
        reason_key = "".join(ch for ch in str(intent.get("reason", "")) if ch.isalnum())
        if reason_key not in _MARKET_ENTRY_REASONS:
            raise ExecutorError(f"市价开仓未获策略许可: {intent}")
    inst = instruments.get(symbol)
    if inst is None:
        raise ExecutorError(f"{symbol} 缺少合约规格，拒绝下单（fail closed）")

    try:
        size = Decimal(str(intent["size"]))
        raw_price = Decimal(str(intent["price"]))
    except Exception as e:
        raise ExecutorError(f"{symbol} 意图数值非法: {intent}") from e

    contracts = base_to_contracts(size, inst)
    if not is_tradable_size(contracts, inst):
        plan.skipped.append(
            {
                "symbol": symbol,
                "side": side,
                "reason": "below_min_size",
                "contracts": str(contracts),
                "min_sz": str(inst.min_sz),
            }
        )
        return

    ord_side = _order_side(side, reduce_only)
    # 市价单不下 px；保留原始参考价仅用于日志/记账，不做 tick 对齐。
    if order_type in ("algo_tp", "algo_tp_limit", "algo_sl", "trigger") and not (
        raw_price > 0
    ):
        raise ExecutorError(f"{symbol} {order_type} 缺少触发价: {intent}")
    price = (
        raw_price
        if order_type == "market"
        else align_price(raw_price, inst, "up" if ord_side == "buy" else "down")
    )

    plan.places.append(
        PlaceAction(
            intent=intent,
            symbol=symbol,
            side=side,
            ord_side=ord_side,
            pos_side=side if pos_mode == "long_short_mode" else None,
            price=price,
            contracts=contracts,
            reduce_only=reduce_only,
            order_type=order_type,
        )
    )


def _place_priority(place: PlaceAction) -> int:
    """同一批次内的执行顺序：先保止损，再保其它平仓单，最后才是新开仓。

    批次预算（order_batch_max_orders）与 churn_gate 都可能丢弃靠后的委托，
    止损不能被前面的止盈/开仓挤掉。
    """
    if place.order_type == "algo_sl":
        return 0
    if place.reduce_only:
        return 1
    return 2


@dataclass
class ExecResult:
    canceled: int = 0
    placed: int = 0
    skipped: list[dict] = field(default_factory=list)
    errors: list[str] = field(default_factory=list)
    placed_events: list[dict] = field(default_factory=list)
    # 下单失败明细（把 symbol/side 回传给日志层，避免失败单被显示成“未成交”）
    failed_events: list[dict] = field(default_factory=list)


class Executor:
    def __init__(
        self,
        rest,
        instruments: dict[str, Instrument],
        pos_mode: str,
        live,
        journal,
        log: Logger,
        *,
        dry_run: bool = False,
    ):
        self.rest = rest
        self.instruments = instruments
        self.pos_mode = pos_mode
        self.live = live
        self.journal = journal
        self.log = log
        self.dry_run = dry_run
        self._last_place_ms: dict[str, int] = {}

    def execute(self, plan: Plan, now_ms: int) -> ExecResult:
        result = ExecResult(skipped=list(plan.skipped))
        # build_plan 隔离掉的坏意图：只告警，不阻断同批其余委托。
        for err in plan.errors:
            msg = (
                f"意图隔离 {err.get('symbol') or '-'}/"
                f"{err.get('reason') or '-'} ({err.get('error_type')}): {err.get('error')}"
            )
            result.errors.append(msg)
            self.log.warn("executor", msg)
        budget = self.live.order_batch_max_orders
        interval_s = self.live.order_batch_interval_ms / 1000.0

        actions = 0
        for cancel in plan.cancels:
            if actions >= budget:
                result.skipped.append(
                    {"reason": "batch_budget", "ord_id": cancel.ord_id}
                )
                continue
            actions += 1
            if self.dry_run:
                self.log.trade(
                    "executor", f"DRY-RUN 撤单 {cancel.symbol} ordId={cancel.ord_id}"
                    + (" (algo)" if cancel.algo else "")
                )
            else:
                try:
                    if cancel.algo:
                        self.rest.cancel_algo_order(cancel.symbol, cancel.ord_id)
                    else:
                        self.rest.cancel_order(cancel.symbol, cancel.ord_id)
                except Exception as e:
                    result.errors.append(f"cancel {cancel.symbol}/{cancel.ord_id}: {e}")
                    self.log.error(
                        "executor", f"撤单失败 {cancel.symbol} ordId={cancel.ord_id}: {e}"
                    )
                    continue
                result.canceled += 1
                self.journal.append(
                    {
                        "type": "order_canceled",
                        "symbol": cancel.symbol,
                        "ord_id": cancel.ord_id,
                    }
                )
                self.log.trade("executor", f"撤单 {cancel.symbol} ordId={cancel.ord_id}")
            if interval_s > 0:
                time.sleep(interval_s)

        for place in sorted(plan.places, key=_place_priority):
            if actions >= budget:
                result.skipped.append(
                    {
                        "reason": "batch_budget",
                        "symbol": place.symbol,
                        "side": place.side,
                    }
                )
                continue
            key = f"{place.symbol}|{place.side}|{place.order_type}"
            last = self._last_place_ms.get(key, 0)
            if last and now_ms - last < self.live.order_churn_min_interval_ms:
                result.skipped.append(
                    {"reason": "churn_gate", "symbol": place.symbol, "side": place.side}
                )
                continue
            actions += 1

            is_market = place.order_type == "market"
            is_algo = place.order_type in ("algo_tp", "algo_tp_limit", "algo_sl")
            is_trigger = place.order_type == "trigger"
            price_s = plain(place.price)
            px_arg = None if is_market else price_s
            sz_s = plain(place.contracts)
            reason = str(place.intent.get("reason", ""))
            cl_ord_id = _cl_ord_id(reason) if not is_algo and not is_trigger else None
            if self.dry_run:
                self.log.trade(
                    "executor",
                    f"DRY-RUN 挂单 {place.symbol} {place.side} {place.ord_side} "
                    f"{place.order_type} px={price_s} sz={sz_s}张 reduce_only={place.reduce_only} "
                    f"reason={reason}",
                )
                self._last_place_ms[key] = now_ms
                continue

            # BTP1 每个信号的自适应杠杆不同：下单前把该杠杆真实下发并回读校验。
            # 这只是执行前置 I/O，不修改 Rust 产出的意图本身。
            if (
                not place.reduce_only
                and place.order_type in ("limit", "market")
                and reason.startswith("btp1_")
            ):
                try:
                    lev = float(place.intent.get("leverage") or 0.0)
                except (TypeError, ValueError):
                    lev = 0.0
                setter = getattr(self.rest, "set_leverage", None)
                if lev > 0 and setter is not None:
                    try:
                        setter(
                            place.symbol,
                            lev,
                            self.live.margin_mode,
                            pos_mode=self.pos_mode,
                        )
                        reader = getattr(self.rest, "leverage_of", None)
                        if reader is not None:
                            got = reader(place.symbol, self.live.margin_mode)
                            if not got or any(abs(float(v) - lev) > 1e-9 for v in got):
                                raise ExecutorError(
                                    f"{place.symbol} 杠杆未生效：期望 {lev:g}x，"
                                    f"交易所返回 {got}"
                                )
                    except Exception as e:  # noqa: BLE001 - 前置 I/O 失败即不下单
                        result.errors.append(f"leverage {place.symbol}: {e}")
                        result.failed_events.append(
                            {
                                "symbol": place.symbol,
                                "side": place.side,
                                "error": str(e),
                            }
                        )
                        self.log.error(
                            "executor", f"BTP1 杠杆设置失败 {place.symbol}: {e}"
                        )
                        continue

            # long_short_mode 用 posSide 表达平仓，不再传 reduceOnly（OKX 语义）
            rest_reduce_only = place.reduce_only and self.pos_mode == "net_mode"
            try:
                if is_algo:
                    resp = self.rest.place_algo_order(
                        inst_id=place.symbol,
                        side=place.ord_side,
                        sz=sz_s,
                        trigger_px=price_s,
                        kind=(
                            "tp"
                            if place.order_type in ("algo_tp", "algo_tp_limit")
                            else "sl"
                        ),
                        pos_side=place.pos_side,
                        reduce_only=rest_reduce_only,
                        # 限价止盈：触发后按触发价挂限价单，不吃滑点；
                        # 止损保持 -1（触发后市价离场）。
                        order_px=(
                            price_s if place.order_type == "algo_tp_limit" else None
                        ),
                    )
                elif is_trigger:
                    # Z 策略入场：突破触发价才进场（orderPx=-1 触发后市价成交）。
                    resp = self.rest.place_trigger_order(
                        inst_id=place.symbol,
                        side=place.ord_side,
                        sz=sz_s,
                        trigger_px=price_s,
                        pos_side=place.pos_side,
                        reduce_only=rest_reduce_only,
                    )
                else:
                    resp = self.rest.place_order(
                        inst_id=place.symbol,
                        side=place.ord_side,
                        sz=sz_s,
                        px=px_arg,
                        reduce_only=rest_reduce_only,
                        pos_side=place.pos_side,
                        ord_type=place.order_type,
                        cl_ord_id=cl_ord_id,
                    )
            except Exception as e:
                if not is_algo:
                    result.errors.append(f"place {place.symbol}/{place.side}: {e}")
                    result.failed_events.append(
                        {"symbol": place.symbol, "side": place.side, "error": str(e)}
                    )
                    self.log.error(
                        "executor",
                        f"挂单失败 {place.symbol} {place.side} px={price_s} sz={sz_s}: {e}",
                    )
                    self.journal.append(
                        {
                            "type": "order_failed",
                            "symbol": place.symbol,
                            "side": place.side,
                            "reduce_only": place.reduce_only,
                            "price": price_s,
                            "contracts": sz_s,
                            "reason": reason,
                            "error": str(e),
                        }
                    )
                    continue
                # 条件单失败 → 降级为同价位的普通 reduce_only 限价单，绝不留裸仓。
                self.log.warn(
                    "executor",
                    f"条件单挂单失败，降级普通限价单 {place.symbol} {place.side} "
                    f"px={price_s} sz={sz_s}: {e}",
                )
                try:
                    resp = self.rest.place_order(
                        inst_id=place.symbol,
                        side=place.ord_side,
                        sz=sz_s,
                        px=px_arg,
                        reduce_only=rest_reduce_only,
                        pos_side=place.pos_side,
                        ord_type="limit",
                    )
                except Exception as e2:
                    result.errors.append(
                        f"place {place.symbol}/{place.side}: {e} / fallback: {e2}"
                    )
                    result.failed_events.append(
                        {
                            "symbol": place.symbol,
                            "side": place.side,
                            "error": f"{e} / fallback: {e2}",
                        }
                    )
                    self.log.error(
                        "executor",
                        f"条件单与降级限价单均失败 {place.symbol} {place.side} "
                        f"px={price_s} sz={sz_s}: {e2}",
                    )
                    continue

            ord_id = str(resp.get("algoId") or resp.get("ordId") or "")
            if not ord_id:
                result.errors.append(f"place {place.symbol}: 响应缺少 ordId/algoId")
                result.failed_events.append(
                    {
                        "symbol": place.symbol,
                        "side": place.side,
                        "error": f"响应缺少 ordId/algoId: {resp}",
                    }
                )
                self.log.error("executor", f"挂单响应缺少 ordId/algoId: {resp}")
                continue

            self._last_place_ms[key] = now_ms
            result.placed += 1
            event = {
                "type": "order_placed",
                "symbol": place.symbol,
                "side": place.side,
                "ord_id": ord_id,
                "reduce_only": place.reduce_only,
                "price": price_s,
                "contracts": sz_s,
                "reason": reason,
                "order_type": place.order_type,
                "algo": is_algo or is_trigger,
                "signals": place.intent.get("signals") or [],
            }
            self.journal.append(event)
            result.placed_events.append(event)
            self.log.trade(
                "executor",
                f"挂单成功 {place.symbol} {place.side} {place.ord_side} "
                f"{place.order_type} px={price_s} sz={sz_s}张 id={ord_id} reason={reason}",
            )
            if interval_s > 0:
                time.sleep(interval_s)

        for item in result.skipped:
            self.log.warn("executor", f"跳过: {item}")
        return result
