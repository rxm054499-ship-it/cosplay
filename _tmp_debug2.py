import json, sys
sys.path.insert(0, "src")
from bigbi.backtest.report import render_html
html = render_html({"start_ms":1796745600000,"end_ms":1796831940000,"fills":[],"net_pnl":-100,"return_pct":-1,"final_equity":9900,"close_fills":0,"close_wins":0,"close_losses":0,"win_rate_pct":0,"fees_paid":0,"max_drawdown_pct":1,"liquidation_count":0,"decision_counts":{},"equity_curve":[[1796745600000,10000],[1796831940000,9900]]}, config_path="configs/okx_02.json")
import re
# 数一下 boxes 里 kind=6 和 kind=8
m = re.search(r'const DATA=(\{.*?\});', html, re.DOTALL)
if m:
    import json as j
    data = j.loads(m.group(1))
    for sym, d in data.items():
        kinds = {}
        for bx in d["boxes"]:
            k = bx[4]
            kinds[k] = kinds.get(k, 0) + 1
        print(f"{sym}: box kind distribution = {kinds}")
        print(f"  kind 6 samples: {[bx[0] for bx in d['boxes'] if bx[4]==6][:3]}")
        print(f"  kind 8 samples: {[bx[0] for bx in d['boxes'] if bx[4]==8][:3]}")
