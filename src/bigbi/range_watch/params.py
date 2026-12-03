"""range_watch 扫描参数（全部可调，默认值已用真实样例 UNITREE/APP 校准）。

P0 阶段参数放这里集中管理，便于后续按币种类别（杠杆/波动率分层）拆分覆盖。
所有百分比字段：不带 % 后缀的存小数（如 max_box_pct=7.0 表示 7.0%）。
"""

from __future__ import annotations

from dataclasses import dataclass


@dataclass
class ScanParams:
    # ---- 横盘窗口（最近 K 根已收盘 1H）----
    # K 取 4：只看最近 4h，抓"刚开始横盘"的新鲜 setup，避免抓到已横盘 8h+ 的衰退标的。
    range_bars: int = 4               # K：横盘窗口根数
    min_range_bars: int = 3           # 至少多少根才算横盘
    max_box_pct: float = 7.0          # 箱体高度 B 上限（%）。20x 小币自然波动大，默认放宽
    max_er: float = 0.35              # Kaufman 效率比上限（越低越横盘）
    min_containment: float = 0.70     # 收盘价落在箱体中部 60% 的占比下限
    max_slope_pct_per_hour: float = 0.30  # log(close) 线性回归斜率上限（%/h）
    min_price_pos_in_box: float = 0.15    # 现价距箱沿的最小距离（占半幅比例）

    # ---- EMA 辅助判断（横盘确认 + 评分加分）----
    ema_fast: int = 10                # 短期 EMA 周期（1H）
    ema_slow: int = 30                # 长期 EMA 周期（1H）
    ema_max_band_pct: float = 0.0     # EMA 快慢线带宽硬门槛上限（%）。0=关闭，只做评分加分
    ema_band_ref: float = 2.0         # 评分归一化参考：带宽 2% 时此项得 0 分
    w_ema: float = 0.15               # EMA 粘合度在评分中的权重（额外加分项）
    # 脉冲兜底：当价格脉冲扫描没找到干净脉冲时，用 EMA 趋势方向判定 post_pump/post_dump。
    # 快慢线偏离 ≥ 此阈值（%）且 fast>slow → post_pump；fast<slow → post_dump；否则 flat。
    ema_trend_min_band_pct: float = 1.0

    # ---- 前置脉冲扫描（在横盘窗口之前）----
    impulse_min_bars: int = 3         # 脉冲窗口最小根数（1H）
    impulse_max_bars: int = 72        # 脉冲窗口最大根数（1H）：扫 3~72h 内最干净的脉冲
    pump_min_pct: float = 5.0         # 脉冲幅度下限（%）
    pump_min_er: float = 0.40         # 脉冲"干净度"下限
    retrace_max: float = 0.60         # 脉冲后回吐比例上限（> 则视为已回吐，不当作 post_pump）

    # ---- 太阳太阴前驱（大阳/大阴之后的横盘，核心筛选信号）----
    # 只保留"前面有剧烈单根/短段大实体K线、随后突然静下来横盘"的状态切换，
    # 过滤掉温吞、规律的普通横盘。所有阈值均可 CLI 覆盖。
    require_sun_moon: bool = True         # 默认只保留有太阳太阴前驱的横盘；False 退回广义横盘
    sun_moon_min_body_pct: float = 4.0    # 段实体幅度下限（%）：|seg_close - seg_open| / seg_open
    sun_moon_min_body_ratio: float = 0.60 # 实体占整段高低幅度下限（影线越小越"实"）
    sun_moon_lookback: int = 6            # 段结束点距横盘起点的最大间隔（1H 根数）
    sun_moon_max_bars: int = 3            # 扫 1~此根数的连续段，取实体最强者
    # 新鲜度：太阳太阴段结束点距今 ≤ 此小时数才算"正在发生/刚发生"，过滤已衰退的老横盘。
    # 0 = 关闭新鲜度硬门槛（只做评分加分）。配合 range_bars=4，sm_age ∈ [4, sm_max_age]。
    sm_max_age_hours: int = 8
    contrast_ratio: float = 0.5           # 状态切换对比度：箱体 B% 须 ≤ contrast_ratio × 前驱窗口振幅%
    contrast_pre_bars: int = 24           # 前驱窗口：太阳太阴段之前 N 根（含段本身到横盘起点）的振幅参考
    w_sun_moon: float = 0.15              # 太阳太阴实体强度在评分中的额外加分项
    w_freshness: float = 0.20             # 新鲜度加分权重：太阳太阴越近满分越高

    # ---- 评分权重（和为 1；斜率作为额外惩罚项）----
    w_box: float = 0.35
    w_time: float = 0.20
    w_er: float = 0.20
    w_sym: float = 0.15
    w_vol: float = 0.10
    w_slope_penalty: float = 0.50     # 斜率惩罚：|slope|/max_slope × w_slope_penalty
    time_ref_bars: int = 24           # 评分里"横盘时长"归一化参考（24h 得满分）

    # ---- 触发价（A 路径）----
    move_ratio: float = 1.30          # 130% 杠杆涨幅
    min_move_pct: float = 0.30        # 触发距离绝对下限（%），防止超高杠杆算出过小距离
    breakout_buffer_pct: float = 0.05  # 箱沿突破 buffer（%）

    # ---- 流动性过滤 ----
    min_quote_volume_24h: float = 500_000     # 24h 成交额下限（USDT）。MVP 先宽，小币刚拉升缩量也能进
    max_spread_pct: float = 0.10            # 买卖价差上限（%）
    min_listing_days: int = 3               # 上市天数下限

    # ---- 数据 ----
    lookback_1h: int = 100            # 拉取的 1H K 线根数（需 ≥ range_bars + impulse_max_bars + 1）

    def __post_init__(self) -> None:
        if self.lookback_1h < self.range_bars + self.impulse_max_bars + 1:
            raise ValueError(
                f"lookback_1h({self.lookback_1h}) 必须 ≥ "
                f"range_bars({self.range_bars}) + impulse_max_bars({self.impulse_max_bars}) + 1"
            )
