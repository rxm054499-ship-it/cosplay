# bigbi

OKX 永续合约交易机器人：Python 负责编排与交易所 I/O，Rust 负责全部交易决策（PyO3 打通），
实盘与回测共用同一个决策编排器 `orchestrator::calc_orders`。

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
# cosplay
阻力带
