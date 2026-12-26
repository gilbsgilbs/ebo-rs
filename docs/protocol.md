# The EBO SE protocol

Everything known about how the robot communicates on the local network, including
what `ebo` does not use. It comes from a real EBO SE on firmware v1.7.7 and from
the ROLA app 2.2.1.

Each item carries its evidence:

* **V**: verified on the robot.
* **A**: read in the app only. The layout is what the app sends or expects, and
  the effect has not been seen.

> [!WARNING]
> Send nothing whose meaning is unknown. A neighbouring command may unpair or
> reset the robot. After one session of writes to invented parameter names, the
> robot stopped answering on every port and needed a power cycle.

## Overview

| Layer | Carries | Transport |
|-------|---------|-----------|
| IOTC | Discovery, sessions, channels | UDP, on a port the robot picks at boot |
| AV, IOTC channel 0 | Video, audio, `IOCtrl` requests | IOTC data packets |
| RDT, IOTC channel 1 | `MAVLink` control and status | IOTC data packets |

## IOTC

Datagrams go through TUTK's fixed `Charlie is the designer of P2P!!` transform.
It is public obfuscation, not encryption. All integers are little-endian.

| Command | Direction | Meaning | |
|---------|-----------|---------|---|
| `0x0601`, `0x0602` | client, robot | Discovery and its reply | V |
| `0x0401`, `0x0402`, `0x0404` | both | Session request, accept, ready | V |
| `0x0407`, `0x0408` | client, robot | Data | V |
| `0x0427`, `0x0428` | client, robot | Keepalive, echoing 8 bytes | V |
| `0x0417` | client | Close the session | V |

* The robot never answers TUTK's classic port 32761. It picks a port
  between 32768 and 60999, Linux's default range, at every boot. Discovery
  requests sent to that port find it.
* Header byte 15 selects DTLS (`1`) or plaintext (`0`). The EBO SE uses `0`.
* A close is a 24-byte packet: the keepalive header with command `0x0417` and the
  session id as body. The TUTK library sends it three times. A session that is not
  closed is served for about a minute more.

## AV

A login is two packets, `0x0000` with 570 bytes and `0x2000` with 572. Both carry
a random id at offset 20, the identity at 24 and `SHA-256(token)` at 281. The
robot answers with 60 bytes that start with `0x2100` and repeat the id, then hold 0,
or 3 if it refuses the login. The start sequence is then `0x32a`, `0x1ff`, `0x9936`,
`0x300`, preceded by `0x9930` on firmware that requires it.

### Media chunks

A chunk starts with `0x0c`. Bit 0 of the next byte marks the last chunk of a
frame, bit 2 a repeated chunk, and bit 3 selects a header of 24 bytes instead of
16. The media header follows:

| Offset | Size | Field |
|--------|------|-------|
| 0 | 1 | Kind: `0x03` audio, `0x05` keyframe, `0x07` delta frame. A resent chunk has the next even number |
| 2 | 2 | Sequence, shared by audio and video |
| 4 | 2 | Chunks in the frame |
| 6 | 2 | Index, or on the last chunk the size of the frame trailer, 16 |
| 20 | | Data |

Before that header, byte 11 holds 20, the size of a parity group, and byte 10 the
packet's index in it. The packet of index 20 has kind `0x0c` and 1044 bytes: a
Reed-Solomon parity of the 20 others, media headers included, over GF(256) with the
polynomial `0x11d`. `ebo` ignores it, because resent chunks arrive sooner.

### Frame trailer

Each frame ends with 16 bytes, and otherwise starts with an Annex-B start code:

| Offset | Size | Field | |
|--------|------|-------|---|
| 0 | 2 | Codec: `0x4e` H.264, `0x50` H.265, `0x8a` G.711 A-law | V |
| 2 | 1 | 1 for a keyframe | V |
| 3 | 1 | Camera index, always 0 | V |
| 4 | 1 | Open sessions | V |
| 6 | 2 | `01 00` at 848x480, `00 01` at 1920x1080 | V |
| 8 | 4 | Frame number, wraps at 512 and keeps counting while video is stopped | V |
| 12 | 4 | Milliseconds | V |

### Acknowledgements

The client acknowledges chunks with a `0x09` packet:

| Offset | Size | Field |
|--------|------|-------|
| 8 | 2 | Last sequence before the first missing chunk |
| 10 | 2 | Highest sequence received |
| 12 | 2 | Last `IOCtrl` executed, which matters in the robot's packets |
| 14 | 2 | Number of missing chunks |
| 22 | 2 each | The missing chunks, counted from offset 8 |

The robot resends a missing chunk once a later one is acknowledged. It paces its
video by the acknowledgements, and stops sending video **and executing `IOCtrl`
requests** without them, so acknowledge every chunk at once.

### Probes

Bit 3 of byte 1 marks a packet as a probe, with a timestamp at offset 8. The client
answers with 20 bytes: `0b 00 0d 00`, then the timestamp at offset 8, the packets sent
and received since the last probe at 10 and 12, and the loss in percent at 14. The
packet number is at offset 4 of every packet. The robot measures the round trip this
way and waits that long before it resends, so a wrong answer delays everything.

### `IOCtrl` requests

`ebo ioctl <type> [payload]` sends one, with eight zero bytes by default, and
prints the reply. A reply has the request's type plus one.

| Type | Meaning | |
|------|---------|---|
| `0x01ff`, `0x02ff` | Start, stop video. The session stays open, and the camera stays on until no session has been open for about a second | V |
| `0x0300`, `0x0301` | Start, stop the microphone | V |
| `0x9930` | Authorization with a token from Enabot's server | A |
| `0x9936` | Part of the start sequence, answered with `0x9937` | V |
| `0x990a`, `0x990c` | Set, get the quality. `[channel, bitrate, 1]` as `i32`: auto 0, 0, high 1, 4096, medium 3, 1500, low 3, 768 | V |
| `0x9906`, `0x9908` | The same for older firmware | get V |
| `0x9960`, `0x9962` | Set, get the encoder. `[type, 0, 0]` as `i32`: 0 H.264, 1 H.265 | V |
| `0x9901` | Take a photo, stored on the robot | A |
| `0x9902`, `0x9903` | Start, stop a recording, stored on the robot | A |
| `0x0350`, `0x0351` | Start, stop the speaker, see below | V |
| `0x9910`, `0x9911` | Start, stop the tracking mode | A |
| `0x9918`, `0x9919` | Open, close the channel that reports the tracking | A |
| `0x9928` | Choose the target of the tracking mode | A |
| `0x9950`, `0x9952` | Open, close the channel that lists the stored files | A |

The robot sends `0x0040` unasked. It never answers `0x0322`, `0x0325`, `0x0330`
and `0x0344`, which are TUTK's standard stream, device and Wi-Fi queries.

The payload of the tracking requests is `3 i32, 1 u8` and three zero bytes. The EBO Air has
its own: `0x9920` or `0x9924` start, `0x9926` stops, `0x9922` closes the channel.

### Speaker (V)

The roles are reversed: the client is the AV **server**, on IOTC channel 2.

1. The client sends `0x0350` with the channel as `u64`.
2. The robot sends a DTLS `ClientHello`, a record that starts with `0x16`. The
   client answers with the text `recv dtls data!`, as the robot does on channel 0,
   and the robot continues without encryption.
3. The robot logs in with the same two packets, and repeats them until the client
   answers `0x2000` as the robot would.
4. The client sends sound as media chunks, one frame each: 640 bytes of G.711 A-law
   at 8 kHz, then the trailer `8a 00 0e 00`, eight zero bytes and the time in
   milliseconds.
5. The client sends `0x0351`.

The robot acknowledges the sound with `0x09` packets on channel 2. It removes what
it plays from its microphone.

## RDT

A 20-byte header with the magic `5a 97 c2 f1`, on IOTC channel 1.

| Type | Meaning |
|------|---------|
| `0x01`, `0x41` | Hello and its acknowledgement. Byte 17 is the sender's instance id |
| `0x02`, `0x46` | Data and its acknowledgement, up to that sequence number |
| `0x45` | Acknowledgement after a gap |

Data must carry the **receiver's** instance id in byte 17. The robot announces its
id in its hello, and silently discards data without it. It also discards data sent
as type `0x46`.

The robot executes data in order. After a lost packet it executes nothing until that packet
arrives, and answers with `0x45`: the header has the last sequence number before the gap,
and the payload the number of ranges received after it as `u32` at 4, then the first and the
last number of each as `u64`.

## MAVLink

Version 1 framing with sequence, system and component ids at 0. The dialect is
Enabot's own, with 141 messages. These concern the EBO SE:

| Id | Name | CRC extra | Payload | |
|----|------|-----------|---------|---|
| 14 | Change Wi-Fi | 140 | One zero byte | V |
| 15 | System information | 91 | See below | V |
| 16, 17 | Credentials request and report, over TCP 9990 | 37, - | | A |
| 153 | List schedules | 250 | `type u8` | V |
| 154 | Schedule | 88 | See below | V |
| 155 | Set a schedule | 84 | See below | V |
| 156, 157 | Schedule command and its result | 208, 195 | `id i32, type u8, request u8` | V |
| 200 | Command | 196 | `command u16, 255, 1` | V |
| 201 | Result of a command | | `command u16, 255, component u8, result u8` | A |
| 202 | Drive | 211 | `0 f32, -forward f32, turn f32, 0 f32, 0 u8`, repeated while moving | V |
| 203 | Status | | `bits u32, ...`: bit 4 battery empty. Bit 3 means returning to the dock in the app, but it also changes while the robot stands on a table or drives, so its meaning is not known | A |
| 207 | Battery | | `volts f32, ..., percent u8` at 16, `charging u8` at 17 | V |
| 217 | Progress of a firmware update | | | A |
| 222 | Heartbeat | | `u16`: `0x0400` on the dock, `0x0008` standing still | V |
| 226 | Read a parameter | 100 | `-1 i16, 255, 3, name [32]`, answered with 228 | V |
| 228 | Parameter value | | `value f32, count u16, index u16, name [32], type u8` | V |
| 229 | Write a parameter | 208 | `value f32, 255, 3, name [32], type u8`, answered with 228 | V |
| 240 | Motor temperatures | | `right f32, left f32`, then for each an overheating flag `u8` | A |

The app calls the three numbers after the volts in message 207 measured current, estimated
voltage and charge voltage. The last two read about 1848 and 299 on the robot, so their
units are not known.

Older robots use one message per setting instead of parameters: 25 volume, 27
eyes, 39 obstacle avoidance and 205 speed, each with one byte (A).

### Commands

Message 200 carries a number:

| Command | Meaning | In `ebo` | |
|---------|---------|----------|---|
| 40154 | Go to the dock | `action dock` | V |
| 40109 | Send the system information, message 15 | | V |
| 40129 | Shake, to get free when stuck. Ignored on the dock | `action shake` | V |
| 40116 | Rush forward. Ignored on the dock | `action rush` | V |
| 40115 | Rotate | | A |
| 40164 to 40168 | Tricks: happy circle, run, excited, shake, monster | | A |
| 40104 | Go and charge, after a low battery warning | | A |
| 40113, 40114 | Laser on, off, on robots that have the module | | A |
| 40156 | Report the state of the SD card, as parameters in message 231 | | V |

The app sends these too, and their effect on the robot is not known, so do not send them:

| Command | When the app sends it (A) |
|---------|---------------------------|
| 40130, 40131 | Automatic cat teasing off, on, on robots with the laser |
| 40150 | On the page that checks the health of the robot |
| 40155 | Every 3 seconds during live video, from camera firmware v1.6.9 on |
| 40157 | Before it lists the stored files |
| 40162 | Every 2 seconds during live video, and on the page of the cat collar |
| 40112 | Every second during live video, but not to an EBO SE |

40120 is not a command. The app uses the number internally for messages 226 and 229.

### Parameters

A parameter is named `group-key`. A **number** has type 6 and a **switch** type 11.
The robot stores a number sent as a switch as 1. The reply to a write repeats the
value sent, even for a name that does not exist, so only a read shows what is
stored.

| Parameter | Type | Values | In `ebo` | |
|-----------|------|--------|----------|---|
| `control-speed` | number | 0 to 100, scales every movement | `speed set` | V |
| `video-night_vision` | number | 0 auto, 1 day, 2 night. Auto takes about 5 seconds to react | `action night-auto`, `night-on`, `night-off` | V |
| `display-enable` | switch | The animated eyes or heart on its face | `action eyes-on`, `eyes-off` | V |
| `control-auto_avoidance` | switch | Stops a few centimetres in front of an obstacle | `action avoid-on`, `avoid-off` | V |
| `control-fallarrest` | switch | Fall arrest of the EBO Air. The EBO SE stores it, and drives off a table all the same | `action fall-on`, `fall-off` | V |
| `security_patrol-enable` | switch | Allow patrols, starts nothing by itself | | V |
| `power-sleep` | switch | Sleep, see below | `action sleep`, `wake` | V |
| `audio-call_volume` | number | 0 to 100, how loud the client's sound plays | `volume set` | V |
| `audio-volume` | number | 0 to 100, how loud the robot's own sounds are | | V |
| `camera-sleep` | switch | Camera off in the app. The EBO SE stores it, and the camera stays on | | V |
| `recharge-mode` | switch | Return to the dock by itself | | A |
| `drive-mode` | number | | | A |
| `movement_record-switch` | switch | Record on movement | | A |
| `security_fixed-enable`, `-notify` | switch | Watch a fixed area, notify | | A |
| `security_fixed-sensitivity`, `-notify_interval`, `-range_point1_x`, `_y`, `-range_point2_x`, `_y` | number | The watched area | | A |
| `wifi_roam-enable` | switch | Roam between access points | | A |
| `video_encryption-enable` | switch | | | A |
| `bullet_screen-enable` | switch | | | A |
| `time-timezone`, `system-language`, `system-region_codes` | number | | | A |

Asleep, the robot switches its camera off and sends no video, sound or battery reports. It
still accepts connections, but the only command it has been seen to follow is waking up,
which takes effect at once. Its face stays on (V).

### System information (V)

213 bytes of NUL-terminated text, sent in reply to command 40109:

| Offset | Size | Field |
|--------|------|-------|
| 0 | 16 | Model, `ebo catpal se` |
| 16 | 25 | Serial number |
| 41 | 32 | Bluetooth firmware |
| 73 | 32 | Camera firmware |
| 105 | 32 | Motor controller firmware |
| 137 | 10 | Hardware version |
| 147 | 32 | Wi-Fi network |
| 179 | 18 | MAC address |
| 197 | 16 | IPv4 address |

### Schedules

The robot stores patrols (type 2) and skills (type 5). Setting one takes, in order:
`id i32`, six parameters as `i32`, then as `u8` the type, enabled, a bit mask of
weekdays, the start hour and minute, and the end hour and minute. A listed schedule
has the count and its index between the type and enabled. A new schedule has id 0,
and no weekday makes it run once. Request 1 of message 156 deletes one. The app
leaves the six parameters at 0 for a patrol, which it makes three minutes long.

A patrol starts in the minute of its start time, a few seconds after it is stored if that
is the current minute (V). It ends at the first minute that equals that of its end time,
whatever the hour, so it lasts 59 minutes at most (V). The robot then drives to its dock
and keeps the schedule with enabled 0, without saying so. Deleting the schedule stops
the patrol where it is.

The robot has no battery for its clock, which starts in 1970 when it is switched on. It
asks a time server every hour, and does not patrol before it gets an answer (V).
Messages 0 and 1, which carry the time, only come back unchanged.

## Sending a message `ebo` has no command for

`ebo raw-mavlink <hex>` sends one frame, and fails if the robot does not
acknowledge it. In `ebo stream`, `raw <hex>` does the same within the session, and
`RUST_LOG=ebo_rs=debug` prints the replies that `ebo` does not decode.

This builds a frame:

```python
import struct


def frame(message_id, payload, crc_extra):
    header = bytes([len(payload), 0, 0, 0, message_id])
    crc = 0xFFFF
    for byte in header + payload + bytes([crc_extra]):
        t = (byte ^ crc) & 0xFF
        t = (t ^ t << 4) & 0xFF
        crc = (crc >> 8) ^ (t << 8) ^ (t << 3) ^ (t >> 4)
    return (b"\xfe" + header + payload + struct.pack("<H", crc)).hex()


# Ask for the system information
print(frame(200, struct.pack("<HBB", 40109, 255, 1), 196))
# Read a parameter
print(frame(226, struct.pack("<hBB32s", -1, 255, 3, b"control-speed"), 100))
# Set night vision to automatic: a number, so type 6
print(frame(229, struct.pack("<fBB32sB", 0, 255, 3, b"video-night_vision", 6), 208))
```

```bash
{ sleep 10; echo "raw fe04000000c8ad9cff0178ba"; sleep 3; echo quit; } |
  RUST_LOG=ebo_rs=debug ebo stream --quiet >/dev/null
```

## Pairing and Wi-Fi

The robot scans QR codes of the form `s=<ssid>&p=<password>&m=<mode>`, with both
values in Base64:

| Mode | Used for | |
|------|----------|---|
| `m=1` | A paired robot changes network, after message 14 | V |
| `m=2&k=<key>&r=<region>` | Pairing an EBO SE. The key comes from Enabot's server, the region is `INT` or `CN` in Base64 | V |
| `m=0` | Pairing an EBO S or an EBO Pro. The robot then announces itself on UDP 9989 and hands out its credentials on TCP 9990 | A |

## What the robot contacts

The robot uses `8.8.8.8` and `223.5.5.5` when DHCP gives it no DNS server. It works
with all of these unreachable (V):

| Name | |
|------|---|
| `ebo.enabotserverintl.com` | Enabot's server, tried in four rounds before the local service starts |
| `*.iotcplatform.com` | TUTK's servers, for remote access |
| `www.linux.org`, `www.freebsd.org`, `ntp.neu.edu.cn` | Probably connectivity checks, every half hour |
| `119.28.206.193` | Time, every hour. The address is fixed, so it needs no DNS server |
| `*.pool.ntp.org`, `time.google.com`, `time.cloudflare.com`, `time.asia.apple.com`, `ntp1.aliyun.com` | Time, when the fixed address does not answer |

## Dead ends

* **Wi-Fi signal**: message 125 exists in the dialect, but only for factory tests,
  and the app shows no signal for this model.
* **Obstacle detection**: no message reports an obstacle on this model.
* **Remote access** goes through TUTK's servers, and is out of scope.
