"""How the component reads the output of `ebo stream`."""

import pytest

from custom_components.ebo_rs.coordinator import parse_status


@pytest.mark.parametrize(
    ("line", "status"),
    [
        (
            "2026-12-24T20:28:22.0Z  INFO ebo: battery 87% charge=1 4.04V",
            {"battery": 87, "charging": 1},
        ),
        (
            "2026-12-24T20:28:22.0Z  INFO ebo: video-night_vision = 2",
            {"video-night_vision": 2},
        ),
        ("", {}),
        ("Error: IOTC connect", {}),
        (" INFO ebo: video codec: H264 848x480", {}),
    ],
)
def test_parse_status(line: str, status: dict[str, float]) -> None:
    assert parse_status(line) == status
