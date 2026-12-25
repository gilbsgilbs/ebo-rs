"""Websocket command that plays a browser's microphone on the robot."""

from contextlib import suppress
from typing import Any

import probatio

from homeassistant.auth.permissions.const import POLICY_CONTROL
from homeassistant.components import websocket_api
from homeassistant.components.camera import DATA_COMPONENT
from homeassistant.core import HomeAssistant, callback
from homeassistant.exceptions import Unauthorized
from homeassistant.helpers import config_validation as cv

from .const import DOMAIN
from .coordinator import EboConfigEntry


@websocket_api.websocket_command(
    {
        probatio.Required("type"): f"{DOMAIN}/talk",
        probatio.Required("entity_id"): cv.entity_id,
    }
)
@websocket_api.async_response
async def async_talk(
    hass: HomeAssistant,
    connection: websocket_api.ActiveConnection,
    msg: dict[str, Any],
) -> None:
    """Play the binary messages of this connection until it unsubscribes."""
    entity_id = msg["entity_id"]
    if not connection.user.permissions.check_entity(entity_id, POLICY_CONTROL):
        raise Unauthorized(entity_id=entity_id, permission=POLICY_CONTROL)
    camera = hass.data[DATA_COMPONENT].get_entity(entity_id)
    if camera is None or camera.platform.platform_name != DOMAIN:
        connection.send_error(
            msg["id"], websocket_api.ERR_NOT_FOUND, "Not the robot's camera"
        )
        return
    entry: EboConfigEntry = camera.platform.config_entry
    player = await entry.runtime_data.async_open_speaker()

    @callback
    def play(
        hass: HomeAssistant, connection: websocket_api.ActiveConnection, data: bytes
    ) -> None:
        with suppress(ConnectionError):
            player.write(data)

    handler_id, unregister = connection.async_register_binary_handler(play)

    @callback
    def stop() -> None:
        unregister()
        player.close()

    connection.subscriptions[msg["id"]] = stop
    connection.send_result(msg["id"])
    connection.send_event(msg["id"], {"handler_id": handler_id})
