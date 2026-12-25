"""Run in the Home Assistant image, from the root of the repository:

docker run --rm -v "$PWD":/src:ro -e PYTHONPATH=/src --entrypoint python3 \
  ghcr.io/home-assistant/home-assistant:stable -B /src/home-assistant/test_component.py
"""

import unittest

from custom_components.ebo_rs.coordinator import parse_status


class ParseStatus(unittest.TestCase):
    """The lines come from `ebo stream`."""

    def test_battery(self) -> None:
        line = "2026-12-24T20:28:22.0Z  INFO ebo: battery 87% charge=1 4.04V"
        self.assertEqual(parse_status(line), {"battery": 87, "charging": 1})

    def test_setting(self) -> None:
        line = "2026-12-24T20:28:22.0Z  INFO ebo: video-night_vision = 2"
        self.assertEqual(parse_status(line), {"video-night_vision": 2})

    def test_anything_else(self) -> None:
        for line in ("", "Error: IOTC connect", " INFO ebo: video codec: H264 848x480"):
            self.assertEqual(parse_status(line), {})


if __name__ == "__main__":
    unittest.main()
