"""Config flow for the EBO SE integration."""

from pathlib import Path
import tomllib
from typing import Any

import probatio

from homeassistant.config_entries import ConfigFlow, ConfigFlowResult

from .const import DOMAIN
from .coordinator import CONF_CONFIG_FILE


def _read_uid(path: str) -> str:
    """Return the robot's UID from an `ebo.toml`."""
    return str(tomllib.loads(Path(path).read_text(encoding="utf-8"))["uid"])


class EboConfigFlow(ConfigFlow, domain=DOMAIN):
    """Ask for the robot's configuration file."""

    async def async_step_user(
        self, user_input: dict[str, Any] | None = None
    ) -> ConfigFlowResult:
        """Handle the only step."""
        errors = {}
        path = self.hass.config.path("ebo.toml")
        if user_input is not None:
            path = user_input[CONF_CONFIG_FILE]
            try:
                uid = await self.hass.async_add_executor_job(_read_uid, path)
            except OSError:
                errors["base"] = "cannot_read"
            except (ValueError, KeyError):
                errors["base"] = "invalid_file"
            else:
                await self.async_set_unique_id(uid)
                self._abort_if_unique_id_configured()
                return self.async_create_entry(title="EBO", data=user_input)
        return self.async_show_form(
            step_id="user",
            data_schema=probatio.Schema(
                {probatio.Required(CONF_CONFIG_FILE, default=path): str}
            ),
            errors=errors,
        )
