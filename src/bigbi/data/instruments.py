"""合约规格：来自 OKX `GET /api/v5/public/instruments?instType=SWAP`。

只做规格换算（张数 <-> 基础币数量、价格 tick 对齐），不参与交易决策。
换算用 Decimal：避免 float 在 0.01/0.1 这类 ctVal 上产生向上漂移。
缺规格即 fail closed（error_contract.md）。
"""

from __future__ import annotations

import json
import time
from dataclasses import dataclass
from decimal import Decimal, InvalidOperation, ROUND_CEILING, ROUND_FLOOR
from pathlib import Path

_REPO_ROOT = Path(__file__).resolve().parents[3]
CACHE_PATH = _REPO_ROOT / "caches" / "instruments-SWAP.json"
CACHE_PATH_DEMO = _REPO_ROOT / "caches" / "instruments-SWAP-demo.json"
CACHE_MAX_AGE_S = 12 * 3600


class InstrumentError(Exception):
    pass


@dataclass(frozen=True)
class Instrument:
    inst_id: str
    ct_val: Decimal  # 每张合约的基础币数量
    lot_sz: Decimal  # 张数步长
    min_sz: Decimal  # 最小张数
    tick_sz: Decimal  # 价格最小变动
    state: str
    max_lever: Decimal = Decimal("100")  # OKX 允许的最大杠杆


def _dec(row: dict, key: str) -> Decimal:
    if key not in row or str(row[key]).strip() == "":
        raise InstrumentError(f"合约字段缺失: {key}")
    try:
        value = Decimal(str(row[key]))
    except InvalidOperation as e:
        raise InstrumentError(f"合约字段非法: {key}={row[key]!r}") from e
    if not value.is_finite() or value <= 0:
        raise InstrumentError(f"合约字段必须 > 0: {key}={row[key]!r}")
    return value


def parse_instrument(row: dict) -> Instrument:
    if "instId" not in row:
        raise InstrumentError("合约字段缺失: instId")
    return Instrument(
        inst_id=str(row["instId"]),
        ct_val=_dec(row, "ctVal"),
        lot_sz=_dec(row, "lotSz"),
        min_sz=_dec(row, "minSz"),
        tick_sz=_dec(row, "tickSz"),
        state=str(row.get("state", "")),
        max_lever=_dec(row, "lever"),
    )


def base_to_contracts(base_qty: Decimal, inst: Instrument) -> Decimal:
    """基础币数量 -> 合约张数（按 lotSz 向下取整，绝不放大仓位）。"""
    if not base_qty.is_finite() or base_qty <= 0:
        return Decimal(0)
    raw = base_qty / inst.ct_val
    if raw <= 0:
        return Decimal(0)
    lots = (raw / inst.lot_sz).to_integral_value(rounding=ROUND_FLOOR)
    return lots * inst.lot_sz


def contracts_to_base(contracts: Decimal, inst: Instrument) -> Decimal:
    if not contracts.is_finite():
        raise InstrumentError(f"{inst.inst_id} 张数非法: {contracts}")
    return contracts * inst.ct_val


def is_tradable_size(contracts: Decimal, inst: Instrument) -> bool:
    return contracts.is_finite() and contracts > 0 and contracts >= inst.min_sz


def align_price(price: Decimal, inst: Instrument, direction: str) -> Decimal:
    """价格对齐到 tickSz：direction=down 向下、up 向上（保持 maker 不穿价）。"""
    if not price.is_finite() or price <= 0:
        raise InstrumentError(f"{inst.inst_id} 价格非法: {price}")
    if direction not in ("down", "up"):
        raise InstrumentError(f"未知对齐方向: {direction}")
    steps = price / inst.tick_sz
    rounding = ROUND_FLOOR if direction == "down" else ROUND_CEILING
    return steps.to_integral_value(rounding=rounding) * inst.tick_sz


def plain(value: Decimal) -> str:
    """Decimal -> OKX 请求字符串（不带指数记法）。"""
    return format(value, "f")


def _load_cache(path: Path) -> tuple[int, list[dict]] | None:
    if not path.exists():
        return None
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
        return int(payload["fetched_at_ms"]), list(payload["data"])
    except (json.JSONDecodeError, KeyError, TypeError, ValueError):
        return None


def _save_cache(path: Path, rows: list[dict]) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(
        json.dumps({"fetched_at_ms": int(time.time() * 1000), "data": rows}, ensure_ascii=False),
        encoding="utf-8",
    )


def _fetch_rows(proxy: str, demo: bool) -> list[dict]:
    from bigbi.okx_rest import OkxApiError, fetch_instruments

    try:
        rows = fetch_instruments("SWAP", proxy, demo=demo)
    except OkxApiError as e:
        raise InstrumentError(f"拉取合约规格失败: {e}") from e
    if not rows:
        raise InstrumentError("OKX 返回空合约规格列表")
    return rows


def load_instruments(
    symbols: list[str],
    proxy: str,
    *,
    demo: bool = False,
    use_cache: bool = True,
    skip_missing: bool = False,
) -> dict[str, Instrument]:
    """加载并校验指定合约规格。

    默认任一缺失或非 live 状态即报错（fail closed）；`skip_missing=True` 时
    只排除不可交易的 symbol（调用方负责记 ERROR），其余照常返回。
    demo 与实盘的合约池不同，缓存分文件存放。
    """
    cache_path = CACHE_PATH_DEMO if demo else CACHE_PATH
    rows: list[dict] = []
    if use_cache:
        cached = _load_cache(cache_path)
        if cached is not None and int(time.time() * 1000) - cached[0] <= CACHE_MAX_AGE_S * 1000:
            rows = cached[1]
    if not rows:
        rows = _fetch_rows(proxy, demo)
        _save_cache(cache_path, rows)

    # 只 parse 配置里实际用到的 symbols；OKX 可能返回 preopen 合约（字段不全），
    # 跳过它们避免单点故障。白名单之外的 symbol 根本不关心。
    parsed: dict[str, Instrument] = {}
    symbol_set = set(symbols)
    for r in rows:
        inst_id = r.get("instId")
        if not inst_id or inst_id not in symbol_set:
            continue
        parsed[inst_id] = parse_instrument(r)
    out: dict[str, Instrument] = {}
    missing: list[str] = []
    inactive: list[str] = []
    for symbol in symbols:
        inst = parsed.get(symbol)
        if inst is None:
            missing.append(symbol)
        elif inst.state != "live":
            inactive.append(f"{symbol}({inst.state})")
        else:
            out[symbol] = inst
    if (missing or inactive) and not skip_missing:
        raise InstrumentError(
            f"合约规格不可用: missing={missing} inactive={inactive}"
        )
    return out
