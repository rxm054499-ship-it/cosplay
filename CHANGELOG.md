# Changelog

本文件记录**用户可见的行为变更**。所有条目以**仓库中实际代码**为准。
变更记入最上方的 `Unreleased`；发版时将 `Unreleased` 改为带日期的版本号。

格式参考 [Keep a Changelog](https://keepachangelog.com/)。

---

## Unreleased

### BTP1 离场调整：关闭 RSI/KDJ、量能 V 型衰竭、最小突破距离

- 关闭 `indicator_exit_enabled` 与 `rsi_pattern_enabled`；Runner 不再借用 RSI/KDJ 极值离场，只保留箱体 ROE 峰值停滞。
- 新增 `btp1_vol_shape_exit`：成交后逐根扫描正 V / 倒 V 量能形态，第二根 K 线“量能衰竭 + 价格未创新高/低”同时满足时，reduce-only 市价离场。
- 新增 `min_breakout_bps`（默认 0，`okx_02` 配 3bps）：严格突破必须越过箱体沿至少该幅度，过滤 10:05 那种只低 0.2bps 的假突破。
- 两触入场新增 `btp1_touch_stale`：最后一根已收盘已跑到箱体外时不再预挂沿价单，避免在远离沿的位置反向成交。
- 新增参数 `vol_shape_exit_enabled`、`vol_peak_ratio`、`vol_valley_ratio`、`vol_shape_max_bars`、`vol_shape_confirm_bars`、`min_breakout_bps`。
- 2026-12-08 BTC 单日回测：08:51 多单由 09:01 止损 -28.87U 改为 08:56 量能离场 -9.28U；10:09 远离沿反向空单已消除；10:08 多单仍被现有“上涨箱 + 纺锤否决 Long”拦截。

### BTP1 入场规则 v2：纺锤线与箱体趋势否决

- 纺锤线改为只看已收盘 1m：`实体/收盘价 ≤ spin_body_pct（默认 0.00075 = 0.075%）` 且上下影都大于实体，不再用“实体/全幅 + 双影 30%”旧口径；01:16（0.0608%）、01:18（0.0633%）这类小实体长影会被识别为纺锤。
- 箱体趋势改为**相对上一完整箱收盘**：本箱收盘较上一箱跌 `>= box_trend_min_pct（默认 0.05%）` 为下跌箱，顺势侧为 Short；上涨箱顺势侧为 Long。箱内有纺锤时只否决顺势侧，逆势侧突破照常放行。
- 监控块内出现纺锤不再放弃整箱（旧 `btp1_monitor_spin_veto` 行为移除）；改为逐根记录 `btp1_monitor_spin_watch`，收盘突破逆势侧时留痕 `btp1_reversal_confirmed`，即“先否决顺势侧，后续形态可修正方向”。
- 新增参数 `spin_body_pct`、`box_trend_min_pct`（Python `Btp1Config` 与 Rust `Btp1Params` 同步）；旧参数 `spin_trend_bars` / `spin_trend_move_pct` 保留但不再参与否决。
- 回测仍无 1s 数据，预测入场 A 自动关闭，只验证纺锤/箱体否决与下一根收盘突破入场。

### BTP1 两触入场（沿价预挂限价）

- 新增 `btp1_touch_entry`：监控块已收盘部分对上一箱上/下沿的触碰次数 ≥ `touch_min_count`（默认 2）时，在监控块最后一根开始前预挂**沿价限价单**；最后一根价格触碰该沿即按沿价成交，不等收盘，避免拖到下一箱体。
- 两触入场与原有“收盘突破 / 近突破”入场是**或**关系，互不影响；上下沿同时达标视为方向不明，跳过并留痕 `btp1_touch_ambiguous`。
- 纺锤单侧否决仍然生效：触碰方向若正是被否决的顺势侧，跳过并留痕 `btp1_touch_veto`。
- 止损沿用两触场景的参考 K 线（最后一根前一根）的 low/high，新增 `touch_entry_stop` 重建，避免持仓被误判为“无法推导止损”而强制离场。
- 新增参数 `touch_entry_enabled`、`touch_min_count`（Python `Btp1Config` 与 Rust `Btp1Params` 同步）。
- 两触必须是**同一方向**的两次（上沿两次或下沿两次）；上沿一次 + 下沿一次不算，方向不明时跳过。
- 箱体内纺锤 ≥2 根时，监控块可按“纺锤 → 逆势吞没 → 逆势侧突破”逐根修正一次初始否决；修正后顺势/逆势都不再拦。1 根纺锤仍只做单侧否决，两种决策互斥。
- 去掉平仓冷却：平仓后不再跳过任何 5m 箱体，下一箱体出现突破/两触即可入场（同一箱体仍受“突破只认一次”的自然约束）。
- 回测报告新增箱体类型：`纺锤单侧否决`（紫）、`末根破沿`（青）、`两者并存`（深紫，纺锤优先）；箱体内不再画通用决策横线，横线只表示**真实开仓委托价**，未平仓也会画。
- 报告的开仓委托价线、橙色 SL/TP 虚线加粗到 2px 以上并提高不透明度；每笔开仓单独补画，stacking/未平仓也能看见；修正决策仍用实线。

### BTP1 转折点提前离场（默认关闭）

- 新增 `btp1_reversal_exit`：最近一个已完成 5m 箱体相对前 N 个箱体创新低/新高、成交量放大，且最近收盘回到上一箱体内部的斐波那契位时，持仓提前限价止盈离场。
- 新增参数 `reversal_exit_enabled`、`reversal_fib_levels`、`reversal_fib_tol`、`reversal_vol_mult`、`reversal_lookback_boxes`、`reversal_min_profit_bps`、`reversal_exit_offset_bps`、`reversal_confirm_bars`，默认开启。
- `reversal_min_profit_bps` 默认 `-10000`，允许亏损时也按转折点提前离场；设为 `0` 可限制为只在浮盈时触发。
- 优先级位于时间止损之后、Runner/指标离场之前；可提前止盈或止损，不改变原始止损与固定 1.5R 止盈兜底。

### 回测报告可读性

- 平仓原因汇总与规则触发汇总改为“中文含义（reason code）”，并在规则汇总中保留币种与方向，便于对照 `btp1` 日志排查。
- K 线悬停提示新增振幅（绝对值与百分比）。
- 开仓委托价线改为多单绿色、空单红色虚线；开仓时预设的初始止损与 1.5R 止盈用橙色虚线；因保本、指标、RSI、Runner、时间止损等决策修正后的离场线用对应颜色实线标出。

### BTP1 动态离场与信号加权仓位（默认关闭）

- **1 秒级限价挂撤**：`entry_quote_enabled` 开启后，开仓窗口内每秒撤旧挂新，已成交 + 未成交始终等于目标仓位，收盘撤销剩余；`exit_quote_enabled` 对指标/RSI 提前离场同样每秒撤旧挂新，数量始终等于剩余持仓。
- **同向叠加（箱体轮换）**：新增 `max_stack_entries`（默认 1 = 保持“持仓期间不开新仓”）。大于 1 时持仓期间继续扫描新箱体，同向突破可叠加到原净仓，反向突破忽略并留痕 `btp1_stack_opposite_ignored`；同一 5m 块最多加一次，达到笔数上限留痕 `btp1_stack_limit`。叠加笔数由交易所开仓成交重建，重启可复原。
- **Runner 保留固定止盈兜底**：Runner 激活后不再撤掉 1.5R 止盈，价格到目标价仍可成交；Runner 仅在极值/停滞条件成立时提前离场。
- **旧箱体不阻断新箱体**：历史箱体的入场窗口已错过时继续扫描当前箱体，不再直接结束本轮决策。
- **实盘决策 trace**：新增 `live.btp1_trace_log`（`okx_02` 已开启）。开启后每个币种的决策原因组合变化时写一条 `btp1` 日志，便于对照 K 线排查“信号没触发/被拦截/离场原因”。
- **时间止损**：`time_stop_enabled` 开启后，入场 K 线后第 `time_stop_bars`（默认 8）根 1m 开盘市价离场；Runner 用独立上限 `time_stop_runner_bars`。触发时先撤该仓位全部 reduce-only 挂单。
- **RSI 6/12/24 + KDJ(9,3,3)**：指标共振改为至少 `rsi_extreme_min_count` 条 RSI 与 K/D 同处极值区；新增 `rsi_pattern_enabled` 的 RSI 尖峰反向序列与价格/RSI 背离离场（需浮盈 ≥ `div_min_profit_bps`）。
- **失败箱体计数**：自最近一次止盈以来统计无有效突破的已完成 5m 箱体，命中 `failed_box_threshold` 时登记 `s9/s9u/s9d` 信号；回测与实盘均从 K 线历史重算，止盈成交时重置。
- **信号统计与凯莉仓位**：开仓意图携带 `s1…s9` 信号编号；回测/实盘按平仓净盈亏维护在线胜率，`signal_sizing_enabled` 开启后按叠加胜率与分数凯莉缩放保证金，样本不足或冷启动不放大。
- **回测报告**：开仓标记改用 `opened_ms`，指标副图改为 RSI6/12/24 与 KDJ 的 K/D/J。
- 以上开关默认 `false`；不改变未显式开启的账户行为。

### 新增 BTP1 1m 箱体突破剥头皮策略

- 5 分钟整点起取 5 根已收盘 1m 画箱体；箱体后最多监控 5 根，只用收盘价确认突破，未突破的监控块直接成为下一箱体。
- 突破后下一根开盘**限价**入场（默认比现价让步 1bp，60s 未成交撤单并等下一个整点）；止损放在突破 K 线另一端，止盈 = 1.5R。
- 若入场价已越过原止损，改用突破 K 线前一根极值；仍无有效 R 才放弃。
- 单笔保证金 = 可用权益 × 30%；杠杆在 50–100x 内按 `position-tiers` 的 MMR 自适应，50x 仍会先于强平则不入场；持仓期间不数箱。
- 止盈用 reduce-only 限价（maker），止损用 `algo_sl` 条件止损；回测按真实逐仓杠杆模拟强平。
- 配置：`coin_groups.<组>.btp1`；与 `resistance_band` 同一分组互斥。缺失 MMR 档位时 fail closed。

### BTP1 固定单笔保证金
- 新增 `fixed_margin_usdt`：大于 0 时每笔按固定 USDT 保证金下单，优先于 `margin_frac`；可用权益不足或超过总保证金上限时不入场（fail closed）。

### BTP1 三个过滤阀门
- **保本止损**（`be_trigger_r` 默认 1.2、`be_buffer_bps` 默认 12）：持仓最大浮盈达到 1.2R 后，把止损移到入场价 ± 12bps；现价已越过保本价时直接 reduce-only 市价平仓。止盈仍按原始 1.5R 计算。回看区间缺 K 线时不移动止损（fail closed）。
- **近突破**（`near_breakout_bps` 默认 2）：除严格收盘突破外，盘中刺破箱体沿且收盘距沿 ≤2bps、同时同一监控块内此前已有 K 线极值接近同一边沿（容差内，允许未刺破）时也算突破。同一根同时满足上下两侧近突破时不交易并留痕。
- **纺锤线否决**（`spin_trend_bars` 默认 10、`spin_trend_move_pct` 默认 0.5）：箱体内最后一根纺锤线（实体 ≤10%、上下影各 ≥30%）之前累计下跌 ≥0.5% 且为阳线时只否决做空；对称地，此前上涨 ≥0.5% 且为阴线时只否决做多；反向突破仍可执行。历史不足时只留痕、不否决。
- 三者均由 Rust 纯决策实现；不需要新增持久化状态，重启后可由 K 线 + 交易所挂单重建。保本止损采用“先挂新止损、确认回显后再撤旧止损”，避免替换期间裸仓。

### BTP1 近突破实体门槛 + 监控块纺锤线否决
- 近突破新增 `near_min_body_frac`（默认 0.5）：候选 K 线实体/全幅必须 ≥ 阈值，长影小实体不再算合格近突破；设为 0 可关闭该门槛。
- 新增监控块纺锤线否决：箱体后的监控块中，若在有效突破前出现纺锤线（实体 ≤10%、上下影各 ≥30%），该箱体双向都不做；突破后出现的纺锤线不影响本次交易。

### BTP1 R 口径、成本闸门与斐波那契回撤
- 新增 `r_mode`：`entry_stop`（现行，止损=突破极值）、`avg_open_extreme`（止损=(突破开盘+突破极值)/2）。只改止损参考，止盈仍为 1.5R；止损可由 K 线重建。
- 新增 `min_tp_bps` 成本闸门（默认 14bps）：`1.5 × R` 的毛止盈距离不足以覆盖手续费+止损滑点时直接不开仓，并留痕 `btp1_cost_gate`。
- 新增 `fib_enabled` / `fib_ratio`：严格弱突破（实体在箱外 < 箱内）时，等待回踩触达 Fib 位并再次收盘突破，在 Fib 位挂限价；止损=箱体另一端，止盈=1.5R；挂单到当前 5 分钟监控块结束。默认关闭。
- 近 7 天与 12-05 单日对比：R_A 优于 R0；Fib 条件过严（单日仅 1 笔成交），暂不作为默认。

### BTP1 指标离场、Runner 动态止盈、突破预测与整点重力节点

- 新增 RSI(14) 与 KDJ(9)（1m 已收盘计算）：`indicator_exit_enabled` 开启后，持仓仍有浮盈且 RSI/KDJ **共振**进入极值（多超买 / 空超卖）时，立即挂 reduce-only 限价平仓；指标回中性且未成交则撤单恢复固定止盈。默认关闭。
- 新增 Runner 动态止盈：`runner_enabled` 开启后，入场后 3 根 1m 内 MFE ≥ 1.0R 或 ROE ≥ 30% 视为盈利暴增，撤销固定 1.5R 止盈；入场后第 2 个完整 5m 箱体起，任一相邻箱体 ROE 峰值不再创新高，或指标共振极值，立即限价平仓。默认关闭。
- 新增突破进行时预测入场：`pred_entry_enabled` 开启后，当前 1m 尚未收盘但已强势越沿、接近收线（默认最后 20%）且仍贴本根极值，直接市价入场，不等下一根开盘；止损用形成中 K 线的 low/high。需要 1 秒成交样本，legacy 1m 回测自动跳过。默认关闭。
- 新增整点重力节点：`gravity_enabled` 开启后，每小时 `:00 / :30 / :45` 的 15m 块内，任一 1m 刺破前两根 15m 上下沿即给方向信号；BTP1 同向入场时按 `gravity_boost_mult`（默认 1.5）放大仓位，受总保证金上限约束，不独立开仓、不否决反向单。默认关闭。
- 对账层 `Position` 新增实际开仓杠杆 `leverage`（交易所 `lever`）；Runner 的 ROE 峰值依赖它，缺失时该规则 fail closed。
- 新增参数全部写入账户配置；`okx_02.json` 已显式补齐，默认均为关闭状态。

### 回测引擎：BTP1 入场当根 K 线内撮合止损/止盈

- 修复 BTP1 入场当根 K 线的止损/止盈要等到下一根 K 线才参与撮合的问题：现在入场 K 线内即按该根 high/low 撮合；同一根同时触及止损与止盈时，保守先按止损成交。
- 同根平仓的 `btp1_last_exit_ms` 记为平仓 K 线开盘时间，下一箱体按该 K 线所属 5 分钟块之后对齐，不再多跳一个块。
- 该变更会改变 BTP1 回测的成交时点、后续箱体对齐与整体结果；实盘仍以交易所条件单的实际触发为准。

### 双向持仓状态管理（多空并存）

- 多空并存时按三状态处理（状态判定：多头入场价 vs 空头入场价相对现价）：
  - **双双浮盈**：在中轨提前挂 reduce-only 限价单（只挂未穿越现价的一侧），价格回穿中轨自动平掉对应侧，占优侧滚盈持有至中轨；状态离开双盈时撤销残留滚盈单，双盈期间阶梯止盈让位。
  - **一盈一亏**：仅当本根 15m 收盘价刚穿越中轨时触发一次——上穿加多减空、下穿加空减多；有利侧按半档预算市价加仓，不利侧整侧被动限价减仓（与亏损分档减仓互斥，防超减）。
  - **双双浮亏**：不新增动作，维持现有亏损分档减仓，等状态自然走到一盈一亏。
- 回测报告新增"多空并存状态统计"：按每根 15m 收盘采样，连续同状态合并为状态段，段内有成交的段剔除（去重），列出三种状态的段数/占比/累计根数/平均持续。
- 单元测试覆盖 7 个状态路径；本周 SOL 回测无并存窗口，行为零变化（净盈亏不变）。

### 持仓超时浮盈回撤平仓（30 分钟）

- 新增 `time_stall_enabled = true`、`time_stall_minutes = 30`：建仓满 30 分钟后，若当前浮盈仍低于建仓以来的最大浮盈（未创新高），取消阶梯止盈并整仓市价平掉（最大仓位先平），本轮不再加仓。
- 峰值只由快照内 1m K 线从建仓时刻回看；K 线窗口未覆盖建仓时刻时不触发（fail closed）。仍在亏损的仓位不触发，继续走亏损分档减仓。
- 回测报告新增两张表：**开仓分档平均成交**（入场/补仓/追仓 × 档位，含最小/最大名义额）与**平仓分档平均盈利**（`band_tp_l1..n` 的净盈利），全部按实际成交统计，不做均分假设。

### 回测报告按周期分面板展示各自轨道

- 诊断数据新增 1h/4h 摆动高低轨（与决策层同源，基于同一 1m 窗口重采样），并附带 `atr_1h`、`atr_4h`、`vol_scale`。
- 可视化报告每个周期面板只画自己的轨道：15m 面板为结构带，1h 面板为紫色虚线 1h 摆动轨，4h 面板为橙色点划线 4h 摆动轨，日图不再叠加 15m 带。
- 15m 面板的中枢、极值轨与预测轨由虚线/点线改为细实线，避免视觉上被误认为曲线断点。

### 大周期波动率修正 15m 轨道

- 15m 仍是唯一决策周期；新增 1h/4h 的 ATR 与摆动区间（不计算大周期 EMA/MACD，避免超长周期预热）。
- 波动率倍数 `scale = clamp(0.5×ATR1h/(2×ATR15m) + 0.5×ATR4h/(4×ATR15m), 0.5, 2.0)`，同时缩放 15m 入场阶梯间距与 TP 档距。
- 15m 区间上下沿与 1h/4h 的 120 根摆动高低点取并集（只扩不缩）。

### 盈利总阀门

- 新增 `profit_take_roe = 80`：ROE 达到 80% 时全平该方向剩余仓位（`band_profit_take`）。
- 与 ATR 止盈阶梯并存，谁先成交算谁；被动限价执行。
- 运行态多空分账 `profit_take_stage_long/short`，旧状态文件 fail-closed。

### 亏损分档减仓（替代 -8% 一次性软减仓）

- 新增三档 ROE 阈值 `loss_reduce_roe_1/2/3 = 10/40/60`：`ROE ≤ -10% / -40% / -60%` 时逐档减仓，每档减掉触发时剩余仓位的 `loss_reduce_frac`（默认 1/3）。
- 第 1 档在最近摆动区间的 1/8 回撤点挂 reduce-only 限价；第 2 档直接挂现价被动侧；第 3 档清掉剩余全部仓位；上一档未成交前不叠加下一档。释放的保证金不再自动加仓对侧。
- 运行态 `soft_reduce_done` 改为多空分账的 `loss_reduce_stage_long/short`；旧状态文件按 fail-closed 置满，重启不重放减仓。

### 趋势过强判定改用 EMA9 与 ATR 偏离

- `ema_fast` 默认周期由 20 调整为 9（15m），中枢、主方向与斜率随之更灵敏。
- `band_trend_too_strong` 判定不再用「EMA 快慢差 + MACD 柱」，改为：**现价与预测下一段都同向偏离 EMA9 超过 `trend_max` 个 ATR**；`trend_max` 默认由 1.5 收紧为 1.0（SOL 回测中 0.8/1.0/1.35 三档取最优）。预测轨不可用时退化为只看现价。
- `ER ≥ grad_er_weak` 的梯度模式豁免保留。

### 止盈档距收紧

- `tp_step_atr` 默认值由 0.5 调整为 0.27：梯度限价止盈的档间间隔改为 `0.27 × ATR`，档位更密、单档利润更薄，需确认扣费后仍满足 `tp_min_profit_bps`。

### 删除非梯度加仓与锁仓/解套

- 删除 `band_rung_*` 非梯度加仓档位：持仓后只保留梯度回撤加仓（`band_trend_add_*`）。
- 删除锁仓/解套链路（`band_hedge_*`、`band_unlock_*`、`band_lock_timeout`）及对应的运行时状态更新，持仓生命周期只保留软减仓。
- 波动骤增（`band_vol_spike`）撤掉逆势挂单后，补一张**顺势回撤限价**：价格必须在现价外侧，不追价。

### 回测报告决策原因分析

- 移除「委托/成交明细」列表；决策原因分析按方向拆分，并为原因码补充中文说明。
- 决策表隐藏 `band_rung_*`（加仓档位）、`band_unlock_*`（解锁）、`band_hedge_*`（锁仓对冲）三类原因，占比按剩余行重新计算。
- 决策表不再显示原始因子代码（仅中文说明）；`band_vol_spike` 说明修正为实际的「单根 1m 振幅超过阈值」。

### 抵抗带中枢跟随现价

- 新增 `band_center_follow`（默认 0.6）：抵抗带中枢在 EMA 快慢中值基础上按比例向现价靠拢，显著减小强趋势中的带滞后（上涨带整体上移、下跌整体下移）。设为 0 恢复旧行为。
- 上下轨仍关于新中枢严格对称，宽度计算不变。

### 极值轨去趋势修正

- 极值轨改为**去趋势加权分位**：窗口内每根 high/low 先减去当时的 EMA 快慢中值、再加回当前中枢，然后取 5%/95% 加权分位。上涨时下轨随趋势上移（不再被旧低点锚死）、上轨不再紧贴现价；下跌镜像。
- 极值轨允许进入主带，但**绝不越过中枢**（`lo ≤ center ≤ hi`），并保留 `ext_min_gap_atr`（默认 1.2）的价格侧安全间距，避免挂出可立即成交的反向单。
- 新增**极值轨趋势不对称** `ext_trend_asym`（默认 1.5，按 ER 缩放）：强势上涨时下轨收紧贴近、上轨外扩；强势下跌镜像。
- 极值确认（`extreme_confirm_bars`）改在去趋势后的坐标上判定，与最终轨道口径一致。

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
- 新增**预测阻力轨**（`forecast_frac / forecast_widen_k / forecast_vol_boost / forecast_max_shift_atr / forecast_min_confidence`）：用窗口首/尾各 25% 的均值定方向，只向下一段外推；ATR 分位越高（波动骤增）顺势侧外推与加宽越明显，平静时保持收敛；中枢偏移受 ATR 限幅，带宽受 `band_max_bps` 约束。Range 且置信度达标时，入场锚点改用预测轨提前挂单；置信度不足时不输出预测轨。报告叠加预测上/下轨。
- 突破入场新增 **1m 质量双闸门**（`breakout_quality_min_eff / breakout_quality_max_bar_atr / breakout_quality_size_frac`）：突破当根 1m 方向效率不足或单根冲击过大（或数据缺失）时按比例降仓，reason 标记 `_lowq`，不再按满仓追突破。
- 委托带改为铺在**预测轨 ↔ 已确认极值轨**之间，按正态分布梯度分配；波动骤增（ATR 分位 > 95%）时只暂停逆势侧，顺势侧保留委托，并撤掉逆势挂单。
- 回测报告新增委托带绘制：展示**模型想象**的委托带（只看结构轨，不依赖是否成交/是否有挂单），绿色=多头、红色=空头、灰色虚线=波动骤增暂停的逆势仓；带内短线粗细表示正态权重；持仓时同时展示下一档加仓带。
- 新增**趋势偏斜**（`skew_atr / counter_min_er / trend_er_n`）：用 15m 方向效率比（ER）与 `slope_ema` 得到趋势偏斜，整条委托带沿趋势方向平移——优势方更靠近价格（不再滞后），逆势方更远（不再提前）；顺势侧回踩深度收窄、逆势侧加深，ER 超阈值时逆势侧再提高确认分并缩仓。
- 新增**梯度回撤阶梯**（`grad_step_frac / grad_min_depth_atr / grad_er_strong / grad_er_weak`）：ER 达阈值进入梯度模式，顺势侧改从摆动高/低点按 1/8、1/4、3/8、1/2 取档挂回撤单；ER 越强只允许浅档（1/8、1/4），越弱允许深档。梯度模式下不再因区间结构失效（低包含/未触及/趋势过强）而完全放弃入场。
- 新增**趋势追仓与逆势延迟**（`counter_swing_buffer_atr / grad_add_rungs`）：梯度模式下持仓顺势侧改用摆动高/低点的 1/8、1/4 档**限价**加仓（全部为限价单，不使用 trigger/市价），并在基础 rung 外额外允许 `grad_add_rungs` 档，摆动极值移动时加仓价随之跟随，解决“大顺势不追仓”；逆势侧想象带改挂在大摆动极值之外 `counter_swing_buffer_atr`，且需 KDJ 反向交叉确认，避免“大逆势刚启动就进场”。
- 超大波动阀门改为**单根 1m 振幅**：`(high-low)/close ≥ vol_spike_1m_pct`（默认 1%）时暂停逆势侧并撤其挂单，不再依赖 15m ATR 分位；`atr_rank` 仍用于锁仓触发与评分。
- ATR 波动阀门由"当前值在历史中的百分位"改为 **z-score**：`(ATR - 窗口均值) / 窗口标准差`，再经 logistic 映射回 0~1，原有 `0.95` 暂停逆势、`0.60` 锁仓触发等阈值语义不变；窗口仍由 `atr_rank_n` 控制。
- 入场不再用趋势/动量/评分/价差阀门：结构可用时直接在「极值轨—预测轨」区间提前挂双边限价单，仅保留 ATR 分位 >0.95 时暂停逆势侧；结构有效性不再看带内包含率与触及次数。
- 删除不再生效的参数：`forecast_widen_k`、`forecast_vol_boost`、`breakout_tp_atr`、`min_edge_bps`。
- 极值轨入场带改用**影线/实体标准差**：按最近 `shadow_sigma_n` 根统计上影线、下影线、实体标准差（指数加权，半衰期 `shadow_sigma_halflife`，越新权重越高）；极值外侧深度 = `shadow_sigma_mult × 对应影线σ`，内侧宽度 = `shadow_sigma_mult × 实体σ`（均不低于 `ext_buffer_atr × ATR`）；**极值预测轨 `hi_next/lo_next` 改为「`forecast_tail_n` 短窗口极值 + 影线σ + 0.1ATR」并限制在中枢之外**，极值更新即修正，不再按整条带宽度慢速外推。趋势偏斜、摆动梯度追仓与波动暂停阀门保持不变。
- 止盈改为**梯度限价单**：盈利覆盖 `tp_min_profit_bps`（手续费+滑点）后，从成本价起按 `tp_step_atr × ATR` 分 `tp_levels` 档挂 reduce-only 限价单，不再依赖中枢；价格或数量偏离目标、且已挂满 `tp_requote_ms`（默认 30s）时自动撤旧挂新，偏离阈值 `tp_requote_bps`。
- 移除**止损与全平退出**：不再挂 `algo_sl`（含对冲仓止损），`management` 不再因结构失效 / `hard_stop_roe` / 锁仓超时发出全平；只保留软减仓、锁仓、分批解锁与梯度限价止盈。软减仓与解锁改为贴近现价的 **reduce-only 限价单**（平多挂在现价上方、平空挂在现价下方），不再使用市价单。持仓在结构失效或深套时一律扛单，由锁仓/减仓管理风险。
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
