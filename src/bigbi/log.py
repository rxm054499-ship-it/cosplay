"""日志：控制台彩色 + 落盘纯文本。

目录：`logs/<account>/<YYYY-MM-DD>/`
- `app.log`    运行日志（启动、行情、决策、错误）
- `orders.log` 委托日志（下单/撤单/成交，含触发该单的指标与风控数据，人读）
- `okxdata.log` OKX 错误返回（只记 HTTP 非 200 / 业务码非 0 / 网络异常，排查用）

格式：`HH:mm:ss.mmm | LVL | 模块 | 内容`
- 落盘不带 ANSI 颜色码（方便 grep）；
- 按账户隔离、按日期目录切分；
- 只保留人读文本，不做机器解析格式（见 07-日志与行情指标方案）。
"""

from __future__ import annotations

import datetime
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[2]

_LEVELS = {"DEBUG": 10, "INFO": 20, "TRADE": 25, "WARN": 30, "ERROR": 40}
_COLORS = {
    "DEBUG": "\x1b[90m",
    "INFO": "\x1b[37m",
    "TRADE": "\x1b[36m",
    "WARN": "\x1b[33m",
    "ERROR": "\x1b[31m",
}
_RESET = "\x1b[0m"


class Logger:
    def __init__(self, account_name: str, level: str = "info", console: bool = True):
        self.base = _REPO_ROOT / "logs" / account_name
        self.base.mkdir(parents=True, exist_ok=True)
        self.dir = self.base
        self.console = console
        self._threshold = _LEVELS.get(level.upper(), 20)
        self._streams: dict[str, object] = {}
        self._date = ""

    def _stream(self, name: str):
        """按日切分：日期变化时换到 `logs/<account>/<YYYY-MM-DD>/` 并重开文件。"""
        today = datetime.date.today().isoformat()
        if self._date != today:
            for stream in self._streams.values():
                stream.close()
            self._streams = {}
            self.dir = self.base / today
            self.dir.mkdir(parents=True, exist_ok=True)
            self._date = today
        stream = self._streams.get(name)
        if stream is None:
            stream = open(self.dir / f"{name}.log", "a", encoding="utf-8")
            self._streams[name] = stream
        return stream

    def _write(self, filename: str, level: str, module: str, message: str, *, echo: bool) -> None:
        now = datetime.datetime.now()
        stamp = f"{now:%H:%M:%S}.{now.microsecond // 1000:03d}"
        plain = f"{stamp} | {level:<5} | {module:<10} | {message}"
        stream = self._stream(filename)
        stream.write(plain + "\n")
        stream.flush()
        if self.console and echo:
            color = _COLORS.get(level, "")
            print(f"{color}{plain}{_RESET}" if color else plain, flush=True)

    def log(self, level: str, module: str, message: str) -> None:
        if _LEVELS.get(level, 20) < self._threshold:
            return
        self._write("app", level, module, message, echo=True)

    def order(self, module: str, message: str) -> None:
        """委托日志：同时落 orders.log 并打印到控制台。"""
        self._write("orders", "TRADE", module, message, echo=True)

    def raw(self, module: str, message: str) -> None:
        """OKX 错误返回：只落 okxdata.log，不打印到控制台（避免刷屏）。"""
        self._write("okxdata", "ERR ", module, message, echo=False)

    def debug(self, module: str, message: str) -> None:
        self.log("DEBUG", module, message)

    def info(self, module: str, message: str) -> None:
        self.log("INFO", module, message)

    def trade(self, module: str, message: str) -> None:
        self.log("TRADE", module, message)

    def warn(self, module: str, message: str) -> None:
        self.log("WARN", module, message)

    def error(self, module: str, message: str) -> None:
        self.log("ERROR", module, message)

    def close(self) -> None:
        for stream in self._streams.values():
            stream.close()
        self._streams = {}


def fmt_price(x: float) -> str:
    """按量级自动选小数位，带千分位。"""
    a = abs(x)
    if a >= 1000:
        digits = 1
    elif a >= 100:
        digits = 2
    elif a >= 1:
        digits = 3
    elif a >= 0.01:
        digits = 5
    else:
        digits = 7
    return f"{x:,.{digits}f}"


def fmt_pct(x: float, signed: bool = True) -> str:
    return f"{x * 100:+.2f}%" if signed else f"{x * 100:.2f}%"


def fmt_opt(x: float | None, formatter=fmt_price) -> str:
    return "—" if x is None else formatter(x)


def render_report(report: dict) -> list[str]:
    """把一个 MarketReport 渲染成对齐的多行文本（供 make 日志逐行打印）。"""
    lines = [
        f"  {'window':<8} {'last':>12} {'chg%':>9} {'amp%':>9} {'high':>12} {'low':>12}",
    ]
    for w in report["windows"]:
        lines.append(
            f"  {w['name']:<8} {fmt_price(w['last']):>12} "
            f"{fmt_pct(w['chg_pct']):>9} {fmt_pct(w['amp_pct'], signed=False):>9} "
            f"{fmt_price(w['high']):>12} {fmt_price(w['low']):>12}"
        )
    lines.append(
        f"  ema_short={fmt_opt(report['ema_short'])}  "
        f"ema_mid={fmt_opt(report['ema_mid'])}  "
        f"ema_long={fmt_opt(report['ema_long'])}"
    )
    upper = report["band_upper"]
    lower = report["band_lower"]
    band = "—" if upper is None or lower is None else f"[{fmt_price(lower)} .. {fmt_price(upper)}]"
    lines.append(
        f"  band={band}  width={fmt_pct(report['band_width_pct'], signed=False)}"
    )
    gate = "OPEN" if report["gate_open"] else "CLOSED"
    lines.append(
        f"  emamax={fmt_opt(report['emamax'])}  emamin={fmt_opt(report['emamin'])}  "
        f"vol={fmt_pct(report['volatility'], signed=False)}  gate={gate}"
    )
    lines.append(
        f"  price_from_emamax={fmt_opt(report['price_from_emamax_pct'], fmt_pct)}  "
        f"price_from_emamin={fmt_opt(report['price_from_emamin_pct'], fmt_pct)}  "
        f"swing_amp={fmt_opt(report.get('swing_amp_pct'), fmt_pct)}  "
        f"ready={'YES' if report['ready'] else 'NO'}  bars={report['bars']}"
    )
    return lines
