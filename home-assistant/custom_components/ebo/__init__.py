"""The Enabot EBO SE integration."""

from pathlib import Path

import probatio

from homeassistant.components.camera import DOMAIN as CAMERA_DOMAIN
from homeassistant.components.frontend import add_extra_js_url
from homeassistant.components.http import StaticPathConfig
from homeassistant.const import Platform
from homeassistant.core import HomeAssistant
from homeassistant.helpers import config_validation as cv, service
from homeassistant.helpers.typing import ConfigType

from .const import DOMAIN
from .coordinator import EboConfigEntry, EboCoordinator

CONFIG_SCHEMA = cv.config_entry_only_config_schema(DOMAIN)

PLATFORMS = [
    Platform.BINARY_SENSOR,
    Platform.BUTTON,
    Platform.CAMERA,
    Platform.SENSOR,
    Platform.SWITCH,
]

CARD = "ebo-card.js"

_AXIS = probatio.All(probatio.Coerce(float), probatio.Range(min=-1, max=1))
_DURATION = probatio.All(probatio.Coerce(int), probatio.Range(min=50, max=5000))


async def async_setup(hass: HomeAssistant, config: ConfigType) -> bool:
    """Register the action and the dashboard card."""
    url = f"/{DOMAIN}/{CARD}"
    await hass.http.async_register_static_paths(
        [StaticPathConfig(url, str(Path(__file__).parent / CARD), False)]
    )
    add_extra_js_url(hass, url)
    service.async_register_platform_entity_service(
        hass,
        DOMAIN,
        "move",
        entity_domain=CAMERA_DOMAIN,
        schema={
            probatio.Optional("forward", default=0): _AXIS,
            probatio.Optional("turn", default=0): _AXIS,
            probatio.Optional("duration", default=400): _DURATION,
        },
        func="async_move",
    )
    return True


async def async_setup_entry(hass: HomeAssistant, entry: EboConfigEntry) -> bool:
    """Open the robot's session."""
    entry.runtime_data = EboCoordinator(hass, entry)
    await entry.runtime_data.async_start()
    await hass.config_entries.async_forward_entry_setups(entry, PLATFORMS)
    return True


async def async_unload_entry(hass: HomeAssistant, entry: EboConfigEntry) -> bool:
    """Close the robot's session."""
    return await hass.config_entries.async_unload_platforms(entry, PLATFORMS)
