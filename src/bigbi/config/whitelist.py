"""币种白名单硬校验：coin_groups 中的 symbol 必须先登记于 configs/coin_whitelist.json，
否则拒绝启动（fail fast，见 docs/contract/error_contract.md）。"""

from __future__ import annotations

import json
from pathlib import Path

from bigbi.config.schema import Config

_REPO_ROOT = Path(__file__).resolve().parents[3]
WHITELIST_PATH = _REPO_ROOT / "configs" / "coin_whitelist.json"


class WhitelistError(Exception):
    pass


def load_whitelist(path: str | Path = WHITELIST_PATH) -> dict:
    path = Path(path)
    if not path.exists():
        raise WhitelistError(f"白名单文件不存在: {path}")
    try:
        data = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as e:
        raise WhitelistError(f"白名单不是合法 JSON: {e}") from e
    if "symbols" not in data or not isinstance(data["symbols"], dict):
        raise WhitelistError("白名单缺少 symbols 对象")
    return data


def validate_symbols(cfg: Config, whitelist: dict) -> None:
    allowed = set(whitelist["symbols"].keys())
    unknown = [s for s in cfg.whitelisted_symbols() if s not in allowed]
    if unknown:
        raise WhitelistError(
            f"以下 symbol 不在白名单 {WHITELIST_PATH}，拒绝启动: {unknown}"
        )
