"""One `ebo stream` process, shared by every entity of a robot."""

import asyncio
from contextlib import suppress
import logging
import os
import re

from homeassistant.config_entries import ConfigEntry
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import HomeAssistantError
from homeassistant.helpers.update_coordinator import DataUpdateCoordinator, UpdateFailed

from .const import DOMAIN

_LOGGER = logging.getLogger(__name__)

CONF_CONFIG_FILE = "config_file"
BATTERY = "battery"
CHARGING = "charging"

RETRY_AFTER = 10
# The robot reports its battery every second.
SILENCE_LIMIT = 60
QUIT_TIMEOUT = 5
# go2rtc reopens the video for every still image.
FILM_AFTER_LAST_VIEWER = 15
# A multiple of the 188-byte MPEG-TS packet, so viewers join on a packet boundary.
CHUNK = 188 * 7
VIEWER_BACKLOG = 4 * 1024 * 1024

FFMPEG = (
    "ffmpeg -v error -fflags nobuffer -probesize 32768 -use_wallclock_as_timestamps 1"
    " -i pipe:0 -c copy -flush_packets 1 -f mpegts pipe:1"
).split()

# These match what `stream_cmd` in src/main.rs logs.
_BATTERY_LINE = re.compile(r"battery (\d+)% charge=(\d+)")
_PARAM_LINE = re.compile(r": ([a-z_]+-[a-z_]+) = (-?[\d.]+)$")

type EboConfigEntry = ConfigEntry[EboCoordinator]


def parse_status(line: str) -> dict[str, float]:
    """Return the values a line of `ebo stream` output reports."""
    if match := _BATTERY_LINE.search(line):
        return {BATTERY: int(match[1]), CHARGING: int(match[2])}
    if match := _PARAM_LINE.search(line):
        return {match[1]: float(match[2])}
    return {}


class EboCoordinator(DataUpdateCoordinator[dict[str, float]]):
    """Hold the robot's session and relay its video and status."""

    config_entry: EboConfigEntry
    stream_source: str

    def __init__(self, hass: HomeAssistant, entry: EboConfigEntry) -> None:
        """Initialize the coordinator."""
        super().__init__(hass, _LOGGER, config_entry=entry, name=DOMAIN)
        self.data = {}
        self._ebo: asyncio.subprocess.Process | None = None
        self._viewers: set[asyncio.StreamWriter] = set()
        self._filming = True

    async def async_start(self) -> None:
        """Serve the video locally and connect to the robot in the background."""
        server = await asyncio.start_server(self._serve_viewer, "127.0.0.1", 0)
        self.config_entry.async_on_unload(server.close)
        port = server.sockets[0].getsockname()[1]
        self.stream_source = f"http://127.0.0.1:{port}/"
        self.config_entry.async_create_background_task(
            self.hass, self._keep_connected(), "ebo session"
        )

    def send(self, command: str) -> None:
        """Send a command to the connected robot."""
        if not (self.data and self.last_update_success):
            raise HomeAssistantError("The robot is not connected")
        self._write(command)

    def _write(self, command: str) -> None:
        if self._ebo is not None and self._ebo.returncode is None:
            _LOGGER.debug("> %s", command)
            self._ebo.stdin.write(f"{command}\n".encode())

    async def _keep_connected(self) -> None:
        while True:
            try:
                reason = await self._run_session()
            except TimeoutError:
                reason = f"no status for {SILENCE_LIMIT} seconds"
            self.async_set_update_error(UpdateFailed(reason))
            await asyncio.sleep(RETRY_AFTER)

    async def _run_session(self) -> str:
        """Run `ebo stream` until it exits and return the reason."""
        video_out, video_in = os.pipe()
        try:
            ffmpeg = await asyncio.create_subprocess_exec(
                *FFMPEG, stdin=video_out, stdout=asyncio.subprocess.PIPE
            )
            self._ebo = ebo = await asyncio.create_subprocess_exec(
                "ebo",
                "--config",
                self.config_entry.data[CONF_CONFIG_FILE],
                "stream",
                "--quiet",
                "--no-audio",
                stdin=asyncio.subprocess.PIPE,
                stdout=video_in,
                stderr=asyncio.subprocess.PIPE,
                env=os.environ | {"NO_COLOR": "1", "RUST_LOG": "info"},
            )
        finally:
            os.close(video_out)
            os.close(video_in)
        relay = asyncio.create_task(self._relay_video(ffmpeg.stdout))
        self._filming = True
        self._film_for_viewers()
        try:
            return await self._read_status(ebo.stderr)
        finally:
            self._write("quit")
            try:
                async with asyncio.timeout(QUIT_TIMEOUT):
                    await ebo.wait()
            except TimeoutError:
                ebo.kill()
            await relay

    async def _read_status(self, output: asyncio.StreamReader) -> str:
        reason = "ebo stopped"
        while True:
            async with asyncio.timeout(SILENCE_LIMIT):
                line = (await output.readline()).decode(errors="replace").strip()
                if not line and output.at_eof():
                    return reason
            _LOGGER.debug("< %s", line)
            if status := parse_status(line):
                self.async_set_updated_data(self.data | status)
            elif line and " INFO " not in line:
                reason = line

    async def _relay_video(self, video: asyncio.StreamReader) -> None:
        with suppress(asyncio.IncompleteReadError):
            while True:
                chunk = await video.readexactly(CHUNK)
                for viewer in self._viewers:
                    if viewer.transport.get_write_buffer_size() > VIEWER_BACKLOG:
                        viewer.transport.abort()
                    else:
                        viewer.write(chunk)

    async def _serve_viewer(
        self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter
    ) -> None:
        """Send the video to one viewer until it disconnects."""
        # HTTP rather than bare TCP: go2rtc lists a playing tcp:// source without
        # its URL, which Home Assistant's client rejects.
        writer.write(b"HTTP/1.0 200 OK\r\nContent-Type: video/mp2t\r\n\r\n")
        self._viewers.add(writer)
        self._film_for_viewers()
        try:
            with suppress(ConnectionError):
                await reader.read()
        finally:
            self._viewers.remove(writer)
            writer.close()
            self.hass.loop.call_later(FILM_AFTER_LAST_VIEWER, self._film_for_viewers)

    def _film_for_viewers(self) -> None:
        """Stop the camera while nobody watches."""
        if self._filming != bool(self._viewers):
            self._filming = not self._filming
            self._write(f"video {'on' if self._filming else 'off'}")
