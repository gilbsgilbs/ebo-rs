//! The small `MAVLink` dialect used by the EBO.
//!
//! The robot speaks ordinary `MAVLink` v1 framing on both channels it uses: RDT
//! for control and status, and TCP 9990 for credential discovery. Only the
//! messages needed for driving, status and discovery are implemented here; the
//! CRC extras match the ROLA app.

/// Message ids used by the EBO's dialect.
pub const MSG_CHANGE_WIFI: u8 = 14;
pub const MSG_UID_REQUEST: u8 = 16;
pub const MSG_UID_REPORT: u32 = 17;
pub const MSG_TASK_LIST: u8 = 153;
/// One stored task, sent for a list and after a change.
pub const MSG_TASK: u32 = 154;
pub const MSG_TASK_SET: u8 = 155;
pub const MSG_TASK_COMMAND: u8 = 156;
pub const MSG_COMMAND: u8 = 200;
pub const MSG_MOTOR: u8 = 202;
pub const MSG_BATTERY_STATUS: u32 = 207;
pub const MSG_PARAM_READ: u8 = 226;
pub const MSG_PARAM_SET: u8 = 229;
/// The robot's reply to a `MSG_PARAM_READ` with the stored value, and to a
/// `MSG_PARAM_SET` with the value it was sent.
pub const MSG_PARAM_VALUE: u32 = 228;

/// CRC extras, one per message, as defined by the dialect.
const CRC_CHANGE_WIFI: u8 = 140;
const CRC_UID_REQUEST: u8 = 37;
const CRC_TASK_LIST: u8 = 250;
const CRC_TASK_SET: u8 = 84;
const CRC_TASK_COMMAND: u8 = 208;
const CRC_COMMAND: u8 = 196;
const CRC_MOTOR: u8 = 211;
const CRC_PARAM_READ: u8 = 100;
const CRC_PARAM_SET: u8 = 208;

/// Trailing CRC length, common to v1 and v2.
const CRC_LEN: usize = 2;
/// `MAVLink` v1 start byte and header length.
const V1_MAGIC: u8 = 0xfe;
const V1_HEADER_LEN: usize = 6;
/// `MAVLink` v2 start byte and header length.
const V2_MAGIC: u8 = 0xfd;
const V2_HEADER_LEN: usize = 10;

/// `MAVLink` v1 framing.
pub(crate) fn frame(msgid: u8, payload: &[u8], crc_extra: u8) -> Vec<u8> {
    let len = u8::try_from(payload.len()).expect("MAVLink payload fits in u8");
    let header = [len, 0, 0, 0, msgid]; // len, seq, sysid, compid, msgid
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(V1_MAGIC);
    out.extend_from_slice(&header);
    out.extend_from_slice(payload);
    let crc = crc_calculate(&header, payload, crc_extra);
    out.extend_from_slice(&crc.to_le_bytes());
    out
}

pub(crate) fn crc_calculate(header: &[u8], payload: &[u8], crc_extra: u8) -> u16 {
    let mut crc: u16 = 0xffff;
    for &b in header.iter().chain(payload.iter()) {
        crc = crc_accumulate(crc, b);
    }
    crc_accumulate(crc, crc_extra)
}

fn crc_accumulate(crc: u16, byte: u8) -> u16 {
    let tmp = byte ^ (crc & 0xff) as u8;
    let tmp = tmp ^ tmp.wrapping_shl(4);
    (crc >> 8) ^ (u16::from(tmp) << 8) ^ (u16::from(tmp) << 3) ^ (u16::from(tmp) >> 4)
}

/// One `MAVLink` frame located in a byte stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Frame<'a> {
    pub msgid: u32,
    pub payload: &'a [u8],
}

/// Iterator over the `MAVLink` frames in a byte stream; see [`frames`].
pub struct Frames<'a> {
    data: &'a [u8],
    pos: usize,
}

/// Find the `MAVLink` v1 and v2 frames in `data`.
///
/// Both channels this client reads are byte streams that may start mid-frame or
/// end mid-frame, so bytes that do not begin a frame are skipped and a trailing
/// partial frame is left for the next read. The CRC is not checked: these frames
/// arrive over RDT's and TCP's own integrity checks, and the dialect's CRC extras
/// are only known for the messages this client sends.
#[must_use]
pub fn frames(data: &[u8]) -> Frames<'_> {
    Frames { data, pos: 0 }
}

impl<'a> Iterator for Frames<'a> {
    type Item = Frame<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        while self.pos < self.data.len() {
            let rest = &self.data[self.pos..];
            let (header_len, payload_len, msgid) = match rest[0] {
                V1_MAGIC => {
                    if rest.len() < V1_HEADER_LEN {
                        return None; // wait for more bytes
                    }
                    (V1_HEADER_LEN, rest[1] as usize, u32::from(rest[5]))
                }
                V2_MAGIC => {
                    if rest.len() < V2_HEADER_LEN {
                        return None;
                    }
                    let msgid = u32::from_le_bytes([rest[7], rest[8], rest[9], 0]);
                    (V2_HEADER_LEN, rest[1] as usize, msgid)
                }
                _ => {
                    self.pos += 1;
                    continue;
                }
            };
            let frame_len = header_len + payload_len + CRC_LEN;
            if rest.len() < frame_len {
                return None;
            }
            self.pos += frame_len;
            return Some(Frame {
                msgid,
                payload: &rest[header_len..header_len + payload_len],
            });
        }
        None
    }
}

/// Motor command: `forward` and `turn` are in [-1, 1].
///
/// The robot's forward axis is inverted relative to the app's joystick, so the
/// Y value is negated exactly as the ROLA app does.
#[must_use]
pub fn motor_frame(forward: f32, turn: f32) -> Vec<u8> {
    let mut payload = Vec::with_capacity(17);
    payload.extend_from_slice(&0.0f32.to_le_bytes()); // lx
    payload.extend_from_slice(&(-forward).to_le_bytes()); // ly
    payload.extend_from_slice(&turn.to_le_bytes()); // rx
    payload.extend_from_slice(&0.0f32.to_le_bytes()); // ry
    payload.push(0); // buttons
    frame(MSG_MOTOR, &payload, CRC_MOTOR)
}

/// The value of a robot parameter. The robot stores any non-zero number sent
/// as a switch as 1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ParamValue {
    Switch(bool),
    Number(f32),
}

/// A parameter's name, as its fixed-width field.
fn param_id(id: &str) -> [u8; 32] {
    let mut field = [0u8; 32];
    let n = id.len().min(field.len());
    field[..n].copy_from_slice(&id.as_bytes()[..n]);
    field
}

/// Ask for the stored value of a parameter, e.g. `display-enable`.
#[must_use]
pub fn param_read_frame(id: &str) -> Vec<u8> {
    let mut payload = Vec::with_capacity(36);
    payload.extend_from_slice(&(-1i16).to_le_bytes());
    payload.push(255);
    payload.push(3);
    payload.extend_from_slice(&param_id(id));
    frame(MSG_PARAM_READ, &payload, CRC_PARAM_READ)
}

/// A named parameter write (`group-key = value`), e.g. `display-enable`.
#[must_use]
pub fn param_set_frame(group: &str, key: &str, value: ParamValue) -> Vec<u8> {
    let (value, param_type) = match value {
        ParamValue::Switch(on) => (f32::from(u8::from(on)), 11),
        ParamValue::Number(number) => (number, 6),
    };
    let mut payload = Vec::with_capacity(39);
    payload.extend_from_slice(&value.to_le_bytes());
    payload.push(255);
    payload.push(3);
    payload.extend_from_slice(&param_id(&format!("{group}-{key}")));
    payload.push(param_type);
    frame(MSG_PARAM_SET, &payload, CRC_PARAM_SET)
}

/// A `MAVLink` command (`MAV_CMD` style).
#[must_use]
pub fn command_frame(command: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&command.to_le_bytes());
    payload.push(255);
    payload.push(1);
    frame(MSG_COMMAND, &payload, CRC_COMMAND)
}

/// The type of the tasks that patrol the room.
const TASK_PATROL: u8 = 2;
/// The task command that deletes one.
const TASK_DELETE: u8 = 1;

/// Ask for the stored patrols. The robot answers with one [`Status::Patrol`] each.
#[must_use]
pub fn patrol_list_frame() -> Vec<u8> {
    frame(MSG_TASK_LIST, &[TASK_PATROL], CRC_TASK_LIST)
}

/// Store a patrol that runs once, between two minutes of the robot's day.
#[must_use]
pub fn patrol_set_frame(start: u32, end: u32) -> Vec<u8> {
    let time = |minute: u32| [(minute / 60 % 24) as u8, (minute % 60) as u8];
    // The robot gives a new task its id, and leaves the parameters unused.
    let mut payload = vec![0u8; 28];
    payload.extend([TASK_PATROL, 1, 0]);
    payload.extend(time(start));
    payload.extend(time(end));
    frame(MSG_TASK_SET, &payload, CRC_TASK_SET)
}

/// Delete a stored patrol, which also ends it.
#[must_use]
pub fn patrol_delete_frame(id: i32) -> Vec<u8> {
    let mut payload = id.to_le_bytes().to_vec();
    payload.extend([TASK_PATROL, TASK_DELETE]);
    frame(MSG_TASK_COMMAND, &payload, CRC_TASK_COMMAND)
}

/// Make the robot scan the QR code of another Wi-Fi network.
#[must_use]
pub fn change_wifi_frame() -> Vec<u8> {
    frame(MSG_CHANGE_WIFI, &[0], CRC_CHANGE_WIFI)
}

/// A `UID_REQUEST` (message 16) carrying the numeric Enabot user id.
#[must_use]
pub fn uid_request_frame(user_id: &str) -> Vec<u8> {
    let mut payload = [0u8; 65];
    let bytes = user_id.as_bytes();
    let n = bytes.len().min(payload.len());
    payload[..n].copy_from_slice(&bytes[..n]);
    frame(MSG_UID_REQUEST, &payload, CRC_UID_REQUEST)
}

pub const CMD_DOCK: u16 = 40154;
pub const CMD_SHAKE: u16 = 40129;
pub const CMD_RUSH: u16 = 40116;

/// Battery/status parsed from an inbound `MAVLink` stream.
///
/// The 18-byte payload is four `f32`s then two bytes; the second and third
/// `f32` are not identified.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct BatteryStatus {
    pub percent: u8,
    /// Non-zero while charging.
    pub charge: u8,
    /// Pack voltage.
    pub volts: f32,
}

/// A status message from the robot's control channel. Ids without a variant
/// here are logged by the caller rather than dropped silently.
#[derive(Debug, Clone, PartialEq)]
pub enum Status {
    Battery(BatteryStatus),
    /// A parameter's value, sent in reply to every parameter write.
    Param {
        id: String,
        value: f32,
    },
    /// A stored patrol that runs once. Id 0 means that there is none.
    Patrol {
        id: i32,
        enabled: bool,
    },
}

impl Status {
    /// Decode a frame, or `None` if it is not a status message this client
    /// understands.
    #[must_use]
    pub fn decode(frame: &Frame<'_>) -> Option<Self> {
        match frame.msgid {
            MSG_BATTERY_STATUS if frame.payload.len() >= 18 => Some(Self::Battery(BatteryStatus {
                percent: frame.payload[16],
                charge: frame.payload[17],
                volts: read_f32(frame.payload, 0),
            })),
            // [0..4] value, [4..8] count/index, [8..40] id, [40] type.
            MSG_PARAM_VALUE if frame.payload.len() >= 41 => Some(Self::Param {
                id: c_string(&frame.payload[8..40]),
                value: read_f32(frame.payload, 0),
            }),
            // [0..4] id, [28] type, [29] count, [30] index, [31] enabled, [32] weekdays.
            MSG_TASK
                if frame.payload.len() >= 33
                    && frame.payload[28] == TASK_PATROL
                    && frame.payload[32] == 0 =>
            {
                Some(Self::Patrol {
                    id: i32::from_le_bytes(frame.payload[..4].try_into().ok()?),
                    enabled: frame.payload[31] == 1,
                })
            }
            _ => None,
        }
    }
}

fn read_f32(payload: &[u8], at: usize) -> f32 {
    let bytes: [u8; 4] = payload[at..at + 4].try_into().unwrap_or([0; 4]);
    f32::from_le_bytes(bytes)
}

/// The robot's locally reported TUTK credentials (`UID_REPORT`, message 17).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UidReport {
    pub uid: String,
    pub token: String,
    pub token_id: String,
    pub privilege: u8,
}

impl UidReport {
    const PAYLOAD_LEN: usize = 164;

    /// Parse a `UID_REPORT` payload.
    ///
    /// # Errors
    /// Returns an error if the payload is shorter than the fixed layout, which
    /// means the robot sent something this client cannot read rather than
    /// something to ignore.
    pub fn parse(payload: &[u8]) -> anyhow::Result<Self> {
        anyhow::ensure!(
            payload.len() >= Self::PAYLOAD_LEN,
            "short UID_REPORT ({} bytes, expected {})",
            payload.len(),
            Self::PAYLOAD_LEN
        );
        Ok(Self {
            uid: c_string(&payload[0..33]),
            token: c_string(&payload[33..98]),
            token_id: c_string(&payload[98..163]),
            privilege: payload[163],
        })
    }
}

/// Read a NUL-terminated string from a fixed-width field.
fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from the robot after `ebo action eyes-off`.
    #[test]
    fn param_value_reply_is_decoded() {
        let payload = hex::decode(
            "0000000000000000646973706c61792d656e61626c650000000000000000000000000000000000000b",
        )
        .expect("payload");
        let frame = Frame {
            msgid: MSG_PARAM_VALUE,
            payload: &payload,
        };
        assert_eq!(
            Status::decode(&frame),
            Some(Status::Param {
                id: "display-enable".to_string(),
                value: 0.0
            })
        );
    }

    #[test]
    fn known_vectors_from_python_reference() {
        assert_eq!(
            hex::encode(motor_frame(1.0, -0.5)),
            "fe11000000ca00000000000080bf000000bf00000000009eb5"
        );
        assert_eq!(
            hex::encode(param_set_frame(
                "display",
                "enable",
                ParamValue::Switch(true)
            )),
            "fe27000000e50000803fff03646973706c61792d656e61626c650000000000000000000000000000000000000b637b"
        );
        assert_eq!(
            hex::encode(command_frame(CMD_DOCK)),
            "fe04000000c8da9cff01579f"
        );
        assert_eq!(hex::encode(change_wifi_frame()), "fe010000000e0025b2");
    }

    /// The robot answered this frame with its stored speed.
    #[test]
    fn param_read_layout() {
        assert_eq!(
            hex::encode(param_read_frame("control-speed")),
            "fe24000000e2ffffff03636f6e74726f6c2d7370656564\
             000000000000000000000000000000000000000362"
        );
    }

    #[test]
    fn numbers_and_switches_differ_in_type() {
        let param_type = |value| {
            let frame = param_set_frame("control", "speed", value);
            frame[frame.len() - 1 - CRC_LEN]
        };
        assert_eq!(param_type(ParamValue::Number(1.0)), 6);
        assert_eq!(param_type(ParamValue::Switch(true)), 11);
    }

    #[test]
    fn motor_frame_shape() {
        let f = motor_frame(1.0, -0.5);
        assert_eq!(f[0], V1_MAGIC);
        assert_eq!(f[1], 17);
        assert_eq!(f[5], MSG_MOTOR);
        assert_eq!(f.len(), 8 + 17);
        assert_eq!(&f[6..10], &0.0f32.to_le_bytes());
        assert_eq!(&f[10..14], &(-1.0f32).to_le_bytes());
        assert_eq!(&f[14..18], &(-0.5f32).to_le_bytes());
    }

    /// A frame this client built must be readable by the frame scanner.
    #[test]
    fn frames_round_trip_what_we_build() {
        let built = motor_frame(0.25, -0.25);
        let found: Vec<_> = frames(&built).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].msgid, u32::from(MSG_MOTOR));
        assert_eq!(found[0].payload, &built[6..built.len() - 2]);
    }

    #[test]
    fn frames_skips_noise_and_keeps_partial_frames() {
        let mut stream = vec![0x00, 0x11, 0x22]; // leading junk
        stream.extend_from_slice(&command_frame(CMD_DOCK));
        stream.extend_from_slice(&motor_frame(0.0, 0.0));
        let truncated = command_frame(CMD_DOCK);
        stream.extend_from_slice(&truncated[..truncated.len() - 3]); // partial tail

        let ids: Vec<u32> = frames(&stream).map(|f| f.msgid).collect();
        assert_eq!(
            ids,
            vec![u32::from(MSG_COMMAND), u32::from(MSG_MOTOR)],
            "the partial trailing frame must be left alone"
        );
        assert_eq!(frames(&[]).count(), 0);
        assert_eq!(frames(&[0xfe]).count(), 0);
        assert_eq!(frames(&[0xfd, 0x00]).count(), 0);
    }

    /// Payload captured from the robot, preceded by a byte of junk so the
    /// scanner has to resynchronize.
    #[test]
    fn battery_status_decodes_from_a_stream() {
        let payload = hex::decode("c74b8340022b073e0000e744008095435a01").expect("payload");
        let mut stream = vec![0x00, V1_MAGIC];
        stream.extend_from_slice(&[18, 0, 0, 0, 207]); // payload len, seq, sys, comp, id
        stream.extend_from_slice(&payload);
        stream.extend_from_slice(&[0, 0]); // crc
        let found: Vec<_> = frames(&stream).filter_map(|f| Status::decode(&f)).collect();
        assert_eq!(
            found,
            vec![Status::Battery(BatteryStatus {
                percent: 90,
                charge: 1,
                volts: 4.103,
            })]
        );
    }

    /// The same scanner has to read v2 framing, which the robot's discovery
    /// service may use.
    #[test]
    fn v2_framing_is_understood() {
        let mut stream = vec![V2_MAGIC, 3, 0, 0, 0, 0, 0, 0xd1, 0x00, 0x00];
        stream.extend_from_slice(&[1, 2, 3]);
        stream.extend_from_slice(&[0, 0]);
        let found: Vec<_> = frames(&stream).collect();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].msgid, 209);
        assert_eq!(found[0].payload, &[1, 2, 3]);
    }

    #[test]
    fn uid_report_parses() {
        let mut payload = vec![0u8; 164];
        payload[..20].copy_from_slice(b"0123456789ABCDEFGHIJ");
        payload[33..33 + 4].copy_from_slice(b"tokn");
        payload[98..98 + 4].copy_from_slice(b"uuid");
        payload[163] = 1;
        let report = UidReport::parse(&payload).unwrap();
        assert_eq!(report.uid, "0123456789ABCDEFGHIJ");
        assert_eq!(report.token, "tokn");
        assert_eq!(report.token_id, "uuid");
        assert_eq!(report.privilege, 1);
    }

    #[test]
    fn short_uid_report_is_an_error_not_a_skip() {
        let err = UidReport::parse(&[0u8; 100]).unwrap_err().to_string();
        assert!(err.contains("short UID_REPORT"), "{err}");
    }

    #[test]
    fn uid_request_carries_the_user_id() {
        let f = uid_request_frame("350956");
        assert_eq!(f[5], MSG_UID_REQUEST);
        assert_eq!(&f[6..12], b"350956");
        assert_eq!(f.len(), 8 + 65);
    }

    /// The frames that a robot accepted, and its answers to them.
    #[test]
    fn patrol_messages() {
        assert_eq!(
            hex::encode(patrol_set_frame(3 * 60 + 49, 3 * 60 + 52)),
            format!("fe230000009b{}02010003310334b2bc", "00".repeat(28))
        );
        assert_eq!(hex::encode(patrol_list_frame()), "fe0100000099025892");
        assert_eq!(
            hex::encode(patrol_delete_frame(1)),
            "fe060000009c0100000002012cd6"
        );

        let decode = |payload: &str| {
            let payload = hex::decode(payload).expect("hex");
            Status::decode(&Frame {
                msgid: MSG_TASK,
                payload: &payload,
            })
        };
        let parameters = "00".repeat(24);
        assert_eq!(
            decode(&format!("01000000{parameters}020100010003360337")),
            Some(Status::Patrol {
                id: 1,
                enabled: true
            })
        );
        assert_eq!(
            decode(&format!("01000000{parameters}020100000003360337")),
            Some(Status::Patrol {
                id: 1,
                enabled: false
            })
        );
        // One that repeats every day belongs to the app.
        assert_eq!(
            decode(&format!("01000000{parameters}020100017f03360337")),
            None
        );
    }
}
