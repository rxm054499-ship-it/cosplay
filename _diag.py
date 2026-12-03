"""直接打印 Engine boot 后 Python 塞给 Rust 的 snapshot 关键字段。"""
import sys, os, time, json
sys.path.insert(0, os.path.join(os.path.dirname(__file__), 'src'))

from bigbi.config.loader import load_config
from bigbi.live.engine import Engine

cfg = load_config('configs/okx_01.json')
e = Engine(cfg)

print(f"Python Engine boot:")
print(f"  engine._boot_ms          = {e._boot_ms}")
print(f"  now_ms                   = {int(time.time()*1000)}")
print(f"  _recent_fills 初始为空   = {e._recent_fills == []}")

# 检查 _snapshot 塞了什么
from unittest.mock import MagicMock, patch

# 模拟 _refresh_recent_fills 之后的状态：如果 OKX demo 账户有 SOL 历史成交
# 这些成交会在 boot 阶段被拉进 e._recent_fills
# 我们直接看看 Python 构造 snapshot 时 engine_start_ms 字段有没有

# 直接读 engine.py 源码确认 _boot_ms 在哪里设的
import inspect
src = inspect.getsource(Engine.__init__)
print(f"\nEngine.__init__ 里 _boot_ms 设置:")
for i, line in enumerate(src.split('\n')):
    if 'boot_ms' in line:
        print(f"  L{i}: {line.strip()}")

src2 = inspect.getsource(Engine._snapshot)
print(f"\nEngine._snapshot 里塞 engine_start_ms:")
for i, line in enumerate(src2.split('\n')):
    if 'engine_start' in line:
        print(f"  L{i}: {line.strip()}")
