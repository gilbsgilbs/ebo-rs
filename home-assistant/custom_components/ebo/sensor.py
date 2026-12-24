"""Battery sensor of the EBO SE."""

from typing import override

from homeassistant.components.sensor import (
    SensorDeviceClass,
    SensorEntity,
    SensorStateClass,
)
from homeassistant.const import PERCENTAGE
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import BATTERY, EboConfigEntry
from .entity import EboEntity


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the battery sensor."""
    async_add_entities([EboBattery(entry.runtime_data, BATTERY)])


class EboBattery(EboEntity, SensorEntity):
    """The robot's battery level."""

    _attr_device_class = SensorDeviceClass.BATTERY
    _attr_native_unit_of_measurement = PERCENTAGE
    _attr_state_class = SensorStateClass.MEASUREMENT

    @property
    @override
    def native_value(self) -> float | None:
        """Return the battery level."""
        return self.coordinator.data.get(BATTERY)
