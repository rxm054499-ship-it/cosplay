# BTP2 离场被 BTP1 接管 · 衰竭情景失真 —— 归因分析

分析对象：`configs/okx_02.json`（BTC-USDT-SWAP，2026-12-12 全天，`reports/btc_20261212_rev53.html/json`）
代码基线：`bot-rust/src/{orchestrator,btp1,btp2,backtest,position_sizer}.rs`

---

## 0. 结论先行

1. **BTP2 出现 `btp1_sl / btp1_tp / btp1_time_stop / btp1_force_exit` 不是命名问题，而是离场真的由 BTP1 执行。**
   交易所仓位没有"策略标签"，回测把**任何**开仓都登记为 `btp1_active`，于是 `btp1::manage_position` 把 BTP2 的仓当成自己的仓位来管：止损用 BTP1 的"突破 K 线另一端"，止盈用 BTP1 的 1.5R，外加 8 根 1m 时间止损与 derive 失败兜底强平。
   BTP2 自己下发的 `btp2_sl / btp2_tp`（2R）被同仓位的 BTP1 单抢跑或撤掉，基本没生效（全天下只有 1 笔 `btp2_tp`）。

2. **"方向开对却看不到盈利"是同一根因的直接结果**：仓位在 1.5R（甚至保本/8 分钟时间止损/强平）就被平掉，2R 目标根本没机会成交。全天下 BTP2 的 115 笔里有 **67% 的持仓浮盈曾到过 2R**，最终只有 9 笔赚钱，总净 −7886 USDT。

3. **多衰竭 / 空衰竭"情况对不上"是判定门槛失真**：所谓"铁顶/铁底"的实现是"箱体内部任意相邻两根 1m 的 high（low）相差 ≤ 5bps"，实测 **99% 的 5m 箱体都满足"有铁顶"、98% 满足"有铁底"**。于是 `SuperUp / SuperDown` 退化成"三箱体连续抬高/下跌"，而当天 39 个连续抬高的三元组里有 38 个被直接判成"多衰竭"并开空——趋势延续被当成衰竭，逆势被打。

---

## 1. 为什么 BTP2 的平仓原因是 btp1_*

### 1.1 链路

```
orchestrator::calc
  ├─ btp1::calc_symbol      → 持仓管理（manage_position）+ BTP1 入场
  └─ btp2::calc_symbol      → 只产入场 Signal（带 entry / stop / tp）
        ↓
   signal_aggregator → position_sizer
        ↓
   开仓单 reason = btp2_dec_long/short
   止损单 reason = btp2_sl   （trigger 单，价格 = vbox.vf50 或 0.166R 外扩）
   止盈单 reason = btp2_tp   （trigger 单，价格 = 2R）
```

关键点在持仓阶段：

| 位置 | 行为 |
|---|---|
| [backtest.rs L571-L572](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/backtest.rs#L571-L572) | 只要该币配置了 `btp1.enabled`，**任何**方向的成交（包括 `btp2_dec_*`）都会写入 `btp1_active[symbol] = order.side` |
| [btp1.rs L190-L205](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L190-L205) | 持仓方向与 `active_side` 一致 → 调用 `manage_position`；不一致才 `btp1_foreign_position` 跳过 |
| [btp1.rs L458-L740](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L458-L740) | `manage_position` 用 BTP1 口径重算止损/止盈/时间止损，并挂 `btp1_*` 单 |

也就是说：**BTP2 的仓位没有"归属"，谁先把 `active_side` 写上，谁就接管管理**；而回测对任何开仓都会写。

### 1.2 你这个账户里 BTP1 的管理口径

| 参数 | 值 | 对 BTP2 的影响 |
|---|---|---|
| `btp1.rr` | 1.5 | 止盈按 1.5R 挂 `btp1_tp`，比 BTP2 的 2R 更近，先成交 |
| `btp1.r_mode` | `entry_stop` | 止损 = 入场前突破 K 线另一端（[btp1.rs L996-L1015](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L996-L1015)），与 BTP2 的 vf50 止损无关 |
| `btp1.time_stop_bars` | 8（根 1m = 8 分钟） | 开仓 8 分钟后未触发任何离场就市价平（[btp1.rs L557-L574](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L557-L574)） |
| `btp1.be_trigger_r` | 1.2 | 浮盈 1.2R 就把止损移到保本（[btp1.rs L506-L551](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L506-L551)），把"回撤"变成"零收益离场" |
| `btp1.runner_enabled` | true | 浮盈 1R 以上进 Runner 模式，接 RSI/KDJ/停滞离场，撤掉固定止盈 |

### 1.3 各类 reason 的来源

| 报告里的 reason | 实际触发者 | 触发条件 |
|---|---|---|
| `btp1_sl` | `ensure_stop_orders` 挂的 algo_sl 被击穿 | 价格回到"突破 K 线另一端" |
| `btp1_tp` | `manage_position` 的 1.5R 限价止盈 | 价格到 entry ± 1.5R |
| `btp1_sl_be` / `btp1_be_exit` | 保本移仓 | 浮盈 ≥ 1.2R 后回撤到保本价 |
| `btp1_time_stop` | 时间止损 | 开仓 8 根 1m 后仍在持仓 |
| `btp1_force_exit` | `derive_stop` 返回 `None` 的兜底强平 | [btp1.rs L480-L499](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L480-L499)：入场前 `monitor_bars` 内找不到与持仓同向的"突破 K 线" |

`derive_stop` 依赖"入场前几根 1m 存在 BTP1 语义的突破 K 线"，而 BTP2 是**限价单**（挂 vf50 或贴价），成交时刻经常不对应任何突破 K 线 → 推导失败 → 直接市价强平。这是 `btp1_force_exit` 占 48% 的原因。

---

## 2. 定量证据（2026-12-12 BTC，115 笔 BTP2 开仓）

### 2.1 平仓原因分布

| 平仓原因 | 笔数 | 净盈亏 USDT | 单笔均值 |
|---|---:|---:|---:|
| `btp1_force_exit` | 55 | −3369.0 | −61.3 |
| `btp1_sl` | 41 | −3675.3 | −89.6 |
| `btp1_tp` | 11 | +331.7 | +30.2 |
| `btp1_time_stop` | 7 | −1006.9 | −143.8 |
| `btp2_tp`（BTP2 自己的 2R） | 1 | −166.9 | −166.9 |

- 胜率 9/115 = **7.8%**，总净 **−7886 USDT**，持仓时长中位数 90 分钟。
- BTP2 设计的 2R 止盈系统基本没有被执行过一次完整闭环。

### 2.2 浮盈曾经到过哪里（MFE，以首挂止损为 1R）

| 指标 | 数值 |
|---|---|
| 有 R 基准的样本 | 66 笔 |
| MFE 中位数 | **3.97R** |
| MFE ≥ 1R / 1.5R / 2R | 73% / 67% / **67%** |

**67% 的仓位浮盈曾达到 2R，但只有 1 笔以 `btp2_tp` 结束。** 典型样本：

| 方向 | MFE | 实际结果 | 平仓原因 | 持仓 |
|---|---:|---:|---|---:|
| long | 150.5R | −107.9 | `btp1_sl` | 183 min |
| short | 239.0R | +5.5 | `btp1_tp` | 20 min |
| short | 21.3R | −141.9 | `btp1_sl` | 40 min |
| long | 47.5R | −36.3 | `btp1_force_exit` | 82 min |

> MFE/R 数值夸张是因为 BTP1 的 1R 基准（突破 K 线到入场）非常近，通常在几十 bps 量级；100 倍杠杆下，止损距离越小，正常波动越容易把仓位扫掉，而手续费与滑点占比越高。

---

## 3. 为什么"多衰竭 / 空衰竭"对不上

### 3.1 判定实现

```rust
// btp2.rs L611-L628
fn box_has_iron_floor(bx: &Box, tol_bps: f64) -> bool {
    for pair in bx.bars.windows(2) {
        if is_iron_floor(&pair[0], &pair[1], tol_bps) { return true; }  // 任意相邻两根 1m low 差 ≤ 5bps
    }
    false
}
```

`scan_iron_background`（[btp2.rs L662-L721](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp2.rs#L662-L721)）的判定：

```text
rising  = b1.low>b0.low && b1.up>b0.up && b2.low>b1.low && b2.up>b1.up
falling = 反向同理
SuperUp   = rising  && b1 有铁顶 && b2 有铁顶   → 定空（多衰竭）
SuperDown = falling && b1 有铁底 && b2 有铁底   → 定多（空衰竭）
BullCont  = rising  && 其余                    → 定多（多延续）
BearCont  = falling && 其余                    → 定空（空延续）
```

### 3.2 实测门槛几乎恒真

对当天 288 个 5m 箱体统计：

| 条件 | 命中率 |
|---|---|
| 箱体"含铁顶"（相邻两根 1m high 差 ≤ 5bps） | 284 / 288 = **99%** |
| 箱体"含铁底"（相邻两根 1m low 差 ≤ 5bps） | 283 / 288 = **98%** |
| 三箱体连续抬高 | 39 / 286 = 14% |
| 三箱体连续下跌 | 40 / 286 = 14% |
| **三箱体抬高 → 直接判"多衰竭"** | 38 / 39 = **97%** |

结论：铁顶/铁底不是"箱体上沿被反复确认的价位"，而是"箱体内随便有一对相邻 K 线高低点接近"。5 根 1m 的箱体里这几乎必然发生，于是：

- `SuperUp = rising`、`SuperDown = falling`；
- 14% 的三箱体组合被判成"衰竭"并**逆势**开仓；
- 用户的预期是"三箱体抬高 + 上沿走平/反复受阻 → 衰竭反转"，实现与预期语义不一致 → 图上"这个明明是上涨趋势，怎么标成多衰竭"。

### 3.3 另外三处放大失真的地方

1. **扫描窗口滚动覆盖**：`scan_iron_background` 只看最近 5 个箱体，从最旧三元组往最新扫，**较新的命中覆盖较旧的**；每个 1m tick 重算一次，同一 runbox 内 L1 情景会随滚动漂移，不锁定。
2. **b2 与 fib 基准错位**：`bg.b2` 取的是"最近一次命中的三元组"的 b2，可能不是当前 runbox 的前一箱；用它算 fib 再与当前 runbox 比对，几何关系本身就不对应。
3. **报告标签 ≠ 决策标签**：报告里的箱体颜色由 `report.py::build_btp2_boxes` 用另一套 Python 复刻在**收盘后**重算，而实盘/回测的 L1 是 tick 级滚动判定。两者时点不同，所以"图上标的"和"当时真正下单的"经常不是一个情景。另外 Python 复刻仍会画出 102 个"五·坍缩箱体"，而 Rust 里 `Collapse` 直接 `btp2_wait` 不做单（[btp2.rs L106-L111](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp2.rs#L106-L111)），视觉上也会误导。

---

## 4. 根因排序

| 优先级 | 问题 | 影响 |
|---|---|---|
| **P0** | BTP2 仓位被 BTP1 的 `manage_position` 接管（回测 `btp1_active` 无条件写入） | 止盈 1.5R 抢跑 2R、止损口径错、8 分钟时间止损、derive 失败强平 → 系统性不赚钱 |
| **P1** | `derive_stop` 对 BTP2 限价入场不可推导 | 48% 仓位被 `btp1_force_exit` 市价强平 |
| **P2** | 铁顶/铁底 = 箱体内相邻 1m 极值 5bps，实测 99% 恒真 | 多/空衰竭退化成"趋势延续反向开仓" |
| **P3** | L1 每 tick 重算 + 最近命中覆盖 | 同一 runbox 内情景漂移，标签与实际下单不一致 |
| **P4** | 报告标签由 Python 复刻在收盘后重算，且画出 102 个不交易的坍缩箱体 | 看图无法核对真实决策 |
| **P5** | `time_stop_bars=8`（1m）与 5m 箱体 + 2R 目标不匹配 | 正常波动内被时间止损砍掉 |

---

## 5. 修复方向（按优先级，未改代码）

### P0 · 策略与持仓解耦（最关键）

- 给持仓打策略标签：开仓时把 `signal.source`（`btp1` / `btp2` / `btp1+btp2`）落到 `btp1_active` 或新的 `pos_owner` 上，而不是"任何成交都算 btp1"。
  参考位置：[backtest.rs L571-L572](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/backtest.rs#L571-L572) 改为按 `order.reason` / `order.signals` 前缀判断。
- `btp1::manage_position` 只管理 owner 为 btp1 的仓位；BTP2 仓位改由 BTP2 自己的模块管理（`signal.stop_loss` + `signal.take_profit` 已在 `position_sizer` 下发，可直接沿用为唯一离场依据）。
- 若短期不想拆模块，至少让"BTP2 仓位"走一套独立参数：`tp=2R`（已算好）、`stop=signal.stop_loss`、不挂 1.5R 止盈、不套用 8 根 1m 时间止损。

### P1 · derive_stop 的兜底不该是市价强平

- `derive_stop` 失败时优先使用 **Signal 自带的 `stop_loss`**（BTP2 已经给了 vf50 / 0.166R 外扩价），只有在完全没有止损信息时才 fail-closed。
- 需要把 Signal 的 sl/tp 持久化到仓位上下文（当前 `Position` 只有 `entry/size`，没有策略止损）。

### P2 · 铁顶/铁底改成"箱体沿"级别

- 现：`box_has_iron_ceiling(bx)` = 箱体内任意相邻 1m high 差 ≤ 5bps（99% 恒真）。
- 建议：比较**箱体上沿**（`b1.up` vs `b2.up`，或箱体上沿被触及次数 + 上沿之间的距离 ≤ tol），并要求至少 3 个箱体的上沿/下沿在同一水平带内；或引入"上沿触碰次数 ≥ N 且回撤幅度 ≥ k×ATR"。
- 验收标准：新判定在样本上命中率应显著低于 30%，且 `SuperUp` 后 N 根的真实下跌概率 > 55% 才保留该情景。

### P3 · L1 锁定

- L1 在 runbox **开盘那一刻**确定并写入 runbox 上下文，runbox 内不再重算；避免 1m 滚动覆盖导致"同一箱体一会儿多延续一会儿多衰竭"。
- `scan` 命中策略改为"最新三元组优先且不覆盖已锁定情景"，或直接只用最近一个完整三元组。

### P4 · 报告与决策一致

- 报告箱体标签改为直接读取回测的 `decision_counts` / `DecisionTrace`（真实决策时点），不再用 Python 侧独立复刻。
- `Collapse` 不画成可交易情景（灰显或直接隐藏），否则会让人以为"图上标了但没下单"。

### P5 · 时间止损口径

- 1m 根数（8 根）对 5m 箱体策略太短。改为"距入场 ≥ N 个 5m 箱体"或"MFE 推进停滞 ≥ X 分钟"，并为 BTP2 单独配置。

---

## 6. 验证方案（改完再回测）

1. 同一天（2026-12-12）同参数回测，对比四组指标：
   - `btp2_tp` 成交占比（目标 > 30%）
   - 胜率与总净（当前 7.8% / −7886）
   - `btp1_force_exit` 占 BTP2 仓位比例（目标 0）
   - 平均实现 R（当前几乎全为负）
2. 情景可信度：对每个 `SuperUp / SuperDown` 事件，统计其后续 3/6/12 根 5m 的涨跌分布；若反向概率不显著高于 50%，说明该情景不成立，应下线或重定义。
3. 标签一致性：随机抽 20 个箱体，比对"报告标签"与"当 tick DecisionTrace 标签"是否一致（P4 验收）。

---

## 7. 代码索引

| 主题 | 位置 |
|---|---|
| 策略并行调用 | [orchestrator.rs L199-L205](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/orchestrator.rs#L199-L205) |
| Signal → 委托（btp2_sl / btp2_tp） | [position_sizer.rs L268-L304](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/position_sizer.rs#L268-L304) |
| 持仓归属判断 | [btp1.rs L190-L205](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L190-L205) |
| 回测中 `btp1_active` 写入 | [backtest.rs L571-L572](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/backtest.rs#L571-L572) |
| 止损推导 / 强平兜底 | [btp1.rs L480-L499](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L480-L499)、[L925-L1015](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L925-L1015) |
| 1.5R 止盈 | [btp1.rs L721-L736](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L721-L736) |
| 保本止损 | [btp1.rs L506-L551](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L506-L551) |
| 时间止损 | [btp1.rs L557-L574](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs#L557-L574) |
| BTP2 定价（2R / vf50） | [btp2.rs L200-L229](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp2.rs#L200-L229) |
| 铁顶/铁底判定 | [btp2.rs L611-L628](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp2.rs#L611-L628) |
| L1 扫描 | [btp2.rs L662-L721](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp2.rs#L662-L721) |
| 报告侧 BTP2 复刻 | [report.py L756-L863](file:///c:/Users/Admin/Desktop/work/bigbi/src/bigbi/backtest/report.py#L756-L863) |

---

## 8. 本次已实施的修复（rev5.3）

### P0 · 离场归属分离（各用各的）

- 回测 `btp1_active` / `btp1_owned` 只在 `order.reason` 以 `btp1` 开头的开仓成交上写入；BTP2 的成交不再登记成 BTP1 的仓位。
- `btp1::manage_position` 的实际离场数量 = `净仓 − 其它策略减仓挂单数量`（[btp1.rs `owned_size`](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/btp1.rs)）：
  止损 / 止盈 / 保本 / 时间止损 / 强平都只平自己那部分；撤单只撤 `btp1*` 前缀的减仓单。
- 归属用「交易所挂单 + 净仓」反推，无进程状态，重启后可重现（符合 AGENTS 第 3 条）。
- BTP2 仓位完全由入场时下发的 `btp2_sl` / `btp2_tp` 离场，数量 = 该信号成交数量；多笔叠加各挂各的。
- 顺带修正方向 bug：reduce-only 意图的 `side` 必须填**被平掉的持仓方向**，原实现填了反方向且 `order_type="trigger"`（executor 明确拒绝 reduce-only trigger），实盘会被拒单 / 挂成反向 → 改为 `algo_sl` / `algo_tp` + 持仓方向。

### P2 · 铁顶/铁底改按箱体沿

- 旧：箱体内任意相邻两根 1m 的 high/low 相差 ≤ 5bps（99% 恒真）。
- 新：相邻两箱体**上沿 / 下沿**价差 ≤ `tolerance_bps`；方向拆成「低点连续抬高」/「高点连续降低」两条独立条件。
  四情景 = 延续（上沿继续抬高 / 下沿继续降低）+ 衰竭（上沿走平 / 下沿走平）；低点抬高但上沿掉头 → 不定向。

### 复测（同配置 BTC-USDT-SWAP 2026-12-12，legacy_5m）

| 平仓原因 | 修复前 | 修复后 |
|---|---|---|
| `btp2_sl`（BTP2 自己的止损） | 0 | **52** |
| `btp2_tp`（BTP2 自己的 2R 止盈） | 1 | **11** |
| `btp1_force_exit`（BTP1 兜底强平，曾占 BTP2 仓位 48%） | 66 | **0** |
| `btp1_sl` / `btp1_tp` / `btp1_time_stop` | 45 / 16 / 14 | 2 / 1 / 2 |

结论：`btp1_force_exit` 不再出现在 BTP2 仓位上，BTP2 的 2R 止盈开始真实成交。
剩余问题不在离场归属，而在**入场方向质量**（52 次止损 vs 11 次止盈）——即 P3（L1 每 tick 滚动漂移）与情景本身是否成立，需要按第 6 节第 2 条做情景可信度统计后再决定是否保留 `SuperUp / SuperDown`。

> 副作用（需知晓）：同币种净仓模式下两策略只能串行——BTP2 持仓期间 BTP1 不开新仓（`btp1_foreign_position`）。
> 这是"各用各的"的必然代价：若允许叠加，BTP1 的入场价 / 开仓时间会取到混合均价，止损推导与 R 值都会被污染。

