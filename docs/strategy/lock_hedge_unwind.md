# 锁仓 / 解套设计稿（评审版）

> 状态：**实现中（限价对冲 + 双边回测）**。软减仓、分批锁仓、分批解锁、带失效全平与运行态持久化已落地；
> 回测已支持 `backtest.pos_mode=long_short_mode` 的双边账本。市价对冲白名单、解锁确认根数、再入冷却尚未接入。
> 主策略见 [cos_band_pseudo_martingale.md](cos_band_pseudo_martingale.md)。
> 本文只讨论“已有主仓、出现深度回撤”时的处理，不改变首仓/加仓逻辑。
> 核心立场：**锁仓不是抗单工具；能止损时优先止损，只有在“带仍有效 + 波动大 + 预期回归收益覆盖成本”时才允许部分锁仓。**

---

## 1. 结论先行

我的建议是：

1. **默认不锁全仓**。最多锁主仓的 `50%`，且分两批开。
2. **先减仓，再锁仓**。回撤到软止损先减 `25%`，继续恶化才锁 `50%`；不要一上来就满额对冲。
3. **只在 `long_short_mode` 下锁仓**。净仓模式（`net_mode`）下反向单会直接减少主仓，根本形不成锁仓；净仓模式只能减仓/止损。
4. **带失效不锁仓**。`|z| > fail_z`、结构无效、极值轨被放量击穿时，直接退出；锁仓只适用于“带还成立、但价格走得太深”。
5. **逆势侧仓位不锁**。逆势侧本来就是小仓试错，亏损直接平，不占用锁仓预算。
6. **锁仓前必须过成本门槛**。预期回归收益至少要覆盖 `2×` 锁仓成本（双边手续费 + 滑点 + 资金费），否则锁了也是给交易所打工。
7. **锁仓只能一次**。同一轮持仓周期内不允许“解锁后再锁”，否则会变成无限抗单。
8. **回测没升级前，不要相信锁仓结果**。当前回测需要确认是否支持 long/short 双边账本、双边保证金和双边手续费；否则锁仓回测会失真。

如果只能选一个最稳的方案：**先做“减仓 + 止损”基线，锁仓作为高波动下的可选增强，默认关闭。**

---

## 2. 为什么锁仓容易变成抗单

锁仓表面上把浮亏冻结了，但实际上：

- 双边保证金占用，资金效率下降；
- 双边手续费 + 资金费，时间越久成本越高；
- 主仓与对冲仓方向相反，价格回到中枢时，一边赚一边亏，净收益可能很薄；
- 一旦趋势继续，锁仓只是把“止损”推迟，并没有消除风险；
- 解锁时机比开锁更难，容易在主仓刚回本时过早平掉对冲，然后又反向被套。

所以锁仓的定位应该是：

> **用可控的成本，把“立刻止损”换成“再多等一段时间的期权”；这个期权必须有到期时间、有成本上限、有失效条件。**

---

## 3. 前置约束（不满足就不允许锁仓）

### 3.1 账户与仓位模式

```text
必须满足：pos_mode == long_short_mode
```

- `long_short_mode`：可以同时持有多仓和空仓，反向单是“开对冲仓”，不是平仓。
- `net_mode`：同一 symbol 只有一个净仓，反向单会减少/翻转主仓，**无法锁仓**。
- 净仓模式下只允许：减仓、止损、反手（不推荐）。

### 3.2 阻力带仍有效

```text
structure.valid == true
|z| < fail_z
极值轨未被放量击穿
```

- 带失效时，锁仓等于在破位后继续扛单，禁止。
- 极值轨被放量击穿时，禁止锁仓，直接按 §6.4 退出。

### 3.3 只锁主方向

```text
只允许锁“主方向仓位”（顺 EMA/MACD 的那一侧）
逆势侧仓位：直接平，不锁、不扛、不加
```

### 3.4 只锁一次

同一轮持仓周期内 `lock_used == false` 才允许开锁。开过一次后，无论解锁成功还是失败，都不允许再次锁仓。

### 3.5 保证金与名义上限

```text
锁仓后 gross_margin ≤ max_gross_margin_usdt
锁仓后预计保证金率 ≥ maintenance_safety_factor
```

不满足则拒绝锁仓，改为减仓/止损。

---

## 4. 状态机

```text
NORMAL
  │ 主仓浮亏 ≤ -soft_reduce_roe
  ▼
SOFT_REDUCE
  │ 已减仓 soft_reduce_frac，撤销所有加仓单
  │ 浮亏继续 ≤ -lock_trigger_roe，且 §3 条件满足
  ▼
LOCK_PENDING
  │ 对冲仓分 2 批成交，累计达到 hedge_target
  ▼
LOCKED
  │ 价格回到中枢附近 + 动量收缩
  ▼
UNLOCKING
  │ 先平 50% 对冲，再确认；满足条件后平剩余
  ▼
NORMAL / TAKE_PROFIT

任一状态：
  带失效 / 硬止损 / 趋势反向确认
  → STOPPED（主仓 + 对冲仓一起退出）
  → COOLDOWN
```

状态说明：

| 状态 | 含义 | 允许动作 |
|---|---|---|
| `NORMAL` | 主仓正常持有 | 加仓、TP/SL |
| `SOFT_REDUCE` | 深度回撤，先减仓 | 只减不加，准备锁仓 |
| `LOCK_PENDING` | 对冲仓未建满 | 继续补对冲，不解锁 |
| `LOCKED` | 对冲仓达到目标 | 管理解锁条件 |
| `UNLOCKING` | 分批平对冲 | 只平对冲，不加主仓 |
| `STOPPED` | 认错退出 | 平主仓 + 平对冲 |
| `COOLDOWN` | 冷却 | 不开新仓 |

---

## 5. 触发与动作

### 5.1 软减仓（第一道保护）

```text
触发：primary_roe ≤ -soft_reduce_roe（默认 -8%）
动作：
  1) 撤销所有未成交加仓单
  2) 平掉主仓的 soft_reduce_frac（默认 25%）
  3) 不锁仓，继续观察
```

目的：先降低尾部风险，避免“一到锁仓线就满额对冲”。

### 5.2 锁仓触发

必须同时满足：

```text
1) pos_mode == long_short_mode
2) primary_roe ≤ -lock_trigger_roe（默认 -12%）
3) structure.valid && |z| < fail_z
4) 逆向动量强：
   - 主仓为多：MACD_HIST < 0 且 |HIST| > 0.5×ATR，或 EMA 斜率 < -0.5
   - 主仓为空：镜像
5) ATR_rank ≥ 60（波动足够大，硬止损容易被插针）
6) lock_used == false
7) 预期回归收益 ≥ lock_cost_multiple × 锁仓成本
8) 保证金/名义上限允许
```

不满足 4 或 5：优先按硬止损/减仓处理，不锁仓。

### 5.3 对冲规模

```text
hedge_target = primary_size_after_soft_reduce × hedge_ratio
hedge_ratio 默认 0.50（建议 0.4~0.6）
hedge_target ≤ max_hedge_ratio × primary_size
```

- 只锁剩余主仓的 50%，不是原始主仓的 50%。
- 分两批：
  - 第 1 批 60%：逆向动量最强时开；
  - 第 2 批 40%：价格再走 `0.25×ATR` 或 `unlock_confirm_bars` 后仍未回归时补。
- 对冲仓是**新开反向仓**，不是 `reduce_only`；必须用 `band_hedge` reason。

### 5.4 对冲下单方式

| 方式 | 优点 | 缺点 | 建议 |
|---|---|---|---|
| 限价在 `mark ± 0.1×ATR` | 不吃单、成本低 | 快速行情可能不成交 | 波动正常时用 |
| 限价在 `mark ± 1 tick` | 近似 taker，成交概率高 | 仍是限价，可能滑点 | 默认用 |
| 市价 | 一定成交 | 滑点不可控 | 仅 `band_hedge` 白名单 + `max_slippage_bps` 限制 |

我的建议：

- 默认用**限价在 `mark ± max(1 tick, 0.05×ATR)`**，允许吃单；
- 只有 `ATR_rank ≥ 85` 且逆向动量确认时，才允许 `band_hedge` 市价开仓；
- 当前执行器默认拒绝市价开仓，所以第一版可以先只用限价，避免改执行器契约。

### 5.5 锁仓成本门槛

```text
锁仓成本_bps =
  双边手续费_bps
  + 预计滑点_bps
  + 资金费占用_bps（按预计持仓时长）

预期回归收益_bps = |mark − C| / mark × 10000

要求：预期回归收益_bps ≥ lock_cost_multiple × 锁仓成本_bps
```

- `lock_cost_multiple` 默认 `2.0`。
- 资金费按 `lock_max_bars` 的预计时长折算；如果跨资金费窗口，必须计入。
- 不满足时，锁仓没有正期望，直接减仓/止损。

---

## 6. 解锁与退出

### 6.1 解锁优先级

| 优先级 | 条件 | 动作 |
|---|---|---|
| 1 | 带失效 / `|z| > fail_z` | **全平主仓 + 对冲仓**，不等待 |
| 2 | 硬止损 `primary_roe ≤ -hard_stop_roe` | 全平，不管带是否有效 |
| 3 | 趋势反向确认：EMA20/60 反向交叉 + MACD HIST 扩张 | 先平主仓，再平对冲仓 |
| 4 | 价格回到 `C ± 0.25W`，MACD HIST 连续 `unlock_confirm_bars` 收缩，KDJ 反向交叉 | 平 50% 对冲 |
| 5 | 价格回到 `C`，或主仓回到成本附近 | 平剩余对冲，主仓按 TP 管理 |
| 6 | 锁仓时间 > `lock_max_bars` | 两仓各减 50%；下一周期仍未解决则全平 |

### 6.2 解锁为什么要分批

- 一次性平对冲，如果价格只是假回归，主仓会重新暴露；
- 先平 50%，保留 50% 继续保护，等 `C` 附近确认后再平剩余；
- 如果价格重新走坏，剩余对冲仓还能继续冻结风险。

### 6.3 解锁后的主仓

- 解锁完成后，主仓回到 `NORMAL`，TP/SL 重新挂；
- 不允许在同一周期内再次锁仓；
- 如果主仓已经亏损超过 `hard_stop_roe`，解锁后直接平主仓，不继续持有。

### 6.4 禁止事项

- 带失效后禁止锁仓；
- 逆势侧仓位禁止锁仓；
- 禁止“锁了再加”；
- 禁止对锁定仓再开第二层对冲；
- 禁止用其他币种的保证金来维持锁仓；
- 禁止在 `net_mode` 下尝试锁仓。

---

## 7. 运行时状态与重启

锁仓需要记住三件事：

```text
lock_used        // 本轮是否已经锁过
lock_started_ms  // 锁仓开始时间，用于时间止损
unlock_stage     // 0=未解锁, 1=已平50%, 2=已全平
```

### 7.1 建议的契约

在快照中增加可选字段：

```json
{
  "band_state": {
    "BTC-USDT-SWAP": {
      "cycle_id": "2026-12-01T12:00:00Z",
      "lock_used": true,
      "lock_started_ms": 1764580800000,
      "unlock_stage": 1
    }
  }
}
```

- Python 负责持久化（journal），随快照传给 Rust；
- Rust 只读，不写；交易决策仍由 Rust 做；
- 字段缺失时 **fail closed**：视为 `lock_used=true`，只允许减仓/退出，不允许新开锁仓。

### 7.2 为什么不用 Rust 内部状态

- Rust 必须保持无状态、可重启；
- 交易所只保存“当前持仓/挂单”，不保存“是否锁过”；
- 如果状态丢失后允许重新锁仓，会变成无限锁仓抗单；
- 所以状态放在快照里，丢失时选择“不再锁”的保守分支。

---

## 8. 与现有四层架构的落点

锁仓不属于 Entry，也不属于 Ladder；建议新增一个 **Management 层**：

```text
features → structure → entry → ladder → risk
                              ↘
                            management（持仓后生命周期）
```

### 8.1 新增模块

```text
bot-rust/src/management/
  mod.rs          // 状态机 + 动作枚举
  lock.rs         // 锁仓触发/规模/成本
  unlock.rs       // 解锁分批/时间止损
```

### 8.2 接口建议

```rust
pub enum ManagementAction {
    Hold,
    CancelEntries { reason: String },
    Reduce { side: Side, size: f64, reason: String },
    OpenHedge { side: Side, size: f64, price: f64, reason: String },
    CloseHedge { side: Side, size: f64, price: f64, reason: String },
    CloseAll { reason: String },
    MoveStop { side: Side, price: f64 },
}

pub trait PositionManager {
    fn manage(
        &self,
        features: &FeatureSet,
        structure: &MarketStructure,
        position: &PositionView,
        hedge: Option<&HedgeView>,
        state: &BandRuntimeState,
        params: &ResistanceBandParams,
    ) -> Vec<ManagementAction>;
}
```

- `PositionManager` 不读 K 线、不算指标；
- `OpenHedge` / `CloseHedge` 由 orchestrator 转成 `OrderIntent`；
- risk 层继续负责保证金/名义检查；
- 回测和实盘共用同一个 manager。

### 8.3 执行器需要的能力

| 能力 | 当前状态 | 需要做什么 |
|---|---|---|
| `algo_tp` / `algo_sl` | 已支持 | 不需要改 |
| 限价开对冲仓 | 已支持 | 用 `band_hedge` reason + `clOrdId` |
| 市价开对冲仓 | 默认拒绝 | 若要高波动锁仓，需显式白名单 `band_hedge` |
| 净仓/长空模式识别 | 已有 `pos_mode` | 锁仓前强制检查 `long_short_mode` |
| 双边保证金/手续费 | 执行器支持 | 回测需确认/升级 |

---

## 9. 回测要求（非常重要）

锁仓回测如果仍用净仓账本，结果不可信。必须满足：

1. **多空双边持仓账本**：同一个 symbol 可以同时有 long 和 short，不能净额抵消；
2. **双边保证金**：主仓 + 对冲仓分别占用；
3. **双边手续费**：开锁、解锁、止损都要计费；
4. **资金费**：按持仓方向和资金费窗口计入；
5. **对冲成交模拟**：限价单按穿越成交，市价单按滑点上限成交；
6. **时间止损**：按 1m 时间推进，不能只在 K 线收盘检查；
7. **状态回放**：`lock_used / unlock_stage` 必须随回测时间推进，不能每根 K 线重置。

### 9.1 对照组

| 组 | 策略 | 目的 |
|---|---|---|
| A | 只止损，不锁仓 | 基线 |
| B | 软减仓 + 只止损 | 验证减仓是否足够 |
| C | 软减仓 + 锁 50% | 验证锁仓增量 |
| D | 软减仓 + 锁 60% | 验证锁仓比例 |
| E | 锁仓但无成本门槛 | 验证成本门槛是否必要 |

### 9.2 通过标准

- C/D 的最大回撤显著低于 A；
- C/D 的净收益在扣除双边成本后仍不低于 A；
- 锁仓次数、平均锁仓时长、解锁成功率可解释；
- 参数 ±20% 扰动下结论不翻转；
- 如果 C/D 打不过 A，默认关闭锁仓，只保留软减仓 + 止损。

---

## 10. 参数表（建议初值）

| 参数 | 默认 | 说明 |
|---|---|---|
| `soft_reduce_roe` | 8.0 | 软减仓触发（ROE%） |
| `soft_reduce_frac` | 0.25 | 软减仓比例 |
| `lock_trigger_roe` | 12.0 | 锁仓触发（ROE%） |
| `hedge_ratio` | 0.50 | 对冲剩余主仓比例 |
| `max_hedge_ratio` | 0.60 | 对冲上限 |
| `lock_slices` | 2 | 对冲批数 |
| `lock_slice_1_frac` | 0.60 | 第一批比例 |
| `lock_add_atr` | 0.25 | 第二批追加距离（×ATR） |
| `lock_cost_multiple` | 2.0 | 预期收益 / 锁仓成本 |
| `max_lock_slippage_bps` | 15 | 市价锁仓滑点上限 |
| `unlock_confirm_bars` | 2 | 解锁确认根数 |
| `unlock_1_frac` | 0.50 | 第一批解锁比例 |
| `lock_max_bars` | 60 | 锁仓最长持仓（1m） |
| `hard_stop_roe` | 18.0 | 硬止损（ROE%） |
| `reentry_cooldown_s` | 900 | 退出后冷却 |
| `max_lock_attempts` | 1 | 每轮最多锁仓次数 |

---

## 11. 必须覆盖的测试

1. `net_mode` 下拒绝锁仓，只允许减仓/止损；
2. `long_short_mode` 下对冲仓方向正确（多仓被套 → 开空对冲）；
3. 软减仓只执行一次，不重复减；
4. 锁仓触发后 `lock_used=true`，同周期不再锁；
5. 对冲分两批，第二批未成交不进入 `LOCKED`；
6. 解锁先平 50%，确认后才平剩余；
7. 带失效时全平主仓 + 对冲仓；
8. 时间止损触发后两仓各减 50%；
9. 成本门槛不满足时拒绝锁仓；
10. 状态缺失时 fail closed，不再新开锁仓；
11. 回测双边账本、双边手续费、资金费正确；
12. 重启后根据快照恢复 `LOCKED/UNLOCKING`。

---

## 12. 我的最终意见

- 锁仓可以做，但**不要作为默认救仓手段**；它是高波动下的可选项，不是常规路径。
- 先做“软减仓 + 止损”基线，再评估“部分锁仓”是否能带来更好的回撤/收益比。
- 净仓模式直接放弃锁仓，避免语义错误。
- 锁仓必须绑定成本门槛和失效条件，否则一定退化成抗单。
- 回测不升级双边账本之前，锁仓结果只能当参考，不能作为上线依据。

---

## 13. 实施顺序建议

1. `Management` 层骨架 + `net_mode` 拒绝锁仓；
2. 软减仓 + 硬止损基线；
3. 快照 `band_state` 契约 + Python journal 持久化；
4. `long_short_mode` 下的限价对冲（不分批先跑通）；
5. 分批开锁/解锁 + 成本门槛；
6. 回测双边账本升级；
7. A/B/C/D 对照回测，决定是否默认开启锁仓。

---

## 14. 待你确认

1. 账户实际是 `long_short_mode` 还是 `net_mode`？如果是净仓，锁仓方案直接降级为“减仓/止损”。
2. 对冲默认比例用 `50%` 还是 `60%`？
3. 是否允许 `band_hedge` 市价开仓（仅高波动白名单），还是第一版只做限价？
4. 软减仓 `25%` 是否接受？还是希望一次性锁仓、不做软减仓？
5. 回测是否已有 long/short 双边账本？如果没有，是否先只做“止损基线”？
