#!/usr/local/bin/python3 -P
"""Stands in for `ebo stream`, with a robot in a living room.

living-room.mp4 is a view through the panorama "Lythwood Lounge" by Greg Zaal, which
is in the public domain (CC0): https://polyhaven.com/a/lythwood_lounge
"""

from pathlib import Path
import subprocess
import sys
from threading import Thread
from time import sleep

FFMPEG = "ffmpeg -v error -nostdin -re"
VIDEO = f"{FFMPEG} -stream_loop -1 -i /living-room.mp4 -c copy -f h264 pipe:1"
SOUND = f"{FFMPEG} -f lavfi -i sine=sample_rate=8000 -f alaw -y"
SETTINGS = {"control-speed": 50, "audio-call_volume": 40, "audio-volume": 20}

docked = True


def report(text: str) -> None:
    """Log a line as `ebo` does."""
    sys.stderr.write(f" INFO ebo: {text}\n")
    sys.stderr.flush()


def report_battery() -> None:
    """Report the battery every second."""
    while True:
        report(f"battery 87% charge={docked:d} 4.04V")
        sleep(1)


Thread(target=report_battery, daemon=True).start()
sound = sys.argv[sys.argv.index("--audio-out") + 1]
pipe = int(Path(sound).name)
players = [
    subprocess.Popen(VIDEO.split()),  # noqa: S603
    subprocess.Popen([*SOUND.split(), sound], pass_fds=[pipe]),  # noqa: S603
]
with Path("/config/commands.log").open("a", buffering=1) as log:
    for line in sys.stdin:
        log.write(line)
        match line.split():
            case ["quit"]:
                break
            case ["read", name]:
                report(f"{name} = {SETTINGS.get(name, 0)}")
            case ["action", ("dock" | "undock") as action]:
                docked = action == "dock"
for player in players:
    player.kill()
