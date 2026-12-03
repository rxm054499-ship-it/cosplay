"""paper 账户：本地虚拟撮合，行情真实、资金虚拟，绝不接触私有接口。

用途：账户没有资金时观察策略完整行为（挂单 -> 成交 -> 加仓 -> 止盈/止损）。
安全：本模块不持有 `OkxRest`、不发送任何请求；行情仍由 Engine 走 OKX 公开接口。

撮合假设（只用于看效果，不能当回测结论）：
- 限价单被最新价或挂单之后形成的 1m K 线 high/low 触及即按挂价全额成交（maker 手续费）；
- 不模拟排队、部分成交、滑点与强平；
- 开平按 long_short_mode 语义由 posSide+买卖方向推导（long+sell=平多、short+buy=平空），
  平仓最多平掉现有持仓，无持仓的平仓单直接撤销。
"""

from __future__ import annotations

import time
from decimal import Decimal

from bigbi.data.instruments import Instrument, contracts_to_base, plain


class PaperError(Exception):
    pass


class PaperBroker:
    """与 `OkxRest` 只读账户接口同形的本地替身。"""

    def __init__(
        self,
        instruments: dict[str, Instrument],
        balance_usdt: float,
        *,
        maker_fee: float = 0.0,
    ):
        if not balance_usdt > 0:
            raise PaperError(f"paper 初始权益必须 > 0，收到 {balance_usdt}")
        if maker_fee < 0:
            raise PaperError(f"maker_fee 不得为负: {maker_fee}")
        self.instruments = instruments
        self.initial_balance = Decimal(str(balance_usdt))
        self.balance = Decimal(str(balance_usdt))  # 已实现权益（不含浮盈亏）
        self.maker_fee = Decimal(str(maker_fee))
        self._positions: dict[tuple[str, str], dict] = {}
        self._orders: dict[str, dict] = {}
        self._prices: dict[str, float] = {}
        self._seq = 0
        self.realized_pnl = Decimal(0)
        self.fees_paid = Decimal(0)
        self.fill_count = 0

    # --- 只读账户 ---

    def pos_mode(self) -> str:
        return "long_short_mode"

    def equity(self) -> float:
        return float(self.balance + self._unrealized())

    def usdt_equity(self) -> float:
        return self.equity()

    def _unrealized(self) -> Decimal:
        total = Decimal(0)
        for (symbol, side), pos in self._positions.items():
            price = self._prices.get(symbol)
            inst = self.instruments.get(symbol)
            if price is None or inst is None:
                continue
            base = contracts_to_base(pos["contracts"], inst)
            diff = Decimal(str(price)) - pos["avg"]
            total += diff * base * (1 if side == "long" else -1)
        return total

    def positions(self) -> list[dict]:
        rows: list[dict] = []
        for (symbol, side), pos in self._positions.items():
            if pos["contracts"] <= 0:
                continue
            rows.append(
                {
                    "instId": symbol,
                    "posSide": side,
                    "pos": plain(pos["contracts"]),
                    "avgPx": plain(pos["avg"]),
                }
            )
        return rows

    def summary(self) -> dict:
        """会话盈亏概览：权益、已实现/浮盈、手续费、持仓与挂单。"""
        unreal = self._unrealized()
        rows: list[dict] = []
        for (symbol, side), pos in self._positions.items():
            if pos["contracts"] <= 0:
                continue
            inst = self.instruments[symbol]
            base = contracts_to_base(pos["contracts"], inst)
            price = self._prices.get(symbol)
            upnl = None
            if price is not None:
                diff = Decimal(str(price)) - pos["avg"]
                upnl = float(diff * base * (1 if side == "long" else -1))
            rows.append(
                {
                    "symbol": symbol,
                    "side": side,
                    "contracts": plain(pos["contracts"]),
                    "avg_price": plain(pos["avg"]),
                    "last_price": price,
                    "unrealized_pnl": upnl,
                }
            )
        return {
            "initial_balance": float(self.initial_balance),
            "equity": float(self.balance + unreal),
            "realized_pnl": float(self.realized_pnl),
            "unrealized_pnl": float(unreal),
            "fees_paid": float(self.fees_paid),
            "fill_count": self.fill_count,
            "open_orders": len(self.pending_orders()),
            "positions": rows,
        }

    def pending_orders(self) -> list[dict]:
        rows: list[dict] = []
        for order in self._orders.values():
            if order["state"] not in ("live", "partially_filled"):
                continue
            rows.append(
                {
                    "instId": order["symbol"],
                    "ordId": order["ord_id"],
                    "side": order["ord_side"],
                    "posSide": order["pos_side"],
                    "sz": plain(order["contracts"]),
                    "px": plain(order["price"]),
                    "state": order["state"],
                    "reduceOnly": "true" if order["reduce_only"] else "false",
                }
            )
        return rows

    def order_status(self, inst_id: str, ord_id: str) -> dict:
        order = self._orders.get(ord_id)
        if order is None:
            raise PaperError(f"委托不存在: {inst_id}/{ord_id}")
        row = {"instId": inst_id, "ordId": ord_id, "state": order["state"]}
        if order["state"] == "filled":
            row["fillTime"] = str(order["fill_ts_ms"])
            row["avgPx"] = plain(order["fill_price"])
            row["accFillSz"] = plain(order["fill_contracts"])
            if order["fill_is_close"]:
                row["pnl"] = plain(order["fill_pnl"])
        return row

    # --- 下单 / 撤单 ---

    def place_order(
        self,
        *,
        inst_id: str,
        side: str,
        sz: str,
        px: str,
        reduce_only: bool,
        pos_side: str | None,
        post_only: bool = False,
    ) -> dict:
        inst = self.instruments.get(inst_id)
        if inst is None:
            raise PaperError(f"{inst_id} 缺少合约规格，拒绝下单")
        if pos_side not in ("long", "short"):
            raise PaperError(f"paper 仅支持 long_short_mode，posSide 非法: {pos_side!r}")
        if side not in ("buy", "sell"):
            raise PaperError(f"委托方向非法: {side!r}")
        contracts = Decimal(str(sz))
        price = Decimal(str(px))
        if not contracts.is_finite() or contracts <= 0:
            raise PaperError(f"张数必须 > 0: {sz!r}")
        if not price.is_finite() or price <= 0:
            raise PaperError(f"价格必须 > 0: {px!r}")

        # post_only：如果能立即成交就拒单（模拟 OKX 行为）
        if post_only:
            mark_price = self._prices.get(inst_id)
            if mark_price is not None:
                mark = Decimal(str(mark_price))
                if (side == "buy" and price >= mark) or (side == "sell" and price <= mark):
                    raise PaperError(
                        f"post_only 拒绝：{side} {price} 已触及当前价 {mark}"
                    )

        self._seq += 1
        ord_id = f"paper-{self._seq}"
        self._orders[ord_id] = {
            "ord_id": ord_id,
            "symbol": inst_id,
            "pos_side": pos_side,
            "ord_side": side,
            "contracts": contracts,
            "price": price,
            "reduce_only": bool(reduce_only),
            "state": "live",
            "created_ts_ms": int(time.time() * 1000),
            "fill_ts_ms": 0,
            "fill_price": Decimal(0),
            "fill_contracts": Decimal(0),
            "fill_pnl": Decimal(0),
            "fill_is_close": False,
        }
        return {"ordId": ord_id}

    def cancel_order(self, inst_id: str, ord_id: str) -> dict:
        order = self._orders.get(ord_id)
        if order is None:
            raise PaperError(f"委托不存在: {inst_id}/{ord_id}")
        if order["state"] == "live":
            order["state"] = "canceled"
        return {"ordId": ord_id}

    # --- 撮合 ---

    def mark(self, bars_by_symbol: dict[str, list[dict]], tickers: dict[str, float]) -> None:
        """用本轮行情推进虚拟账户：更新最新价，并让被触及的限价单成交。"""
        for symbol, price in tickers.items():
            self._prices[symbol] = float(price)
        for order in self._orders.values():
            if order["state"] != "live":
                continue
            if self._touched(order, bars_by_symbol.get(order["symbol"], [])):
                self._fill(order, int(time.time() * 1000))

    def _touched(self, order: dict, bars: list[dict]) -> bool:
        price = order["price"]
        buy = order["ord_side"] == "buy"
        last = self._prices.get(order["symbol"])
        if last is not None:
            if buy and Decimal(str(last)) <= price:
                return True
            if not buy and Decimal(str(last)) >= price:
                return True
        created = int(order["created_ts_ms"])
        for bar in bars[-30:]:
            # 只认挂单之后新开的 1m K 线，避免把挂单前的走势算成成交
            if int(bar["ts_ms"]) < created:
                continue
            if buy and Decimal(str(bar["low"])) <= price:
                return True
            if not buy and Decimal(str(bar["high"])) >= price:
                return True
        return False

    def _fill(self, order: dict, ts_ms: int) -> None:
        symbol = order["symbol"]
        inst = self.instruments[symbol]
        side = order["pos_side"]
        contracts = order["contracts"]
        price = order["price"]
        key = (symbol, side)

        # long_short_mode 的开平方向由 posSide + 买卖方向决定（long+sell=平多、
        # short+buy=平空），不能依赖 reduce_only 标志——executor 按 OKX 语义
        # 在 long_short_mode 下会把它剥离（Bug 1：平仓曾被误记成加仓）。
        is_close = (side == "long" and order["ord_side"] == "sell") or (
            side == "short" and order["ord_side"] == "buy"
        )
        if is_close:
            pos = self._positions.get(key)
            if pos is None or pos["contracts"] <= 0:
                order["state"] = "canceled"
                return
            qty = min(contracts, pos["contracts"])
            base = contracts_to_base(qty, inst)
            diff = (price - pos["avg"]) * base
            pnl = diff if side == "long" else -diff
            fee = base * price * self.maker_fee
            self.balance += pnl - fee
            self.realized_pnl += pnl
            self.fees_paid += fee
            pos["contracts"] -= qty
            if pos["contracts"] <= 0:
                self._positions.pop(key, None)
            contracts = qty
        else:
            pos = self._positions.get(key)
            if pos is None:
                self._positions[key] = {"contracts": contracts, "avg": price}
            else:
                total = pos["contracts"] + contracts
                pos["avg"] = (pos["avg"] * pos["contracts"] + price * contracts) / total
                pos["contracts"] = total
            fee = contracts_to_base(contracts, inst) * price * self.maker_fee
            self.balance -= fee
            self.fees_paid += fee
            pnl = Decimal(0)

        self.fill_count += 1
        order["state"] = "filled"
        order["fill_ts_ms"] = ts_ms
        order["fill_price"] = price
        order["fill_contracts"] = contracts
        order["fill_pnl"] = pnl
        order["fill_is_close"] = is_close
