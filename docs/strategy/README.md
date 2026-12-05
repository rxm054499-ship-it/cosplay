# 策略文档索引

> 当前状态：**无启用策略**。ACZ（`range_breakout` 的 A/C 路径 + `z_trend`）已从代码、配置与文档中移除。

## 现行文档

| 文档 | 状态 | 说明 |
|---|---|---|
| [cos_band_pseudo_martingale.md](cos_band_pseudo_martingale.md) | 实现中 | 阻力带 + 极值轨锚点 + 有界伪马丁；已落地首仓正态梯、持仓后加仓、TP/SL、失效撤单与锁仓/解套；顺势加仓待实现 |
| [lock_hedge_unwind.md](lock_hedge_unwind.md) | 实现中（限价对冲 + 双边回测） | 锁仓/解套：软减仓、分批锁仓、分批解锁、带失效全平、运行态持久化与 `long_short_mode` 回测已落地；市价对冲白名单、确认根数、再入冷却待接入 |
| [range_scan_breakout.md](range_scan_breakout.md) | 可用，只读研究 | 全市场横盘扫描（`range-watch-scan`），与交易策略解耦，不产生委托 |
| [btp1_scalping.md](btp1_scalping.md) | 规则已确认，待实现 | BTP1 剥头皮：1m 图上 5 根成箱、收盘突破、下一根开盘入场、突破 K 线另一端止损、1.5R 止盈；30% 可用权益保证金 + 50–100x 自适应杠杆；含规则图与例外处理 |

## 已移除

- ACZ 策略文档（A 阶梯、量能矩阵、K2 确认、双顶矩阵、Z 策略等）已删除。
- 新策略实现前，`orchestrator::calc_orders` 返回空意图；`bigbi live` 不会开新仓。
