"""Renews the pictures of the documentation.

uv run pytest home-assistant/tests/screenshots.py
"""

from pathlib import Path

from playwright.sync_api import Page, expect
import pytest


@pytest.fixture
def images(pytestconfig: pytest.Config) -> Path:
    """Return where the documentation keeps its pictures."""
    return pytestconfig.rootpath / "docs/images"


def test_dashboard(card: Page, images: Path) -> None:
    """Save the whole dashboard, on the screen of a laptop."""
    speed = card.locator("hui-tile-card", has_text="Speed")
    expect(speed).to_contain_text("50%", timeout=20_000)
    card.set_viewport_size({"width": 1500, "height": 800})
    card.wait_for_timeout(2000)
    card.screenshot(path=images / "dashboard.png")


def test_fullscreen(card: Page, images: Path) -> None:
    """Save the card in fullscreen, on a phone held sideways, while it records."""
    card.set_viewport_size({"width": 915, "height": 412})
    card.locator("#fullscreen").click()
    card.locator("#record").click()
    card.wait_for_timeout(2000)
    card.screenshot(path=images / "fullscreen.png")
    card.locator("#record").click()
