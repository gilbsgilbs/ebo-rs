# User guide

`ebo` controls an Enabot EBO SE over the local network. It needs the robot's
credentials once, and no app, account or internet access afterwards.

## Install

Download `ebo-x86_64` or `ebo-aarch64`, the one for ARM64, from the
[latest release](https://github.com/gilbsgilbs/ebo-rs/releases/latest). Both run on any
Linux:

```bash
install -m 755 ebo-x86_64 ~/.local/bin/ebo
```

Or build it from source:

```bash
cargo build --release
# binary: target/release/ebo
```

Rust 1.89 or newer. No system libraries are required. `ebo snapshot --jpeg`
needs `ffmpeg`.

## Set up a new robot

**This is the one step that needs the vendor.** The robot only accepts a pairing key
from Enabot's server, so pairing needs an Enabot account, and a Wi-Fi network with
internet access. Install [uv](https://docs.astral.sh/uv/), then:

1. Hold the reset button of the robot for five seconds. It restarts with all its lights
   on. A reset makes its previous credentials invalid.
2. From the root of the repository, run the script and answer its questions:

   ```bash
   uv run pairing/ebo_pair.py
   ```

3. Hold the QR code about 15 cm from the camera, until the script says that the robot is
   paired.
4. Save the configuration that the script prints as `ebo.toml`. It contains the
   credentials of the robot, so keep it private.
5. To move the robot to another network, for example one without internet access,
   [change its Wi-Fi network](#change-the-wi-fi-network).

The script is verified with the international region, `INT`. The Chinese one, `CN`, is
untested.

### Read the credentials of a paired robot

The ROLA app hands three values to its TUTK libraries every time it connects:

| Setting | Where the app passes it |
|---------|-------------------------|
| `uid` | The first argument of `IOTC_Connect_ByUIDEx`, 20 characters |
| `identity` | The account in the configuration of `avClientStartEx`, a UUID |
| `token` | The password in the same configuration |

They can be read with [Frida](https://frida.re) on a rooted phone, while the app
opens the robot's live view. They survive a reboot and a change of Wi-Fi network.

`ebo discover` asks the robot for the same values over the local network. The app
only uses that service for the EBO S and the EBO Pro. An EBO SE refuses the
connection, even after a reset.

```bash
ebo discover --user-id 350956 --save ebo.toml
```

`--user-id` is the numeric id of the Enabot account. The generated file is
readable by its owner only, and `--save` needs `--force` to replace an existing
one.

## Configure

```bash
cp ebo.toml.example ebo.toml
$EDITOR ebo.toml
```

`ebo.toml` in the current directory is loaded automatically, and `--config PATH`
selects another file. It is the only source of settings, overridden only by the
command-line flags that expose a value.

| Setting | Effect when missing or wrong |
|---------|------------------------------|
| `uid`, `token`, `identity` | Required. Missing values cause a startup error; nothing works. |
| `auth_key` | Uses the built-in static string from the ROLA app; no feature is lost. A wrong override prevents discovery and session setup. |
| `robot_ip` | Every LAN neighbour is searched instead. Required from another subnet. |
| `robot_port` | The port is found by scanning. Pinning it is discouraged: the EBO picks a new port on every boot, so the value goes stale and the client then reports it rather than searching. |
| `start_token` | The `0x9930` message is skipped. Recommended; on firmware requiring that message, video/audio may not start while status and control work. |
| `user_id` | `ebo discover` requires it, via this setting or `--user-id`. |
| `speed` | `ebo move` drives at full amplitude unless `--speed` is given. |

### Optional `0x9930` authorization

Some firmware requires an authorization message with a token from Enabot's
server, set as `start_token`. **It expires**, and there is no local way to
refresh it. The firmware validated here streams without it, so leave it unset
unless video does not start.

## Change the Wi-Fi network

A paired robot joins another network by reading a QR code with its camera. It
keeps its credentials, and only its address changes. Do this next to the robot,
while it is still on its current network.

```bash
ebo wifi "My network" --png code.png
```

1. Type the Wi-Fi password. It is not shown.
2. Send `code.png` to a phone and open it full screen. The file contains the
   password, so delete both copies afterwards. Without `--png`, the terminal
   shows the code.
3. Press Enter. The robot leaves its network and starts scanning: its Wi-Fi
   indicator and its heart light are both on.
4. Hold the code about 15 cm from the camera until the robot reacts.
5. Run `ebo status` from a machine that reaches the new network. On the same subnet,
   remove `robot_ip` from `ebo.toml`, and `ebo` finds the robot. From another subnet, set
   `robot_ip` to the new address, which the DHCP server of that network lists. A
   reservation there keeps the address from changing.

According to the app, the EBO SE supports 2.4 GHz and 5 GHz. If the robot joins
neither network, [pair it again](#set-up-a-new-robot).

### A network without internet access

The robot works without internet access. When it starts, it first tries to reach
Enabot's server in four rounds of DNS lookups, and only then opens the local
service that `ebo` uses. A firewall that drops the lookups makes this last about
four minutes. One that rejects them makes it last seconds.

`ebo` needs one open path, from its host to the robot over UDP on every port,
since the robot picks its port at boot. Replies come back on the same flow, so
the robot needs no permission to open connections, and address translation in
between works. `ebo` only searches its own subnet, so `robot_ip` is required
from another one.

## Usage

```bash
# Connection + battery check
ebo status

# Drive
ebo move forward --speed 0.5 --duration-ms 600
ebo speed set 60                     # the robot's stored level, 0 to 100
ebo volume set 40                    # how loud `ebo play` is, 0 to 100
ebo play hello.alaw                  # play a sound file on the robot, see below
ebo move left
ebo move stop

# Actions (ebo action --help lists them all)
ebo action dock
ebo action undock
ebo action shake                     # get free when stuck, off the dock only
ebo action rush                      # dash forward, off the dock only
ebo action eyes-on
ebo action night-auto                # infrared light when it is dark
ebo action patrol-on                 # drive around the room, for an hour at most
ebo action patrol-off                # end it and go to the dock
ebo action sleep

# Raw MAVLink (hex) over RDT, see protocol.md
ebo raw-mavlink fe04000000c8ad9cff0178ba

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
video on|off                           # start or stop the camera
set <parameter> <0-100>                # control-speed, audio-call_volume or audio-volume
read <parameter>                       # log a stored setting, see protocol.md
quality auto|high|medium|low           # auto lowers it while the video arrives late
codec h264|h265                        # the robot keeps the choice
raw <hex>                              # a MAVLink frame, for probing
stop
quit
```

Out-of-range speeds and unknown action names are rejected with the list of
valid values rather than silently clamped. `ebo status` exits non-zero if the
robot connects but reports no status, and a command the robot never
acknowledges is an error rather than a silent no-op.

The robot serves two clients at once, each with the full frame rate. `ebo` closes
its session on exit. A client that is killed leaves its session open, and the robot
keeps serving it for about a minute.

The robot picks a new UDP port at every boot. `ebo` remembers the last one in the
user's cache directory, so connecting takes two to four seconds. After a reboot of
the robot it searches for the port, which takes up to 45 seconds. The search is
slow on purpose, because a fast one cuts off the other devices of a small access
point. Without `robot_ip`, it searches every live host of the local subnet.

Pipe the raw stream to any HEVC-aware consumer:

```bash
ebo stream --quiet | ffmpeg -f hevc -i - -c copy -f rtsp rtsp://127.0.0.1:8554/ebo
```

The sound is discarded unless `--audio-out FILE` is given, which writes
headerless G.711 A-law, 8 kHz mono, with silence where the robot sent none:

```bash
ffplay -f alaw -ar 8000 sound.alaw
```

`ebo play` and `--audio-in` play the same format on the robot's speaker:

```bash
ffmpeg -i hello.mp3 -f alaw -ar 8000 -ac 1 hello.alaw
```

`--audio-in` plays live sound from a pipe, and skips what is more than 0.4 seconds late.
Play files with `ebo play`.

## Limitations

* **LAN only.** No relay, NAT traversal, cloud account or remote access.
* No Wi-Fi signal, and no obstacle telemetry, so "drive until something is in the
  way" cannot be built. The robot's own `control-auto_avoidance` setting is the
  only stopping mechanism: `ebo action avoid-on`.
* **Nothing stops the robot at stairs or at the edge of a table.** `ebo action fall-on` only
  stores the setting of another model, the EBO Air.
* Patrols start now or not at all. Planned ones exist in the protocol but not in this
  client. The robot needs the right time to patrol, and gets it from a time server.

[protocol.md](protocol.md) lists what the robot understands beyond this client,
and how to send it.
