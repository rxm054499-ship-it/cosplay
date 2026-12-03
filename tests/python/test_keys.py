"""凭据加载与签名工具测试（不接触真实 api-keys.json）。"""

import base64
import json

import pytest

from bigbi.config.keys import KeysError, load_api_keys
from bigbi.config.schema import LiveConfig
from bigbi.okx_rest import prehash, sign, timestamp_iso


def live() -> LiveConfig:
    return LiveConfig(
        account_name="okx_01",
        demo=True,
        proxy="http://127.0.0.1:7890",
        api_keys_ref="okx_01",
    )


def write_keys(tmp_path, payload: dict):
    path = tmp_path / "api-keys.json"
    path.write_text(json.dumps(payload), encoding="utf-8")
    return path


def test_loads_referenced_credentials(tmp_path):
    keys = load_api_keys(
        live(),
        write_keys(tmp_path, {"okx_01": {"api_key": "k", "secret": "s", "passphrase": "p"}}),
    )
    assert keys.api_key == "k"
    assert "secret" not in repr(keys)


def test_missing_ref_fails(tmp_path):
    with pytest.raises(KeysError, match="okx_01"):
        load_api_keys(live(), write_keys(tmp_path, {"other": {}}))


def test_missing_field_fails(tmp_path):
    with pytest.raises(KeysError, match="passphrase"):
        load_api_keys(
            live(), write_keys(tmp_path, {"okx_01": {"api_key": "k", "secret": "s"}})
        )


def test_empty_ref_fails():
    bad = LiveConfig(account_name="okx_01", demo=True, proxy="http://x:1")
    with pytest.raises(KeysError, match="api_keys_ref"):
        load_api_keys(bad)


def test_timestamp_is_iso_utc_milliseconds():
    ts = timestamp_iso(1_700_000_000_123)
    assert ts.endswith("123Z")
    assert ts.startswith("2023-11-14T22:13:20.")
    assert len(ts) == 24


def test_signature_is_hmac_sha256_base64():
    ph = prehash("2020-12-08T09:08:57.715Z", "GET", "/api/v5/account/balance", "")
    signature = sign("secret", ph)
    assert len(signature) == 44
    base64.b64decode(signature)  # 合法 base64
    assert sign("secret", ph) == signature  # 确定性
    assert sign("other-secret", ph) != signature
