"""Renews the pictures of the documentation.

uv run pytest home-assistant/tests/screenshots.py
"""

from conftest import ROOT
from playwright.sync_api import Page, expect

IMAGES = ROOT / "docs/images"


def test_dashboard(card: Page) -> None:
    speed = card.locator("hui-tile-card", has_text="Speed")
    expect(speed).to_contain_text("50%", timeout=20_000)
    card.set_viewport_size({"width": 1500, "height": 800})
    card.wait_for_timeout(2000)
    card.screenshot(path=IMAGES / "dashboard.png")


def test_fullscreen(card: Page) -> None:
    card.set_viewport_size({"width": 915, "height": 412})
    card.locator("#fullscreen").click()
    card.locator("#record").click()
    card.wait_for_timeout(2000)
    card.screenshot(path=IMAGES / "fullscreen.png")
    card.locator("#record").click()
