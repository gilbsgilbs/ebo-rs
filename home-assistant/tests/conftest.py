"""Home Assistant in Docker, with the component and a simulated robot."""

from collections.abc import Callable, Iterator
from functools import partial
from importlib.metadata import version
import json
from pathlib import Path
import socket
import subprocess
import time
from typing import Any

import httpx2
from playwright.sync_api import Page
import pytest

TESTS = Path(__file__).parent
ROOT = TESTS.parent.parent
COMPONENT = "custom_components/ebo_rs"


def docker(*args: str) -> str:
    """Run a Docker command and return its output."""
    output = subprocess.check_output(["docker", *args], text=True)  # noqa: S603, S607
    return output.strip()


def lan_address() -> str:
    """Return the address at which a browser on this machine finds go2rtc."""
    with socket.socket(socket.AF_INET, socket.SOCK_DGRAM) as probe:
        probe.connect(("192.0.2.1", 9))
        return str(probe.getsockname()[0])


@pytest.fixture(scope="session")
def container(tmp_path_factory: pytest.TempPathFactory) -> Iterator[str]:
    """Run Home Assistant in the version that uv.lock names."""
    changed = tmp_path_factory.mktemp("changed")
    manifest = json.loads((ROOT / COMPONENT / "manifest.json").read_text())
    (changed / "manifest.json").write_text(json.dumps({**manifest, "requirements": []}))
    go2rtc = (ROOT / "home-assistant/go2rtc.sh").read_text()
    (changed / "run").write_text(go2rtc.replace("192.168.1.10", lan_address()))
    (changed / "run").chmod(0o755)
    files = {
        ROOT / COMPONENT: f"/config/{COMPONENT}",
        changed / "manifest.json": f"/config/{COMPONENT}/manifest.json",
        changed / "run": "/etc/services.d/go2rtc/run",
        ROOT / "ebo.toml.example": "/config/ebo.toml",
        ROOT / "home-assistant/dashboard.yaml": "/config/dashboard.yaml",
        TESTS / "configuration.yaml": "/config/configuration.yaml",
        TESTS / "living-room.mp4": "/living-room.mp4",
        TESTS / "simulated_ebo.py": "/usr/local/bin/ebo",
    }
    running = docker(
        *("run", "--detach", "--publish", "127.0.0.1::8123"),
        *("--publish", "18555:18555", "--publish", "18555:18555/udp"),
        *(f"--volume={file}:{path}:ro" for file, path in files.items()),
        f"ghcr.io/home-assistant/home-assistant:{version('homeassistant')}",
    )
    yield running
    docker("rm", "--force", "--volumes", running)


@pytest.fixture
def execute(container: str) -> Callable[..., str]:
    """Run a command in the container of Home Assistant."""
    return partial(docker, "exec", container)


@pytest.fixture(scope="session")
def browser_context_args(container: str) -> dict[str, Any]:
    """Create a user, add the robot, and log the browser in."""
    url = f"http://{docker('port', container, '8123/tcp').splitlines()[0]}"
    client = {"client_id": f"{url}/"}
    http = httpx2.Client(base_url=url, timeout=30)

    def post(
        path: str, *, json: object = None, data: dict[str, str] | None = None
    ) -> dict[str, str]:
        reply = http.post(path, json=json, data=data).raise_for_status()
        fields: dict[str, str] = reply.json()
        return fields

    for _ in range(60):
        try:
            http.get("/api/onboarding").raise_for_status()
            break
        except httpx2.HTTPError:
            time.sleep(1)
    user = {"name": "test", "username": "test", "password": "test", "language": "en"}
    code = post("/api/onboarding/users", json={**client, **user})["auth_code"]
    grant = {"grant_type": "authorization_code", "code": code}
    tokens = post("/auth/token", data={**client, **grant})
    http.headers["Authorization"] = f"Bearer {tokens['access_token']}"
    for step in ("core_config", "analytics", "integration"):
        post(f"/api/onboarding/{step}", json={**client, "redirect_uri": f"{url}/"})
    flows = "/api/config/config_entries/flow"
    flow = post(flows, json={"handler": "ebo_rs"})["flow_id"]
    post(f"{flows}/{flow}", json={"config_file": "/config/ebo.toml"})

    login = json.dumps({**tokens, "hassUrl": url, "clientId": f"{url}/", "expires": 0})
    storage = [{"name": "hassTokens", "value": login}]
    origins = [{"origin": url, "localStorage": storage}]
    return {"base_url": url, "storage_state": {"origins": origins}}


@pytest.fixture
def card(page: Page) -> Page:
    """Open the dashboard and wait until the card plays the video."""
    page.goto("/ebo-dashboard/0")
    video = page.locator("ebo-rs-card ha-web-rtc-player video")
    video.wait_for()
    page.wait_for_function("(v) => v.currentTime > 1", arg=video.element_handle())
    return page
