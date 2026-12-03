"""凭据加载：按 `live.api_keys_ref` 读取仓库根 `api-keys.json`。

凭据永不入库（.gitignore），缺失/字段不全即报错；异常信息只含 ref 名，绝不回显 secret。
"""

from __future__ import annotations

import json
from dataclasses import dataclass, field
from pathlib import Path

from bigbi.config.schema import LiveConfig

_REPO_ROOT = Path(__file__).resolve().parents[3]
KEYS_PATH = _REPO_ROOT / "api-keys.json"

_FIELDS = ("api_key", "secret", "passphrase")


class KeysError(Exception):
    pass


@dataclass(frozen=True)
class ApiKeys:
    api_key: str = field(repr=False)
    secret: str = field(repr=False)
    passphrase: str = field(repr=False)

    def __repr__(self) -> str:
        return f"ApiKeys(api_key={'***' if self.api_key else 'MISSING'})"


def load_api_keys(live: LiveConfig, path: str | Path = KEYS_PATH) -> ApiKeys:
    ref = live.api_keys_ref.strip()
    if not ref:
        raise KeysError(f"账户 {live.account_name} 未配置 live.api_keys_ref")

    path = Path(path)
    if not path.exists():
        raise KeysError(f"凭据文件不存在: {path}")
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as e:
        raise KeysError(f"凭据文件不是合法 JSON: {e}") from e

    entry = raw.get(ref)
    if not isinstance(entry, dict):
        raise KeysError(f"凭据文件中缺少 api_keys_ref={ref!r}")

    missing = [k for k in _FIELDS if not str(entry.get(k, "")).strip()]
    if missing:
        raise KeysError(f"api_keys_ref={ref!r} 缺少字段: {missing}")

    return ApiKeys(
        api_key=str(entry["api_key"]),
        secret=str(entry["secret"]),
        passphrase=str(entry["passphrase"]),
    )
