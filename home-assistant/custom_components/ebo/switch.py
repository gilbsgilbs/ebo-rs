"""Settings of the EBO SE."""

from typing import Any, override

from homeassistant.components.switch import SwitchEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import EboConfigEntry
from .entity import EboEntity

# The name in `action <name>-on` and `action <name>-off`, then the parameter the
# robot echoes and its value when on.
SETTINGS = {
    "eyes": ("display-enable", 1),
    "night": ("video-night_vision", 2),
    "avoid": ("control-auto_avoidance", 1),
    "fall": ("control-fallarrest", 1),
}


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the switches."""
    async_add_entities(EboSwitch(entry.runtime_data, key) for key in SETTINGS)


class EboSwitch(EboEntity, SwitchEntity):
    """A setting of the robot, unknown until it is first written."""

    _attr_assumed_state = True
    _attr_entity_category = EntityCategory.CONFIG

    @property
    @override
    def is_on(self) -> bool | None:
        """Return the value the robot last echoed."""
        param, on_value = SETTINGS[self.translation_key]
        value = self.coordinator.data.get(param)
        return None if value is None else value == on_value

    @override
    async def async_turn_on(self, **kwargs: Any) -> None:
        """Turn the setting on."""
        self.coordinator.send(f"action {self.translation_key}-on")

    @override
    async def async_turn_off(self, **kwargs: Any) -> None:
        """Turn the setting off."""
        self.coordinator.send(f"action {self.translation_key}-off")
