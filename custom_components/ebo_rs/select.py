"""Choices of the EBO SE."""

from typing import override

from homeassistant.components.select import SelectEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback
from homeassistant.helpers.restore_state import RestoreEntity

from .coordinator import CODECS, QUALITIES, EboConfigEntry, EboCoordinator
from .entity import EboEntity

# The index is the robot's value of the setting.
NIGHT_VISION = ["auto", "off", "on"]


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the choices."""
    coordinator = entry.runtime_data
    async_add_entities(
        [
            EboNightVision(coordinator, "night"),
            EboVideoChoice(coordinator, "quality", QUALITIES),
            EboVideoChoice(coordinator, "codec", CODECS),
        ]
    )


class EboNightVision(EboEntity, SelectEntity):
    """The infrared light of the robot."""

    _attr_entity_category = EntityCategory.CONFIG
    _attr_options = NIGHT_VISION

    @property
    @override
    def current_option(self) -> str | None:
        """Return the setting the robot last reported."""
        value = self.coordinator.data.get("video-night_vision")
        return None if value is None else NIGHT_VISION[int(value)]

    @override
    async def async_select_option(self, option: str) -> None:
        """Change the setting."""
        self.coordinator.send(f"action night-{option}")


class EboVideoChoice(EboEntity, RestoreEntity, SelectEntity):
    """A choice about the video, which the coordinator holds."""

    _attr_entity_category = EntityCategory.CONFIG

    def __init__(
        self, coordinator: EboCoordinator, key: str, options: list[str]
    ) -> None:
        """Initialize the entity for an attribute of the coordinator."""
        super().__init__(coordinator, key)
        self._attr_options = options

    @override
    async def async_added_to_hass(self) -> None:
        """Restore the last choice."""
        await super().async_added_to_hass()
        last = await self.async_get_last_state()
        if last is not None and last.state in self.options:
            await self.async_select_option(last.state)

    @property
    @override
    def current_option(self) -> str:
        """Return the choice."""
        choice: str = getattr(self.coordinator, self._key)
        return choice

    @override
    async def async_select_option(self, option: str) -> None:
        """Change the choice."""
        setattr(self.coordinator, self._key, option)
        self.async_write_ha_state()
