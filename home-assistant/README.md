# Home Assistant

The `ebo_rs` integration, in `custom_components` at the root of the repository, adds the
robot to Home Assistant: live video with sound, a joystick and a talk button, its battery,
its settings, and actions for automations. It runs `ebo stream` as a child process and
talks to it over stdin, stdout and stderr. The `ebo` executable reaches Home Assistant as
a Python wheel, which Home Assistant installs because `manifest.json` names it.

Tested with the Home Assistant 2026.12.3 container on x86-64, with `/config` as
the configuration directory.

## Install

1. From the root of the repository, build the wheel into the component. The
   container is there because Home Assistant's image is Alpine, whose C library is
   musl:

   ```bash
   docker run --rm -v "$PWD":/src -w /src rust:alpine sh -c \
     'apk add -q musl-dev maturin &&
      maturin build --release --locked --compatibility musllinux_1_2 \
        --target-dir /tmp/target --out custom_components/ebo_rs'
   ```

2. Select H.264, which every browser plays. The robot remembers it:

   ```bash
   ebo codec set h264
   ```

3. Copy the `custom_components/ebo_rs` folder of the repository to
   `/config/custom_components/ebo_rs`, and `ebo.toml` to `/config/ebo.toml`. The
   [user guide](../docs/user-guide.md) explains how to get that file. Set
   `robot_ip` in it to the address Home Assistant reaches the robot at.

4. Restart Home Assistant, then add **Enabot EBO SE** under *Settings > Devices
   & services*. The form asks for the path of `ebo.toml`.

To update, build the wheel again, copy the folder again and restart.

On another architecture, change the wheel's name in `manifest.json` to the one
the build prints. If `/config` is not the configuration directory, change the
path there too.

## Entities

If you give the robot an area while adding it, Home Assistant puts the area in
front of these names, as in `camera.living_room_ebo`. Adapt the examples below.

| Entity | What it does |
|--------|--------------|
| `camera.ebo` | Video with sound, and still images |
| `sensor.ebo_battery` | Battery percentage |
| `binary_sensor.ebo_charging` | On while the robot charges, and so while it is docked |
| `button.ebo_dock`, `button.ebo_undock` | Send the robot to its dock, or push it off |
| `button.ebo_forward`, `_backward`, `_left`, `_right` | One short movement |
| `button.ebo_stop` | Stop at once |
| `button.ebo_shake`, `button.ebo_rush_forward` | Get a stuck robot free. It ignores them on its dock |
| `switch.ebo_patrol` | Drives around the room by itself, see [Patrol](#patrol) |
| `button.ebo_photo` | Saves a photo |
| `switch.ebo_record` | Records while it is on, for an hour at most |
| `select.ebo_night_vision` | Infrared light. *Auto* turns it on in the dark |
| `select.ebo_video_quality` | See [Video quality](#video-quality) |
| `number.ebo_speed` | How fast the robot moves, from 0 to 100% |
| `number.ebo_call_volume` | How loud the robot plays your voice |
| `number.ebo_sounds_volume` | How loud its own sounds are |
| `switch.ebo_eyes`, `switch.ebo_obstacle_avoidance`, `switch.ebo_fall_protection` | The robot's settings |

The settings are read from the robot each time the component connects. A change
made with another client in the meantime shows after the next connection.
[protocol.md](../docs/protocol.md) says which settings have an observed effect.

## Control

### The card

The integration comes with a dashboard card: the live video with a joystick over it,
and buttons for sound, fullscreen, docking, photos and recordings. Add the **EBO** card
from the card picker, or in YAML:

```yaml
type: custom:ebo-rs-card
entity: camera.ebo
```

Drag the knob to drive. The distance from the centre sets the speed. With the
joystick focused, the arrow keys work too. The robot stops when the knob is
released, and by itself after 0.4 seconds if the browser goes silent.

The picture does not wait for the sound, so the sound can be up to half a second
behind it. Other cards keep both together, at the expense of a later picture.

Both sound buttons are crossed out while they are off. The loudspeaker button turns the
robot's sound on and off in this browser. The microphone button plays your voice on
the robot until you press it again. Browsers only offer the microphone to pages
served over HTTPS, so the button is missing otherwise.

The fullscreen button is missing on iPhones, which only allow fullscreen for videos.
Place the card in a sections or panel view: a masonry view moves its cards when the
screen turns, which ends fullscreen.

The house button docks the robot, or undocks it while it charges. The arrows in the
corner move the joystick to the other side, for the left hand. Each browser remembers
its own side.

After installing or updating, reload every open page, and close the companion app
completely. Restarting Home Assistant does not reload them. Until then they keep the
previous card, or show *Configuration error* in its place.

### The `ebo_rs.move` action

| Field | Range | Default |
|-------|-------|---------|
| `forward` | -1 (back) to 1 (forward) | 0 |
| `turn` | -1 (left) to 1 (right) | 0 |
| `duration` | 50 to 5000 ms | 400 |

```yaml
action: ebo_rs.move
target:
  entity_id: camera.ebo
data:
  forward: 0.5
  turn: 0.2
  duration: 1000
```

The robot scales every movement by its speed setting. If it takes commands without
moving, raise `number.ebo_speed`.

A new movement replaces the one in progress. The robot acknowledges a command
when it accepts it, not when it completes it. Any movement cancels the docking
routine, `button.ebo_stop` included.

### Patrol

`switch.ebo_patrol` makes the robot leave its dock within seconds and drive around the
room. Switched off, it goes back to its dock. It does so by itself after an hour.

The robot plans patrols by the clock, forgets the time when it loses power, and gets it
from a time server on the internet every hour. If the switch turns on but the robot
stays on its dock, it does not have the time: on a network without internet access,
answer its requests to UDP port 123 with a time server of your own.

### Photos and recordings

`button.ebo_photo` and `switch.ebo_record` save to `ebo/` in the first media directory,
`/media` by default. Recordings have sound. Changing the picture size during a
recording, which the *High* quality does, spoils the rest of it.

Both appear under *Media* in the sidebar. `/media` is a directory inside the
container, so mount a volume there, or updating the container deletes them. Do not
save to `/config/www`, which Home Assistant serves without a login.

### In an automation

`button.ebo_dock` returns at once and docking takes from 15 seconds to two
minutes, so wait for the charging sensor:

```yaml
alias: Dock the robot at night
triggers:
  - trigger: time
    at: "22:00:00"
conditions:
  - condition: state
    entity_id: binary_sensor.ebo_charging
    state: "off"
actions:
  - action: button.press
    target:
      entity_id: button.ebo_dock
  - wait_for_trigger:
      - trigger: state
        entity_id: binary_sensor.ebo_charging
        to: "on"
    timeout: "00:02:00"
    continue_on_timeout: false
```

## Live video

Home Assistant plays the camera over HLS out of the box, a few seconds behind.
Driving by sight needs WebRTC, and that needs a go2rtc the browser can reach.
The one that Home Assistant starts in its container only advertises addresses that
browsers outside the host cannot use.

Start it yourself in the same container, with the host's LAN address, here
`192.168.1.10`. Save this as an executable `go2rtc.sh`:

```sh
#!/bin/sh
exec go2rtc -config /config/go2rtc.yaml -config "{
  api: {listen: '127.0.0.1:1984'},
  rtsp: {listen: '127.0.0.1:8554'},
  webrtc: {listen: ':18555', candidates: ['192.168.1.10:18555']}
}"
```

The container runs it as a service, and publishes its WebRTC port:

```yaml
services:
  homeassistant:
    ports:
      - 18555:18555
      - 18555:18555/udp
    volumes:
      - ./go2rtc.sh:/etc/services.d/go2rtc/run:ro
```

Then tell Home Assistant to use it, in `configuration.yaml`:

```yaml
go2rtc:
  url: http://127.0.0.1:1984
```

It has to run in this container. The component serves its video on `127.0.0.1` only, and
Home Assistant does not look for go2rtc again if it was missing at startup. go2rtc
saves its streams to `/config/go2rtc.yaml`, so that file must stay writable. Outside the
LAN, the player falls back to HLS.

### Video quality

Driving needs six times the bandwidth of a still picture, so a slow connection shows
as a delay while the robot moves. *Auto* starts at *Medium*. When the video falls
behind it changes to *Low*, which has the same picture size and half the bandwidth,
and returns to *Medium* after five minutes without delay. *High* is
1080p, and was up to 1.5 seconds late while driving even on a good connection.

| Quality | Picture | Bandwidth while driving |
|---------|---------|-------------------------|
| High | 1920x1080 | 4.5 Mbit/s |
| Medium | 848x480 | 1.3 Mbit/s |
| Low | 848x480 | 0.65 Mbit/s |

## Session and privacy

The component keeps one session open, so the battery stays current and commands
run at once. The camera and the microphone are only on while someone watches, even
with the sound of the page off, and stop 15 seconds after the last viewer leaves.

The robot accepts `ebo` or the ROLA app as a second client at the same time.

If the robot disappears, its entities become unavailable and the component keeps
trying to reconnect. After a reboot of the robot, this can take a minute.

## Troubleshooting

Log what `ebo` prints and what the component sends:

```yaml
logger:
  logs:
    custom_components.ebo_rs: debug
```

`ebo` is also available inside the container, with the same configuration:

```bash
docker compose exec homeassistant ebo --config /config/ebo.toml status
```
