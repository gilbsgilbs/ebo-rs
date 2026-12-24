# ebo-rs

A standalone Rust client for the **Enabot EBO SE** robot. It speaks the LAN
subset of the TUTK/Kalay protocol directly. No phone, app, cloud account, or
external SDK is required at runtime.

## What is implemented

| Capability | State |
|------------|-------|
| Video | H.265 or H.264 Annex-B on stdout; 848x480, or 1920x1080 at the `high` quality level |
| Audio in (microphone) | G.711 A-law, listen-only; `audio off`/`audio on` stop and restart the feed |
| Audio out (speaker) | Not implemented |
| Speaker volume | `ebo volume set 0..100` writes `audio-call_volume` and the robot echoes it back; with no speaker output there is nothing to hear it on |
| Still image | `ebo snapshot`, the first keyframe, with an optional JPEG through `ffmpeg` |
| Stream quality | `ebo quality get` / `ebo quality set auto\|high\|medium\|low`; `high` is 1080p, the rest 480p |
| Video encoder | `ebo codec get` / `ebo codec set h264\|h265`; the robot keeps the choice across sessions |
| Throughput and loss | `ebo stats`, and a summary at the end of `ebo stream` |
| Picture size | Read from the keyframe's parameter set, since the robot has no getter for it; reported by `ebo stats` and logged by `ebo stream` |
| Drive | Forward/back and turn, as timed pulses; the robot confirms every frame |
| Speed | `--speed` per command, or `speed` in the configuration file. `ebo speed set 0..100` writes the robot's stored level, which scales every movement: at 1 the robot does not move |
| Dock | `action dock`; the robot searches for the station and parks itself, about 15 s |
| Undock | A short forward pulse, not a firmware command |
| Night vision / IR | `action night-on` (night) / `action night-off` (day) |
| Eyes, obstacle avoidance, fall arrest, patrol, sleep | Parameter writes, accepted by the robot |
| Scheduled patrols | Not implemented; only patrol on/off |
| Status | Battery percent, charging flag, pack voltage |
| Wi-Fi signal | Not available: no LAN mechanism exists on this model |
| Obstacle telemetry | Not available: nothing on the control channel reports an obstacle |
| Credential discovery | UDP 9989 + TCP 9990, untested (see *Validation status*) |

"Accepted by the robot" means the write was delivered and echoed back; the
robot echoes unknown parameter names too, so an echo is not proof that a
setting exists. The effect of each one above was not observed directly, except
where *Validation status* says so.

| Layer | What it does |
|-------|--------------|
| `tutk::iotc` | LAN discovery (`0x0601`/`0x0401`), session setup, datagram transform, data/keepalive framing; broadcast plus a high-port scan of the configured address or of every LAN neighbour |
| `tutk::av` | Plaintext AV login, `IOCtrl` commands and replies, stream-start sequence, H.265 + G.711 frame reassembly, AV acknowledgements |
| `tutk::rdt` | RDT packet layer used for `MAVLink` control/status |
| `ebo::mavlink` | `MAVLink` v1/v2 frame scanning, plus the EBO's motor, parameter, dock, battery and credential messages |
| `ebo::discover` | Local credential discovery: UDP 9989 announcement + `MAVLink` `UID_REQUEST` over TCP 9990 |
| `sps` | Picture size from an H.265 or H.264 sequence parameter set |
| `ebo::start_token` | Optional `0x9930` JWT wrapper (AES-256-CFB, static key from the ROLA app) |

## Credentials and static strings

The client needs a 20-character TUTK **UID**, an AV **token** and an AV
**identity/account** in `ebo.toml`. `ebo discover` reads all three from the
robot over the LAN, so no cloud account is involved.

Three values are static strings shared by every install, not per-device
secrets: `auth_key` (`3C7VTIGz`, from the ROLA app, required for discovery and
session setup, built in as the default), the `0x9930` AES key (from the ROLA
app, built in) and the TUTK datagram transform key (from the TUTK protocol,
built in). No license key is used.

### Optional `0x9930` authorization

Some firmware requires a `0x9930` authorization message carrying a cloud JWT:

```toml
start_token = "eyJhbGciOiJIUzI1NiIs..."
```

The client wraps it in the 1016-byte payload the robot expects and sends it to
the robot only. A token that is malformed, missing its `u_id` claim, expired or
too long is a startup error.

**It is a vendor credential and it expires**, with no local way to refresh it.
Leaving `start_token` unset is recommended and is the only configuration that
keeps working offline indefinitely; the firmware validated here streams either
way. On firmware that enforces `0x9930`, media may not start without it, while
discovery, status and control still work.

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
| `robot_ip` | Every LAN neighbour is scanned instead, which takes a few seconds longer. |
| `robot_port` | The port is found by scanning. Pinning it is discouraged: the EBO picks a new port on every boot, so the value goes stale and the client then reports it rather than searching. |
| `start_token` | The `0x9930` message is skipped. Recommended; on firmware requiring that message, video/audio may not start while status and control work. |
| `user_id` | `ebo discover` requires it, via this setting or `--user-id`. |
| `speed` | `ebo move` drives at full amplitude unless `--speed` is given. |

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
ebo speed set 60                     # the robot's stored level, 0 to 100
ebo volume set 40                    # speaker volume, 0 to 100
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

# AV IOCtrl: send one and print the reply, or watch what the robot sends
ebo ioctl 0x990c
ebo ioctl --listen 30

# One still image, and the video quality the robot sends
ebo snapshot --out shot.h265 --jpeg
ebo quality get
ebo quality set low

# Which encoder the robot uses. The robot keeps this across sessions
ebo codec get
ebo codec set h264

# Throughput, frame rate, loss and the encoded picture size
ebo stats --seconds 15

# Video: raw Annex-B on stdout, commands on stdin
ebo stream > /tmp/ebo.h265
```

`ebo stream` accepts these stdin commands while running:

```
move <forward> <turn> [milliseconds]   # both axes in -1..=1, negatives allowed
action <name>
audio on|off                           # start or stop the robot's microphone feed
video on|off                           # start or stop the camera, keeping the session
raw <hex>                              # a MAVLink frame, for probing
stop
quit
```

Out-of-range speeds and unknown action names are rejected with the list of
valid values rather than silently clamped. `ebo status` exits non-zero if the
robot connects but reports no status, and a command the robot never
acknowledges is an error rather than a silent no-op.

Run one client at a time. The robot accepts more, but they share its bandwidth:
a second client lost 81% of its frames while the first one streamed.
Reconnecting costs nothing, since `ebo` closes its session on exit. A client
that is killed leaves its session open, and the robot keeps serving it for about
a minute at the expense of the next one.

The EBO chooses a high IOTC UDP port at boot and never answers the classic TUTK
port 32761, so discovery is a port scan. With `robot_ip` set it scans that
address (3 seconds on the validated unit); without it, it probes the local
subnet to find the live hosts and scans those (7 seconds for 14 neighbours).
Pinning `robot_port` skips the scan until the robot next reboots, after which
it only produces a clear error.

Pipe the raw stream to any HEVC-aware consumer:

```bash
ebo stream --quiet | ffmpeg -f hevc -i - -c copy -f rtsp rtsp://127.0.0.1:8554/ebo
```

Audio (listen-only, G.711) is discarded unless `--audio-out FILE` is given,
which writes `[codec:u8][flags:u8][len:u16 LE][payload]` records.

## Home Assistant

`home-assistant/` holds a Home Assistant integration built on `ebo stream`:
camera, live video, battery, settings, driving and docking. See
[home-assistant/README.md](home-assistant/README.md).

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

## Implementation choices

Established crates are used everywhere they fit: `clap` for the CLI and the
interactive `stream` command grammar, `serde`/`toml` for configuration, `tokio`
for async I/O, `tracing` for diagnostics, and RustCrypto for AES-CFB and
SHA-256. Randomness comes from `getrandom`.

A few pieces are implemented here rather than pulled from a crate:

* **TUTK IOTC/AV/RDT.** These are closed protocols with no Rust implementation;
  the public go2rtc client is a protocol reference.
* **The EBO `MAVLink` dialect.** It is private (messages 16/17, 200, 202, 207,
  228, 229). The `mavlink` crate would need a generated dialect for seven small
  messages; the local builders are validated against known frames.
* **Packet layouts, by hand rather than with `binrw`, `deku` or `zerocopy`.**
  The wire structs are sparse and offset-addressed -- the AV login writes at
  offsets 0, 2, 16, 18, 20, 24, 281, 538 and up in a 570-byte buffer -- so a
  declarative struct needs hand-counted padding between the fields, which is
  easier to get wrong than the offsets themselves. The login also overlaps two
  fields deliberately (`identity` at +24 overwrites the tail of the random id
  at 20..28), which a derive cannot express.

## Protocol notes

* **IOTC**: UDP discovery and session setup. The client sends `0x0601`
  discovery, accepts a `0x0602` response (or completes the
  `0x0401`/`0x0402`/`0x0404` session handshake directly on the robot's media
  port), then exchanges `0x0407`/`0x0408` data packets. Header byte 15 selects
  DTLS (`1`) or plaintext AV/RDT (`0`); the EBO SE uses `0`. Datagrams use
  TUTK's fixed `Charlie is the designer of P2P!!` transform (public
  obfuscation, not encryption). The robot never answers the classic port
  32761, so discovery is a scan of the dynamic port range: of `robot_ip` when
  set, otherwise of each live host on the local subnet.
* **AV**: a DTLS `ClientHello` probe (a fixed 75-byte message with a fresh
  random; the firmware answers with a debug string rather than a handshake, so
  no DTLS session is ever established), then a 570/572-byte plaintext login whose
  token field is `SHA-256(token)` at offset 281. An `IOCtrl` sequence of
  `0x9930`/`0x32a`/`0x1ff`/`0x9936`/`0x300` starts the stream; it is
  unacknowledged, so the client re-sends it if no video arrives within three
  seconds, and `0x2ff`/`0x301` stop the streams on exit. Media chunks use
  a short or long header selected by flag bit 3 and carry a 16-bit sequence
  number shared by audio and video, so a gap in it is only meaningful between
  the chunks of one frame. Video is HEVC, audio is G.711. Each frame ends with
  a 16-byte trailer holding the codec id, a key/delta flag the client checks
  against the chunk kind that delivered the frame, and a frame counter that
  wraps at 512 and is the only signal of a whole frame lost. The client strips
  the trailer, returns Annex-B video, and waits for the next keyframe after a
  gap.
* **RDT**: 20-byte header with wire magic `5a 97 c2 f1` on IOTC channel 1.
  Data is type `0x02` in both directions and is acknowledged with `0x46`;
  heartbeat `0x01` is acknowledged with `0x41`. `MAVLink` frames travel as RDT
  data. The robot accepts data sent as `0x46` at the transport level and then
  discards it without acknowledgement, so commands sent that way do nothing;
  the client counts acknowledgements and reports a command that gets none.

## Validation status

Every change is run against a real EBO SE before it is committed:
`cargo clippy --all-targets`, `cargo test`, then one `ebo stream` session that
drives `move` and `action` commands over stdin, with the video decoded by
`ffmpeg` and compared frame to frame to confirm the robot actually moved.

Verified on hardware:

* discovery by port scan -- 3-11 s with `robot_ip` set, ~7 s over 14 LAN
  neighbours without it. The robot was probed directly on port 32761 and never
  answered, so the classic TUTK port is not a fallback;
* plaintext AV login and the `0x32a`/`0x1ff`/`0x9936`/`0x300` start sequence
  with no `start_token`, i.e. without the `0x9930` message;
* HEVC decoded by `ffmpeg` with zero errors, and G.711 audio. The robot sends 30
  frames a second at both sizes, and almost all of them arrive. `ebo stats`
  counts the losses from the frame-info trailer and drops the affected frames
  rather than passing them on broken;
* the flow of acknowledgements: the robot stops sending video and executing
  commands until the chunks it sent are acknowledged. The client acknowledges
  them every 50 ms, whether or not they complete a frame. Stopping and
  restarting the video 12 times in two sessions brought the picture back within
  0.2 s each time;
* control: the robot acknowledges every RDT data packet it accepts, and echoes
  back every parameter write;
* parameters: a number and a switch are different types on the wire, and the robot
  stores a number sent as a switch as 1. The echo repeats the value sent, so
  only a read (`MAVLink` message 226) shows the stored one. `control-speed`
  reads back as written;
* night vision: the picture is monochrome with `night-on` (mean saturation 0.0)
  and in colour with `night-off` (9.8);
* motion: a 900 ms turn in place changes the camera view (11-20 dB PSNR
  between frames, against 36 dB while stationary);
* `action dock` from a position across the room: the robot searched for the
  station, approached it and parked in reverse. The charging flag turned on 15 s
  after the command, and the routine also completes once the client has
  disconnected;
* battery percent, charging flag and pack voltage (4.10 V at 90%);
* AV `IOCtrl` replies: the robot answers `0x990c` with a 28-byte stream-quality
  report and sends `0x0040` and `0x9937` unasked. The standard TUTK requests
  `0x322`, `0x325`, `0x344` and `0x330` draw no reply at all, so Wi-Fi status
  and device info are not available that way;
* stream statistics: a 20 s session reported 391 video frames, which is exactly
  what `ffprobe` counted in the captured file;
* `ebo snapshot`: an 848x480 keyframe written 4.4 s after the command, decoded
  to JPEG with the full luma range;
* stream quality: every level is set, echoed back and delivers video. `low`
  and `medium` are 848x480; `high` is the app's 1080p level (channel 1,
  4096 kbit/s) and does deliver 1920x1080. Measured over 14 s each:

  | Level | Encoder | Rate | Frames | Lost |
  |-------|---------|------|--------|------|
  | `medium` | H.265 | 785 kbit/s | 29.8 fps | 1 of 419 |
  | `high` | H.265 | 2109 kbit/s | 29.8 fps | 0 of 418 |
  | `medium` | H.264 | 1373 kbit/s | 26.3 fps | 1 of 370 |
  | `high` | H.264 | 3316 kbit/s | 22.9 fps | 43 of 365 |

  `auto` is accepted and currently behaves as a third 848x480
  policy at a lower bitrate, and no automatic switch has been observed;
* picture size: `ebo stats`, `ebo stream` and `ebo snapshot` read it from the
  keyframe's parameter set, and it agrees with `ffprobe` on both levels --
  `H265 848x480` at medium and `H265 1920x1080` at high. No `IOCtrl` reports
  it: the quality reply names a channel and a bitrate, and the resolution
  getters the SDK defines (`0x9966`, `0x0325`) go unanswered;
* the encoder selection: the robot encodes H.265 by default on every level
  (`ffprobe` reports `hevc`, and the frame-info trailer's codec id is 0x50).
  `ebo codec set h264` is answered `result 1`, `ebo codec get` reports it back
  across sessions, and the next stream arrives as H.264 -- 211 frames of
  `codec_name=h264` at 848x480 in 20 s, with `ebo stream` logging the codec the
  trailer carries. Setting H.265 again restores it;
* session release: the frame trailer counts the connected clients, and it reads 1
  in each of four back-to-back sessions. Without the close packet it reads 1,
  2, 3 and 4;
* discovery under repetition: six consecutive runs 15 s apart all found the
  robot, in 3-11 s;
* the Home Assistant component, in the 2026.12.3 container behind Docker's
  address translation: setup, battery, stills, HLS, WebRTC in Chromium at 30
  fps, turning, undocking, docking, settings, and recovery from a killed process
  and a silent robot.

Verified locally, without a robot:

* IOTC obfuscation against vectors from the public go2rtc implementation;
* IOTC discovery/session/data framing and the RDT hello/data/ack exchange
  against a mock robot (`tests/iotc_mock.rs`, `tests/rdt_mock.rs`);
* `MAVLink` motor/parameter/command frames against known reference frames, and
  battery and parameter replies against payloads captured from the robot;
* AV chunk-header parsing, frame-info validation, multi-chunk reassembly and
  keyframe resynchronization after a sequence gap;
* the picture size read out of H.265 and H.264 parameter sets captured from the
  robot, at both resolutions, against what `ffprobe` reports for the same
  streams;
* the `0x9930` wrapper, including its length boundary and expiry check.

Not verified:

* **credential discovery over UDP 9989 / TCP 9990.** The robot refuses TCP 9990
  while it is linked to an account, so this needs an unlinked robot in pairing
  mode. It fails fast and says so;
* the physical effect of the avoidance, fall-arrest, patrol and sleep
  parameters;
* how travel varies with `ebo speed set` between 1, where the robot does not
  move, and 50, where it does.

Run with `RUST_LOG=debug` for the messages this client does not decode, which
are logged with their payload, or `RUST_LOG=trace` for packet-level logs.

## Limitations

* **LAN only.** No TUTK master server, relay, NAT traversal, cloud account or
  remote access.
* One client at a time in practice: the robot accepts more, but they share its
  bandwidth.
* Audio is listen-only: there is no speaker output, so `ebo volume set` writes
  a volume nothing can be heard at. The robot echoes any parameter name back,
  including ones it does not have, so an echo is delivery and not proof.
  Probing names is not free either: after a batch of writes with invented names
  and values, the robot stopped answering discovery on every UDP port while
  still replying to ping, and needed a power cycle.
* No Wi-Fi signal or other link status. The control channel carries only the
  battery message, a 2-byte heartbeat that tracks the dock, and a 20-byte
  message whose known bits are charge-task and battery-empty flags. The TUTK
  `GETWIFI` request draws no reply, and the vendor app has no LAN path for it
  either -- its signal reading comes from a cloud response, which this client
  will not use.
* No obstacle telemetry, so "drive until something is in the way" cannot be
  built. The robot's own `control-auto_avoidance` setting is the only stopping
  mechanism, and its effect is unverified.
* Scheduled or autonomous patrol rounds are not implemented; only the patrol
  on/off parameter.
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
