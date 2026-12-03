"""合约规格解析与张数/价格换算测试。"""

from decimal import Decimal

import pytest

from bigbi.data.instruments import (
    Instrument,
    InstrumentError,
    align_price,
    base_to_contracts,
    contracts_to_base,
    is_tradable_size,
    parse_instrument,
    plain,
)

BTC = Instrument(
    inst_id="BTC-USDT-SWAP",
    ct_val=Decimal("0.01"),
    lot_sz=Decimal("1"),
    min_sz=Decimal("1"),
    tick_sz=Decimal("0.1"),
    state="live",
)


def test_parse_requires_all_fields():
    row = {
        "instId": "BTC-USDT-SWAP",
        "ctVal": "0.01",
        "lotSz": "1",
        "minSz": "1",
        "tickSz": "0.1",
        "state": "live",
        "lever": "100",
    }
    inst = parse_instrument(row)
    assert inst.ct_val == Decimal("0.01")
    assert inst.state == "live"
    assert inst.max_lever == Decimal("100")
    with pytest.raises(InstrumentError, match="minSz"):
        parse_instrument({k: v for k, v in row.items() if k != "minSz"})


def test_base_to_contracts_floors_and_never_rounds_up():
    # 0.023 BTC / 0.01 = 2.3 张 -> 2 张
    assert base_to_contracts(Decimal("0.023"), BTC) == Decimal("2")
    # 恰好整张
    assert base_to_contracts(Decimal("0.02"), BTC) == Decimal("2")
    # 不足一张 -> 0
    assert base_to_contracts(Decimal("0.005"), BTC) == Decimal("0")


def test_min_size_gate():
    assert is_tradable_size(Decimal("1"), BTC)
    assert not is_tradable_size(Decimal("0"), BTC)
    assert not is_tradable_size(Decimal("0.5"), BTC)


def test_contracts_to_base_is_exact():
    assert contracts_to_base(Decimal("3"), BTC) == Decimal("0.03")
    assert plain(contracts_to_base(Decimal("3"), BTC)) == "0.03"


def test_price_alignment_keeps_maker_side():
    assert align_price(Decimal("50000.05"), BTC, "down") == Decimal("50000.0")
    assert align_price(Decimal("50000.05"), BTC, "up") == Decimal("50000.1")
    assert plain(align_price(Decimal("0.123456"), BTC, "down")) == "0.1"


def test_invalid_price_rejected():
    with pytest.raises(InstrumentError):
        align_price(Decimal("0"), BTC, "down")
    with pytest.raises(InstrumentError):
        align_price(Decimal("1"), BTC, "sideways")
