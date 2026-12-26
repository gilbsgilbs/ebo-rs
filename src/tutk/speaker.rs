//! The robot's speaker, on IOTC channel 2.
//!
//! The roles of the `AV` login are reversed there: asked to open its speaker,
//! the robot logs in to the client, which then sends it sound.

use std::collections::VecDeque;

use anyhow::Result;
use tokio::time::{Duration, Instant};

use super::iotc::{CHANNEL_SPEAKER, IotcReceiver, IotcSender};

/// Silence in G.711 A-law.
pub const SILENCE: u8 = 0xd5;
/// The app sends this much sound a packet: G.711 A-law, 8 kHz mono.
const FRAME_MILLIS: u32 = 80;
const FRAME_LEN: usize = 640;
/// How much live sound may wait, and how much is left once the oldest is skipped.
const LIVE_LIMIT: usize = 5 * FRAME_LEN;
const LIVE_KEPT: usize = 2 * FRAME_LEN;

/// First byte of a DTLS handshake record, which the robot tries first.
const DTLS_HANDSHAKE: u8 = 0x16;
/// The answer that makes the robot log in without encryption. It answers the
/// same to `ClientHello` on the main channel.
const NO_DTLS: &[u8] = b"recv dtls data!";
const LOGIN_MAGIC: [u8; 2] = [0x00, 0x20];

const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);
/// How far ahead sound is sent. It exceeds the time between two steps, so
/// continuous sound has no gaps.
const LEAD: Duration = Duration::from_millis(100);
/// How long the speaker stays open for more sound.
const LINGER: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Closed,
    /// The robot was asked to log in.
    Opening {
        since: Instant,
    },
    /// The sound sent so far ends at `until`.
    Open {
        until: Instant,
    },
}

/// What the session has to do for the speaker.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request {
    /// Ask the robot to open its speaker.
    Open,
    /// Ask the robot to close it. `played` is false if it never opened.
    Close { played: bool },
}

pub struct Speaker {
    sender: IotcSender,
    rx: IotcReceiver,
    sound: VecDeque<u8>,
    state: State,
    frames: u32,
}

impl Speaker {
    #[must_use]
    pub fn new(sender: IotcSender, rx: IotcReceiver) -> Self {
        Self {
            sender,
            rx,
            sound: VecDeque::new(),
            state: State::Closed,
            frames: 0,
        }
    }

    /// Play `sound` after what is already queued.
    pub fn queue(&mut self, sound: &[u8]) {
        self.sound.extend(sound);
    }

    /// Play live `sound`, and skip the oldest if too much waits.
    pub fn queue_live(&mut self, sound: &[u8]) {
        self.queue(sound);
        skip_late(&mut self.sound);
    }

    #[must_use]
    pub fn is_open(&self) -> bool {
        self.state != State::Closed
    }

    /// Answer what the robot sends while it logs in.
    ///
    /// # Errors
    /// Returns an error if the IOTC channel fails.
    pub async fn serve(&mut self) -> Result<()> {
        loop {
            let packet = self.rx.recv().await?;
            if packet.first() == Some(&DTLS_HANDSHAKE) {
                self.sender.send_plain(CHANNEL_SPEAKER, NO_DTLS).await?;
            } else if packet.starts_with(&LOGIN_MAGIC) && packet.len() >= 24 {
                let id = [packet[20], packet[21], packet[22], packet[23]];
                self.sender
                    .send_plain(CHANNEL_SPEAKER, &login_reply(id))
                    .await?;
                if matches!(self.state, State::Opening { .. }) {
                    self.frames = 0;
                    self.state = State::Open {
                        until: Instant::now(),
                    };
                }
            }
        }
    }

    /// Send the sound that is due.
    ///
    /// # Errors
    /// Returns an error if the IOTC packet cannot be sent.
    pub async fn step(&mut self, now: Instant) -> Result<Option<Request>> {
        match &mut self.state {
            State::Closed if self.sound.is_empty() => {}
            State::Closed => {
                self.state = State::Opening { since: now };
                return Ok(Some(Request::Open));
            }
            State::Opening { since } if now < *since + LOGIN_TIMEOUT => {}
            State::Opening { .. } => {
                self.sound.clear();
                self.state = State::Closed;
                return Ok(Some(Request::Close { played: false }));
            }
            State::Open { until } if self.sound.is_empty() => {
                if now >= *until + LINGER {
                    self.state = State::Closed;
                    return Ok(Some(Request::Close { played: true }));
                }
            }
            State::Open { until } => {
                while *until < now + LEAD
                    && let Some(samples) = next_frame(&mut self.sound, now >= *until + LEAD)
                {
                    self.sender
                        .send_plain(CHANNEL_SPEAKER, &sound_packet(self.frames, &samples))
                        .await?;
                    self.frames += 1;
                    *until = now.max(*until) + Duration::from_millis(FRAME_MILLIS.into());
                }
            }
        }
        Ok(None)
    }
}

fn skip_late(sound: &mut VecDeque<u8>) {
    if sound.len() > LIVE_LIMIT {
        sound.drain(..sound.len() - LIVE_KEPT);
    }
}

/// Take a whole frame from `sound`. Silence completes it if the sound has `ended`.
fn next_frame(sound: &mut VecDeque<u8>, ended: bool) -> Option<Vec<u8>> {
    if ended && !sound.is_empty() {
        sound.resize(sound.len().max(FRAME_LEN), SILENCE);
    }
    (sound.len() >= FRAME_LEN).then(|| sound.drain(..FRAME_LEN).collect())
}

/// The robot's own answer to a login, with the caller's `id`.
fn login_reply(id: [u8; 4]) -> [u8; 60] {
    let mut b = [0u8; 60];
    b[0..4].copy_from_slice(&[0x00, 0x21, 0x0b, 0x00]);
    b[16] = 0x24;
    b[20..24].copy_from_slice(&id);
    b[29] = 1;
    b[31] = 1;
    b[32] = 1;
    b[36] = 4;
    b[40..44].copy_from_slice(&0x001f_07fb_u32.to_le_bytes());
    b[54] = 3;
    b[56] = 2;
    b
}

/// One sound frame in a chunk of its own, laid out like the robot's.
fn sound_packet(number: u32, samples: &[u8]) -> Vec<u8> {
    const HEADER: usize = 36;
    const TRAILER: usize = 16;

    let sequence = &number.to_le_bytes()[..2];
    let len = u16::try_from(samples.len() + TRAILER).expect("a frame fits in u16");
    let mut b = vec![0u8; HEADER];
    b[0..4].copy_from_slice(&[0x0c, 0x01, 0x0b, 0x00]);
    b[4..6].copy_from_slice(sequence);
    b[11] = 0x14;
    b[12] = 1;
    b[16..18].copy_from_slice(&[0x03, 0x01]);
    b[18..20].copy_from_slice(sequence);
    b[20] = 1;
    b[22] = 16;
    b[24..26].copy_from_slice(&len.to_le_bytes());
    b[28..32].copy_from_slice(&number.to_le_bytes());
    b[32..36].copy_from_slice(&(number + 1).to_le_bytes());
    b.extend_from_slice(samples);

    let mut trailer = [0u8; TRAILER];
    trailer[0] = 0x8a;
    trailer[2] = 0x0e;
    let millis = number.wrapping_mul(FRAME_MILLIS);
    trailer[12..16].copy_from_slice(&millis.to_le_bytes());
    b.extend_from_slice(&trailer);
    b
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_reply_is_the_robots() {
        assert_eq!(
            hex::encode(login_reply([0x5b, 0xec, 0xb4, 0x2c])),
            "00210b00000000000000000000000000240000005becb42c00000000\
             000100010100000004000000fb071f0000000000000000000000030002000000"
        );
    }

    #[test]
    fn frames_are_whole() {
        let mut sound = VecDeque::from(vec![1; FRAME_LEN + 1]);
        assert_eq!(next_frame(&mut sound, false), Some(vec![1; FRAME_LEN]));
        assert_eq!(next_frame(&mut sound, false), None);
        let mut last = vec![SILENCE; FRAME_LEN];
        last[0] = 1;
        assert_eq!(next_frame(&mut sound, true), Some(last));
        assert_eq!(next_frame(&mut sound, true), None);
    }

    #[test]
    fn late_sound_is_skipped() {
        let mut sound = VecDeque::from(vec![1; LIVE_LIMIT]);
        skip_late(&mut sound);
        assert_eq!(sound.len(), LIVE_LIMIT);
        sound.extend([2; LIVE_KEPT]);
        skip_late(&mut sound);
        assert_eq!(sound, [2; LIVE_KEPT]);
    }

    #[test]
    fn sound_packet_layout() {
        let packet = sound_packet(2, &[0xd5; FRAME_LEN]);
        assert_eq!(packet.len(), 36 + FRAME_LEN + 16);
        assert_eq!(
            hex::encode(&packet[..36]),
            "0c010b00020000000000001401000000030102000100100090020000\
             0200000003000000"
        );
        assert_eq!(
            hex::encode(&packet[36 + FRAME_LEN..]),
            "8a000e000000000000000000a0000000"
        );
    }
}
