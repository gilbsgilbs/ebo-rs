//! `TUTK` `AV` channel: login, `IOCtrl` and media frame reassembly.
//!
//! The EBO SE uses TUTK's plaintext AV path. After the AV login the robot
//! sends media packets with an 8-byte or 16-byte header (flag bit 3), followed
//! by a chunk header and payload. A media frame may span several chunks; its
//! last 16 bytes are the frame-info trailer. The chunk sequence number detects
//! loss: after a gap the client drops the incomplete frame and waits for the
//! next keyframe rather than emitting corrupt video.

use std::time::Duration;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use tokio::time::timeout;

use super::iotc::{IotcReceiver, IotcSender};

/// Video/audio data ready for the application.
#[derive(Debug, Clone)]
pub enum Media {
    /// Annex-B H.264/H.265 access unit.
    Video {
        data: Vec<u8>,
        codec: u8,
        keyframe: bool,
    },
    /// Compressed audio frame (G.711 on the EBO SE).
    Audio { data: Vec<u8>, codec: u8, flags: u8 },
}

#[must_use]
pub fn codec_name(codec: u8) -> &'static str {
    match codec {
        0x4c => "MPEG4",
        0x4d => "H263",
        0x4e => "H264",
        0x4f => "MJPEG",
        0x50 => "H265",
        _ => "unknown",
    }
}

#[must_use]
pub fn audio_codec_name(codec: u8) -> &'static str {
    match codec {
        0x86 | 0x87 | 0x88 | 0x90 => "AAC",
        0x89 => "PCMU",
        0x8a => "PCMA",
        0x8b => "ADPCM",
        0x8c => "PCML",
        0x8d => "SPEEX",
        0x8e => "MP3",
        0x8f => "G726",
        0x92 => "OPUS",
        _ => "unknown",
    }
}

/// The TUTK client's first DTLS handshake message, with the 32-byte random left
/// zeroed. The EBO's AV server switches into its plaintext AV login mode once it
/// sees a `ClientHello` on IOTC channel 0, and then answers with a debug string
/// rather than a DTLS handshake: this firmware never completes a DTLS session,
/// so the probe is all that is needed.
///
/// ```text
///  0..12  handshake header: ClientHello (1), length 0x3f, message_seq 0,
///         fragment offset 0, fragment length 0x3f
/// 12..14  client version: DTLS 1.2 (fe fd)
/// 14..46  client random
///    46   session id length: 0
///    47   cookie length: 0
/// 48..52  cipher suites: 2 bytes, TLS_ECDHE_PSK_WITH_CHACHA20_POLY1305_SHA256
///    52   compression methods length: 1
///    53   null compression
/// 54..56  extensions length: 0x13
/// 56..75  supported_groups = x25519, ec_point_formats = uncompressed,
///         renegotiation_info = empty
/// ```
///
/// There is deliberately no DTLS record header around it: this is the message
/// exactly as the client has always put it on the wire, and what the firmware
/// reacts to.
const CLIENT_HELLO_PROBE: [u8; 75] = [
    0x01, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, // handshake header
    0xfe, 0xfd, // DTLS 1.2
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // client random
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, //
    0x00, // no session id
    0x00, // no cookie
    0x00, 0x02, 0xcc, 0xac, // one cipher suite: 0xccac
    0x01, 0x00, // one compression method: null
    0x00, 0x13, // 19 bytes of extensions
    0x00, 0x0a, 0x00, 0x04, 0x00, 0x02, 0x00, 0x1d, // supported_groups: x25519
    0x00, 0x0b, 0x00, 0x02, 0x01, 0x00, // ec_point_formats: uncompressed
    0xff, 0x01, 0x00, 0x01, 0x00, // renegotiation_info: empty
];

/// Where the client random sits inside [`CLIENT_HELLO_PROBE`].
const CLIENT_HELLO_RANDOM: std::ops::Range<usize> = 14..46;

/// Send the `DTLS` `ClientHello` probe that puts the robot's `AV` server into
/// plaintext login mode. Nothing waits for a reply; see [`CLIENT_HELLO_PROBE`].
///
/// # Errors
/// Returns an error if the IOTC datagram cannot be sent.
pub async fn send_client_hello_probe(sender: &IotcSender) -> Result<()> {
    let mut probe = CLIENT_HELLO_PROBE;
    crate::random::fill(&mut probe[CLIENT_HELLO_RANDOM]);
    sender.send_dtls(0, &probe).await
}

const CHANNEL_AUDIO: u8 = 0x03;
const CHANNEL_VIDEO: u8 = 0x05;

struct MediaChunk<'a> {
    kind: u8,
    seq: u16,
    total: u16,
    index: u16,
    data: &'a [u8],
    last: bool,
}

impl<'a> MediaChunk<'a> {
    fn parse(payload: &'a [u8]) -> Option<Self> {
        if payload.len() < 2 || payload[0] != 0x0c {
            return None;
        }
        let flags = payload[1];
        // Bit 3 of the flag selects the short (8-byte) media header or the
        // long (16-byte) one. Payload always starts 20 bytes into the media
        // header.
        let base = if flags & 0x08 == 0 { 16 } else { 24 };
        let media = payload.get(base..)?;
        if media.len() < 20 {
            return None;
        }
        let kind = media[0];
        if !matches!(kind, CHANNEL_AUDIO | CHANNEL_VIDEO | 0x07) {
            return None;
        }
        Some(Self {
            kind,
            seq: u16::from_le_bytes([media[2], media[3]]),
            total: u16::from_le_bytes([media[4], media[5]]),
            index: u16::from_le_bytes([media[6], media[7]]),
            data: &media[20..],
            last: flags & 0x01 == 1,
        })
    }
}

fn unix_millis() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| u32::try_from(d.as_millis()).unwrap_or(u32::MAX))
}

/// An AV channel with a completed login and stream-start sequence.
pub struct AvSession {
    sender: IotcSender,
    rx: IotcReceiver,
    av_seq: u32,
    io_seq: u16,
    seq_send_cmd1: u16,
    seq_send_cnt: u16,
    seq_recv_pkt0: u16,
    seq_recv_pkt1: u16,
    seq_recv_cmd2: u16,
    video: Vec<u8>,
    /// True while chunks of a video frame are being assembled.
    video_active: bool,
    /// Whether the frame being assembled is a keyframe.
    video_keyframe: bool,
    /// Expected sequence number of the next chunk of the current frame.
    video_seq: u16,
    /// True after a complete keyframe has been assembled. P-frames are only
    /// emitted while this holds; after packet loss we wait for a new keyframe.
    have_keyframe: bool,
}

impl AvSession {
    /// Log in and send the EBO stream-start `IOCtrl` sequence.
    ///
    /// `start_token` is the optional 1016-byte `0x9930` payload. Passing
    /// `None` skips that message, which is the preferred mode when the robot
    /// does not require cloud authorization.
    ///
    /// # Errors
    /// Returns an error if the AV login times out or the stream-start
    /// `IOCtrl` messages cannot be sent.
    pub async fn start(
        sender: IotcSender,
        mut rx: IotcReceiver,
        identity: &str,
        token: &str,
        start_token: Option<&[u8]>,
    ) -> Result<Self> {
        av_login(&sender, &mut rx, identity, token).await?;
        let mut session = Self {
            sender,
            rx,
            av_seq: 3,
            io_seq: 0,
            seq_send_cmd1: 0,
            seq_send_cnt: 0,
            seq_recv_pkt0: 0xffff,
            seq_recv_pkt1: 0xffff,
            seq_recv_cmd2: 1,
            video: Vec::new(),
            video_active: false,
            video_keyframe: false,
            video_seq: 0,
            have_keyframe: false,
        };
        session.send_start_sequence(start_token).await?;
        Ok(session)
    }

    /// Send an `AV` `IOCtrl` message.
    ///
    /// # Errors
    /// Returns an error if the IOTC packet cannot be sent.
    pub async fn send_io(&mut self, io_type: u32, data: &[u8]) -> Result<()> {
        let pkt = msg_iocontrol(io_type, data, self.av_seq, self.io_seq);
        self.av_seq = self.av_seq.wrapping_add(1);
        self.io_seq = self.io_seq.wrapping_add(1);
        self.sender.send_plain(0, &pkt).await
    }

    /// Wait for the next complete video or audio frame.
    ///
    /// # Errors
    /// Returns an error if the IOTC channel fails.
    pub async fn next_media(&mut self) -> Result<Media> {
        loop {
            let payload = self.rx.recv().await?;
            tracing::trace!(
                len = payload.len(),
                head = %hex::encode(&payload[..payload.len().min(32)]),
                "AV data RX"
            );
            if payload.len() < 2 {
                continue;
            }
            self.ack_av_control(&payload).await?;
            if let Some(media) = self.assemble_video(&payload).await {
                return Ok(media);
            }
            if let Some(media) = assemble_audio(&payload) {
                return Ok(media);
            }
            let magic = u16::from_le_bytes([payload[0], payload[1]]);
            if matches!(magic, 0x2100 | 0x7000 | 0x1000 | 0x000c | 0x0009) {
                tracing::trace!(magic = format!("0x{magic:04x}"), "AV control packet");
            }
        }
    }

    async fn send_start_sequence(&mut self, start_token: Option<&[u8]>) -> Result<()> {
        // The AV library does post-login setup for ~200 ms before the app's
        // first avSendIOCtrl; the robot drops the start sequence if it arrives
        // immediately after 0x2100.
        tokio::time::sleep(Duration::from_millis(200)).await;
        if let Some(token) = start_token {
            self.send_io(0x9930, token).await?;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.send_io(0x32a, &[0u8; 8]).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.send_io(0x1ff, &[0u8; 8]).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        self.send_io(0x9936, &[0u8; 8]).await?;
        tokio::time::sleep(Duration::from_millis(20)).await;
        // IOTYPE_USER_IPCAM_AUDIOSTART (listen-only)
        self.send_io(0x300, &[0u8; 8]).await?;
        self.send_av_heartbeat().await?;
        Ok(())
    }

    async fn assemble_video(&mut self, payload: &[u8]) -> Option<Media> {
        let chunk = MediaChunk::parse(payload)?;
        if chunk.kind == CHANNEL_AUDIO {
            return None;
        }
        tracing::trace!(
            len = payload.len(),
            kind = format!("0x{:02x}", chunk.kind),
            seq = chunk.seq,
            total = chunk.total,
            index = chunk.index,
            "AV video chunk"
        );
        let keyframe_chunk = chunk.kind == CHANNEL_VIDEO;
        let first_chunk = chunk.index == 0 || chunk.total == 1;

        if first_chunk {
            if self.video_active {
                // The previous frame never saw its last chunk: a packet was
                // lost. Drop it and wait for a keyframe.
                tracing::debug!("AV frame incomplete; waiting for keyframe");
                self.video.clear();
                self.video_active = false;
                self.have_keyframe = false;
            }
            if keyframe_chunk {
                self.video.clear();
                self.video_keyframe = true;
            } else if self.have_keyframe {
                self.video_keyframe = false;
            } else {
                return None;
            }
            self.video_active = true;
        } else {
            if !self.video_active {
                return None;
            }
            if chunk.seq != self.video_seq {
                tracing::debug!(
                    expected = self.video_seq,
                    got = chunk.seq,
                    "AV chunk sequence gap; waiting for keyframe"
                );
                self.video.clear();
                self.video_active = false;
                self.have_keyframe = false;
                return None;
            }
        }

        self.video.extend_from_slice(chunk.data);
        self.video_seq = chunk.seq.wrapping_add(1);
        if !chunk.last {
            return None;
        }

        // The last chunk carries the frame's sequence number; report it in
        // the Session25 counters as TUTK clients do.
        self.seq_recv_pkt0 = self.seq_recv_pkt1;
        self.seq_recv_pkt1 = chunk.seq;
        let now = unix_millis();
        if let Err(error) = self.send_ack_counters(now).await {
            tracing::debug!(%error, "AV counter send failed");
        }

        let data = std::mem::take(&mut self.video);
        let keyframe = self.video_keyframe;
        self.video_active = false;
        if data.len() <= 16 || !valid_frame_info(&data[data.len() - 16..]) {
            tracing::debug!("AV frame missing trailer");
            self.have_keyframe = false;
            return None;
        }
        let data = strip_frame_info(data);
        if keyframe {
            self.have_keyframe = true;
        }
        Some(Media::Video {
            data,
            codec: 0x50,
            keyframe,
        })
    }

    async fn ack_av_control(&mut self, payload: &[u8]) -> Result<()> {
        let now = unix_millis();
        match payload[0] {
            // Media chunks are acknowledged once the whole frame is complete.
            0x0c if MediaChunk::parse(payload).is_some() => {}
            0x0c => {
                if payload.len() >= 8 {
                    self.seq_recv_pkt0 = self.seq_recv_pkt1;
                    self.seq_recv_pkt1 = u16::from_le_bytes([payload[4], payload[5]]);
                }
                self.send_ack_counters(now).await?;
            }
            0x09 => {
                if payload.len() >= 14 {
                    self.seq_recv_cmd2 = u16::from_le_bytes([payload[12], payload[13]]);
                }
                self.send_ack_counters(now).await?;
            }
            0x0b => {
                let mut p = [0u8; 20];
                p[0] = 0x0b;
                p[2] = 0x0d;
                p[8..12].copy_from_slice(&now.to_le_bytes());
                p[12..14].copy_from_slice(&self.seq_recv_cmd2.to_le_bytes());
                p[14..16].copy_from_slice(&1u16.to_le_bytes());
                p[16..20].copy_from_slice(&0x32u32.to_le_bytes());
                self.sender.send_plain(0, &p).await?;
            }
            0x0a => {
                let mut p = [0u8; 16];
                p[0] = 0x0a;
                p[1] = 0x08;
                p[2] = 0x0d;
                p[4..6].copy_from_slice(&self.seq_send_cnt.to_le_bytes());
                self.seq_send_cnt = self.seq_send_cnt.wrapping_add(1);
                p[8..12].copy_from_slice(&now.to_le_bytes());
                p[12..14].copy_from_slice(&0x32u16.to_le_bytes());
                self.sender.send_plain(0, &p).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_ack_counters(&mut self, now: u32) -> Result<()> {
        let mut p = [0u8; 24];
        p[0] = 0x09;
        p[2] = 0x0d;
        p[4..6].copy_from_slice(&self.seq_send_cmd1.to_le_bytes());
        self.seq_send_cmd1 = self.seq_send_cmd1.wrapping_add(1);
        p[8..10].copy_from_slice(&self.seq_recv_pkt0.to_le_bytes());
        p[10..12].copy_from_slice(&self.seq_recv_pkt1.to_le_bytes());
        p[12..14].copy_from_slice(&self.seq_recv_cmd2.to_le_bytes());
        p[18..20].copy_from_slice(&self.seq_send_cnt.to_le_bytes());
        self.seq_send_cnt = self.seq_send_cnt.wrapping_add(1);
        p[20..22].copy_from_slice(
            &u16::try_from(now & 0xffff)
                .expect("timestamp")
                .to_le_bytes(),
        );
        self.sender.send_plain(0, &p).await
    }

    async fn send_av_heartbeat(&self) -> Result<()> {
        let now = unix_millis();
        let mut p = [0u8; 16];
        p[0] = 0x0a;
        p[1] = 0x08;
        p[2] = 0x0d;
        p[4] = 0x01;
        p[8..12].copy_from_slice(&now.to_le_bytes());
        p[12] = 0x32;
        self.sender.send_plain(0, &p).await
    }
}

async fn av_login(
    sender: &IotcSender,
    rx: &mut IotcReceiver,
    identity: &str,
    token: &str,
) -> Result<()> {
    let random = crate::random::bytes::<8>();
    let pkt1 = msg_av_login(0x0000, 570, 0x0001, random, identity, token);
    let mut random2 = random;
    random2[0] = random2[0].wrapping_add(1);
    let pkt2 = msg_av_login(0x2000, 572, 0x0000, random2, identity, token);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let mut last_send = tokio::time::Instant::now() - Duration::from_secs(3);
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("AV login timed out");
        }
        if now.duration_since(last_send) >= Duration::from_secs(2) {
            tracing::trace!(len = pkt1.len(), "AV login packet 1");
            sender.send_plain(0, &pkt1).await?;
            tokio::time::sleep(Duration::from_millis(10)).await;
            tracing::trace!(len = pkt2.len(), "AV login packet 2");
            sender.send_plain(0, &pkt2).await?;
            last_send = now;
        }
        let wait = (deadline - now).min(Duration::from_millis(200));
        let got = timeout(wait, rx.recv()).await;
        let payload = match got {
            Ok(Ok(p)) => p,
            Ok(Err(e)) => return Err(e),
            Err(_) => continue,
        };
        if payload.len() >= 2 && u16::from_le_bytes([payload[0], payload[1]]) == 0x2100 {
            tracing::debug!(len = payload.len(), hex = %hex::encode(&payload), "AV login accepted");
            return Ok(());
        }
        tracing::trace!(
            len = payload.len(),
            head = %hex::encode(&payload[..payload.len().min(16)]),
            "AV packet before login response"
        );
    }
}

/// Build a `TUTK` `AV` `IOCtrl` packet.
fn msg_iocontrol(io_type: u32, data: &[u8], av_seq: u32, io_seq: u16) -> Vec<u8> {
    let mut b = vec![0u8; 40 + data.len()];
    b[0..2].copy_from_slice(&0x000cu16.to_le_bytes());
    b[2..4].copy_from_slice(&0x000du16.to_le_bytes());
    b[4..8].copy_from_slice(&av_seq.to_le_bytes());
    b[16..18].copy_from_slice(&0x7000u16.to_le_bytes());
    b[18..20].copy_from_slice(&io_seq.to_le_bytes());
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[24..28].copy_from_slice(
        &u32::try_from(data.len() + 4)
            .expect("IOCtrl payload fits in u32")
            .to_le_bytes(),
    );
    b[28..32].copy_from_slice(&u32::from(io_seq).to_le_bytes());
    b[36..40].copy_from_slice(&io_type.to_le_bytes());
    b[40..].copy_from_slice(data);
    b
}

/// Build a TUTK AV login packet.
fn msg_av_login(
    magic: u16,
    size: usize,
    flags: u16,
    random_id: [u8; 8],
    identity: &str,
    token: &str,
) -> Vec<u8> {
    let mut b = vec![0u8; size];
    b[0..2].copy_from_slice(&magic.to_le_bytes());
    b[2..4].copy_from_slice(&0x000du16.to_le_bytes());
    b[16..18].copy_from_slice(
        &u16::try_from(size - 24)
            .expect("AV login payload fits in u16")
            .to_le_bytes(),
    );
    b[18..20].copy_from_slice(&flags.to_le_bytes());
    b[20..28].copy_from_slice(&random_id);
    let n = identity.len().min(256);
    b[24..24 + n].copy_from_slice(&identity.as_bytes()[..n]);
    // EBO firmware expects SHA-256(token) at +281, preceded by a zero byte,
    // not the plaintext token used by other TUTK cameras.
    let digest = Sha256::digest(token.as_bytes());
    b[281..313].copy_from_slice(&digest);
    // Capability/security fields observed in the working bridge's login.
    b[538..542].copy_from_slice(&1u32.to_le_bytes());
    b[542..546].copy_from_slice(&4u32.to_le_bytes());
    b[546..550].copy_from_slice(&0x001f_07fb_u32.to_le_bytes());
    b[560..562].copy_from_slice(&3u16.to_le_bytes());
    b[562..564].copy_from_slice(&1u16.to_le_bytes());
    b[566..570].copy_from_slice(&1u32.to_le_bytes());
    b
}

fn assemble_audio(payload: &[u8]) -> Option<Media> {
    if payload.len() <= 36 + 16 || payload[0] != 0x0c || !matches!(payload[16], 0x03) {
        return None;
    }
    let fi = &payload[payload.len() - 16..];
    if !is_audio_codec(fi[0]) {
        return None;
    }
    Some(Media::Audio {
        data: payload[36..payload.len() - 16].to_vec(),
        codec: fi[0],
        flags: fi[2],
    })
}

fn valid_frame_info(fi: &[u8]) -> bool {
    // EBO frame-info trailer, observed on the wire:
    //   50 00 00 00 01 00 01 00 ...   keyframe
    //   50 00 00 00 02 00 01 00 ...   P-frame
    // Byte 4 is the frame type (it is not always 1), so only the stable
    // structural fields are checked.
    fi.len() >= 16 && is_video_codec(fi[0]) && fi[1] == 0 && fi[3] == 0 && fi[4] <= 2 && fi[6] == 1
}

fn strip_frame_info(mut data: Vec<u8>) -> Vec<u8> {
    // The EBO appends a 16-byte frame-info trailer (codec at offset 0).
    if data.len() > 16 && valid_frame_info(&data[data.len() - 16..]) {
        data.truncate(data.len() - 16);
    }
    data
}

fn is_video_codec(codec: u8) -> bool {
    (0x4c..=0x50).contains(&codec)
}

fn is_audio_codec(codec: u8) -> bool {
    (0x86..=0x92).contains(&codec)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn client_hello_probe_layout() {
        let mut a = CLIENT_HELLO_PROBE;
        crate::random::fill(&mut a[CLIENT_HELLO_RANDOM]);
        let mut b = CLIENT_HELLO_PROBE;
        crate::random::fill(&mut b[CLIENT_HELLO_RANDOM]);

        // Byte-for-byte the message the client has always sent, except for the
        // random: handshake header, DTLS 1.2, cipher 0xccac, 19 bytes of
        // extensions, and no record header (byte 0 is ClientHello, not 0x16).
        assert_eq!(a.len(), 75);
        assert_eq!(&a[..14], &[
            0x01, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0xfe, 0xfd,
        ]);
        assert_eq!(
            hex::encode(&a[46..]),
            "00000002ccac01000013000a00040002001d000b00020100ff01000100"
        );
        assert_eq!(&a[..14], &b[..14]);
        assert_eq!(&a[46..], &b[46..]);
        assert_ne!(
            a[CLIENT_HELLO_RANDOM], b[CLIENT_HELLO_RANDOM],
            "each probe must carry a fresh random"
        );
        assert_ne!(a[CLIENT_HELLO_RANDOM], [0u8; 32]);
    }

    #[test]
    fn iocontrol_layout() {
        let p = msg_iocontrol(0x1ff, &[0; 8], 7, 3);
        assert_eq!(p.len(), 40 + 8);
        assert_eq!(u16::from_le_bytes([p[16], p[17]]), 0x7000);
        assert_eq!(u32::from_le_bytes([p[24], p[25], p[26], p[27]]), 12);
        assert_eq!(u32::from_le_bytes([p[4], p[5], p[6], p[7]]), 7);
        assert_eq!(u16::from_le_bytes([p[18], p[19]]), 3);
        assert_eq!(u32::from_le_bytes([p[28], p[29], p[30], p[31]]), 3);
        assert_eq!(u32::from_le_bytes([p[36], p[37], p[38], p[39]]), 0x1ff);
    }

    #[test]
    fn audio_packet_payload() {
        let mut p = vec![0u8; 36 + 4 + 16];
        p[0] = 0x0c;
        p[16] = 0x03;
        p[36..40].copy_from_slice(&[0xd5, 0x55, 0xd5, 0x55]);
        let fi = &mut p[40..56];
        fi[0] = 0x8a;
        fi[2] = 0x02;
        match assemble_audio(&p).expect("audio") {
            Media::Audio { data, codec, flags } => {
                assert_eq!(data, [0xd5, 0x55, 0xd5, 0x55]);
                assert_eq!(codec, 0x8a);
                assert_eq!(flags, 0x02);
            }
            Media::Video { .. } => panic!("unexpected video frame"),
        }
    }

    #[test]
    fn media_chunk_short_header() {
        let mut p = vec![0u8; 44];
        p[0] = 0x0c;
        p[1] = 0x01;
        p[16] = 0x07;
        p[18..20].copy_from_slice(&42u16.to_le_bytes());
        p[20..22].copy_from_slice(&1u16.to_le_bytes());
        p[22..24].copy_from_slice(&16u16.to_le_bytes());
        p[36..44].copy_from_slice(b"video123");
        let c = MediaChunk::parse(&p).expect("video chunk");
        assert_eq!(c.kind, 0x07);
        assert_eq!(c.seq, 42);
        assert_eq!(c.total, 1);
        assert_eq!(c.index, 16);
        assert_eq!(c.data, b"video123");
        assert!(c.last);
    }

    #[test]
    fn media_chunk_long_header() {
        let mut p = vec![0u8; 52];
        p[0] = 0x0c;
        p[1] = 0x09;
        p[24] = 0x05;
        p[26..28].copy_from_slice(&100u16.to_le_bytes());
        p[28..30].copy_from_slice(&32u16.to_le_bytes());
        p[30..32].copy_from_slice(&7u16.to_le_bytes());
        p[44..52].copy_from_slice(b"abcdefgh");
        let c = MediaChunk::parse(&p).expect("long-header chunk");
        assert_eq!(c.kind, 0x05);
        assert_eq!(c.seq, 100);
        assert_eq!(c.total, 32);
        assert_eq!(c.index, 7);
        assert_eq!(c.data, b"abcdefgh");
        assert!(c.last);
    }

    #[test]
    fn frame_info_validation() {
        let keyframe: [u8; 16] = [
            0x50, 0, 0, 0, 0x01, 0, 0x01, 0, 0xe7, 0x01, 0, 0, 0x92, 0x4b, 0x10, 0,
        ];
        let pframe: [u8; 16] = [
            0x50, 0, 0, 0, 0x02, 0, 0x01, 0, 0xe8, 0x01, 0, 0, 0xb3, 0x4b, 0x10, 0,
        ];
        assert!(valid_frame_info(&keyframe));
        assert!(valid_frame_info(&pframe));
        let mut audio = keyframe;
        audio[0] = 0x8a;
        assert!(!valid_frame_info(&audio));
        assert!(!valid_frame_info(&[0u8; 16]));
    }

    #[test]
    fn login_layout() {
        let p = msg_av_login(0x2000, 572, 0, [1, 2, 3, 4, 5, 6, 7, 8], "acct", "tok");
        assert_eq!(p.len(), 572);
        assert_eq!(u16::from_le_bytes([p[0], p[1]]), 0x2000);
        assert_eq!(&p[24..28], b"acct");
        let digest = Sha256::digest(b"tok");
        assert_eq!(&p[281..313], &digest[..]);
    }
}
