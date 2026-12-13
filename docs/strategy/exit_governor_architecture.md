# 止盈止损分层重构：目录层级 + 总阀门（Exit Governor）

目标：**每个策略自己管自己的仓（入场 / 持仓 / 离场），另有一个总阀门统一收口止盈止损。**
以后排查"止盈止损乱七八糟"，只需要看 3 个文件：`exit/governor.rs`（总阀门规则）、`strategy/btp1/exit.rs`、`strategy/btp2/exit.rs`。

---

## 1. 设计原则

| # | 原则 | 说明 |
|---|---|---|
| P1 | **策略自有仓位账** | 每个策略一份 `StrategyPosition`（qty / entry / opened_ms / stop / target），与净仓解耦；净仓只用于风控、强平、对账 |
| P2 | **一策略一目录** | 入场、离场、状态、参数都放自己目录里，跨目录只经 trait 交互 |
| P3 | **离场唯一出口** | 任何策略都不直接 `out.push(reduce_only)`；一律把 `ExitRequest` 交给 `exit::governor` 统一出单 |
| P4 | **总阀门只收紧** | 总阀门可以提前止损、抬止损、锁盈、清理孤儿单，但**不能放宽**策略给的止损，也不能超过该策略的 qty |
| P5 | **数量守恒** | `Σ(策略已平数量) ≤ 策略成交数量`；同一策略的多个减仓单总量不得超过其 slice.qty |
| P6 | **可回放** | 每个动作带 `exit_<rule>_<strategy>` 的 trace reason，回测与实盘同口径 |

---

## 2. 目标目录层级

```
bot-rust/src/
├─ lib.rs                       # PyO3 边界（不变）
├─ orchestrator.rs              # 【瘦身】只做：建 ctx → 逐策略入场 → 调总阀门 → 合并出单
├─ types.rs                     # 快照/意图；新增 StrategyPosition、ExitConfig 映射
│
├─ strategy/                    # 【新增】策略层：一策略一目录
│  ├─ mod.rs                    # Strategy trait、StrategyId、Registry、StrategyCtx
│  ├─ context.rs                # 视窗裁剪：1m/5m K线、箱体、振幅、指标，只读
│  ├─ btp1/
│  │  ├─ mod.rs                 # impl Strategy for Btp1（组装 entry/exit/state）
│  │  ├─ params.rs              # Btp1Params 校验与派生（从 btp1.rs 顶部搬出）
│  │  ├─ entry.rs               # 箱体扫描、突破判定、预测入场、信号强度
│  │  ├─ exit.rs                # 止损推导、1.5R、保本、时间止损、runner、RSI/背离离场
│  │  ├─ state.rs               # Btp1RuntimeState 读写、叠加闸门、信号统计
│  │  └─ indicators.rs          # RSI/KDJ/背离（纯函数）
│  ├─ btp2/
│  │  ├─ mod.rs
│  │  ├─ params.rs
│  │  ├─ boxes.rs               # 箱体收集、振幅统计、铁顶/铁底
│  │  ├─ scenario.rs            # L1 场景层（腿 + 拐点状态机）
│  │  ├─ entry.rs               # L2 runbox + L3 决策矩阵
│  │  └─ exit.rs                # 入场即挂的 stop/target（移出 position_sizer）
│  └─ band/
│     └─ mod.rs                 # 现 entry/band_v1 + management/ 的包装（保持现状即可）
│
├─ exit/                        # 【新增】止盈止损总阀门层（唯一出口）
│  ├─ mod.rs                    # pub fn plan_exits(...) —— orchestrator 只调这一个
│  ├─ governor.rs               # 总阀门：优先级、只收紧、qty 上限、孤儿单清理
│  ├─ policy.rs                 # ExitPolicy trait、ExitAction、ExitRequest、ExitTag
│  ├─ position.rs               # StrategyPosition 方法与 qty/entry 记账（slice 账本）
│  ├─ registry.rs               # StrategyId → &'static dyn ExitPolicy
│  └─ rules/
│     ├─ break_even.rs          # 盈利 + 持仓过久 → 抬到保本（"永远不亏"）
│     ├─ profit_lock.rs         # 到 1R/2R 阶梯抬止损锁盈
│     ├─ trailing.rs            # 结构/ATR 跟踪止损（可选）
│     └─ time_stop.rs           # 全局兜底时间止损
│
├─ entry/  (已有)               # band 的入场策略（保持）
├─ management/ (已有)           # band 的亏损分档减仓 / 盈利阀门（保持）
├─ features/ structure/ regime/ micro/ ladder/  (已有)
├─ position_sizer.rs            # 【瘦身】只算数量/杠杆；不再拼 sl/tp
├─ signal_aggregator.rs         # 【瘦身】只去重，不再合并成 "btp1+btp2"
└─ backtest.rs                  # 【改】SimPos → SimBook { net, slices }，按 slice 撮合
```

拆分后体量参考：`btp1.rs` 3727 行 → `strategy/btp1/*` 约 6×400~700 行；`orchestrator.rs` 2235 行 → 约 500 行 + 各策略实现。

---

## 3. 核心数据结构

```rust
// exit/position.rs
pub struct StrategyPosition {
    pub strategy: StrategyId,   // "btp1" / "btp2" / "band"
    pub symbol: String,
    pub side: Side,
    pub qty: f64,               // 该策略成交归属数量（基础币）
    pub entry: f64,             // 该策略归属均价（只由本策略成交写，绝不用净仓均价）
    pub opened_ms: i64,         // 该策略首笔成交时间（不是 min(全仓)）
    pub stop: Option<f64>,      // 已生效止损（策略算 → 阀门可收紧）
    pub target: Option<f64>,    // 已生效止盈
    pub realized_qty: f64,      // 已平数量
    pub stage: u8,              // 0=初始 1=保本 2=锁盈 3=跟踪
    pub peak_r: f64,            // 记录过往最大浮盈（R）
    pub guard_hold_ms: i64,     // 进入"盈利+久持"判定的起点（可空）
}

// exit/policy.rs
pub enum ExitAction {
    PlaceStop { price: f64, tag: ExitTag },
    PlaceTarget { price: f64 },
    CancelStop,
    CancelTarget,
    MarketExit { reason: &'static str, fraction: f64 },
}

pub struct ExitRequest {
    pub actions: Vec<ExitAction>,
    pub priority: u8,     // 0=风控强平 1=硬止损 2=保本锁 3=时间止损 4=策略止盈 5=移动止损
    pub hard: bool,       // true = 阀门不可推翻（硬止损/强平）
}

pub trait ExitPolicy {
    /// 入场当 tick：一次性给出初始 stop/target（此后只由 manage 调整）
    fn initial(&self, slice: &StrategyPosition, ctx: &StrategyCtx) -> Option<(f64, Option<f64>)>;
    /// 每 tick：给出本策略希望的动作
    fn manage(&self, slice: &StrategyPosition, ctx: &StrategyCtx) -> ExitRequest;
}
```

`StrategyPosition` 的来源（唯一写入点）：

- 实盘：Python `src/bigbi/live/strategy_positions.py`，按成交的 `clOrdId` 前缀归属（部分成交递减）；
- 回测：`backtest.rs` 撮合器按 `order.reason` 前缀归属；
- Rust 只读不写（除内部账本），保证「无法从快照推出归属就直接 fail closed，只减不加」。

---

## 4. 总阀门 `exit/governor.rs`

### 4.1 调用链

```
orchestrator::calc_orders
   ├─ 各策略 strategy/*::entry()      → Vec<Signal>（入场，独立算仓）
   └─ exit::plan_exits(snapshot)      → Vec<OrderIntent>（离场，唯一出口）

exit::plan_exits
   for slice in snapshot.strategy_positions:
       req = registry[slice.strategy].manage(&slice, &ctx)     // 策略自己的规则
       req = governor::gate(req, &slice, &ctx)                 // 总阀门（只收紧）
       out += governor::to_intents(req, &slice)
   out += governor::sweep_orphans(snapshot)                    // 清理孤儿减仓单
```

### 4.2 规则表（总阀门）

| 规则 | 条件 | 动作 | 备注 |
|---|---|---|---|
| **R1 只收紧** | 新 stop 比旧 stop 更靠近入场 | 拒绝（记 `exit_reject_loosen`） | 多单只允许抬高，空单只允许下移 |
| **R2 保本锁（永远不亏）** | `peak_r ≥ be_trigger_r` 且 `hold_ms ≥ be_min_hold_ms` | `stop = entry ± be_buffer_bps` | 这是用户要的"盈利且久持 → 抬到不亏" |
| **R3 阶梯锁盈** | `peak_r ≥ lock_trigger_r + n × lock_step_r` | `stop = entry ± (peak_r − lock_step_r) × R` | 每多赚一档，止损跟一档 |
| **R4 时间止损** | `hold_ms ≥ time_stop_ms` 且 `peak_r < time_stop_min_r` | 市价全平该 slice | 原 btp1 的 8 根时间止损升为全局兜底 |
| **R5 数量上限** | 任一减仓动作 | `qty ≤ slice.qty − pending_reduce(slice)` | 防止策略与阀门重复挂单导致超卖 |
| **R6 同 tick 唯一** | 同一 slice 要挂两张单（如先撤旧止盈再挂新） | 合成一条：先撤后挂，只保留最终态 | 解决"tp/sl 线太多" |
| **R7 优先级** | 多个动作冲突（策略要止盈、阀门要保本） | 强平 > 硬止损 > 保本锁 > 时间止损 > 策略止盈 > 移动止损 | 高优先级覆盖低优先级 |
| **R8 孤儿清理** | 减仓单的 `reason` 前缀不属于任何活跃 slice，或 size 与 slice 不符 | 撤单或改量 | 报告里的"线"会大幅减少 |

### 4.3 伪代码

```rust
pub fn plan_exits(snap: &StateSnapshot) -> Vec<OrderIntent> {
    let mut out = Vec::new();
    for slice in snap.strategy_positions.iter().filter(|s| s.qty > 0.0) {
        let ctx = ctx_for(snap, slice);
        let mut req = registry::get(&slice.strategy).manage(slice, &ctx);

        // R2 / R3：全局锁盈（只抬不降）
        for rule in [break_even::apply, profit_lock::apply] {
            if let Some(price) = rule(slice, &ctx) {
                req.actions.push(ExitAction::PlaceStop { price, tag: ExitTag::Guard });
            }
        }
        // R1 / R5 / R6 / R7
        let final_req = governor::gate(req, slice, &ctx);
        out.extend(governor::to_intents(final_req, slice));
    }
    out.extend(governor::sweep_orphans(snap));   // R8
    out
}
```

`gate()` 里只做四件事：**过滤放宽**、**夹 qty**、**同 tick 去重**、**按优先级取最终态**。它不产生新的行情判断，因此很好读、也好测。

---

## 5. 各策略只写自己的 `exit.rs`

| 策略 | `exit.rs` 负责 | 不再负责 |
|---|---|---|
| btp1 | 突破 K 线另一端止损、1.5R 止盈、保本触发点、runner、RSI/背离离场、时间止损阈值 | 不再读净仓 `Position`；不再管 BTP2 的仓；不再直接 cancel 别人的单 |
| btp2 | 入场即定 stop（vf50 / 对应外扩）、2R target；后续只做"是否提前离场" | 不再依赖 btp1 的 manage；不再被 btp1 的时间止损接管 |
| band | 现状 `entry/band_v1` + `management/`（亏损减仓、盈利阀门） | 保持，只是出口改走 `exit::governor` |

每个 `exit.rs` 里只允许出现本策略的 reason 前缀（`btp1_*` / `btp2_*` / `band_*`），由 `ExitTag` 统一生成，杜绝 `"btp1+btp2"` 这种拼接。

---

## 6. 与现有代码的映射

| 现有位置 | 搬到 | 说明 |
|---|---|---|
| `btp1.rs` L487-L755 `manage_position` 及 `derive_stop*`、`ensure_stop_orders`、`force_exit`、`limit_exit_intent` | `strategy/btp1/exit.rs` | 全部改为读 `StrategyPosition`；`out.push` 改 `ExitRequest` |
| `btp1.rs` 箱体/突破/预测入场段 | `strategy/btp1/entry.rs` | 只产出 `Signal` |
| `btp1.rs` RSI/KDJ/背离函数 | `strategy/btp1/indicators.rs` | 纯函数 |
| `btp1.rs` `Btp1RuntimeState` 相关 | `strategy/btp1/state.rs` | 删除"按最大持仓猜 active_side" |
| `btp2.rs` 全部 | `strategy/btp2/*` | 按 5 个文件切 |
| `position_sizer.rs` 里拼 `_sl` / `_tp` | `strategy/btp2/exit.rs::initial` | sizer 只算数量与杠杆 |
| `btp1.rs::owned_size`（净仓 − 他人挂单反推） | `exit/position.rs` | 保留为对账兜底，不再作为主依据 |
| `orchestrator.rs` 信号合并（`sources.join("+")`） | 删除 | 每个 Signal 独立算仓、独立挂单 |
| `backtest.rs::SimPos` | `SimBook { net, slices }` | 按 slice 撮合，才能验证"成交多少离场多少" |
| `src/bigbi/live/btp1_state.py` | `src/bigbi/live/strategy_positions.py` | 按 clOrdId 前缀记账 + 启动对账 |

---

## 7. 落地顺序（每步都可回测验证）

| 阶段 | 内容 | 验收 |
|---|---|---|
| **S0 记账** | `types::StrategyPosition` + Python/回测写入点；不改任何决策 | 全天 `Σslices == 净仓`，无 mismatch |
| **S1 抽 btp1 exit** | 建 `exit/` 骨架 + `governor` 空实现（原样放行）；把 btp1 离场搬进 `strategy/btp1/exit.rs` | **同一天回测 orders/fills 与改造前逐条一致**（golden test） |
| **S2 抽 btp2 exit** | btp2 的 sl/tp 从 sizer 搬进 `strategy/btp2/exit.rs` | 同上，golden test 一致 |
| **S3 打开阀门** | R2 保本锁、R3 阶梯锁盈、R4 时间止损、R8 孤儿清理 | `btp1_tp` 回到 1.5R；减仓单条数下降；`exit_reject_loosen` 有日志 |
| **S4 拆 entry** | btp1/btp2 入场各自成文件；orchestrator 瘦身 | 回测结果不变（纯搬家） |
| **S5 真并行** | 删除信号合并、并行仲裁（见 `strategy_isolation_and_scenario_refactor.md` §4） | 同一天可同时持有两策略仓位；`btp1_foreign_position` 归零 |

---

## 8. trace / 日志口径（方便你排查）

所有离场动作统一 reason：

```
exit_<gate|be|lock|time|tp|sl>_<strategy>[_place|_cancel|_requote|_reject]
例：exit_be_btp1_place / exit_lock_btp2_place / exit_reject_loosen_btp1
```

报告侧增加一列"离场来源"，直接显示 `策略 / 阀门规则 / 数量`，这样一屏就能看出是策略自己平的，还是总阀门锁盈锁掉的。

---

## 9. 风险与约束

1. **总阀门不能代替策略判方向**：它只调止损/止盈价位与数量，不做行情判断，否则会变成第二个策略。
2. **保本锁的副作用**：抬到保本后，价格回抽会把本可盈利的单扫成 0 收益；`be_trigger_r` 与 `be_min_hold_ms` 必须回测标定（建议先 1.2R / 8 根 1m，与现 btp1 一致）。
3. **qty 记账必须覆盖部分成交**：`pending_reduce` 要用「挂单剩余量」而不是原始量，否则会重复平仓。
4. **净仓模式下仍无法完全隔离**：本方案解决"归属清晰 + 离场不越界"，真正互不打扰仍需子账户（见架构文档 §4）。
5. **golden test 是安全绳**：S1/S2 是纯搬家，必须做到回测输出逐字节一致，否则不合并。
