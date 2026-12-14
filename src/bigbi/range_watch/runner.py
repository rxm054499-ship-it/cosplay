"""range_watch 实盘 runner。

当前（P2 第二阶段）：
- 定时扫描 OKX SWAP 全市场 → 流动性/价差过滤
- 拉 1H K 线 → Rust rw_classify_market 分类 → 排名 → CSV 持久化
- 账户余额实时刷新（availEq → Budget 快照）
- WS trades 订阅 focus_n 标的 → touch 触发判定 → 意图入队
- 意图消费：demo 账户可真实下单（当前版本仍只打日志，P2 第三阶段接 Executor）

**不做**：挂撤追逐持盈 / B 路径 top3 长连接突破。

启动：
    bigbi range-watch --config configs/range_watch_demo.json

AGENTS.md §0 强制：非 demo 账户绝不发起任何委托操作。
"""

from __future__ import annotations

import csv
import json
import os
import time
from datetime import datetime, timezone
from pathlib import Path

from bigbi import bigbi_rust

from .account import AccountSnapshot, create_rest, refresh_account
from .budget import Budget, compute_budget
from .config import RangeWatchConfig, classify_params_to_rust_json, load_config
from .market import (
    fetch_1h_many,
    fetch_all_tickers,
    fetch_swap_instruments,
    liquidity_filter,
)
from .ws import RangeWatchWs, TriggerEvent


# ---------------------------------------------------------------------------
# 结果表
# ---------------------------------------------------------------------------

RANK_FIELDS = [
    "ts_iso", "rank", "symbol", "state", "direction", "score", "lever", "last",
    "B_pct", "ER", "contain", "slope_pct", "ema_band_pct", "ema_ready",
    "sm_found", "sm_dir", "sm_body_pct", "sm_bars", "sm_age_hours",
    "impulse_ret_pct", "impulse_hours", "retrace", "vol_shrink",
    "box_high", "box_low", "p0", "D_entry_pct", "trigger_up", "trigger_down",
    "qualified", "reject_reasons",
]


class Runner:
    def __init__(self, cfg: RangeWatchConfig):
        self.cfg = cfg
        self.account_name = cfg.account_name
        self.log_level = cfg.live.log_level
        self._params_json = classify_params_to_rust_json(cfg.classify)
        self._stop = False
        self._last_hourly_scan = 0.0
        self._last_ticker_scan = 0.0
        # 上一次 scan 结果（用于 arm()）
        self._last_rank: list[dict] = []
        # 缓存
        self._cache_dir = Path(f"caches/range_watch/{self.account_name}")
        self._cache_dir.mkdir(parents=True, exist_ok=True)
        # 账户 & WS
        self._rest = create_rest(cfg)
        self._ws = RangeWatchWs(cfg)
        self._account: AccountSnapshot | None = None
        self._last_account_refresh = 0.0
        self._account_refresh_s = cfg.scan.ticker_refresh_s
        self._budget: Budget | None = None
        # 意图计数（仅日志）
        self._intents_total = 0

    # ------------------------------------------------------------------
    # 主循环
    # ------------------------------------------------------------------

    def run(self) -> int:
        print(
            f"[range_watch] boot | account={self.account_name} "
            f"| demo={str(self.cfg.live.demo).upper()} "
            f"| strategy_budget={self.cfg.capital.strategy_budget_pct}% "
            f"| per_trade={self.cfg.capital.per_trade_pct}% "
            f"| focus_n={self.cfg.scan.focus_n} "
            f"| interval={self.cfg.scan.hourly_scan_s}s"
        )
        if not self.cfg.live.demo:
            print(
                "[range_watch] NON-DEMO ACCOUNT — runner 只扫描+打印排名+打意图日志，"
                "绝不执行任何委托操作（AGENTS.md §0）"
            )

        # 启动前先刷新一次账户，失败就 fail closed（没有账户就不扫描、不装 WS）
        self._refresh_account(immediate=True)
        if self._account is None or self._account.avail_usdt <= 0:
            print(
                f"[range_watch] boot FAIL: 账户不可用 "
                f"(avail={self._account.avail_usdt if self._account else 'None'}), 拒绝启动",
                flush=True,
            )
            return 1

        # 先跑一次全量扫描（立即拿到第一批 qualified）
        print("[range_watch] 启动时先跑一次全量扫描 ...", flush=True)
        t0 = time.time()
        self._scan_once()
        print(f"[range_watch] scan_once total = {time.time()-t0:.1f}s", flush=True)

        # 启动 WS（先订阅空列表，扫描完 arm() 会重订阅）
        print("[range_watch] 启动 WS ...", flush=True)
        t0 = time.time()
        try:
            self._ws.start()
            print(f"[range_watch] WS started = {time.time()-t0:.1f}s", flush=True)
        except Exception as e:
            print(f"[range_watch] WS 启动失败: {e}", flush=True)
            print("[range_watch] 退化为无头 WS 运行（只扫描不触发）", flush=True)

        try:
            while not self._stop:
                now = time.time()
                # 账户快刷
                if now - self._last_account_refresh >= self._account_refresh_s:
                    self._refresh_account(immediate=False)
                # 全量扫描
                if now - self._last_hourly_scan >= self.cfg.scan.hourly_scan_s:
                    self._last_hourly_scan = now
                    try:
                        self._scan_once()
                    except Exception as e:
                        print(f"[range_watch] scan 异常: {e}", flush=True)

                # 每秒心跳：poll 触发事件
                self._consume_trigger_events()

                time.sleep(1.0)
        except KeyboardInterrupt:
            print("\n[range_watch] keyboard interrupt, shutting down", flush=True)
        finally:
            try:
                self._ws.stop()
            except Exception:
                pass
        return 0

    def stop(self) -> None:
        self._stop = True

    # ------------------------------------------------------------------
    # 单次扫描
    # ------------------------------------------------------------------

    def _scan_once(self) -> None:
        t0 = time.time()
        proxy = self.cfg.live.proxy
        demo = self.cfg.live.demo
        now_ms = int(time.time() * 1000)

        # 1. 合约池
        instruments = fetch_swap_instruments(proxy, demo=demo)
        print(f"[range_watch] 合约池 {len(instruments)} 个 SWAP")
        if not instruments:
            return

        # 2. ticker
        tickers = fetch_all_tickers(proxy, demo=demo)

        # 3. 流动性/价差过滤 —— market.py 的 liquidity_filter 接收 (insts, tickers, params_obj, now_ms)
        pool_entries = liquidity_filter(
            instruments, tickers, self.cfg.scan, now_ms
        )
        # 排除名单
        exclude = frozenset(self.cfg.scan.exclude_symbols)
        pool_entries = [e for e in pool_entries if e["inst_id"] not in exclude]
        print(f"[range_watch] 流动性过滤后 {len(pool_entries)} 个")
        if not pool_entries:
            return

        # 4. 拉 1H K 线 —— fetch_1h_many 返回 (bars_map, errors)
        symbols = [e["inst_id"] for e in pool_entries]
        print(f"[range_watch] 开始拉取 {len(symbols)} 个币种的 1H K 线 (limit={self.cfg.scan.lookback_hours}h, concurrency=3) ...", flush=True)
        bars_dict, errors = fetch_1h_many(
            symbols,
            proxy,
            limit=self.cfg.scan.lookback_hours,
            concurrency=3,
        )
        if errors:
            print(f"[range_watch] 1H K 线拉取 errors ({len(errors)}): {errors[:3]}...")
        print(f"[range_watch] 拉取 1H K 线 {len(bars_dict)} 个币种")

        # 5. Rust 分类
        pool_map = {e["inst_id"]: e for e in pool_entries}
        results: list[dict] = []
        for symbol, bars in bars_dict.items():
            pool_entry = pool_map.get(symbol, {})
            lever = float(pool_entry.get("lever") or 1.0)
            result = self._classify_one(symbol, bars, lever=lever)
            if result is None:
                continue
            result["last"] = float(pool_entry.get("last", 0.0))
            result["vol24h"] = float(pool_entry.get("vol24h", 0.0))
            result["spread_pct"] = float(pool_entry.get("spread_pct", 0.0))
            results.append(result)

        # 5. 排名
        qualified = [r for r in results if r.get("qualified")]
        qualified.sort(key=lambda r: -r.get("score", 0.0))
        rejected = [r for r in results if not r.get("qualified")]

        ts_iso = datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
        for i, r in enumerate(qualified, start=1):
            r["rank"] = i
            r["ts_iso"] = ts_iso

        # 6. 打印
        self._print_summary(qualified, rejected, elapsed_s=time.time() - t0)

        # 7. 持久化
        self._persist(qualified, ts_iso)

        # 8. 预算快照
        self._update_budget()
        if self._budget is not None:
            print(f"[range_watch] {self._budget}")

        # 9. WS 武装（只取 focus_n 名）
        armed_syms = self._ws.arm(qualified)
        if armed_syms:
            print(f"[range_watch.ws] armed={len(armed_syms)}: {armed_syms}")

        self._last_rank = qualified
        self._last_hourly_scan = time.time()

    # ------------------------------------------------------------------
    # 辅助
    # ------------------------------------------------------------------

    def _classify_one(
        self,
        symbol: str,
        bars: list[dict],
        *,
        lever: float,
    ) -> dict | None:
        """对单个币种跑 Rust 分类。

        输入 bars 是 range_watch.market 返回的 OKX bar 原始结构，
        映射成 Rust Candle JSON 后调 rw_classify_market。
        """
        rust_bars = []
        for b in bars:
            rust_bars.append(
                {
                    "ts_ms": int(b["ts_ms"]),
                    "open": float(b["open"]),
                    "high": float(b["high"]),
                    "low": float(b["low"]),
                    "close": float(b["close"]),
                    "volume": float(b["volume"]),
                }
            )
        try:
            raw = bigbi_rust.rw_classify_market(
                json.dumps(rust_bars),
                self._params_json,
                lever,
                None,  # last_price = None → 用最后一根 K 线收盘价做 P0
            )
            result = json.loads(raw)
        except Exception as e:
            print(f"[range_watch] Rust 分类异常 {symbol}: {e}")
            return None
        result["symbol"] = symbol
        return result

    def _print_summary(
        self,
        qualified: list[dict],
        rejected: list[dict],
        *,
        elapsed_s: float,
    ) -> None:
        print(
            f"[range_watch] 分类完成 elapsed={elapsed_s:.1f}s "
            f"qualified={len(qualified)} rejected={len(rejected)}"
        )
        if not qualified:
            return
        # top focus_n 摘要表
        print(
            f"{'Rk':>3} {'Symbol':<18} {'State':<12} {'Dir':<5} "
            f"{'Score':>6} {'Lvg':>4} {'B_pct':>6} {'ER':>6} {'box_high':>10} "
            f"{'box_low':>10} {'trigger_up':>11} {'trigger_down':>11}"
        )
        for r in qualified[: self.cfg.scan.focus_n]:
            state = r.get("state") or "flat"
            dir_ = r.get("direction", "both")
            print(
                f"{r.get('rank', 0):>3} {r['symbol']:<18} {state:<12} {dir_:<5} "
                f"{r.get('score', 0.0):>6.3f} {r.get('lever', 0.0):>4.0f} "
                f"{r.get('B_pct', 0.0):>6.2f} {r.get('ER', 0.0):>6.3f} "
                f"{r.get('box_high', 0.0):>10.4f} {r.get('box_low', 0.0):>10.4f} "
                f"{r.get('trigger_up', 0.0):>11.4f} {r.get('trigger_down', 0.0):>11.4f}"
            )

    def _persist(self, qualified: list[dict], ts_iso: str) -> None:
        if not qualified:
            return
        stamp = ts_iso.replace(":", "-")
        out = self._cache_dir / f"rank_{stamp}.csv"
        with out.open("w", encoding="utf-8", newline="") as fh:
            writer = csv.DictWriter(fh, fieldnames=RANK_FIELDS, extrasaction="ignore")
            writer.writeheader()
            for r in qualified:
                # reject_reasons 是 list → 字符串化
                row = dict(r)
                rr = row.get("reject_reasons")
                if isinstance(rr, list):
                    row["reject_reasons"] = "; ".join(rr)
                writer.writerow(row)
        print(f"[range_watch] 排名已写入 {out}")

    # ------------------------------------------------------------------
    # 账户 & 预算
    # ------------------------------------------------------------------

    def _refresh_account(self, *, immediate: bool = False) -> None:
        """节流刷新账户快照。失败保留旧快照（不做决策）。"""
        now = time.time()
        if not immediate and now - self._last_account_refresh < self._account_refresh_s:
            return
        snap = refresh_account(self._rest, self.account_name, self.cfg.live.demo)
        self._last_account_refresh = now
        if snap is None:
            # 失败：清掉当前预算（安全起见，下次成功了再更新）
            self._budget = None
            if immediate:
                print(f"[range_watch] 账户首次刷新失败", flush=True)
            return
        # 持仓闸门：当前持仓 ≥ max_positions 就报警（不阻止扫描）
        if snap.n_positions > self.cfg.capital.max_positions:
            print(
                f"[range_watch.risk] 持仓数 {snap.n_positions} 超过 max_positions "
                f"{self.cfg.capital.max_positions}，后续新开仓会被 budget 闸门拦截",
                flush=True,
            )
        self._account = snap

    def _update_budget(self) -> None:
        """基于最新账户快照计算预算。"""
        if self._account is None:
            self._budget = None
            return
        self._budget = compute_budget(
            avail_usdt=self._account.avail_usdt,
            strategy_budget_pct=self.cfg.capital.strategy_budget_pct,
            per_trade_pct=self.cfg.capital.per_trade_pct,
            reserve_fee_pct=self.cfg.capital.reserve_fee_pct,
            account_name=self.account_name,
            demo=self.cfg.live.demo,
        )

    # ------------------------------------------------------------------
    # 触发事件消费（当前版本只打意图日志，不委托）
    # ------------------------------------------------------------------

    def _consume_trigger_events(self) -> None:
        events = self._ws.poll_events(max_n=4)
        for ev in events:
            self._intents_total += 1
            self._log_intent(ev)

    def _log_intent(self, ev: TriggerEvent) -> None:
        """意图日志。AGENTS.md §0：非 demo 账户绝不执行委托。"""
        header = f"[range_watch.intent #{self._intents_total}]"
        side = "LONG " if ev.direction == "long" else "SHORT"
        # 预算闸门：safe_per_trade_usdt
        budget_line = ""
        if self._budget is not None:
            budget_line = (
                f" budget={self._budget.per_trade_usdt:.2f} "
                f"safe={self._budget.safe_per_trade_usdt:.2f}"
            )
        # 持仓闸门
        pos_line = ""
        if self._account is not None:
            pos_line = f" open_positions={self._account.n_positions}/{self.cfg.capital.max_positions}"
        print(
            f"{header} {side} {ev.symbol:<18} px={ev.price:.4f} trigger={ev.trigger_level:.4f} "
            f"P0={ev.P0:.4f} D_entry={ev.D_entry_pct:.1f}% state={ev.state} "
            f"score={ev.score:.3f}{budget_line}{pos_line}",
            flush=True,
        )
        if self.cfg.live.demo:
            # demo 账户下标记"可委托"，但当前版本只打日志。
            print(f"  → 标记为可市价开仓（demo 账户）；下一阶段接 Executor", flush=True)
        else:
            print(f"  → 非 demo 账户，仅记录意图，绝不委托（AGENTS.md §0）", flush=True)
