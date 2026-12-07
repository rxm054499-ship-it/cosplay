"""回测 HTML 可视化报告（纯展示层，不参与决策，不影响引擎结果）。

输入只有 `runner.run(..., with_context=True)` 返回的 `(out, payload)`：
- `out`：Rust 回测结果（权益曲线、成交、决策原因计数、期末持仓/挂单）；
- `payload`：回测输入（K 线、合约规格、策略参数），仅用于价格曲线。

产物是单文件 HTML（内联 CSS/SVG，无外部依赖），可直接用浏览器打开。
"""

from __future__ import annotations

import html
import re

from bigbi.data.candles import ts_to_str

# 决策/平仓原因码的中文注解（未知 code 原样显示，避免丢信息）。
REASON_CN: dict[str, str] = {
    "band_no_signal": "无入场信号",
    "band_no_data": "K线数据不足",
    "band_vol_spike": "单根1m振幅超过阈值（只撤逆势侧）",
    "band_low_containment": "带内收盘占比不足",
    "band_trend_too_strong": "趋势过强（逆势禁入）",
    "band_bad_width_bps": "带宽超出bps范围",
    "band_not_touched": "未触及极值轨",
    "band_cancel_invalid": "结构失效撤单",
    "band_entry_long": "多头首仓",
    "band_entry_short": "空头首仓",
    "band_entry_long_secondary": "多头补仓",
    "band_entry_short_secondary": "空头补仓",
    "band_breakout_long": "向上突破回踩做多",
    "band_breakout_short": "向下突破回踩做空",
    "band_breakout_long_lowq": "向上突破回踩做多（1m质量不足·降仓）",
    "band_breakout_short_lowq": "向下突破回踩做空（1m质量不足·降仓）",
    "band_soft_reduce": "软减仓",
    "band_loss_reduce_t1": "亏损减仓·第1档",
    "band_loss_reduce_t2": "亏损减仓·第2档",
    "band_loss_reduce_t3": "亏损减仓·第3档",
    "band_profit_take": "盈利阀·80%全平",
    "band_time_stall_close": "持仓超时·浮盈未创新高平仓",
    "band_lock_tp_center": "双盈·中轨滚盈平仓",
    "band_owol_add_long": "一盈一亏·加仓多头",
    "band_owol_add_short": "一盈一亏·加仓空头",
    "band_owol_reduce": "一盈一亏·减仓不利侧",
    "band_closeall_invalid": "结构失效全平",
    "band_closeall_hard_stop": "硬止损全平",
    "band_closeall_lock_timeout": "锁仓超时全平",
    "band_hedge_stop": "对冲止损",
    "band_unlock_1": "解锁第一档",
    "band_unlock_2": "解锁剩余",
    "band_orders_resting": "档位已挂满，静默等待",
    "band_max_rungs": "档位数量已达上限",
    "band_price_cross_mark": "价格穿越标记价，暂不挂单",
    "band_hedge_min_size": "锁仓量低于最小下单量",
    "band_tp_requote": "止盈单重挂",
    "band_tp_dust": "碎仓一次性止盈",
    "band_tp_full": "止盈全平（旧版）",
    "hard_stop_loss": "强制平仓（保证金不足）",
    "band_flip_close": "结构翻转平仓",
    "band_lock_timeout": "锁仓超时",
}

REASON_PREFIX_CN: list[tuple[str, str]] = [
    ("band_entry_long_secondary_l", "多头补仓档位"),
    ("band_entry_short_secondary_l", "空头补仓档位"),
    ("band_entry_long_l", "多头入场档位"),
    ("band_entry_short_l", "空头入场档位"),
    ("band_trend_add_long_l", "趋势追多档位"),
    ("band_trend_add_short_l", "趋势追空档位"),
    ("band_tp_l", "止盈档位"),
    ("band_rung_", "加仓档位"),
    ("band_hedge", "锁仓对冲"),
    ("band_unlock_", "解锁"),
]

# 各周期面板展示的“自己的轨道”：15m 用结构带，1h/4h 用摆动高低轨。
TRACKS: dict[str, dict] = {
    "1h": {
        "lo": "track_1h_lo",
        "hi": "track_1h_hi",
        "color": "#7c3aed",
        "dash": "6 4",
        "label": "1h 摆动轨",
    },
    "4h": {
        "lo": "track_4h_lo",
        "hi": "track_4h_hi",
        "color": "#ea580c",
        "dash": "10 4 2 4",
        "label": "4h 摆动轨",
    },
}


def reason_label(code: str, with_code: bool = True) -> str:
    code = str(code or "")
    if not code:
        return ""
    label = ""
    if code in REASON_CN:
        label = REASON_CN[code]
    else:
        for prefix, cn in REASON_PREFIX_CN:
            if code.startswith(prefix):
                label = cn
                break
    if not label:
        return code
    return f"{label}（{code}）" if with_code else label


def _side_cn(side: str) -> str:
    return "多" if side == "long" else "空"


def _esc(value) -> str:
    return html.escape(str(value))


def _num(value: float, digits: int = 2) -> str:
    return f"{value:,.{digits}f}"


def _action(fill: dict) -> str:
    kind = "平仓" if fill.get("reduce_only") else "开仓"
    return f"{kind} {reason_label(fill.get('reason', ''))}".strip()


def _is_buy(fill: dict) -> bool:
    """买入意图：开多或平空；卖出意图：开空或平多。"""
    return (fill["side"] == "long") != bool(fill.get("reduce_only"))


def _triangle(x: float, y: float, buy: bool, size: float, hollow: bool, label: str) -> str:
    """向上三角=买入意图，向下三角=卖出意图；空心=平仓，实心=开仓。"""
    if buy:
        d = f"M {x:.1f} {y - size:.1f} L {x - size * 0.9:.1f} {y + size * 0.7:.1f} L {x + size * 0.9:.1f} {y + size * 0.7:.1f} Z"
    else:
        d = f"M {x:.1f} {y + size:.1f} L {x - size * 0.9:.1f} {y - size * 0.7:.1f} L {x + size * 0.9:.1f} {y - size * 0.7:.1f} Z"
    color = "#16a34a" if buy else "#dc2626"
    fill = "#ffffff" if hollow else color
    return (
        f"<path d='{d}' fill='{fill}' stroke='{color}' stroke-width='1.4'>"
        f"<title>{_esc(label)}</title></path>"
    )


# ---------------------------------------------------------------------------
# SVG 图表
# ---------------------------------------------------------------------------


def _scale(values: list[float]) -> tuple[float, float]:
    lo, hi = min(values), max(values)
    if hi <= lo:
        pad = max(abs(hi) * 0.001, 1.0)
        return lo - pad, hi + pad
    pad = (hi - lo) * 0.06
    return lo - pad, hi + pad


def _xy(
    ts: float,
    value: float,
    *,
    ts0: float,
    ts1: float,
    lo: float,
    hi: float,
    width: float,
    height: float,
    left: float,
    top: float,
) -> tuple[float, float]:
    x = left + (ts - ts0) / max(1.0, ts1 - ts0) * width
    y = top + (hi - value) / max(1e-12, hi - lo) * height
    return x, y


def _path(points: list[tuple[float, float]]) -> str:
    if not points:
        return ""
    return "M" + " L".join(f"{x:.2f},{y:.2f}" for x, y in points)


def _equity_svg(out: dict) -> str:
    curve = [(int(ts), float(eq)) for ts, eq in out.get("equity_curve") or []]
    if len(curve) < 2:
        return "<p class='muted'>权益曲线数据不足。</p>"
    width, height = 1060, 300
    left, top, right, bottom = 64, 16, 76, 40
    ts0, ts1 = curve[0][0], curve[-1][0]
    values = [eq for _, eq in curve] + [float(out["starting_balance_usdt"])]
    lo, hi = _scale(values)
    plot_w = width - left - right
    plot_h = height - top - bottom

    pts = [
        _xy(ts, eq, ts0=ts0, ts1=ts1, lo=lo, hi=hi, width=plot_w, height=plot_h, left=left, top=top)
        for ts, eq in curve
    ]
    line = _path(pts)
    area = line + f" L{pts[-1][0]:.2f},{top + plot_h:.2f} L{pts[0][0]:.2f},{top + plot_h:.2f} Z"
    base_y = _xy(ts0, float(out["starting_balance_usdt"]), ts0=ts0, ts1=ts1, lo=lo, hi=hi,
                 width=plot_w, height=plot_h, left=left, top=top)[1]

    # 平仓成交点投到最近一条权益曲线点，帮助定位“策略在哪里做了委托”。
    marks = []
    for fill in out.get("fills") or []:
        if not fill.get("reduce_only"):
            continue
        ts = int(fill["ts_ms"])
        eq = min(curve, key=lambda c: abs(c[0] - ts))[1]
        x, y = _xy(ts, eq, ts0=ts0, ts1=ts1, lo=lo, hi=hi, width=plot_w, height=plot_h,
                   left=left, top=top)
        color = "#16a34a" if fill["side"] == "long" else "#dc2626"
        label = f"{ts_to_str(ts)} {fill['symbol']} {_side_cn(fill['side'])} {_action(fill)}"
        marks.append(
            _triangle(x, y, _is_buy(fill), 4.0, bool(fill.get("reduce_only")), label)
        )

    return f"""
<svg viewBox="0 0 {width} {height}" class="chart" role="img" aria-label="权益曲线">
  <rect x="{left}" y="{top}" width="{plot_w}" height="{plot_h}" fill="#f8fafc"/>
  <path d="{area}" fill="url(#eqfill)" stroke="none"/>
  <path d="{line}" fill="none" stroke="#2563eb" stroke-width="1.8"/>
  <line x1="{left}" y1="{base_y:.2f}" x2="{left + plot_w}" y2="{base_y:.2f}"
        stroke="#94a3b8" stroke-dasharray="5 5"/>
  {''.join(marks)}
  <text x="{left}" y="{height - 12}" class="axis">{_esc(ts_to_str(ts0))}</text>
  <text x="{left + plot_w}" y="{height - 12}" class="axis" text-anchor="end">{_esc(ts_to_str(ts1))}</text>
  <text x="{left + plot_w + 8}" y="{top + 10}" class="axis">{_num(hi)}</text>
  <text x="{left + plot_w + 8}" y="{top + plot_h}" class="axis">{_num(lo)}</text>
  <defs>
    <linearGradient id="eqfill" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="#2563eb" stop-opacity="0.22"/>
      <stop offset="100%" stop-color="#2563eb" stop-opacity="0.02"/>
    </linearGradient>
  </defs>
</svg>"""


def _finite(value) -> float | None:
    try:
        num = float(value)
    except (TypeError, ValueError):
        return None
    if num != num or num in (float("inf"), float("-inf")) or num <= 0:
        return None
    return num


def _resample_bars(bars: list[dict], timeframe_ms: int) -> list[dict]:
    if timeframe_ms <= 60_000:
        return bars
    out: list[dict] = []
    cur: dict | None = None
    for bar in bars:
        ts = int(bar["ts_ms"])
        bucket = ts - ts % timeframe_ms
        if cur is None or cur["ts_ms"] != bucket:
            if cur is not None:
                out.append(cur)
            cur = {
                "ts_ms": bucket,
                "open": float(bar["open"]),
                "high": float(bar["high"]),
                "low": float(bar["low"]),
                "close": float(bar["close"]),
                "volume": float(bar.get("volume", 0.0)),
            }
        else:
            cur["high"] = max(cur["high"], float(bar["high"]))
            cur["low"] = min(cur["low"], float(bar["low"]))
            cur["close"] = float(bar["close"])
            cur["volume"] += float(bar.get("volume", 0.0))
    if cur is not None:
        out.append(cur)
    return out


def _price_svg(
    symbol: str,
    candles: list[dict],
    fills: list[dict],
    start_ms: int,
    end_ms: int,
    band_rows: list[dict] | None = None,
    timeframe_ms: int = 60_000,
    track: str = "15m",
) -> str:
    raw = [b for b in candles if start_ms <= int(b["ts_ms"]) <= end_ms]
    bars = _resample_bars(raw, timeframe_ms)
    if len(bars) < 2:
        return "<p class='muted'>区间内 K 线不足。</p>"
    band_rows = band_rows or []
    track_cfg = TRACKS.get(track)
    is_band = track == "15m"
    width, height = 1060, 340
    left, top, right, bottom = 64, 14, 72, 34
    ts0 = int(bars[0]["ts_ms"])
    ts1 = int(bars[-1]["ts_ms"]) + timeframe_ms

    values = [float(b["close"]) for b in bars]
    values += [float(b["high"]) for b in bars] + [float(b["low"]) for b in bars]
    if track_cfg:
        scale_keys = (track_cfg["lo"], track_cfg["hi"])
    elif is_band:
        scale_keys = (
            "lo",
            "hi",
            "center",
            "extreme_lo",
            "extreme_hi",
            "center_next",
            "hi_next",
            "lo_next",
        )
    else:
        scale_keys = ()
    for row in band_rows:
        for key in scale_keys:
            value = _finite(row.get(key))
            if value is not None:
                values.append(value)
    lo, hi = _scale(values)
    plot_w = width - left - right
    plot_h = height - top - bottom

    def pt(ts: int, value: float) -> tuple[float, float]:
        return _xy(
            ts, value, ts0=ts0, ts1=ts1, lo=lo, hi=hi,
            width=plot_w, height=plot_h, left=left, top=top,
        )

    if len(bars) <= 400 and timeframe_ms >= 900_000:
        body = max(1.0, plot_w / max(1, len(bars)) * 0.62)
        parts = []
        for bar in bars:
            x = pt(int(bar["ts_ms"]) + timeframe_ms // 2, float(bar["close"]))[0]
            y_hi = pt(0, float(bar["high"]))[1]
            y_lo = pt(0, float(bar["low"]))[1]
            y_open = pt(0, float(bar["open"]))[1]
            y_close = pt(0, float(bar["close"]))[1]
            color = "#16a34a" if float(bar["close"]) >= float(bar["open"]) else "#dc2626"
            parts.append(
                f"<line x1='{x:.1f}' y1='{y_hi:.1f}' x2='{x:.1f}' y2='{y_lo:.1f}' "
                f"stroke='{color}' stroke-width='0.8'/>"
            )
            y_top = min(y_open, y_close)
            body_h = max(0.8, abs(y_close - y_open))
            parts.append(
                f"<rect x='{x - body / 2:.1f}' y='{y_top:.1f}' width='{body:.1f}' "
                f"height='{body_h:.1f}' fill='{color}'/>"
            )
        price_layer = "".join(parts)
    else:
        stride = max(1, len(bars) // 900)
        close_pts = [
            pt(int(b["ts_ms"]) + timeframe_ms // 2, float(b["close"])) for b in bars[::stride]
        ]
        price_layer = (
            f"<path d='{_path(close_pts)}' fill='none' stroke='#334155' stroke-width='1.3'/>"
        )

    step = max(1, len(band_rows) // 400)
    sampled = band_rows[::step]

    def series_path(key: str) -> str:
        pts = []
        for row in sampled:
            value = _finite(row.get(key))
            if value is not None:
                pts.append(pt(int(row["ts_ms"]), value))
        return _path(pts)

    band_area = ""
    ladder_marks: list[str] = []
    order_band_areas: list[str] = []
    rail_labels = ""
    if is_band:
        lo_pts: list[tuple[float, float]] = []
        hi_pts: list[tuple[float, float]] = []
        for row in sampled:
            low, high = _finite(row.get("lo")), _finite(row.get("hi"))
            if low is not None and high is not None:
                lo_pts.append(pt(int(row["ts_ms"]), low))
                hi_pts.append(pt(int(row["ts_ms"]), high))
        if len(lo_pts) >= 2:
            hull = lo_pts + list(reversed(hi_pts))
            band_area = "M" + " L".join(f"{x:.2f},{y:.2f}" for x, y in hull) + " Z"

        def entry_color(entry: dict) -> str:
            if entry.get("paused"):
                return "#94a3b8"
            return "#16a34a" if entry.get("side") == "long" else "#dc2626"

        band_points: dict[str, dict[int, list[float]]] = {}
        for idx, row in enumerate(sampled):
            ts = int(row["ts_ms"])
            for entry in row.get("entries") or []:
                color = entry_color(entry)
                band_lo = _finite(entry.get("band_lo"))
                band_hi = _finite(entry.get("band_hi"))
                if band_lo is None or band_hi is None or band_hi <= band_lo:
                    continue
                key = "paused" if entry.get("paused") else str(entry.get("side") or "long")
                span = band_points.setdefault(key, {}).get(idx)
                if span is None:
                    band_points[key][idx] = [band_lo, band_hi]
                else:
                    span[0] = min(span[0], band_lo)
                    span[1] = max(span[1], band_hi)
                prices = entry.get("prices") or []
                weights = entry.get("weights") or []
                if not prices:
                    continue
                max_w = max([float(w) for w in weights] + [1e-9])
                for i, price in enumerate(prices):
                    value = _finite(price)
                    if value is None:
                        continue
                    w = float(weights[i]) if i < len(weights) else 1.0 / len(prices)
                    x2, y = pt(ts, value)
                    stroke_w = 0.8 + 2.4 * min(1.0, w / max_w)
                    opacity = 0.35 + 0.55 * min(1.0, w / max_w)
                    ladder_marks.append(
                        f"<line x1='{x2 - 3.5:.1f}' y1='{y:.1f}' x2='{x2 + 3.5:.1f}' y2='{y:.1f}' "
                        f"stroke='{color}' stroke-width='{stroke_w:.2f}' stroke-opacity='{opacity:.2f}'/>"
                    )

        # 委托带做成背景色块（和阻力带底色同一层），曲线始终画在它上面。
        band_colors = {"long": "#16a34a", "short": "#dc2626", "paused": "#94a3b8"}
        for key, idx_map in band_points.items():
            indices = sorted(idx_map)
            runs: list[list[int]] = []
            cur = [indices[0]]
            for i in indices[1:]:
                if i == cur[-1] + 1:
                    cur.append(i)
                else:
                    runs.append(cur)
                    cur = [i]
            runs.append(cur)
            color = band_colors.get(key, "#94a3b8")
            fill_opacity = "0.10" if key == "paused" else "0.14"
            stroke = (
                f" stroke='{color}' stroke-width='0.8' stroke-dasharray='4 3'"
                if key == "paused"
                else " stroke='none'"
            )
            for run in runs:
                if len(run) == 1:
                    band_lo, band_hi = idx_map[run[0]]
                    x = pt(int(sampled[run[0]]["ts_ms"]), band_lo)[0]
                    order_band_areas.append(
                        f"<line x1='{x:.1f}' y1='{pt(0, band_hi)[1]:.1f}' "
                        f"x2='{x:.1f}' y2='{pt(0, band_lo)[1]:.1f}' "
                        f"stroke='{color}' stroke-width='2.0' stroke-opacity='0.25'/>"
                    )
                    continue
                top_edge = []
                bottom_edge = []
                for i in run:
                    band_lo, band_hi = idx_map[i]
                    x = pt(int(sampled[i]["ts_ms"]), band_lo)[0]
                    top_edge.append((x, pt(0, band_hi)[1]))
                    bottom_edge.append((x, pt(0, band_lo)[1]))
                d = "M" + " L".join(f"{x:.2f},{y:.2f}" for x, y in top_edge)
                d += " L" + " L".join(
                    f"{x:.2f},{y:.2f}" for x, y in reversed(bottom_edge)
                ) + " Z"
                order_band_areas.append(
                    f"<path d='{d}' fill='{color}' fill-opacity='{fill_opacity}'{stroke}/>"
                )

        hi_end = lo_end = None
        for row in reversed(sampled):
            if hi_end is None and _finite(row.get("hi")) is not None:
                hi_end = pt(int(row["ts_ms"]), float(row["hi"]))
            if lo_end is None and _finite(row.get("lo")) is not None:
                lo_end = pt(int(row["ts_ms"]), float(row["lo"]))
            if hi_end is not None and lo_end is not None:
                break
        if hi_end is not None:
            rail_labels += (
                f"<text x='{left + plot_w - 4:.1f}' y='{hi_end[1] - 4:.1f}' class='axis' "
                f"text-anchor='end' style='fill:#dc2626'>上轨·空头阻力</text>"
            )
        if lo_end is not None:
            rail_labels += (
                f"<text x='{left + plot_w - 4:.1f}' y='{lo_end[1] + 12:.1f}' class='axis' "
                f"text-anchor='end' style='fill:#16a34a'>下轨·多头支撑</text>"
            )

    marks = []
    for fill in fills:
        if fill["symbol"] != symbol:
            continue
        x, y = pt(int(fill["ts_ms"]), float(fill["price"]))
        label = (
            f"{ts_to_str(int(fill['ts_ms']))} {_side_cn(fill['side'])} {_action(fill)} "
            f"@{_num(float(fill['price']), 4)} size={_num(float(fill['size']), 4)} "
            f"reason={reason_label(fill.get('reason', ''))}"
        )
        marks.append(
            _triangle(x, y, _is_buy(fill), 5.5, bool(fill.get("reduce_only")), label)
        )

    band_layers = ""
    track_layers = ""
    if is_band:
        band_layers = f"""  <g class="layer-band">
  <path d="{band_area}" fill="#dbeafe" fill-opacity="0.55" stroke="none"/>
  <path d="{series_path('lo')}" fill="none" stroke="#16a34a" stroke-width="1.5"/>
  <path d="{series_path('hi')}" fill="none" stroke="#dc2626" stroke-width="1.5"/>
  <path d="{series_path('center')}" fill="none" stroke="#2563eb" stroke-width="1.0" stroke-opacity="0.8"/>
  </g>
  <g class="layer-extreme">
  <path d="{series_path('extreme_lo')}" fill="none" stroke="#f59e0b" stroke-width="0.9" stroke-opacity="0.85"/>
  <path d="{series_path('extreme_hi')}" fill="none" stroke="#f59e0b" stroke-width="0.9" stroke-opacity="0.85"/>
  </g>
  <g class="layer-forecast">
  <path d="{series_path('lo_next')}" fill="none" stroke="#16a34a" stroke-width="0.9" stroke-opacity="0.5"/>
  <path d="{series_path('hi_next')}" fill="none" stroke="#dc2626" stroke-width="0.9" stroke-opacity="0.5"/>
  </g>
"""
    elif track_cfg:
        color = track_cfg["color"]
        dash = track_cfg["dash"]
        track_layers = f"""  <g class="layer-track">
  <path d="{series_path(track_cfg['hi'])}" fill="none" stroke="{color}" stroke-width="1.6" stroke-dasharray="{dash}"/>
  <path d="{series_path(track_cfg['lo'])}" fill="none" stroke="{color}" stroke-width="1.6" stroke-dasharray="{dash}"/>
  </g>
"""
        for key, suffix, dy in (
            (track_cfg["hi"], "上沿", -4.0),
            (track_cfg["lo"], "下沿", 12.0),
        ):
            for row in reversed(sampled):
                value = _finite(row.get(key))
                if value is None:
                    continue
                x, y = pt(int(row["ts_ms"]), value)
                rail_labels += (
                    f"<text x='{left + plot_w - 4:.1f}' y='{y + dy:.1f}' class='axis' "
                    f"text-anchor='end' style='fill:{color}'>{track_cfg['label']}·{suffix}</text>"
                )
                break

    return f"""
<svg viewBox="0 0 {width} {height}" class="price" role="img" aria-label="{_esc(symbol)} 价格与周期轨道">
  <rect x="{left}" y="{top}" width="{plot_w}" height="{plot_h}" fill="#f8fafc"/>
{band_layers}{track_layers}  <g class="layer-orders">{''.join(order_band_areas)}</g>
  {price_layer}
  <g class="layer-orders">{''.join(ladder_marks)}</g>
  <g class="layer-fills">{''.join(marks)}</g>
  <g class="layer-band">{rail_labels}</g>
  <text x="8" y="{top + 10}" class="axis">{_num(hi, 4)}</text>
  <text x="8" y="{top + plot_h}" class="axis">{_num(lo, 4)}</text>
  <text x="{left}" y="{height - 8}" class="axis">{_esc(ts_to_str(ts0))}</text>
  <text x="{left + plot_w}" y="{height - 8}" class="axis" text-anchor="end">{_esc(ts_to_str(ts1))}</text>
</svg>"""


def _band_status_note(rows: list[dict]) -> str:
    if not rows:
        return "<p class='muted legend'>无阻力带诊断数据。</p>"
    counts: dict[str, int] = {}
    for row in rows:
        key = "valid" if row.get("valid") else str(row.get("invalid_reason") or "invalid")
        counts[key] = counts.get(key, 0) + 1
    total = max(1, len(rows))
    parts = []
    for code, n in sorted(counts.items(), key=lambda kv: (-kv[1], kv[0])):
        label = "结构有效" if code == "valid" else reason_label(code)
        parts.append(f"{_esc(label)} {n} ({n / total * 100:.0f}%)")
    regimes: dict[str, int] = {}
    for row in rows:
        key = str(row.get("regime") or "range")
        regimes[key] = regimes.get(key, 0) + 1
    regime_cn = {"range": "区间", "breakout_up": "向上突破", "breakout_down": "向下突破"}
    regime_txt = " · ".join(
        f"{regime_cn.get(key, key)} {n}"
        for key, n in sorted(regimes.items(), key=lambda kv: (-kv[1], kv[0]))
    )
    entry_rows = sum(1 for row in rows if row.get("entries"))
    forecast_rows = sum(1 for row in rows if row.get("forecast_active"))
    return (
        f"<p class='muted legend'>结构状态：{' · '.join(parts)}；"
        f"切轨状态：{regime_txt}；"
        f"有候选入场 {entry_rows}/{len(rows)} 根 15m；"
        f"预测轨生效 {forecast_rows}/{len(rows)} 根。</p>"
    )


# ---------------------------------------------------------------------------
# 表格与统计
# ---------------------------------------------------------------------------


def _stat_rows(out: dict, fills: list[dict]) -> list[dict]:
    rows: dict[str, dict] = {}
    for fill in fills:
        row = rows.setdefault(
            fill["symbol"],
            {"symbol": fill["symbol"], "open": 0, "close": 0, "wins": 0, "pnl": 0.0, "fee": 0.0},
        )
        row["fee"] += float(fill.get("fee", 0.0))
        if fill.get("reduce_only"):
            row["close"] += 1
            net = float(fill.get("pnl", 0.0)) - float(fill.get("fee", 0.0))
            row["pnl"] += net
            if net > 0:
                row["wins"] += 1
        else:
            row["open"] += 1
    return sorted(rows.values(), key=lambda r: r["symbol"])


def _reason_rows(fills: list[dict]) -> list[dict]:
    rows: dict[str, dict] = {}
    for fill in fills:
        if not fill.get("reduce_only"):
            continue
        code = str(fill.get("reason", ""))
        row = rows.setdefault(code, {"code": code, "count": 0, "pnl": 0.0})
        row["count"] += 1
        row["pnl"] += float(fill.get("pnl", 0.0)) - float(fill.get("fee", 0.0))
    return sorted(rows.values(), key=lambda r: (-abs(r["pnl"]), r["code"]))


DECISION_HIDDEN_PREFIXES = ("band_rung_", "band_unlock_", "band_hedge")


_TIER_RE = re.compile(r"_l(\d+)$")


def _tier_of(reason: str) -> int | None:
    """从 reason 末尾取档位号（`..._l0` / `band_tp_l2`）；无档位返回 None。"""
    match = _TIER_RE.search(str(reason or ""))
    return int(match.group(1)) if match else None


def _open_category(reason: str) -> str:
    if "_secondary_" in reason:
        return "补仓"
    if reason.startswith("band_trend_add_"):
        return "追仓"
    if reason.startswith("band_entry_"):
        return "入场"
    return "其他"


def _notional(fill: dict) -> float:
    """名义成交额（USDT）：数量 × 成交价。

    回测 fills 的数量是基础币数量（= 张数 × 合约面值），因此直接乘成交价即为 USDT 名义额。
    """
    return float(fill["size"]) * float(fill["price"])


def _open_tier_rows(fills: list[dict]) -> list[list[str]]:
    """开仓逐档实际成交：按 (类别, 档位) 聚合，不做均分假设。"""
    groups: dict[tuple[str, int], list[dict]] = {}
    for fill in fills:
        if fill.get("reduce_only"):
            continue
        tier = _tier_of(fill.get("reason", ""))
        if tier is None:
            continue
        groups.setdefault((_open_category(str(fill["reason"])), tier), []).append(fill)
    order = {"入场": 0, "补仓": 1, "追仓": 2, "其他": 3}
    rows: list[list[str]] = []
    for (category, tier), items in sorted(
        groups.items(), key=lambda kv: (order.get(kv[0][0], 9), kv[0][1])
    ):
        notion = [_notional(f) for f in items]
        size = sum(float(f["size"]) for f in items)
        label = "首仓" if category == "入场" and tier == 0 else f"第{tier}档"
        rows.append(
            [
                _esc(category),
                _esc(label),
                str(len(items)),
                _num(sum(notion) / len(notion)),
                _num(min(notion)),
                _num(max(notion)),
                _num(size / len(items), 4),
            ]
        )
    return rows


def _close_tier_rows(fills: list[dict]) -> list[list[str]]:
    """平仓止盈逐档实际成交：按档位聚合净盈利（pnl - fee），不做均分假设。"""
    groups: dict[int, list[dict]] = {}
    for fill in fills:
        if not fill.get("reduce_only"):
            continue
        reason = str(fill.get("reason", ""))
        tier = _tier_of(reason)
        if tier is None or not reason.startswith("band_tp"):
            continue
        groups.setdefault(tier, []).append(fill)
    rows: list[list[str]] = []
    for tier in sorted(groups):
        items = groups[tier]
        notion = [_notional(f) for f in items]
        net = [float(f.get("pnl", 0.0)) - float(f.get("fee", 0.0)) for f in items]
        wins = sum(1 for value in net if value > 0)
        label = "首档" if tier == 1 else f"第{tier}档"
        rows.append(
            [
                _esc(f"{label}（band_tp_l{tier}）"),
                str(len(items)),
                _num(sum(notion) / len(notion)),
                _num(sum(net) / len(net), 4),
                _num(sum(net)),
                f"{wins / len(items) * 100.0:.1f}%",
            ]
        )
    return rows


def _open_tier_table(fills: list[dict]) -> str:
    rows = _open_tier_rows(fills)
    if not rows:
        return "<p class='muted'>区间内没有可归类的开仓成交。</p>"
    return _table(
        ["开仓类别", "档位", "笔数", "平均名义成交(USDT)", "最小(USDT)", "最大(USDT)", "平均数量"],
        rows,
        "wide",
    )


def _close_tier_table(fills: list[dict]) -> str:
    rows = _close_tier_rows(fills)
    if not rows:
        return "<p class='muted'>区间内没有止盈档位成交。</p>"
    return _table(
        ["平仓档位", "笔数", "平均名义平仓额(USDT)", "平均净盈利(USDT)", "总净盈利(USDT)", "胜率"],
        rows,
        "wide",
    )


_DUAL_STATE_CN = {
    "both_win": "双双浮盈",
    "both_lose": "双双浮亏",
    "one_win_one_lose": "一盈一亏",
}


def _dual_state_rows(out: dict) -> list[list[str]]:
    """多空并存三状态统计。

    每根 15m K 线收盘采样一次（band_series 自带收盘价与中轨）：
    - 双双浮盈：多头入场价 < 收盘价 < 空头入场价；
    - 双双浮亏：空头入场价 < 收盘价 < 多头入场价；
    - 其余并存为一盈一亏。
    连续同状态合并为状态段；段内有任何成交（加仓/平仓）的段剔除（去重）。
    """
    series = [
        row
        for row in out.get("band_series") or []
        if row.get("center") is not None and row.get("close") is not None
    ]
    if not series:
        return []
    fills = sorted(out.get("fills") or [], key=lambda f: int(f["ts_ms"]))

    pos = {
        "long": {"size": 0.0, "avg": None},
        "short": {"size": 0.0, "avg": None},
    }
    states: list[tuple[int, str | None]] = []
    fill_idx = 0
    for row in sorted(series, key=lambda r: int(r["ts_ms"])):
        ts = int(row["ts_ms"])
        while fill_idx < len(fills) and int(fills[fill_idx]["ts_ms"]) <= ts:
            fill = fills[fill_idx]
            fill_idx += 1
            st = pos["long" if fill["side"] == "long" else "short"]
            qty = float(fill["size"])
            if not fill.get("reduce_only"):
                if st["size"] <= 1e-12:
                    st["avg"] = float(fill["price"])
                    st["size"] = qty
                else:
                    st["avg"] = (st["avg"] * st["size"] + float(fill["price"]) * qty) / (
                        st["size"] + qty
                    )
                    st["size"] += qty
            else:
                st["size"] = max(0.0, st["size"] - qty)
                if st["size"] <= 1e-12:
                    st["size"] = 0.0
                    st["avg"] = None
        close = float(row["close"])
        state: str | None = None
        long_p, short_p = pos["long"], pos["short"]
        if (
            long_p["size"] > 1e-12
            and short_p["size"] > 1e-12
            and long_p["avg"] is not None
            and short_p["avg"] is not None
        ):
            long_win = close > long_p["avg"]
            short_win = close < short_p["avg"]
            if long_win and short_win:
                state = "both_win"
            elif not long_win and not short_win:
                state = "both_lose"
            else:
                state = "one_win_one_lose"
        states.append((ts, state))

    # 合并连续同状态为状态段；非并存 K 线断开状态段。
    episodes: list[tuple[str, int, int, int]] = []  # (state, first_ts, last_ts, bars)
    for ts, state in states:
        if state is None:
            continue
        if episodes and episodes[-1][0] == state and ts - episodes[-1][2] <= 900_000:
            st, first_ts, _, bars = episodes[-1]
            episodes[-1] = (st, first_ts, ts, bars + 1)
        else:
            episodes.append((state, ts, ts, 1))

    fill_ts = [int(f["ts_ms"]) for f in fills]
    clean: dict[str, list[tuple[int, int, int]]] = {k: [] for k in _DUAL_STATE_CN}
    for state, first_ts, last_ts, bars in episodes:
        # 段内（首根收盘之后到末根收盘之间）有任何成交 → 剔除。
        if any(first_ts < t <= last_ts for t in fill_ts):
            continue
        clean[state].append((first_ts, last_ts, bars))

    total = sum(len(v) for v in clean.values())
    rows: list[list[str]] = []
    for key, cn in _DUAL_STATE_CN.items():
        eps = clean[key]
        bars = sum(b for _, _, b in eps)
        share = f"{len(eps) / total * 100.0:.1f}%" if total else "-"
        rows.append([cn, str(len(eps)), share, str(bars), f"{bars / len(eps):.1f}" if eps else "-"])
    return rows


def _dual_state_table(out: dict) -> str:
    rows = _dual_state_rows(out)
    if not rows or all(int(r[1]) == 0 for r in rows):
        return "<p class='muted'>区间内没有可统计的多空并存状态段（或全部被成交打断）。</p>"
    return _table(
        ["状态", "状态段数(去重)", "占比", "累计15m根数", "平均持续(根)"],
        rows,
        "wide",
    )




def _decision_rows(counts: dict[str, int]) -> list[dict]:
    totals: dict[tuple[str, str], int] = {}
    for key, value in (counts or {}).items():
        parts = key.split("|", 2)
        side = parts[1] if len(parts) >= 2 else "-"
        code = parts[2] if len(parts) == 3 else key
        if code.startswith(DECISION_HIDDEN_PREFIXES):
            continue
        totals[(side, code)] = totals.get((side, code), 0) + int(value)
    total = max(1, sum(totals.values()))
    return [
        {"side": side, "code": code, "count": n, "pct": n / total * 100.0}
        for (side, code), n in sorted(totals.items(), key=lambda kv: (-kv[1], kv[0]))
    ]


def _table(headers: list[str], rows: list[list[str]], cls: str = "") -> str:
    head = "".join(f"<th>{_esc(h)}</th>" for h in headers)
    body = "".join(
        "<tr>" + "".join(f"<td>{cell}</td>" for cell in row) + "</tr>" for row in rows
    )
    return f"<table class='{cls}'><thead><tr>{head}</tr></thead><tbody>{body}</tbody></table>"


def _open_orders_table(orders: list[dict]) -> str:
    if not orders:
        return "<p class='muted'>期末无挂单（区间内委托均已成交或撤销）。</p>"
    rows = [
        [
            _esc(o["symbol"]),
            _esc(_side_cn(o["side"])),
            _num(float(o["price"]), 4),
            _num(float(o["size"]), 4),
            "平仓" if o.get("reduce_only") else "开仓/加仓",
        ]
        for o in orders
    ]
    return _table(["币种", "方向", "价格", "数量", "类型"], rows)


def _per_symbol_table(out: dict, fills: list[dict]) -> str:
    rows = []
    for row in _stat_rows(out, fills):
        closes = row["close"]
        win_rate = (row["wins"] / closes * 100.0) if closes else 0.0
        rows.append(
            [
                _esc(row["symbol"]),
                str(row["open"]),
                str(closes),
                f"{win_rate:.1f}%",
                _num(row["pnl"]),
                _num(row["fee"], 4),
            ]
        )
    return _table(["币种", "开仓笔数", "平仓笔数", "胜率", "净盈亏(USDT)", "手续费(USDT)"], rows)


def _reason_pnl_table(fills: list[dict]) -> str:
    rows = [
        [_esc(reason_label(r["code"])), str(r["count"]), _num(r["pnl"])]
        for r in _reason_rows(fills)
    ]
    return _table(["平仓原因", "笔数", "净盈亏(USDT)"], rows)


def _decision_table(counts: dict[str, int]) -> str:
    rows = []
    for row in _decision_rows(counts):
        bar = f"<div class='bar' style='width:{max(0.5, row['pct']):.1f}%'></div>"
        side = {"long": "多", "short": "空"}.get(row["side"], "—")
        rows.append(
            [
                _esc(side),
                _esc(reason_label(row["code"], with_code=False)),
                str(row["count"]),
                f"{row['pct']:.1f}%",
                bar,
            ]
        )
    if not rows:
        return "<p class='muted'>本次回测没有决策计数。</p>"
    return _table(["方向", "原因（中文说明）", "次数", "占比", ""], rows, "wide")


# ---------------------------------------------------------------------------
# 入口
# ---------------------------------------------------------------------------


def render_html(out: dict, payload: dict) -> str:
    fills = out.get("fills") or []
    symbols = [s["symbol"] for s in payload.get("params", {}).get("symbols", [])]
    start_ms, end_ms = int(out["start_ms"]), int(out["end_ms"])
    return_pct = float(out["return_pct"])
    pnl_class = "pos" if float(out["net_pnl"]) >= 0 else "neg"
    band_by_symbol: dict[str, list[dict]] = {}
    for row in out.get("band_series") or []:
        band_by_symbol.setdefault(str(row.get("symbol", "")), []).append(row)
    timeframes = [
        ("15m", 900_000, "15m"),
        ("1h", 3_600_000, "1h"),
        ("4h", 14_400_000, "4h"),
        ("1d", 86_400_000, "none"),
    ]
    price_parts = []
    for sym in symbols:
        candles = payload.get("candles", {}).get(sym, [])
        band = band_by_symbol.get(sym, [])
        blocks = [
            f"<div class='tf'><div class='tf-title'>{label}</div>"
            f"{_price_svg(sym, candles, fills, start_ms, end_ms, band, tf_ms, track)}</div>"
            for label, tf_ms, track in timeframes
        ]
        # σ 已并入结构层的极值预测轨，这里不再单独画标准差面板。
        panels = "".join(blocks)
        price_parts.append(
            f"<section class='card chart-card'><h3>{_esc(sym)}</h3>{panels}"
            f"{_band_status_note(band)}"
            f"<p class='muted legend'>周期自上而下 15m / 1h / 4h / 1d（日图最后），每个面板只画该周期自己的轨道："
            f"15m 面板为结构带（红色实线=上轨·空头阻力，绿色实线=下轨·多头支撑，蓝色实线=EMA快慢均线中值（中枢），"
            f"橙色细实线=极值轨，浅红/浅绿细实线=预测上/下轨）；"
            f"1h 面板为紫色虚线=1h 摆动高低轨，4h 面板为橙色点划线=4h 摆动高低轨；"
            f"绿色/红色短线=候选多头/空头档位；"
            f"绿/红半透明色块=模型想象的多头/空头委托带（短线粗细=正态权重，不依赖是否成交），灰色虚线带=波动骤增暂停的逆势仓；"
            f"<span class='dot long'></span>多头 <span class='dot short'></span>空头成交 "
            f"（实心=开仓/加仓，空心=平仓/减仓）。</p></section>"
        )
    price_charts = "".join(price_parts)
    summary = [
        ("初始权益", f"{_num(float(out['starting_balance_usdt']))} USDT"),
        ("期末权益", f"{_num(float(out['final_equity']))} USDT"),
        ("净盈亏", f"{_num(float(out['net_pnl']))} USDT ({return_pct:+.2f}%)"),
        ("最大回撤", f"{_num(float(out['max_drawdown_pct']))}%"),
        ("成交", f"{out['fill_count']} 笔（开 {out['open_fills']} / 平 {out['close_fills']}）"),
        ("胜率", f"{_num(float(out['win_rate_pct']), 1)}%"),
        ("手续费", f"{_num(float(out['fees_paid']))} USDT"),
        ("ticks", f"{out['ticks']}"),
    ]
    cards = "".join(
        f"<div class='stat'><span>{_esc(k)}</span><strong>{_esc(v)}</strong></div>"
        for k, v in summary
    )
    note = (
        f"说明：秒级样本模式为 {_esc(out.get('entry_fast_mode', 'unknown'))}；"
        f"开仓挂撤口径为 {_esc(out.get('entry_quote_mode', 'off'))}；"
        "realtime_1s 使用真实逐秒成交，legacy_5m 是无秒级数据时的显式历史降级。"
        "回测结果由 Rust 决策与撮合产生，不代表实盘收益。"
    )
    return f"""<!DOCTYPE html>
<html lang="zh-CN">
<head>
<meta charset="utf-8">
<title>bigbi 回测报告 {_esc(ts_to_str(start_ms))} ~ {_esc(ts_to_str(end_ms))}</title>
<style>
  :root {{ color-scheme: light; }}
  body {{ margin: 0; padding: 24px 32px 40px; background: #f1f5f9;
         color: #0f172a; font: 14px/1.6 -apple-system, "Segoe UI", "Microsoft YaHei", sans-serif; }}
  h1 {{ font-size: 22px; margin: 0 0 4px; }}
  h2 {{ font-size: 17px; margin: 32px 0 12px; }}
  h3 {{ font-size: 14px; margin: 0 0 8px; }}
  .sub {{ color: #64748b; margin-bottom: 20px; }}
  .stats {{ display: grid; grid-template-columns: repeat(auto-fit, minmax(180px, 1fr)); gap: 12px; }}
  .stat, .card {{ background: #fff; border: 1px solid #e2e8f0; border-radius: 10px;
                  box-shadow: 0 1px 2px rgba(15, 23, 42, .04); }}
  .stat {{ padding: 12px 14px; display: flex; flex-direction: column; gap: 2px; }}
  .stat span {{ color: #64748b; font-size: 12px; }}
  .stat strong {{ font-size: 18px; }}
  .pos {{ color: #15803d; }} .neg {{ color: #b91c1c; }}
  .card {{ padding: 14px 16px; margin-bottom: 14px; }}
  .chart {{ width: 100%; height: auto; display: block; }}
  .price {{ width: 100%; height: auto; display: block; }}
  .tf {{ margin: 0 0 10px; }}
  .tf-title {{ font-size: 12px; color: #475569; margin: 0 0 2px; }}
  .grid {{ display: grid; grid-template-columns: 1fr; gap: 14px; }}
  .axis {{ font-size: 11px; fill: #64748b; }}
  .muted {{ color: #64748b; }}
  .legend {{ font-size: 12px; margin: 8px 0 0; }}
  .dot {{ display: inline-block; width: 9px; height: 9px; border-radius: 50%; margin-right: 4px; }}
  .dot.long {{ background: #16a34a; }} .dot.short {{ background: #dc2626; }}
  table {{ width: 100%; border-collapse: collapse; background: #fff; font-size: 13px; }}
  th, td {{ padding: 7px 10px; border-bottom: 1px solid #eef2f7; text-align: right; white-space: nowrap; }}
  th {{ background: #f8fafc; color: #475569; font-weight: 600; position: sticky; top: 0; }}
  th:first-child, td:first-child, th:nth-child(2), td:nth-child(2) {{ text-align: left; }}
  .wide {{ border: 1px solid #e2e8f0; border-radius: 10px; overflow: hidden; display: table; }}
  .bars {{ border: 1px solid #e2e8f0; border-radius: 10px; overflow: hidden; }}
  .bar {{ height: 8px; min-width: 2px; background: #3b82f6; border-radius: 4px; }}
  .note {{ background: #eff6ff; border: 1px solid #bfdbfe; border-radius: 10px;
           padding: 12px 14px; color: #1e3a8a; margin: 16px 0; }}
  details {{ margin-top: 10px; }} summary {{ cursor: pointer; color: #1d4ed8; }}
.layer-controls{{display:flex;flex-wrap:wrap;gap:16px;margin:8px 0 16px;font-size:13px;color:#334155}}
.layer-controls label{{display:flex;align-items:center;gap:5px;cursor:pointer;user-select:none}}
</style>
</head>
<body>
<h1>bigbi 回测可视化</h1>
<div class="sub">{_esc(ts_to_str(start_ms))} → {_esc(ts_to_str(end_ms))} ·
     {len(symbols)} 个币种 · {out['ticks']} 个决策 tick</div>
<div class="note">{note}</div>

<div class="stats">{cards}</div>

<h2>权益曲线</h2>
<section class="card">
  {_equity_svg(out)}
  <p class="muted legend">蓝线=组合权益；虚线=初始权益；圆点=平仓成交（悬停查看时间/币种/动作）。</p>
</section>

<h2>各币种价格与委托位置</h2>
<div class="layer-controls">
  <label><input type="checkbox" data-layer="layer-band" checked> 抵抗带</label>
  <label><input type="checkbox" data-layer="layer-orders" checked> 委托带</label>
  <label><input type="checkbox" data-layer="layer-extreme" checked> 极值轨</label>
  <label><input type="checkbox" data-layer="layer-forecast" checked> 预测轨</label>
  <label><input type="checkbox" data-layer="layer-fills" checked> 成交点</label>
</div>
<script>
document.querySelectorAll('.layer-controls input[data-layer]').forEach(function (cb) {{
  cb.addEventListener('change', function () {{
    document.querySelectorAll('g.' + cb.dataset.layer).forEach(function (g) {{
      g.style.display = cb.checked ? '' : 'none';
    }});
  }});
}});
</script>
<div class="grid">{price_charts}</div>

<h2>决策原因分析</h2>
<section class="card">
  <p class="muted">统计每个 tick、每个方向触发的原因码（按方向聚合）；用于判断哪些闸门/预算/方向锁在拦截委托。</p>
  {_decision_table(out.get('decision_counts') or {})}
</section>

<h2>分币种表现</h2>
<section class="card">{_per_symbol_table(out, fills)}</section>

<h2>平仓原因盈亏</h2>
<section class="card">{_reason_pnl_table(fills)}</section>

<h2>开仓分档平均成交</h2>
<section class="card">
  <p class="muted legend">按实际成交逐档统计，名义成交额 = 数量 × 成交价；不做均分假设，最小/最大直接暴露档内差异。首仓=入场档位 l0。</p>
  {_open_tier_table(fills)}
</section>

<h2>平仓分档平均盈利</h2>
<section class="card">
  <p class="muted legend">按实际成交逐档统计止盈平仓；净盈利 = pnl − fee。不做均分假设。</p>
  {_close_tier_table(fills)}
</section>

<h2>多空并存状态统计</h2>
<section class="card">
  <p class="muted legend">按每根 15m 收盘采样一次：双双浮盈 = 多头入场价 &lt; 收盘 &lt; 空头入场价；双双浮亏反之；其余并存为一盈一亏。连续同状态合并为状态段，段内有任何加仓/平仓成交的段剔除（去重）。</p>
  {_dual_state_table(out)}
</section>


<h2>期末挂单</h2>
<section class="card">{_open_orders_table(out.get('open_orders') or [])}</section>

<h2>期末持仓</h2>
<section class="card">
{
    _table(
        ["币种", "方向", "数量", "均价"],
        [
            [_esc(p["symbol"]), _esc(_side_cn(p["side"])), _num(float(p["size"]), 4), _num(float(p["entry_price"]), 4)]
            for p in (out.get("open_positions") or [])
        ],
    ) if out.get("open_positions") else "<p class='muted'>期末空仓。</p>"
}
</section>
</body>
</html>
"""
