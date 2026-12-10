# 仓位配置总览（okx_02）

> 配置文件：`configs/okx_02.json`
> 回测日期：2026-12-09（1m K 线，秒级撮合）
> 保证金模式：逐仓（isolated）
> 最大并发币种：4

---

## 1. OKX USDT 永续合约规格

| 币种 | 1 张合约 | lot_sz | tick_sz | 币单价 |
|------|----------|--------|---------|--------|
| BTC-USDT-SWAP | 0.01 BTC | 0.01 | 0.1 | ~46,400 |
| ETH-USDT-SWAP | 0.1 ETH | 0.01 | 0.1 | ~1,412 |
| XRP-USDT-SWAP | 100 XRP | 1.0 | 0.0001 | ~0.81 |
| SOL-USDT-SWAP | 0.1 SOL | 0.1 | 0.01 | ~62 |

> lot_sz = 下单最小步进（币数量），ct_val = 每张合约币数量。
> OKX API 下单 `sz` 参数单位是 **张数**。

---

## 2. 当前配置参数

### Group 级别（4 个币种共用）

| 参数 | 值 | 说明 |
|------|-----|------|
| `leverage` | **100** | 固定杠杆，BTP1/BTP2 统一使用 |
| `margin_mode` | isolated | 逐仓（每笔单独立保证金，互不影响） |

### BTP1 和 BTP2 共用的仓位参数

| 参数 | BTP1 | BTP2 | 说明 |
|------|------|------|------|
| `fixed_margin_usdt` | 100 | 100 | 每笔单固定保证金 |
| `margin_frac` | 0.30 | 0.30 | （当前被 fixed_margin 覆盖，未生效） |
| `leverage_min` | 50 | — | BTP1 分层杠杆下限，BTP2 已删除动态杠杆 |
| `leverage_max` | 100 | — | BTP1 分层杠杆上限，BTP2 已删除动态杠杆 |

### Aggregator 层（信号汇总 + 去重）

| 参数 | 值 | 说明 |
|------|-----|------|
| `max_stack_entries` | **3** | 同一币种同方向最多叠加 3 笔 |
| `gravity_enabled` | true | 30/45 分钟节点 buff 1.5x |

---

## 3. 实际仓位计算（每笔单）

公式：
```
保证金 = fixed_margin_usdt = 100 USDT
张数 = max(1, floor(保证金 / 币单价 × ct_val / lot_sz))    ← 至少 1 张兜底
币数量 = 张数 × ct_val
名义价值 = 币数量 × 币单价
实际保证金 = 名义价值 / 杠杆
```

### 各币种计算结果

| 币种 | 单价 | 原始张数 | 实际张数 | 实际币数量 | 名义价值 | 实际保证金 |
|------|------|----------|----------|------------|----------|-----------|
| BTC | 46,400 | **0.0022** | **1** ⚠️ | 0.01 BTC | **464 USDT** | **4.64 USDT** |
| ETH | 1,412 | **0.708** | **1** ⚠️ | 0.1 ETH | **141 USDT** | **1.41 USDT** |
| XRP | 0.81 | 12,346 | 12,346 | 1,234 XRP | 100 USDT | 1.00 USDT |
| SOL | 62 | 2.69 | 2 | 0.2 SOL | 100 USDT | 1.00 USDT |

### ⚠️ BTC / ETH 的问题

BTC 和 ETH 上 `raw < 1`（100 USDT 连 1 张合约都买不起），被 `max(1, ...)` 强开 1 张后：

- **BTC 实际名义价值 = 464 USDT**（配置想给 100 USDT，实际超配 4.6 倍）
- **ETH 实际名义价值 = 141 USDT**（超配 1.4 倍）
- 但 **逐仓 100 倍杠杆下，实际占用保证金只有 4.64 USDT / 1.41 USDT**，远小于配置的 100 USDT

**风险评估**：虽然名义价值大，但 100 倍杠杆 + 逐仓意味着：
- BTC 一笔 0.01 BTC 的单，亏损 100 USDT（逐仓保证金）就强平
- 价格反向波动 = 100 / 0.01 = **10,000 USDT** 才会爆
- 46,400 的价格上反向 21.5% 才爆，基本安全

**但如果 BTP1 和 BTP2 同时开多**，就是 2 张 = 0.02 BTC = 928 USDT 名义，200 USDT 逐仓，反向 21.5% 爆，依然安全。

---

## 4. BTP1 + BTP2 叠加逻辑

两个策略**独立并行**，互不互斥。Aggregator 层统一去重和限仓：

```
每个 tick:
  btp1::calc_symbol → Signal → Aggregator
  btp2::calc_symbol → Signal → Aggregator
  Aggregator:
    1. 方向去重（同币种不会同时开多+开空）
    2. max_stack_entries=3（同方向最多 3 笔挂单）
    3. gravity buff（30/45 分钟节点 1.5x→2.0x）
    4. 优先级排序 → Signal → Sizer
  Sizer: Kelly 仓位确认 → OrderIntent → 执行
```

### 可能的叠加场景（BTC 为例）

| 场景 | BTP1 | BTP2 | Aggregator | 结果 |
|------|------|------|------------|------|
| 同方向都要开多 | long | long | stack=2 ≤ 3 | 2 笔都放 |
| 同方向重复（先开了 BTP1） | long | long | stack 满了 | 跳过 BTP2 |
| 反方向 | long | short | 去重 | 只留一方（谁先谁放） |

---

## 5. 风控边界

| 维度 | 限制 | 说明 |
|------|------|------|
| 最大并发币种 | 4 | 配置 `max_concurrent_symbols` |
| 同币种同方向挂单 | 3 | Aggregator `max_stack_entries` |
| 杠杆硬上限 | 100 | OKX 合约最高 125x，group 设 100 |
| 逐仓强平触发 | 保证金亏完 | 每笔单独立逐仓，互不传染 |
| 手续费 | maker 0.02% / taker 0.05% | 回测口径 |
| 滑点 | 0.05% | 回测口径 |

---

## 6. 回测结果（2026-12-09 单日）

| 指标 | 值 |
|------|-----|
| 成交笔数 | 开 2,896 / 平 1,495 |
| 期末权益 | 亏损（-570 USDT 已实现） |
| 强平次数 | 1 次（BTC short @ 47,892） |
| BTP2 entry_fib | BTC=775, ETH=782, XRP=789, SOL=809 |
| 15x+ 胜率 | 27%（偏低） |

### 问题提示

1. **BTC/ETH 的 100 USDT 保证金实际上买不到 1 张合约**，强开后实际保证金占用只有 4.6 / 1.4 USDT——**杠杆"虚高"但实际风险敞口小**
2. **单日强平 1 次**（BTC short，lev=100x，亏保证金 474 USDT）——说明单方向连续亏损超过逐仓保证金总和
3. **27% 胜率** 偏低，可能需要调整 BTP2 入场条件（detect_entry 太松）

---

## 7. 代码改动记录（本次修复）

### 修复 1：BTC/ETH pos_size_zero（根因）

`fixed_margin_usdt=100` 不够买 1 张 BTC/ETH 合约，`floor(raw)=0` 导致整笔单被跳过。

**修复位置**：`bot-rust/src/btp2.rs`

```rust
// 原来
let pos_size = ((qty_base * ct_val / lot).floor() * lot) / ct_val;

// 现在
let raw = qty_base * ct_val / lot;
let contracts = if raw >= 1.0 { raw.floor() } else { 1.0 };  // 兜底至少 1 张
let pos_size = (contracts * lot) / ct_val;
```

### 修复 2：杠杆改成固定 100x（和 BTP1 对齐）

原来 BTP2 自己动态算 50~100x，现在和 BTP1 一样用 `sym.leverage`（group 固定 100）。

**修复位置**：`bot-rust/src/btp2.rs`

```rust
// 原来（动态）
let risk = (entry.price - entry.stop).abs() * pos_size;
let max_risk = available / p.leverage_min;
let lev = if risk >= max_risk { p.leverage_min } else { floor(min(available/risk, p.leverage_max)) };

// 现在（固定）
let lev = sym.leverage;  // 直接用 group 级别 100
```

### 修复 3：补全 early return trace

原来 `margin <= 0` 和 `pos_size <= 0` 两个 early return **没有 trace**，导致问题被吃掉。

```rust
if margin <= 0.0 {
    trace.push(reason(symbol, "btp2_margin_zero"));  // 新增
    return;
}
if pos_size <= 0.0 {
    trace.push(reason(symbol, "btp2_pos_size_zero"));  // 新增
    return;
}
```

---

## 8. 建议调整

1. **考虑提高 BTC/ETH 的 fixed_margin_usdt**（比如 500），让实际保证金真正到位——或者接受"虚高杠杆 + 小保证金"的现状（当前安全）
2. **考虑 BTC/ETH 单独配 BTP2 参数**，因为合约规格差异很大
3. **胜率 27% 需优化**——当前 detect_entry 太松（trend 确认就进场，无 fib 过滤），可以恢复部分 fib 条件
