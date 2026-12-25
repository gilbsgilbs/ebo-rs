# ebo-rs

A standalone Rust client for the **Enabot EBO SE** robot. It speaks the LAN
subset of the TUTK/Kalay protocol directly. The first pairing needs an Enabot
account and internet access once. The ROLA app and external SDKs are not required.

```bash
ebo status                       # battery
ebo move forward --speed 0.5
ebo action dock
ebo stream > video.h265          # commands on stdin while it runs
ebo wifi "My network" --png code.png
```

![The live video of the robot in Home Assistant, with a joystick and buttons](docs/images/fullscreen.png)

* [User guide](docs/user-guide.md): setup, configuration, every command
* [Home Assistant](home-assistant/README.md): live video and sound, a joystick, automations
* [Protocol](docs/protocol.md): everything known about it, including what this
  client does not use

## What it does

| Capability | State |
|------------|-------|
| Video | H.265 or H.264, 848x480 or 1920x1080, 30 frames a second |
| Still image | The first keyframe, with an optional JPEG through `ffmpeg` |
| Microphone | G.711 A-law, can be stopped and restarted |
| Speaker | Plays files and live sound, G.711 A-law. Volume verified on the robot |
| Drive, dock, undock | The robot acknowledges every command. It finds its dock by itself |
| Night vision, speed level | Verified on the robot |
| Patrol | Drives around the room and returns to its dock. The robot needs a time server |
| Eyes, obstacle avoidance, sleep | Verified on the robot |
| Fall arrest | No effect on the EBO SE. The robot stores the setting, and drives off a table |
| Battery | Percentage, charging flag, voltage |
| Wi-Fi change | A QR code that the robot scans |
| First pairing | [A script](docs/user-guide.md#set-up-a-new-robot) and a QR code that the robot scans. Needs an Enabot account and internet access once |

## Build

```bash
cargo build --release
cargo test
```

Rust 1.89 or newer. No system libraries are required.

To work on the code, install [uv](https://docs.astral.sh/uv/) and Node, then the hooks that
check every commit:

```bash
npm ci --prefix home-assistant/card
uv run pre-commit install
uv run pre-commit run --all-files
```

The tests of the Home Assistant component need Docker. They start a real Home Assistant
with a simulated robot, and use the card in a browser:

```bash
npm run build --prefix home-assistant/card
uv run playwright install chromium
uv run pytest
```

## Using it as a library

The `ebo` binary is a thin wrapper around the crate, which is the intended
entry point for anything longer-lived, such as a home-automation bridge:

```rust
use ebo_rs::config::Config;
use ebo_rs::robot::{Action, Command, Event, Robot};

let cfg = Config::load(None)?;                      // reads ebo.toml
let (mut robot, commands) = Robot::connect(&cfg).await?;
commands.send(Command::Video(true)).await?;
commands.send(Command::Action(Action::EyesOn)).await?;
loop {
    match robot.next_event().await? {
        Event::Media(media) => { /* H.265 / G.711 frames */ }
        Event::Status(status) => { /* battery, and whatever is decoded next */ }
        Event::Quit => break,
        Event::CommandDone { acknowledged } => { /* false means it had no effect */ }
    }
}
robot.shutdown().await?;
```

`Robot::next_event` is the whole event loop: it yields media and decoded
status while servicing keepalives, stepping timed commands and retrying the
stream start, and it never blocks on a timed move. A command reports
`CommandDone { acknowledged: false }` when the robot never confirmed its
frames, which is the only way to tell a delivered command from a lost one.
`Action::ALL` and `Action::name` enumerate the actions without hardcoding
strings.

Hold one `Robot` for the lifetime of the integration rather than connecting per
command, and call `shutdown` before dropping it: it stops the streams, releases
the robot's session, and zeroes the motors only if the client was driving -- a
motor frame cancels whatever the robot is doing on its own, docking included.

An acknowledgement means the robot accepted the command, not that it finished
it: `dock` is acknowledged in milliseconds and takes about 15 s, so watch the
charging flag in `Status::Battery` for the outcome.

## How it is built

| Layer | What it does |
|-------|--------------|
| `tutk::iotc` | LAN discovery (`0x0601`/`0x0401`), session setup, datagram transform, data/keepalive framing; broadcast plus a high-port scan of the configured address or of every LAN neighbour |
| `tutk::av` | Plaintext AV login, `IOCtrl` commands and replies, stream-start sequence, H.265 + G.711 frame reassembly, AV acknowledgements |
| `tutk::rdt` | RDT packet layer used for `MAVLink` control/status |
| `ebo::mavlink` | `MAVLink` v1/v2 frame scanning, plus the EBO's motor, parameter, dock, battery and credential messages |
| `ebo::discover` | Local credential discovery: UDP 9989 announcement + `MAVLink` `UID_REQUEST` over TCP 9990 |
| `sps` | Picture size from an H.265 or H.264 sequence parameter set |
| `ebo::start_token` | Optional `0x9930` JWT wrapper (AES-256-CFB, static key from the ROLA app) |

Established crates are used everywhere they fit: `clap` for the CLI and the
interactive `stream` command grammar, `serde`/`toml` for configuration, `tokio`
for async I/O, `tracing` for diagnostics, and RustCrypto for AES-CFB and
SHA-256. Randomness comes from `getrandom`.

A few pieces are implemented here rather than pulled from a crate:

* **TUTK IOTC/AV/RDT.** These are closed protocols with no Rust implementation;
  the public go2rtc client is a protocol reference.
* **The EBO `MAVLink` dialect.** It is Enabot's own, and
  [protocol.md](docs/protocol.md) lists its messages. The `mavlink` crate would need a
  generated dialect for a few small messages; the local builders are validated against
  known frames.
* **Packet layouts, by hand rather than with `binrw`, `deku` or `zerocopy`.**
  The wire structs are sparse and offset-addressed -- the AV login writes at
  offsets 0, 2, 16, 18, 20, 24, 281, 538 and up in a 570-byte buffer -- so a
  declarative struct needs hand-counted padding between the fields, which is
  easier to get wrong than the offsets themselves. The login also overlaps two
  fields deliberately (`identity` at +24 overwrites the tail of the random id
  at 20..28), which a derive cannot express.

Every change is run against a real EBO SE before it is committed: `clippy`, the
tests, then one session that drives the robot and compares the decoded video
frame to frame to confirm that it moved.

## Similar projects

* [ebo-se-lan-bridge](https://github.com/lilium360/ebo-se-lan-bridge), for the EBO SE,
  runs TUTK's proprietary libraries, which you extract from your own device, and reaches
  Home Assistant over MQTT. The libraries only exist for 32-bit ARM, so it needs a
  Raspberry Pi or an emulator. `ebo-rs` exists to avoid exactly that. The bridge plays the
  robot's sound, and does not talk through it.
* [ebo-body](https://github.com/jglwiz/ebo-body), for the EBO SE, is a bridge in Go with a
  web cockpit, made for recording data sets and for AI agents.
* [ha-enabot](https://github.com/Playcolors-co/ha-enabot) brings the EBO Air 2 and other
  models to Home Assistant through Enabot's cloud. It does not support the EBO SE.

`ebo-rs` is for the EBO SE only. It speaks the protocol itself, so it runs on any Linux
machine without a vendor library, an emulator or the cloud. Home Assistant gets a native
integration with a card to drive the robot. Only the first pairing needs Enabot's server.

## Legal

This is an independent interoperability project, not affiliated with or
endorsed by Enabot or ThroughTek. *Enabot*, *EBO*, *ROLA*, *TUTK* and *Kalay*
are trademarks of their respective owners. You must use it only with hardware
you own and are authorized to access, and comply with your local laws and the
vendors' terms. No vendor SDK, firmware or app code is included or
redistributed. The source and the [user guide](docs/user-guide.md) name the static
strings that interoperability needs.

Copyright (C) 2026 ebo-rs contributors. Licensed under the GNU General Public License,
version 3 or later, see [LICENSE](LICENSE).
