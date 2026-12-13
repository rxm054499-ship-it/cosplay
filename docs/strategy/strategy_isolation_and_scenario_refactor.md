# BTP2 场景判定失真归因 + 策略隔离（并行持仓）架构重构方案

分析对象：`configs/okx_02.json`（BTC-USDT-SWAP，2026-12-12，`reports/btp2_rev53.html/json`）
代码基线：`bot-rust/src/{btp2,btp1,orchestrator,signal_aggregator,position_sizer,backtest}.rs`、`src/bigbi/backtest/report.py`
用户给出的样本：**00:15–00:34 的箱体位移是「先涨后跌」，00:24 之前相对都涨、00:24 之后相对都跌**

---

## 0. 结论先行

1. **现框架判定不了「先涨后跌」这种两段结构。** 判定单位是「最近 5 个已知箱体里的连续三箱单调腿」（`lows_rising` / `highs_falling`），不是「摆动结构（腿 + 拐点）」。一条腿至少要 3 个箱体才成立，所以：
   - 涨腿只有 2 个箱体时 → 无命中（`Flat`）；
   - 跌腿第 1 个箱体时 → 仍返回**旧的**涨势标签（`hit` 不重置）；
   - 跌腿第 2 个箱体时才翻成 `BearCont`（已经跌了 10 分钟）。

2. **「衰竭」情景在真实顶部结构上不可达。** `SuperUp`（多衰竭）要求「低点抬高 + **上沿走平**」；真实顶部是**上沿转跌**，走平几乎不出现。于是顶部永远只能落进 `BullCont`（多延续）→ 再滞后翻成 `BearCont`（空延续），即「趋势跟随 + 1~2 箱滞后」，与「涨到位转跌 = 多头衰竭」的预期正好错位。

3. **架构上并没有真正的并行持仓。** 交易所只有一个净仓，策略共享同一个 `Position`：
   - 上一轮已把「离场按归属数量」做了补丁（净仓 − 其它策略减仓挂单），但入场仍是**混仓**：同向叠加会污染 `entry_price` / `opened_ms`（BTP1 的止损推导与 R 值被 BTP2 的入场污染）；
   - 反向信号在净仓模式下会直接把对手的仓净掉，所以现在只能靠 `btp1_foreign_position` 串行化；
   - `orchestrator` 还会把同 tick 的 `btp1 + btp2` 信号**合并成一笔**（`source="btp1+btp2"`），从源头抹掉了归属。

4. **目标架构**：`StrategySlice`（策略分区账本）+ `EntryManager` / `ExitManager`（每策略独立）+ `PositionArbiter`（并行仲裁）；场景层用 **腿/拐点状态机** 替换三元组扫描，并把 L1 在 runbox 开盘时**锁定**。

---

## 1. 复刻证据：0015–0034 到底被判成什么

用 `report.py::_scan_iron_bg_global`（与 Rust `scan_iron_background` 同口径）对两种典型序列逐箱回放：

### 1.1 用户的 V 型（涨 2 箱 → 跌 2 箱）

| 箱体 | low | up |
|---|---|---|
| 00:15 | 100 | 110 |
| 00:20 | 105 | 116 |
| 00:25 | 102 | 112 |
| 00:30 | 98 | 108 |

实测输出：

```
00:15 -> flat      b2=(100,110)
00:20 -> flat      b2=(105,116)
00:25 -> flat      b2=(102,112)   ← 顶部，仍然不定向
00:30 -> bear_cont b2=(98,108)    ← 跌腿第 2 箱才给方向
```

- 00:15、00:20：已知箱体不足以凑出「连续三箱低点抬高」→ `Flat`，**整段上涨不做多**。
- 00:25：拐点箱。`lows_rising` 需要 `b2.low > b1.low`，这里是 `102 < 105` → 不成立；`highs_falling` 需要 `116 > 112 > 110`，第三箱还没出来 → 不成立 → `Flat`。
- 00:30：`highs_falling` 成立（116→112→108），且 `b2.low(98) < b1.low(102)` → `BearCont`。此时价格已经从顶部跌了两个箱体（≈10 分钟）。

### 1.2 三段式（涨 3 箱 → 跌 3 箱）

| 箱体 | low | up |
|---|---|---|
| 00:15 | 100 | 110 |
| 00:20 | 105 | 116 |
| 00:25 | 110 | 122 |
| 00:30 | 108 | 118 |
| 00:35 | 104 | 114 |
| 00:40 | 100 | 110 |

实测输出：

```
00:15 -> flat
00:20 -> flat
00:25 -> bull_cont  b2=(110,122)
00:30 -> bull_cont  b2=(110,122)   ← 已经在跌，仍判多延续，且 b2 指着顶部那一箱
00:35 -> bear_cont  b2=(104,114)
00:40 -> bear_cont
```

- 00:30 时窗口内最新的三元组 `(b1,b2,b3)` 不成形态，但 `hit` **不会重置**，于是 00:25 命中的 `bull_cont` 原样留了下来 → 方向仍为多。
- 更糟的是 `bg.b2` 也还是 00:25 的顶箱（110/122）：`detect_breakout` 用「收盘破 `b2.up`」做确认、Python 复刻用 `bg.b2` 当 fib 基准，都是拿**已经过时的箱体**当参照。

### 1.3 一句话

> 现框架把「箱体位移序列」压成了「最近 5 个箱体里的一个单调三元组」。
> 两段结构（涨→跌）在拐点附近既不是涨腿（低点不再单调抬高）也不是跌腿（还没凑够 2 箱确认），
> 于是要么 `Flat`（不做），要么沿用上一腿的旧标签（做反）。这就是「情况对不上」。

---

## 2. 现状 L1 的完整规则（供对照）

`btp2::calc_symbol` → `scan_iron_background(boxes, tolerance_bps)`：

```
输入：collect_known_boxes(...)  —— 全部已收盘 5m 箱体（窗口来自 candles）
窗口：只取最近 SCAN_MAX_BOXES = 5 个
遍历：for i in 2..win.len()  —— 每个连续三元组 (b0,b1,b2)

ceil_flat   = |b1.up  - b2.up|  ≤ tol_bps      // 铁顶
floor_flat  = |b1.low - b2.low| ≤ tol_bps      // 铁底
lows_rising = b1.low > b0.low && b2.low > b1.low
highs_falling = b1.up < b0.up && b2.up < b1.up

collapse   = ceil_flat && floor_flat
super_up   = lows_rising   && ceil_flat        // 多衰竭 → 空
super_down = highs_falling && floor_flat       // 空衰竭 → 多
bull_cont  = lows_rising   && b2.up  > b1.up   // 多延续 → 多
bear_cont  = highs_falling && b2.low < b1.low  // 空延续 → 空

优先级：collapse > super_up > super_down > bull_cont > bear_cont
输出：hit 只在命中时被覆盖（不重置），最后命中者胜
```

### 2.1 五个结构性缺陷

| # | 缺陷 | 后果 |
|---|---|---|
| **D1** | 判定粒度是「三元组单调腿」，不是「箱体位移的腿/拐点结构」 | 拐点附近必然真空或滞后；2 箱的腿完全不可见 |
| **D2** | `hit` 不重置 + 窗口只有 5 箱 | 旧标签在反向行情里继续生效（1.2 的 00:30 仍在做多） |
| **D3** | `bg.b2` ≠ runbox 的前一箱 | fib 基准、破位参考用错箱体，几何关系不成立 |
| **D4** | `SuperUp/SuperDown` 要求「上沿/下沿走平」 | 真实顶部/底部是沿的**转跌/转涨**，衰竭情景几乎永不命中 |
| **D5** | L1 每 tick 重算、未与 runbox 绑定 | 同一段行情里标签可能跨块漂移，报告标签 ≠ 当时的决策标签 |

补充（非 L1 问题，但同源）：`orchestrator` 把同 tick 同向的 `btp1 + btp2` 信号合并为一笔（`merged.source = "btp1+btp2"`），归属从源头消失。

---

## 3. 场景层重构：用「腿 + 拐点」状态机替换三元组

### 3.1 数据基元

```rust
struct Box { low, up, mid, start_ms }          // 已有
enum LegDir { Up, Down }
struct Leg {
    dir: LegDir,
    start_box: usize,          // 箱体索引（在 known 序列里）
    end_box: usize,
    low_at_start: f64, high_at_start: f64,
    low_at_end: f64,   high_at_end: f64,
    amp: f64,                  // 腿的净位移 = |mid_end - mid_start|
}
struct Pivot {                  // 拐点
    box_idx: usize,             // 拐点箱
    price: f64,                 // 顶 = 该箱 up；底 = 该箱 low
    prev_leg: Leg, next_leg: Option<Leg>,
    confirmed: bool,            // 反向确认是否已满足
}
enum Scenario {
    TrendUp, TrendDown,
    TopExhaust,      // 顶衰竭 → 空
    BottomExhaust,   // 底衰竭 → 多
    TopCandidate, BottomCandidate,  // 拐点未确认 → 只允许"反向越界"武装单
    Range, Collapse, None,
}
```

### 3.2 腿识别（对齐用户口中的「箱体位移走势」）

用箱体中位价（`mid = (low+up)/2`）的位移序列做游程（run-length）切分：

- `dir = Up`：`mid` 单调抬升，允许 ≤ `leg_pullback_tol_bps` 的单箱回撤；
- `dir = Down`：对称；
- 一条腿至少 `min_leg_boxes`（默认 2）个箱体、净位移 ≥ `leg_min_amp_ratio × amp_5m`（复用 `amp_stats_5m`）；
- 满足条件就延长当前腿，否则开新腿。**2 箱的涨腿也成立**（这是与现在最大的区别）。

### 3.3 拐点确认

```
Pivot 候选：相邻两腿方向相反，交界箱 = 拐点箱
确认条件（AND）：
  1) 反向腿已有 ≥ pivot_confirm_boxes（默认 1）个箱体；
  2) 价格离开拐点 ≥ pivot_min_ratio（默认 0.5）× 前一条腿的 amp；
  3) 反向腿的 mid 位移方向与前腿相反（防抖）。
```

### 3.4 情景→方向（替换第 2 节整张表）

| 结构 | Scenario | 方向 | 入场方式 |
|---|---|---|---|
| 当前腿 Up、无拐点 | `TrendUp` | 多 | 回踩挂多（50% 分位） |
| 当前腿 Down、无拐点 | `TrendDown` | 空 | 反弹挂空 |
| 前腿 Up → 拐点候选（未确认） | `TopCandidate` | **待定** | 只允许「跌破拐点箱 low」的越界空单（武装单） |
| 前腿 Up → 拐点确认 | `TopExhaust` | 空 | 反抽到前腿 fib 区（0.382–0.618）挂空 |
| 前腿 Down → 拐点确认 | `BottomExhaust` | 多 | 回抽到前腿 fib 区挂多 |
| 振幅 < `range_ratio × amp_5m` 且无腿 | `Range` | 不定向 | 不做（或只做双向边缘） |
| 单箱上下沿同时收窄 ≥ `collapse_ratio` | `Collapse` | 不定向 | 不做 |
| 其它 | `None` | 不定向 | 不做 |

要点：

1. **「上沿走平」不再是衰竭条件**，而是 `TrendUp` 的**减速限定**（可用来降低延续仓位），衰竭改由「拐点 + 前腿 fib 回抽」定义。
2. `TopCandidate` 就给出**武装方向**：不做市价，而是把「跌破拐点箱 low」挂成触发单。这样 00:25 的顶部不再 `Flat`，00:26 跌破拐点箱下沿即可入场，比现在（00:30 才 `BearCont`）提前约 5 分钟，且入场价贴着拐点。
3. 用 1.1 的 V 型回放：00:25 → `TopCandidate`（武装空），00:30 → `TopExhaust`（回抽挂空）。

### 3.5 锁定与输出

- L1 在 **runbox 开盘那一刻**计算一次，写入 runbox 上下文；块内不再重算（消除 D5）。
- `DecisionTrace` 增加结构化字段（而不是只有字符串 reason）：

```rust
struct ScenarioVerdict {
    kind: Scenario,
    direction: Option<Side>,
    phase: &'static str,          // trend / reversal_candidate / reversal / range
    pivot_box_idx: Option<usize>,
    legs: Vec<Leg>,               // 供报告直接画
    confidence: f64,
    reasons: Vec<&'static str>,   // btp2_sc_* 细分原因
}
```

- `report.py::build_btp2_boxes` 改为读取回测导出的 `scenario_series`，不再用 Python 独立复刻（消除「图上一个说法、实际另一个说法」）。

### 3.6 参数（新增，全部进 `schema.py` 单一事实来源）

| 参数 | 默认 | 说明 |
|---|---|---|
| `scan_boxes` | 8 | 参与腿识别的箱体数（替换硬编码 5） |
| `min_leg_boxes` | 2 | 一条腿最少箱体数 |
| `leg_pullback_tol_bps` | 5 | 腿内允许的单箱回撤 |
| `leg_min_amp_ratio` | 0.5 | 腿净位移相对 `amp_5m` 的下限 |
| `pivot_confirm_boxes` | 1 | 拐点确认所需反向箱体数 |
| `pivot_min_ratio` | 0.5 | 拐点离开幅度（× 前腿 amp） |
| `edge_tol_bps` | 5 | 铁顶/铁底沿比较容差（原 `tolerance_bps`） |
| `exhaust_fib_lo/hi` | 0.382 / 0.618 | 衰竭回抽挂单区间 |

### 3.7 回归 fixture（必须进单测）

用 1.1 / 1.2 两组箱体，断言：

| 时刻 | 期望 | 现状 |
|---|---|---|
| 00:20（V 型） | `TrendUp` 或 `TopCandidate`(arm=空) | `Flat` |
| 00:25（V 型顶） | `TopCandidate`(arm=空) | `Flat` |
| 00:30（V 型） | `TopExhaust` 空 | `BearCont`（晚 5 分钟） |
| 00:30（三段式） | `TopExhaust` 空 | `BullCont` 多（反了） |
| 00:35（三段式） | `TrendDown` 空 | `BearCont` |

---

## 4. 架构层重构：策略隔离 + 真并行

### 4.1 问题模型

设交易所净仓为 `P(symbol, side)`。N 个策略共享它，但**成交没有策略标签**。要让「谁成交多少、谁就离多少」，必须自己维护分区：

```
P(symbol, side) = Σ_i slice_i(strategy, symbol, side)      // 恒等式，每 tick 校验
```

### 4.2 三种归属方案对比

| 方案 | 做法 | 并行能力 | 风险 |
|---|---|---|---|
| **A. 本地账本（推荐先做）** | 每个策略维护 `slice`（qty/entry/opened_ms/stop/tp），入场按 `strategy_id` 打 `clOrdId` 前缀，离场只按自己 slice 的数量 | 同向可并行；反向只减自己 | 部分成交/手工干预/重启要对账；账本与净仓不一致必须 fail-closed |
| B. 对冲模式（`long_short_mode`） | `posSide` 区分多空 | 只能区分多空，同向多策略仍共享 | 不解决同向归属；保证金占用翻倍 |
| **C. 子账户（终极）** | 每策略一个 `account_name`（配置文件即账户） | 完全独立：持仓、风控、权益都分开 | 资金分散、跨账户风控需汇总；改造成本最高 |

推荐路线：**A 落地 → 观察 → 需要真并行再上 C**。B 单独不足以解决问题。

### 4.3 核心数据结构（Rust）

```rust
pub type StrategyId = String;   // "btp1" / "btp2" / "band"

pub struct StrategySlice {
    pub strategy: StrategyId,
    pub symbol: String,
    pub side: Side,
    pub qty: f64,             // 归属数量（基础币）
    pub entry: f64,           // 归属均价（不是净仓均价！）
    pub opened_ms: i64,       // 首笔归属成交时间
    pub stop: Option<f64>,
    pub tp: Option<f64>,
    pub entry_signals: Vec<String>,
}

pub struct Ledger {                      // 纯决策，无 I/O
    slices: Vec<StrategySlice>,
    last_seq: u64,
}

impl Ledger {
    fn apply_fill(&mut self, fill: &Fill, owner: &StrategyId) -> Result<(), LedgerError>;
    fn reconcile(&mut self, net: &[Position]) -> Result<(), LedgerError>; // 恒等式校验
    fn slice(&self, strategy: &str, symbol: &str, side: Side) -> Option<&StrategySlice>;
}
```

关键点：**`slice.entry` 必须独立维护**。现在 BTP1 用的是净仓均价，一旦和 BTP2 同向叠加，BTP1 的 `R`（`|entry - stop|`）和 1.5R 止盈就全错——这正是「成交多少离场多少」之外必须一起改的部分。

### 4.4 不变量（用测试守住）

- **I1** 每个策略：`Σ exit.qty ≤ Σ entry.qty`（离场不得超过自己成交的量）。
- **I2** 撤单只能撤 `clOrdId` 前缀属于自己的单；跨策略撤单视为 bug。
- **I3** 反向信号只允许减少自己的 slice；不得触碰其它策略的 qty（净仓模式下反向开仓 = 净掉别人的仓，必须拦截）。
- **I4** `Σ slices == 交易所净仓`，偏差超过 `min_sz/2` → 记录 `ledger_mismatch` 并 fail closed（停止该 symbol 的新开仓，只允许减仓）。
- **I5** 重启后可由「交易所净仓 + 自有未成交挂单（带前缀）+ 本地账本快照」重建；账本缺失时按「归属未知」处理，只减不加。
- **I6** 任一策略的离场数量在**部分成交**后递减（不能重复用同一份 qty）。

### 4.5 入场/离场管理器

```rust
pub trait EntryManager {
    fn plan_entry(&self, ctx: &StrategyCtx) -> Vec<OrderIntent>;  // 挂单/撤单/重挂
}
pub trait ExitManager {
    fn plan_exit(&self, ctx: &StrategyCtx, slice: &StrategySlice) -> Vec<OrderIntent>;
}
```

- BTP1：`Btp1Entry`（箱体突破 + 预测入场）、`Btp1Exit`（突破 K 线止损、1.5R、保本、时间止损、Runner）。
- BTP2：`Btp2Entry`（L1×L2 决策矩阵）、`Btp2Exit`（信号自带 stop/tp，即 vf50 / 0.166R 外扩、2R）。
- **入场即挂自有离场单**（BTP2 现在就是这样），这样即使账本丢失，交易所侧也有该策略的减仓单兜底；离场管理器只负责「改价/改量/撤挂」，不重新凭空造单。
- 禁止任何 `manage_position` 之类的全局函数跨策略运行。

### 4.6 并行仲裁器（PositionArbiter）

每 tick、每 `(symbol, side)`：

```
1. 汇总各策略本 tick 的 entry 意图
2. 同向：允许并行（各自增加自己的 slice 与自有 reduce 单）
3. 反向：只允许「减少自己 slice」；对手的 qty 不得被触及
   → 净仓模式下这意味着"本策略反手"必须等对手平完，仲裁器直接拒单并记 btp1_counter_side_blocked
4. 仓位上限/保证金按 Σ slices 计算（不是按净仓），否则同向并行会突破风控
5. 强平：仍按净仓与真实杠杆计算（交易所行为），但强平后账本按比例冲销
```

### 4.7 去掉现有的两个「混仓源头」

| 位置 | 现状 | 改法 |
|---|---|---|
| [orchestrator.rs L156-L184](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/orchestrator.rs#L156-L184) | 同 `(symbol, side)` 多信号合并成一笔，`source="btp1+btp2"` | 每个 Signal 独立走 sizer，各自下 entry + 自有 sl/tp，`signals=[source]` |
| [position_sizer.rs L255-L295](file:///c:/Users/Admin/Desktop/work/bigbi/bot-rust/src/position_sizer.rs#L255-L295) | 已修成 `algo_sl/algo_tp` + 持仓方向 | 增加 `strategy_id` 字段，reason 统一成 `{strategy}_sl` / `{strategy}_tp`（禁止 `+` 拼接） |

### 4.8 模块落点

```
bot-rust/src/
  strategy/
    mod.rs            // StrategyId、StrategyCtx
    ledger.rs         // StrategySlice / Ledger / 不变量
    arbiter.rs        // 并行仲裁 + 风控汇总
    btp1/{entry.rs, exit.rs, state.rs}
    btp2/{entry.rs, exit.rs, scenario.rs}   // scenario.rs = 第 3 节的腿/拐点状态机
  orchestrator.rs     // 只做聚合与路由，不再管理仓位
src/bigbi/live/
  engine.py           // 只负责 I/O：把 fills（带 clOrdId 前缀）交给 ledger，不再维护 btp1_state 的"归属猜测"
  ledger_store.py     // 账本持久化 + 启动对账（对不齐就 fail closed）
```

`btp1_state.py` 里「按最大持仓猜 `active_side`」的逻辑删除；归属只由 ledger 决定。

---

## 5. 落地步骤（建议顺序）

| 阶段 | 内容 | 验收 |
|---|---|---|
| **S1 场景层** | `scenario.rs` 腿/拐点状态机 + 锁定 + 回归 fixture；`report.py` 改读 `scenario_series` | 单测覆盖 1.1/1.2 的 5 个断言；同一天回测的「00:25 顶部」不再 `Flat`/`BullCont` |
| **S2 账本** | `Ledger` + `slice` 独立 entry/qty；回测 `SimPos` 改为按 slice 撮合；Python `ledger_store` 对账 | I1–I6 单测；`Σslices == 净仓` 全天无 mismatch |
| **S3 拆分管理器** | `btp1::entry/exit`、`btp2::entry/exit` 拆开；删掉跨策略 `manage_position` | 任一策略撤单不影响对手挂单（已有回归测试扩展） |
| **S4 并行** | 去掉信号合并；`Arbiter` 允许同向并行、拦截反向 | 同一天回测：两策略同时持仓的数量 > 0；`btp1_foreign_position` 归零 |
| **S5（可选）** | 子账户并行 | 每策略独立权益曲线 |

每阶段都用「同配置 + 同一天」回测对比：平仓原因分布、每策略的 `exit_qty / entry_qty`、胜率、净盈亏、手续费。

---

## 6. 风险与取舍（必须先说清）

1. **净仓模式下「真并行」有硬上限**：同向并行会让保证金/强平合并计算，反向必然互相净掉。软件账本只能做到「归属清晰、离场不越界」，做不到「彼此隔离」。要完全隔离只能上子账户（方案 C）。
2. **账本与交易所不一致**是最大运维风险：重启、部分成交、手工平仓都会造成偏差。策略必须是「对不齐就只减不加」，不能猜。
3. **回测必须改成按 slice 撮合**，否则「成交多少离场多少」在回测里无法验证（现在 `SimPos` 只有一个 `size`）。
4. **参数增加**（第 3.6 节）会让过拟合空间变大；建议先固定默认值，只调 `min_leg_boxes / pivot_confirm_boxes` 两个。

---

## 7. 一页速查

- 现判定：`最近5箱 → 连续3箱单调腿 → 沿走平算衰竭`；旧命中不重置；`b2` 可能不是 runbox 前一箱。
- 失真点：拐点真空 / 滞后 1–2 箱 / 旧标签残留 / 衰竭定义与顶部互斥。
- 改法：`腿 + 拐点 + 锁定 + 武装单`，`b2 = runbox-1`。
- 架构：`Slice 账本 → 独立 Entry/Exit → Arbiter →（可选）子账户`；不变量 `Σslice == 净仓`、`exit ≤ entry`、`只撤自己的单`。
