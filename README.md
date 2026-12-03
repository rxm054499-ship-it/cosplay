<<<<<<< HEAD
# bigbi

OKX 永续合约交易机器人：Python 负责编排与交易所 I/O，Rust 负责全部交易决策（PyO3 打通），
实盘与回测共用同一个决策编排器 `orchestrator::calc_orders`。

## 当前状态（2026-11-29）

- **ACZ 已移除**：`range_breakout`（A/C 路径）与 `z_trend`（Z 策略）的代码、参数、配置与文档均已删除。
- **当前无启用策略**：`orchestrator::calc_orders` 返回空意图，`bigbi live` 不会开新仓。
- **新策略设计稿**：`docs/strategy/cos_band_pseudo_martingale.md`（阻力带 + 极值轨 + 有界伪马丁，设计稿）。
- **四层架构已落地**：Rust `features / structure / entry / ladder / risk`，`orchestrator` 只做组装；已实现首仓正态梯、持仓后加仓、TP/SL、结构失效撤单，以及 `management/` 软减仓/锁仓/解套。新策略默认关闭，配置中不写 `resistance_band` 即保持现有行为。
- `bigbi live`：demo 账户仍可运行行情、对账与风控链路；因无策略，不会产生委托。
  非 demo 账户只记录意图，绝不委托。
- `bigbi backtest`：撮合框架保留，可运行；当前无策略，结果为零成交。新策略接入后将复用同一 `calc_orders`。
- 对账 `reconciler.py`、执行器 `executor.py`、模拟撮合 `paper.py` 均保留。

## 构建与运行

```powershell
# 1. 创建虚拟环境并安装（自动编译 Rust 扩展 bigbi_rust）
python -m venv .venv
.venv\Scripts\Activate.ps1
pip install -e .

# 2. 校验配置（白名单硬校验 + 代理连通性自检，不连交易接口）
bigbi check-config -c configs/okx_demo_main.json

# 3. 运行（demo 盘；当前无策略，不会发送委托）
bigbi live -c configs/okx_demo_main.json

# 测试
cargo test
pytest
```

> 安全红线：`live.demo != true` 时，AI 及任何自动化路径禁止执行任何委托操作（见 `AGENTS.md` §0）。

## 文档

- 策略文档索引：`docs/strategy/README.md`
- 新策略设计稿：`docs/strategy/cos_band_pseudo_martingale.md`（讨论稿）
- 工程契约：`AGENTS.md`、`docs/contract/`（原则 / 错误契约 / parity 契约）
- 项目框架与当前状态：`04-项目框架目录.md`
- 启动与命令说明：`05-项目启动指南.md`
- 变更记录：`CHANGELOG.md`
=======
# cosplay
阻力带
>>>>>>> 5e0625680e8fbec2a2de91998eb2d52a6f3322b9
