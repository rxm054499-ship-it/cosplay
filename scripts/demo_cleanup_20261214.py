"""一次性清理 okx_demo_main 遗留仓位与挂单（2026-12-14，demo 账户）。

背景：buggy 引擎 2 分钟堆出 41 ETH 多仓 + 几十张孤儿挂单；重启新引擎后
旧仓不再被管理（100x 下随时可能被强平），先撤单平仓给出干净起点。
"""

from __future__ import annotations

import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "src"))

from bigbi.config.keys import load_api_keys
from bigbi.okx_rest import OkxRest

ACCOUNT = "okx_demo_main"
PROXY = "http://127.0.0.1:7890"
MARGIN_MODE = "isolated"


class Live:
    demo = True
    proxy = PROXY
    api_keys_ref = ACCOUNT
    account_name = ACCOUNT
    margin_mode = MARGIN_MODE


def main() -> int:
    keys = load_api_keys(Live())
    rest = OkxRest(Live(), keys.api_key, keys.secret, keys.passphrase)

    # 1. 撤普通挂单
    pending = rest.pending_orders()
    for o in pending:
        r = rest.cancel_order(o["instId"], o["ordId"])
        print(f"cancel order {o['instId']} {o['ordId']} {o.get('side')} "
              f"px={o.get('px')} sz={o.get('sz')} -> {r.get('sCode')}")
    print(f"普通挂单撤销 {len(pending)} 张")

    # 2. 撤条件单（止损/止盈/触发）
    algo = rest.pending_algo_orders()
    for o in algo:
        r = rest.cancel_algo_order(o["instId"], o["algoId"])
        print(f"cancel algo {o['instId']} {o['algoId']} {o.get('ordType')} "
              f"px={o.get('slTriggerPx') or o.get('tpTriggerPx')} -> {r.get('sCode')}")
    print(f"条件单撤销 {len(algo)} 张")

    # 3. 市价平掉非零仓位
    positions = rest.positions()
    closed = 0
    for p in positions:
        pos = p.get("pos", "0")
        if not pos or float(pos) == 0.0:
            continue
        inst_id = p["instId"]
        pos_side = p.get("posSide")  # long / short / net
        side = "sell" if pos_side in ("long", "net") else "buy"
        r = rest.place_order(
            inst_id=inst_id,
            side=side,
            sz=str(abs(float(pos))),
            px=None,
            reduce_only=True,
            pos_side=pos_side if pos_side in ("long", "short") else None,
            ord_type="market",
        )
        closed += 1
        print(f"close {inst_id} {pos_side} {pos} -> sCode={r.get('sCode')}")
    print(f"平仓 {closed} 笔")

    # 4. 复核
    left_orders = rest.pending_orders()
    left_algo = rest.pending_algo_orders()
    left_pos = [p for p in rest.positions() if float(p.get("pos", "0") or "0") != 0.0]
    print(f"复核: 挂单={len(left_orders)} 条件单={len(left_algo)} 仓位={len(left_pos)}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
