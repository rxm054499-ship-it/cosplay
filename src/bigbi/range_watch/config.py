"""range_watch 独立配置 schema。

AGENTS.md §2：默认值的唯一来源。运行时不二次套默认。
与账户策略 Config 完全分离：
- 文件名 = account_name；
- `strategy` 必须是 "range_watch"，否则拒绝启动；
- 不加载白名单，币种池来自 OKX SWAP 接口。
"""

from __future__ import annotations

from pathlib import Path
from typing import Literal

from pydantic import BaseModel, Field, model_validator


class LiveConfig(BaseModel):
    """账户与实盘运行参数。"""

    demo: bool = True
    exchange: str = "okx"
    proxy: str = "http://127.0.0.1:7890"
    api_keys_ref: str = "range_watch_demo"
    margin_mode: Literal["isolated", "cross"] = "isolated"
    log_level: str = "info"


class CapitalConfig(BaseModel):
    """资金与预算。"""

    # 策略总预算占账户可用权益的比例（%）。
    strategy_budget_pct: float = Field(default=60.0, gt=0, le=100)
    # 单笔占策略预算的比例（%）。
    per_trade_pct: float = Field(default=15.0, gt=0, le=100)
    # 同时持仓上限。
    max_positions: int = Field(default=4, ge=1, le=20)
    # 费用预留（避免保证金计算时精度问题导致下单被拒）。
    reserve_fee_pct: float = Field(default=0.5, ge=0, le=10)


class ScanConfig(BaseModel):
    """扫描节奏与池子过滤。"""

    # ticker/全量扫描周期（秒）—— 一个整点扫一次够用。
    ticker_refresh_s: int = Field(default=900, ge=60)
    # 全量扫描周期（秒）—— 取 1h K 线、重新分类。
    hourly_scan_s: int = Field(default=3600, ge=300)
    # OKX 拉 1H K 线回看根数（72h 足够 EMA 预热）。
    lookback_hours: int = Field(default=72, ge=24)
    # 流动性/价差过滤。
    min_quote_volume_24h: float = Field(default=5_000_000, gt=0)
    max_spread_pct: float = Field(default=0.08, gt=0, le=5)
    # 上市天数下限（排除新币）。
    min_listing_days: int = Field(default=3, ge=0, le=3650)
    # 评分前 N 名进入 A 路径武装。
    focus_n: int = Field(default=3, ge=1, le=20)
    # 排除名单（临时下架币）。
    exclude_symbols: list[str] = Field(default_factory=list)


class ClassifyConfig(BaseModel):
    """横盘分类参数（与 range_watch.params.ScanParams 对齐）。"""

    range_bars: int = Field(default=8, ge=1, le=24)
    min_range_bars: int = Field(default=5, ge=1, le=24)
    max_box_pct: float = Field(default=2.0, gt=0, le=20)
    max_er: float = Field(default=0.30, gt=0, le=2)
    min_containment: float = Field(default=0.75, gt=0, le=1)
    max_slope_pct_per_hour: float = Field(default=0.15, gt=0, le=5)
    min_price_pos_in_box: float = Field(default=0.20, gt=0, le=0.5)

    # EMA
    ema_fast: int = Field(default=10, ge=1)
    ema_slow: int = Field(default=30, ge=1)
    ema_max_band_pct: float = Field(default=0.0, ge=0, le=10)
    ema_band_ref: float = Field(default=2.0, gt=0)
    w_ema: float = Field(default=0.15, ge=0, le=1)
    ema_trend_min_band_pct: float = Field(default=1.0, ge=0, le=10)

    # 前置脉冲
    impulse_min_bars: int = Field(default=3, ge=1)
    impulse_max_bars: int = Field(default=72, ge=3)
    pump_min_pct: float = Field(default=8.0, gt=0)
    pump_min_er: float = Field(default=0.55, gt=0, le=2)
    retrace_max: float = Field(default=0.50, gt=0, le=1)

    # 太阳太阴
    require_sun_moon: bool = True
    sun_moon_min_body_pct: float = Field(default=4.0, gt=0)
    sun_moon_min_body_ratio: float = Field(default=0.60, gt=0, le=1)
    sun_moon_lookback: int = Field(default=6, ge=0, le=24)
    sun_moon_max_bars: int = Field(default=3, ge=1, le=8)
    sm_max_age_hours: int = Field(default=12, ge=0, le=72)
    contrast_ratio: float = Field(default=0.50, gt=0, le=1)
    contrast_pre_bars: int = Field(default=24, ge=1, le=96)
    w_sun_moon: float = Field(default=0.15, ge=0, le=1)
    w_freshness: float = Field(default=0.20, ge=0, le=1)

    # 评分权重
    w_box: float = Field(default=0.35, ge=0, le=1)
    w_time: float = Field(default=0.20, ge=0, le=1)
    w_er: float = Field(default=0.20, ge=0, le=1)
    w_sym: float = Field(default=0.15, ge=0, le=1)
    w_vol: float = Field(default=0.10, ge=0, le=1)
    w_slope_penalty: float = Field(default=0.50, ge=0, le=2)
    time_ref_bars: int = Field(default=24, ge=1)

    # 触发价（D_entry / D4）
    move_ratio: float = Field(default=1.30, gt=1.0)
    min_move_pct: float = Field(default=0.30, gt=0)
    breakout_buffer_pct: float = Field(default=0.05, gt=0)


class EntryConfig(BaseModel):
    """A 路径入场（当前只做骨架；真实触发判定/开仓放在后续）。"""

    sudden_window_min: int = Field(default=3, ge=1, le=30)
    sudden_ratio: float = Field(default=0.80, gt=0, le=1)
    trigger: Literal["touch", "sustain_ms", "close_1m"] = "touch"
    sustain_ms: int = Field(default=1000, ge=100, le=60000)


class RangeWatchConfig(BaseModel):
    """range_watch 独立配置根对象。"""

    config_version: str = "0.1.0"
    strategy: Literal["range_watch"] = "range_watch"
    account_name: str = "range_watch_demo"
    live: LiveConfig = Field(default_factory=LiveConfig)
    capital: CapitalConfig = Field(default_factory=CapitalConfig)
    scan: ScanConfig = Field(default_factory=ScanConfig)
    classify: ClassifyConfig = Field(default_factory=ClassifyConfig)
    entry: EntryConfig = Field(default_factory=EntryConfig)

    @model_validator(mode="after")
    def _validations(self) -> "RangeWatchConfig":
        if self.strategy != "range_watch":
            raise ValueError(
                f"strategy 必须是 'range_watch'，收到 '{self.strategy}' —— "
                "请确认你没有误用账户策略配置文件"
            )
        if self.capital.per_trade_pct * self.capital.max_positions > 100:
            raise ValueError(
                "per_trade_pct × max_positions 不应超过 100，"
                f"当前 {self.capital.per_trade_pct} × {self.capital.max_positions}"
            )
        return self


# ---------------------------------------------------------------------------
# 加载
# ---------------------------------------------------------------------------

class ConfigError(Exception):
    pass


def load_config(path: str | Path) -> RangeWatchConfig:
    """从 JSON 读取 range_watch 配置。"""
    import json

    p = Path(path)
    if not p.exists():
        raise ConfigError(f"配置文件不存在: {p}")
    try:
        raw = json.loads(p.read_text(encoding="utf-8"))
    except json.JSONDecodeError as e:
        raise ConfigError(f"配置文件 JSON 解析失败: {e}") from e
    try:
        cfg = RangeWatchConfig(**raw)
    except Exception as e:
        raise ConfigError(f"配置校验失败: {e}") from e
    return cfg


# ---------------------------------------------------------------------------
# ClassifyConfig → Rust RangeWatchParams JSON
# ---------------------------------------------------------------------------

def classify_params_to_rust_json(cfg: ClassifyConfig) -> str:
    """把 ClassifyConfig 转成 Rust rw_classify_market 需要的 params JSON。"""
    import json

    return json.dumps(
        {
            "range_bars": cfg.range_bars,
            "min_range_bars": cfg.min_range_bars,
            "max_box_pct": cfg.max_box_pct,
            "max_er": cfg.max_er,
            "min_containment": cfg.min_containment,
            "max_slope_pct_per_hour": cfg.max_slope_pct_per_hour,
            "min_price_pos_in_box": cfg.min_price_pos_in_box,
            "ema_fast": cfg.ema_fast,
            "ema_slow": cfg.ema_slow,
            "ema_max_band_pct": cfg.ema_max_band_pct,
            "ema_band_ref": cfg.ema_band_ref,
            "w_ema": cfg.w_ema,
            "ema_trend_min_band_pct": cfg.ema_trend_min_band_pct,
            "impulse_min_bars": cfg.impulse_min_bars,
            "impulse_max_bars": cfg.impulse_max_bars,
            "pump_min_pct": cfg.pump_min_pct,
            "pump_min_er": cfg.pump_min_er,
            "retrace_max": cfg.retrace_max,
            "require_sun_moon": cfg.require_sun_moon,
            "sun_moon_min_body_pct": cfg.sun_moon_min_body_pct,
            "sun_moon_min_body_ratio": cfg.sun_moon_min_body_ratio,
            "sun_moon_lookback": cfg.sun_moon_lookback,
            "sun_moon_max_bars": cfg.sun_moon_max_bars,
            "sm_max_age_hours": cfg.sm_max_age_hours,
            "contrast_ratio": cfg.contrast_ratio,
            "contrast_pre_bars": cfg.contrast_pre_bars,
            "w_sun_moon": cfg.w_sun_moon,
            "w_freshness": cfg.w_freshness,
            "w_box": cfg.w_box,
            "w_time": cfg.w_time,
            "w_er": cfg.w_er,
            "w_sym": cfg.w_sym,
            "w_vol": cfg.w_vol,
            "w_slope_penalty": cfg.w_slope_penalty,
            "time_ref_bars": cfg.time_ref_bars,
            "move_ratio": cfg.move_ratio,
            "min_move_pct": cfg.min_move_pct,
            "breakout_buffer_pct": cfg.breakout_buffer_pct,
        }
    )
