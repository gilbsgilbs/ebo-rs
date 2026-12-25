"""Docking, driving and photo buttons of the EBO SE."""

from typing import TYPE_CHECKING, override

from homeassistant.components.button import ButtonEntity
from homeassistant.components.camera import DOMAIN as CAMERA_DOMAIN, async_get_image
from homeassistant.core import HomeAssistant
from homeassistant.helpers import entity_registry as er
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .const import DOMAIN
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
    coordinator = entry.runtime_data
    async_add_entities(
        [
            EboPhoto(coordinator, "photo"),
            *(EboButton(coordinator, key) for key in COMMANDS),
        ]
    )


class EboButton(EboEntity, ButtonEntity):
    """A button that sends one command."""

    @override
    async def async_press(self) -> None:
        """Send the command."""
        self.coordinator.send(COMMANDS[self._key])


class EboPhoto(EboEntity, ButtonEntity):
    """Saves a picture of the video into Home Assistant's media."""

    @override
    async def async_press(self) -> None:
        """Save a picture."""
        camera = er.async_get(self.hass).async_get_entity_id(
            CAMERA_DOMAIN, DOMAIN, f"{self.coordinator.config_entry.entry_id}_camera"
        )
        if TYPE_CHECKING:
            assert camera is not None
        image = await async_get_image(self.hass, camera)
        path = await self.coordinator.async_media_path(".jpg")
        await self.hass.async_add_executor_job(path.write_bytes, image.content)
