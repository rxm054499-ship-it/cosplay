# BTP2 策略设计文档

> 最后更新：2026-12-10
> 对应代码：`bot-rust/src/strategy/btp2/mod.rs`（离场在 `exit.rs`）
> 回测参考：`btp2_review_btc_20261210.html`

---

## 一、架构

**保留**：箱体对齐（5 分钟整点）、b0/b1/runbox 三箱体模型、输出 Signal 接口。
**重写**：`detect_entry()` 入场判定引擎（四种场景）。

---

## 二、三箱体定义

```
b0       = 倒数第 2 个完整 5m 桶（更早的已知箱体）
b1       = 倒数第 1 个完整 5m 桶（最近的已知箱体）
runbox   = 当前正在运行的 5m 桶（k0、k1 已收完，k2 即将开盘时做决策）
```

每个箱体（含 runbox）都有完整的 Fibonacci 5 档：23.6% / 38.2% / 50% / 61.8% / 78.6%。
斐波那契以 b1 的 `low→up` 方向计算：`fib(r) = b1.low + (b1.up − b1.low) × r`。

---

## 三、判定时机与前置条件

### 3.1 判定时机

```
在 runbox 的 k0（第1根）和 k1（第2根）1m K 线都收完后，
k2 即将开盘的那个 tick 做决策。
```

### 3.2 前置条件

```
① b0、b1 都已完整收完（各有 5 根 K 线）
② b1 振幅 ≥ min_atr_ratio × ATR_1m（箱体合格）
③ runbox 至少已有 2 根 K 线（k0、k1）
④ 当前没有同方向未成交的 BTP2 入场单（防重复）
```

### 3.3 共用判定函数（Python renderer 与 Rust 同口径）

```rust
// 铁底：k0.low 和 k1.low 在容差内相等
fn is_iron_floor(k0, k1, tol_bps) -> bool {
    abs(k0.low - k1.low) / avg(k0.low, k1.low) ≤ tol_bps / 10000.0
}

// 铁顶：k0.high 和 k1.high 在容差内相等
fn is_iron_ceiling(k0, k1, tol_bps) -> bool {
    abs(k0.high - k1.high) / avg(k0.high, k1.high) ≤ tol_bps / 10000.0
}

// 自下而上触及 fib
fn touched_from_below(bar_high, fib, tol_bps) -> bool {
    bar_high >= fib - tol_bps / 10000.0 * fib
}

// 自上而下触及 fib
fn touched_from_above(bar_low, fib, tol_bps) -> bool {
    bar_low <= fib + tol_bps / 10000.0 * fib
}

// 超级上涨：b1 整体抬升到 b0 高位区域
fn is_super_up(b0, b1) -> bool {
    b1.low > b0.up - (b0.up - b0.low) * 0.786
}

// 超级下跌：b1.up 精准落在 b0 的 fib23.6% ~ fib38.2% 区间
fn is_super_down(b0, b1) -> bool {
    let r = b0.up - b0.low;
    b1.up >= b0.low + r * 0.236     // 下界（含）
    && b1.up < b0.low + r * 0.382   // 上界（不含）
}
```

**统一容差：5bps（严格）**

---

## 四、四种入场场景

按**优先顺序**判定：先反转场景，再延续场景。同一决策 tick 最多触发一个。

### 场景一：多头延续（Long Continuation）

```
条件 A：is_iron_floor(k0, k1, 5bps)                 ← 双针探底
条件 B：自下而上触 b1.fib23.6%                       ← k0.high 或 k1.high ≥ fib236
条件 C：runbox 未破 b1.low                           ← runbox.low ≥ b1.low

方向：做多
入场价：b1.fib50%（限价多单）
止盈价：b1.fib78.6%
止损价：1:2 R 反推  stop = entry - 2×(tp - entry)
```

### 场景二：空头衰减 → 空（Long Exhaustion Short）

```
条件 A：is_super_up(b0, b1)                          ← b0→b1 超级上涨
条件 B：broke_below_b1_low(runbox, b1)               ← runbox.low < b1.low
条件 C：自上而下破 b1.fib50%                          ← k0.open < fib500 或 runbox.low < fib500

方向：做空
入场价：b1.fib38.2%（限价空单）
止盈价：1:2 R 反推  tp = entry - 2×(stop - entry)
止损价：(b1.fib50% + b1.fib61.8%) / 2

硬保护：入场后价格不可向上突破 b1.fib61.8%，触及即市价硬平
```

### 场景三：空头延续（Short Continuation）

```
条件 A：is_iron_ceiling(k0, k1, 5bps)                ← 双顶形态
条件 B：自上而下触 b1.fib78.6%                       ← k0.low 或 k1.low ≤ fib786
条件 C：runbox 未破 b1.up                            ← runbox.high ≤ b1.up

方向：做空
入场价：b1.fib50%（限价空单）
止盈价：b1.fib23.6%
止损价：1:2 R 反推  stop = entry + 2×(entry - tp)
```

### 场景四：多头衰减 → 多（Short Exhaustion Long）

```
条件 A：is_super_down(b0, b1)                        ← b0→b1 超级下跌
条件 B：broke_above_b1_up(runbox, b1)                ← runbox.high > b1.up
条件 C：自下而上破 b1.fib50%                          ← k0.open > fib500 或 runbox.high > fib500

方向：做多
入场价：b1.fib61.8%（限价多单）
止盈价：1:2 R 反推  tp = entry + 2×(entry - stop)
止损价：(b1.fib38.2% + b1.fib50%) / 2

硬保护：入场后价格不可向下突破 b1.fib38.2%，触及即市价硬平
```

---

## 五、对比总结

| # | 场景 | 方向 | b0→b1 趋势 | runbox k0/k1 形态 | 价格位置 | 入场价 | 止盈 | 止损 | 硬保护 |
|---|---|---|---|---|---|---|---|---|---|
| 1 | 多头延续 | 多 | 任意 | 铁底 | 触 fib23.6% | fib50% | fib78.6% | 1:2R 反推 | — |
| 2 | 空衰减→空 | 空 | 超级上涨 | 破底 | 破 fib50% | fib38.2% | 1:2R 反推 | (fib50%+fib61.8%)/2 | 不可破 fib61.8% |
| 3 | 空头延续 | 空 | 任意 | 铁顶 | 触 fib78.6% | fib50% | fib23.6% | 1:2R 反推 | — |
| 4 | 多衰减→多 | 多 | 超级下跌 | 破顶 | 破 fib50% | fib61.8% | 1:2R 反推 | (fib38.2%+fib50%)/2 | 不可破 fib38.2% |

**判定优先级**：先反转（二、四），再延续（一、三）。互斥，最多一个触发。

---

## 六、挂单执行模型

```
k2 开盘 tick → 触发 detect_entry → 立即预埋 3 笔：

主入场单（限价）    → 挂在入场价，TTL = runbox 剩余时间 + 3min
主止损单（触发）    → reduce_only，触发价 = 止损价
主止盈单（触发）    → reduce_only，触发价 = 止盈价

反转场景（二/四）额外预埋：硬保护触发单 → reduce_only，触发价 = hard_protect
```

一次性提交，后续 runbox 收完、新 runbox 产生时只做新的决策，不回头改旧挂单。

---

## 七、参数清单（7 个）

### 保留并实现

| 参数 | 类型 | 默认值 | 用途 |
|---|---|---|---|
| `enabled` | bool | false | 策略总开关 |
| `min_atr_ratio` | float | 1.0 | 箱体振幅 ≥ min_atr_ratio × ATR 才合格 |
| `atr_n` | int | 30 | ATR 计算周期（1m K 线根数） |
| `tolerance_bps` | float | 5.0 | 统一容差（铁底/铁顶 + 触及 fib），单位 bps |
| `entry_offset_bps` | float | 1.0 | 入场限价相对目标价的让步（bps） |
| `tp_r_multiple` | float | 2.0 | 反转场景止盈 R 倍数 |
| `warmup_boxes` | int | 4 | 预拉已知箱体数（≥2） |

### 硬编码常量（不做参数）

| 常量 | 值 | 用途 |
|---|---|---|
| 超级上涨阈值 | `0.786` | `b1.low > b0.up − 0.786 × range` |
| 超级下跌阈值 | `0.236` / `0.382` | `b0.low + 0.236×range ≤ b1.up < b0.low + 0.382×range` |
| 延续止盈 | `0.786` / `0.236` | 多止盈 fib78.6%，空止盈 fib23.6% |
| 反转止损 fib 对 | `(0.5, 0.618)` / `(0.382, 0.5)` | 空/多止损中间位 |
| 硬保护 fib | `0.618` / `0.382` | 反转场景入场后不可破的 fib 位 |
| 箱体对齐 | 5 分钟整点 | 固定 00-05-10-15-20-25 |
| 触发时机 | runbox k0/k1 收完 | k2 即将开盘 tick |

### 已废弃（不再实现）

旧版超级趋势判定（重叠率、首根 K 线对角突变、加速上涨/下跌判定）、旧入场路径 A/B（回调抄底/贯穿入场）、对冲保护等。16 个旧参数已一次性从 `Btp2Params` / `Btp2Config` / `okx_02.json` 删除，详见 git history。

---

## 八、伪代码

```rust
fn detect_entry(b0, b1, runbox, p) -> Option<EntrySignal> {
    let (k0, k1) = (runbox.bars[0], runbox.bars[1]);

    let range = b1.up - b1.low;
    let fib236 = b1.low + range * 0.236;
    let fib382 = b1.low + range * 0.382;
    let fib500 = b1.low + range * 0.500;
    let fib618 = b1.low + range * 0.618;
    let fib786 = b1.low + range * 0.786;

    // ===== 反转场景（优先）=====

    if is_super_up(b0, b1) && runbox.low < b1.low {
        if k0.open < fib500 || runbox.low < fib500 {
            let entry = fib382;
            let stop  = (fib500 + fib618) / 2.0;
            let r     = stop - entry;
            return Some(EntrySignal {
                side: Short, entry, stop,
                tp: entry - p.tp_r_multiple * r,
                hard_protect: Some(fib618),
            });
        }
    }

    if is_super_down(b0, b1) && runbox.high > b1.up {
        if k0.open > fib500 || runbox.high > fib500 {
            let entry = fib618;
            let stop  = (fib382 + fib500) / 2.0;
            let r     = entry - stop;
            return Some(EntrySignal {
                side: Long, entry, stop,
                tp: entry + p.tp_r_multiple * r,
                hard_protect: Some(fib382),
            });
        }
    }

    // ===== 延续场景=====

    if is_iron_floor(k0, k1, p.tolerance_bps) {
        let touched = touches_from_below(k0.high, fib236, p.tolerance_bps)
                   || touches_from_below(k1.high, fib236, p.tolerance_bps);
        if touched && runbox.low >= b1.low {
            let entry = fib500;
            let tp    = fib786;
            let r     = tp - entry;
            return Some(EntrySignal {
                side: Long, entry,
                stop: entry - 2.0 * r, tp,
                hard_protect: None,
            });
        }
    }

    if is_iron_ceiling(k0, k1, p.tolerance_bps) {
        let touched = touches_from_above(k0.low, fib786, p.tolerance_bps)
                   || touches_from_above(k1.low, fib786, p.tolerance_bps);
        if touched && runbox.high <= b1.up {
            let entry = fib500;
            let tp    = fib236;
            let r     = entry - tp;
            return Some(EntrySignal {
                side: Short, entry,
                stop: entry + 2.0 * r, tp,
                hard_protect: None,
            });
        }
    }

    None
}
```
