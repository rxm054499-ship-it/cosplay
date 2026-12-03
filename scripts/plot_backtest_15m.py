"""回测 15m K 线 + 委托/成交可视化（只读展示，不参与决策）。

输入：
- `--out` 回测结果的完整 JSON（`bigbi backtest ... --out ...`，含 orders/fills）；
- 1m 缓存 `caches/backtest/<account>/<symbol>-1m.csv`（用于聚合 15m K 线）。

输出：单文件 HTML（内联 base64 PNG），每个币种：
1) 全区间 15m K 线 + 委托存活段 + 成交点；
2) 首 48 小时放大图（看清 TP/SL 与单根 15m 波动的关系）。
"""

from __future__ import annotations

import argparse
import base64
import json
import sys
from pathlib import Path

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
import numpy as np
import pandas as pd
from matplotlib.patches import Rectangle

plt.rcParams["font.sans-serif"] = ["Microsoft YaHei", "SimHei"]
plt.rcParams["axes.unicode_minus"] = False

ROOT = Path(__file__).resolve().parents[1]

GREEN = "#16a34a"
RED = "#dc2626"
AMBER = "#d97706"
PURPLE = "#7c3aed"
SLATE = "#475569"

EXIT_COLORS = {
    "rb_stop_loss": RED,
    "rb_take_profit": GREEN,
    "rb_trailing_tp": AMBER,
    "rb_drawdown_protect": PURPLE,
    "rb_m1_dual_tp": "#0891b2",
}


def load_15m(path: Path, start_ms: int, end_ms: int) -> pd.DataFrame:
    df = pd.read_csv(path)
    df = df[(df["ts_ms"] >= start_ms) & (df["ts_ms"] <= end_ms)]
    step = 900_000
    df = df.copy()
    df["bucket"] = df["ts_ms"] // step * step
    g = df.groupby("bucket").agg(
        open=("open", "first"), high=("high", "max"), low=("low", "min"),
        close=("close", "last"), n=("ts_ms", "count"),
    )
    g = g[g["n"] == 15].reset_index()
    g["dt"] = pd.to_datetime(g["bucket"], unit="ms", utc=True).dt.tz_convert("Asia/Shanghai")
    return g


def draw_candles(ax, x, o, h, l, c, width: float) -> None:
    up = c >= o
    colors = np.where(up, GREEN, RED)
    ax.vlines(x, l, h, color=colors, linewidth=0.45, alpha=0.8)
    low_body = np.minimum(o, c)
    height = np.maximum(np.abs(c - o), (h - l) * 0.01 + 1e-12)
    for xi, y, hh, col in zip(x, low_body, height, colors):
        ax.add_patch(Rectangle((xi - width / 2, y), width, hh,
                               facecolor=col, edgecolor=col, linewidth=0.1, alpha=0.85))


def order_segments(orders: list[dict], fills: list[dict], end_ms: int):
    """把每分钟重复的委托意图合并成「存活段」：同一 (reason, side, reduce_only, 价格) 视为同一挂单。

    按时间顺序合并 order/fill 事件：
    - 同键且同价的新委托 = 原挂单继续存活（end 顺延）；
    - 同键改价 = 原挂单撤换（close + 新开）；
    - 同键成交 = 挂单成交；任意平仓成交 = 该方向所有 reduce_only 挂单被撤销。
    回测 `orders` 不记录撤单意图，因此只能以上述事件近似挂单生命周期。
    """
    segs: list[dict] = []
    active: dict[tuple, dict] = {}

    def close(key, ts):
        seg = active.pop(key, None)
        if seg is not None and ts > seg["start"]:
            seg["end"] = ts
            segs.append(seg)

    events = [(int(o["ts_ms"]), 0, "order", o) for o in orders]
    events += [(int(f["ts_ms"]), 1, "fill", f) for f in fills]
    events.sort(key=lambda e: (e[0], e[1]))

    for ts, _, kind, item in events:
        if kind == "order":
            key = (item["reason"], item["side"], bool(item["reduce_only"]))
            price = float(item["price"])
            seg = active.get(key)
            same = seg is not None and abs(seg["price"] - price) <= max(abs(price), 1.0) * 1e-9
            if same:
                seg["end"] = ts + 60_000
                continue
            if seg is not None:
                close(key, ts)
            active[key] = {
                "reason": key[0], "side": key[1], "reduce_only": key[2],
                "price": price, "start": ts, "end": ts + 60_000,
            }
        else:
            key = (item["reason"], item["side"], bool(item["reduce_only"]))
            seg = active.get(key)
            if seg is not None and ts >= seg["start"]:
                close(key, ts)
            if item["reduce_only"]:
                for k in [k for k in active if k[2] and k[1] == item["side"]]:
                    close(k, ts)

    for key in list(active):
        close(key, end_ms)
    return segs


def plot_symbol(symbol, df15, orders, fills, end_ms, t0, t1, out_png, title):
    m = (df15.dt >= t0) & (df15.dt < t1)
    d = df15[m]
    if d.empty:
        return
    span_h = (t1 - t0).total_seconds() / 3600.0
    fig_w = 22.0 if span_h > 96 else max(12.0, min(22.0, span_h / 3.0))
    fig, ax = plt.subplots(figsize=(fig_w, 7.2))
    x = (d["dt"] - t0).dt.total_seconds().to_numpy() / 3600.0
    draw_candles(ax, x, d.open.to_numpy(), d.high.to_numpy(),
                 d.low.to_numpy(), d.close.to_numpy(), 0.18)

    segs = order_segments(orders, fills, end_ms)
    for seg in segs:
        if seg["price"] <= 0:
            continue
        st, en = max(seg["start"], int(t0.timestamp() * 1000)), min(seg["end"], int(t1.timestamp() * 1000))
        if en <= st:
            continue
        xs = [(st - int(t0.timestamp() * 1000)) / 3_600_000, (en - int(t0.timestamp() * 1000)) / 3_600_000]
        color = GREEN if seg["side"] == "long" else RED
        if seg["reduce_only"]:
            ax.plot(xs, [seg["price"]] * 2, color=color, lw=1.0, ls="--", alpha=0.45, zorder=2)
        else:
            ax.plot(xs, [seg["price"]] * 2, color=color, lw=2.2, alpha=0.75, zorder=3)
        # 单日尺度下 1~2 分钟的挂单线段不足 1px，用起点竖线标出「委托下达」位置。
        ax.scatter([xs[0]], [seg["price"]], marker="|", s=44, color=color,
                   alpha=0.8, linewidths=1.4, zorder=4)

    x0 = int(t0.timestamp() * 1000)
    for f in fills:
        ts = int(f["ts_ms"])
        if not (x0 <= ts < int(t1.timestamp() * 1000)):
            continue
        xf = (ts - x0) / 3_600_000
        if f["reduce_only"]:
            col = EXIT_COLORS.get(f["reason"], SLATE)
            ax.scatter([xf], [float(f["price"])], marker="x", s=42, color=col,
                       linewidths=1.5, zorder=6)
            tag = f["reason"].replace("rb_", "").replace("_", "")
            ax.annotate(tag, (xf, float(f["price"])), xytext=(2, 8), textcoords="offset points",
                        fontsize=5.6, color=col, zorder=7)
        else:
            col = GREEN if f["side"] == "long" else RED
            marker = "^" if f["side"] == "long" else "v"
            ax.scatter([xf], [float(f["price"])], marker=marker, s=64, color=col,
                       edgecolors="white", linewidths=0.6, zorder=6)

    ax.set_title(title, fontsize=11, pad=8)
    ax.margins(y=0.08)
    ax.set_ylabel(symbol, fontsize=9)
    # 刻度标记每根 15m K 线的起始分钟：短区间用 15m 步长，长区间放宽但保留 HH:MM。
    if span_h <= 30:
        step = 0.25
        fmt = "%H:%M"
        fontsize, rotation = 6.0, 90
    elif span_h <= 72:
        step = 1.0
        fmt = "%m-%d %H:%M"
        fontsize, rotation = 5.6, 90
    else:
        step = max(1.0, round(span_h / 8.0))
        fmt = "%m-%d %H:%M"
        fontsize, rotation = 7.5, 0
    ticks = np.arange(0, span_h + 1e-9, step)
    ax.set_xticks(ticks)
    ax.set_xticklabels([(t0 + pd.Timedelta(hours=float(h))).strftime(fmt) for h in ticks],
                       fontsize=fontsize, rotation=rotation)
    ax.grid(alpha=0.12)
    ax.set_xlim(-0.5, span_h + 0.5)
    fig.tight_layout()
    fig.savefig(out_png, dpi=140)
    plt.close(fig)


def png_data_uri(path: Path) -> str:
    return "data:image/png;base64," + base64.b64encode(path.read_bytes()).decode("ascii")


def main() -> int:
    ap = argparse.ArgumentParser()
    ap.add_argument("--out", required=True, help="回测结果 JSON 路径")
    ap.add_argument("--account", default="okx_02", help="1m 缓存所属账户目录")
    ap.add_argument("--html", default="reports/bt_15m_orders.html")
    ap.add_argument("--img-dir", default="reports/bt_15m_orders")
    ap.add_argument("--zoom-hours", type=float, default=48.0)
    ap.add_argument(
        "--symbols",
        nargs="+",
        default=None,
        help="要绘制的币种（可含无委托币种）；缺省从委托/成交/期末持仓中推断",
    )
    args = ap.parse_args()

    out = json.loads(Path(args.out).read_text(encoding="utf-8"))
    start_ms, end_ms = int(out["start_ms"]), int(out["end_ms"])
    event_symbols = {o["symbol"] for o in out["orders"]}
    event_symbols |= {f["symbol"] for f in out["fills"]}
    event_symbols |= {p["symbol"] for p in out.get("open_positions", [])}
    symbols = args.symbols or sorted(event_symbols)
    img_dir = ROOT / args.img_dir
    img_dir.mkdir(parents=True, exist_ok=True)

    sections = []
    rows = []
    for sym in symbols:
        path = ROOT / "caches" / "backtest" / args.account / f"{sym}-1m.csv"
        if not path.exists():
            print(f"[plot] 跳过 {sym}: 缺少 1m 缓存 {path}", file=sys.stderr)
            continue
        df15 = load_15m(path, start_ms, end_ms)
        if df15.empty:
            continue
        orders = [o for o in out["orders"] if o["symbol"] == sym]
        fills = [f for f in out["fills"] if f["symbol"] == sym]
        opens = [f for f in fills if not f["reduce_only"]]
        closes = [f for f in fills if f["reduce_only"]]
        net = sum(float(f.get("pnl", 0.0)) - float(f.get("fee", 0.0)) for f in closes)
        wins = sum(1 for f in closes if float(f.get("pnl", 0.0)) - float(f.get("fee", 0.0)) > 0)
        fee = sum(float(f.get("fee", 0.0)) for f in fills)
        rows.append((sym, len(opens), len(closes),
                     f"{(wins / len(closes) * 100):.1f}%" if closes else "-",
                     f"{net:+.2f}", f"{fee:.2f}"))
        t0 = df15.dt.iloc[0]
        t1 = df15.dt.iloc[-1] + pd.Timedelta(minutes=15)

        full_png = img_dir / f"{sym}_15m_full.png"
        plot_symbol(sym, df15, orders, fills, end_ms, t0, t1, full_png,
                    f"{sym} 15m K 线 / 委托存活段 / 成交")
        imgs = f"<img src='{png_data_uri(full_png)}'/>"

        span_h = (t1 - t0).total_seconds() / 3600.0
        if span_h > args.zoom_hours:
            zoom_png = img_dir / f"{sym}_15m_zoom.png"
            z1 = t0 + pd.Timedelta(hours=args.zoom_hours)
            plot_symbol(sym, df15, orders, fills, end_ms, t0, z1, zoom_png,
                        f"{sym} 首 {args.zoom_hours:.0f}h 放大：TP/SL 与单根 15m 振幅")
            imgs += f"<img src='{png_data_uri(zoom_png)}'/>"

        sections.append(
            f"<h2>{sym}</h2>"
            f"<p class='muted'>实线=开仓挂单存活段（绿多/红空），竖线=委托下达点；虚线=TP/SL 等 reduce_only 挂单；"
            f"▲/▼=开仓成交；×=平仓成交（红=止损，绿=止盈，橙=追踪，紫=回撤保护，青=1m双顶）。</p>"
            + imgs
        )

    stats = [
        ("区间", pd.Timestamp(start_ms, unit="ms", tz="UTC").tz_convert("Asia/Shanghai").strftime("%Y-%m-%d")
         + " ~ " + pd.Timestamp(end_ms, unit="ms", tz="UTC").tz_convert("Asia/Shanghai").strftime("%Y-%m-%d")),
        ("净盈亏", f"{out['net_pnl']:+.2f} USDT ({out['return_pct']:+.2f}%)"),
        ("期末权益", f"{out['final_equity']:.2f} USDT"),
        ("成交", f"{out['fill_count']} 笔（开 {out['open_fills']} / 平 {out['close_fills']}）"),
        ("手续费", f"{out['fees_paid']:.2f} USDT"),
        ("强平", f"{out['liquidation_count']} 次"),
        ("口径", str(out.get("entry_fast_mode", ""))),
    ]
    cards = "".join(f"<div class='stat'><span>{k}</span><strong>{v}</strong></div>" for k, v in stats)
    table = (
        "<table><thead><tr><th>币种</th><th>开仓</th><th>平仓</th><th>胜率</th>"
        "<th>净盈亏(USDT)</th><th>手续费(USDT)</th></tr></thead><tbody>"
        + "".join(
            "<tr>" + "".join(f"<td>{c}</td>" for c in row) + "</tr>" for row in rows
        )
        + "</tbody></table>"
    )
    html_text = f"""<!DOCTYPE html>
<html lang="zh-CN"><head><meta charset="utf-8">
<title>bigbi 回测 15m 委托图</title>
<style>
 body {{ margin:0; padding:22px 28px 40px; background:#f1f5f9; color:#0f172a;
        font:14px/1.6 -apple-system,"Segoe UI","Microsoft YaHei",sans-serif; }}
 h1 {{ font-size:21px; margin:0 0 12px; }}
 h2 {{ font-size:16px; margin:26px 0 8px; }}
 .stats {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(170px,1fr)); gap:10px; margin-bottom:14px; }}
 .stat {{ background:#fff; border:1px solid #e2e8f0; border-radius:8px; padding:10px 12px; }}
 .stat span {{ color:#64748b; font-size:12px; display:block; }}
 .stat strong {{ font-size:16px; }}
 .muted {{ color:#64748b; font-size:12px; margin:4px 0 8px; }}
 img {{ width:100%; height:auto; background:#fff; border:1px solid #e2e8f0; border-radius:8px; margin-bottom:12px; }}
 table {{ width:100%; border-collapse:collapse; background:#fff; font-size:13px;
          border:1px solid #e2e8f0; border-radius:8px; overflow:hidden; margin-bottom:16px; }}
 th,td {{ padding:7px 10px; border-bottom:1px solid #eef2f7; text-align:right; }}
 th {{ background:#f8fafc; color:#475569; }}
 th:first-child,td:first-child {{ text-align:left; }}
</style></head><body>
<h1>回测 15m K 线 · 委托/成交图</h1>
<div class="stats">{cards}</div>
{table}
{''.join(sections)}
</body></html>"""
    html_path = ROOT / args.html
    html_path.parent.mkdir(parents=True, exist_ok=True)
    html_path.write_text(html_text, encoding="utf-8")
    print(f"[plot] 已生成 {html_path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
