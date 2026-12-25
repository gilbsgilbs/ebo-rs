"""Choices of the EBO SE."""

from typing import override

from homeassistant.components.select import SelectEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback
from homeassistant.helpers.restore_state import RestoreEntity

from .coordinator import QUALITIES, RECORD_TIMERS, EboConfigEntry, EboCoordinator
from .entity import EboEntity

# By the robot's value of the setting.
NIGHT_VISION = {0: "auto", 1: "off", 2: "on"}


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
            EboChoice(coordinator, "quality", QUALITIES),
            EboChoice(coordinator, "record_timer", list(RECORD_TIMERS)),
        ]
    )


class EboNightVision(EboEntity, SelectEntity):
    """The infrared light of the robot."""

    _attr_entity_category = EntityCategory.CONFIG
    _attr_options = list(NIGHT_VISION.values())

    @property
    @override
    def current_option(self) -> str | None:
        """Return the setting the robot last reported."""
        return NIGHT_VISION.get(self.coordinator.data.get("video-night_vision"))

    @override
    async def async_select_option(self, option: str) -> None:
        """Change the setting."""
        self.coordinator.send(f"action night-{option}")


class EboChoice(EboEntity, RestoreEntity, SelectEntity):
    """A choice that the coordinator holds under the same name."""

    _attr_entity_category = EntityCategory.CONFIG

    def __init__(
        self, coordinator: EboCoordinator, key: str, options: list[str]
    ) -> None:
        """Initialize the entity."""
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
        return getattr(self.coordinator, self.translation_key)

    @override
    async def async_select_option(self, option: str) -> None:
        """Change the choice."""
        setattr(self.coordinator, self.translation_key, option)
        self.async_write_ha_state()
