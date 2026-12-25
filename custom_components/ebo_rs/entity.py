"""Base entity for the EBO SE integration."""

from homeassistant.helpers.device_registry import DeviceInfo
from homeassistant.helpers.update_coordinator import CoordinatorEntity

from .const import DOMAIN
from .coordinator import EboCoordinator


class EboEntity(CoordinatorEntity[EboCoordinator]):
    """An entity of the robot."""

    _attr_has_entity_name = True

    def __init__(self, coordinator: EboCoordinator, key: str) -> None:
        """Initialize the entity."""
        super().__init__(coordinator)
        self._key = key
        entry_id = coordinator.config_entry.entry_id
        self._attr_translation_key = key
        self._attr_unique_id = f"{entry_id}_{key}"
        self._attr_device_info = DeviceInfo(
            identifiers={(DOMAIN, entry_id)},
            manufacturer="Enabot",
            model="EBO SE",
            name=coordinator.config_entry.title,
        )
