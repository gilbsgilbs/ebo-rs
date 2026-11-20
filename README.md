# ebo-rs

A standalone Rust client for the **Enabot EBO SE** robot. It speaks the LAN
subset of the TUTK/Kalay protocol directly. No phone, app, cloud account, or
external SDK is required at runtime.

## What is implemented

| Layer | What it does |
|-------|--------------|
| `tutk::iotc` | LAN discovery (`0x0601`/`0x0401`), session setup, datagram transform, data/keepalive framing; broadcast, ARP, `/24` unicast sweep, and high-port scan |
| `tutk::av` | Plaintext AV login, `IOCtrl` commands, stream-start sequence, H.265 + G.711 frame reassembly, AV acknowledgements |
| `tutk::rdt` | RDT packet layer used for `MAVLink` control/status |
| `ebo::mavlink` | `MAVLink` v1/v2 frame scanning, plus the EBO's motor, parameter, dock, battery and credential messages |
| `ebo::discover` | Local credential discovery: UDP 9989 announcement + `MAVLink` `UID_REQUEST` over TCP 9990 |
| `ebo::start_token` | Optional `0x9930` JWT wrapper (AES-256-CFB, static key from the ROLA app) |

## Credentials and static strings

The client needs a 20-character TUTK **UID**, an AV **token**, and an AV
**identity/account**. Supply them in `ebo.toml`. `ebo discover` reads all three
from the robot over the LAN, so no cloud account is involved.

Some protocol values are static strings rather than per-device secrets:

* **`auth_key`** is a static string from the ROLA app (`3C7VTIGz`). The built-in
  default is used when the setting is omitted, so no feature is lost by leaving
  it out. It is required for IOTC discovery and session setup; a wrong value
  prevents connection.
* **`0x9930` AES key** is a static string from the ROLA app. It is built into
  the client and is only used to wrap a JWT supplied in `start_token`; it needs
  no configuration.
* **TUTK datagram transform key** is a static string from the TUTK protocol. It
  is built in and always required for IOTC traffic.

No license key is used.

### Optional `0x9930` authorization

Some firmware requires a `0x9930` authorization message carrying a cloud JWT:

```toml
start_token = "eyJhbGciOiJIUzI1NiIs..."
```

The client wraps the token in the 1016-byte payload the robot expects and sends
it to the robot only. A token that is malformed, missing its `u_id` claim,
expired, or too long for the payload is a startup error, not a warning.

**This is a vendor credential and it expires.** It originates from the Enabot
cloud via the ROLA app, and there is no local way to refresh it, so any setup
that depends on it eventually stops working. Leaving `start_token` unset is the
recommended configuration and the only one that keeps working offline
indefinitely: the client logs `no start_token configured; connecting without
0x9930` and skips the message. The firmware validated for this project streams
video and audio either way. On firmware that enforces `0x9930`, **video and
audio may fail to start** without it; discovery, battery/status, and control
still work.

## Build

```bash
cargo build --release
# binary: target/release/ebo
```

Rust 1.88 or newer (edition 2024; the code uses let chains). No system
libraries are required.

```bash
cargo test
cargo clippy --all-targets   # clean; clippy::pedantic is warned via [lints]
```

## Configure

### Option A: TOML file

```bash
cp ebo.toml.example ebo.toml
$EDITOR ebo.toml
```

`ebo.toml` in the current directory is loaded automatically; `--config PATH`
selects another file. It is the only source of settings, overridden only by the
command-line flags that expose a value. `ebo.toml.example` is a commented
template; every setting and what its absence costs:

| Setting | Effect when missing or wrong |
|---------|------------------------------|
| `uid`, `token`, `identity` | Required. Missing values cause a startup error; nothing works. |
| `auth_key` | Uses the built-in static string from the ROLA app; no feature is lost. A wrong override prevents discovery and session setup. |
| `robot_ip` | Recommended. Falls back to broadcast, ARP and a subnet sweep, which only probe ports 32761 and 47340; the high-port scan needs this setting, so a robot that rebooted onto another high port will not be found. |
| `robot_port` | The client scans the robot's high UDP ports. A wrong value prevents connection. |
| `start_token` | The `0x9930` message is skipped. Recommended; on firmware requiring that message, video/audio may not start while status and control work. |
| `user_id` | `ebo discover` requires it, via this setting or `--user-id`. |

### Option B: local credential discovery

If the robot exposes its local provisioning service:

```bash
./target/release/ebo discover --user-id 350956 --save ebo.toml
# or, if you already know the IP:
./target/release/ebo discover --ip 192.168.1.50 --user-id 350956 --save ebo.toml
```

`--user-id` is your numeric Enabot account id (not a secret); set `user_id` in
the config file to avoid repeating it. The generated `ebo.toml` contains the
UID, token and account, and is written with mode `0600`. `--save` refuses to
overwrite an existing file unless `--force` is given.

## Usage

```bash
# Connection + battery check
ebo status

# Drive
ebo move forward --speed 0.5 --duration-ms 600
ebo move left
ebo move stop

# Actions (ebo action --help lists them all)
ebo action dock
ebo action undock
ebo action eyes-on
ebo action night-off
ebo action patrol-on
ebo action sleep

# Raw MAVLink (hex) over RDT, for debugging
ebo raw-mavlink fe0c000000...

# Video: raw H.265 Annex-B on stdout, commands on stdin
ebo stream > /tmp/ebo.h265
```

`ebo stream` accepts these stdin commands while running:

```
move <forward> <turn> [milliseconds]   # both axes in -1..=1, negatives allowed
action <name>
stop
quit
```

Out-of-range speeds and unknown action names are rejected with the list of
valid values rather than silently clamped or ignored. `ebo status` exits
non-zero if the robot connects but reports no status.

Only one client can use the robot at a time, and the robot keeps a session for a
while after a client disappears. Stop any other TUTK client before running
`ebo`; otherwise the new login or stream hangs.

`ebo` releases its session on exit, but the robot still reserves its video
encoder for a while afterwards. Measured on the validated unit: reconnecting
every ~12 seconds gives video for about two sessions, after which a session
still logs in and carries audio and battery status but no video, and recovers
after roughly a minute idle. The client re-sends the stream-start sequence and
then says so explicitly rather than streaming silence. If you need continuous
use, hold one session open with `ebo stream` and send commands on its stdin
instead of reconnecting for each command.

The EBO chooses a high IOTC UDP port at boot and does not reliably answer the
classic port 32761. When `robot_ip` is set, `ebo` retries discovery and scans
the high UDP range for the current responder, so no manual wake or external
service is needed. That scan took 7 seconds on the validated unit; set
`robot_port` to skip it, at the cost of a stale value after the robot reboots.

Pipe the raw stream to any HEVC-aware consumer:

```bash
ebo stream --quiet | ffmpeg -f hevc -i - -c copy -f rtsp rtsp://127.0.0.1:8554/ebo
```

Audio (listen-only, G.711) is discarded unless `--audio-out FILE` is given,
which writes `[codec:u8][flags:u8][len:u16 LE][payload]` records.

## Using it as a library

The `ebo` binary is a thin wrapper around the crate, which is the intended
entry point for anything longer-lived, such as a home-automation bridge:

```rust
use ebo_rs::config::Config;
use ebo_rs::robot::{Action, Command, Event, Robot};

let cfg = Config::load(None)?;                      // reads ebo.toml
let (mut robot, commands) = Robot::connect(&cfg).await?;
commands.send(Command::Action(Action::EyesOn)).await?;
loop {
    match robot.next_event().await? {
        Event::Media(media) => { /* H.265 / G.711 frames */ }
        Event::Status(status) => { /* battery, and whatever is decoded next */ }
        Event::Quit => break,
        Event::CommandDone => {}
    }
}
robot.shutdown().await?;
```

`Robot::next_event` is the whole event loop: it yields media and decoded
status while servicing keepalives, stepping timed commands and retrying the
stream start, and it never blocks on a timed move. `Action::ALL` and
`Action::name` enumerate the actions without hardcoding strings.

Hold one `Robot` for the lifetime of the integration rather than connecting per
command, and call `shutdown` before dropping it: it stops the streams, zeroes
the motors and releases the robot's session.

## Implementation choices

Established crates are used everywhere they fit: `clap` for the CLI and the
interactive `stream` command grammar, `serde`/`toml` for configuration, `tokio`
for async I/O, `tracing` for diagnostics, and RustCrypto for AES-CFB and
SHA-256. Randomness comes from `getrandom`.

A few pieces are implemented here rather than pulled from a crate:

* **TUTK IOTC/AV/RDT.** These are closed protocols with no Rust implementation;
  the public go2rtc client is a protocol reference.
* **The EBO `MAVLink` dialect.** It is a private dialect (messages 16/17, 200,
  202, 207, 229). A general `mavlink` crate would need a generated dialect for
  six small messages; the local builders are validated against known frames.

## Protocol notes

* **IOTC**: UDP discovery and session setup. The client sends `0x0601`
  discovery, accepts a `0x0602` response (or completes the
  `0x0401`/`0x0402`/`0x0404` session handshake directly on the robot's media
  port), then exchanges `0x0407`/`0x0408` data packets. Header byte 15 selects
  DTLS (`1`) or plaintext AV/RDT (`0`); the EBO SE uses `0`. Datagrams use
  TUTK's fixed `Charlie is the designer of P2P!!` transform (public
  obfuscation, not encryption). Broadcast is often filtered, so the client also
  tries a directed broadcast per interface (taken from the interface list, not
  from a route lookup, so it works with no default route), ARP, a unicast sweep
  of the local `/24`, and a high-port scan when `robot_ip` is set.
* **AV**: a DTLS `ClientHello` probe (a fixed 75-byte message with a fresh
  random; the firmware answers with a debug string rather than a handshake, so
  no DTLS session is ever established), then a 570/572-byte plaintext login whose
  token field is `SHA-256(token)` at offset 281. An `IOCtrl` sequence of
  `0x9930`/`0x32a`/`0x1ff`/`0x9936`/`0x300` starts the stream; it is
  unacknowledged, so the client re-sends it if no video arrives within three
  seconds, and `0x2ff`/`0x301` stop the streams on exit. Media chunks use
  a short or long header selected by flag bit 3 and carry a 16-bit sequence
  number; video chunks carry 848x480 HEVC, audio is G.711. The client strips the
  16-byte per-frame trailer, returns Annex-B video, and waits for the next
  keyframe after a sequence gap.
* **RDT**: 20-byte header with wire magic `5a 97 c2 f1` on IOTC channel 1.
  Server data is type `0x02`, client data/ack type `0x46`, heartbeat `0x01`.
  `MAVLink` frames are carried as RDT data; battery/status works this way.

## Validation status

Every change in this repository was run against a real EBO SE before being
committed: `cargo clippy --all-targets`, `cargo test`, then `ebo status`, a
`ebo stream` session driving `move`/`action` commands over stdin with the
output decoded by `ffmpeg`, and a one-shot `ebo move`.

Verified on hardware:

* automatic high-port discovery and session setup (the robot moved from UDP
  port 47340 to 39418 between boots; the scan found the new port, in 7
  seconds);
* plaintext AV login and the full `0x32a`/`0x1ff`/`0x9936`/`0x300` start
  sequence with no `start_token` configured, i.e. without the `0x9930` message
  (video, audio and battery status all work without it on this unit);
* 848x480 HEVC video, decoded cleanly with `ffmpeg` (360-423 frames in a
  16-second run, zero decoder errors); incomplete chunks are dropped and the
  client resynchronizes on the next keyframe;
* G.711 audio output and interactive `move`/`action`/`stop` commands while
  streaming, with media continuing to flow during a timed move;
* RDT battery/status and successful `stop` / `eyes-on` actions;
* session release on exit, and the robot's behaviour when it is not honoured:
  see the note on repeated reconnections under *Usage*.

Verified locally, without a robot:

* IOTC obfuscation against vectors from the public go2rtc implementation
  (`tests` in `transcode.rs`);
* IOTC discovery/session/data framing, and the RDT hello/data/ack exchange,
  against a mock robot (`tests/iotc_mock.rs`, `tests/rdt_mock.rs`);
* `MAVLink` motor/parameter/command frames against known reference frames;
* AV short/long chunk-header parsing, frame-info validation, multi-chunk
  reassembly, and the keyframe resynchronization after a sequence gap;
* the `0x9930` wrapper against a known payload layout, including its length
  boundary and expiry check.

**Not exercised on hardware: credential discovery over UDP 9989/TCP 9990.** The
robot refuses TCP 9990 while it is linked to an account, so this path can only
be tested against an unlinked robot in pairing mode. It fails fast and says so.

Run with `RUST_LOG=debug` (or `RUST_LOG=trace` for packet-level logs).

## Limitations

* **LAN only.** No TUTK master server, relay, NAT traversal, cloud account or
  remote access.
* One AV session at a time. Stop any other TUTK client first, or a login can
  appear to hang; repeated quick reconnections cost video until the robot frees
  its encoder. See *Usage*.
* The robot must be reachable on the same subnet. Set `robot_ip` to enable the
  high-port scan; without it, only the classic discovery ports and subnet
  sweep are used.
* Some firmware may require the optional `0x9930` message; without a
  `start_token` media may not start on such units, while discovery, status and
  control continue to work.
## Legal

This is an independent interoperability project, not affiliated with or
endorsed by Enabot or ThroughTek. *Enabot*, *EBO*, *ROLA*, *TUTK* and *Kalay*
are trademarks of their respective owners. You must use it only with hardware
you own and are authorized to access, and comply with your local laws and the
vendors' terms. No vendor SDK, firmware or app code is included or
redistributed. The static interoperability strings are documented above.

Copyright (C) 2026 ebo-rs contributors. Licensed under the GNU General Public License,
version 3 or later, see [LICENSE](LICENSE).
