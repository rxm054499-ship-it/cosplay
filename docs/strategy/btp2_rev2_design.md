# BTP2 策略设计文档

> 版本：rev5.2  
> 更新时间：2026-12-12  
> 状态：**设计定案，待实现**  
> 代码位置：`bot-rust/src/strategy/btp2/mod.rs`（决策主实现，离场在 `exit.rs`）、`src/bigbi/backtest/report.py`（报告复刻）  
> 命名约定：`k1` / `k2` = runbox 内第 1、2 根 1m K 线（1 基），对应 `runbox.bars[0]` / `[1]`；`k_now` = runbox 内最新一根**已收盘** 1m K 线。

---

## 一、总体分层（三层严格分离）

BTP2 是**斐波那契箱体趋势入场**策略，纯价格行为驱动（不用 MA/RSI/ADX）。三层**互不混用**：

| 层 | 名称 | 输入 | 时点 | 输出（只回答一件事） |
|---|---|---|---|---|
| **L1** | **前置情景** | 已收盘 5m 箱体（b2） | 已知 | 做**多**还是做**空**（定向） |
| **L2** | **runbox 情景** | runbox 内 k1/k2 与实时价 | 实时 | 当前是**哪种走势形态**（定路径） |
| **L3** | **决策** | L1 方向 × L2 路径 | 实时 | 是否开仓、开在哪（定价） |

| 辅助层 | 输入 | 时点 | 作用 |
|---|---|---|---|
| 振幅统计 | 最近 5 根**已收盘** 5m K 线 | 已知 | 输出 `ref` / `σ`，唯一尺寸来源 |
| 虚拟箱体 V(t) | k1/k2 极值 + `ref` + 实时价 | 实时 | 提供 50% / 38.2% / 61.8% 等分位 |

**核心原则**

1. **三层职责单一**：前置情景**只定方向**，runbox 情景**只定路径**，决策层**只做组合与定价**。任何一层不得越权（例如不得用 runbox 形态去改方向，也不得用前置情景去改分位）。
2. **只用已发生量**：已收盘 k1、k2、`k_now` 与当前价 `last`；禁止用整根 runbox 的极值做触发。
3. **虚拟箱体不是静态值**：每次 tick 由 `V(t)` 重算；越界后只扩不缩，runbox 收盘才完全定型。
4. **先突破、后回踩**：快速突破优先级高于 50% 分位挂单。
5. **逆势不做**：决策方向必须等于前置情景方向。
6. **无状态可重启**：所有量由 `snapshot` 重算。

---

## 二、振幅统计函数

### 2.1 定义

对最近 `n` 根**已收盘 5 分钟 K 线**做周期加权统计。`n` 默认 5。runbox 所在未收盘桶**不参与**。

```
A_i = high_i - low_i                 // 绝对振幅（价格单位）
r_i = A_i / close_i                  // 相对振幅（比例）
w_i = i + 1                          // i = 0 最旧 … n-1 最新（已收盘）
W   = n (n + 1) / 2

mean   = ( Σ w_i · A_i ) / W
std    = sqrt( ( Σ w_i · (A_i - mean)² ) / W )
mean_r = ( Σ w_i · r_i ) / W
std_r  = sqrt( ( Σ w_i · (r_i - mean_r)² ) / W )
```

### 2.2 接口

```rust
pub struct AmpStats {
    pub mean: f64,   // 周期加权平均振幅（价格单位）→ ref
    pub std: f64,    // 周期加权标准差 → σ
    pub mean_r: f64,
    pub std_r: f64,
    pub n: usize,
}

/// closed_bars：已收盘 5m K 线（时间升序）。None = 无数据。
pub fn amp_stats_5m(closed_bars: &[Candle], n: usize) -> Option<AmpStats>;
```

实时更新机制：

- **窗口滚动**：仅已收盘 5m 参与；每根 5m 收盘窗口前移一根，`ref` 立即变化；盘中不因未收盘 bar 的 H/L 抖动漂移。
- 每次调用全量重算（`n = 5`，O(n)），不缓存中间和 → 重启后结果一致。
- `n = 0` 或空切片 → `None` → `WAIT(btp2_amp_insufficient)`，禁止填默认值（AGENTS.md §4）。
- `n = 1` → `std = 0`，合法。

### 2.3 参数依赖

| 输出 | 依赖 | 被谁使用 |
|---|---|---|
| `ref = mean` | `amp_n` | 虚拟箱体初始化高度、未突破时的近侧重算、箱体最小高度 |
| `σ = std` | `amp_n` | 异常放量标注（`vrange > ref + 2σ`）、可用 `ref_eff = ref + σ` 扩展 |
| `mean_r / std_r` | `amp_n` | 跨价位比较、报告展示 |

---

## 三、前置箱体 b2 与方向许可

### 3.1 箱体与铁顶/铁底

5 根连续 1m K 线 = 1 个 5m 箱体（已收盘）；runbox = 当前 5m 桶（1–5 根 1m）。

```rust
fn iron_ceiling(b1, b2, tol_bps = 5) -> bool   // 相邻两箱体上沿 up   价差 ≤ tol_bps（铁顶）
fn iron_floor(b1, b2, tol_bps = 5) -> bool     // 相邻两箱体下沿 low  价差 ≤ tol_bps（铁底）
```

> rev5.3 修正：旧口径「箱体内任意相邻两根 1m 的 high/low 相差 ≤ 5bps」实测 99% 恒真，等于没有过滤；
> 现口径只看**箱体沿**（相邻箱体的 up / low 价差），与「箱体大小」语义一致。

### 3.2 前置扫描（FIFO，最多 5 个已知箱体）

```
lows_rising   = b1.low > b0.low && b2.low > b1.low      // 低点连续抬高
highs_falling = b1.up  < b0.up  && b2.up  < b1.up       // 高点连续降低

ceil_flat  = |b1.up  - b2.up|  ≤ tol && ...              // 铁顶（上沿走平）
floor_flat = |b1.low - b2.low| ≤ tol                     // 铁底（下沿走平）

collapse   = ceil_flat && floor_flat
super_up   = lows_rising   && ceil_flat
super_down = highs_falling && floor_flat
bull_cont  = lows_rising   && b2.up  > b1.up             // 多延续
bear_cont  = highs_falling && b2.low < b1.low            // 空延续
```

优先级 `Collapse → SuperUp → SuperDown → BullCont → BearCont`；无命中 → `Flat`。
低点抬高但上沿掉头（既不走平也不继续抬高）→ `Flat`（不定向）。

### 3.3 前置情景（L1，由 b2 结论得出）

**前置情景只由前置扫描的 `bg.kind` 决定**（已知量），共四种 + 无情景。**它只回答方向，不回答形态、不回答价位。**

| 前置情景 | bg.kind | b2 形态 | 方向 |
|---|---|---|---|
| **一·多延续** | BullCont | 低点抬高 + 上沿继续抬高 | 多 |
| **二·空衰竭** | SuperDown | 高点降低 + 下沿走平（铁底） | 多 |
| **三·空延续** | BearCont | 高点降低 + 下沿继续降低 | 空 |
| **四·多衰竭** | SuperUp | 低点抬高 + 上沿走平（铁顶） | 空 |
| **无前置情景** | Flat / Collapse | 无命中 / 相邻两箱上下沿都走平 | 不定向 |

**约束**

- 决策方向必须等于前置情景方向（逆势不做）。
- `无前置情景` 时只允许"越界"路径的快速突破，方向取突破 K 线阴阳（见 6.2）。
- `Collapse` 不出信号。
- 前置情景**不得**用 runbox 内部数据修正，也不得因 runbox 形态改变。

---

## 四、虚拟箱体 V(t)

**定义**：虚拟箱体不是初始化后写死的静态区间，而是每个 tick 由函数 `V(t) = (vlow, vup)` 重算的动态区间；上下沿由"k1/k2 极值 + 实时价 + 振幅参数"共同推导。越界后只扩不缩，**runbox 收盘才完全定型**（4.4）。

### 4.1 初始化（bars ≥ 2）

```
vup0  = max(k1.high, k2.high)
vlow0 = min(k1.low,  k2.low)
```

`runbox.bars.len() < 2` → `WAIT(btp2_runbox_short)`。

过窄校正（两根 1m 极值天然偏窄）：

```
if vup0 - vlow0 < VBOX_MIN_RATIO × ref:        // 默认 0.382
    mid = (vup0 + vlow0) / 2
    vup = mid + ref / 2;  vlow = mid - ref / 2
else:
    vup = vup0;           vlow = vlow0
```

### 4.2 突破判定（逐 bar 独立判定，用振幅）

`k1`、`k2` **各自独立**判定，不分主次、不互相取消：

```
k1 时刻：k1.high > vup → 上破(k1)   |  k1.low < vlow → 下破(k1)
k2 时刻：k2.high > vup → 上破(k2)   |  k2.low < vlow → 下破(k2)
```

- **任一根在它自己的时刻触及边界即算突破**（不要求收盘站上/站下）。
- **k1 越界不排除 k2 继续越界**：k2 可能破得更深，k2 的越界同样成立，并继续刷新边界极值（4.4）。
- 两根都未越界 → 进入 4.3 近侧重算。

### 4.3 未突破 → 用振幅重算近侧沿

条件：`k1` 与 `k2` 均未越界。

```
dist_up = vup - last            // 现价到上沿距离
dist_dn = last - vlow           // 现价到下沿距离

if dist_dn <= dist_up:          // 价格靠近底部
    vlow = vup - ref_eff        // 上沿作为顶部参考，用振幅反推下沿
else:                           // 价格靠近顶部
    vup  = vlow + ref_eff       // 下沿作为底部参考，用振幅反推上沿

ref_eff = ref                   // 默认；波动放大时可用 ref + σ
```

重算后若 `last` 落到新边界之外（价格已实际越界）→ 立即进入 4.4 实时刷新。

高度保险（仅 limiting）：若 `vup - vlow < VBOX_MIN_RATIO × ref`，以 `mid = (vup+vlow)/2` 重置为 `ref` 高度。

### 4.4 越界后的边界：实时刷新 → 收盘定型

**runbox 未收盘没有"完全定型"资格**：未收盘期间边界每 tick 用实时极值刷新（provisional），runbox 收盘（5 根 1m 齐）后才锁死（final）。

**阶段 A · 未收盘（实时，每 tick 重算）**

```
break_dir = Up   if 任一根上破（k1 或 k2）
break_dir = Down if 任一根下破（k1 或 k2）

vup  = max(vup,  k1.high, k2.high, last)   // 只扩不缩：k1、k2 的越界极值都算
vlow = min(vlow, k1.low,  k2.low,  last)
```

- 允许后续 tick 把越界极值刷新得更大（上破）或更小（下破）——这是"实时"的含义。
- **不允许回拉/收缩**：下沿不会因为价格上冲而上移，上沿不会因为价格下挫而下移。
- 分位 `vf*` 随边界实时变化，因此同一 runbox 内的分位可能逐 tick 更新。

**阶段 B · runbox 收盘（完全定型）**

```
vup  = runbox 最终最高价   if break_dir = Up
vlow = runbox 最终最低价   if break_dir = Down
此后本 runbox 结束，不再产生新信号；分位作为该 runbox 的最终记录。
```

语义：越界是**实时事件**（未收盘即可触发入场），但**箱体的最终形态只由 runbox 收盘决定**；盘中任何"定型"都只是实时快照，不是终值。

### 4.5 分位

`R = vup - vlow`（未收盘为实时高度，收盘后为最终高度）

```
vf0 = vlow;  vf236 = vlow + 0.236R;  vf382 = vlow + 0.382R
vf50 = vlow + 0.500R;  vf618 = vlow + 0.618R
vf786 = vlow + 0.786R;  vf100 = vup
```

#### 4.5.1 三个确定性等级

| 等级 | 判定 | 效力 |
|---|---|---|
| **Snapshot（临时快照）** | 盘中 `last` 触及/接近某分位，但**未贯穿 500 分位** | ❌ 不作数，仅标注 |
| **提前确认（EarlyConfirm）** | 盘中 `last` **贯穿当前最实时箱体的 `vf50`** | ✅ 有效结论，立即生效 |
| **最终确认（FinalConfirm）** | **runbox 收盘**，边界按 4.4 阶段B 定终值 | ✅ 最终结论，覆盖提前确认 |

**核心规则**

- 盘中**贯穿最实时箱体的 500 分位 → 提前确认**，不必等收盘。
- **runbox 收盘 → 最终确认**，箱体边界与分位取终值。
- 两者都有效：提前确认给出可用结论，最终确认是终局；收盘后若终值与提前确认不一致，以**最终确认为准**并记录差异。

未贯穿 500 之前，盘中触及任何其它分位（236 / 382 / 618 / 786）都只是 Snapshot，仅用于报告标注。

#### 4.5.2 确认判据

```
① 提前确认（每 tick）
   cross_up   = prev_last <= vf50 且 last > vf50   → 向上贯穿 → 方向 = 多
   cross_down = prev_last >= vf50 且 last < vf50   → 向下贯穿 → 方向 = 空
   vf50 取"最实时箱体"的值：每 tick 按第四节重算，不缓存旧值
   prev_last：上一 tick 的 last；首 tick 用 k1.open

② 最终确认（runbox 收盘）
   边界 = 4.4 阶段B 的终值 → 分位重算 → 写入 final_fib
```

- 一旦 `cross_up / cross_down` 成立 → 进入**提前确认**，本 runbox 内不回退。
- 贯穿后箱体继续按 4.4 刷新（只扩不缩），`vf50` 可能移动，但已成立的提前确认不受影响。
- runbox 收盘时无条件进入**最终确认**。

#### 4.5.3 状态流转

```
                     贯穿最实时箱体 vf50               runbox 收盘
Snapshot ──────────────────────────────→ 提前确认 ──────────────→ 最终确认
    │                                        │
    │ 未贯穿：所有分位只是标注                 │ 边界继续实时刷新，确认结论不变
    └────────────────────────────────────────┴──→ runbox 收盘（未贯穿）→ 最终确认（无提前结论）
```

- 没有"待确认"这一档：满足贯穿条件的当下就是**提前确认**。
- 未贯穿也能走到**最终确认**，只是没有提前结论可用。

#### 4.5.4 示例（下跌 → 反弹贯穿 500 → 提前确认 → 收盘最终确认）

前提：行情开盘即进入下跌趋势；按 4.3 规则推断的箱体下沿为 `vlow`。

| 阶段 | 价格行为 | 状态 |
|---|---|---|
| k3 | 下跌至规则推断的下沿 `vf0` | 未贯穿 500 → **Snapshot** |
| k4 盘中 | 反弹，`last` 由 `vf50` 下方穿到上方（`cross_up`） | **提前确认**，方向 = 多 |
| k4 收盘 | 收盘落在实时箱体 `vf618` 附近 | **最终确认**：边界定终值，分位按终值重算；记录提前确认与终值的差异 |

注意：收盘落在 618 **不是**提前确认条件——提前确认在贯穿 500 的那一 tick 就已成立；收盘只做最终确认。

#### 4.5.5 边界与禁止项

1. **只认 500 分位**：贯穿 236 / 382 / 618 / 786 都不构成确认，最多是 Snapshot。
2. **用最实时箱体**：`vf50` 必须用当前 tick 重算的值，不得复用上一 tick 或收盘后的旧值。
3. **提前确认不回退**：贯穿后价格回落甚至反向，提前确认结论不变；反向只按 5.4 失效处理。
4. **最终确认优先**：runbox 收盘终值与提前确认不一致时，以最终确认为准，并记录差异。
5. **禁止事后追单**：确认只影响分位结论与记录，不回溯修改已发信号、不补单（AGENTS.md §3）。
6. **与触发的关系**：路径 B（50% 挂单）本来就以穿越 `vf50` 为条件，与提前确认同源；路径 A（越界贴价）可先于确认发生，两者互不阻塞。

---

## 五、决策层（L3：前置情景 × runbox 情景）

### 5.0 优先级总表

| 序 | 规则 | 条件 | 动作 |
|---|---|---|---|
| P0 | 数据/参数门 | 数据不足、`amp=None`、`bars<2` | `WAIT`，终止 |
| P1 | **前置情景定向（L1）** | 3.3；`Collapse` → WAIT | 得到唯一允许方向 |
| P2 | **runbox 情景定路径（L2）** | 第六节 | 得到当前形态与可用路径 |
| P3 | 箱体刷新/重算 | 4.2–4.4 | 更新 `V(t)` |
| **P4** | **决策组合** | 5.1 组合矩阵 | 命中即出信号 |
| P5 | 失效/去重 | 5.4 / 5.5 | 撤单、跳过 |

### 5.1 决策矩阵（L1 × L2 全组合，无遗漏）

**方向只来自 L1，路径只来自 L2；两者交叉查表，命中才出信号。** 下表覆盖全部 5×7 组合。

| L1 前置情景（方向） | L2 越界·上破 | L2 越界·下破 | L2 中位回归·先阴后阳 | L2 中位回归·先阳后阴 | L2 斜向上 | L2 斜向下 | L2 未定 |
|---|---|---|---|---|---|---|---|
| **一·多延续**（多） | 贴价多 `last` | 不做 | 挂多 `vf50` | 不做 | 挂多 `vf50` | 不做 | 不做 |
| **二·空衰竭**（多） | 贴价多 `last` | 不做 | 挂多 `vf50` | 不做 | 挂多 `vf50` | 不做 | 不做 |
| **三·空延续**（空） | 不做 | 贴价空 `last` | 不做 | 挂空 `vf50` | 不做 | 挂空 `vf50` | 不做 |
| **四·多衰竭**（空） | 不做 | 贴价空 `last` | 不做 | 挂空 `vf50` | 不做 | 挂空 `vf50` | 不做 |
| **无前置情景** | 贴价多 `last`（须阳线） | 贴价空 `last`（须阴线） | 不做 | 不做 | 不做 | 不做 | 不做 |
| **Collapse** | 不做 | 不做 | 不做 | 不做 | 不做 | 不做 | 不做 |

**查表规则**

1. 先定 L1：四种前置情景 → 方向唯一；`Flat` → 不定向；`Collapse` → 全列不做。
2. 再定 L2：按 6.1 顺序判定（越界 → 中位回归 → 斜向上 → 斜向下 → 未定），**只取第一个成立的形态**。
3. 查表取值：贴价多/空（`entry = last`）、挂多/空（`entry = vf50`）或不做。
4. **阴阳一致性**：越界路径要求触发 bar 的阴阳与突破方向一致（上破须阳、下破须阴）；不一致则整格降级为"不做"（无前置情景尤其依赖这条）。
5. **不做即终止**：整格为"不做"时本 tick 直接 `WAIT`，不得改走另一条路径。

**等价表述**：L1 = 多 ⇒ 只有"越界上破 / 中位回归·先阴后阳 / 斜向上"三格可做；L1 = 空 ⇒ 只有"越界下破 / 中位回归·先阳后阴 / 斜向下"三格可做；其余组合一律不做。

**查表伪代码**

```rust
let l1 = match bg.kind {                       // L1：只出方向
    BullCont | SuperDown => Some(Side::Long),
    BearCont | SuperUp   => Some(Side::Short),
    Flat                 => None,              // 不定向，仅越界可做
    Collapse             => { trace.push(WAIT); return; }
};

let l2 = classify_runbox_form(...);            // L2：只出形态（6.1 顺序，取第一个成立）
let act = DECISION_MATRIX[l1][l2];             // 5.1 查表
match act {
    Act::None                  => trace.push(WAIT),
    Act::Market(side)          => emit_signal(side, last, ...),   // 路径 A 贴价
    Act::LimitAt50(side)       => emit_signal(side, vf50, ...),   // 路径 B 挂 500
}
```
- 同一 runbox 内 L1 方向不变时，同向只发一次（5.5）。

### 5.2 双路径细则

**路径 A · 越界（快速突破）** — 优先级最高：

```
条件（k1、k2 各自在各自时刻判定）：
  k1.high > vup  → 上破，触发bar = k1
  k1.low  < vlow → 下破，触发bar = k1
  k2.high > vup  → 上破，触发bar = k2      // k1 破过也照样判：k2 可继续破
  k2.low  < vlow → 下破，触发bar = k2
  或（仅当 L1 ≠ 无前置情景）触发bar 收盘落在 b2 箱体外：
      上破：close > b2.up      下破：close < b2.low
```

- 每个 bar 在自己的时刻独立触发；k2 继续越界仍成立，仅被 5.5 去重。
- 无前置情景时**只认虚拟箱体**，不检查 b2。
- 方向 = 触发 bar 阴阳，且必须与 L1 一致（无前置情景除外）。
- `entry = last`（贴价），止损 = 当前 `vf50`，长影回收过滤（5.6）生效。

**路径 B · 穿越 50% 挂单**：

```
条件：k1、k2 均未越界（4.3 已重算箱体）
      且 last 穿越 vf50（与上一次判定分处两侧）
      且 k_now 阴阳 = L1 方向（阳→多，阴→空）
      且 非长影回收（5.6）

动作：多 entry = vf50（等回踩）；空 entry = vf50（等反弹）
```

- 委托价 = **50% 分位对应价位**（不是 38.2%/61.8%）。
- 若 `|last − vf50| > 0.382R`（回踩概率过低）→ 本 tick 不挂，等回到 `0.382R` 以内。

### 5.4 失效（按 L1 + L2 取值）

**失效不是全局阈值**：方向归属看 L1（前置情景），叠加条件看 L2（runbox 情景）。

**按 L1 决定失效位**

| 前置情景 | 信号方向 | 失效条件（本 runbox 内不再挂单） |
|---|---|---|
| 一·多延续 | 多 | `last < vf0 − VBOX_STOP_EXT × R`（跌破箱体下沿） |
| 二·空衰竭 | 多 | 同上 |
| 三·空延续 | 空 | `last > vf100 + VBOX_STOP_EXT × R`（涨破箱体上沿） |
| 四·多衰竭 | 空 | 同上 |
| 无前置情景 | 越界方向 | 价格收回箱内：多 `last < vup` / 空 `last > vlow`（假突破） |

**按 L2 叠加失效条件**

| runbox 情景 | 叠加失效 |
|---|---|
| 中位回归 | 多单反向跌回 `vf50` 下方 / 空单反向涨回 `vf50` 上方 → 失效 |
| 越界 | 维持贴价单，按上表 L1 失效位 |

**L1 切换即失效**：前置情景由多向（一/二）切成空向（三/四，或反之）→ 方向翻转，旧信号立即撤单，不等价格触发阈值。

**反向确认**：反向信号必须先命中对应失效条件才允许发出（配合 5.5 去重）。

### 5.5 去重

同一 runbox 内同方向只发一次信号（对比上一次信号的 `side`）；k1、k2 先后越界只算一笔，但**两次越界的极值都用于刷新边界**（4.4）。反向信号须先满足 5.4 失效。

### 5.6 长影回收过滤

判定对象 = 触发 K 线：

```
body   = |close - open|
shadow = (high - low) - body
长影   = shadow > SHADOW_BODY_RATIO × body        // 默认 1.0
回收   多：close <= vf50    空：close >= vf50

若 长影 && 回收 → 撤单，不入场（假突破）
```

---

## 六、runbox 情景（L2：实时形态，只定路径）

### 6.1 定义

**runbox 情景 = runbox 内部正在形成的走势形态**，全部由 runbox 的 k1/k2 与实时价判定，**不掺入前置情景、不输出方向**。

```
open1  = k1.open
c1     = k1.close
c2     = k2.close
tol_mid = SC2_MID_TOL × R          // 默认 0.10
```

判定顺序：**越界 → 中位回归 → 斜向上 → 斜向下**（前者优先）。

| runbox 情景 | 条件 | 含义 | 可用路径（L3 取用） |
|---|---|---|---|
| **越界·上破** | `k1.high > vup` 或 `k2.high > vup`；或（有前置情景时）触发bar 收盘 `> b2.up` | 开盘向上脱箱 | 贴价多 |
| **越界·下破** | `k1.low < vlow` 或 `k2.low < vlow`；或（有前置情景时）触发bar 收盘 `< b2.low` | 开盘向下脱箱 | 贴价空 |
| **中位回归·先阴后阳** | `\|open1 − vf50\| ≤ tol_mid` 且 `\|last − vf50\| ≤ tol_mid` 且 `c1 < open1 && c2 > c1` | 先下探后回升至 50% | 50% 挂多 |
| **中位回归·先阳后阴** | 同上，且 `c1 > open1 && c2 < c1` | 先上冲后回落至 50% | 50% 挂空 |
| **斜向上** | `c2 > open1 && last >= vf50 && k2.low >= k1.low` | 单边推升、低点抬高 | 50% 挂多 |
| **斜向下** | `c2 < open1 && last <= vf50 && k2.high <= k1.high` | 单边下压、高点降低 | 50% 挂空 |
| **未定** | `bars < 2` 或均不满足 | — | 不做（`btp2_sc0_undefined`） |

### 6.2 边界

1. **只定路径**：本节的输出是"当前形态 + 可用路径"，**绝不定方向**；方向只在 3.3（L1）。
2. **形态可随 runbox 推进变化**（例如先斜向上、后越界），以当前 tick 判定为准；已发出的信号按 5.4 失效。
3. **形态与前置情景相反时不做**：例如 L1=空，L2=斜向上 → 5.1 矩阵直接判"不做"。

---

## 七、止损与止盈

### 7.1 基准量

```
R      = vup − vlow                      // 虚拟箱体高度（未收盘为实时值）
vf50   = vlow + 0.500 × R
risk   = |entry − stop|                  // 单笔风险（价格单位）
```

全部价位都以 `R` 为单位表达，换币种/换周期无需改公式。

### 7.2 止损（按路径分）

| 路径 | 方向 | 入场 `entry` | 止损 `stop` | 风险 `risk` |
|---|---|---|---|---|
| **A 越界贴价** | 多 | `last`（上破时） | **`vf50`** | `entry − vf50`（≈0.5R） |
| **A 越界贴价** | 空 | `last`（下破时） | **`vf50`** | `vf50 − entry`（≈0.5R） |
| **B 50% 挂单** | 多 | `vf50` | **`vf0 − VBOX_STOP_EXT × R`** | `0.5R + 0.166R = 0.666R` |
| **B 50% 挂单** | 空 | `vf50` | **`vf100 + VBOX_STOP_EXT × R`** | `0.5R + 0.166R = 0.666R` |

```
路径 A 多：stop = vlow + 0.500R
路径 A 空：stop = vlow + 0.500R
路径 B 多：stop = vlow − 0.166R          // 箱体下沿外扩
路径 B 空：stop = vup  + 0.166R          // 箱体上沿外扩
```

**为什么路径 A 用 `vf50`**：贴价单是在越界瞬间进的，价格已在箱体外；若再放箱体对侧外，风险会随越界深度失控。回到 50% 说明突破已被吞掉，直接认错。

**为什么路径 B 用箱体对侧外扩**：挂 500 是等回踩的结构单，止损必须让过整个箱体下沿（多）/上沿（空）+ 缓冲，避免被插针扫掉。

### 7.3 止盈

统一按 **风险倍数** 外推，不设固定目标位：

```
多：tp = entry + TP_R_MULTIPLE × (entry − stop)
空：tp = entry − TP_R_MULTIPLE × (stop − entry)
TP_R_MULTIPLE = 2.0        // 即 2R
```

代入后（以 R 计价的绝对值，便于核对）：

| 路径 | 方向 | entry | stop | tp（2R） |
|---|---|---|---|---|
| A | 多 | `last` | `vlow+0.5R` | `last + 2×(last − vlow − 0.5R)` |
| A | 空 | `last` | `vlow+0.5R` | `last − 2×(vlow + 0.5R − last)` |
| B | 多 | `vlow+0.5R` | `vlow−0.166R` | `vlow + 1.832R` |
| B | 空 | `vlow+0.5R` | `vup + 0.166R` | `vlow − 0.832R` |

### 7.4 定价校验（fail closed）

| 检查 | 处理 |
|---|---|
| `risk <= 0`（止损在错误一侧） | 不发信号，记 `btp2_bad_risk` |
| `risk > MAX_RISK_RATIO × R`（默认 0.75R） | 不发信号，记 `btp2_bad_risk` |
| ` tp <= entry`（多）/ `tp >= entry`（空） | 不发信号，记 `btp2_bad_tp` |
| `R <= 0` 或 `R` 非有限值 | `WAIT`，记 `btp2_bad_vbox` |

### 7.5 发出后冻结

- 信号发出时按**当时的** `V(t)` 算定 `entry / stop / tp`，写入 Signal 后**不再随箱体重算而改变**（AGENTS.md §3 无状态可重启）。
- 盘中边界继续刷新只影响**后续新信号**，不回改已发信号。
- 价格触及 `stop` → 按 5.4 失效撤单/平仓；触及 `tp` → 止盈。

### 7.6 参数

```jsonc
{
  "vbox_stop_ext": 0.166,   // 路径 B 止损：箱体沿外扩（× R）
  "tp_r_multiple": 2.0,     // 止盈风险倍数
  "max_risk_ratio": 0.75    // 单笔风险上限（× R），超过即拒绝
}
```

```rust
Signal {
    symbol, side, entry_price: Some(entry), stop_loss: Some(stop), take_profit: Some(tp),
    confidence: 0.8, source: "btp2",
    reason: "btp2_dec_long" | "btp2_dec_short",
    ts_ms: trigger_ts, stack_weight: 1.0,
}
```

---

## 八、决策链时序

```
calc_symbol(snapshot, sym, params):
 ① 参数/数据校验、warmup                    ── 不足 → WAIT
 ② amp = amp_stats_5m(已收盘 5m, amp_n=5)    ── None → WAIT(amp_insufficient)
 ③ boxes = collect_known_boxes(now)

 // ── L1 前置情景（已知，只定方向）──
 ④ bg = scan_iron_background(boxes)          // → 一/二/三/四 或 Flat/Collapse
 ⑤ bg.kind == Collapse → WAIT；否则得到 l1_dir ∈ {多, 空, 无}

 ⑥ runbox = get_running_box(now)            ── bars<2 → WAIT(runbox_short)
 ⑦ V = build_vbox(k1, k2, ref, last)        // 4.1 初始化/校正

 // ── L2 runbox 情景（实时，只定路径）──
 ⑧ 突破判定（k1/k2 各自时刻独立判定）→ 越界 → 4.4 实时刷新边界；都未越界 → 4.3 近侧重算
 ⑨ l2_form = 越界 / 中位回归(先阴后阳|先阳后阴) / 斜向上 / 斜向下 / 未定
 ⑩ 分位确定（4.5）：未贯穿 vf50 → Snapshot；贯穿 → 提前确认；runbox 收盘 → 最终确认

 // ── L3 决策（方向 × 路径）──
 ⑪ 查 5.1 组合矩阵：l1_dir 与 l2_form 同向 → 出信号；不同向 → WAIT
      越界 → 路径 A（entry = last）
      其余 → 路径 B（entry = vf50）
 ⑫ 5.4 失效 / 5.5 去重 / 5.6 长影回收
 ⑬ trace：有信号贴 L1 情景 reason + L2 形态 reason；否则 btp2_wait
```

---

## 九、参数配置

```jsonc
{
  "btp2": {
    "enabled": true,

    "amp_n": 5,               // 振幅统计根数（已收盘 5m），周期加权
    "atr_n": 30,              // 1m ATR 周期（b2 最小振幅校验）
    "min_atr_ratio": 1.0,     // b2 最小振幅（× 1m ATR）

    "vbox_min_ratio": 0.382,  // 箱体最小高度 = ratio × ref
    "vbox_stop_ext": 0.166,   // 路径 B 止损：箱体沿外扩（× R）
    "shadow_body_ratio": 1.0, // 长影判据：影线 > ratio × 实体
    "sc2_mid_tol": 0.10,      // 中位回归形态容差（× R）
    "max_risk_ratio": 0.75,   // 单笔风险上限（× R），超过即拒绝

    "tolerance_bps": 5.0,
    "warmup_boxes": 2,
    "tp_r_multiple": 2.0      // 止盈风险倍数（2R）
  }
}
```

**参数依赖链**

```
amp_n      → ref, σ
ref        → 箱体初始化高度（<0.382ref 校正）、未突破近侧重算、高度保险
R(vf 区间) → 全部分位（236/382/500/618/786）、止损缓冲、长影回收的价差阈值；vf50 同时是分位确认线（4.5）
```

---

## 十、Reason 常量

| 常量 | 值 | 说明 |
|---|---|---|
| REASON_WAIT | `btp2_wait` | 无信号 |
| REASON_AMP_INSUFFICIENT | `btp2_amp_insufficient` | 已收盘 5m 不足 |
| REASON_RUNBOX_SHORT | `btp2_runbox_short` | runbox 不足 2 根 |
| REASON_BAD_RISK | `btp2_bad_risk` | 止损距离异常 |
| REASON_DEC_LONG / SHORT | `btp2_dec_long` / `btp2_dec_short` | 信号 |
| REASON_SC1 | `btp2_sc1_long_cont` | 场景一·多延续（BullCont → 多） |
| REASON_SC2 | `btp2_sc2_short_exh` | 场景二·空衰竭（SuperDown → 多） |
| REASON_SC3 | `btp2_sc3_short_cont` | 场景三·空延续（BearCont → 空） |
| REASON_SC4 | `btp2_sc4_long_exh` | 场景四·多衰竭（SuperUp → 空） |
| REASON_FORM_* | `btp2_form_slope_up` / `_mid_return_yang_yin` / `_mid_return_yin_yang` / `_slope_down` / `_breakout` | runbox 形态标注（不影响方向） |
| REASON_SC0 | `btp2_sc0_undefined` | runbox 情景未定（L2 不成立） |
| REASON_FIB_SNAPSHOT | `btp2_fib_snapshot_<vf>` | 未贯穿 500，分位仅为临时快照（trace） |
| REASON_FIB_EARLY | `btp2_fib_early_confirm` | 盘中贯穿最实时 vf50 → 提前确认 |
| REASON_FIB_FINAL | `btp2_fib_final_confirm` | runbox 收盘 → 最终确认 |

---

## 十一、与 rev5.1 的差异

| 项 | rev5.1 | rev5.2 |
|---|---|---|
| 分层 | 场景/决策混在一层 | **L1 前置情景（定向）/ L2 runbox 情景（定路径）/ L3 决策（组合+定价）三层分离** |
| 箱体性质 | 初始化 + 回拉 | **实时函数 V(t)**：未破则按靠近侧用 `ref` 重算近侧 |
| 定型时机 | 越界即冻结到 runbox 结束 | **未收盘只做实时刷新（只扩不缩），runbox 收盘才完全定型** |
| 突破判据 | 收盘价越界 | **振幅（high/low）越界**即算；**k1、k2 各自独立触发**（k2 可继续破） |
| Flat 处理 | 不区分 | **快速突破只认虚拟箱体，不参考 b2** |
| 入场价 | 38.2% / 61.8% | **50% 分位**（路径 B）；越界为贴价（路径 A） |
| 分位确定性 | 无分级 | **Snapshot / 提前确认（贯穿 500）/ 最终确认（runbox 收盘）** 三级 |
| 失效判定 | 全局固定阈值 | **L1 定失效位 + L2 叠加**（一/二/三/四/无情景各不相同） |
| 优先级 | 未显式 | **P0–P5 显式表**（路径 A 越界 > 路径 B 挂单） |
| 风险上限 | `0.5R` | `0.75R`（路径 B 结构性止损约 0.666R） |

---

## 十二、待实现清单

| # | 任务 | 影响 | 优先级 |
|---|---|---|---|
| 1 | `amp_stats_5m`：已收盘 5m、周期加权均值/标准差 | 尺寸来源 | P0 |
| 2 | `build_vbox`：初始化 / 近侧重算 / 越界实时刷新 / 收盘定型 | 决策价位 | P0 |
| 3 | 突破判定：k1、k2 各自时刻独立触发（k2 可继续破，不设"命中即止"） | 主逻辑 | P0 |
| 4 | L1 前置情景四类（多延续/空衰竭/空延续/多衰竭）只输出方向 | 定向 | P0 |
| 5 | L2 runbox 情景四形态（越界/中位回归双子/斜上/斜下）只输出路径 | 定路径 | P0 |
| 6 | L3 决策矩阵（L1 方向 × L2 路径 → 信号），路径 A 贴价 / 路径 B 挂 500 | 主逻辑 | P0 |
| 7 | 删除通道 A/B/C 与 b2 fib 定价 | 单一口径 | P0 |
| 8 | 参数迁移（`amp_n` / `vbox_*` / `shadow_body_ratio` / `sc2_mid_tol`） | 配置一致 | P1 |
| 9 | 分位三级确定（Snapshot / 贯穿 500 提前确认 / runbox 收盘最终确认，终值优先） | 盘中即可给结论，同时保留收盘终值 | P0 |
| 10 | 失效规则按 L1 定失效位 + L2 叠加（含 L1 切换即失效） | 决策与情景绑定 | P0 |
| 11 | `report.py` 同步虚拟箱体、L1/L2 双层标签、分位确定状态 | 可视化 | P1 |
| 12 | 回测复核（rev5.1 vs rev5.2 同段） | 工程铁律 | P0 |
