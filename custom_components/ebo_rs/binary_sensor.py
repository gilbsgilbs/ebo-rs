"""Charging sensor of the EBO SE."""

from typing import override

from homeassistant.components.binary_sensor import (
    BinarySensorDeviceClass,
    BinarySensorEntity,
)
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import CHARGING, EboConfigEntry
from .entity import EboEntity


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the charging sensor."""
    async_add_entities([EboCharging(entry.runtime_data, CHARGING)])


class EboCharging(EboEntity, BinarySensorEntity):
    """Whether the robot is charging."""

    _attr_device_class = BinarySensorDeviceClass.BATTERY_CHARGING

    @property
    @override
    def is_on(self) -> bool | None:
        """Return whether the robot is charging."""
        charge = self.coordinator.data.get(CHARGING)
        return None if charge is None else charge != 0
