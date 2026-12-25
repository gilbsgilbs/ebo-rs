"""Settings and the recorder of the EBO SE."""

import asyncio
import logging
from pathlib import Path
import signal
from typing import Any, override

from homeassistant.components.switch import SwitchEntity
from homeassistant.const import EntityCategory
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback
from homeassistant.util import dt as dt_util

from .const import DOMAIN
from .coordinator import PATROL, RECORD_TIMERS, EboConfigEntry, EboCoordinator
from .entity import EboEntity

_LOGGER = logging.getLogger(__name__)

# By the name in `action <name>-on` and `action <name>-off`.
SETTINGS = {
    "eyes": "display-enable",
    "avoid": "control-auto_avoidance",
    "fall": "control-fallarrest",
}

# Fragments keep the file readable if Home Assistant stops while it records.
RECORD = (
    "ffmpeg -v fatal -i {} -t {} -c copy -bsf:a aac_adtstoasc"
    " -movflags frag_keyframe+delay_moov"
)


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the switches."""
    coordinator = entry.runtime_data
    async_add_entities(
        [
            EboRecorder(coordinator, "record"),
            EboSwitch(coordinator, "patrol", PATROL),
            *(EboSetting(coordinator, *setting) for setting in SETTINGS.items()),
        ]
    )


class EboSwitch(EboEntity, SwitchEntity):
    """Something the robot does until it is told to stop."""

    def __init__(self, coordinator: EboCoordinator, key: str, reported: str) -> None:
        """Initialize the entity, whose state the robot reports under a name."""
        super().__init__(coordinator, key)
        self._reported = reported

    @property
    @override
    def is_on(self) -> bool | None:
        """Return the value the robot last reported."""
        value = self.coordinator.data.get(self._reported)
        return None if value is None else bool(value)

    @override
    async def async_turn_on(self, **kwargs: Any) -> None:
        """Turn it on."""
        self.coordinator.send(f"action {self.translation_key}-on")

    @override
    async def async_turn_off(self, **kwargs: Any) -> None:
        """Turn it off."""
        self.coordinator.send(f"action {self.translation_key}-off")


class EboSetting(EboSwitch):
    """A setting of the robot."""

    _attr_entity_category = EntityCategory.CONFIG


class EboRecorder(EboEntity, SwitchEntity):
    """Records the video into Home Assistant's media while it is on."""

    def __init__(self, coordinator: EboCoordinator, key: str) -> None:
        """Initialize the entity."""
        super().__init__(coordinator, key)
        self._recording: asyncio.Task[None] | None = None

    @property
    @override
    def available(self) -> bool:
        """Return whether a recording can start or stop."""
        return super().available or self.is_on

    @property
    @override
    def is_on(self) -> bool:
        """Return whether it records."""
        return self._recording is not None

    @override
    async def async_turn_on(self, **kwargs: Any) -> None:
        """Start a recording."""
        self.coordinator.check_connected()
        if self._recording is None:
            self._recording = self.coordinator.config_entry.async_create_background_task(
                self.hass, self._record(), "ebo recording"
            )
            self.async_write_ha_state()

    @override
    async def async_turn_off(self, **kwargs: Any) -> None:
        """End the recording."""
        if self._recording is not None:
            self._recording.cancel()

    async def _record(self) -> None:
        try:
            media = next(iter(self.hass.config.media_dirs.values()))
            name = dt_util.now().strftime("%Y-%m-%d %H.%M.%S.mp4")
            path = Path(media, DOMAIN, name)
            await self.hass.async_add_executor_job(
                lambda: path.parent.mkdir(parents=True, exist_ok=True)
            )
            seconds = RECORD_TIMERS[self.coordinator.record_timer]
            ffmpeg = await asyncio.create_subprocess_exec(
                *RECORD.format(self.coordinator.stream_source, seconds).split(),
                path,
                stdin=asyncio.subprocess.DEVNULL,
            )
            try:
                if await ffmpeg.wait():
                    _LOGGER.error("The recording %s failed", path)
            finally:
                if ffmpeg.returncode is None:
                    ffmpeg.send_signal(signal.SIGINT)
        finally:
            self._recording = None
            self.async_write_ha_state()
