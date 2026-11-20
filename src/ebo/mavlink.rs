//! The small `MAVLink` dialect used by the EBO.
//!
//! The robot speaks ordinary `MAVLink` v1 framing. Only the messages needed for
//! driving and status are implemented here; the CRC extras match the ROLA app.

/// `MAVLink` v1 framing.
pub(crate) fn frame(msgid: u8, payload: &[u8], crc_extra: u8) -> Vec<u8> {
    let len = u8::try_from(payload.len()).expect("MAVLink payload fits in u8");
    let header = [len, 0, 0, 0, msgid]; // len, seq, sysid, compid, msgid
    let mut out = Vec::with_capacity(8 + payload.len());
    out.push(0xfe);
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
    frame(202, &payload, 211)
}

/// A named parameter write (`group-key = value`), e.g. `display-enable`.
#[must_use]
pub fn param_set_frame(group: &str, key: &str, value: f32) -> Vec<u8> {
    let id = format!("{group}-{key}");
    let mut payload = Vec::with_capacity(39);
    payload.extend_from_slice(&value.to_le_bytes());
    payload.push(255);
    payload.push(3);
    let mut pid = [0u8; 32];
    let n = id.len().min(32);
    pid[..n].copy_from_slice(&id.as_bytes()[..n]);
    payload.extend_from_slice(&pid);
    payload.push(11); // PARAM_TYPE_REAL32
    frame(229, &payload, 208)
}

/// A `MAVLink` command (`MAV_CMD` style).
#[must_use]
pub fn command_frame(command: u16) -> Vec<u8> {
    let mut payload = Vec::with_capacity(4);
    payload.extend_from_slice(&command.to_le_bytes());
    payload.push(255);
    payload.push(1);
    frame(200, &payload, 196)
}

pub const CMD_DOCK: u16 = 40154;

/// Battery/status parsed from an inbound `MAVLink` stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BatteryStatus {
    pub percent: u8,
    pub charge: u8,
}

/// Scan a byte stream for EBO `BATTERY_STATUS` (message id 207).
#[must_use]
pub fn parse_battery(data: &[u8]) -> Option<BatteryStatus> {
    let mut i = 0;
    while i + 8 <= data.len() {
        if data[i] != 0xfe {
            i += 1;
            continue;
        }
        let plen = data[i + 1] as usize;
        if i + 8 + plen > data.len() {
            break;
        }
        let msgid = data[i + 5];
        if msgid == 207 && plen >= 18 {
            return Some(BatteryStatus {
                percent: data[i + 22],
                charge: data[i + 23],
            });
        }
        i += 8 + plen;
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_vectors_from_python_reference() {
        assert_eq!(
            hex::encode(motor_frame(1.0, -0.5)),
            "fe11000000ca00000000000080bf000000bf00000000009eb5"
        );
        assert_eq!(
            hex::encode(param_set_frame("display", "enable", 1.0)),
            "fe27000000e50000803fff03646973706c61792d656e61626c650000000000000000000000000000000000000b637b"
        );
        assert_eq!(
            hex::encode(command_frame(CMD_DOCK)),
            "fe04000000c8da9cff01579f"
        );
    }

    #[test]
    fn motor_frame_shape() {
        let f = motor_frame(1.0, -0.5);
        assert_eq!(f[0], 0xfe);
        assert_eq!(f[1], 17);
        assert_eq!(f[5], 202);
        assert_eq!(f.len(), 8 + 17);
        assert_eq!(&f[6..10], &0.0f32.to_le_bytes());
        assert_eq!(&f[10..14], &(-1.0f32).to_le_bytes());
        assert_eq!(&f[14..18], &(-0.5f32).to_le_bytes());
    }

    #[test]
    fn battery_scan() {
        let mut s = vec![0x00, 0xfe];
        s.extend_from_slice(&[18, 0, 0, 0, 207]); // payload len, seq, sys, comp, id
        s.extend_from_slice(&[0u8; 16]);
        s.extend_from_slice(&[77, 1]); // percent, charge
        s.extend_from_slice(&[0, 0]); // crc
        let b = parse_battery(&s).unwrap();
        assert_eq!(b.percent, 77);
        assert_eq!(b.charge, 1);
    }
}
