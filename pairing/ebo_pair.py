#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.13"
# dependencies = [
#   "cryptography>=50",
#   "httpx2>=2,<3",
#   "questionary>=2.1,<3",
#   "segno>=1.6,<2",
# ]
# ///
"""Pair an EBO SE through an Enabot account, and print its configuration."""

from base64 import b64decode, b64encode
import hmac
import json
import secrets
import sys
import time
from typing import Any
from urllib.parse import quote, urlencode
from uuid import NAMESPACE_URL, uuid5

from cryptography.hazmat.primitives.ciphers.aead import AESGCM
import httpx2
import questionary
import segno

HOSTS = {
    "INT": "https://ebo.enabotserverintl.com",
    "CN": "https://ebo.enabotserver.com",
}
# The key that encrypts a login, and the key that signs it.
LOGIN_KEYS = {
    "INT": (b"&1V@!H8*82hi4gzH", "i4rX%g25/%,^:AcU"),  # gitleaks:allow
    "CN": (b"35]p7YQ3<}HhSQ'J", "bf(7TGJj*iL7U-7U"),  # gitleaks:allow
}


def b64(data: bytes) -> str:
    """Encode bytes in Base64."""
    return b64encode(data).decode()


def send(
    http: httpx2.Client, method: str, path: str, key: str, fields: dict[str, Any]
) -> dict[str, Any]:
    """Sign and send a request, and return the answer."""
    query = urlencode(sorted(fields.items()), quote_via=quote)
    message = f"{method}&{quote(path, safe='')}&{quote(query, safe='')}"
    sign = b64(hmac.digest(key.encode(), message.encode(), "sha1"))
    params = {**fields, "sign": sign}
    if method == "GET":
        response = http.get(path, params=params)
    else:
        json_type = {"Content-Type": "application/json; charset=utf-8"}
        response = http.post(path, json=params, headers=json_type)
    answer: dict[str, Any] = response.raise_for_status().json()
    return answer


def data_of(answer: dict[str, Any]) -> Any:  # noqa: ANN401
    """Return the data of an answer, or exit with the reason of a failure."""
    if answer["code"] not in {193100, 194400}:
        reason = answer.get("msg") or answer.get("error")
        sys.exit(f"Enabot refused the request: {reason} (code {answer['code']})")
    return answer["data"]


def login(http: httpx2.Client, region: str, email: str, password: str) -> int:
    """Open a session, and return the id of the user."""
    body_key, sign_key = LOGIN_KEYS[region]
    cipher = AESGCM(body_key)
    iv = secrets.token_bytes(16)
    account = {
        "account": email,
        "password": password,
        "login_region": region,
        "device_id": str(uuid5(NAMESPACE_URL, f"mailto:{email}")),
        "app_kind": "Android",
        "app_token": "",
    }
    text = json.dumps(account, separators=(",", ":"))
    envelope = {
        "data": b64(iv + cipher.encrypt(iv, text.encode(), None)),
        "app_type": 2,
        "e_ver": "1.0",
        "nonce": secrets.token_hex(6)[:11],
        "timestamp": time.time_ns() // 1_000_000,
        "signature_version": "1.1",
        "signature_method": "SHA1",
    }
    answer = send(http, "POST", "/api/v1/s1/users/login/", sign_key, envelope)
    if isinstance(answer.get("data"), str):
        sealed = b64decode(answer["data"])
        answer = json.loads(cipher.decrypt(sealed[:16], sealed[16:], None))
    return int(data_of(answer)["user_id"])


def call(
    http: httpx2.Client, method: str, name: str, **fields: object
) -> dict[str, Any]:
    """Send a request about robots in the open session, and return the answer."""
    key = "3U6fhBRbn3QEwQH9LYxv"  # gitleaks:allow
    version = {"signature_version": "1.0", "signature_method": "SHA1"}
    return send(http, method, f"/api/v1/robots/{name}/", key, {**fields, **version})


def list_robots(http: httpx2.Client) -> list[dict[str, Any]]:
    """List the robots of the account, each with the time of its pairing."""
    return data_of(call(http, "GET", "robot")) or []


def wait_for_robot(
    http: httpx2.Client, user_id: int, bind_key: str, last_pairing: int
) -> dict[str, Any]:
    """Return the robot paired after the last pairing, however long it takes."""
    status = ""
    while True:
        time.sleep(3)
        previous = status
        try:
            for entry in list_robots(http):
                if entry["bind_timestamp"] > last_pairing:
                    robot: dict[str, Any] = entry["robot"]
                    return robot
            answer = call(
                http, "POST", "bind_status", user_id=user_id, bind_key=bind_key
            )
            # The code of an answer is not a success while the robot is awaited.
            status = (answer.get("data") or data_of(answer))["status"]
        except httpx2.HTTPError as error:
            status = str(error)
        if status != previous:
            print(f"Enabot: {status}")


def show_code(ssid: str, password: str, bind_key: str, region: str) -> None:
    """Show the robot a QR code, black on white whatever the terminal's colours."""
    wifi = f"s={b64(ssid.encode())}&p={b64(password.encode())}"
    account = f"k={b64(bind_key.encode())}&r={b64(region.encode())}"
    print("\x1b[97;40m", end="")
    segno.make_qr(f"{wifi}&m=2&{account}").terminal(compact=True)
    print("\x1b[0mHold the code about 15 cm from the camera of the robot.")
    print("Press Ctrl+C to cancel.")


def main() -> None:
    """Pair a robot, and print its configuration."""
    region = questionary.select("Region of the account:", list(HOSTS)).unsafe_ask()
    email = questionary.text("Enabot account:").unsafe_ask()
    password = questionary.password("Account password:").unsafe_ask()
    with httpx2.Client(base_url=HOSTS[region], timeout=10) as http:
        user_id = login(http, region, email, password)

        ssid = questionary.text("Wi-Fi network with internet access:").unsafe_ask()
        wifi_password = questionary.password("Wi-Fi password:").unsafe_ask()
        pairings = [entry["bind_timestamp"] for entry in list_robots(http)]
        answer = call(http, "POST", "bind_key", user_id=user_id)
        bind_key = data_of(answer)["bind_key"]
        show_code(ssid, wifi_password, bind_key, region)
        robot = wait_for_robot(http, user_id, bind_key, max(pairings, default=0))

    print("The robot is paired.")
    if robot["tutk_uid_is_error"]:
        sys.exit("Enabot reports that the UID of the robot is not valid.")

    file_format = questionary.select(
        "Configuration format:", ["toml", "yaml"]
    ).unsafe_ask()
    separator = " = " if file_format == "toml" else ": "
    print(f"\nSave this as ebo.{file_format}:\n")
    # A JSON string is also a TOML and a YAML string.
    print(f"uid{separator}{json.dumps(robot['tutk_uid'])}")
    print(f"token{separator}{json.dumps(robot['tutk_token_value'])}")
    print(f"identity{separator}{json.dumps(robot['tutk_token_identity'])}")
    print(f'# robot_ip{separator}"<only needed from another subnet>"')
    print("\nThen run `ebo wifi <network>` to move the robot to another Wi-Fi network.")


if __name__ == "__main__":
    try:
        main()
    except httpx2.HTTPError as error:
        sys.exit(f"The request to Enabot failed: {error}")
    except KeyboardInterrupt:
        sys.exit("Cancelled.")
