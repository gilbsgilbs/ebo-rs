"""Levels of the EBO SE."""

from typing import override

from homeassistant.components.number import NumberEntity, NumberMode
from homeassistant.const import PERCENTAGE, EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import EboConfigEntry
from .entity import EboEntity

LEVELS = {
    "speed": "control-speed",
    "call_volume": "audio-call_volume",
    "volume": "audio-volume",
}


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the levels."""
    async_add_entities(EboLevel(entry.runtime_data, key) for key in LEVELS)


class EboLevel(EboEntity, NumberEntity):
    """A level of the robot, from 0 to 100."""

    _attr_entity_category = EntityCategory.CONFIG
    _attr_mode = NumberMode.SLIDER
    _attr_native_unit_of_measurement = PERCENTAGE

    @property
    @override
    def native_value(self) -> float | None:
        """Return the level the robot last reported."""
        return self.coordinator.data.get(LEVELS[self.translation_key])

    @override
    async def async_set_native_value(self, value: float) -> None:
        """Set the level."""
        self.coordinator.send(f"set {LEVELS[self.translation_key]} {value}")
