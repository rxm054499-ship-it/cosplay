# 全市场横盘扫描 + 顺势预判开仓（独立策略）设计草案

> 日期：2026-11-24
> 状态：**讨论稿，未实施**
> 定位：独立策略、独立配置、独立运行进程，**不接入现有 `range_breakout` 决策链**，不读写现有策略状态。

### 决策记录（2026-11-24）

| 编号 | 结论 |
|---|---|
| D1 | 触发距离：`max(1.30 / L, min_move_pct)`，即 130% 杠杆涨幅（BTC 100x ≈ 1.30%） |
| D2 | 杠杆：**直接使用交易所最大杠杆 `L`**（按币种自动取 `instruments.lever`） |
| D3 | 方向：脉冲后只挂顺势侧；纯横盘两侧都挂，先触发者成交、另一侧撤销 |
| D4 | 触发价：取较远者 `max(130% 距离, 箱沿 + buffer)`，确保触发发生在箱体之外 |
| D5 | 增加"瞬间拉升"过滤：最近 `W` 分钟涨幅需达到总距离的 `sudden_ratio`，缓慢上涨不触发 |
| D6 | 排名：**所有合格币种全部排名并武装**，前 3 名额外建立长连接、启用突破路径 |
| D7 | 独立配置：新增独立配置文件与启动入口，启动时只读取它，不枚举币种 |
| D8 | 前三名专属退出：不做静态止盈，改为在**有利一侧反复挂单/撤单**，价格慢逼近就撤，只有快速冲击才成交 |
| D9 | 止盈统一为**追逐持盈（trailing）**：不设固定止盈价，按峰值 ROE 回撤离场；前三名用挂撤执行，其余用移动止盈 |
| D10 | 周期任务降频：不再每 5s 对账，行情/触发仍走 WS 实时，REST 刷新与对账 **15 分钟一次** |
| D11 | 仓位预算：策略总预算 = **可用权益 `availEq` 的 60%**（已扣保证金，与现有系统 `allocation_pct=60` 同口径）；单笔 = `min(availEq × 15%, 剩余预算)`，最多 4 仓 |
---

## 0. 一句话目标

每小时扫描 OKX 全部 USDT 永续合约，从小时级 K 线中找出三类"横盘币"：

1. 纯横盘（无前置脉冲）；
2. 拉升后横盘；
3. 下跌后横盘。

对入选币种，以**现价为锚**，在上下方按"130% 杠杆涨幅"（`1.30 / L`，BTC 100x ≈ 1.30%）计算预判触发价，价格到达且满足"瞬间拉升"速度条件后**顺势**开仓；所有合格币种全部排名，前 3 名额外建立 WebSocket 长连接：入场后不做静态止盈，改为**追逐持盈 + 有利侧反复挂撤**，慢逼近就撤，只有快速冲击才成交；当前小时振幅超过横盘箱高时也立即顺势开仓。本策略占用可用权益 `availEq` 的 60%（已扣持仓/挂单保证金，随占用动态下降），最多 4 个持仓。

---

## 1. 与现有系统的边界

| 项目 | 现有系统 | 本策略 |
|---|---|---|
| 决策入口 | `orchestrator::calc_orders` | 新增 `range_watch` 独立入口 |
| 配置 | `configs/<account>.json` | 新目录/新文件，仍遵守"文件名 = account_name" |
| 日志 | `logs/<account>/` | 独立子目录，避免混读 |
| 仓位状态 | `decision_state.json` / gate_states | 独立状态文件，不共享 |
| 币种范围 | 配置白名单 | 全市场扫描 + 流动性过滤 + 黑名单 |
| 进程 | `bigbi live` | `bigbi range-watch`（独立进程，可与现有策略同账户） |

铁律不变：

- **Rust 拥有交易行为**：横盘分类、触发价、开平仓判定放 Rust；Python 只做交易所 I/O、配置、缓存、对账。
- **非 demo 禁止 AI 委托**：本策略的启动、试跑、回测均先用 demo 账户。
- **不伪造输入**：缺 K 线、缺合约规格、WS 断线时 fail closed（暂停新开仓），不得用中性值补齐。
- **单币单方向、默认不加仓**：本策略不启用 DCA/马丁/网格，`max_entries = 1`。

> 默认与现有策略共用同一账户，预算基准取可用权益 `availEq`（已扣保证金），天然自限；如需硬隔离，可改用独立子账户/独立 demo 账户（见 §6.3 可选隔离），但不是必需。

---

## 2. 术语与符号

| 符号 | 含义 |
|---|---|
| `L` | 该币种交易所允许的最大杠杆（`instruments.lever`，已按币种不同） |
| `MMR` | 维持保证金率（`position-tiers` 返回，仅用于开仓后的强平安全检查） |
| `P0` | 锚定现价（整点开盘价或扫描时 mark，**冻结一整个小时**） |
| `move_ratio` | 杠杆涨幅比例，默认 `1.30`（=130% ROE） |
| `D_entry` | 触发距离 = `max(move_ratio / L, min_move_pct)` |
| `W` | 瞬间拉升观察窗口，默认 3 分钟 |
| `sudden_ratio` | 最近 W 分钟涨幅占总距离的最低比例，默认 0.80 |
| `B` | 箱体高度 = `(max(high) − min(low)) / mid`，最近 K 根已收盘 1H |
| `ER` | Kaufman 效率比 = `|C_n − C_0| / Σ|C_i − C_{i−1}|` |
| `K` | 横盘窗口根数（默认 8 根 1H） |
| `M` | 前置脉冲窗口根数（默认 6 根 1H） |

---

## 3. 核心公式：130% 杠杆涨幅

### 3.1 定义

在杠杆 `L` 下，价格变动 `1/L` 对应 **100% ROE**。因此：

```
130% ROE 对应的价格变动 = 1.30 / L
D_entry = move_ratio / L          // move_ratio 默认 1.30
```

| 币种 | L | 100% ROE 对应价格 | 130% ROE 对应价格 `D_entry` |
|---|---:|---:|---:|
| BTC | 100x | 1.00% | **1.30%** |
| ETH | 50x | 2.00% | **2.60%** |
| 小币 | 20x | 5.00% | **6.50%** |

这就是用户要的"一瞬间涨幅百分之 1.3"（BTC 100x）。它是一个**信号阈值**，不是强平距离：

- `D_entry` 可以大于 `1/L − MMR`，因为开仓发生在价格已经走完这段涨幅之后，而不是提前持仓等它走；
- 开仓后的止损距离是另一个参数，必须远小于 `1/L − MMR`，否则会先于止损被强平。

### 3.2 为什么不再用 90%×(1/L−MMR)

旧口径是"把入场价放在强平线内侧"，适合提前挂单；本策略要的是"价格已经暴力拉升/砸盘 130% 杠杆涨幅"这个事件本身。两者目的不同：

| 口径 | 用途 | 结果（BTC 100x） |
|---|---|---|
| `0.9×(1/L−MMR)` | 贴着强平线提前埋伏 | 约 0.54%，太小，横盘内噪声即可触发 |
| `1.30/L` | 确认主力瞬间拉升/砸盘 | **1.30%**，明显超出箱体噪声 |

配置项：

```jsonc
"move_ratio": 1.30,        // 130% 杠杆涨幅；可按币种覆盖
"min_move_pct": 0.30       // 绝对下限，防止超高杠杆小币算出过小距离
```

最终：

```
D_entry = max(move_ratio / L, min_move_pct)
```

### 3.3 "缓慢增长不算"：瞬间拉升过滤（新增）

只看总涨幅会把一整小时的慢牛也算进去。必须在触发时刻额外检查**最近一小段窗口内的速度**：

```
total_move  = |P_now − P0|
recent_move = |P_now − P_now−W|     // W = sudden_window_min，默认 3 分钟
```

触发条件：

```
total_move  ≥ D_entry
recent_move ≥ sudden_ratio × D_entry   // sudden_ratio 默认 0.8
```

含义：从锚点到触发价的总涨幅要够 130%，且其中至少 80% 是在最近 3 分钟内完成的——也就是"一下子砸上去"，而不是慢慢磨上去。

配置：

```jsonc
"sudden_window_min": 3,
"sudden_ratio": 0.80
```

> 对 20x 小币，`D_entry=6.5%`，要求 3 分钟内走完 5.2%，触发会非常稀少。这是"主力拉升"语义的必然结果；如果觉得太严，可把 `sudden_ratio` 降到 0.6，或允许按分组覆盖。

### 3.4 杠杆仍用交易所最大杠杆（D2）

实际杠杆 = `instruments.lever`。需要正视两个后果：

- 100x 下往返 taker 成本约 `0.10%` 价格 = **10% ROE**，1.3% 的涨幅对应约 130% 毛 ROE，扣费后仍充足；
- 但 1.3% 是"瞬间涨幅"，入场时价格已经在短线高位，回撤 0.6% 就会触及强平。**止损必须放在 `1/L − MMR` 内侧**，且最好配合"突破失败立即离场"，不能扛单。

---

## 4. 市场状态判定（小时级）

### 4.1 数据

- 每个候选币：最近 `72` 根**已收盘** 1H K 线（3 天），时区默认 UTC+8，可配置。
- 只使用 `confirm=1` 的 K 线；未收盘 K 线绝不进入判定。
- 全市场先做流动性过滤，再拉 1H K 线，避免 200+ 币种逐个请求。

### 4.2 特征

对最近 `K` 根（默认 8）横盘窗口：

```
box_high  = max(high[-K:])
box_low   = min(low[-K:])
B         = (box_high − box_low) / mid
ER_K      = |close[-1] − close[-K-1]| / Σ|close[i] − close[i-1]|
contain   = 窗口内收盘价落在 [box_low + 0.2B, box_high − 0.2B] 的占比
slope     = 对 log(close) 做线性回归的归一化斜率（每小时 %）
```

对前置 `M` 根脉冲窗口（紧邻横盘窗口之前）：

```
ret_M       = close[box_start−1] / close[box_start−M−1] − 1
impulse_ER  = |ret_M| / Σ|close[i] − close[i-1]|    // 脉冲是否"干净"
retrace     = 脉冲结束后回吐幅度 / 脉冲总幅度
```

### 4.3 判定顺序

```text
1) 先判"是不是横盘"
   B ≤ max_box_pct
   且 ER_K ≤ max_er
   且 contain ≥ min_containment
   且 |slope| ≤ max_slope_pct_per_hour
   且 横盘根数 ≥ min_range_bars
   且 P0 位于箱体内部（距上下沿均 ≥ min_price_pos_in_box × B）

2) 再判"横盘之前有没有脉冲"
   post_pump:  ret_M ≥ +pump_min_pct  且 impulse_ER ≥ pump_min_er
               且 retrace ≤ retrace_max
   post_dump:  ret_M ≤ −pump_min_pct  且 impulse_ER ≥ pump_min_er
               且 retrace ≤ retrace_max
   flat:       不满足以上任一脉冲条件

3) 否则不是候选
```

### 4.4 评分与排名

**所有合格币种全部参与排名并武装**，不再只取前 N；排名只决定"重点关照"的前 3 名：

- 第 1~3 名：额外建立 WebSocket `trades` 长连接，启用 B 路径；
- 第 4 名及以后：只启用 A 路径，用批量 ticker / 定时轮询监控；
- 若合格币种超过 `max_armed`（默认 0 = 不限制），才按评分截断，仅作为资源保护。

```
score = w_box  × (1 − B / max_box_pct)
      + w_time × min(1, K_actual / max_range_bars)
      + w_er   × (1 − ER_K)
      + w_sym  × contain
      + w_vol  × 成交量萎缩比
      − w_slope× |slope|
```

建议权重都放进配置，默认 `w_box=0.35, w_time=0.20, w_er=0.20, w_sym=0.15, w_vol=0.10`。

### 4.5 稳定性

- **确认机制**：连续 `confirm_scans`（默认 2）次整点扫描都判定为同一状态，才允许武装。
- **失效条件**（任一触发即撤销触发价）：
  - 价格收盘突破箱体上/下沿超过 `box_break_buffer_pct`；
  - `B` 膨胀到 `max_box_pct × 1.3` 以上；
  - 状态类型翻转（如 post_pump → post_dump）；
  - 超过 `max_arm_age_min`（默认 120 分钟）。
- **不追价**：触发价一旦武装就冻结，不随现价滚动重算；否则价位永远在 1.3 倍杠杆距离之外，永远不触发。

---

## 5. 两条执行路径

### 5.1 A 路径：固定距离预判（所有入选币）

**锚点**：`P0` 取整点开盘价（或扫描时刻 mark），冻结到下一个整点。

| 状态 | 方向 | 触发价（已含 D4） |
|---|---|---|
| post_pump | 只做多 | `P_up = max(P0 × (1 + D_entry), box_high × (1 + breakout_buffer_pct))` |
| post_dump | 只做空 | `P_down = min(P0 × (1 − D_entry), box_low × (1 − breakout_buffer_pct))` |
| flat | 两侧都武装 | 同时计算 `P_up` / `P_down`，先触发者成交，另一侧立即撤销 |

> D4 的效果：当 `130% 距离` 小于箱沿距离时，触发价被箱沿"顶"到箱体之外；当 `130% 距离` 大于箱沿距离时（高杠杆下更常见），触发价由距离决定。两种情况都保证不会在箱体内部误触发。

**触发判定**（必须同时满足距离 + 速度 + 确认方式）：

```
total_move  = |P_now − P0| ≥ D_entry
recent_move = |P_now − P_now−W| ≥ sudden_ratio × D_entry
```

即：既要走够 130% 杠杆涨幅，又要在最近 `W` 分钟内完成其中至少 `sudden_ratio` 的比例。缓慢磨上去的行情不触发。

确认方式三选一：

1. `touch`：最新成交价触及/穿过触发价（WS 成交驱动，延迟最低）；
2. `sustain_ms`：价格越过触发价并持续 `N` 毫秒（过滤单笔插针）；
3. `close_1m`：最近一根已收盘 1m K 线收盘越过触发价（最保守，信号最慢）。

**下单方式**（二选一，见 §12 Q4）：

- `local`：本地监控 + 触发后市价下单（实现简单，进程离线即失效）；
- `conditional`：在 OKX 预挂条件单/止盈止损单（进程离线仍有效，但需要额外的订单生命周期管理与撤单对账）。

### 5.2 B 路径：前三名长连接突破（top 3）

- 对评分前三的横盘币订阅 `trades`（已有 `OkxWs` 可复用/派生），第 4 名以后不启用 B。
- 维护**横盘箱体上下沿** `box_high / box_low` 与箱高 `B`（来自 §4.2，整点刷新）。
- 触发条件（"当前波动超出通过往振幅"）：

```
当前小时振幅 amp_now = (high_so_far − low_so_far) / mid

多：last_price ≥ box_high × (1 + breakout_buffer_pct)
    且 amp_now ≥ B × breakout_amp_mult
空：last_price ≤ box_low × (1 − breakout_buffer_pct)
    且 amp_now ≥ B × breakout_amp_mult
```

- `breakout_buffer_pct` 默认 `0.05%`；`breakout_amp_mult` 默认 `1.0`（当前小时振幅至少达到横盘箱高的 1 倍）。
- 同样叠加瞬间过滤：最近 `W` 分钟涨幅 ≥ `sudden_ratio × B`，避免缓慢突破。
- 触发后市价开仓，标记 `rw_B`。

### 5.3 A/B 冲突处理

同一币种可能同时满足 A 和 B。建议：

- **同一币种同一时间只允许一个路径持仓**；
- top 3 币种启用 B 时，默认**关闭该币种的 A**（避免重复触发）；
- 或 A/B 都保留但共享"单币单仓"闸门，先成交者锁定，另一路径进入冷却。

### 5.4 前三名专属：追逐持盈 + 有利侧挂撤

这是长连接的核心用途，**只对 `focus_n = 3` 的币种启用**，第 4 名以后仍用移动止盈（不使用高频挂撤）。

#### 5.4.1 基本动作

入场后不在固定价位挂止盈，而是持续在**有利一侧**挂 `reduce_only` 限价单：

| 持仓 | 有利侧 | 挂单价 |
|---|---|---|
| 多单 | 卖出（上方） | `max(last_price, best_bid + tick) + offset_bps` |
| 空单 | 买入（下方） | `min(last_price, best_ask − tick) − offset_bps` |

价格**快速冲击**穿过挂单价 → 成交；价格**缓慢逼近** → 撤单，按新价重新挂到更有利的位置。

#### 5.4.2 挂撤循环

```text
1. 挂 reduce_only 限价单（post_only 可选）
2. 每收到一笔成交/盘口变化：
   a. 若价格快速穿过挂单价 → 成交，结束
   b. 若价格距挂单价 ≤ approach_bps，且逼近速度 ≤ slow_velocity_bps_per_s
      → 判定为"慢逼近"，撤单
   c. 撤单成功后，按最新价重新挂到有利侧 offset_bps 外
3. 部分成交 → 剩余仓位继续循环
4. 挂单年龄 > max_quote_age_ms → 主动撤单重挂，避免长期暴露
```

"慢逼近就撤"的目的：不把筹码卖给磨上去的行情，只在瞬间冲击时成交。这样同一段涨幅可以被反复利用，而不是一次性卖掉。

#### 5.4.3 追逐持盈：峰值回撤保底

挂撤负责"尽量卖在尖峰"，但不能保证一定成交。因此同时维护**持仓期峰值 ROE**：

```
若 peak_roe ≥ trail_activate_roe_pct
且 peak_roe − current_roe ≥ trail_retrace_roe_pct
→ 立即市价平仓
```

也就是：价格冲高时让挂单去追；一旦从峰值回撤到容忍度，不再挂撤，直接市价落袋。这样不会出现"一直撤单、最后利润全回吐"。

配置：

```jsonc
"trail_activate_roe_pct": 30,   // 峰值 ROE 达到 30% 才启动追逐持盈
"trail_retrace_roe_pct": 10    // 从峰值回撤 10 个百分点即市价平仓
```

#### 5.4.4 关键限制：它不是止损替代品

必须说清楚：

- 挂撤只优化**有利方向**的离场价格；
- 如果价格直接反向，有利侧的挂单永远不会成交，仓位仍会在 `1/L − MMR` 处被强平；
- 逐仓模式下最大损失 = 该笔保证金，这是"小单"策略可接受的成本；
- 若要限制单笔亏损，必须另设**硬风险退出**：`risk_exit_pct`（价格百分比）触发后市价平仓，且该距离必须小于强平距离。

建议默认开启 `risk_exit_enabled`，但允许按币种关闭；关闭后就是"以逐仓保证金为最大损失"的模式。

#### 5.4.5 参数

```jsonc
"exit_churn": {
  "enabled": true,
  "focus_only": true,
  "offset_bps": 5,                 // 挂单距现价的最小有利偏移
  "approach_bps": 3,               // 距挂单价多近算"逼近"
  "slow_velocity_bps_per_s": 0.5,  // 低于该速度视为慢逼近
  "max_quote_age_ms": 1500,        // 挂单最大存活时间
  "min_requote_interval_ms": 500,  // 两次挂/撤的最小间隔
  "max_quotes_per_min": 60,        // 单币每分钟挂撤上限
  "post_only": true,               // 避免吃单
  "risk_exit_enabled": true,
  "risk_exit_pct": 0.30,           // 100x 下约 30% ROE，必须 < 强平距离
  "fallback_tp_roe_pct": 60,       // 迟迟不成交时的保底止盈
  "fallback_wait_s": 30
}
```

> `trail_activate_roe_pct` / `trail_retrace_roe_pct` 是全局 `exit` 配置，挂撤模式直接复用，不重复定义。

#### 5.4.6 执行约束

- 只允许 top 3 开启，避免触发 OKX 下单/撤单频控；
- 每次挂单带唯一 `clOrdId`，先撤旧单再挂新单，防止重复挂单；
- 撤单失败要重试并记 WARN，不能假设撤单成功；
- WS 断线时立即停止挂撤，保留现有仓位与可选硬风险退出；
- 所有挂撤动作写入独立日志，便于复盘"为什么这单没成交"。

---

## 6. 开仓后的持仓管理

退出统一为**追逐持盈（trailing）**，不再设固定止盈价；区别只在执行方式：

- **前 3 名**：按 §5.4 有利侧挂撤追逐，峰值回撤保底；
- **第 4 名及以后**：用普通移动止盈，峰值 ROE 回撤即市价平仓。

| 项目 | 初值（待校准） | 说明 |
|---|---|---|
| 止盈模式 | 追逐持盈 `trailing` | 不设固定止盈价 |
| 追踪启动 `trail_activate_roe_pct` | 30% ROE | 峰值达到后才开始跟踪 |
| 追踪回撤 `trail_retrace_roe_pct` | 10 个百分点 | 从峰值回撤即市价平仓 |
| 止损 `sl_roe_pct` | 10% ROE | 仅第 4 名以后使用；必须验证在强平线内侧 |
| 保底盈亏比 | ≥ 1.5 | 扣除往返手续费后仍为正 |
| 最大持仓时长 | 240 分钟 | 可配置，两套退出共用 |
| 冷却 | 平仓后至下一整点 | 避免同小时反复进出 |
| 加仓 | 禁止 | `max_entries = 1` |
| 双向持仓 | 禁止 | 单币单方向 |

> 注意：100x 下 10% ROE 止损只有约 0.10% 价格，几乎必然被分钟级噪声扫掉；而 0.60% 价格（60% ROE）才是强平线。前 3 名靠挂撤 + 峰值回撤退出；第 4 名以后若用静态止损，应放在 20%~40% ROE 之间，且必须小于强平距离。

### 6.1 手续费敏感度（必须写进验收标准）

```
往返 taker 成本 ≈ 2 × taker_fee + 2 × slippage
100x 时，价格 0.10% ≈ 10% ROE
```

因此：`trail_activate_roe_pct + trail_retrace_roe_pct` 的组合必须保证扣费后仍为正；建议代码里直接做校验，配置不满足时 `check-config` 直接报错。

### 6.2 强平保护

- 开仓成交后读取交易所返回的 `liqPx`（或按 MMR 重算）；
- 若止损价 `SL` 与强平价距离小于 `min_liq_gap_pct`（默认 0.05%），拒绝该笔开仓；
- 不允许把止损挂在强平线之外。

### 6.3 仓位预算：剩余可用权益的 60%

预算基准取交易所返回的**可用权益 `availEq`**：

- OKX `GET /api/v5/account/balance` → USDT 账户明细的 `availEq`；
- 项目里即 `okx_rest.usdt_equity_and_available()` 的第二个返回值，也就是现有 live engine 的 `_available_usdt`；
- `availEq` 已经扣除了**现有持仓保证金 + 未成交挂单冻结 + 预估手续费**，天然就是"扣掉已用之后还剩多少"的口径。

因此**不需要再人为切 40%，也不需要跨进程 `capital_ledger`**：谁先占用保证金，`availEq` 就对谁下降，本策略只在剩余部分里取 60%。

```
策略总预算 = availEq × strategy_budget_pct          // 默认 60
单笔保证金 = min(availEq × per_trade_pct, 策略剩余预算)   // 默认 per_trade_pct = 15
最大持仓数 = max_positions                            // 默认 4
约束  ：per_trade_pct × max_positions ≤ strategy_budget_pct   // 15 × 4 = 60 ≤ 60
```

含义：

- 4 仓打满时，本策略最多占用 `availEq` 的 60%，给同账户其他策略与波动预留 40%；
- 每开一笔，保证金被冻结 → `availEq` 下降 → 下一笔预算自动变小，动态自限；
- 单笔 15% 是上限，实际取 `min(单笔上限, 剩余预算)`，避免最后几笔超配；
- 回测中 `availEq` 用模拟账户的可用权益（权益 − 已用保证金），随盈亏滚动。

> 与现有 `range_breakout` 对齐：现有配置 `allocation_pct` 默认就是 60（占可用权益）。本策略沿用同一基准，只是把"按币种均分 × 凯莉"换成"按剩余预算均分"。

#### 预算统计与刷新

- 策略侧只额外追踪**自己**已占用的额度（持仓保证金 + 本策略未成交开仓单 + 预估手续费），用于算"策略剩余预算"；账户级扣减已由 `availEq` 承担；
- `availEq` 随 15 分钟对账刷新一次，不在每个 tick 重算，避免预算抖动；
- **新开仓前**用最近一次 `availEq` 校验单笔上限；若距上次对账已超过 `reconcile_s`，先拉一次 `/account/balance` 再下单，防止窗口内超配；
- 持仓数不足 `max_positions` 时，也不允许单笔超过 `策略剩余预算`。

#### 可选：物理隔离（子账户 / 独立账户）

默认与现有策略同账户即可。若仍想消除两个进程在同一 `availEq` 上的竞态，可把本策略放到独立子账户或独立 demo 账户：

- 子账户内的 `availEq` 就是本策略的全部预算，`strategy_budget_pct` 仍按 60 计算，**不需要主账户划转 40%**；
- 子账户创建、API Key（只读 + 交易，不开提币）、资金划转一律在 OKX 网页手动完成，**不把主账户 Key 交给交易进程**；
- demo 若不支持子账户，就新建一个独立 demo 账户，只放计划用于本策略的虚拟资金，效果等价。

### 6.4 预算的实现要点

1. 读取：复用 `okx_rest.OkxRest.usdt_equity_and_available()`，取 `(eq, availEq)`；`availEq` 即预算基准。
2. 配置（完整 JSON 见 §8.2）：

```json
"capital": {
  "strategy_budget_pct": 60,
  "per_trade_pct": 15,
  "max_positions": 4,
  "reserve_fee_pct": 0.5
}
```

3. 启动日志必须打印：账户权益 `eq`、可用权益 `availEq`、策略总预算（`availEq × 60%`）、单笔上限（`availEq × 15%`）、当前持仓数与剩余预算（不回显 secret）。
4. `check-config` 必须校验 `per_trade_pct × max_positions ≤ strategy_budget_pct`（详见 §8.3）。

---

## 7. 全市场扫描与数据接入

### 7.1 标的池

1. `GET /api/v5/public/instruments?instType=SWAP`：取 `state=live`、`settleCcy=USDT`、`ctType=linear`。
2. `GET /api/v5/market/tickers?instType=SWAP`：一次拿到全部最新价、24h 成交额、买一卖一。
3. 过滤：
   - 24h 成交额 ≥ `min_quote_volume_24h`（默认 5,000,000 USDT）；
   - 买卖价差 ≤ `max_spread_pct`（默认 0.08%）；
   - 排除黑名单（稳定币、股票代币、刚上市不足 `min_listing_days` 的合约）；
   - **不按成交额截断**：合格币种全部进入分类与排名；`max_symbols_fetch=0` 表示不限制，仅作为极端情况下的资源保护。
4. 1H K 线：
   - 首次启动：`/api/v5/market/candles?bar=1H&limit=100`，不足 72 根用 `history-candles` 补齐；
   - 之后每个整点只增量拉最近 2 根，其余走本地缓存；
   - 请求按 100~150ms 间隔串行/小并发，避免触发 OKX 频控。

> 币种池完全来自交易所接口，不在配置里枚举。配置只描述"过滤规则 + 参数默认值"，新增/下架币种无需改配置。

### 7.2 时序

| 时刻 | 动作 |
|---|---|
| 启动 | 拉合约池 + tickers → 过滤 → 拉 1H → 分类 → **全部合格币种排名并武装** → 订阅前 3 的 `trades`，其余订阅 `tickers` |
| 每笔成交 / 盘口变化 | 更新价格；检查 A 触发价与瞬间速度；前 3 名持仓执行 §5.4 挂撤循环；检查追逐持盈、硬风险退出、超时 |
| 私有 WS 订单频道 | 实时更新成交、部分成交、撤单结果，驱动本地订单状态 |
| **每 15 分钟** | 刷新 tickers（成交额/价差）、持仓/挂单 REST 对账、清理孤儿单；不再每 5s 轮询 |
| 整点 + 1min | 用新收盘 1H 重新分类 → 重新排名 → 重设 `P0` 与触发价 → 换订阅 |

### 7.3 断线与降级

- WS 断线：**暂停新开仓与挂撤**，持仓改用 REST 轮询兜底；断线期间临时把对账频率提升到 60s，恢复后回到 15 分钟；
- K 线缺失/合约规格缺失：该币种标记不可用，不参与排名；
- 行情时间戳异常：fail closed，不触发。

---

## 8. 独立配置文件与启动方式

### 8.1 新配置文件

新增 `configs/range_watch_demo.json`，**文件名 = `account_name`**，与现有账户配置完全分离：

- 启动时只读取这一份文件，不与 `okx_demo_main.json` 等现有配置合并；
- 配置里没有币种白名单/枚举，币种池全部来自 OKX 接口；
- `strategy` 字段必须是 `range_watch`，否则拒绝启动，避免误用现有配置；
- 日志、状态文件、缓存都按该 `account_name` 独立存放。

启动方式：

```bash
.venv\Scripts\python.exe -m bigbi range-watch --config configs/range_watch_demo.json
```

`bigbi range-watch` 是独立子命令：只跑本策略，不启动现有 `range_breakout`、不加载现有 gate 状态、不碰现有仓位。

### 8.2 配置草案

```json
{
  "config_version": "0.1.0",
  "strategy": "range_watch",
  "account_name": "range_watch_demo",
  "live": {
    "demo": true,
    "proxy": "http://127.0.0.1:7890",
    "api_keys_ref": "range_watch_demo",
    "margin_mode": "isolated"
  },
  "capital": {
    "strategy_budget_pct": 60,
    "per_trade_pct": 15,
    "max_positions": 4,
    "reserve_fee_pct": 0.5
  },
  "scan": {
    "ticker_refresh_s": 900,
    "reconcile_s": 900,
    "hourly_offset_s": 60,
    "lookback_hours": 72,
    "timezone": "Asia/Shanghai",
    "min_quote_volume_24h": 5000000,
    "max_spread_pct": 0.08,
    "min_listing_days": 3,
    "max_symbols_fetch": 0,
    "max_armed": 0,
    "focus_n": 3,
    "exclude_symbols": []
  },
  "classify": {
    "range_bars": 8,
    "min_range_bars": 5,
    "max_box_pct": 2.0,
    "max_er": 0.30,
    "min_containment": 0.75,
    "max_slope_pct_per_hour": 0.15,
    "min_price_pos_in_box": 0.20,
    "pump_lookback_hours": 6,
    "pump_min_pct": 8.0,
    "pump_min_er": 0.55,
    "retrace_max": 0.50,
    "confirm_scans": 2,
    "box_break_buffer_pct": 0.05,
    "max_arm_age_min": 120
  },
  "entry": {
    "move_ratio": 1.30,
    "min_move_pct": 0.30,
    "sudden_window_min": 3,
    "sudden_ratio": 0.80,
    "leverage_mode": "exchange_max",
    "leverage_cap": 0,
    "trigger": "touch",
    "sustain_ms": 1000,
    "neutral_mode": "both",
    "breakout_buffer_pct": 0.05,
    "breakout_amp_mult": 1.0,
    "cooldown_s": 3600
  },
  "exit": {
    "mode": "trailing",
    "trail_activate_roe_pct": 30.0,
    "trail_retrace_roe_pct": 10.0,
    "sl_roe_pct": 10.0,
    "min_liq_gap_pct": 0.05,
    "max_hold_min": 240
  },
  "exit_churn": {
    "enabled": true,
    "focus_only": true,
    "offset_bps": 5,
    "approach_bps": 3,
    "slow_velocity_bps_per_s": 0.5,
    "max_quote_age_ms": 1500,
    "min_requote_interval_ms": 500,
    "max_quotes_per_min": 60,
    "post_only": true,
    "risk_exit_enabled": true,
    "risk_exit_pct": 0.30,
    "fallback_tp_roe_pct": 60,
    "fallback_wait_s": 30
  },
  "symbol_overrides": {}
}
```

说明：

- `capital.strategy_budget_pct = 60`：策略总预算 = 可用权益 `availEq` × 60%（`availEq` 已扣保证金，天然自限，无需子账户划转或 `capital_ledger`）；
- `capital.per_trade_pct = 15`：单笔上限 = `availEq` × 15%（= 60% / 4 仓），实际取 `min(单笔上限, 剩余预算)`；
- 若改用独立子账户/独立账户做物理隔离，`strategy_budget_pct` 仍为 60，只是基准换成该账户的 `availEq`；
- `max_symbols_fetch = 0`、`max_armed = 0` 表示不限制；`focus_n = 3` 只控制谁进重点长连接；
- `symbol_overrides` 为空即可，绝大多数币种全部使用全局默认；只有确实需要特殊对待的币种才写进去；
- `leverage_mode = "exchange_max"`：实际杠杆直接取 `instruments.lever`，`leverage_cap > 0` 时可作为人工上限；
- `move_ratio = 1.30`：130% 杠杆涨幅；`min_move_pct` 是绝对下限；
- `exit.mode = "trailing"`：全局追逐持盈；`exit_churn` 只对前 3 名生效，第 4 名以后使用 `exit` 的峰值回撤规则；
- `scan.ticker_refresh_s / reconcile_s = 900`：REST 刷新与对账 15 分钟一次；行情与触发仍走 WS 实时；
- 所有百分比均为价格百分比，ROE 类参数单独命名，避免混淆。

### 8.3 启动校验

`range-watch --check-config` 必须校验：

- `strategy == "range_watch"` 且 `account_name` 与文件名一致；
- `live.demo` 状态明确；非 demo 时必须真人确认，AI 不得执行；
- 代理、API key 可用；
- `capital.strategy_budget_pct`、`per_trade_pct`、`max_positions` 均 > 0，且 `per_trade_pct × max_positions ≤ strategy_budget_pct`（默认 15 × 4 = 60 ≤ 60）；
- 不再要求 `capital.isolation` / `parent_alloc_pct` / `capital_ledger`：预算基准统一取 `availEq`；
- `exit.mode == "trailing"`，且 `trail_activate_roe_pct + trail_retrace_roe_pct` 扣费后仍为正；
- `sl_roe_pct` 对应的止损价在强平线内侧；
- `move_ratio / L` 与 `min_move_pct` 的组合不会产生 0 距离。

---

## 9. 模块划分（建议）

```text
src/bigbi/range_watch/
    __init__.py
    config.py        # pydantic schema + 全局默认 + 可选 symbol_overrides
    universe.py      # 合约池、tickers、流动性过滤、1H K 线缓存
    runner.py        # 主循环、整点调度、WS 生命周期
    executor.py      # 委托构建/撤单/对账（复用 instruments、okx_rest）
    budget.py        # availEq × 60% 预算、单笔分配、剩余预算追踪
    churn.py         # 前 3 名有利侧挂撤状态机（挂单、慢逼近撤单、重挂）
    store.py         # 状态持久化（armed levels、路径标记、冷却）
    cli.py           # bigbi range-watch / check-config / replay

bot-rust/src/range_watch.rs   # 分类、评分、触发价、开平仓判定（纯函数）
```

Rust 暴露的接口（思路）：

```rust
classify_market(bars_json: &str, params_json: &str) -> String  // 返回 state/score/box
compute_levels(state_json: &str, inst_json: &str, ticker_json: &str) -> String
decide_entry(state_json: &str, quote_json: &str) -> String
decide_exit(position_json: &str, quote_json: &str, params_json: &str) -> String
```

Python 只负责：拉数据 → 调 Rust → 执行意图 → 记录日志。实盘与回测共用同一组 Rust 纯函数，保证 parity。

---

## 10. 回测与验证

### 10.1 回测口径

- 输入：每个候选币的 1s / 1m 价格序列；1H K 线由 1m 聚合，禁止用未来数据。
- 整点分类只用当时已收盘的 1H；候选池按当时流动性过滤（避免幸存者偏差，但 OKX 当前合约列表本身有幸存者偏差，需注明）。
- 触发撮合：A 路径必须同时满足"价格穿过触发价 + 最近 W 分钟速度条件"；B 路径必须满足"越过箱沿 + 当前小时振幅达标 + 速度条件"。
- 速度条件用 1m 或 1s 序列计算；1m 足够判断 3 分钟窗口，1s 更精确但数据量更大。
- **挂撤退出（前 3 名）**：用 1s 成交序列模拟。挂单存活期间价格穿过挂单价 → 成交；价格慢逼近且速度低于阈值 → 视为撤单并在更有利位置重挂；无法还原盘口队列，成交概率按"穿过即成交"的乐观/中性两档分别回测。
- 仓位：按"可用权益 availEq × 60%"动态分配，单笔 = `min(15% availEq, 剩余预算)`，最多 4 个持仓；回测中 availEq 随盈亏与保证金占用滚动；
- 退出：统一按追逐持盈模拟，记录峰值 ROE 与回撤触发；前 3 名额外模拟挂撤成交率；
- 成本：**双边 taker + 0.05% 滑点**（最坏成本口径）；挂撤路径额外测试 maker 手续费与撤单失败场景。
- 输出：总收益、胜率、盈亏比、最大回撤、强平次数、分状态/分币种/分路径统计、手续费占比。

### 10.2 验收标准（建议）

| 指标 | 门槛 |
|---|---|
| 强平次数 | 开启 `risk_exit` 时应为 0；关闭时单笔最大亏损必须 ≤ 该笔保证金 |
| 最坏成本下净收益 | > 0 |
| 单笔期望 | > 往返成本的 2 倍 |
| 分状态胜率 | 三种状态分别统计，不允许某类状态严重拖累 |
| A/B 路径 | 分别统计，禁止混在一起掩盖问题 |
| 挂撤路径 | 单独统计成交率、撤单次数、每分钟挂撤峰值、未成交占比 |
| 资金占用 | 峰值占用不超过可用权益 availEq 的 60%，单笔不超过 availEq 的 15% |

### 10.3 分阶段

1. **P0 研究脚本**：Python 只读，扫描 + 分类 + 输出 CSV/图，不下单；
2. **P1 Rust 分类 + 回测**：确认状态判定与触发价位合理；
3. **P2 demo A 路径**：固定距离预判上线，只跑 demo；
4. **P3 demo B 路径 + 挂撤**：top3 长连接突破，先只记录挂撤事件，再开启真实挂撤；
5. **P4 小资金实盘**：需真人确认，且 `live.demo=false` 时 AI 不得操作。

---

## 11. 已知矛盾与风险（必须先讨论）

1. **（已定 D1）触发距离是 130% 杠杆涨幅**：BTC 100x 约 1.30%，ETH 50x 约 2.60%，20x 小币约 6.50%。它可能大于强平距离，因为入场发生在涨幅走完之后；但入场后若回撤 0.6%（100x），就会先于止损被强平。前 3 名用挂撤 + 可选硬风险退出处理，第 4 名以后用极紧止损。
2. **（已定 D4）触发价与箱沿**：触发价取 `max(130% 距离, 箱沿 + buffer)`。高杠杆下通常由 130% 距离决定；箱体特别宽时由箱沿决定。
3. **（已定 D5）缓慢上涨不算**：必须有"最近 W 分钟走完大部分距离"的速度条件；否则一整小时的慢牛也会触发。速度窗口和比例需要回测校准。
4. **（已定 D8）挂撤不是止损替代品**：有利侧挂撤只能优化"怎么在有利方向离场"，不能阻止价格反向。若不设 `risk_exit`，单笔最大亏损就是逐仓保证金。
5. **`P0` 漂移**：若每 tick 用现价重算，触发价永远追着价格跑，永不触发。必须冻结锚点。
6. **A/B 重复开仓**：top3 同时满足两条路径时会双倍下注，必须共享单币单仓闸门。
7. **高杠杆 + 手续费**：100x 下往返成本约 10% ROE；1.3% 涨幅对应 130% 毛 ROE，理论上覆盖，但入场点已在短线高位，回撤概率高。
8. **挂撤的工程风险**：撤单失败、重复挂单、部分成交、WS 断线、OKX 下单/撤单频控都会导致真实仓位与本地状态不一致；必须有 `clOrdId` 幂等、撤单确认、5 秒对账和孤儿单清理。
9. **挂撤的回测保真度有限**：1s 成交序列无法还原盘口队列，成交率只能按乐观/中性两档估计；实盘前必须先用 demo 统计真实成交率。
10. **全市场扫描的流动性陷阱**：低成交额币种滑点可能远超 0.05%，必须过滤；demo 与实盘合约池/杠杆也可能不同。
11. **全部排名带来的资源压力**：合格币种可能很多，前 3 名用 `trades`，其余用 `tickers` 批量订阅；仍需关注 OKX 单连接订阅上限，必要时分连接。
12. **交易所条件单的生命周期**：若选择预挂条件单，需要额外的订单查询、撤单、重启恢复逻辑，复杂度显著高于本地监控 + 市价。
13. **分类滞后**：横盘确认需要 2 次整点扫描，意味着信号至少滞后 1 小时；这是稳定性的代价，需要接受。
14. **15 分钟对账的盲区**：REST 对账降频后，若私有 WS 订单频道漏消息，可能出现"本地以为已撤、交易所仍挂着"的孤儿单。必须依赖私有 WS 实时状态 + 15 分钟兜底；WS 断线期间临时提升到 60s。
15. **同一 availEq 上的跨策略竞态**：两个进程共用账户时，都按当时的 `availEq` 取 60%，同一瞬间下单可能短暂超配；但 `availEq` 会随保证金占用实时下降，且本策略单笔还受"剩余预算"约束，超配窗口很小。如需彻底消除竞态，改用独立子账户/独立账户（§6.3 可选隔离），不让交易进程碰主账户资金。
16. **追逐持盈的滑点**：峰值回撤触发后市价平仓，急跌时可能滑点超过 `trail_retrace_roe_pct`；该参数应包含滑点缓冲，且不要把回撤设得离强平线太近。
17. **demo 子账户限制**：OKX demo 对子账户/划转的支持可能与实盘不同；默认同账户 + `availEq` 即可，无需子账户；若选物理隔离且 demo 不支持子账户，就用独立 demo 账户。

---

## 12. 决策状态

### 12.1 已拍板

| # | 问题 | 结论 |
|---|---|---|
| Q1 | 触发距离定义 | `max(1.30 / L, min_move_pct)`，即 130% 杠杆涨幅 |
| Q2 | 实际杠杆 | 交易所最大杠杆 `L` |
| Q3 | 方向语义 | 脉冲后只顺势侧；纯横盘两侧，先触发者成交 |
| Q6 | 触发价与箱沿 | `max(130% 距离, 箱沿 + buffer)` |
| Q12 | 缓慢上涨处理 | 增加瞬间过滤：最近 W 分钟涨幅 ≥ `sudden_ratio × D_entry` |
| Q13 | 排名范围 | 所有合格币种全部排名并武装，前 3 名重点长连接 |
| Q14 | 配置文件 | 新增 `configs/range_watch_demo.json`，独立启动入口，只读该文件 |
| Q17 | 前 3 名退出方式 | 有利侧反复挂撤，慢逼近就撤，快速冲击才成交 |
| Q18 | 挂撤是否替代止损 | 不替代；挂撤只管有利方向，反向风险用可选 `risk_exit` 控制 |
| Q21 | 止盈方式 | 统一追逐持盈，不设固定止盈；峰值回撤离场 |
| Q22 | 周期任务频率 | WS 实时；REST 刷新与对账 15 分钟一次 |
| Q23 | 仓位预算 | 策略总预算 = 可用权益 `availEq` × 60%（已扣保证金）；单笔 = `min(availEq × 15%, 剩余预算)`，最多 4 仓 |
| Q25 | 预算如何与其他策略隔离 | 基准取 `availEq`（天然随占用下降），同账户即可；需硬隔离时用独立子账户/独立账户 | **默认同账户 + availEq 自限**，子账户仅作可选物理隔离 |
| Q26 | 预算是否动态跟随权益 | 是，每次对账刷新 `availEq`，预算随之变化，无需主账户划转 | **动态跟随**，避免交易进程碰主账户资金 |

### 12.2 仍待确认

| # | 问题 | 选项 | 建议 |
|---|---|---|---|
| Q4 | 下单方式 | A. 本地监控 + 触发后市价；B. 交易所条件单预挂；C. 混合 | **A** 先做，简单可验证 |
| Q5 | 触发确认 | A. 触碰即触发；B. 持续 N 毫秒；C. 1m 收盘确认 | **A 或 B**，忌用滞后的 C |
| Q7 | top3 是否关闭 A 路径 | A. 关闭 A，只跑 B；B. 两条都跑但共享单币单仓 | **A**，避免重复下注 |
| Q8 | 第 4 名以后止损 | A. 固定 ROE；B. 固定价格百分比；C. 强平距离的固定比例 | **C**，且必须 < `1/L − MMR` |
| Q9 | 运行账户 | A. 复用现有 demo 账户；B. 新建独立 demo 账户 | **B**，避免与现有策略抢保证金 |
| Q10 | 是否先做只读研究脚本 | A. 先研究后实施；B. 直接进 demo | **A**，先验证分类准确率与触发频率 |
| Q11 | 扣费后正期望校验 | A. 追逐持盈参数必须覆盖往返成本 × 2；B. 只覆盖成本；C. 不校验 | **A**，否则 100x 下容易被手续费吃掉 |
| Q15 | 瞬间过滤参数 | A. W=3min / ratio=0.8；B. W=5min / ratio=0.6；C. 按分组不同 | **A 先跑**，再用回测校准 |
| Q16 | 130% 距离下的止损 | A. 固定 ROE；B. 固定价格百分比；C. 强平距离的固定比例 | **C**，且必须 < `1/L − MMR` |
| Q19 | 挂撤参数 | A. offset=5bps / approach=3bps / 年龄 1.5s；B. 更激进（1~2bps）；C. 更保守（10bps 以上） | **A 先跑**，用 demo 统计成交率 |
| Q20 | 挂撤未成交保底 | A. 达到 60% ROE 且 30s 未成交就市价止盈；B. 一直挂到硬风险退出；C. 超过最大持仓时间再平 | **A**，避免一直不成交又回撤 |
| Q24 | 追逐持盈参数 | A. 峰值 30% 启动 / 回撤 10%；B. 峰值 50% / 回撤 15%；C. 按币种分组 | **A 先跑**，回测校准 |

---

## 13. 建议的最小可行版本（MVP）

如果希望尽快看到效果，建议第一版只做：

1. 全市场扫描 + 三类横盘分类 + **全部合格币种排名**，每小时 CSV/日志输出（不下单）；
2. 前 3 名长连接，只记录"130% 杠杆涨幅触发"、"当前振幅突破箱高"事件，以及**模拟挂撤**的挂单/撤单/若成交的后续 30 分钟走势；
3. 统计每种状态的触发频率、瞬间拉升过滤前后的差异、挂撤成交率、突破后继续/回落比例、扣除成本后的期望；
4. 用独立配置 `configs/range_watch_demo.json` 启动，确保不碰现有系统。

这版不涉及任何委托，风险为零，但能直接回答"这个策略到底有没有边际"。确认有边际后，再按 P2/P3 接入 demo 执行。

> **P0 实现状态（2025 起）**：§13 第 1 项已落地为只读扫描器，分类在 Python（P0 研究实现，P1 移植到 `bot-rust/src/range_watch.rs` 经 PyO3 暴露）。
> - 模块：`src/bigbi/range_watch/`（`params.py` 阈值、`classify.py` 纯函数分类/评分/触发价、`market.py` 行情 I/O、`scan.py` 编排）。
> - CLI：`python -m bigbi.cli range-watch-scan --out reports/rw.csv`，阈值均可命令行覆盖（`--max-box-pct`、`--pump-min-pct`、`--ema-max-band-pct`、`--ema-trend-min-band-pct`、`--sun-moon-*`、`--contrast-ratio` 等；`--no-require-sun-moon` 退回广义横盘）。
> - 核心筛选（默认）：只保留**太阳太阴之后的横盘**——横盘前 12h 内有大阳/大阴（单根或 1~3 根段取实体最强，实体≥4%、实体占比≥60%）且箱体振幅≤前驱振幅的 0.5（状态切换对比度），过滤温吞规律横盘。
> - 分类信号：横盘箱体 + ER + containment + 斜率 + 前置价格脉冲扫描 + EMA 快慢线（粘合度评分加分 + 趋势方向兜底）+ 太阳太阴方向覆盖（阳→post_pump，阴→post_dump，详见 §4）。
> - 输出：控制台排名表 + 样例币自检 + 未入选拒绝理由汇总 + CSV（含全部特征、EMA 与太阳太阴列）。1H K 线磁盘缓存 2h；部分拉取失败不影响整轮。绝不下单。
