# BTP2 策略委托逻辑（rev5.2，当前实现）

> 更新：2026-12-14　对应代码：`bot-rust/src/strategy/btp2/{mod.rs, entry.rs, exit.rs}`
> 下发链路：`orchestrator.rs::calc → signal_aggregator → position_sizer → executor`
> 旧版文档 `btp2_strategy.md` / `btp2_rev2_design.md` 为历史版本，以本文为准。
>
> **入场一律限价单**（`position_sizer.rs`：「入场挂单类型：一律限价」）——
> 不存在市价入场。所谓「贴价」= 以最新收盘价挂**穿价限价单**
> （limit buy @last：价格不高于 last 立即成交，价格封顶，无滑点失控）。

---

## 一、三层分离架构

| 层 | 职责 | 输出 |
|---|------|------|
| **L1 前置情景** | 已收盘 5m 箱体扫描 → 只定方向 | Side / None |
| **L2 runbox 路径** | k1/k2 + 实时价 + 虚拟箱体 → 只定路径 | RunForm |
| **L3 决策矩阵** | L1 方向 × L2 路径查表 → 入场 | (Side, 路径标记) |

三层严格分离：L1 不知道路径，L2 不知道方向，只有 L3 交叉。

## 二、数据结构

### 2.1 已收盘箱体（Box）
- 每 **5 根 1m K 线**（5m 桶）一个箱体，按 5 分钟整点对齐
- `low = min(low)`，`up = max(high)`，要求桶内 ≥5 根有效 K 线
- warmup：`5 × warmup_boxes + atr_n` 根 1m

### 2.2 runbox
- 当前**正在运行**的 5m 桶；决策用其中前两根已收盘 K 线 k1、k2

### 2.3 虚拟箱体 V(t)（VBox）
- 初始化 `build_vbox(k1, k2, amp.mean, vbox_min_ratio)`：k1/k2 极值；
  高度不足 `vbox_min_ratio × 加权平均振幅` 时按中点垫高
- **只扩不缩** `expand_to`：越界时实时极值刷新边界（未收盘不定型）
- **近侧重算** `recenter_near_side`：未越界时把箱体贴着现价按 ref 振幅重新垫高
  ——这是每秒重算后 SL 漂移的来源（见 §七、遗留问题）
- `vf50 = vbox.at(0.5)` = 箱体 50% 分位

## 三、L1 前置情景（只定方向）

扫描最近 ≤5 个已收盘箱体，相邻三元组 (b0, b1, b2) 判定，保留**最近一次**命中：

| 情景 | 判定 | 方向 |
|------|------|------|
| 一·多延续 `btp2_sc1_long_cont` | 低点连续抬高 + 上沿继续抬高 | **多** |
| 二·空衰竭 `btp2_sc2_short_exh` | 高点连续降低 + 铁底（下沿走平 ≤ tolerance_bps） | **多** |
| 三·空延续 `btp2_sc3_short_cont` | 高点连续降低 + 下沿继续降低 | **空** |
| 四·多衰竭 `btp2_sc4_long_exh` | 低点连续抬高 + 铁顶（上沿走平） | **空** |
| 五·坍缩 `btp2_sc5_collapse` | b1/b2 上下沿都走平 | 不做（REASON_WAIT） |
| 无匹配 Flat | — | 方向交给 L3 越界阴阳一致规则 |

铁顶/铁底只比较**相邻箱体的沿**（bps 容差），不看箱体内部 K 线。

## 四、L2 runbox 路径（只定路径）

判定顺序：**越界 → 中位回归 → 斜向**。

1. `detect_breakout`：k1/k2 任一 high > V.up（上破）或 low < V.low（下破）；
   有 L1 时收盘破 b2 沿也算；双向都破用收盘位置定向
2. 未越界时 `classify_runbox_form`（容差 `sc2_mid_tol × V.range()`）：
   - 中位回归·先阴后阳：k1.open 与 last 都贴 vf50，先跌后涨 → 多形态
   - 中位回归·先阳后阴：先涨后跌 → 空形态
   - 斜向上：c2 > open1、last ≥ vf50、低点抬高；斜向下相反
3. 未越界但重算后价格落到新边界外 → 转为越界

## 五、L3 决策矩阵

| L1 \ L2 | 越界·上破 | 越界·下破 | 中位·先阴后阳 | 中位·先阳后阴 | 斜向上 | 斜向下 |
|----|----------|----------|--------------|--------------|--------|--------|
| 多 | 入多 | 不做 | 入多 | 不做 | 入多 | 不做 |
| 空 | 不做 | 入空 | 不做 | 入空 | 不做 | 入空 |
| 无 | 入多* | 入空* | 不做 | 不做 | 不做 | 不做 |

\* 无前置情景时，越界方向必须与触发 K 线阴阳一致。
「越界」路径的触发 K 线：k2 也越界取 k2，否则 k1。

**长影回收过滤**：触发 K 线长影（影 > ratio × 实体）且收盘回落到 vf50 错误一侧 → 拒绝入场。

## 六、定价与委托（全部限价）

| 路径 | 入场单 | 入场价 | 止损 SL | 止盈 TP |
|------|--------|--------|---------|---------|
| 越界（贴价） | **限价**（穿价单） | `last`（最新收盘价） | `vf50`（虚拟箱体中位） | entry ± `tp_r_multiple × R` |
| 挂单（50% 分位） | 限价 | `vf50` | 多：`V.low − vbox_stop_ext × R`<br>空：`V.up + vbox_stop_ext × R` | 同上 |

- `R = |entry − stop|`；校验：`0 < R ≤ max_risk_ratio × V.range()`（`btp2_bad_risk` 拒单）
- 入场单是普通限价（贴价路径为穿价单，立即成交但价格封顶）；**绝不下市价单**
  （执行层 `_MARKET_ENTRY_REASONS` 白名单不含任何 BTP 原因码，市价开仓直接拒绝）
- 数量：`fixed_margin_usdt × stack_weight` 保证金 ÷ 杠杆（`FixedFracSizer`）
- **一次下发三件套**（reason 码）：
  - 入场 `btp2_dec_long` / `btp2_dec_short`（limit）
  - 止损 `btp2_sl`（algo_sl，reduce_only，数量=入场）
  - 止盈 `btp2_tp`（algo_tp，reduce_only，数量=入场）
- SL/TP 只在信号产出的那一瞬间下发一次，此后不漂移、不重挂

### 6.1 同向同策略闸门（entry_gate，2026-12-14 新增）

产出信号前检查，三条规则（原因码均已配报告中文释义）：

1. **`btp2_foreign_position`**：BTP2 自身已有同币同向 slice → 不加仓；
   自家残留入场挂单随闸门撤销（`btp2_entry_cancel`）
   ——注意是**同策略**口径：BTP1 与 BTP2 同向互不阻塞，各自独立计数
2. **`btp2_pending_entry`**：同价位（1e-4 相对容差）入场挂单已在途 → 不重发；
   价位变了 → 先撤旧挂新（挂单价冻结语义）
3. **`btp2_orphan_exit_cancel`**：开新仓前撤销自家孤儿 reduce_only 挂单；
   孤儿判定 = 既无自家 slice、也无同向净仓（账本漂移时旧 SL/TP 可能是净仓
   仅存保护单，保留不撤，reduce_only 成交数量自动夹到净仓）

## 七、遗留问题（详见 `docs/live_demo_issue_report_20261214.md`）

1. **SL/TP 生命周期与入场成交脱节**：入场限价单在途时 SL/TP 被 OKX 拒
   （51169 要求该方向已有持仓），成交后无补挂 → 裸仓窗口。修法：退出层按
   slice 账本的 stop/target 补挂。
2. **实盘账本失配**：净仓与 slice 账本不一致时只 warn 清零，需对账修复。
3. **触发价偏离规则**：OKX 要求 SL 触发价低于现价（51278）、TP 触发价高于现价
   （51277）——贴价路径 SL=vf50 距现价太近时会被拒；闸门修复后 SL 只下发一次，
   该问题只在入场前存在，但第 1 条补挂机制落地时仍需处理降级语义
   （SL 被拒 → 触发撤仓保护，而不是降级普通限价单）。

## 八、参数（Btp2Params）

| 参数 | 含义 |
|------|------|
| `min_atr_ratio` | b2 振幅 ≥ ratio × ATR(30) 才合格 |
| `atr_n` / `amp_n` | ATR 与加权振幅窗口 |
| `tolerance_bps` | 铁顶/铁底走平容差 |
| `sc2_mid_tol` | 中位回归判定容差（× V.range()） |
| `tp_r_multiple` | 止盈 R 倍数（2.0） |
| `vbox_min_ratio` | 虚拟箱体最小高度（× ref 振幅） |
| `vbox_stop_ext` | 挂单路径止损外扩倍数 |
| `max_risk_ratio` | R 上限（× V.range()） |
| `warmup_boxes` | 预热箱体数 |
| `shadow_body_ratio` | 长影判定比率 |
