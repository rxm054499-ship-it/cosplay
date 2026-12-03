# Changelog

本文件记录**用户可见的行为变更**。所有条目以**仓库中实际代码**为准。
变更记入最上方的 `Unreleased`；发版时将 `Unreleased` 改为带日期的版本号。

格式参考 [Keep a Changelog](https://keepachangelog.com/)。

---

## Unreleased

### 策略层重置：ACZ 移除（破坏性变更）

- **删除 ACZ 全部策略代码**：`range_breakout.rs`（A/C 路径）、`z_trend.rs`（Z 策略）、`exits.rs`（ACZ 统一退出）。
- **删除 ACZ 全部参数**：`RangeBreakoutConfig` / `ZTrendConfig`、Rust `RangeBreakoutParams` / `ZTrendParams`、顶层 `allocation_pct` / `z_trend_allocation_pct`。
- **配置精简**：`configs/okx_01.json`、`okx_demo_main.json`、`okx_02.json` 移除 `strategies` 与预算字段；`config_version` 升至 `0.6.0`；分组 `z_scalp` 更名为 `alt`。
- **决策入口**：`orchestrator::calc_orders` 当前无策略，返回空意图；`strategy_diagnostics` / `settlement_diagnostics` 返回空列表。
- **执行层**：市价开仓不再按 ACZ reason 放行；当前一律拒绝，等待新策略显式登记。
- **回测**：撮合框架保留，移除 ACZ 专用 TP/SL 补挂与 `zt_` 分支；当前零成交。

### 阻力带四层架构（代码脚手架）

- 新增 Rust 模块：`features/`（EMA/MACD/KDJ/ATR/VOL/VWAP/OBV）、`structure/`（阻力带 + 极值轨）、`entry/`（`EntryPolicy` + `band_v1`）、`ladder/`（正态分位价位）、`risk/`（保证金/名义价值闸门）。
- `orchestrator` 改为只做 `Feature → Structure → Entry → Ladder → Risk` 组装；1m K 线在 Rust 内聚合成完整 15m K 线。
- 持仓后行为：首仓成交后按持仓保证金推算已成交档位，只给主方向挂下一档加仓；逆势侧不再加仓。
- 自动补挂 `algo_tp`（回中枢）与 `algo_sl`（带失效价 + ATR 缓冲）；交易所条件单 reason 为空时按 side/price/reduce_only 去重，避免重复补挂。
- 结构失效或 `ATR_rank > 95` 时撤销未成交的 `band` 入场单；极端波动保留止盈止损。
- 执行器把策略 reason 编码进 OKX `clOrdId`（`bigbi` 前缀），对账时恢复为 `band...`，使撤单能区分本策略挂单与手工单。
- 新增锁仓/解套评审稿：`docs/strategy/lock_hedge_unwind.md`，明确净仓模式不支持锁仓、软减仓优先、部分对冲、成本门槛与回测双边账本要求。
- 新增 `management/` 层：软减仓、硬止损、`long_short_mode` 下的分批锁仓、分批解锁、带失效全平。
- 快照新增 `pos_mode` 与 `band_state`；Python 新增 `BandStateStore`（`band_state.json`）持久化 `lock_used / soft_reduce_done / lock_started_ms / unlock_stage`。状态缺失时 Rust fail closed，不再新开锁仓。
- 市价减仓（`band_soft_reduce / band_closeall / band_unlock_*`）增加进程内去重，避免持仓回显延迟导致重复减仓。
- 锁仓默认仅限价对冲，不开放市价开对冲仓；净仓模式（`net_mode`）只允许减仓/止损。
- Python `CoinGroup` 新增可选 `resistance_band` 配置；未配置时 Rust 侧为 `None`，策略保持关闭，现有配置与实盘行为不变。
- 回测升级为 `(symbol, side)` 双边账本：`backtest.pos_mode` 可选 `net_mode` / `long_short_mode`；锁仓回测必须用后者，净仓模式仍拒绝反向开仓。
- 回测内同步模拟 `band_state`：开仓建 fresh 状态，`band_soft_reduce` / `band_hedge` / `band_unlock_*` 按委托推进，平仓后清理。
- 阻力带改为**两条对称轨**：中枢 `C = (EMA_fast + EMA_slow) / 2`，上轨 `C + W`（空头阻力）、下轨 `C − W`（多头支撑）；取消 VWAP 混合中枢与斜率偏斜。带宽仍取 `max(k_atr·ATR, k_sigma·σ)` 并按 bps 夹取。
- 新增 `micro/` 1m 微结构层：用 1m EMA 差/ATR 得到微偏移，对档位锚点做有限幅修正（`micro_shift_atr`，上下钳制），并按 `micro_requote_atr` 阈值重挂，降低 15m 极值轨的滞后。
- 新增 `regime/` 突破切轨：连续 N 根 15m 收盘突破极值轨且量能/动量同向时，进入 `breakout_up/down`；只做顺势回踩（旧极值轨转支撑/阻力），突破期放行 `ATR_rank>95` 入场，出场上限价改为 `breakout_tp_atr`、失效轨 `breakout_fail_atr`；顺势仓在 management 中跳过软减仓/锁仓。该判定无状态，重启可重现。
- 回测报告：决策/平仓原因中文化；每币种输出 15m / 1h / 4h / 1d 多周期图（日图最后），叠加阻力带上/下轨、中枢、极值轨、候选档位线与切轨状态。
- 极值轨改为**指数加权分位**（`extreme_decay_halflife`）：越新的高低点权重越高，旧极值随半衰期自然衰减，降低等权分位对陈旧高点的粘滞。
- 新增**预测阻力轨**（`forecast_frac / forecast_widen_k / forecast_max_shift_atr / forecast_min_confidence`）：用窗口首/尾各 25% 的均值定方向，只向下一段外推，中枢偏移受 ATR 限幅、带宽仅轻微扩张；Range 且置信度达标时，入场锚点改用预测轨提前挂单。置信度不足时不输出预测轨。报告叠加预测上/下轨。
- 突破入场新增 **1m 质量双闸门**（`breakout_quality_min_eff / breakout_quality_max_bar_atr / breakout_quality_size_frac`）：突破当根 1m 方向效率不足或单根冲击过大（或数据缺失）时按比例降仓，reason 标记 `_lowq`，不再按满仓追突破。
- 新增 Rust 单测 41 项（含 1m 微结构、突破切轨、双边账本：同 symbol 多空并存、reduce 只平对应方向、净仓拒绝反向开仓）、Python/parity 契约测试 125 项；`cargo test`、`pytest`、`check-config` 均通过。

### 文档与变更记录初始化

- 重制新策略设计稿：`docs/strategy/cos_band_pseudo_martingale.md`。统一使用“阻力带”术语，移除“旗杆/旗形”；补充 EMA/MACD/KDJ/ATR/VOL 指标职责、六维入场评分、**极值轨挂单锚点**、正态分布价位梯、伪马丁档位、锁仓解套、大波动与顺势加仓规则。
- 删除 ACZ 策略文档、`configs/range_breakout_fields_zh.md`、`acz-strategy-overview/` 与历史 ACZ 计划文档。
- 新增 `docs/strategy/README.md` 作为策略文档索引。
- 新策略设计稿：`docs/strategy/cos_band_pseudo_martingale.md`（CosPlay 阻力带 + 有界伪马丁，讨论稿，未实现）。
- `README.md`、`04-项目框架目录.md`、`05-项目启动指南.md` 同步为“无启用策略”状态。

### 验证

- `cargo test` 通过（当前无策略单测）。
- `pytest tests/python` 115 项通过。
- 三个账户配置 `check-config` 通过；`okx_02` 仍为非 demo 安全红线。
