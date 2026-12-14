# Exit Governor v6.2：3 分钟浮盈抬止损

> 版本：v6.2（在 v6.1"仅 R8 孤儿清理"基础上新增 R9 定时锁盈）
> 状态：**设计中，待审阅后编码**

---

## 一、设计目标

在 v6.1 极简总阀门（仅 R8 孤儿清理）基础上，新增一个**唯一的主动离场动作**：

> **R9 定时锁盈**：持仓满 3 分钟后，若当前浮盈（相对入场价），则把止损向上抬高（多单）或向下降低（空单），锁定利润。

### 与其他版本的对比

| 版本 | 离场动作 | 状态 |
|------|---------|------|
| v6.0 | BTP1/BTP2 自管全部离场 + R2 保本锁 + R3 阶梯 + R4 时间止损 | ❌ 下线 |
| v6.1 | 仅 R8 孤儿清理 | ✅ 当前 |
| **v6.2（本设计）** | R8 孤儿清理 + **R9 定时锁盈** | 📝 待实现 |

---

## 二、R9 定时锁盈 —— 核心规则

### 2.1 触发频率

**每 tick 检查一次**，但实际动作受"3 分钟整数倍"门槛约束：

```
if (now_ms - opened_ms) >= 3min 且 (now_ms - opened_ms) % 3min < 1s:
    // 这是一个"整点检查时刻"
else:
    return  // 不是整点时刻，本次 tick 不动
```

**为什么取模而不是一次性 `>= 3min`**：用户说"每三分钟后"——语义是**周期性**（3min、6min、9min... 每个整点都检查一次），而不是满 3min 后只看一次。这样 3min 抬一次、6min 再抬一次（如果盈利继续扩大），阶梯推进。

**为什么加 `< 1s` 窗口**：tick 触发时机（每秒）和 3min 整点可能有微秒偏差，取模给 1s 容差避免漏触发。

### 2.2 浮盈判定（P0 门槛）

> **拍板点 1**：浮盈门槛是多少？

**推荐方案（先跑默认，可配置）**：

```
浮盈 = 相对于入场价的比例（bps）

long_profit  = (mark - entry) / entry × 10000
short_profit = (entry - mark) / entry × 10000

浮盈判定：profit_bps > 0
```

**即：只要 mark 在盈利方向（多：mark > entry；空：mark < entry）就触发，不设额外门槛**。

为什么不设最低 R 门槛（比如 ≥ 0.5R 才抬）：
- 用户原始表述是"如果浮盈"——没有说"浮盈 X R 以上"
- BTP1/BTP2 的 R 定义不同（BTP1=前箱 fib500，BTP2=箱体沿外扩），统一用 R 门槛反而引入跨策略不一致
- 先用最简单的 `mark > entry`（多）/ `mark < entry`（空），回测标定后再加门槛

**但保留配置字段**（schema.py / ExitConfig）：
```
profit_min_bps: float = 0.0   # 最低浮盈 bps，>0 才抬；0 = 刚盈利就抬
```

### 2.3 止损抬升位置

> **拍板点 2**：抬到哪里？

用户原始表述只说"把止损上抬"——有多种可能的解释，先列全让用户拍板：

| 方案 | 抬到位置 | 多单新止损 | 空单新止损 | 说明 |
|------|---------|-----------|-----------|------|
| **A. 保本锁** | entry + buffer | `entry + be_buffer_bps/10000 × entry` | `entry - be_buffer_bps/10000 × entry` | 经典保本锁：只保证不亏，不锁盈利 |
| **B. 阶梯 R** | entry + N×R | `entry + n×R` | `entry - n×R` | 每 3min 多锁一档利润；R 来自 slice.stop 反推 |
| **C. Trailing** | peak - trail | `peak_long - trail_r × R` | `peak_short - trail_r × R` | 跟随历史最高/最低价回撤 |
| **D. 半锁盈** | (entry + mark) / 2 | `(entry + mark) / 2` | `(entry + mark) / 2` | 锁一半当前浮盈 |

**最终方案（v6.4 拍板，替代方案 A）：定时追踪锁——抬到现价 1.2R**

每个整点周期把止损抬到**离现价 1.2R** 处（多单挂现价下方、空单挂上方），
随现价逐周期抬进；R 以原始止损线为基准（`slice.stop` 从不被锁盈规则改写，恒为原始止损）。
「不能超过原始止损线」由 R1「只收紧」裁决天然保证：浮盈 ≤ 0.2R 时 target
落在原始止损外侧，直接被拒，不会挂出更松的止损。

```rust
// 多单：止损抬到现价下方 1.2R；空单：抬到现价上方 1.2R
let raw = match slice.side {
    Side::Long => mark - 1.2 * r_price,   // r_price = |entry − 原始止损|
    Side::Short => mark + 1.2 * r_price,
};
```

### 2.4 R1 只收紧铁律（继承，不突破）

新止损**必须**比旧止损更紧，放宽动作直接丢弃：

```rust
// 多单：新止损 > 旧止损 → 更紧 ✓
// 空单：新止损 < 旧止损 → 更紧 ✓
let tighter = match slice.side {
    Side::Long  => target > current_stop,
    Side::Short => target < current_stop,
};
if !tighter { return; }
```

**防"抬止损到反方向"**：如果浮盈判定失败（mark 回撤到 entry 以下），新止损 = entry 就会比旧止损还松——被 R1 拦截，不会执行。

### 2.5 peak 跟踪（如果选方案 B/C/D 需要）

> 方案 A 不需要 peak 字段。但如果后续要升级到 B/C/D，需要在 slice 账本里跟踪 peak。

当前 StrategyPosition 已有 `peak_r: f64`（历史最大浮盈 R 倍数）和 `guard_hold_ms: i64`（进入盈利判定的起点）——但没人写。如果要启用，需要：

- **写入时机**：orchestrator 每个 tick 更新 slice.peak
- **写入逻辑**：
  ```rust
  // 多单：peak_long = max(peak_long, mark)
  // 空单：peak_short = min(peak_short, mark)
  ```
- **当前 v6.2 选方案 A，peak_r 字段继续保持 dead，不影响行为**

---

## 三、完整执行流程（R9）

```
plan_exits(snapshot, trace)
    │
    ├─ [1] R8 孤儿清理（保留，v6.1 已有）
    │
    └─ [2] R9 定时锁盈（v6.2 新增）：
         for slice in snapshot.strategy_positions:
             │
             P1 slice.qty <= 0 → 跳过
             P2 slice.opened_ms <= 0 → 跳过（未知开仓时刻）
             P3 slice.stop 不存在 → 跳过（策略没给初始止损）
             P4 取 mark = snapshot.tickers[slice.symbol].last
                mark <= 0 → 跳过
             P5 持仓时长 = now_ms - slice.opened_ms
             P6 整点判定：
                 minutes_into_position = duration / 60_000
                 if minutes_into_position < 3 → 跳过（未满 3min）
                 if minutes_into_position % 3 != 0 → 跳过（不是 3min 整点）
                 // ↓ 到达这里 = 是第 3/6/9/... 分钟整点
             P7 浮盈判定：
                 profit_bps = match side {
                     Long  => (mark - entry) / entry * 10000,
                     Short => (entry - mark) / entry * 10000,
                 }
                 if profit_bps < profit_min_bps → 跳过（不够盈利）
             P8 目标止损（v6.4：定时追踪锁）：
                 target = match side {
                     Long  => mark - 1.2 * r_price,   // r_price = |entry − 原始止损|
                     Short => mark + 1.2 * r_price,
                 }
             P9 R1 只收紧：
                 if not tighter(target, slice.stop) → 跳过
             P10 检查是否已经挂过等价止损（避免重复下单）：
                 for order in open_orders:
                     if order.symbol == slice.symbol
                        and order.side == slice.side
                        and order.reduce_only
                        and order.reason.starts_with("exit_be_")
                        and abs(order.price - target) < 0.01:
                         → 跳过（已挂）
             P11 产出意图：
                 ① cancel: 撤掉策略自己的 *_sl（btp1_sl / btp2_sl）
                 ② place algo_sl: exit_be_<strategy>_<symbol> @ target, reduce_only=true
```

### 为什么不撤旧止损？

- **策略自己的 `btp1_sl` / `btp2_sl`**：初始止损（= 前箱 fib500），如果我们要抬到 entry，旧的 fib500 止损就没用了 → **显式撤掉，然后挂新的**
- **总阀门自己的 `exit_be_*`**：上一轮抬的，如果这一轮继续抬更紧 → 同上（撤旧挂新）
- **永不撤策略自己的 `btp1_tp` / `btp2_tp`**：止盈是策略的，锁盈不碰

### 和 v6.1 的关系

```
plan_exits
    ├── R8 sweep_orphans()       ← v6.1 已有，原封不动
    └── R9 lock_profit_every_3m() ← v6.2 新增
```

R8 和 R9 完全独立，互不依赖、互不调用。

---

## 四、数据契约变更

### 4.1 ExitParams（types.rs）

```rust
pub struct ExitParams {
    pub enabled: bool,
    // v6.2 新增：
    pub r9_lock_enabled: bool,
    pub r9_lock_interval_ms: i64,       // 默认 3 * 60_000
    pub r9_profit_min_bps: f64,         // 默认 0.0（刚盈利就抬）
    // v6.4：r9_be_buffer_bps 已删除（保本锁改为现价 1.2R 追踪锁）
}
```

### 4.2 ExitConfig（schema.py）

```python
class ExitConfig(BaseModel):
    enabled: bool = True
    # v6.2 新增（R9 默认关闭，等回测标定后开启）：
    r9_lock_enabled: bool = False                # v6.4 定时追踪锁（现价 1.2R）
    r9_lock_interval_ms: int = 3 * 60_000        # 3 分钟
    r9_profit_min_bps: float = 0.0                # 盈利 > 0 bps 就抬
```

### 4.3 StrategyPosition 账本

**不变**。方案 A 不需要 peak 跟踪。`peak_r` / `guard_hold_ms` 继续保持 dead 状态，后续升级到 B/C/D 时再激活。

---

## 五、模块组织

```
bot-rust/src/exit/
├── mod.rs                 ← plan_exits() 串联 R8 + R9
├── governor.rs            ← sweep_orphans() 保留
├── position.rs            ← strategy_of_exit_reason() 保留
└── rules/
    └── lock_profit.rs     ← v6.2 新增：R9 定时锁盈核心逻辑
```

plan_exits 伪代码：
```rust
pub fn plan_exits(snapshot: &StateSnapshot, trace: &mut Vec<DecisionTrace>) -> Vec<OrderIntent> {
    let mut out = governor::sweep_orphans(snapshot);  // R8
    out.extend(rules::lock_profit::tick(snapshot));   // R9
    out
}
```

---

## 六、回测影响

- **已实现 BTP1 golden test**：只验证 entry price，不受止损抬升影响
- **新增 R9 golden test**（待实现）：
  - 持仓满 3min 且浮盈 → 检查 slice.stop 被抬到 entry + buffer
  - 持仓满 3min 但亏损 → 检查 slice.stop 不变
  - 持仓满 6min 且浮盈继续 → 检查是否再次抬升（如果 mark 继续涨，方案 A 不会再抬，因为 entry 是固定的）

---

## 七、需要你拍板的点

| # | 问题 | 选项 | 我的推荐 |
|---|------|------|---------|
| **Q1** | **止损抬升到哪？** | A. 保本锁（entry ± buffer）<br>B. 阶梯 R（entry + N×R）<br>C. Trailing（peak - trail）<br>D. 半锁盈（(entry+mark)/2） | **A 保本锁**（最简单、最可复现、不需要 peak 跟踪） |
| **Q2** | **"每三分钟"的语义？** | A. 满 3min 检查一次就完（一次性）<br>B. 3/6/9/... min 都检查（周期性） | **B 周期性**（用户说"每三分钟后"，语义是周期性） |
| **Q3** | **浮盈门槛？** | A. 刚盈利（mark > entry）就抬<br>B. ≥ X bps 才抬（X 可配置）<br>C. ≥ N×R 才抬 | **A 刚盈利就抬**（先跑最简单的，回测后再加门槛） |
| **Q4** | **默认 buffer 大小？** | A. 2 bps（保守，只覆盖双边手续费）<br>B. 12 bps（覆盖滑点 + 资金费）<br>C. 0 bps（严格保本） | **A 2 bps**（留极少余量，避免被手续费扫出） |

---

## 八、后续升级路径（预留）

如果回测发现方案 A 过于保守（只锁保本，不锁利润），可以按以下顺序升级：

```
v6.2  方案 A 保本锁（本设计）
      ↓
v6.3  方案 D 半锁盈（同时保留 A 作为 fallback）
      ↓
v6.4  方案 B 阶梯 R（需要 R 口径统一）
      ↓
v6.5  方案 C Trailing（需要 peak 跟踪激活）
```

每一步升级都是**加法**（新增规则，不破坏旧契约），确保可以 A/B 并行跑回测对比。

---

**请针对 Q1-Q4 给出你的决定，我收到确认后立即开始编码。**

---

## 九、v6.3 新增：R10 跨 slice 事件驱动半锁盈（本设计用户已拍板）

> 版本：v6.3（在 v6.2 R9 定时保本锁基础上新增 R10 事件驱动半锁盈）
> 状态：**设计已确认，待编码**

### 9.1 场景定义

同币种 + 同方向，多个策略 slice 并行持仓时——

- **触发条件 A（定时）**：老 slice 持仓满 3min 后，每 3min 整点检查一次（= v6.2 R9 骨架，但跨 slice 时走更激进的半锁盈）
- **触发条件 B（事件）**：同 symbol + 同 side 有新 strategy slice 入场（刚成交，本 tick 的 `recent_fills` 里能看到）

**前提（P0 门槛，全部满足才执行）**：
1. 老 slice 已经浮盈（mark > entry for long / mark < entry for short）
2. 老 slice 还没达到自己的 TP 线（`target == None` 或 `mark` 未触及）
3. 老 slice 浮盈 ≥ `r10_event_min_r`（默认 0.5R）——避免刚过 entry 一点点就被锁盈扫出去

**动作**：抬高老 slice 的止损线（锁盈）——方向和 R1 "只收紧"铁律一致，本质是**把限价止损从策略初始位上抬（多）/下移（空），锁一半当前浮盈**。

### 9.2 规则参数（用户已拍板）

| 决策点 | 用户决定 |
|---|---|
| 新止损目标位置 | **D. 半锁盈** `(entry + mark) / 2`——新 slice 入场说明趋势推进，锁一半当前浮盈更合理 |
| 事件触发范围 | **A. 同 symbol + 同 side，不管哪个策略**——BTP1 多 + BTP2 多，任何一方新开都触发另一方老 slice 锁盈 |
| R 门槛 | **加，默认 0.5R**——避免 mark 刚过 entry 一点就被锁盈出场 |
| 止损类型 | **限价**（策略自己的止损本来就是限价，总阀门接管后仍然是限价） |

### 9.3 完整执行流程

```
plan_exits(snapshot, trace)
    │
    ├─ R8 sweep_orphans()                    ← v6.1 保留
    ├─ R9 lock_profit_every_3m()             ← v6.2 定时保本锁（方案 A：entry ± buffer）
    └─ R10 cross_slice_lock()                ← v6.3 跨 slice 半锁盈（方案 D：(entry + mark)/2）
         │
         [1] 从 recent_fills 里提取"本 tick 刚发生的同方向开仓成交"
             open_entries = recent_fills.filter(f => f 是开仓 && f.side 不是 net-neutral)
         │
         [2] 遍历每个老 slice（排除 qty <= 0 和本 tick 自己就是新入场的）
             for old_slice in strategy_positions:
                 old_slice.qty <= 0 → skip
                 old_slice.opened_ms <= 0 → skip
                 old_slice.stop == None → skip（策略没给初始止损，抬到哪不知道）
                 if old_slice 在本 tick 刚入场 → skip（跳过自己）
                 │
                 [3] 检查同 symbol + 同 side 有没有新入场
                 has_new_entry = open_entries.any(f =>
                     f.symbol == old_slice.symbol
                     && f.side == old_slice.side
                     && f.ts_ms >= snapshot.timestamp_ms - 5_000   // 5s 窗口
                 )
                 if !has_new_entry → skip（没有新入场事件）
                 │
                 [4] 取 mark
                 mark = tickers[old_slice.symbol].last
                 mark <= 0 → skip
                 │
                 [5] 浮盈判定
                 profit_bps = match side {
                     Long  => (mark - entry) / entry * 10000,
                     Short => (entry - mark) / entry * 10000,
                 }
                 profit_bps < r10_profit_min_bps → skip
                 │
                 [6] R 门槛判定（需要从 slice.stop 反推 R 大小）
                 r = match side {
                     Long  => (entry - stop) / entry * 10000,   // 初始止损离 entry 的距离 = 1R
                     Short => (stop - entry) / entry * 10000,
                 }
                 // 当前浮盈 ≥ min_r 倍的初始 R
                 (profit_bps / r) < r10_event_min_r → skip
                 │
                 [7] 目标止损（方案 D：半锁盈）
                 target = match side {
                     Long  => (entry + mark) / 2,
                     Short => (entry + mark) / 2,   // 空单也是 entry+mark 除以 2（对称）
                 }
                 │
                 [8] R1 只收紧
                 tighter = match side {
                     Long  => target > old_slice.stop,
                     Short => target < old_slice.stop,
                 }
                 !tighter → skip
                 │
                 [9] 价格侧安全门禁（防经验 959964 教训：止损离现价太近被扫）
                 // 多单：target 必须严格低于 mark 至少一个 tick
                 // 空单：target 必须严格高于 mark 至少一个 tick
                 safe = match side {
                     Long  => target <= mark - tick_sz,
                     Short => target >= mark + tick_sz,
                 }
                 !safe → skip
                 │
                 [10] tick_size 对齐（向上对齐到下一个 tick）
                 instrument = instruments[old_slice.symbol]
                 tick_sz = instrument.tick_sz
                 target = align_up(target, tick_sz)
                 // 对齐后再走一遍 R1（对齐可能让它松一点）
                 !tighter_after_align → skip
                 │
                 [11] 防抖：检查 open_orders 里是否已经挂过等价 exit_be_<strategy> 止损
                 // 避免同一 tick 或连续 tick 重复下撤单+挂单
                 already_exists = open_orders.any(o =>
                     o.symbol == old_slice.symbol
                     && o.side == old_slice.side
                     && o.reduce_only
                     && o.reason.starts_with("exit_be_")
                     && abs(o.price - target) < tick_sz
                 )
                 already_exists → skip
                 │
                 [12] 产出意图（两条）
                 // ① 撤掉旧的止损（策略自己的 *_sl 或上一轮 exit_be_*）
                 for order in open_orders.filter(o =>
                     o.symbol == old_slice.symbol
                     && o.side == old_slice.side
                     && o.reduce_only
                     && (order.reason.ends_with("_sl") || order.reason.starts_with("exit_be_"))
                 ):
                     // 生成 cancel intent
                 // ② 挂新的限价止损
                 OrderIntent {
                     symbol: old_slice.symbol,
                     side: old_slice.side,
                     action: "place",
                     order_type: "limit",
                     price: target,
                     size: old_slice.qty,
                     reduce_only: true,
                     reason: "exit_be_<strategy>_lock",
                     ...
                 }
```

### 9.4 半锁盈数学正确性

```
多单：entry=100, mark=104, stop=98（初始 1R）
      profit = 4
      target = (100 + 104) / 2 = 102
      原来锁 2 (100-98)，现在锁 4 (104-102)... 不对

等等，半锁盈的语义是"锁定一半的当前浮盈"：
      当前浮盈 = mark - entry = 4
      锁一半 = 4 / 2 = 2
      新止损 = mark - 2 = 102 ✓

而 (entry + mark) / 2 = 102 ✓ 数学上是等价的！

空单同理：entry=104, mark=100
      profit = 4
      锁一半 = 2
      新止损 = mark + 2 = 102
      (entry + mark) / 2 = 102 ✓ 对称成立
```

所以 `(entry + mark) / 2` 对多空是完全对称的，不需要分方向写两套公式。

### 9.5 数据契约变更

#### FillRecord 加 strategy 标签

```rust
// types.rs
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FillRecord {
    pub symbol: String,
    pub ts_ms: i64,
    pub price: f64,
    pub side: Side,
    /// v6.3 新增：这笔成交归属的策略（"btp1" / "btp2" / None 表示未知）。
    #[serde(default)]
    pub strategy: Option<String>,
}
```

回测撮合器从 `order.reason` 前缀解析（`"btp1_..."` → `"btp1"`），Python 实盘从 clOrdId 前缀解析。

#### ExitParams / ExitConfig 加 R10 字段

```rust
// types.rs — ExitParams 扩展
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExitParams {
    #[serde(default)]
    pub enabled: bool,
    // v6.2 R9（定时保本锁）：
    #[serde(default)]
    pub r9_lock_enabled: bool,
    #[serde(default = "r9_default_interval")]
    pub r9_lock_interval_ms: i64,     // 默认 180_000 (3min)
    #[serde(default)]
    pub r9_profit_min_bps: f64,        // 默认 0.0
    #[serde(default)]
    pub r9_profit_min_bps: f64,        // 默认 0.0
    // v6.4：r9_be_buffer_bps 已删除（保本锁改为现价 1.2R 追踪锁）
    // v6.3 R10（跨 slice 半锁盈）：
    #[serde(default)]
    pub r10_enabled: bool,
    /// 老 slice 浮盈 ≥ 多少倍初始 R 才触发事件锁盈（默认 0.5）。
    #[serde(default = "r10_default_min_r")]
    pub r10_event_min_r: f64,
    /// 新入场成交的识别窗口（毫秒）。
    #[serde(default = "r10_default_window_ms")]
    pub r10_new_entry_window_ms: i64,  // 默认 5_000
}
```

Python schema.py 同步加同名默认值字段。

### 9.6 模块组织

```
bot-rust/src/exit/
├── mod.rs
├── governor.rs            ← sweep_orphans() 保留
├── position.rs            ← strategy_of_exit_reason() 保留
└── rules/
    └── lock_profit.rs     ← v6.2+6.3 合并：R9 tick() + R10 cross_slice_lock()
```

`rules/mod.rs` 暂不需要，直接在 `exit/mod.rs` 里 `pub mod rules; pub use rules::lock_profit;`。

plan_exits：
```rust
pub fn plan_exits(snapshot: &StateSnapshot, trace: &mut Vec<DecisionTrace>) -> Vec<OrderIntent> {
    let mut out = governor::sweep_orphans(snapshot);     // R8
    out.extend(rules::lock_profit::tick(snapshot));       // R9 + R10（一次遍历同时执行）
    out
}
```

R9 和 R10 合并在一次遍历里跑——同一份 slices 只读一遍，减少重复遍历开销。

### 9.7 R9 定时保本锁与 R10 事件半锁盈的关系

两条规则对**同一个 slice** 可能在同一个 tick 同时输出锁盈意图。R1 "只收紧"铁律自然解决冲突：

```
slice 入场 3min 整点 + 同方向新 slice 刚入场 →
    R9 目标 = entry + buffer = 100.2
    R10 目标 = (100 + 104) / 2 = 102
    两者都跑，但最终 R1 裁决 → target=102 更紧，R9 的 100.2 被过滤 ✓
```

产出意图时可以把两条意图合并：cancel 一次旧止损，place 一次更紧的目标。实际实现里用 HashMap 按 (symbol, side) 去重，保留最紧的那个。

### 9.8 防抖策略（防 959964 教训）

| 防抖层 | 机制 |
|---|---|
| 同 tick 内 | HashMap<(symbol, side), OrderIntent> 去重，R1 保留最紧 |
| 跨 tick | open_orders 里存在 `exit_be_*` 且 price 差异 < tick_sz → 跳过（§9.3 [11]） |
| 新入场窗口 | `r10_new_entry_window_ms` 默认 5s——recent_fills 里 5s 内的新开才算"事件"，避免成交延迟导致重复触发 |

### 9.9 与策略 TP 的关系

**永不触碰策略自己的 TP 订单**：
- `btp1_tp` / `btp2_tp` 由策略自己挂，总阀门只碰 `*_sl` 和自己挂的 `exit_be_*`
- 即使 R10 半锁盈 target 比策略 TP 更紧——R1 只收紧是针对止损的，TP 不纳入总阀门管辖范围

### 9.10 回测与实盘差异

| 维度 | 回测 | 实盘 |
|---|---|---|
| FillRecord.strategy | 从 order.reason 前缀解析（撮合器内写入） | Python 从 OKX 成交记录 clOrdId 前缀解析写入 |
| tick_sz 对齐 | InstrumentSpec 里取（回测已有） | 同 |
| 新入场窗口 | 撮合器在 close_ms 写入 FillRecord，5s 窗口足够 | OKX 的 trade WebSocket 推送延迟通常 <1s，5s 窗口够用 |

### 9.11 风险点（经验 959964 防坑）

| 风险 | 对策 |
|---|---|
| 半锁盈 target 离 mark 太近，被正常回撤扫掉 | §9.3 [9] 价格侧安全门禁：`target <= mark - tick_sz`（多） / `target >= mark + tick_sz`（空） |
| 频繁下撤单+挂单，交易所限流 | §9.3 [11] 防抖：已挂等价止损就跳过 |
| tick_size 没对齐，OKX 拒单 | §9.3 [10] 强制向上对齐 |
| 新止损触发 OKX 最小止损距离限制 | 对齐后再走 R1 收紧；若对齐后变松则跳过 |
| 自己策略的新开触发自己老 slice 锁盈（跨策略没问题，但自己开自己锁） | 过滤 `old_slice 在本 tick 刚入场` 的情况 |

---

## 十、版本总览（更新）

| 版本 | 离场动作 | 状态 |
|------|---------|------|
| v6.0 | BTP1/BTP2 自管全部离场 + R2 保本锁 + R3 阶梯 + R4 时间止损 | ❌ 下线 |
| v6.1 | 仅 R8 孤儿清理 | ✅ 当前 |
| v6.2 | R8 + **R9 定时保本锁** | 📝 待实现（设计已确认） |
| **v6.3（本设计）** | R8 + R9 + **R10 跨 slice 事件驱动半锁盈** | 📝 设计已确认 |
