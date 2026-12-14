"""WebSocket 实时行情与每秒 Rust 决策循环。

所有账户（demo 或实盘）都经 Executor 真正执行 Rust 意图。
AGENTS.md §0 约束 AI/自动化路径，不约束代码本身。
"""

from __future__ import annotations

import json
import time
from datetime import datetime, timedelta, timezone
from decimal import Decimal

from bigbi.config.keys import load_api_keys
from bigbi.config.schema import WARMUP_BARS, Config
from bigbi.data.candles import cache_dir, get_bars, merge, save_cache, ts_to_str
from bigbi.data.instruments import Instrument, contracts_to_base, load_instruments
from bigbi.data.price_samples import SecondPriceStore
from bigbi.live.band_state import BandStateStore
from bigbi.live.btp1_state import Btp1StateStore
from bigbi.live.strategy_positions import StrategyPositionStore
from bigbi.live.executor import Executor, build_plan
from bigbi.live.journal import Journal
from bigbi.live.reconciler import ReconResult, reconcile
from bigbi.log import Logger, fmt_price
from bigbi.okx_rest import OkxRest, fetch_position_tiers, fetch_recent
from bigbi.okx_ws import OkxWs
from bigbi.proxy import ProxyError, check_proxy

_MAX_BARS = 7200
_HOUR_MS = 3_600_000
# 预备清算时刻（本地时间第几分钟）：K3 收盘前 4 分钟，此时入场窗口（+46m）与
# 统计窗口（+44m）都已收齐，下一轮窗口（+31m）还有 35 分钟才开始。
SETTLEMENT_PREVIEW_MINUTE = 56
_CST = timezone(timedelta(hours=8))


def _hhmm_local(ms: int) -> str:
    """毫秒时间戳 → 本地（UTC+8）HH:MM，与 Rust 日志口径一致。"""
    return datetime.fromtimestamp(ms / 1000, _CST).strftime("%H:%M")


class Engine:
    def __init__(
        self,
        config: Config,
        *,
        interval_s: float = 1.0,
        symbols: list[str] | None = None,
    ):
        self.config = config
        self.live = config.live
        self.interval_s = max(1.0, float(interval_s))
        self.symbols = symbols or config.whitelisted_symbols()
        self.account_name = self.live.account_name
        self.log = Logger(self.account_name, self.live.log_level)
        self._bars: dict[str, list[dict]] = {}
        self._instruments: dict[str, Instrument] = {}
        self._samples = SecondPriceStore(self.account_name, self.symbols)
        self._ws = OkxWs(self.live, self._samples.on_trade, self._ws_status)
        self._last_candle_refresh = 0.0
        self._last_account_refresh = 0.0
        # 账户读取失败退避：连续失败时按 1→2→4→8→15s 重试，避免每秒刷屏与打爆接口。
        self._account_fail_count = 0
        self._account_retry_delay = 0.0
        self._account_next_attempt = 0.0
        self._last_status_log = 0.0
        # 周期结算：每个整点两次日志（HH:56 预备 / HH:00 完成）。状态只用于防重打。
        self._settle_preview_anchor = 0
        self._settled_final_anchor = -1
        self._account: ReconResult | None = None
        # 最新一次 /account/balance 的可用权益（availEq），用于 Rust 保证金上限。
        self._available_usdt = 0.0
        # 最新一次 /account/balance 的账户权益（USDT），仅用于启动与状态展示。
        self._balance_usdt = 0.0
        self._last_intents = ""
        self._last_trace: dict[str, tuple[str, ...]] = {}
        self._equity_peak = 0.0
        self._budget_base = 0.0
        self._daily_peak = 0.0       # 日内最高权益（UTC）
        self._daily_date = ""        # 当前 UTC 日期，每天 00:00 自动重置 _daily_peak
        self._daily_paused = False   # 日内回撤触发后暂停新开仓，次日自动恢复
        self._pos_mode = ""
        self._journal = Journal(self.log.base)
        self._band_state = BandStateStore(self.log.base)
        self._btp1_state = Btp1StateStore(self.log.base)
        self._strategy_positions = StrategyPositionStore(self.log.base)
        self._ledger_warnings: list[str] = []

        self._btp1_symbols = [
            symbol
            for symbol in self.symbols
            if (
                (group := self.config.group_of(symbol)) is not None
                and group.btp1 is not None
                and group.btp1.enabled
            )
        ]
        # 仓位档位（MMR / 最大杠杆）：BTP1 按信号自适应杠杆时使用；取不到即不入场。
        self._mmr_tiers: dict[str, list[dict]] = {}
        self._executor: Executor | None = None
        # 本进程刚发出、交易所快照尚未回显的挂单：注入快照防止重复下单。
        self._local_orders: dict[str, dict] = {}
        # 刚成功发出的市价开仓（symbol|side|reason → ts_ms）：快照回显前不重复执行。
        self._entry_guard: dict[str, int] = {}
        # 白名单外持仓/挂单：只在集合变化时提示一次，避免每轮刷屏。
        self._last_ignored: list[str] = []
        # 最近开仓成交（用于「同一路径冷却 N 分钟」）：限频刷新，只保留最近一小时。
        self._recent_fills: list[dict] = []
        self._btp1_seen_fills: set[str] = set()
        self._fills_refresh_ms = 0
        # 引擎启动时间戳（ms），Rust 用它判断"引擎重启后初始冷却"。
        self._boot_ms = int(time.time() * 1000)
        # 各信号源历史胜率 / 盈亏比 / 样本数（启动统计后透传给 Rust 做凯利增幅）。
        self._signal_stats: dict[str, list[float]] = {}

    def _ws_status(self, level: str, message: str) -> None:
        getattr(self.log, level if level in ("info", "warn", "error") else "info")("ws", message)

    def _exclude_missing_instruments(self, instruments: dict) -> None:
        missing = [s for s in self.symbols if s not in instruments]
        for symbol in missing:
            self.log.error(
                "boot",
                f"{symbol} 在合约池中不存在或非 live（demo={self.live.demo}），已排除",
            )
        self.symbols = [s for s in self.symbols if s in instruments]
        if not self.symbols:
            raise RuntimeError("所有 symbol 的合约规格均不可用，拒绝启动")

    def _boot(self) -> OkxRest:
        from bigbi import bigbi_rust  # noqa: F401 — 启动时确认 Rust 决策扩展可用
        from bigbi.okx_rest import set_raw_logger

        set_raw_logger(self.log)
        mode = "decision-execute" + ("(demo)" if self.live.demo else "(LIVE)")
        self.log.info(
            "boot",
            f"bigbi v0.1.0 | account={self.account_name} | exchange={self.live.exchange} "
            f"| demo={str(self.live.demo).upper()} | mode={mode}",
        )
        try:
            check_proxy(self.live.proxy, self.live.demo)
        except ProxyError as e:
            raise RuntimeError(f"proxy self-check FAILED: {e}") from e
        self.log.info("boot", f"proxy self-check ................ OK ({self.live.proxy})")

        keys = load_api_keys(self.live)
        rest = OkxRest(self.live, keys.api_key, keys.secret, keys.passphrase)
        instruments = load_instruments(
            self.symbols, self.live.proxy, demo=self.live.demo, skip_missing=True
        )
        self._exclude_missing_instruments(instruments)
        self._instruments = instruments
        self._load_mmr_tiers()
        self._pos_mode = rest.pos_mode()
        # 配置杠杆必须真实下发到交易所；不一致就拒绝启动，绝不"只用于计算"。
        self._apply_leverage(rest)
        self._executor = Executor(
            rest,
            self._instruments,
            self._pos_mode,
            self.live,
            self._journal,
            self.log,
            dry_run=False,  # 永远执行委托（AGENTS.md §0 约束 AI，不约束代码）
        )
        for symbol, inst in instruments.items():
            self.log.info(
                "boot",
                f"{symbol} ctVal={inst.ct_val} lotSz={inst.lot_sz} "
                f"minSz={inst.min_sz} tickSz={inst.tick_sz} maxLever={inst.max_lever}",
            )
        return rest

    def _load_mmr_tiers(self) -> None:
        """拉取 BTP1 币种的仓位档位（MMR / 最大杠杆）。

        取不到就留空：Rust 侧会按 fail closed 拒绝 BTP1 入场，绝不用猜的默认值。
        """
        for symbol in self._btp1_symbols:
            inst = self._instruments.get(symbol)
            if inst is None:
                continue
            try:
                rows = fetch_position_tiers(
                    symbol,
                    self.live.margin_mode,
                    self.live.proxy,
                    demo=self.live.demo,
                )
            except Exception as e:  # noqa: BLE001 - I/O 失败按 fail closed 处理
                self._mmr_tiers[symbol] = []
                self.log.error(
                    "boot", f"{symbol} 仓位档位读取失败，BTP1 将不入场: {e}"
                )
                continue
            tiers: list[dict] = []
            for row in rows:
                try:
                    max_sz = Decimal(str(row["maxSz"]))
                    mmr = float(row["mmr"])
                    max_lever = float(row["maxLever"])
                except (KeyError, TypeError, ValueError):
                    continue
                if not max_sz.is_finite() or max_sz <= 0:
                    continue
                if not (mmr >= 0.0 and max_lever >= 1.0):
                    continue
                tiers.append(
                    {
                        "max_base": float(max_sz * inst.ct_val),
                        "mmr": mmr,
                        "max_lever": max_lever,
                    }
                )
            tiers.sort(key=lambda t: t["max_base"])
            if not tiers:
                self.log.error("boot", f"{symbol} 仓位档位为空，BTP1 将不入场")
            self._mmr_tiers[symbol] = tiers

    def _load_signal_stats(self) -> None:
        """启动统计各信号源历史胜率（Rust 回测回放），供信号层凯利增幅使用。

        失败不影响交易：没有统计 = 不增幅（Rust 侧绝不填默认胜率）。
        """
        from bigbi.signal_stats import load_or_compute

        try:
            self._signal_stats = load_or_compute(self.config, self.symbols, self.log)
        except Exception as e:  # noqa: BLE001 - 统计失败只降级为不增幅
            self._signal_stats = {}
            self.log.warn("signal", f"信号胜率统计失败，本次启动不增幅: {e}")
            return
        if not self._signal_stats:
            self.log.warn("signal", "信号胜率样本不足（<20 笔或无成交），本次启动不增幅")

    def _apply_leverage(self, rest: OkxRest) -> None:
        """逐币种下发配置杠杆并回读校验；任何不一致都拒绝启动（fail closed）。"""
        mgn_mode = self.live.margin_mode
        for symbol in self.symbols:
            group = self.config.group_of(symbol)
            if group is None:
                raise RuntimeError(f"{symbol} 不在配置 coin_groups 中，无法设置杠杆")
            lever = float(group.leverage)
            if not (lever > 0):
                raise RuntimeError(f"{symbol} 配置杠杆非法: {lever}")
            rest.set_leverage(symbol, lever, mgn_mode, pos_mode=self._pos_mode)
            got = rest.leverage_of(symbol, mgn_mode)
            if not got:
                raise RuntimeError(f"{symbol} 杠杆回读为空（{mgn_mode}）")
            bad = [round(v, 8) for v in got if abs(v - lever) > 1e-9]
            if bad:
                raise RuntimeError(
                    f"{symbol} 杠杆未生效：配置 {lever:g}x，交易所返回 {got}"
                )
            self.log.info(
                "boot",
                f"{symbol} 杠杆已生效 {lever:g}x（{mgn_mode}/{self._pos_mode}）",
            )

    @staticmethod
    def _closed_1m(bars: list[dict], now_ms: int | None = None) -> list[dict]:
        now_ms = now_ms if now_ms is not None else int(time.time() * 1000)
        return [b for b in bars if b["ts_ms"] + 60_000 <= now_ms]

    def _warmup(self) -> None:
        for symbol in self.symbols:
            need = WARMUP_BARS
            bars = self._closed_1m(get_bars(self.live, symbol, need, self.log))
            if not bars:
                raise RuntimeError(f"{symbol} 预热 K 线为空")
            self._bars[symbol] = bars[-_MAX_BARS:]
            self.log.info(
                "market",
                f"{symbol} warmup={len(bars)}/{need} "
                f"span={ts_to_str(bars[0]['ts_ms'])} -> {ts_to_str(bars[-1]['ts_ms'])}",
            )

    def _refresh_candles(self) -> None:
        now = time.monotonic()
        # BTP1 的入场窗口只有突破后的 1 分钟，K 线刷新必须比默认 60s 更勤。
        interval = min(self.live.candle_refresh_s, 10) if self._btp1_symbols else self.live.candle_refresh_s
        if now - self._last_candle_refresh < interval:
            return
        self._last_candle_refresh = now
        now_ms = int(time.time() * 1000)
        for symbol in self.symbols:
            try:
                recent = self._closed_1m(fetch_recent(symbol, 30, self.live.proxy), now_ms)
                merged = merge(self._bars.get(symbol, []), recent)[-_MAX_BARS:]
                if merged and (
                    not self._bars.get(symbol)
                    or merged[-1]["ts_ms"] != self._bars[symbol][-1]["ts_ms"]
                ):
                    save_cache(self.live.account_name, symbol, merged)
                self._bars[symbol] = merged
            except Exception as e:
                self.log.error("market", f"{symbol} 1m K 线刷新失败: {e}")

    def _equity_state_path(self):
        return cache_dir(self.account_name) / "decision_state.json"

    def _update_equity_state(self, balance: float) -> None:
        changed = False
        if self._budget_base <= 0:
            path = self._equity_state_path()
            if path.exists():
                state = json.loads(path.read_text(encoding="utf-8"))
                self._budget_base = float(state["budget_base_usdt"])
                self._equity_peak = float(state["equity_peak_usdt"])
            else:
                self._budget_base = balance
                self._equity_peak = balance
                changed = True
        if balance > self._equity_peak:
            self._equity_peak = balance
            changed = True
        if changed:
            self._equity_state_path().write_text(
                json.dumps(
                    {
                        "budget_base_usdt": self._budget_base,
                        "equity_peak_usdt": self._equity_peak,
                    }
                ),
                encoding="utf-8",
            )

    def _refresh_account(self, rest: OkxRest) -> ReconResult | None:
        now = time.monotonic()
        # 失败退避期间直接返回 None（fail closed，不用旧快照做决策）。
        if now < self._account_next_attempt:
            return None
        if self._account is not None and now - self._last_account_refresh < self.live.account_refresh_s:
            return self._account
        try:
            balance, available = rest.usdt_equity_and_available()
            self._available_usdt = available
            self._balance_usdt = balance
            account = reconcile(
                balance,
                rest.positions(),
                rest.pending_orders(),
                symbols=self.symbols,
                instruments=self._instruments,
                pos_mode=rest.pos_mode(),
                algo_orders_raw=rest.pending_algo_orders(),
            )
            self._update_equity_state(balance)
            self._refresh_recent_fills(rest)
            if account.ignored != self._last_ignored:
                self._last_ignored = list(account.ignored)
                self.log.warn(
                    "account",
                    f"忽略白名单外持仓/挂单（不参与决策）: {account.ignored}",
                )

            # 日内回撤跟踪：UTC 每天 00:00 重置 _daily_peak 和暂停标志
            today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
            if today != self._daily_date:
                self._daily_date = today
                self._daily_peak = balance
                if self._daily_paused:
                    self._daily_paused = False
                    self.log.info("risk", f"新交易日 {today}，日内回撤暂停已自动解除")
            elif balance > self._daily_peak:
                self._daily_peak = balance

            self._account = account
            self._last_account_refresh = now
            if self._account_fail_count:
                self.log.info(
                    "account", f"账户读取已恢复（此前连续失败 {self._account_fail_count} 次）"
                )
            self._account_fail_count = 0
            self._account_retry_delay = 0.0
            self._account_next_attempt = 0.0
            return account
        except Exception as e:
            self._account_fail_count += 1
            self._account_retry_delay = (
                1.0
                if self._account_retry_delay <= 0.0
                else min(15.0, self._account_retry_delay * 2.0)
            )
            self._account_next_attempt = now + self._account_retry_delay
            self.log.error(
                "account",
                f"读取/对账账户失败（连续第 {self._account_fail_count} 次），"
                f"{self._account_retry_delay:.0f}s 后重试；本轮不决策: {e}",
            )
            return None

    def _is_open_fill(self, row: dict) -> bool:
        """成交记录是否属于「开仓」。net_mode 无法从单笔区分，保守按开仓处理。"""
        if self._pos_mode != "long_short_mode":
            # net_mode 的 posSide 恒为 net；用 fillPnl 区分：开仓成交没有已实现盈亏。
            try:
                return abs(float(row.get("fillPnl") or 0.0)) <= 1e-12
            except (TypeError, ValueError):
                return True
        side = str(row.get("side", ""))
        pos_side = str(row.get("posSide", ""))
        return (pos_side == "long" and side == "buy") or (
            pos_side == "short" and side == "sell"
        )

    def _refresh_recent_fills(self, rest) -> None:
        """刷新最近的「开仓成交」，供 Rust 判断 A / C 各自是否还在冷却期内。

        限频 5 秒一次；只保留最近一小时、配置白名单内的开仓成交。
        读取失败时保留上一份列表（冷却自然过期），不阻塞决策。
        """
        now_ms = int(time.time() * 1000)
        if now_ms - self._fills_refresh_ms < 5_000:
            return
        self._fills_refresh_ms = now_ms
        try:
            rows = rest.recent_fills()
        except Exception as e:
            self.log.warn("account", f"读取成交记录失败，沿用上一份冷却数据: {e}")
            return
        cutoff = now_ms - 3_600_000
        symbols = set(self.symbols)
        # 策略归属账本：按 clOrdId 前缀记账（只用于离场归属，不参与决策）。
        self._strategy_positions.ingest_fills(
            rows,
            lambda symbol: float(
                getattr(self._instruments.get(symbol), "ct_val", 0.0) or 0.0
            ),
        )
        fills: list[dict] = []
        for row in rows:
            symbol = str(row.get("instId", ""))
            if symbol not in symbols:
                continue
            ts_ms = int(row.get("fillTime") or 0)
            if ts_ms < cutoff:
                continue
            self._record_btp1_close_fill(row, symbol, ts_ms)
            if not self._is_open_fill(row):
                continue
            side = str(row.get("side", ""))
            try:
                price = float(row.get("fillPx") or 0.0)
            except (TypeError, ValueError):
                continue
            if price <= 0:
                continue
            fills.append(
                {
                    "symbol": symbol,
                    "ts_ms": ts_ms,
                    "price": price,
                    "side": "long" if side == "buy" else "short",
                }
            )
        self._recent_fills = fills

    def _record_btp1_close_fill(self, row: dict, symbol: str, ts_ms: int) -> None:
        """从成交回报结算 BTP1 平仓：更新信号胜率，止盈时重置失败箱体锚点。"""
        cl_ord_id = str(row.get("clOrdId") or "")
        if not cl_ord_id.startswith("bigbibpt1"):
            return
        reason = cl_ord_id[5:]
        if "entry" in reason:
            return
        try:
            net_pnl = float(row.get("fillPnl") or 0.0)
        except (TypeError, ValueError):
            return
        if net_pnl == 0.0:
            return
        fill_id = str(row.get("fillId") or "")
        if not fill_id:
            fill_id = f"{symbol}|{ts_ms}|{row.get('fillPx')}|{row.get('fillSz')}"
        if fill_id in self._btp1_seen_fills:
            return
        self._btp1_seen_fills.add(fill_id)
        self._btp1_state.record_close(symbol, net_pnl, reason, ts_ms)

    def _snapshot(self, account: ReconResult, samples: dict[str, list[dict]]) -> dict:
        tickers = [
            {"symbol": symbol, "last": rows[-1]["price"]}
            for symbol, rows in samples.items()
            if rows
        ]
        instruments = {
            symbol: {
                "ct_val": float(inst.ct_val),
                "lot_sz": float(inst.lot_sz),
                "min_sz": float(inst.min_sz),
                "tick_sz": float(inst.tick_sz),
                "max_lever": float(inst.max_lever),
                "mmr_tiers": self._mmr_tiers.get(symbol, []),
            }
            for symbol, inst in self._instruments.items()
        }
        known = {view.ord_id for view in account.order_views}
        pending_local = [
            {
                "symbol": order["symbol"],
                "side": order["side"],
                "price": order["price"],
                "size": order["size"],
                "reduce_only": order["reduce_only"],
                "reason": order["reason"],
                "ts_ms": order["ts_ms"],
            }
            for ord_id, order in self._local_orders.items()
            if ord_id not in known
        ]
        now_ms = int(time.time() * 1000)
        self._band_state.sync(account.positions, self.symbols, now_ms)
        self._btp1_state.sync(account.positions, self._btp1_symbols, now_ms)
        warnings = self._strategy_positions.reconcile(account.positions)
        if warnings != self._ledger_warnings:
            self._ledger_warnings = list(warnings)
            if warnings:
                self.log.warn(
                    "ledger",
                    "策略归属与净仓不一致，已清空该 symbol 归属（只减不加）: "
                    + "; ".join(warnings),
                )
            else:
                self.log.info("ledger", "策略归属与净仓已对齐")
        return {
            "timestamp_ms": now_ms,
            "balance_usdt": account.balance_usdt,
            "available_usdt": self._available_usdt,
            "equity_peak_usdt": self._equity_peak,
            "budget_base_usdt": self._budget_base,
            "tickers": tickers,
            "price_samples": samples,
            "require_realtime_entry_fast": True,
            "positions": account.positions,
            "strategy_positions": self._strategy_positions.snapshot(),
            "open_orders": list(account.open_orders) + pending_local,
            "candles": self._bars,
            "instruments": instruments,
            "params": self.config.strategy_set(self.symbols),
            "recent_fills": list(self._recent_fills),
            "engine_start_ms": self._boot_ms,
            "pos_mode": self._pos_mode or None,
            "band_state": self._band_state.snapshot(),
            "btp1_state": self._btp1_state.snapshot(),
            "source_stats": self._signal_stats,
        }
        

    def _log_market(self, samples: dict[str, list[dict]]) -> None:
        now_ms = int(time.time() * 1000)
        for symbol in self.symbols:
            rows = samples.get(symbol) or []
            bars = self._bars.get(symbol) or []
            if rows:
                last = rows[-1]
                market = (
                    f"{symbol:<14} last={fmt_price(last['price'])} "
                    f"age_ms={now_ms - last['ts_ms']} samples_1s={len(rows)} bars_1m={len(bars)}"
                )
            else:
                market = f"{symbol:<14} 等待真实 WebSocket 成交 samples_1s=0 bars_1m={len(bars)}"
            self.log.info("market", market)

    def _log_strategy_config(self) -> None:
        """启动时打印策略状态。ACZ 已移除，当前无启用策略。"""
        for symbol in self.symbols:
            group = self.config.group_of(symbol)
            if group is None:
                continue
            self.log.info(
                "strategy",
                f"{symbol:<14} 配置 group={self.config.group_name_of(symbol)} "
                f"lev={group.leverage:g}x 策略=禁用（等待新策略接入）",
            )

    def _log_strategy_diagnostics(self, account: ReconResult, samples: dict[str, list[dict]]) -> None:
        """当前无启用策略；保留入口，避免调用方改动。"""
        self.log.info("strategy", "策略诊断：无启用策略（ACZ 已移除）")


    # ------------------------------------------------------------------
    # 周期结算：每个整点两次日志（HH:56 预备 / HH:00 完成）
    # ------------------------------------------------------------------
    def _settlement_state_path(self):
        return cache_dir(self.account_name) / "settlement_state.json"

    def _load_settlement_state(self) -> None:
        """读取上次已完成的锚点；损坏/缺失只会导致重复打印，不影响交易。"""
        path = self._settlement_state_path()
        if not path.exists():
            return
        try:
            state = json.loads(path.read_text(encoding="utf-8"))
            self._settled_final_anchor = int(state.get("last_settled_anchor_ms", -1))
        except Exception as e:
            self.log.warn("settle", f"结算状态读取失败，按未结算处理: {e}")

    def _save_settlement_state(self) -> None:
        try:
            self._settlement_state_path().write_text(
                json.dumps({"last_settled_anchor_ms": self._settled_final_anchor}),
                encoding="utf-8",
            )
        except Exception as e:
            self.log.warn("settle", f"结算状态写入失败: {e}")

    def _maybe_log_settlements(
        self, account: ReconResult, samples: dict[str, list[dict]]
    ) -> None:
        now_ms = int(time.time() * 1000)
        hour_start = now_ms // _HOUR_MS * _HOUR_MS
        minute = (now_ms // 60_000) % 60
        # 完成清算：整点后结算上一小时；只补最近一轮，长时间停机不刷屏。
        prev_anchor = hour_start - _HOUR_MS
        if self._settled_final_anchor < prev_anchor:
            self._log_settlement(account, samples, prev_anchor, "final")
            self._settled_final_anchor = prev_anchor
            self._save_settlement_state()
        # 预备清算：本小时第 56 分（K3 收盘前 4 分钟），本锚点只打一次。
        if minute >= SETTLEMENT_PREVIEW_MINUTE and self._settle_preview_anchor != hour_start:
            self._log_settlement(account, samples, hour_start, "preview")
            self._settle_preview_anchor = hour_start

    def _log_settlement(
        self,
        account: ReconResult,
        samples: dict[str, list[dict]],
        anchor_ms: int,
        phase: str,
    ) -> None:
        """打印一个锚点的结算：preview 看状态，final 出统计与封账。"""
        from bigbi import bigbi_rust

        try:
            payload = self._snapshot(account, samples)
            rows = json.loads(
                bigbi_rust.settlement_diagnostics(json.dumps(payload), anchor_ms)
            )
        except Exception as e:
            self.log.warn("settle", f"{_hhmm_local(anchor_ms)} 周期结算失败: {e}")
            return
        head = "预备" if phase == "preview" else "完成清算"
        label = f"{_hhmm_local(anchor_ms)}周期 {head}"
        for row in rows:
            self.log.info("settle", self._fmt_settlement(row, label, phase, account))

    def _fmt_settlement(
        self, row: dict, label: str, phase: str, account: ReconResult
    ) -> str:
        symbol = row["symbol"]
        if row["kind"] == "z":
            return f"{symbol:<14} {label} {row['stage']}"
        if not row["data_complete"]:
            return f"{symbol:<14} {label} 数据不完整（K0/K1 区间未成形或缺 K 线），本周期无法结算"
        parts = [
            f"{symbol:<14} {label}",
            f"区间=[{fmt_price(row['range_low'])},{fmt_price(row['range_high'])}]",
            self._fmt_amplitude_filter(row),
            self._fmt_stat(row),
        ]
        if phase == "preview":
            parts.append(self._fmt_entry_cross(row))
        else:
            parts.append(self._fmt_win_rate(row))
        parts.append(f"交易={self._settle_trade_text(symbol, account, row['anchor_ms'])}")
        if phase == "final":
            parts.append("账目=封口")
        return " ".join(parts)

    @staticmethod
    def _fmt_amplitude_filter(row: dict) -> str:
        amp = row["range_amp_pct"]
        threshold = row["amplitude_threshold_pct"]
        if row["amplitude_ok"]:
            return f"振幅={amp:.3f}% 振幅过滤=通过(≥{threshold:.3f}%)"
        return f"振幅={amp:.3f}% 振幅过滤=跳过(<{threshold:.3f}%) 本周期不交易"

    @staticmethod
    def _dir_cn(direction: str) -> str:
        return {"up": "上", "down": "下", "both": "上下"}.get(direction, "")

    def _fmt_stat(self, row: dict) -> str:
        if row["stat_win"] is None:
            return "统计=数据不完整"
        if row["stat_breakout_hm"]:
            direction = self._dir_cn(row["stat_direction"])
            result = "胜" if row["stat_win"] else "负"
            return f"统计首破={row['stat_breakout_hm']}({direction}) 统计={result}"
        return "统计首破=无 统计=负(未突破)"

    def _fmt_entry_cross(self, row: dict) -> str:
        if row["entry_breakout_hm"]:
            direction = self._dir_cn(row["entry_direction"])
            return f"窗口首越界={row['entry_breakout_hm']}({direction})"
        return "窗口首越界=无"

    @staticmethod
    def _fmt_win_rate(row: dict) -> str:
        return (
            f"连亏={row['loss_streak']} 胜率={row['win_rate_pct']:.1f}% "
            f"凯莉={row['kelly']:.3f} 单币分配={row['symbol_budget_usdt']:.2f}U "
            f"A仓={row['a_margin_usdt']:.2f}U"
        )

    def _settle_trade_text(
        self, symbol: str, account: ReconResult, anchor_ms: int
    ) -> str:
        """周期内的交易状态：只陈述已知事实，不推算未记账的盈亏。"""
        start = anchor_ms + 31 * 60_000
        end = anchor_ms + 46 * 60_000
        fills = [
            f
            for f in self._recent_fills
            if f["symbol"] == symbol and start <= f["ts_ms"] < end
        ]
        pos = next(
            (
                p
                for p in account.positions
                if p.get("symbol") == symbol and float(p.get("size") or 0.0) > 0.0
            ),
            None,
        )
        if pos is not None:
            side = "多" if pos.get("side") == "long" else "空"
            return (
                f"持仓中(未结算) {side}{float(pos['size']):.6g}"
                f"@{fmt_price(pos['entry_price'])}"
            )
        if fills:
            first = fills[0]
            side = "多" if first["side"] == "long" else "空"
            return (
                f"已平仓(盈亏未记账) 成交{len(fills)}笔 "
                f"首笔{side}@{fmt_price(first['price'])}"
            )
        return "无"

    def _log_btp1_trace(self, rows: list[dict]) -> None:
        """按币种记录决策原因，只在原因组合变化时落一条，便于对照 K 线排查。"""
        grouped: dict[str, list[str]] = {}
        for row in rows:
            symbol = str(row.get("symbol") or "")
            reason = str(row.get("reason") or "")
            if symbol and reason:
                grouped.setdefault(symbol, []).append(reason)
        for symbol, reasons in grouped.items():
            key = tuple(reasons)
            if self._last_trace.get(symbol) != key:
                self._last_trace[symbol] = key
                self.log.info("btp1", f"{symbol} 决策: " + " | ".join(reasons))

    def _intent_briefs(self, payload: dict) -> dict[str, str]:
        """当前无策略诊断；返回空映射。"""
        return {}

    def _loop_once(self, rest: OkxRest) -> None:
        self._refresh_candles()
        samples = self._samples.snapshot()
        self._samples.flush()
        now = time.monotonic()
        status_due = now - self._last_status_log >= self.live.status_log_interval_s
        if status_due:
            self._last_status_log = now
            self._log_market(samples)

        account = self._refresh_account(rest)
        if account is None:
            # 具体失败原因与下次重试时间已由 _refresh_account 记录，这里不再重复刷屏。
            return
        # 周期结算已随 ACZ 移除；保留账户刷新与风控流程。
        if self._ws.entries_paused and self.live.reconnect_pause_entries:
            return
        if account.entries_paused:
            self.log.error("account", f"对账异常，暂停决策: {account.anomalies}")
            return

        # 日内回撤风控：peak 从日最高回撤 >= 阈值 → 暂停新开仓 + 撤掉已挂 entry limit
        if self._daily_peak > 0 and self.live.daily_max_drawdown_pct > 0:
            dd_pct = (self._daily_peak - account.balance_usdt) / self._daily_peak * 100.0
            if not self._daily_paused and dd_pct >= self.live.daily_max_drawdown_pct:
                self._daily_paused = True
                self.log.warn(
                    "risk",
                    f"日内回撤 {dd_pct:.1f}% >= {self.live.daily_max_drawdown_pct}%！"
                    f"暂停所有新开仓，撤掉已挂 entry limit；"
                    f"日内 peak={self._daily_peak:.2f} → 余额={account.balance_usdt:.2f}",
                )
                # 主动撤掉已挂的非 reduce_only 挂单（entry limit），reduce_only 的 TP/SL 不动
                entry_orders = [o for o in account.order_views if not o.reduce_only]
                if entry_orders and self._executor is not None:
                    from bigbi.live.executor import CancelAction, Plan
                    cancel_plan = Plan(
                        cancels=[CancelAction(ord_id=o.ord_id, symbol=o.symbol) for o in entry_orders],
                        places=[],
                    )
                    self._executor.execute(cancel_plan, int(time.time() * 1000))
                    self.log.warn(
                        "risk",
                        f"已撤掉 {len(entry_orders)} 个 entry limit 挂单",
                    )
            elif self._daily_paused and dd_pct < self.live.daily_max_drawdown_pct * 0.8:
                # 回撤恢复到阈值 80% 以下（有缓冲），解除暂停（手动或自动）
                self._daily_paused = False
                self.log.info("risk", f"日内回撤恢复至 {dd_pct:.1f}%，重新允许新开仓")

        from bigbi import bigbi_rust

        payload = self._snapshot(account, samples)
        if self.live.btp1_trace_log:
            traced = json.loads(bigbi_rust.calc_orders_traced(json.dumps(payload)))
            intents = traced.get("orders") or []
            self._log_btp1_trace(traced.get("trace") or [])
        else:
            intents = json.loads(bigbi_rust.calc_orders(json.dumps(payload)))

        # 日内回撤暂停期间：过滤掉所有新开仓意图（非 reduce_only 的 place）
        # cancel 和 reduce_only place（TP/SL）保留
        if self._daily_paused:
            filtered = [
                i for i in intents
                if i.get("action") != "place" or i.get("reduce_only")
            ]
            if len(filtered) != len(intents):
                self.log.warn(
                    "risk",
                    f"日内回撤暂停：过滤掉 {len(intents) - len(filtered)} 个 entry place 意图，"
                    f"保留 {len(filtered)} 个（cancel + reduce_only place）",
                )
                intents = filtered

        intents = self._suppress_duplicate_entries(intents, int(payload["timestamp_ms"]))

        encoded = json.dumps(intents, ensure_ascii=False, sort_keys=True)
        if encoded != self._last_intents:
            self._last_intents = encoded
            briefs = self._intent_briefs(payload)
            for intent in intents:
                extra = briefs.get(str(intent.get("symbol", "")), "")
                suffix = f" | {extra}" if extra else ""
                self.log.trade(
                    "decision",
                    "意图 " + json.dumps(intent, ensure_ascii=False, sort_keys=True) + suffix,
                )
        if not intents or self._executor is None:
            return
        plan = build_plan(intents, account.order_views, self._instruments, self._pos_mode)
        result = self._executor.execute(plan, int(payload["timestamp_ms"]))
        for cancel in plan.cancels:
            self._local_orders.pop(cancel.ord_id, None)
        for event in result.placed_events:
            inst = self._instruments.get(event["symbol"])
            if inst is None:
                continue
            self._local_orders[event["ord_id"]] = {
                "symbol": event["symbol"],
                "side": event["side"],
                "price": float(event["price"]),
                "size": float(contracts_to_base(Decimal(str(event["contracts"])), inst)),
                "reduce_only": bool(event["reduce_only"]),
                "reason": event["reason"],
                "ts_ms": int(payload["timestamp_ms"]),
            }
            reason = str(event["reason"])
            if (
                not event["reduce_only"]
                and reason.startswith("btp1")
                and event.get("signals")
            ):
                self._btp1_state.record_entry(event["symbol"], event["signals"])
            guarded_reduce = bool(event["reduce_only"]) and reason.startswith(
                ("band_soft_reduce", "band_closeall", "band_unlock", "band_lock_timeout")
            )
            if event.get("order_type") == "market" and (
                not event["reduce_only"] or guarded_reduce
            ):
                key = f"{event['symbol']}|{event['side']}|{reason}"
                self._entry_guard[key] = int(payload["timestamp_ms"])
        self._band_state.apply_events(result.placed_events, int(payload["timestamp_ms"]))
        self._prune_local_orders(account)

    def _suppress_duplicate_entries(self, intents: list[dict], now_ms: int) -> list[dict]:
        """同一 symbol|side|reason 的市价开仓，在账户快照回显前只执行一次。

        开仓成交后交易所持仓回报有延迟，下一轮决策仍会读到空仓并再次发出同一条
        开仓意图；将成交记录驱动的入场冷却又可能因接口失败而滞后。这里用本进程的
        下单记录兜底，避免同一窗口内被连续执行成多倍仓位。
        """
        ttl_ms = max(10_000, int(self.live.account_refresh_s * 2000))
        for key, ts in list(self._entry_guard.items()):
            if now_ms - ts > ttl_ms:
                self._entry_guard.pop(key, None)
        kept: list[dict] = []
        for intent in intents:
            if intent.get("action") != "place" or intent.get("order_type") != "market":
                kept.append(intent)
                continue
            reason = str(intent.get("reason", ""))
            guarded_reduce = bool(intent.get("reduce_only")) and reason.startswith(
                ("band_soft_reduce", "band_closeall", "band_unlock", "band_lock_timeout")
            )
            if not intent.get("reduce_only") or guarded_reduce:
                key = f"{intent.get('symbol')}|{intent.get('side')}|{reason}"
                last = self._entry_guard.get(key, 0)
                if last and now_ms - last < ttl_ms:
                    self.log.warn(
                        "executor",
                        f"跳过重复市价意图 {key}: 距上次下单 {now_ms - last}ms < {ttl_ms}ms",
                    )
                    continue
                kept.append(intent)
                continue
            kept.append(intent)
        return kept

    def _prune_local_orders(self, account: ReconResult) -> None:
        """交易所已回显或超过 3 个对账周期的本地下单记录不再注入快照。"""
        now_ms = int(time.time() * 1000)
        known = {view.ord_id for view in account.order_views}
        ttl_ms = max(30_000, self.live.account_refresh_s * 3000)
        for ord_id in list(self._local_orders):
            if ord_id in known or now_ms - self._local_orders[ord_id]["ts_ms"] > ttl_ms:
                self._local_orders.pop(ord_id, None)

    def run(self) -> int:
        try:
            rest = self._boot()
            self._warmup()
        except Exception as e:
            self.log.error("boot", f"启动失败: {e}")
            self.log.close()
            return 1

        # 信号层初始胜率：回放历史行情统计，供多信号凯利增幅（失败 = 不增幅）。
        self._load_signal_stats()

        # 启动即打印策略参数与逐币诊断（胜率 / 凯莉 / 下一仓保证金），便于人工审阅。
        self._log_strategy_config()
        self._load_settlement_state()
        account = self._refresh_account(rest)
        if account is None:
            self.log.warn("strategy", "尚无账户快照，启动策略诊断跳过（首轮循环后自动补打）")
        else:
            self._log_strategy_diagnostics(account, self._samples.snapshot())
        # 启动诊断已占用本轮的 900s 状态日志名额，避免首轮循环再重复打一遍。
        self._last_status_log = time.monotonic()

        self.log.info(
            "boot",
            f"就绪：WebSocket trades + 每秒 Rust 决策；"
            f"symbols={self.symbols} interval={self.interval_s}s",
        )
        self._ws.start(self.symbols)
        try:
            while True:
                try:
                    self._loop_once(rest)
                except KeyboardInterrupt:
                    raise
                except Exception as e:
                    self.log.error("loop", f"本轮异常，继续下一轮: {e}")
                time.sleep(self.interval_s)
        except KeyboardInterrupt:
            self.log.info("live", "用户中断，退出")
        finally:
            self._ws.stop()
            self._samples.flush()
            self._graceful_shutdown(rest)
            self.log.close()
        return 0

    def _graceful_shutdown(self, rest: OkxRest) -> None:
        """退出保护：撤掉交易所上所有**非 reduce_only**的入场挂单。

        交易所上残留的 trigger 单（Z 策略入场）、普通 limit 入场单（A/C 策略）
        会在价格触及触发价时**自动成交**——不管引擎是否在跑。必须在退出时主动清掉，
        否则程序停了但仓位可能被不知情地打开。

        reduce_only 的 TP/SL 条件单**保留**——它们是已持仓的保护，引擎挂掉时更需要它们。
        """
        try:
            algo_rows = rest.pending_algo_orders()
            limit_rows = rest.pending_orders()
        except Exception as e:
            self.log.error(
                "shutdown", f"退出时读取挂单失败，跳过清理: {e}"
            )
            return

        cancelled = 0
        skipped = 0
        for row in algo_rows:
            reduce_only = bool(row.get("reduceOnly", False))
            if reduce_only:
                skipped += 1
                continue
            inst_id = str(row.get("instId", ""))
            algo_id = str(row.get("algoId", ""))
            if not inst_id or not algo_id:
                continue
            try:
                rest.cancel_algo_order(inst_id, algo_id)
                self.log.info(
                    "shutdown",
                    f"已撤入场条件单 {inst_id} algoId={algo_id}",
                )
                cancelled += 1
            except Exception as e:
                self.log.warn(
                    "shutdown",
                    f"撤入场条件单失败 {inst_id}/{algo_id}: {e}",
                )

        for row in limit_rows:
            reduce_only = bool(row.get("reduceOnly", False))
            if reduce_only:
                skipped += 1
                continue
            inst_id = str(row.get("instId", ""))
            ord_id = str(row.get("ordId", ""))
            if not inst_id or not ord_id:
                continue
            try:
                rest.cancel_order(inst_id, ord_id)
                self.log.info(
                    "shutdown",
                    f"已撤入场限价单 {inst_id} ordId={ord_id}",
                )
                cancelled += 1
            except Exception as e:
                self.log.warn(
                    "shutdown",
                    f"撤入场限价单失败 {inst_id}/{ord_id}: {e}",
                )

        if cancelled > 0 or skipped > 0:
            self.log.info(
                "shutdown",
                f"退出清理完成：撤入场单 {cancelled} 张，"
                f"保留 reduce_only TP/SL {skipped} 张",
            )
