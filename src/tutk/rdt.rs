//! TUTK RDT (reliable data transport) control channel.
//!
//! The ROLA app writes `MAVLink` control frames through `RDT_Write` on `IOTC`
//! channel 1. RDT is a small reliable layer over IOTC session channel data;
//! this implementation covers the packet types the EBO uses, each a 20-byte
//! header optionally followed by a payload:
//!
//! * `0x01` heartbeat/connection, acknowledged with `0x41`;
//! * `0x02` data, acknowledged with `0x46`, or with `0x45` after a gap.
//!
//! The robot executes data strictly in order: after a lost packet it executes
//! nothing until that packet arrives, so [`RdtChannel::resend`] must run regularly.
//!
//! Both types are direction-independent. The robot accepts data sent as `0x46`
//! at the transport level and then discards it without acknowledgement, so
//! commands sent that way silently do nothing.
//!
//! `IOTC_Session_Channel_ON` only flips a local flag, so opening the
//! channel is just a matter of using IOTC channel 1.

use std::collections::VecDeque;
use std::ops::RangeInclusive;

use anyhow::{Context, Result};
use tokio::time::{Duration, Instant, timeout};

use super::iotc::{CHANNEL_RDT, IotcReceiver, IotcSender};

const MAGIC: [u8; 4] = [0x5a, 0x97, 0xc2, 0xf1];
const HEADER_LEN: usize = 20;

const TYPE_HEARTBEAT: u8 = 0x01;
/// Data, in either direction.
const TYPE_DATA: u8 = 0x02;
/// Acknowledgement of [`TYPE_HEARTBEAT`].
const ACK_HEARTBEAT: u8 = 0x41;
/// Acknowledgement of [`TYPE_DATA`] up to a sequence number.
const ACK_DATA: u8 = 0x46;
/// The same, followed by the ranges received after a gap.
const ACK_GAP: u8 = 0x45;

const RESEND_AFTER: Duration = Duration::from_millis(200);
/// How many packets are resent at once.
const RESEND_WINDOW: usize = 32;

/// The data that the robot has not acknowledged.
#[derive(Default)]
struct Unacknowledged {
    /// Sequence number, time of the last transmission, packet.
    packets: VecDeque<(u64, Instant, Vec<u8>)>,
}

impl Unacknowledged {
    /// Forget what arrived: everything before `next`, and the `later` ranges.
    fn acknowledge(&mut self, next: u64, later: &[RangeInclusive<u64>]) {
        self.packets
            .retain(|(seq, ..)| *seq >= next && !later.iter().any(|range| range.contains(seq)));
    }

    /// The packets to send again.
    fn due(&mut self, now: Instant) -> impl Iterator<Item = &[u8]> {
        self.packets
            .iter_mut()
            .take(RESEND_WINDOW)
            .filter(move |(_, sent, _)| now.duration_since(*sent) >= RESEND_AFTER)
            .map(move |(_, sent, packet)| {
                *sent = now;
                packet.as_slice()
            })
    }
}

/// The ranges in the payload of [`ACK_GAP`]: their number at offset 4, then the first
/// and the last sequence number of each.
fn ranges(payload: &[u8]) -> Vec<RangeInclusive<u64>> {
    let number = |bytes: &[u8]| bytes.iter().rev().fold(0, |n, b| n << 8 | u64::from(*b));
    let Some((head, ranges)) = payload.split_at_checked(8) else {
        return Vec::new();
    };
    let count = usize::try_from(number(&head[4..])).unwrap_or(usize::MAX);
    let (ranges, _) = ranges.as_chunks::<16>();
    ranges
        .iter()
        .take(count)
        .map(|range| number(&range[..8])..=number(&range[8..]))
        .collect()
}

/// An `RDT` channel for `MAVLink` control/status.
pub struct RdtChannel {
    sender: IotcSender,
    rx: IotcReceiver,
    seq: u64,
    /// RDT instance id used in header byte 17. TUTK assigns a value in
    /// 1..=253 when the channel is created.
    local_id: u8,
    peer_id: u8,
    unacknowledged: Unacknowledged,
    acked: u64,
}

fn make_header(kind: u8, len: u16, seq: u64, local_id: u8) -> Vec<u8> {
    let mut header = vec![0u8; HEADER_LEN];
    header[0..4].copy_from_slice(&MAGIC);
    header[4] = kind;
    header[5] = 5;
    header[6..8].copy_from_slice(&len.to_le_bytes());
    header[8..16].copy_from_slice(&seq.to_le_bytes());
    header[17] = local_id;
    header
}

/// Greet the robot until it announces its RDT instance id.
async fn announced_id(sender: &IotcSender, rx: &mut IotcReceiver, local_id: u8) -> Result<u8> {
    const HELLO_EVERY: Duration = Duration::from_millis(500);

    let hello = make_header(TYPE_HEARTBEAT, 0, 0, local_id);
    loop {
        sender.send_plain(CHANNEL_RDT, &hello).await?;
        while let Ok(packet) = timeout(HELLO_EVERY, rx.recv()).await {
            if let Some(hdr) = RdtHeader::parse(&packet?)
                && hdr.kind == TYPE_HEARTBEAT
            {
                return Ok(hdr.channel);
            }
        }
    }
}

impl RdtChannel {
    /// Open the channel. The robot discards data that does not carry the
    /// instance id it announces.
    ///
    /// # Errors
    /// Returns an error if the IOTC channel fails or the robot announces no id.
    pub async fn open(sender: IotcSender, mut rx: IotcReceiver) -> Result<Self> {
        const OPEN_TIMEOUT: Duration = Duration::from_secs(5);

        let local_id = 1;
        let peer_id = timeout(OPEN_TIMEOUT, announced_id(&sender, &mut rx, local_id))
            .await
            .context("the robot did not open its control channel")??;
        Ok(Self {
            sender,
            rx,
            seq: 0,
            local_id,
            peer_id,
            unacknowledged: Unacknowledged::default(),
            acked: 0,
        })
    }

    /// Send a `MAVLink` frame (or any opaque reliable payload).
    ///
    /// # Errors
    /// Returns an error if the underlying IOTC write fails.
    pub async fn send(&mut self, payload: &[u8]) -> Result<()> {
        tracing::trace!(len = payload.len(), "RDT data TX");
        // The header's length field is 16 bits; `ebo raw-mavlink` hands us
        // whatever the user typed.
        let len = u16::try_from(payload.len()).with_context(|| {
            format!(
                "RDT payload is {} bytes; the header length field holds at most {}",
                payload.len(),
                u16::MAX
            )
        })?;
        let mut header = self.next_header(TYPE_DATA, len);
        header[16] = 1;
        header[17] = self.peer_id;
        let mut packet = header;
        packet.extend_from_slice(payload);
        self.sender.send_plain(CHANNEL_RDT, &packet).await?;
        self.unacknowledged
            .packets
            .push_back((self.seq - 1, Instant::now(), packet));
        Ok(())
    }

    /// Send the data again that the robot has not acknowledged in time.
    ///
    /// # Errors
    /// Returns an error if the underlying IOTC write fails.
    pub async fn resend(&mut self) -> Result<()> {
        for packet in self.unacknowledged.due(Instant::now()) {
            tracing::debug!("resending a control packet");
            self.sender.send_plain(CHANNEL_RDT, packet).await?;
        }
        Ok(())
    }

    /// Data packets sent that the robot has not acknowledged. Briefly non-zero
    /// after each command.
    #[must_use]
    pub fn unacknowledged(&self) -> usize {
        self.unacknowledged.packets.len()
    }

    /// Data packets that the robot has acknowledged without a gap.
    #[must_use]
    pub fn acknowledged(&self) -> u64 {
        self.acked
    }

    /// Send the RDT type-`0x01` heartbeat/connection packet. TUTK sends this
    /// periodically and immediately after opening the channel; the robot
    /// answers with a `0x41` acknowledgement.
    ///
    /// # Errors
    /// Returns an error if the underlying IOTC write fails.
    pub async fn hello(&mut self) -> Result<()> {
        let header = make_header(TYPE_HEARTBEAT, 0, 0, self.local_id);
        self.sender.send_plain(CHANNEL_RDT, &header).await
    }

    /// Receive the next server data payload, acknowledging control packets.
    ///
    /// Returns `None` when the channel has been idle for the timeout.
    ///
    /// # Errors
    /// Returns an error if the underlying IOTC read fails.
    pub async fn recv(&mut self, idle: Duration) -> Result<Option<Vec<u8>>> {
        loop {
            let packet = match timeout(idle, self.rx.recv()).await {
                Ok(Ok(p)) => p,
                Ok(Err(e)) => return Err(e),
                Err(_) => return Ok(None),
            };
            if let Some(payload) = self.handle(&packet).await? {
                return Ok(Some(payload));
            }
        }
    }

    async fn handle(&mut self, packet: &[u8]) -> Result<Option<Vec<u8>>> {
        let Some(hdr) = RdtHeader::parse(packet) else {
            tracing::trace!(len = packet.len(), head = %hex::encode(&packet[..packet.len().min(24)]), "RDT unparsed packet");
            return Ok(None);
        };
        tracing::trace!(
            kind = format!("0x{:02x}", hdr.kind),
            len = hdr.len,
            seq = hdr.seq,
            "RDT RX"
        );
        match hdr.kind {
            TYPE_DATA => {
                // Data from the robot: acknowledge and deliver.
                self.ack(&hdr).await?;
                Ok(Some(packet[HEADER_LEN..HEADER_LEN + hdr.len].to_vec()))
            }
            TYPE_HEARTBEAT => {
                self.peer_id = hdr.channel;
                self.ack(&hdr).await?;
                Ok(None)
            }
            ACK_DATA | ACK_GAP => {
                // The number before the first packet stands for none at all.
                let next = hdr.seq.wrapping_add(1);
                if next <= self.seq {
                    self.acked = self.acked.max(next);
                }
                let later = ranges(&packet[HEADER_LEN..HEADER_LEN + hdr.len]);
                self.unacknowledged.acknowledge(self.acked, &later);
                Ok(None)
            }
            _ => Ok(None), // 0x41 and anything else: nothing to do
        }
    }

    async fn ack(&mut self, hdr: &RdtHeader) -> Result<()> {
        let ack_type = match hdr.kind {
            TYPE_HEARTBEAT => ACK_HEARTBEAT,
            TYPE_DATA => ACK_DATA,
            _ => return Ok(()),
        };
        let mut packet = vec![0u8; HEADER_LEN];
        packet[0..4].copy_from_slice(&MAGIC);
        packet[4] = ack_type;
        packet[5] = 5;
        // [6..8] zero-length payload
        packet[8..16].copy_from_slice(&hdr.seq.to_le_bytes());
        packet[16] = u8::from(hdr.kind == TYPE_DATA);
        packet[17] = self.peer_id;
        self.sender.send_plain(CHANNEL_RDT, &packet).await
    }

    fn next_header(&mut self, kind: u8, len: u16) -> Vec<u8> {
        let seq = self.seq;
        self.seq = self.seq.wrapping_add(1);
        make_header(kind, len, seq, self.local_id)
    }
}

struct RdtHeader {
    kind: u8,
    len: usize,
    seq: u64,
    channel: u8,
}

impl RdtHeader {
    fn parse(data: &[u8]) -> Option<Self> {
        if data.len() < HEADER_LEN {
            return None;
        }
        if data[0..4] != MAGIC {
            return None;
        }
        let kind = data[4];
        let len = u16::from_le_bytes([data[6], data[7]]) as usize;
        if data.len() < HEADER_LEN + len {
            return None;
        }
        Some(Self {
            kind,
            len,
            seq: u64::from_le_bytes(data[8..16].try_into().ok()?),
            channel: data[17],
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Data sent as `0x46` is dropped by the robot without acknowledgement.
    #[test]
    fn data_is_type_02_in_both_directions() {
        assert_eq!(TYPE_DATA, 0x02);
        assert_eq!(ACK_DATA, 0x46);
        assert_ne!(TYPE_DATA, ACK_DATA);
        let header = make_header(TYPE_DATA, 3, 0, 1);
        assert_eq!(header[4], 0x02, "client data must be type 0x02");
    }

    /// Packets 87 and 92 are missing, as the robot reports it after 86.
    #[test]
    fn only_missing_packets_are_resent() {
        let mut gap = vec![0, 0, 0, 0, 2, 0, 0, 0];
        for number in [88_u64, 91, 93, 95] {
            gap.extend(number.to_le_bytes());
        }
        gap.resize(72, 0);
        assert_eq!(ranges(&gap), [88..=91, 93..=95]);
        assert_eq!(ranges(&[]), []);

        let sent = Instant::now();
        let mut data = Unacknowledged::default();
        for seq in 80..=95 {
            data.packets.push_back((u64::from(seq), sent, vec![seq]));
        }
        data.acknowledge(87, &ranges(&gap));
        assert_eq!(data.due(sent).count(), 0, "too early");
        let later = sent + RESEND_AFTER;
        assert_eq!(data.due(later).collect::<Vec<_>>(), [[87], [92]]);
        assert_eq!(data.due(later).count(), 0, "just sent");
    }

    #[test]
    fn header_roundtrip() {
        let h = make_header(TYPE_DATA, 0, 7, 42);
        let parsed = RdtHeader::parse(&h).unwrap();
        assert_eq!(parsed.kind, TYPE_DATA);
        assert_eq!(parsed.len, 0); // header-only packet
        assert_eq!(parsed.seq, 7);
        assert_eq!(parsed.channel, 42);
    }
}
