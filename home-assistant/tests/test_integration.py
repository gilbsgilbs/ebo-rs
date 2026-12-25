"""The component and its card in Home Assistant."""

from collections.abc import Callable

from playwright.sync_api import Page, expect
import pytest


def test_dock_button_follows_the_robot(card: Page) -> None:
    card.locator("#undock").click()
    expect(card.locator("#undock")).to_be_hidden()
    card.locator("#dock").click()
    expect(card.locator("#dock")).to_be_hidden()


def test_joystick(card: Page, execute: Callable[..., str]) -> None:
    card.locator("#pad").press("ArrowUp", delay=300)
    card.wait_for_timeout(500)
    commands = execute("cat", "/config/commands.log")
    assert "move 1.0 0.0 400" in commands
    assert "move 0.0 0.0 50" in commands


@pytest.mark.usefixtures("card")
def test_camera_films_for_a_viewer(execute: Callable[..., str]) -> None:
    commands = execute("cat", "/config/commands.log")
    assert "codec h264\naudio on\nvideo on\nquality auto" in commands


def test_photo_and_recording(card: Page, execute: Callable[..., str]) -> None:
    card.locator("#photo").click()
    expect(card.locator("#photo")).to_be_enabled()
    record = card.locator("#record")
    record.click()
    card.wait_for_timeout(3000)
    record.click()
    expect(record).to_have_attribute("aria-pressed", "false")
    files = execute("ls", "/media/ebo")
    assert ".jpg" in files
    assert ".mp4" in files


def test_fullscreen(card: Page) -> None:
    button = card.locator("#fullscreen")
    button.click()
    expect(button).to_have_attribute("aria-pressed", "true")
    button.click()
    expect(button).to_have_attribute("aria-pressed", "false")
