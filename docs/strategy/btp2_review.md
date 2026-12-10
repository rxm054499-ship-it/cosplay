# BTP2 策略重构设计文档

> 生成时间：2026-12-10
> 对应代码：`bot-rust/src/btp2.rs`
> 实盘参考：`report.html` BTC 1m K 线 2026-12-10 00:00 - 00:25 段

---

## 一、架构不变 · 入场逻辑重写

**保留**：箱体对齐（5分钟整点、00-05-10-15-20-25）、b0/b1/runbox 三箱体模型、输出 Signal 接口。
**重写**：`detect_entry()` 入场判定引擎（当前是占位函数，只找突破力度最大的 K 线）。

---

## 二、三种箱体定义

```
b0       = 倒数第 2 个完整 5m 桶（更早的已知箱体）
b1       = 倒数第 1 个完整 5m 桶（最近的已知箱体）
runbox   = 当前正在运行的 5m 桶（k0、k1 已收完，k2 即将开盘时做决策）
```

每个箱体（含 runbox）都有完整的 Fibonacci 5 档：23.6% / 38.2% / 50% / 61.8% / 78.6%。
斐波那契以 b1 的 `low→up` 方向计算，公式统一：`fib(r) = b1.low + (b1.up − b1.low) × r`。

---

## 三、判定时机与前置条件

### 3.1 判定时机

```
在 runbox 的 k0（第1根）和 k1（第2根）1m K 线都收完后，
k2 即将开盘的那个 tick 做决策。

即 runbox 已有的数据 = [k0, k1]，k2 尚未开盘。
```

### 3.2 前置条件

```
① b0、b1 都已完整收完（各有 5 根 K 线）
② b1 振幅 ≥ min_atr_ratio × ATR_1m（箱体合格）
③ runbox 至少已有 2 根 K 线（k0、k1）
④ 当前没有同方向未成交的 BTP2 入场单（防重复）
```

### 3.3 共用判定函数（先做这些工具函数）

```rust
// 铁底：k0.low 和 k1.low 在容差内相等（双针探底）
fn is_iron_floor(k0, k1, tol_bps) -> bool {
    abs(k0.low - k1.low) / min(k0.low, k1.low) ≤ tol_bps / 10000.0
}

// 铁顶：k0.high 和 k1.high 在容差内相等（双顶）
fn is_iron_ceiling(k0, k1, tol_bps) -> bool {
    abs(k0.high - k1.high) / min(k0.high, k1.high) ≤ tol_bps / 10000.0
}

// 自下而上触及 fib：k0.high 或 k1.high 从下方触及某 fib 位（触及定义 = 高于该位 - 容差）
fn touched_from_below(k0, k1, fib_level, tol_bps) -> bool {
    k0.high >= fib_level - tol_bps/10000*fib_level
    或 k1.high >= fib_level - tol_bps/10000*fib_level
}

// 自上而下触及 fib：k0.low 或 k1.low 从上方触及某 fib 位
fn touched_from_above(k0, k1, fib_level, tol_bps) -> bool {
    k0.low <= fib_level + tol_bps/10000*fib_level
    或 k1.low <= fib_level + tol_bps/10000*fib_level
}

// 破底：runbox 突破 b1 的 low
fn broke_below_b1_low(runbox, b1) -> bool {
    runbox.low < b1.low
}

// 破顶：runbox 突破 b1 的 up
fn broke_above_b1_up(runbox, b1) -> bool {
    runbox.high > b1.up
}

// b0 → b1 超级上涨（b1 箱体整体位置抬升）
//   b1.low > b0.up - (b0.up - b0.low) × 0.786
//   含义：b1 的下沿在 b0 的上半部分，是真正的"箱体整体上移"
fn is_super_up(b0, b1) -> bool {
    b1.low > b0.up - (b0.up - b0.low) * 0.786
}

// b0 → b1 超级下跌（b1 箱体整体位置下移到低位区间）
//   b0.low + (b0.up - b0.low) × 0.236  ≤  b1.up  <  b0.low + (b0.up - b0.low) × 0.382
//   含义：b1 的上沿刚好落在 b0 的 fib23.6% ~ fib38.2% 之间
//         b1 不是随便低，而是精准地低在 b0 的低位区域
fn is_super_down(b0, b1) -> bool {
    let range = b0.up - b0.low;
    b1.up >= b0.low + range * 0.236   // 下界：不低于 b0 fib23.6%
    && b1.up < b0.low + range * 0.382 // 上界：严格低于 b0 fib38.2%
}
```

#### 3.3.1 新旧条件对比（report.html BTC 00:00-01:15 实测 · 15 对箱体）

| 箱体对 | b0 区间 | b1 区间 | 超级上涨 | 超级下跌 | 判定 |
|---|---|---|---|---|---|
| 00:00→00:05 | [46176.7, 46401.0] | [46176.6, 46428.9] | ✗ | ✗ | 震荡 |
| 00:05→00:10 | [46176.6, 46428.9] | [46320.0, 46467.0] | ✓ | ✗ | 超涨 |
| 00:10→00:15 | [46320.0, 46467.0] | [46395.6, 46510.8] | ✓ | ✗ | 超涨 |
| 00:15→00:20 | [46395.6, 46510.8] | [46320.0, 46440.0] | ✗ | ✗ | 震荡 |
| 00:20→00:25 | [46320.0, 46440.0] | [46333.3, 46429.6] | ✗ | ✗ | 震荡 |
| 00:35→00:40 | [46261.3, 46493.8] | [46353.0, 46477.7] | ✓ | ✗ | 超涨 |
| **00:50→00:55** | [46317.7, 46496.8] | [46250.0, 46377.5] | ✗ | **✓** | **超跌** |
| 01:05→01:10 | [46247.5, 46374.9] | [46343.2, 46472.5] | ✓ | ✗ | 超涨 |

**关键发现**：
- 超级上涨正确识别了所有箱体整体上移的时段（b1.low 落在 b0 上半部分），排除了 00:00→00:05 这种"up 侧微抬但箱体 low 没变"的假信号
- 超级下跌正确识别了 00:50→00:55 这一对（b1.up=46377.5 精准落在 b0 的 fib23.6%=46360.0 ~ fib38.2%=46386.1 之间）
- **两个条件完全互斥**，没有同时判定为 Y 的情况

#### 3.3.2 容差统一为 5bps（严格）

```
铁底/铁顶容差     = 5bps    // k0.low 和 k1.low 相差不得超过 5bps
触及 fib 容差     = 5bps    // 触及判定允许 ±5bps 误差
破底/破顶容差     = 0bps    // 严格小于（runbox.low < b1.low 才算破底）
```

> **bps 正确计算**：`差值 / avg(k0.low, k1.low) × 10000`
> report.html 铁底实测：k0.low=46176.6, k1.low=46183.7，差 7.1，
> avg=46180.15，bps = 7.1/46180.15×10000 ≈ **1.54bps**，远小于 5bps，完全覆盖。

#### 3.3.3 铁底/铁顶完整判定

```
铁底（多头延续场景）：
|k0.low - k1.low| / avg(k0.low, k1.low) ≤ tolerance_bps (5bps)

铁顶（空头延续场景）：
|k0.high - k1.high| / avg(k0.high, k1.high) ≤ tolerance_bps (5bps)
```

report.html 铁底实测：
```
k0: O=46206.7  H=46268.8  L=46176.6  C=46200.2
k1: O=46200.1  H=46264.8  L=46183.7  C=46210.0
low 差 1.54bps ≤ 5bps ✅
→ 铁底成立
```

---

## 四、四种入场场景（按优先顺序判定）

### 4.1 场景一：多头延续 — Long Continuation

> **BTC 00:05 runbox 为例**（b1=00:00-00:05，runbox=00:05-00:10）

#### 实际数据映射

```
b1        = 00:00-00:05   up=46401.0   low=46176.7
runbox k0 = 00:05         O=46206.7  H=46268.8  L=46176.6  C=46200.2  (收阴)
runbox k1 = 00:06         O=46200.1  H=46264.8  L=46183.7  C=46210.0  (收阳)
```

#### 形态判定

```
条件 A：is_iron_floor(k0, k1, 5bps)
         |k0.low − k1.low|/avg ≤ 5bps  ← 1.54bps ✅
条件 B：自下而上触 b1.fib23.6%
         k0.high=46268.8 > 46229.6 ✅
         k1.high=46264.8 > 46229.6 ✅
条件 C：runbox 未破 b1.low
         runbox.low=46176.6 ≈ b1.low=46176.7，未破 ✅

三个条件全部满足 → 场景一触发
```

#### 入场出场

```
方向：做多
入场价：b1.fib50% = 46288.8        ← 限价多单，k2 开盘时挂
止盈价：b1.fib78.6% = 46353.0       ← 固定斐波那契位
止损价：根据 1:2 R 反推
         R = tp - entry = 46353.0 - 46288.8 = 64.2
         止损 = entry - 2R = 46288.8 - 128.4 = 46160.4

         或止损 = runbox.low - 缓冲？ ← 待标注：用 fib 反推还是用 runbox 极值？
```

#### 含义

b1 箱体内部在走下跌回调（从 up 沿 46401.0 跌到 low 沿 46176.7），但 runbox 一启动就是双针探底 + 强力反弹触及 23.6%，说明 b1 的回调已经到位，要回到 b0→b1 的大趋势方向继续上涨。

---

### 4.2 场景二：多头衰减反转 → 空头入场 — Long Exhaustion Short

> **BTC 00:20 runbox 为例**（b0=00:10-00:15，b1=00:15-00:20，runbox=00:20-00:25）

#### 实际数据映射

```
b0        = 00:10-00:15   up=46467.0   low=46320.0
b1        = 00:15-00:20   up=46510.8   low=46395.6
runbox k0 = 00:20         O=46430.0  H=46439.1  L=46320.0  C=46345.2  (收阴, 大阴线)
runbox k1 = 00:21         O=46345.2  H=46408.7  L=46321.8  C=46400.8  (收阳, 从底拉起)

b0→b1 趋势：b1.up=46510.8 > b0.up=46467.0 → up 沿创新高，超级上涨 ✅
```

#### 形态判定

```
条件 A：is_super_up(b0, b1)
         ← b1.low=46395.6 > b0.up−0.786×range=46351.5 ✅ 箱体整体抬升
条件 B：broke_below_b1_low(runbox, b1)
         ← runbox.low=46320.0 < b1.low=46395.6 ✅ 破底
条件 C：自上而下破 b1.fib50%
         k0.open=46430.0 < b1.fib50%=46453.2 ✅ 开盘就在 50% 下方
         k0.low=46320.0 也远低于 50% ✅

三个条件全部满足 → 场景二触发
```

#### 入场后硬保护（用户新增规则）

```
做空入场后，价格不可向上突破 b1.fib61.8%。
一旦 k-bar 的 high 触及/超过 b1.fib61.8% → 强制市价止损平仓。
```

#### 入场出场

```
方向：做空
入场价：b1.fib38.2% = 46439.5        ← 限价空单
止盈价：根据 1:2 R 反推
         R = entry - stop
         止损 = b1.fib50% 和 b1.fib61.8% 中间位置
              = (46453.2 + 46466.9) / 2 = 46460.05
         R = 46460.05 - 46439.5 = 20.55
         tp = entry - 2R = 46439.5 - 41.1 = 46398.4

         或止盈 = b1.fib23.6% = 46422.1？ ← 待标注
止损价：(b1.fib50% + b1.fib61.8%) / 2 = 46460.05
```

#### 含义

b0→b1 是一波超级上涨（箱体高沿连续创新高），但 runbox 一启动就破了 b1 的 low 沿，而且开盘价直接低于 b1 的 fib50%——说明多头动能已经衰竭，b1 成为这波上涨的反转中心。我们提前在 b1 的 fib38.2% 挂空单，等价格反弹到这个位置时入场做空。

---

### 4.3 场景三：空头延续 — Short Continuation（场景一镜像）

> 需要一个 BTC 下跌段的例子，但多空逻辑对称。

#### 形态判定

```
条件 A：is_iron_ceiling(k0, k1)      ← k0.high ≈ k1.high（双顶形态）
条件 B：自上而下触及 b1.fib78.6%
         k0.low 或 k1.low 从上方触及 78.6% 位置
条件 C：runbox 未破 b1.up             ← runbox.high 未超过 b1.up

三个条件全部满足 → 场景三触发
```

#### 入场出场

```
方向：做空
入场价：b1.fib50%                       ← 限价空单
止盈价：b1.fib23.6%                     ← 固定斐波那契位
止损价：根据 1:2 R 反推
         R = entry - tp = fib50% - fib23.6%
         止损 = entry + 2R

         或止损 = runbox.high + 缓冲？ ← 待标注
```

#### 含义

b1 箱体内部在走上涨反弹（从 low 沿涨到 up 沿），但 runbox 一启动就是双顶形态 + 强力下压触及 78.6%，说明 b1 的反弹已经到位，要回到 b0→b1 的大趋势方向继续下跌。

---

### 4.4 场景四：空头衰减反转 → 多头入场 — Short Exhaustion Long（场景二镜像）

#### 形态判定

```
条件 A：is_super_down(b0, b1)
         ← b1.up < b0.low + 0.786 × range（箱体整体下沉到 b0 低位区域）
         （⚠️ 公式待用户确认，当前按对称逻辑写）
条件 B：broke_above_b1_up(runbox, b1)      ← runbox.high > b1.up（破顶）
条件 C：自下而上破 b1.fib50%
         k0.open > b1.fib50% 或 runbox.high > b1.fib50%

三个条件全部满足 → 场景四触发
```

#### 入场后硬保护（用户新增规则）

```
做多入场后，价格不可向下突破 b1.fib38.2%。
一旦 k-bar 的 low 触及/低于 b1.fib38.2% → 强制市价止损平仓。
```

#### 入场出场

```
方向：做多
入场价：b1.fib61.8% = b1.low + (b1.up - b1.low) × 0.618    ← 限价多单
止盈价：根据 1:2 R 反推
止损价：(b1.fib38.2% + b1.fib50%) / 2
```

#### 含义

b0→b1 是一波超级下跌（箱体低沿连续创新低），但 runbox 一启动就破了 b1 的 up 沿，而且开盘价直接高于 b1 的 fib50%——说明空头动能已经衰竭，b1 成为这波下跌的反转中心。我们提前在 b1 的 fib61.8% 挂多单，等价格回调到这个位置时入场做多。

---

## 五、四种场景对比总结

| # | 场景 | 方向 | b0→b1 趋势（新定义） | runbox k0/k1 形态 | 价格相对 b1 位置 | 入场价 | 止盈价 | 止损价 | 入场后硬保护 |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 多头延续 | 做多 | 任意 | 铁底（k0.low≈k1.low） | 自下而上触 fib23.6% | b1.fib50% | b1.fib78.6% | 1:2R 反推 | — |
| 2 | 多头衰减 → 空 | 做空 | **超级上涨**（b1.low > b0.up−0.786×range） | 破 b1.low | 自上而下破 fib50% | b1.fib38.2% | 1:2R 反推 | (fib50%+fib61.8%)/2 | 不可触 b1.fib61.8% |
| 3 | 空头延续 | 做空 | 任意 | 铁顶（k0.high≈k1.high） | 自上而下触 fib78.6% | b1.fib50% | b1.fib23.6% | 1:2R 反推 | — |
| 4 | 空头衰减 → 多 | 做多 | **超级下跌**（b1.up < b0.low+0.786×range） | 破 b1.up | 自下而上破 fib50% | b1.fib61.8% | 1:2R 反推 | (fib38.2%+fib50%)/2 | 不可触 b1.fib38.2% |

### 5.1 对称关系

```
场景一  ←镜像→  场景三
  铁底 ←→ 铁顶
  触 fib23.6% ←→ 触 fib78.6%
  多入场 fib50% ←→ 空入场 fib50%
  止盈 fib78.6% ←→ 止盈 fib23.6%

场景二  ←镜像→  场景四
  超级上涨 ←→ 超级下跌
  破 b1.low ←→ 破 b1.up
  空入场 fib38.2% ←→ 多入场 fib61.8%
  止损 (fib50%+fib61.8%)/2 ←→ 止损 (fib38.2%+fib50%)/2
```

### 5.2 判定优先级

```
先查反转场景（二、四）—— 需要 b0→b1 超级趋势 + runbox 破 b1 极值
再查延续场景（一、三）—— 需要铁底/铁顶 + 触及对应 fib 位

同一时间点最多触发一个场景（铁底和破底互斥，铁顶和破顶互斥）。
```

---

## 六、挂单执行模型

### 6.1 一次性预埋，决策后不再改动

```
k2 开盘 tick 触发入场决策后，立即预埋 3 笔挂单：

主入场单（限价）    → 挂在入场价，方向由场景决定
主止损单（触发）    → reduce_only，触发价 = 止损价
主止盈单（触发）    → reduce_only，触发价 = 止盈价

三笔单一次性提交，后续 runbox 收完、b1 变成 b0、新 runbox 产生时，
只做新的决策，不回头修改上一轮的挂单。
```

### 6.2 限价入场单存活时间

```
入场限价单 TTL = runbox 剩余时间 + N 分钟（建议 N=3）

如果入场限价单在 runbox 收完后仍未成交 → 主动撤单，该场景作废。
（铁底/铁顶的有效性只在 runbox 前两根 K 线体现，过时失效）
```

### 6.3 持仓止损止盈的替换关系

```
场景一、三（延续）：止盈是固定 fib 位，盈亏比由 fib 位置决定（23.6%→50%→78.6% 的间距）
场景二、四（反转）：止损是固定 fib 中间位，止盈按 1:2 R 反推

需要你确认哪个对：
□ 延续场景的止盈也要按 1:2 R 算？
□ 反转场景的止盈也要固定 fib 位（比如空止盈 = b1.fib23.6%）？
```

---

## 七、参数清单（定稿 · 精简至 7 个）

### 7.1 保留并实现（7 个）

| 参数 | 类型 | 默认值 | 用途 |
|---|---|---|---|
| `enabled` | bool | false | 策略总开关 |
| `min_atr_ratio` | float | 1.0 | 箱体振幅 ≥ min_atr_ratio × ATR 才合格 |
| `atr_n` | int | 30 | ATR 计算周期（1m K 线根数） |
| `tolerance_bps` | float | 5.0 | 统一容差（铁底/铁顶判定 + 触及 fib 判定，单位 bps） |
| `entry_offset_bps` | float | 1.0 | 入场限价相对目标价的让步（bps） |
| `tp_r_multiple` | float | 2.0 | 反转场景止盈 R 倍数（延续场景用固定 fib 位，不受此参数影响） |
| `warmup_boxes` | int | 4 | 预拉已知箱体数（≥2） |

### 7.2 已废弃并删除（16 个 · 一次性清理）

以下参数**全部删除**，不再出现在 Btp2Params / Btp2Config / okx_02.json 中：

| 参数 | 删除理由 |
|---|---|
| `super_overlap_ratio` | 旧超级趋势判定用，已重写为固定 fib 公式 `b1.low > b0.up − 0.786×range` |
| `super_min_body_pct` | 旧超级趋势首根 K 线实体幅度，新逻辑不需要 |
| `accel_break_pct` | 旧加速突破阈值，新逻辑用不上 |
| `super_enabled` | 旧超级趋势开关，新 is_super_up 始终启用 |
| `super_max_streak` | 从未实现，同方向连续限制废弃 |
| `entry_tolerance_bps` | 合并入 `tolerance_bps`，容差统一 |
| `entry_confirm_bars` | 旧"回调根数"要求，新逻辑用铁底/铁顶形态，不依赖根数 |
| `entry_ttl_ms` | 入场限价单 TTL 由 SignalAggregator 管，BTP2 不负责 |
| `margin_frac` | PositionSizer 接管仓位计算 |
| `fixed_margin_usdt` | 同上 |
| `leverage_min` | 杠杆自适应从未实现 |
| `leverage_max` | 同上 |
| `stop_fib` | 新逻辑止损按 R 反推或固定 fib 中间位，不需要单独 stop_fib 参数 |
| `hedge_enabled` | 对冲保护当前先全部砍掉，后续需要时重新设计再加 |
| `hedge_fib_long` | 同上 |
| `hedge_fib_short` | 同上 |
| `hedge_max_triggers` | 同上 |

### 7.3 固定值（不做参数，硬编码）

| 常量 | 值 | 用途 |
|---|---|---|
| 超级上涨阈值 | `0.786` | `b1.low > b0.up − 0.786 × range` |
| 超级下跌阈值 | `0.236` / `0.382` | `b0.low + 0.236×range ≤ b1.up < b0.low + 0.382×range` |
| 延续场景止盈 | `0.786` / `0.236` | 多止盈 b1.fib78.6%，空止盈 b1.fib23.6% |
| 反转场景止损 fib 对 | `(0.5, 0.618)` / `(0.382, 0.5)` | 空止损中间位 / 多止损中间位 |
| 硬保护 fib | `0.618` / `0.382` | 反转场景入场后不可破的 fib 位 |
| 箱体对齐 | 5 分钟整点 | 固定 00-05-10-15-20-25 |
| 触发时机 | runbox k0、k1 收完 | k2 即将开盘的 tick |

---

## 八、源码改动位置索引

| 文件 | 位置 | 改动 |
|---|---|---|
| `bot-rust/src/btp2.rs` L23-L153 | `calc_symbol()` | 入口不变，内部调用新 detect_entry |
| `bot-rust/src/btp2.rs` L314-L354 | `detect_entry()` | **整段重写** → 四种场景判定引擎 |
| `bot-rust/src/btp2.rs` L356-L440 | `fib()` / `submit_*()` | submit_* 函数已废弃，fib() 保留复用 |
| `bot-rust/src/types.rs` L456-L510 | `Btp2Params` | 删除未使用参数，新增必要参数 |
| `src/bigbi/config/schema.py` L410-L453 | `Btp2Config` | 同步删除/新增字段 |
| `configs/okx_02.json` L114-L138 | btp2 段 | 同步更新 |

---

## 十、四种场景的伪代码骨架

```rust
// ===== 工具函数（对应第三节 3.3，已更新为用户新定义）=====

fn is_super_up(b0, b1) -> bool {
    // b1.low > b0.up - (b0.up - b0.low) × 0.786
    // b1 箱体整体位置抬升到 b0 高位区域
    b1.low > b0.up - (b0.up - b0.low) * 0.786
}

fn is_super_down(b0, b1) -> bool {
    // b0.low + 0.236×range  ≤  b1.up  <  b0.low + 0.382×range
    // b1 的上沿精准落在 b0 的 fib23.6% ~ fib38.2% 区间内
    // 含义：b1 不是随便低，而是低在 b0 的低位支撑区域
    let r = b0.up - b0.low;
    b1.up >= b0.low + r * 0.236   // 下界（含）
    && b1.up < b0.low + r * 0.382 // 上界（不含）
}

fn is_iron_floor(k0, k1, tol_bps) -> bool {
    // 铁底 = 两个 low 极值接近
    let avg_low = (k0.low + k1.low) / 2.0;
    avg_low > 0.0
    && (k0.low - k1.low).abs() / avg_low * 10000.0 <= tol_bps
}

fn is_iron_ceiling(k0, k1, tol_bps) -> bool {
    // 铁顶 = 两个 high 极值接近
    let avg_high = (k0.high + k1.high) / 2.0;
    avg_high > 0.0
    && (k0.high - k1.high).abs() / avg_high * 10000.0 <= tol_bps
}

// ===== 入场信号结构体（含硬保护位）=====

struct EntrySignal {
    side: Side,
    entry: f64,            // 限价入场目标价
    stop: f64,             // 初始止损
    tp: f64,               // 初始止盈
    hard_protect: Option<f64>,  // 入场后硬保护 fib 位（场景二/四有）
                                // None 表示无额外硬保护
}

// ===== 主入口 =====

fn detect_entry(b0, b1, runbox, p) -> Option<EntrySignal> {
    let (k0, k1) = (runbox.bars[0], runbox.bars[1]);

    // 先算 b1 的 fib 位
    let range = b1.up - b1.low;
    let fib236 = b1.low + range * 0.236;
    let fib382 = b1.low + range * 0.382;
    let fib500 = b1.low + range * 0.500;
    let fib618 = b1.low + range * 0.618;
    let fib786 = b1.low + range * 0.786;

    // ===== 反转场景（优先判定，需要 b0→b1 超级趋势）=====

    // 场景二：多头衰减 → 空
    if is_super_up(b0, b1)
        && runbox.low < b1.low                              // 破底
        && (k0.open < fib500 || runbox.low < fib500) {      // 自上而下破 fib50%
        let entry  = fib382;                                // 空入场 fib38.2%
        let stop   = (fib500 + fib618) / 2.0;               // 止损 fib 中间位
        let r      = stop - entry;
        let tp     = entry - p.tp_r_multiple * r;           // 止盈 1:2 R
        return Some(EntrySignal {
            side: Short, entry, stop, tp,
            hard_protect: Some(fib618),                     // 入场后不可向上破 fib61.8%
        });
    }

    // 场景四：空头衰减 → 多
    if is_super_down(b0, b1)
        && runbox.high > b1.up                              // 破顶
        && (k0.open > fib500 || runbox.high > fib500) {     // 自下而上破 fib50%
        let entry  = fib618;                                // 多入场 fib61.8%
        let stop   = (fib382 + fib500) / 2.0;               // 止损 fib 中间位
        let r      = entry - stop;
        let tp     = entry + p.tp_r_multiple * r;           // 止盈 1:2 R
        return Some(EntrySignal {
            side: Long, entry, stop, tp,
            hard_protect: Some(fib382),                     // 入场后不可向下破 fib38.2%
        });
    }
    
    // ===== 延续场景=====
    
    // 场景一：多头延续
    if is_iron_floor(k0, k1, p.tolerance_bps)            // 铁底（统一容差 8bps）
        && (k0.high >= fib236 - p.tolerance_bps/10000*fib236  // 触 fib23.6%
         || k1.high >= fib236 - p.tolerance_bps/10000*fib236)
        && runbox.low >= b1.low {                        // 严格未破 b1.low
        let entry  = fib500;                             // 多入场 fib50%
        let tp     = fib786;                             // 止盈固定 fib78.6%
        let r      = tp - entry;
        let stop   = entry - 2.0 * r;                    // 止损 1:2 R 反推
        return Some(EntrySignal {
            side: Long, entry, stop, tp,
            hard_protect: None,                          // 延续场景无额外硬保护
        });
    }
    
    // 场景三：空头延续
    if is_iron_ceiling(k0, k1, p.tolerance_bps)          // 铁顶（统一容差 8bps）
        && (k0.low <= fib786 + p.tolerance_bps/10000*fib786   // 触 fib78.6%
         || k1.low <= fib786 + p.tolerance_bps/10000*fib786)
        && runbox.high <= b1.up {                        // 严格未破 b1.up
        let entry  = fib500;                             // 空入场 fib50%
        let tp     = fib236;                             // 止盈固定 fib23.6%
        let r      = entry - tp;
        let stop   = entry + 2.0 * r;                    // 止损 1:2 R 反推
        return Some(EntrySignal {
            side: Short, entry, stop, tp,
            hard_protect: None,                          // 延续场景无额外硬保护
        });
    }
    
    None
}
```
