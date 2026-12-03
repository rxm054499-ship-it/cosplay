"""配置加载：JSON -> schema 校验 -> 归一化。非法即报错，绝不静默修正（error_contract.md）。"""

from __future__ import annotations

import json
from pathlib import Path

from pydantic import ValidationError

from bigbi.config.schema import Config


class ConfigError(Exception):
    pass


def load_config(path: str | Path) -> Config:
    path = Path(path)
    if not path.exists():
        raise ConfigError(f"配置文件不存在: {path}")
    try:
        raw = json.loads(path.read_text(encoding="utf-8"))
    except json.JSONDecodeError as e:
        raise ConfigError(f"配置不是合法 JSON: {e}") from e
    try:
        cfg = Config(**raw)
    except ValidationError as e:
        raise ConfigError(f"配置校验失败:\n{e}") from e
    # 配置文件即账户：文件名（不含扩展名）必须等于 live.account_name
    if path.stem != cfg.live.account_name:
        raise ConfigError(
            f"配置文件名 {path.stem!r} 必须等于 live.account_name "
            f"{cfg.live.account_name!r}（配置文件按账户命名）"
        )
    return cfg
