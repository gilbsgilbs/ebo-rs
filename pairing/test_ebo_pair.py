"""The pairing tool, with typed keys and a simulated account service."""

from base64 import b64decode, b64encode
from collections.abc import Callable, Iterator
from functools import partial
import json
from pathlib import Path
import tomllib
from typing import Any

from cryptography.hazmat.primitives.ciphers.aead import AESGCM
import httpx2
from prompt_toolkit.application import create_app_session
from prompt_toolkit.input import create_pipe_input
from prompt_toolkit.output import DummyOutput
import pytest
import segno

from pairing import ebo_pair

BENCH = Path(__file__).parent.parent / ".bench"
ENTER = "\r"
DOWN = "\x1b[B"
LOGIN = f"{ENTER}me@example.com{ENTER}account-password{ENTER}"
WIFI = f"Home{ENTER}wifi-password{ENTER}"
WAITING = {"code": 2101443, "data": {"status": "waiting robot to scan QR"}}
LOST: dict[str, Any] = {}
NO_ROBOT = {"code": 194400, "data": None}
type Answers = dict[str, list[dict[str, Any]]]


def robot(machine_code: str, bind_timestamp: int) -> dict[str, Any]:
    """Return a robot as the account service lists it."""
    return {
        "bind_timestamp": bind_timestamp,
        "robot": {
            "machine_code": machine_code,
            "tutk_uid": f"uid of {machine_code}",
            "tutk_uid_is_error": False,
            "tutk_token_value": "robot-token",
            "tutk_token_identity": "robot-identity",
        },
    }


def listed(robots: list[dict[str, Any]]) -> dict[str, Any]:
    """Return the answer that lists robots."""
    return {"code": 194400, "data": robots}


@pytest.fixture
def answers() -> Answers:
    """Return the answers of the service by endpoint, the last one repeated."""
    return {
        "login": [{"code": 193100, "data": {"user_id": 42}}],
        "bind_key": [{"code": 193100, "data": {"bind_key": "secret-bind-key"}}],
        "bind_status": [WAITING, LOST],
        "robot": [NO_ROBOT, NO_ROBOT, NO_ROBOT, listed([robot("NEW", 2)])],
    }


@pytest.fixture
def codes(monkeypatch: pytest.MonkeyPatch) -> list[str]:
    """Collect the text of the QR codes."""
    texts: list[str] = []
    make_qr = segno.make_qr

    def record(text: str) -> segno.QRCode:
        texts.append(text)
        return make_qr(text)

    monkeypatch.setattr(segno, "make_qr", record)
    return texts


@pytest.fixture
def run(
    answers: Answers, monkeypatch: pytest.MonkeyPatch
) -> Iterator[Callable[[str], None]]:
    """Run the tool with typed keys."""
    cipher = AESGCM(ebo_pair.LOGIN_KEYS["INT"][0])

    def answer(request: httpx2.Request) -> httpx2.Response:
        endpoint = request.url.path.split("/")[-2]
        queue = answers[endpoint]
        body = queue.pop(0) if len(queue) > 1 else queue[0]
        if body == LOST:
            msg = "lost"
            raise httpx2.ConnectError(msg)
        if endpoint != "login":
            assert request.headers["cookie"] == "sessionid=secret-cookie"
            return httpx2.Response(200, json=body)
        sealed = b64decode(json.loads(request.content)["data"])
        fields = json.loads(cipher.decrypt(sealed[:16], sealed[16:], None))
        typed = (fields["account"], fields["password"])
        assert typed == ("me@example.com", "account-password")
        iv = bytes(16)
        text = cipher.encrypt(iv, json.dumps(body).encode(), None)
        cookie = {"set-cookie": "sessionid=secret-cookie; Path=/; Secure"}
        data = {"data": b64encode(iv + text).decode()}
        return httpx2.Response(200, json=data, headers=cookie)

    transport = httpx2.MockTransport(answer)
    monkeypatch.setattr(httpx2, "Client", partial(httpx2.Client, transport=transport))
    monkeypatch.setattr("time.sleep", lambda _: None)
    with (
        create_pipe_input() as keyboard,
        create_app_session(input=keyboard, output=DummyOutput()),
    ):

        def start(keys: str) -> None:
            keyboard.send_text(keys)
            ebo_pair.main()

        yield start


@pytest.mark.skipif(not BENCH.exists(), reason="needs the captured request")
def test_request_matches_the_captured_one() -> None:
    fixture = json.loads((BENCH / "sign-fixture.json").read_text())
    sent: list[dict[str, Any]] = []

    def answer(request: httpx2.Request) -> httpx2.Response:
        sent.append(json.loads(request.content))
        assert request.url.path == fixture["path"]
        return httpx2.Response(200, json={})

    transport = httpx2.MockTransport(answer)
    with httpx2.Client(base_url="https://test", transport=transport) as http:
        user_id = fixture["params"]["user_id"]
        ebo_pair.call(http, fixture["method"], "bind_key", user_id=user_id)
    assert sent == [{**fixture["params"], "sign": fixture["expected_sign"]}]


def test_signature_encodes_reserved_characters() -> None:
    signs: list[str] = []

    def answer(request: httpx2.Request) -> httpx2.Response:
        signs.append(json.loads(request.content)["sign"])
        return httpx2.Response(200, json={})

    transport = httpx2.MockTransport(answer)
    with httpx2.Client(base_url="https://test", transport=transport) as http:
        ebo_pair.send(http, "POST", "/a/b/", "key", {"b": "a b*c~d+e/é", "a": 1})
    assert signs == ["7vypmTAe3Zj3t8hRi6ZcIgchfas="]


@pytest.mark.parametrize(
    ("format_keys", "separator"), [(ENTER, " = "), (DOWN + ENTER, ": ")]
)
def test_pairing_prints_the_configuration(
    run: Callable[[str], None],
    codes: list[str],
    capsys: pytest.CaptureFixture[str],
    format_keys: str,
    separator: str,
) -> None:
    run(LOGIN + WIFI + format_keys)
    output = capsys.readouterr().out
    configuration = output.split("\n\n")[-2]
    assert tomllib.loads(configuration.replace(separator, " = ")) == {
        "uid": "uid of NEW",
        "token": "robot-token",
        "identity": "robot-identity",
    }
    assert codes == [
        "s=SG9tZQ==&p=d2lmaS1wYXNzd29yZA==&m=2&k=c2VjcmV0LWJpbmQta2V5&r=SU5U"
    ]
    assert "Enabot: waiting robot to scan QR\nEnabot: lost\n" in output
    for secret in ("account-password", "wifi-password", "secret-"):
        assert secret not in output


def test_configuration_is_that_of_the_robot_just_paired(
    run: Callable[[str], None],
    answers: Answers,
    capsys: pytest.CaptureFixture[str],
) -> None:
    before = [robot("AGAIN", 1), robot("OTHER", 2)]
    after = [robot("AGAIN", 3), robot("OTHER", 2)]
    answers["robot"] = [listed(before)] * 200 + [listed(after)]
    answers["bind_status"] = [WAITING]
    run(LOGIN + WIFI + ENTER)
    assert 'uid = "uid of AGAIN"' in capsys.readouterr().out


@pytest.mark.parametrize(
    ("endpoint", "answer", "message"),
    [
        ("login", {"code": 1, "msg": "wrong password"}, r"wrong password \(code 1\)"),
        ("bind_key", {"code": 2, "error": "refused"}, r"refused \(code 2\)"),
        ("bind_status", {"code": 3, "msg": "bad key"}, r"bad key \(code 3\)"),
        ("robot", {"code": 4, "msg": "no session"}, r"no session \(code 4\)"),
    ],
)
def test_failure_is_explained(
    run: Callable[[str], None],
    answers: Answers,
    endpoint: str,
    answer: dict[str, Any],
    message: str,
) -> None:
    answers[endpoint] = [answer]
    with pytest.raises(SystemExit, match=message):
        run(LOGIN + WIFI)
