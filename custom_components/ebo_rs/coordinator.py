"""One `ebo stream` process, shared by every entity of a robot."""

import asyncio
from contextlib import suppress
import fcntl
from itertools import cycle
import logging
import os
from pathlib import Path
import platform
import re
from typing import TYPE_CHECKING

from homeassistant.config_entries import ConfigEntry
from homeassistant.core import HomeAssistant
from homeassistant.exceptions import HomeAssistantError
from homeassistant.helpers.update_coordinator import DataUpdateCoordinator, UpdateFailed
from homeassistant.util import dt as dt_util

from .const import DOMAIN

_LOGGER = logging.getLogger(__name__)

EBO = Path(__file__).parent / f"ebo-{platform.machine()}"

CONF_CONFIG_FILE = "config_file"
BATTERY = "battery"
PATROL = "patrol-active"
CHARGING = "charging"

RETRY_AFTER = 10
# `ebo` can search for the robot's port for 45 seconds first.
CONNECT_LIMIT = 60
# The robot reports its battery every second.
SILENCE_LIMIT = 30
QUIT_TIMEOUT = 5
# go2rtc reopens the video for every still image.
FILM_AFTER_LAST_VIEWER = 15
# A multiple of the 188-byte MPEG-TS packet, so viewers join on a packet boundary.
CHUNK = 188 * 7
VIEWER_BACKLOG = 4 * 1024 * 1024

# Sound is stamped when it arrives. This counts samples instead, follows the
# arrival slowly, or at once after a pause, and never runs backwards.
_EVEN = (
    "asetpts='st(1,PTS-NB_CONSUMED_SAMPLES-ld(0));"
    "st(0,ld(0)+if(gt(ld(1),SR),ld(1),max(ld(1)/32,-NB_SAMPLES/16)))"
    "+NB_CONSUMED_SAMPLES'"
)
# `-copyts` keeps both inputs on the same clock, however long the camera pauses.
FFMPEG = (
    "ffmpeg -v error -copyts"
    " -fflags nobuffer -probesize 32768 -use_wallclock_as_timestamps 1 -i pipe:0"
    " -use_wallclock_as_timestamps 1 -f alaw -ar 8000 -i pipe:{sound}"
    f" -map 0:v -map 1:a -c:v copy -af {_EVEN} -c:a aac -ar 48000"
    " -flush_packets 1 -pes_payload_size 0 -f mpegts pipe:1"
)

# Half a second. More would play late after a pause of the video.
SOUND_BACKLOG = 4096

# What a browser records, as `ebo stream --audio-in` expects it.
DECODE = (
    "ffmpeg -v error -fflags nobuffer -analyzeduration 0 -i pipe:0"
    " -f alaw -ar 8000 -ac 1 -flush_packets 1 pipe:1"
)

# What the entities show, by the name `ebo stream` reads it with.
SETTINGS = (
    PATROL,
    "control-speed",
    "audio-call_volume",
    "audio-volume",
    "display-enable",
    "video-night_vision",
    "control-auto_avoidance",
)

QUALITIES = ["auto", "high", "medium", "low"]
CODECS = ["h264", "h265"]

# These match what `stream_cmd` in src/bin/ebo/stream.rs logs.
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
        self._quality = "auto"
        self.codec = CODECS[0]
        self._ebo: asyncio.subprocess.Process | None = None
        self._muxer: asyncio.subprocess.Process | None = None
        self._speaker: int | None = None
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

    @property
    def quality(self) -> str:
        """The video quality, which every session starts with."""
        return self._quality

    @quality.setter
    def quality(self, quality: str) -> None:
        self._quality = quality
        self._write(f"quality {quality}")

    def send(self, command: str) -> None:
        """Send a command to the connected robot."""
        self.check_connected()
        self._write(command)

    async def async_open_speaker(self) -> asyncio.StreamWriter:
        """Return a stream that plays the recording written to it."""
        self.check_connected()
        ffmpeg = await asyncio.create_subprocess_exec(
            *DECODE.split(), stdin=asyncio.subprocess.PIPE, stdout=self._speaker
        )
        if TYPE_CHECKING:
            assert ffmpeg.stdin is not None
        return ffmpeg.stdin

    async def async_media_path(self, suffix: str) -> Path:
        """Return where to save a photo or a recording that starts now."""
        media = next(iter(self.hass.config.media_dirs.values()))
        name = dt_util.now().strftime("%Y-%m-%d %H.%M.%S")
        path = Path(media, "ebo", name + suffix)
        await self.hass.async_add_executor_job(
            lambda: path.parent.mkdir(parents=True, exist_ok=True)
        )
        return path

    def check_connected(self) -> None:
        """Raise an error unless the robot is connected."""
        if not (self.data and self.last_update_success):
            raise HomeAssistantError(
                translation_domain=DOMAIN, translation_key="not_connected"
            )

    def _write(self, command: str) -> None:
        ebo = self._ebo
        if ebo is not None and ebo.stdin is not None and ebo.returncode is None:
            _LOGGER.debug("> %s", command)
            ebo.stdin.write(f"{command}\n".encode())

    async def _keep_connected(self) -> None:
        while True:
            try:
                reason = await self._run_session()
            except TimeoutError:
                reason = "the robot sends no status"
            self.async_set_update_error(UpdateFailed(reason))
            await asyncio.sleep(RETRY_AFTER)

    async def _run_session(self) -> str:
        """Run `ebo stream` until it exits and return the reason."""
        self.data = {}
        video_out, video_in = os.pipe()
        sound_out, sound_in = os.pipe()
        speech_out, self._speaker = os.pipe()
        fcntl.fcntl(sound_in, fcntl.F_SETPIPE_SZ, SOUND_BACKLOG)
        try:
            self._ebo = ebo = await asyncio.create_subprocess_exec(
                EBO,
                "--config",
                self.config_entry.data[CONF_CONFIG_FILE],
                "stream",
                "--quiet",
                "--audio-out",
                f"/dev/fd/{sound_in}",
                "--audio-in",
                f"/dev/fd/{speech_out}",
                stdin=asyncio.subprocess.PIPE,
                stdout=video_in,
                stderr=asyncio.subprocess.PIPE,
                pass_fds=(sound_in, speech_out),
                env=os.environ | {"NO_COLOR": "1", "RUST_LOG": "info"},
            )
        finally:
            for end in (video_in, sound_in, speech_out):
                os.close(end)
        relay = asyncio.create_task(self._relay_video(video_out, sound_out))
        self._write(f"quality {self.quality}")
        self._filming = True
        self._film_for_viewers()
        try:
            if TYPE_CHECKING:
                assert ebo.stderr is not None
            return await self._read_status(ebo.stderr)
        finally:
            self._write("quit")
            try:
                async with asyncio.timeout(QUIT_TIMEOUT):
                    await ebo.wait()
            except TimeoutError:
                ebo.kill()
            relay.cancel()
            for end in (video_out, sound_out, self._speaker):
                os.close(end)

    async def _read_status(self, output: asyncio.StreamReader) -> str:
        reason = "ebo stopped"
        settings = cycle(SETTINGS)
        async with asyncio.timeout(CONNECT_LIMIT) as limit:
            while line := (await output.readline()).decode(errors="replace"):
                line = line.strip()
                _LOGGER.debug("< %s", line)
                if status := parse_status(line):
                    limit.reschedule(self.hass.loop.time() + SILENCE_LIMIT)
                    self.async_set_updated_data(self.data | status)
                    unread = set(SETTINGS) - self.data.keys()
                    if BATTERY in status and unread:
                        self._write(f"read {next(s for s in settings if s in unread)}")
                    elif BATTERY in status and self.data[PATROL]:
                        # The robot does not say when it ends.
                        self._write(f"read {PATROL}")
                elif line and " INFO " not in line:
                    reason = line
        return reason

    async def _relay_video(self, video: int, sound: int) -> None:
        """Send the video and the sound to the viewers."""
        while True:
            self._muxer = muxer = await asyncio.create_subprocess_exec(
                *FFMPEG.format(sound=sound).split(),
                stdin=video,
                stdout=asyncio.subprocess.PIPE,
                pass_fds=(sound,),
            )
            if TYPE_CHECKING:
                assert muxer.stdout is not None
            try:
                with suppress(asyncio.IncompleteReadError):
                    while True:
                        self._send_to_viewers(await muxer.stdout.readexactly(CHUNK))
                if await muxer.wait() >= 0:
                    # Not killed by `_film_for_viewers`, so it failed.
                    await asyncio.sleep(1)
            finally:
                if muxer.returncode is None:
                    muxer.kill()

    def _send_to_viewers(self, chunk: bytes) -> None:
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
        """Stop the camera and the microphone while nobody watches."""
        if self._filming != bool(self._viewers):
            self._filming = not self._filming
            state = "on" if self._filming else "off"
            if self._filming:
                if self._muxer and self._muxer.returncode is None:
                    # It still holds the last picture from before the pause.
                    self._muxer.kill()
                self._write(f"codec {self.codec}")
            self._write(f"audio {state}")
            self._write(f"video {state}")
            if self._filming:
                self._write(f"quality {self.quality}")
