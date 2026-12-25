"""Docking and driving buttons of the EBO SE."""

from typing import override

from homeassistant.components.button import ButtonEntity
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import EboConfigEntry
from .entity import EboEntity

COMMANDS = {
    "dock": "action dock",
    "undock": "action undock",
    "shake": "action shake",
    "rush": "action rush",
    "forward": "move 0.6 0 400",
    "backward": "move -0.6 0 400",
    "left": "move 0 -0.6 300",
    "right": "move 0 0.6 300",
    "stop": "stop",
}


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the buttons."""
    async_add_entities(EboButton(entry.runtime_data, key) for key in COMMANDS)


class EboButton(EboEntity, ButtonEntity):
    """A button that sends one command."""

    @override
    async def async_press(self) -> None:
        """Send the command."""
        self.coordinator.send(COMMANDS[self.translation_key])
