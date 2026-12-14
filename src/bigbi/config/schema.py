"""配置 schema：权威默认值的唯一来源（见 AGENTS.md §2）。

`coin_groups.<组>` 只保留分组结构、杠杆与币种列表。
ACZ（`range_breakout` + `z_trend`）已移除；新策略参数在接入时再按需新增。
"""

from __future__ import annotations

from typing import Literal

from pydantic import BaseModel, Field, model_validator

# 行情预热根数（1m）：仅用于数据接入，与策略无关。
WARMUP_BARS = 4320


class LiveConfig(BaseModel):
    """账户与实盘运行参数。配置文件即账户：文件名 = account_name。"""

    account_name: str
    exchange: str = "okx"
    demo: bool
    proxy: str
    api_keys_ref: str = ""  # 指向 api-keys.json 中的键
    margin_mode: str = "isolated"
    max_concurrent_symbols: int = Field(default=4, ge=1)
    order_batch_max_orders: int = Field(default=8, ge=1)
    order_batch_interval_ms: int = Field(default=300, ge=0)
    order_churn_min_interval_ms: int = Field(default=1500, ge=0)
    reconnect_pause_entries: bool = True
    daily_max_drawdown_pct: float = Field(default=20.0, ge=0.0, le=100.0)
    candle_refresh_s: int = Field(default=60, ge=10)
    account_refresh_s: int = Field(default=5, ge=1)
    status_log_interval_s: int = Field(default=900, ge=5)
    log_level: str = "info"
    # BTP1 决策 trace 落日志：每币种决策原因变化时记一条，便于对照 K 线排查。
    btp1_trace_log: bool = False


class ResistanceBandConfig(BaseModel):
    """阻力带策略参数；可选。未配置时 Rust 侧为 None（策略关闭）。

    字段与 `bot-rust/src/types.rs::ResistanceBandParams` 一一对应。
    """

    enabled: bool = False

    # features
    ema_fast: int = Field(default=9, ge=2)
    ema_slow: int = Field(default=60, ge=3)
    macd_fast: int = Field(default=12, ge=2)
    macd_slow: int = Field(default=26, ge=3)
    macd_signal: int = Field(default=9, ge=2)
    kdj_n: int = Field(default=9, ge=2)
    atr_n: int = Field(default=14, ge=2)
    atr_rank_n: int = Field(default=100, ge=5)  # ATR z-score 窗口
    vol_spike_1m_pct: float = Field(default=1.0, gt=0)  # 1m 振幅阈值(%)
    vol_ma_n: int = Field(default=20, ge=2)
    vwap_n: int = Field(default=96, ge=5)

    # structure
    k_atr: float = Field(default=1.2, gt=0)
    k_sigma: float = Field(default=1.0, gt=0)
    band_min_bps: float = Field(default=30.0, gt=0)
    band_max_bps: float = Field(default=250.0, gt=0)
    # 中枢向现价靠拢比例（0=纯 EMA 中值，1=完全跟随现价）：降低趋势中的带滞后。
    band_center_follow: float = Field(default=0.6, ge=0, le=1)
    band_containment_min: float = Field(default=0.70, ge=0, le=1)
    touch_min: int = Field(default=2, ge=0)
    skew_norm: float = Field(default=1.0, gt=0)
    trend_max: float = Field(default=1.0, gt=0)
    anchor_mode: str = "extreme"
    extreme_lookback_bars: int = Field(default=60, ge=3)
    extreme_quantile: float = Field(default=0.05, gt=0, lt=0.5)
    extreme_confirm_bars: int = Field(default=3, ge=1)
    extreme_decay_halflife: int = Field(default=32, ge=1)
    ext_buffer_atr: float = Field(default=0.05, ge=0)
    ext_min_dist_w: float = Field(default=0.55, gt=0)
    ext_max_dist_w: float = Field(default=1.45, gt=0)
    # 极值轨与现价的间距约束（ATR 倍数）：顺势侧防贴噪、逆势侧防滞后。
    ext_min_gap_atr: float = Field(default=1.2, ge=0)
    # 趋势不对称强度（宽度单位）：强势上涨时下轨收紧、上轨放宽（下跌镜像）。
    ext_trend_asym: float = Field(default=1.5, ge=0, le=2)
    shadow_sigma_n: int = Field(default=32, ge=2)
    shadow_sigma_halflife: int = Field(default=16, ge=1)
    shadow_sigma_mult: float = Field(default=1.0, ge=0)

    # forecast（预测阻力轨：首/尾 25% 窗口定方向，ATR 限幅）
    forecast_frac: float = Field(default=0.25, gt=0, le=1)
    forecast_max_shift_atr: float = Field(default=0.6, ge=0)
    forecast_min_confidence: float = Field(default=0.55, ge=0, le=1)
    forecast_tail_n: int = Field(default=8, ge=2)

    # trend（趋势偏斜与梯度回撤阶梯）
    skew_atr: float = Field(default=0.5, ge=0)
    counter_min_er: float = Field(default=0.4, ge=0, le=1)
    grad_step_frac: float = Field(default=0.125, gt=0, lt=1)
    grad_min_depth_atr: float = Field(default=0.15, ge=0)
    grad_er_strong: float = Field(default=0.5, ge=0, le=1)
    grad_er_weak: float = Field(default=0.3, ge=0, le=1)
    trend_er_n: int = Field(default=32, ge=2)
    counter_swing_buffer_atr: float = Field(default=0.25, ge=0)
    grad_add_rungs: int = Field(default=2, ge=0)

    # 止盈：盈利覆盖手续费后按 ATR 梯度挂限价单，并按需重挂
    tp_levels: int = Field(default=3, ge=1)
    tp_min_profit_bps: float = Field(default=12.0, ge=0)
    tp_step_atr: float = Field(default=0.27, ge=0)
    tp_requote_ms: int = Field(default=30000, ge=0)
    tp_requote_bps: float = Field(default=5.0, ge=0)

    # entry
    entry_ext_depth_atr: float = Field(default=0.35, ge=0)
    entry_ext_inside_atr: float = Field(default=0.15, ge=0)
    entry_center_z: float = Field(default=1.0, gt=0)
    entry_zone_lo: float = Field(default=0.80, gt=0)
    entry_zone_hi: float = Field(default=1.15, gt=0)
    entry_sigma_frac: float = Field(default=0.18, gt=0)
    min_entry_score: float = Field(default=0.62, ge=0, le=1)
    fail_z: float = Field(default=2.10, gt=0)
    secondary_size_frac: float = Field(default=0.30, ge=0, le=1)

    # ladder
    levels_per_rung: int = Field(default=5, ge=1)
    rung_gap_atr: float = Field(default=0.45, gt=0)
    rung_sigma_frac: float = Field(default=0.12, gt=0)
    rung_zone_half_atr: float = Field(default=0.18, gt=0)

    # risk / budget
    rung_count: int = Field(default=4, ge=1)
    rung_base_margin_usdt: float = Field(default=5.0, gt=0)
    rung_budget_multiple: float = Field(default=1.0, gt=0)
    max_symbol_margin_usdt: float = Field(default=30.0, gt=0)
    max_gross_margin_usdt: float = Field(default=45.0, gt=0)
    max_level_notional_usdt: float = Field(default=10.0, gt=0)
    max_spread_bps: float = Field(default=8.0, ge=0)

    # management / lock
    # 亏损分档减仓：ROE ≤ -阈值 时减掉剩余仓位的 loss_reduce_frac。
    loss_reduce_roe_1: float = Field(default=10.0, gt=0)
    loss_reduce_roe_2: float = Field(default=40.0, gt=0)
    loss_reduce_roe_3: float = Field(default=60.0, gt=0)
    loss_reduce_frac: float = Field(default=0.3333, gt=0, lt=1)
    # 盈利总阀门：ROE ≥ 阈值时全平剩余仓位。
    profit_take_roe: float = Field(default=80.0, gt=0)
    # 持仓超时：满 N 分钟后浮盈仍低于建仓以来峰值（未创新高）则整仓市价平掉。
    time_stall_enabled: bool = True
    time_stall_minutes: float = Field(default=30.0, gt=0)
    lock_trigger_roe: float = Field(default=12.0, gt=0)
    hedge_ratio: float = Field(default=0.50, gt=0, le=1)
    max_hedge_ratio: float = Field(default=0.60, gt=0, le=1)
    lock_slices: int = Field(default=2, ge=1, le=3)
    lock_slice_1_frac: float = Field(default=0.60, gt=0, le=1)
    lock_add_atr: float = Field(default=0.25, ge=0)
    lock_cost_multiple: float = Field(default=2.0, gt=0)
    lock_fee_bps: float = Field(default=8.0, ge=0)
    lock_funding_bps: float = Field(default=2.0, ge=0)
    max_lock_slippage_bps: float = Field(default=15.0, ge=0)
    unlock_confirm_bars: int = Field(default=2, ge=1)
    unlock_1_frac: float = Field(default=0.50, gt=0, le=1)
    lock_max_bars: int = Field(default=60, ge=1)
    hard_stop_roe: float = Field(default=18.0, gt=0)
    reentry_cooldown_s: int = Field(default=900, ge=0)

    # micro（1m 微结构价位修正）
    micro_enabled: bool = True
    micro_ema_fast: int = Field(default=8, ge=2)
    micro_ema_slow: int = Field(default=21, ge=3)
    micro_atr_n: int = Field(default=14, ge=2)
    micro_shift_atr: float = Field(default=0.25, ge=0)
    micro_clamp_lo_atr: float = Field(default=0.20, ge=0)
    micro_clamp_hi_atr: float = Field(default=0.50, ge=0)
    micro_requote_atr: float = Field(default=0.05, ge=0)

    # regime（突破确认后切轨）
    breakout_confirm_bars: int = Field(default=2, ge=1)
    breakout_buffer_atr: float = Field(default=0.25, ge=0)
    breakout_vol_ratio: float = Field(default=1.5, gt=0)
    breakout_retest_depth_atr: float = Field(default=0.20, ge=0)
    breakout_fail_atr: float = Field(default=0.80, ge=0)

    # breakout quality（突破当根的 1m 质量双闸门）
    breakout_quality_min_eff: float = Field(default=0.20, ge=0, le=1)
    breakout_quality_max_bar_atr: float = Field(default=3.0, gt=0)
    breakout_quality_size_frac: float = Field(default=0.5, gt=0, le=1)

    @model_validator(mode="after")
    def _check_band(self) -> "ResistanceBandConfig":
        if self.band_min_bps > self.band_max_bps:
            raise ValueError("band_min_bps 不能大于 band_max_bps")
        if self.entry_zone_lo >= self.entry_zone_hi:
            raise ValueError("entry_zone_lo 必须小于 entry_zone_hi")
        if self.ext_min_dist_w >= self.ext_max_dist_w:
            raise ValueError("ext_min_dist_w 必须小于 ext_max_dist_w")
        if self.grad_er_weak > self.grad_er_strong:
            raise ValueError("grad_er_weak 不能大于 grad_er_strong")
        if self.anchor_mode not in {"extreme", "band"}:
            raise ValueError("anchor_mode 只能是 extreme 或 band")
        return self


class Btp1Config(BaseModel):
    """BTP1 v6.0：前箱 fib618/382 位置约束 + runbox 严格突破。

    入场：runbox 贴箱沿限价；止损：前箱 fib500；止盈：2R。
    离场全部交给 Exit Governor，本配置不含离场参数。
    """

    model_config = {"extra": "ignore"}  # 兼容旧 JSON 字段

    enabled: bool = False
    # 止盈盈亏比（固定 2.0，不做 1.5R）。
    rr: float = Field(default=2.0, gt=0)
    # 固定单笔保证金（USDT）；>0 时优先于 margin_frac。
    fixed_margin_usdt: float = Field(default=100.0, ge=0)
    # 单笔保证金占可用权益比例（>0 时优先；与 fixed_margin_usdt 二选一）。
    margin_frac: float = Field(default=0.0, ge=0, le=1)
    # 固定杠杆；>1 时直接用。
    leverage: float = Field(default=100.0, gt=1)
    # 自适应杠杆上下限（固定杠杆 ≤ 1 时生效）。
    leverage_min: float = Field(default=1.0, ge=1)
    leverage_max: float = Field(default=125.0, ge=1)

    @model_validator(mode="after")
    def _check_btp1(self) -> "Btp1Config":
        if self.leverage_min > self.leverage_max:
            raise ValueError("leverage_min 不能大于 leverage_max")
        return self


class Btp2Config(BaseModel):
    """BTP2 斐波那契箱体趋势入场参数（重构版）；可选。

    三箱体模型 b0·b1·runbox，四种场景判定引擎。
    字段与 Rust `Btp2Params` 严格一一对应，fib 档位（23.6/38.2/50/61.8/78.6）硬编码。
    """

    model_config = {"extra": "forbid"}

    enabled: bool = False

    # ---- 箱体过滤 ----
    min_atr_ratio: float = Field(default=1.0, ge=1.0)
    atr_n: int = Field(default=30, gt=0)
    amp_n: int = Field(default=5, gt=0)

    # ---- 虚拟箱体 ----
    vbox_min_ratio: float = Field(default=0.382, gt=0.0, le=1.0)
    vbox_stop_ext: float = Field(default=0.166, ge=0.0)
    shadow_body_ratio: float = Field(default=1.0, ge=0.0)
    sc2_mid_tol: float = Field(default=0.10, ge=0.0, le=0.5)
    max_risk_ratio: float = Field(default=0.75, gt=0.0, le=1.0)

    # ---- 入场形态 ----
    tolerance_bps: float = Field(default=5.0, ge=0.0)
    entry_offset_bps: float = Field(default=1.0, ge=0.0)
    tp_r_multiple: float = Field(default=2.0, gt=0.0)

    # ---- 回测 ----
    warmup_boxes: int = Field(default=4, ge=2)


class ExitConfig(BaseModel):
    """止盈止损总阀门 —— v6.1 仅保留 R8 孤儿清理。

    R2 保本锁 / R3 阶梯锁盈 / R4 时间止损 已于 v6.1 全部下线。
    当前总阀门只做一件事：清理 strategy_positions 已消失但
    交易所账本里还挂着的 `exit_*` 孤儿止损单。
    """

    model_config = {"extra": "ignore"}  # 兼容旧 JSON 字段

    enabled: bool = True


class CoinGroup(BaseModel):
    description: str = ""
    symbols: list[str] = Field(min_length=1)
    leverage: float = Field(default=1, ge=1)
    resistance_band: ResistanceBandConfig | None = None
    btp1: Btp1Config | None = None
    btp2: Btp2Config | None = None
    exit: ExitConfig = Field(default_factory=ExitConfig)

    @model_validator(mode="after")
    def _one_strategy_per_group(self) -> "CoinGroup":
        # resistance_band 与 btp1 互斥（BTP2 独立并行，可同时启用）
        if self.resistance_band is not None and self.btp1 is not None:
            raise ValueError("同一分组不能同时配置 resistance_band 与 btp1")
        return self


class BacktestConfig(BaseModel):
    start_date: str
    end_date: str
    # 目录下放 <symbol>-1s.csv（ts_ms,price）；空字符串显式使用 legacy_5m。
    price_samples_dir: str = ""
    starting_balance_usdt: float = Field(gt=0)
    maker_fee: float = Field(default=0.0002, ge=0)
    taker_fee: float = Field(default=0.0005, ge=0)
    slippage_pct: float = Field(default=0.0005, ge=0)
    # 回测仓位账本：net_mode=单方向净仓；long_short_mode=多空双边（锁仓回测必需）。
    pos_mode: str = Field(default="net_mode", pattern="^(net_mode|long_short_mode)$")


class Config(BaseModel):
    config_version: str
    live: LiveConfig
    coin_groups: dict[str, CoinGroup]
    backtest: BacktestConfig | None = None

    @model_validator(mode="after")
    def _symbols_unique_across_groups(self) -> "Config":
        seen: dict[str, str] = {}
        for name, group in self.coin_groups.items():
            for sym in group.symbols:
                if sym in seen:
                    raise ValueError(
                        f"币种 {sym} 同时出现在分组 {seen[sym]} 和 {name}，组归属不唯一"
                    )
                seen[sym] = name
        return self

    def whitelisted_symbols(self) -> list[str]:
        seen: list[str] = []
        for group in self.coin_groups.values():
            for sym in group.symbols:
                if sym not in seen:
                    seen.append(sym)
        return seen

    def group_name_of(self, symbol: str) -> str | None:
        for name, group in self.coin_groups.items():
            if symbol in group.symbols:
                return name
        return None

    def group_of(self, symbol: str) -> CoinGroup | None:
        for group in self.coin_groups.values():
            if symbol in group.symbols:
                return group
        return None

    def strategy_set(self, symbols: list[str]) -> dict:
        """构建 Rust `StateSnapshot.params`（StrategySet）。

        透传 symbol / group / leverage 与分组上的策略参数（阻力带 / BTP1 / BTP2）。
        BTP1 和 BTP2 可在同一分组同时启用（独立并行，不互斥）。
        """
        out: list[dict] = []
        for symbol in symbols:
            group = self.group_of(symbol)
            if group is None:
                raise ValueError(f"币种不在配置 coin_groups 中: {symbol}")
            out.append(
                {
                    "symbol": symbol,
                    "group": self.group_name_of(symbol),
                    "leverage": group.leverage,
                    "resistance_band": (
                        group.resistance_band.model_dump()
                        if group.resistance_band is not None
                        else None
                    ),
                    "btp1": (
                        group.btp1.model_dump() if group.btp1 is not None else None
                    ),
                    "btp2": (
                        group.btp2.model_dump() if group.btp2 is not None else None
                    ),
                    "exit": group.exit.model_dump(),
                }
            )
        return {"symbols": out}
