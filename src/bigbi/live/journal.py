"""委托流水：每行一个 JSON，按账户/日期落盘，供重启后人工追溯。

只追加，不参与决策；状态仍以交易所对账快照为准。
"""

from __future__ import annotations

import datetime
import json
from pathlib import Path


class Journal:
    def __init__(self, base_dir: Path):
        self.base = Path(base_dir)
        self._date = ""

    def _path(self) -> Path:
        today = datetime.date.today().isoformat()
        if today != self._date:
            self._date = today
            (self.base / today).mkdir(parents=True, exist_ok=True)
        return self.base / today / "journal.jsonl"

    def append(self, event: dict) -> None:
        path = self._path()
        with path.open("a", encoding="utf-8") as f:
            f.write(json.dumps(event, ensure_ascii=False, sort_keys=True) + "\n")
