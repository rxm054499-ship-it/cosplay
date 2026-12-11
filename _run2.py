import sys, json, tempfile, os
sys.path.insert(0, "src")
from bigbi.config.loader import load_config
from bigbi.backtest.runner import run as bt_run
from bigbi.backtest.report import QuietLog, main

cfg = load_config("configs/okx_02.json")
start_ms = 1796745600000
end_ms = 1796831940000

result = bt_run(cfg, ["BTC-USDT-SWAP"], start_ms, end_ms, QuietLog(), with_context=False)
tmp = tempfile.NamedTemporaryFile(suffix=".json", delete=False, mode="w", encoding="utf-8")
json.dump(result, tmp); tmp.close()
print(f"回测: {len(result.get('fills',[]))} fills")

sys.argv = ["r", "--config", "configs/okx_02.json", "--result", tmp.name, "--out", "btc_final_v2.html", "--title", "BTC 2026-12-10 · 三层分离 v2"]
main()
os.unlink(tmp.name)
print("DONE")
