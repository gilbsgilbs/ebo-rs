"""Camera of the EBO SE, which is also the target of the move action."""

from typing import override

from homeassistant.components.camera import Camera, CameraEntityFeature
from homeassistant.core import HomeAssistant
from homeassistant.helpers.entity_platform import AddConfigEntryEntitiesCallback

from .coordinator import EboConfigEntry, EboCoordinator
from .entity import EboEntity


async def async_setup_entry(
    hass: HomeAssistant,
    entry: EboConfigEntry,
    async_add_entities: AddConfigEntryEntitiesCallback,
) -> None:
    """Set up the camera."""
    async_add_entities([EboCamera(entry.runtime_data)])


class EboCamera(EboEntity, Camera):
    """The robot's camera."""

    _attr_name = None
    _attr_supported_features = CameraEntityFeature.STREAM

    def __init__(self, coordinator: EboCoordinator) -> None:
        """Initialize the camera."""
        EboEntity.__init__(self, coordinator, "camera")
        Camera.__init__(self)

    @property
    @override
    def use_stream_for_stills(self) -> bool:
        """Return that stills come from the video."""
        return True

    @override
    async def stream_source(self) -> str:
        """Return the address of the video."""
        return self.coordinator.stream_source

    async def async_move(self, forward: float, turn: float, duration: int) -> None:
        """Drive for a number of milliseconds."""
        self.coordinator.send(f"move {forward} {turn} {duration}")
