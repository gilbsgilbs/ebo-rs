//! `TUTK` `AV` channel: login, `IOCtrl` and media frame reassembly.
//!
//! The EBO SE uses TUTK's plaintext AV path. After the AV login the robot
//! sends media packets with an 8-byte or 16-byte header (flag bit 3), followed
//! by a chunk header and payload. A media frame may span several chunks; its
//! last 16 bytes are the frame-info trailer. Audio and video share the chunk
//! sequence counter. The robot resends a chunk that an acknowledgement reports as
//! missing. If it does not come, the client drops the frame and waits for the next
//! keyframe rather than emitting video a decoder cannot use.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Result, bail};
use sha2::{Digest, Sha256};
use tokio::time::{Instant, timeout};

use super::iotc::{CHANNEL_SPEAKER, IotcReceiver, IotcSender};
use crate::quality::Level;

/// Video/audio data ready for the application.
#[derive(Debug, Clone)]
pub enum Media {
    /// Annex-B H.264/H.265 access unit.
    Video {
        data: Vec<u8>,
        codec: u8,
        keyframe: bool,
        /// Milliseconds since the robot's timestamp. Both clocks differ, so only
        /// changes have a meaning.
        delay: u32,
    },
    /// Compressed audio frame (G.711 on the EBO SE).
    Audio { data: Vec<u8>, codec: u8, flags: u8 },
}

/// Counters for one session's media, as the robot numbered it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamStats {
    pub video_frames: u64,
    pub video_bytes: u64,
    /// Frames the robot sent that never arrived complete, counted from the
    /// frame-info trailer's own numbering.
    pub video_lost: u64,
    pub keyframes: u64,
    /// Times the assembler dropped back to waiting for a keyframe.
    pub resyncs: u64,
    pub audio_frames: u64,
    pub audio_bytes: u64,
}

impl StreamStats {
    /// Difference from an earlier snapshot, for per-window rates.
    #[must_use]
    pub fn since(self, earlier: Self) -> Self {
        Self {
            video_frames: self.video_frames.saturating_sub(earlier.video_frames),
            video_bytes: self.video_bytes.saturating_sub(earlier.video_bytes),
            video_lost: self.video_lost.saturating_sub(earlier.video_lost),
            keyframes: self.keyframes.saturating_sub(earlier.keyframes),
            resyncs: self.resyncs.saturating_sub(earlier.resyncs),
            audio_frames: self.audio_frames.saturating_sub(earlier.audio_frames),
            audio_bytes: self.audio_bytes.saturating_sub(earlier.audio_bytes),
        }
    }

    /// Frames sent by the robot: those that arrived plus those that did not.
    #[must_use]
    pub fn video_sent(self) -> u64 {
        self.video_frames + self.video_lost
    }

    /// Share of the robot's video frames that never arrived, in percent.
    #[must_use]
    pub fn loss_percent(self) -> u64 {
        match self.video_sent() {
            0 => 0,
            sent => self.video_lost * 100 / sent,
        }
    }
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
// The byte table is laid out one wire field per line.
#[rustfmt::skip]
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
/// Keyframe chunks; `CHANNEL_VIDEO_DELTA` carries the P-frames between them.
const CHANNEL_VIDEO: u8 = 0x05;
const CHANNEL_VIDEO_DELTA: u8 = 0x07;

/// `IOTYPE_USER_IPCAM_START`, also used as the AV keepalive.
const IOTYPE_IPCAM_START: u32 = 0x1ff;
/// `IOTYPE_USER_IPCAM_STOP`.
const IOTYPE_IPCAM_STOP: u32 = 0x2ff;
/// `IOTYPE_USER_IPCAM_AUDIOSTART` (listen-only).
const IOTYPE_AUDIO_START: u32 = 0x300;
/// `IOTYPE_USER_IPCAM_AUDIOSTOP`.
const IOTYPE_AUDIO_STOP: u32 = 0x301;
const IOTYPE_SPEAKER_START: u32 = 0x350;
const IOTYPE_SPEAKER_STOP: u32 = 0x351;
/// EBO user-auth token message; see [`crate::ebo::start_token`].
const IOTYPE_EBO_USER_AUTH: u32 = 0x9930;
/// Marks an `IOCtrl` packet: `0x7000` from this client and on a reply,
/// `0x1000` on one the robot sends unasked.
const IOCTRL_MAGIC: u16 = 0x7000;
const IOCTRL_MAGIC_UNSOLICITED: u16 = 0x1000;
/// EBO stream-start messages, observed in the ROLA app's start sequence.
const IOTYPE_EBO_STREAM_SETUP: u32 = 0x32a;
const IOTYPE_EBO_STREAM_GO: u32 = 0x9936;

/// EBO stream-quality control, new generation: set, set reply, get, get
/// reply. The legacy pair is `0x9906`/`0x9908`.
pub const IOTYPE_QUALITY_SET: u32 = 0x990a;
pub const IOTYPE_QUALITY_SET_REPLY: u32 = 0x990b;
pub const IOTYPE_QUALITY_GET: u32 = 0x990c;
pub const IOTYPE_QUALITY_GET_REPLY: u32 = 0x990d;

/// The robot's view of the stream, from a quality get or set reply: what the
/// client asked for, what the robot is sending, and how it answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Quality {
    pub user_channel: i32,
    pub user_bitrate: i32,
    pub ipc_channel: i32,
    pub ipc_bitrate: i32,
    pub result: i32,
    pub fail_reasons: i32,
    pub resp_type: i32,
}

impl Quality {
    /// Read the 28-byte reply: seven little-endian `i32`.
    #[must_use]
    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut field = data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(i32::from_le_bytes);
        Some(Self {
            user_channel: field.next()?,
            user_bitrate: field.next()?,
            ipc_channel: field.next()?,
            ipc_bitrate: field.next()?,
            result: field.next()?,
            fail_reasons: field.next()?,
            resp_type: field.next()?,
        })
    }

    /// Whether the robot is sending something other than what was asked for.
    #[must_use]
    pub fn switched(self) -> bool {
        self.ipc_channel != self.user_channel || self.ipc_bitrate != self.user_bitrate
    }
}

/// EBO encoder selection, the ids behind the app's own encoder dialog: set,
/// set reply, get, get reply.
pub const IOTYPE_ENCODING_SET: u32 = 0x9960;
pub const IOTYPE_ENCODING_SET_REPLY: u32 = 0x9961;
pub const IOTYPE_ENCODING_GET: u32 = 0x9962;
pub const IOTYPE_ENCODING_GET_REPLY: u32 = 0x9963;

/// Which encoder the robot is using, from an encoding get or set reply.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Encoding {
    /// 0 is H264 and 1 is H265, which is not the trailer's codec numbering.
    pub encode_type: i32,
    pub result: i32,
}

impl Encoding {
    /// Read the 12-byte reply: three little-endian `i32`, the last unused.
    #[must_use]
    pub fn decode(data: &[u8]) -> Option<Self> {
        let mut field = data
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(i32::from_le_bytes);
        Some(Self {
            encode_type: field.next()?,
            result: field.next()?,
        })
    }

    /// The codec id the frame trailer carries for this encoder.
    #[must_use]
    pub fn codec(self) -> u8 {
        if self.encode_type == 0 { 0x4e } else { 0x50 }
    }
}

/// Payload of an encoding set: the type, then eight zero bytes.
#[must_use]
pub fn encoding_set_payload(encode_type: i32) -> [u8; 12] {
    let mut payload = [0u8; 12];
    payload[0..4].copy_from_slice(&encode_type.to_le_bytes());
    payload
}

/// Payload of a quality set: channel, bitrate, then 1.
#[must_use]
pub fn quality_set_payload(channel: i32, bitrate: i32) -> [u8; 12] {
    let mut payload = [0u8; 12];
    payload[0..4].copy_from_slice(&channel.to_le_bytes());
    payload[4..8].copy_from_slice(&bitrate.to_le_bytes());
    payload[8..12].copy_from_slice(&1i32.to_le_bytes());
    payload
}

/// How long to wait for the first video frame before re-sending the
/// stream-start sequence, and how many times to try.
const START_RETRY_AFTER: Duration = Duration::from_secs(3);
const START_ATTEMPTS: u32 = 4;

/// What an AV session produces: media, or the robot's reply to an `IOCtrl`.
#[derive(Debug, Clone)]
pub enum AvEvent {
    Media(Media),
    IoCtrl { io_type: u32, data: Vec<u8> },
}

/// Read an inbound `IOCtrl`: [`msg_iocontrol`]'s layout. Media chunks share
/// the `0x0c` header, so the marker at `[16..18]` is what separates them --
/// without it, a chunk whose media kind is unknown reads as a huge `IOCtrl`.
fn parse_ioctrl(payload: &[u8]) -> Option<(u32, &[u8])> {
    // Flags bit 3 marks a long media header, never an IOCtrl.
    if payload.len() < 40 || payload[0] != 0x0c || payload[1] & 0x08 != 0 {
        return None;
    }
    let marker = u16::from_le_bytes([payload[16], payload[17]]);
    if marker != IOCTRL_MAGIC && marker != IOCTRL_MAGIC_UNSOLICITED {
        return None;
    }
    let declared = usize::try_from(u32::from_le_bytes(payload[24..28].try_into().ok()?)).ok()?;
    let body = payload.get(40..40 + declared.checked_sub(4)?)?;
    let io_type = u32::from_le_bytes(payload[36..40].try_into().ok()?);
    Some((io_type, body))
}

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
        // Bit 3 of the flags selects the media header's size: the short form
        // puts the media header at +16, the long form at +24. Either way the
        // frame data starts 20 bytes into the media header, so at +36 or +44.
        let base = if flags & 0x08 == 0 { 16 } else { 24 };
        let media = payload.get(base..)?;
        if media.len() < 20 {
            return None;
        }
        // A resent chunk has the next even number for its kind.
        let kind = match media[0] {
            kind @ (4 | 6 | 8) => kind - 1,
            kind => kind,
        };
        if !matches!(kind, CHANNEL_AUDIO | CHANNEL_VIDEO | CHANNEL_VIDEO_DELTA) {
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

/// The low 32 bits of the time in milliseconds, as the protocol's timestamps.
fn unix_millis() -> u32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| {
            u32::try_from(d.as_millis() & u128::from(u32::MAX)).unwrap_or_default()
        })
}

/// The state of the robot's video feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoFeed {
    /// The client stopped it.
    Off,
    /// The stream-start sequence is sent and no frame has arrived yet.
    Starting,
    On,
}

/// An AV channel with a completed login and stream-start sequence.
pub struct AvSession {
    sender: IotcSender,
    rx: IotcReceiver,
    av_seq: u32,
    io_seq: u16,
    seq_send_cmd1: u16,
    seq_send_cnt: u16,
    chunks: ChunkQueue,
    probe: Probe,
    seq_recv_cmd2: u16,
    video: VideoAssembler,
    /// The optional `0x9930` payload, kept so the start sequence can be
    /// re-sent verbatim.
    start_token: Option<Vec<u8>>,
    start_sent_at: Instant,
    start_attempts: u32,
    /// False once the client has muted the feed, so a stream-start re-send
    /// does not quietly turn the microphone back on.
    audio_wanted: bool,
    feed: VideoFeed,
    stats: StreamStats,
    /// Set once the "no video" warning has been emitted, so it is said once.
    reported_no_video: bool,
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
            chunks: ChunkQueue::default(),
            probe: Probe::default(),
            seq_recv_cmd2: 1,
            video: VideoAssembler::default(),
            start_token: start_token.map(<[u8]>::to_vec),
            start_sent_at: Instant::now(),
            start_attempts: 0,
            audio_wanted: true,
            feed: VideoFeed::Starting,
            stats: StreamStats::default(),
            reported_no_video: false,
        };
        // The AV library does post-login setup for ~200 ms before the app's
        // first avSendIOCtrl; the robot drops the start sequence if it arrives
        // immediately after 0x2100.
        tokio::time::sleep(Duration::from_millis(200)).await;
        session.send_start_sequence().await?;
        Ok(session)
    }

    /// Re-send the stream-start sequence when no video has arrived yet.
    ///
    /// The sequence is five unacknowledged `IOCtrl` messages over UDP: losing
    /// one silently costs the whole session its video, while audio and status
    /// keep working, so a client that only sends it once is relying on luck.
    ///
    /// # Errors
    /// Returns an error if the IOTC packets cannot be sent.
    pub async fn resend_start_if_no_video(&mut self) -> Result<()> {
        if self.feed != VideoFeed::Starting || self.start_sent_at.elapsed() < START_RETRY_AFTER {
            return Ok(());
        }
        if self.start_attempts >= START_ATTEMPTS {
            // Say so once. Otherwise this looks like a working session that
            // happens to carry no picture.
            if !self.reported_no_video {
                self.reported_no_video = true;
                tracing::warn!(
                    attempts = self.start_attempts,
                    "the robot accepted the session but sent no video"
                );
            }
            return Ok(());
        }
        tracing::warn!(
            attempt = self.start_attempts + 1,
            "no video yet; re-sending the stream-start sequence"
        );
        self.send_start_sequence().await
    }

    /// Stop the streams and close the robot's session.
    ///
    /// # Errors
    /// Returns an error if the IOTC packets cannot be sent.
    pub async fn stop(&mut self) -> Result<()> {
        self.send_io(IOTYPE_AUDIO_STOP, &[0u8; 8]).await?;
        self.send_io(IOTYPE_IPCAM_STOP, &[0u8; 8]).await?;
        self.sender.close().await
    }

    /// Start or stop the robot's audio feed.
    ///
    /// # Errors
    /// Returns an error if the `IOCtrl` cannot be sent.
    pub async fn audio(&mut self, on: bool) -> Result<()> {
        self.audio_wanted = on;
        let io_type = if on {
            IOTYPE_AUDIO_START
        } else {
            IOTYPE_AUDIO_STOP
        };
        self.send_io(io_type, &[0u8; 8]).await
    }

    /// Ask the robot to open or close its speaker.
    ///
    /// # Errors
    /// Returns an error if the `IOCtrl` cannot be sent.
    pub async fn speaker(&mut self, on: bool) -> Result<()> {
        let io_type = if on {
            IOTYPE_SPEAKER_START
        } else {
            IOTYPE_SPEAKER_STOP
        };
        let channel = u64::from(CHANNEL_SPEAKER).to_le_bytes();
        self.send_io(io_type, &channel).await
    }

    /// Set the quality of the video.
    ///
    /// # Errors
    /// Returns an error if the `IOCtrl` cannot be sent.
    pub async fn quality(&mut self, level: Level) -> Result<()> {
        let (channel, bitrate) = level.pair();
        self.send_io(IOTYPE_QUALITY_SET, &quality_set_payload(channel, bitrate))
            .await
    }

    /// Start or stop the robot's video feed. Status and control keep flowing
    /// while it is stopped.
    ///
    /// # Errors
    /// Returns an error if the `IOCtrl` cannot be sent.
    pub async fn video(&mut self, on: bool) -> Result<()> {
        if on {
            // The robot numbers frames while the feed is stopped, and the ones
            // still in flight would pass for the restarted feed.
            self.video = VideoAssembler {
                lost: self.video.lost,
                resyncs: self.video.resyncs,
                ..VideoAssembler::default()
            };
            self.feed = VideoFeed::Starting;
            self.start_attempts = 0;
            self.send_start_sequence().await
        } else {
            self.feed = VideoFeed::Off;
            self.send_io(IOTYPE_IPCAM_STOP, &[0u8; 8]).await
        }
    }

    /// Media counters for this session.
    #[must_use]
    pub fn stats(&self) -> StreamStats {
        StreamStats {
            video_lost: self.video.lost,
            resyncs: self.video.resyncs,
            ..self.stats
        }
    }

    /// Send the periodic AV keepalive, unless the video feed is stopped.
    ///
    /// # Errors
    /// Returns an error if the IOTC packet cannot be sent.
    pub async fn keepalive(&mut self) -> Result<()> {
        if self.feed != VideoFeed::Off {
            self.send_io(IOTYPE_IPCAM_START, &[0u8; 8]).await?;
        }
        Ok(())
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
    pub async fn next_event(&mut self) -> Result<AvEvent> {
        loop {
            while let Some(packet) = self.chunks.pop() {
                if let Some(chunk) = MediaChunk::parse(&packet)
                    && let Some(media) = self.handle_chunk(&chunk)
                {
                    return Ok(AvEvent::Media(media));
                }
            }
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
            if let Some(chunk) = MediaChunk::parse(&payload) {
                let seq = chunk.seq;
                self.chunks.push(seq, payload);
                self.send_ack_counters(unix_millis()).await?;
                continue;
            }
            if let Some((io_type, data)) = parse_ioctrl(&payload) {
                return Ok(AvEvent::IoCtrl {
                    io_type,
                    data: data.to_vec(),
                });
            }
            if payload[0] == 0x0c && payload.get(16) != Some(&PARITY) {
                tracing::debug!(
                    len = payload.len(),
                    payload = %hex::encode(&payload[..payload.len().min(64)]),
                    "AV data packet this client does not parse"
                );
            }
            let magic = u16::from_le_bytes([payload[0], payload[1]]);
            if matches!(magic, 0x2100 | 0x7000 | 0x1000 | 0x000c | 0x0009) {
                tracing::trace!(magic = format!("0x{magic:04x}"), "AV control packet");
            }
        }
    }

    async fn send_start_sequence(&mut self) -> Result<()> {
        const GAP: Duration = Duration::from_millis(20);

        self.start_attempts += 1;
        self.start_sent_at = Instant::now();

        if let Some(token) = self.start_token.clone() {
            self.send_io(IOTYPE_EBO_USER_AUTH, &token).await?;
            tokio::time::sleep(GAP).await;
        }
        self.send_io(IOTYPE_EBO_STREAM_SETUP, &[0u8; 8]).await?;
        tokio::time::sleep(GAP).await;
        self.send_io(IOTYPE_IPCAM_START, &[0u8; 8]).await?;
        tokio::time::sleep(GAP).await;
        self.send_io(IOTYPE_EBO_STREAM_GO, &[0u8; 8]).await?;
        if self.audio_wanted {
            tokio::time::sleep(GAP).await;
            self.send_io(IOTYPE_AUDIO_START, &[0u8; 8]).await?;
        }
        self.send_av_heartbeat().await?;
        Ok(())
    }

    /// Handle one media chunk: audio frames arrive whole, video is
    /// reassembled across chunks.
    fn handle_chunk(&mut self, chunk: &MediaChunk<'_>) -> Option<Media> {
        if chunk.kind == CHANNEL_AUDIO {
            let audio = audio_frame(chunk);
            if let Some(Media::Audio { data, .. }) = &audio {
                self.stats.audio_frames += 1;
                self.stats.audio_bytes += data.len() as u64;
            }
            return audio;
        }
        tracing::trace!(
            kind = format!("0x{:02x}", chunk.kind),
            seq = chunk.seq,
            total = chunk.total,
            index = chunk.index,
            "AV video chunk"
        );
        let media = self.video.push(chunk);
        if let Some(Media::Video { data, keyframe, .. }) = &media {
            // Frames already in flight arrive after a stop.
            if self.feed == VideoFeed::Starting {
                self.feed = VideoFeed::On;
            }
            self.stats.video_frames += 1;
            self.stats.video_bytes += data.len() as u64;
            self.stats.keyframes += u64::from(*keyframe);
        }
        media
    }

    async fn ack_av_control(&mut self, payload: &[u8]) -> Result<()> {
        let now = unix_millis();
        if payload[0] != PROBE_REPLY {
            self.probe.received += 1;
            if payload[1] & 0x08 != 0 && payload.len() >= 16 {
                let reply = self.probe.answer(payload);
                self.sender.send_plain(0, &reply).await?;
            }
        }
        match payload[0] {
            // `next_event` acknowledges the media chunks.
            0x0c if MediaChunk::parse(payload).is_some() => {}
            0x0c => {
                self.send_ack_counters(now).await?;
            }
            0x09 => {
                if payload.len() >= 14 {
                    self.seq_recv_cmd2 = u16::from_le_bytes([payload[12], payload[13]]);
                }
                self.send_ack_counters(now).await?;
            }
            _ => {}
        }
        Ok(())
    }

    async fn send_ack_counters(&mut self, now: u32) -> Result<()> {
        let missing = self.chunks.missing();
        let mut p = vec![0u8; 22];
        p[0] = 0x09;
        p[2] = 0x0d;
        p[4..6].copy_from_slice(&self.seq_send_cmd1.to_le_bytes());
        self.seq_send_cmd1 = self.seq_send_cmd1.wrapping_add(1);
        p[8..10].copy_from_slice(&self.chunks.next.wrapping_sub(1).to_le_bytes());
        p[10..12].copy_from_slice(&self.chunks.last().to_le_bytes());
        p[12..14].copy_from_slice(&self.seq_recv_cmd2.to_le_bytes());
        p[14..16].copy_from_slice(&u16::try_from(missing.len())?.to_le_bytes());
        p[18..20].copy_from_slice(&self.seq_send_cnt.to_le_bytes());
        self.seq_send_cnt = self.seq_send_cnt.wrapping_add(1);
        // The low 16 bits of the timestamp, which is what this field holds.
        p[20..22].copy_from_slice(&now.to_le_bytes()[..2]);
        p.extend(missing.iter().flat_map(|offset| offset.to_le_bytes()));
        p.resize(p.len().max(24), 0);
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
    b[16..18].copy_from_slice(&IOCTRL_MAGIC.to_le_bytes());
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
    // The identity field starts at +24 and so overwrites the last four bytes of
    // the random id written just above. That is what the working login does, and
    // it is hardware-validated, so the overlap is deliberate rather than a bug.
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

/// A complete audio frame from one chunk.
///
/// Audio frames are small enough that the EBO never splits them, and reading
/// the payload out of the parsed chunk makes this work for both the short and
/// the long media header.
fn audio_frame(chunk: &MediaChunk<'_>) -> Option<Media> {
    if chunk.data.len() <= FRAME_INFO_LEN {
        return None;
    }
    let (data, info) = chunk.data.split_at(chunk.data.len() - FRAME_INFO_LEN);
    if !is_audio_codec(info[0]) {
        return None;
    }
    Some(Media::Audio {
        data: data.to_vec(),
        codec: info[0],
        flags: info[2],
    })
}

/// Length of the per-frame trailer the EBO appends to media payloads.
const FRAME_INFO_LEN: usize = 16;
/// Offset of the trailer's frame counter, which increments by one per frame
/// and wraps at [`FRAME_WRAP`]. `[12..16]` holds a millisecond timestamp.
const FRAME_NUMBER_AT: usize = 8;

/// The robot's frame counter wraps here, as the app's own decoder assumes.
/// Without the modulo every wrap reads as four billion missing frames.
const FRAME_WRAP: u32 = 512;

fn frame_number(fi: &[u8]) -> u32 {
    let bytes: [u8; 4] = fi[FRAME_NUMBER_AT..FRAME_NUMBER_AT + 4]
        .try_into()
        .unwrap_or([0; 4]);
    u32::from_le_bytes(bytes)
}

/// Kind of the Reed-Solomon parity packets. Resent chunks make them unnecessary.
const PARITY: u8 = 0x0c;

const PROBE_REPLY: u8 = 0x0b;

/// Answers the probes with which the robot measures the round trip and the
/// loss. It resends a chunk after the round trip it measured.
#[derive(Default)]
struct Probe {
    /// The robot's packet number at the last probe.
    packet: u16,
    /// Packets received since.
    received: u32,
}

impl Probe {
    fn answer(&mut self, probe: &[u8]) -> [u8; 20] {
        let packet = u16::from_le_bytes([probe[4], probe[5]]);
        let sent = packet.wrapping_sub(self.packet);
        let received = u16::try_from(self.received).unwrap_or(u16::MAX).min(sent);
        *self = Self {
            packet,
            received: 0,
        };
        let lost = 100 * u32::from(sent - received) / u32::from(sent.max(1));
        let mut p = [0u8; 20];
        p[0] = PROBE_REPLY;
        p[2] = 0x0d;
        p[8..10].copy_from_slice(&probe[8..10]);
        p[10..12].copy_from_slice(&sent.to_le_bytes());
        p[12..14].copy_from_slice(&received.to_le_bytes());
        p[14..16].copy_from_slice(&lost.to_le_bytes()[..2]);
        p
    }
}

/// How long a missing chunk holds back the ones after it.
const RESEND_TIMEOUT: Duration = Duration::from_secs(1);

/// The most missing chunks an acknowledgement lists.
const MAX_MISSING: usize = 500;

enum Slot {
    Received(Vec<u8>),
    Missing { since: Instant },
}

/// Puts media chunks back in order, and knows which ones are missing.
#[derive(Default)]
struct ChunkQueue {
    /// Sequence number of the front of the queue.
    next: u16,
    slots: VecDeque<Slot>,
}

impl ChunkQueue {
    /// Add a packet, unless it is a repeat.
    fn push(&mut self, seq: u16, packet: Vec<u8>) {
        let at = usize::from(seq.wrapping_sub(self.next));
        // An old packet reads as more than half the range ahead.
        if at > usize::from(u16::MAX / 2) {
            return;
        }
        if at >= self.slots.len() {
            let since = Instant::now();
            self.slots.resize_with(at + 1, || Slot::Missing { since });
        }
        self.slots[at] = Slot::Received(packet);
    }

    /// The next packet in order, past the ones that are missing for too long.
    fn pop(&mut self) -> Option<Vec<u8>> {
        loop {
            if let Slot::Missing { since } = self.slots.front()?
                && since.elapsed() < RESEND_TIMEOUT
            {
                return None;
            }
            self.next = self.next.wrapping_add(1);
            if let Some(Slot::Received(packet)) = self.slots.pop_front() {
                return Some(packet);
            }
        }
    }

    /// The highest sequence number received.
    fn last(&self) -> u16 {
        let waiting = u16::try_from(self.slots.len()).unwrap_or(u16::MAX);
        self.next.wrapping_add(waiting).wrapping_sub(1)
    }

    /// The missing packets, counted from the last one received in order.
    fn missing(&self) -> Vec<u16> {
        (1..)
            .zip(&self.slots)
            .filter(|(_, slot)| matches!(slot, Slot::Missing { .. }))
            .map(|(offset, _)| offset)
            .take(MAX_MISSING)
            .collect()
    }
}

/// Reassembles video frames from media chunks.
///
/// A frame spans one or more chunks and ends with a 16-byte frame-info trailer.
/// The chunk sequence number detects loss: after a gap the partial frame is
/// dropped and the next keyframe awaited, rather than emitting video a decoder
/// cannot use.
#[derive(Default)]
struct VideoAssembler {
    frame: Vec<u8>,
    /// True while chunks of a frame are being collected.
    active: bool,
    /// Whether the frame being collected is a keyframe.
    keyframe: bool,
    /// Expected sequence number of the next chunk of the frame being
    /// collected. Audio shares the counter, so it is only meaningful inside a
    /// frame, whose chunks arrive back to back.
    next_seq: u16,
    /// Expected value of the next frame's counter, from the frame-info
    /// trailer. `None` until the first frame arrives.
    next_frame: Option<u32>,
    /// True once a complete keyframe has been assembled. P-frames are only
    /// emitted while this holds; a gap clears it.
    synced: bool,
    lost: u64,
    resyncs: u64,
}

/// What every frame opens with: an Annex-B start code.
const START_CODE: [u8; 4] = [0, 0, 0, 1];

/// Largest frame gap counted as loss, so that a counter restart is not
/// reported as hundreds of missing frames.
const MAX_PLAUSIBLE_GAP: u64 = 300;

impl VideoAssembler {
    /// Add a video chunk, returning a frame once one is complete.
    fn push(&mut self, chunk: &MediaChunk<'_>) -> Option<Media> {
        let starts_frame = chunk.index == 0 || chunk.total == 1;
        if starts_frame {
            if self.active {
                tracing::debug!("AV frame incomplete; waiting for a keyframe");
                self.desync();
            }
            if chunk.kind == CHANNEL_VIDEO {
                self.frame.clear();
                self.keyframe = true;
            } else if self.synced {
                self.keyframe = false;
            } else {
                return None;
            }
            self.active = true;
        } else {
            if !self.active {
                return None;
            }
            if chunk.seq != self.next_seq {
                tracing::debug!(
                    expected = self.next_seq,
                    got = chunk.seq,
                    "AV chunk lost; waiting for a keyframe"
                );
                self.desync();
                return None;
            }
        }

        self.frame.extend_from_slice(chunk.data);
        self.next_seq = chunk.seq.wrapping_add(1);
        if !chunk.last {
            return None;
        }

        let mut data = std::mem::take(&mut self.frame);
        let keyframe = self.keyframe;
        self.active = false;
        if data.len() <= FRAME_INFO_LEN
            || !data.starts_with(&START_CODE)
            || !valid_frame_info(&data[data.len() - FRAME_INFO_LEN..], keyframe)
        {
            tracing::debug!("AV frame truncated");
            self.synced = false;
            return None;
        }
        // A frame whose own chunks all arrived is still useless if the frame
        // it references was lost, which the trailer's counter is the only way
        // to see: audio shares the chunk sequence, so a gap there says nothing.
        let number = frame_number(&data[data.len() - FRAME_INFO_LEN..]) % FRAME_WRAP;
        let missing = self.next_frame.map_or(0, |expected| {
            u64::from(number.wrapping_sub(expected) % FRAME_WRAP)
        });
        self.lost += missing.min(MAX_PLAUSIBLE_GAP);
        self.next_frame = Some((number + 1) % FRAME_WRAP);
        if missing > 0 && !keyframe {
            tracing::debug!(number, "AV frame lost; waiting for a keyframe");
            self.desync();
            return None;
        }
        if keyframe {
            self.synced = true;
        }
        let trailer_at = data.len() - FRAME_INFO_LEN;
        let codec = data[trailer_at];
        let stamp = u32::from_le_bytes(data[trailer_at + 12..][..4].try_into().ok()?);
        data.truncate(trailer_at);
        Some(Media::Video {
            data,
            codec,
            keyframe,
            delay: unix_millis().wrapping_sub(stamp),
        })
    }

    /// Drop the partial frame and wait for the next keyframe.
    fn desync(&mut self) {
        self.frame.clear();
        self.active = false;
        self.resyncs += u64::from(self.synced);
        self.synced = false;
    }
}

/// Whether the last bytes of an assembled frame are the robot's trailer.
///
/// `fi[2]` is the robot's own key/delta flag, so it is checked against the
/// chunk kind that delivered the frame: a trailer that contradicts the kind is
/// a coincidence in the video data. The other bytes are not checked, because
/// what they hold varies with things this client does not control: `fi[4]`
/// counts the clients currently connected (1, 2 and 3 all seen), and `fi[6..8]`
/// changes with the encoder's resolution (`01 00` at 848x480, `00 01` at
/// 1920x1080).
fn valid_frame_info(fi: &[u8], keyframe: bool) -> bool {
    fi.len() >= FRAME_INFO_LEN
        && is_video_codec(fi[0])
        && fi[1] == 0
        && fi[2] == u8::from(keyframe)
        && fi[3] == 0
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
        assert_eq!(
            &a[..14],
            &[
                0x01, 0x00, 0x00, 0x3f, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x3f, 0xfe, 0xfd,
            ]
        );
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

    /// Build a media payload with either header size.
    /// `flags` bit 0 marks the last chunk, bit 3 selects the long header.
    /// The live reply captured from the robot: medium, not auto-switched.
    #[test]
    fn quality_reply_is_decoded() {
        let bytes =
            hex::decode("03000000dc05000003000000dc050000010000000000000000000000").expect("hex");
        let quality = Quality::decode(&bytes).expect("quality");
        assert_eq!(quality.user_channel, 3);
        assert_eq!(quality.user_bitrate, 1500);
        assert_eq!(quality.result, 1);
        assert!(!quality.switched());
        assert_eq!(Quality::decode(&bytes[..12]), None);
        assert_eq!(quality_set_payload(3, 768)[4..8], 768i32.to_le_bytes());
    }

    /// Replies captured from the robot, before and after setting H264.
    #[test]
    fn encoding_reply_is_decoded() {
        let h265 = hex::decode("010000000100000000000000").expect("hex");
        let h264 = hex::decode("000000000100000000000000").expect("hex");
        let decoded = Encoding::decode(&h265).expect("encoding");
        assert_eq!(decoded.encode_type, 1);
        assert_eq!(decoded.result, 1);
        assert_eq!(decoded.codec(), 0x50);
        assert_eq!(Encoding::decode(&h264).expect("encoding").codec(), 0x4e);
        assert_eq!(Encoding::decode(&h265[..4]), None);
        assert_eq!(encoding_set_payload(0), [0u8; 12]);
        assert_eq!(encoding_set_payload(1)[0..4], 1i32.to_le_bytes());
    }

    /// An `IOCtrl` this client builds must read back as one, with the body cut
    /// to the declared length rather than to the end of the datagram.
    #[test]
    fn ioctrl_round_trips() {
        let mut packet = msg_iocontrol(0x990c, &[1, 2, 3, 4], 7, 9);
        packet.extend_from_slice(&[0xff; 8]); // trailing padding
        let (io_type, data) = parse_ioctrl(&packet).expect("IOCtrl");
        assert_eq!(io_type, 0x990c);
        assert_eq!(data, &[1, 2, 3, 4]);

        let long_header = media_payload(CHANNEL_VIDEO, 0x09, 1, 1, 0, &[0u8; 40]);
        assert!(parse_ioctrl(&long_header).is_none());
        assert!(parse_ioctrl(&[0x0c, 0x00]).is_none());
        // A length the datagram cannot hold is not an IOCtrl.
        let mut short = msg_iocontrol(0x9937, &[0; 4], 1, 1);
        short[24] = 0xff;
        assert!(parse_ioctrl(&short).is_none());
    }

    fn media_payload(
        kind: u8,
        flags: u8,
        seq: u16,
        total: u16,
        index: u16,
        body: &[u8],
    ) -> Vec<u8> {
        let base = if flags & 0x08 == 0 { 16 } else { 24 };
        let mut p = vec![0u8; base + 20 + body.len()];
        p[0] = 0x0c;
        p[1] = flags;
        p[base] = kind;
        p[base + 2..base + 4].copy_from_slice(&seq.to_le_bytes());
        p[base + 4..base + 6].copy_from_slice(&total.to_le_bytes());
        p[base + 6..base + 8].copy_from_slice(&index.to_le_bytes());
        p[base + 20..].copy_from_slice(body);
        p
    }

    fn audio_body(samples: &[u8]) -> Vec<u8> {
        let mut body = samples.to_vec();
        let mut info = [0u8; FRAME_INFO_LEN];
        info[0] = 0x8a; // PCMA
        info[2] = 0x02;
        body.extend_from_slice(&info);
        body
    }

    fn video_body(samples: &[u8], keyframe: bool, number: u32) -> Vec<u8> {
        let mut body = samples.to_vec();
        let mut info = [0u8; FRAME_INFO_LEN];
        info[0] = 0x50; // H265
        info[2] = u8::from(keyframe);
        info[FRAME_NUMBER_AT..FRAME_NUMBER_AT + 4].copy_from_slice(&number.to_le_bytes());
        body.extend_from_slice(&info);
        body
    }

    fn audio_of(payload: &[u8]) -> Option<Media> {
        audio_frame(&MediaChunk::parse(payload)?)
    }

    #[test]
    fn audio_payload_is_read_from_the_chunk() {
        let body = audio_body(&[0xd5, 0x55, 0xd5, 0x55]);
        match audio_of(&media_payload(CHANNEL_AUDIO, 0x01, 0, 1, 0, &body)).expect("audio") {
            Media::Audio { data, codec, flags } => {
                assert_eq!(data, [0xd5, 0x55, 0xd5, 0x55]);
                assert_eq!(codec, 0x8a);
                assert_eq!(flags, 0x02);
            }
            Media::Video { .. } => panic!("unexpected video frame"),
        }
    }

    /// The payload offset depends on the header size, so reading it with a
    /// fixed offset silently mangles long-header audio.
    #[test]
    fn long_header_audio_is_read_correctly() {
        let body = audio_body(&[1, 2, 3, 4]);
        let short = audio_of(&media_payload(CHANNEL_AUDIO, 0x01, 0, 1, 0, &body));
        let long = audio_of(&media_payload(CHANNEL_AUDIO, 0x09, 0, 1, 0, &body));
        match (short, long) {
            (Some(Media::Audio { data: a, .. }), Some(Media::Audio { data: b, .. })) => {
                assert_eq!(a, [1, 2, 3, 4]);
                assert_eq!(b, a, "header size must not change the payload");
            }
            other => panic!("expected two audio frames, got {other:?}"),
        }
    }

    fn push(assembler: &mut VideoAssembler, payload: &[u8]) -> Option<Media> {
        assembler.push(&MediaChunk::parse(payload).expect("chunk"))
    }

    #[test]
    fn assembles_a_single_chunk_keyframe() {
        let mut v = VideoAssembler::default();
        let body = video_body(b"\0\0\0\x01keyframe", true, 1);
        match push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 7, 1, 0, &body)).expect("frame") {
            Media::Video {
                data,
                codec,
                keyframe,
                ..
            } => {
                assert_eq!(data, b"\0\0\0\x01keyframe");
                assert_eq!(codec, 0x50);
                assert!(keyframe);
            }
            Media::Audio { .. } => panic!("unexpected audio frame"),
        }
    }

    #[test]
    fn the_codec_comes_from_the_trailer() {
        let mut v = VideoAssembler::default();
        let mut body = video_body(b"\0\0\0\x01frame", true, 1);
        let codec_at = body.len() - FRAME_INFO_LEN;
        body[codec_at] = 0x4e; // H264
        match push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 7, 1, 0, &body)).expect("frame") {
            Media::Video { codec, .. } => assert_eq!(codec, 0x4e),
            Media::Audio { .. } => panic!("unexpected audio frame"),
        }
    }

    #[test]
    fn assembles_a_frame_split_across_chunks() {
        let mut v = VideoAssembler::default();
        let tail = video_body(b"-two", true, 1);
        assert!(
            push(
                &mut v,
                &media_payload(CHANNEL_VIDEO, 0x00, 0, 2, 0, b"\0\0\0\x01one")
            )
            .is_none()
        );
        match push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 1, 2, 1, &tail)).expect("frame") {
            Media::Video { data, .. } => assert_eq!(data, b"\0\0\0\x01one-two"),
            Media::Audio { .. } => panic!("unexpected audio frame"),
        }
    }

    /// P-frames are useless to a decoder until a keyframe has been seen, and a
    /// frame that references a lost frame is just as useless.
    #[test]
    fn waits_for_a_keyframe_before_and_after_loss() {
        let mut v = VideoAssembler::default();
        let delta = CHANNEL_VIDEO_DELTA;
        let p = |n| video_body(b"\0\0\0\x01delta", false, n);
        let k = |n| video_body(b"\0\0\0\x01key", true, n);

        assert!(
            push(&mut v, &media_payload(delta, 0x01, 0, 1, 0, &p(1))).is_none(),
            "a P-frame before any keyframe must be dropped"
        );
        assert!(push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 1, 1, 0, &k(2))).is_some());
        // Audio shares the chunk sequence, so the jump from 1 to 9 is audio in
        // between, not loss.
        assert!(
            push(&mut v, &media_payload(delta, 0x01, 9, 1, 0, &p(3))).is_some(),
            "a P-frame after a keyframe is emitted"
        );

        // Frame 4 never arrives, so frame 5 references a frame the decoder
        // does not have.
        assert!(
            push(&mut v, &media_payload(delta, 0x01, 10, 1, 0, &p(5))).is_none(),
            "a P-frame after a lost frame must be dropped"
        );
        assert!(
            push(&mut v, &media_payload(delta, 0x01, 11, 1, 0, &p(6))).is_none(),
            "and the stream stays desynced until a keyframe"
        );
        assert!(
            push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 12, 1, 0, &k(9))).is_some(),
            "a keyframe resynchronizes even after lost frames"
        );

        // A multi-chunk frame whose second chunk is lost.
        assert!(push(&mut v, &media_payload(delta, 0x00, 13, 2, 0, b"part")).is_none());
        assert!(
            push(&mut v, &media_payload(delta, 0x01, 15, 2, 1, &p(10))).is_none(),
            "a chunk lost inside a frame must drop it"
        );
    }

    /// The robot's frame counter wraps at 512, which a plain subtraction reads
    /// as a four-billion-frame gap: every wrap then desynced the stream and
    /// reported tens of percent of loss on a stream that had lost nothing.
    #[test]
    fn the_frame_counter_wraps() {
        let mut v = VideoAssembler::default();
        let delta = CHANNEL_VIDEO_DELTA;
        let p = |n| video_body(b"\0\0\0\x01delta", false, n);
        let k = |n| video_body(b"\0\0\0\x01key", true, n);

        assert!(
            push(
                &mut v,
                &media_payload(CHANNEL_VIDEO, 0x01, 0, 1, 0, &k(510))
            )
            .is_some()
        );
        assert!(push(&mut v, &media_payload(delta, 0x01, 1, 1, 0, &p(511))).is_some());
        assert!(
            push(&mut v, &media_payload(delta, 0x01, 2, 1, 0, &p(0))).is_some(),
            "the frame after the wrap follows the one before it"
        );
        assert!(push(&mut v, &media_payload(delta, 0x01, 3, 1, 0, &p(1))).is_some());
        assert_eq!(v.lost, 0);
        assert_eq!(v.resyncs, 0);

        // A real gap across the wrap is still a gap.
        assert!(push(&mut v, &media_payload(delta, 0x01, 4, 1, 0, &p(5))).is_none());
        assert_eq!(v.lost, 3);
    }

    #[test]
    fn frame_without_a_valid_trailer_is_dropped() {
        let mut v = VideoAssembler::default();
        let mut body = b"\0\0\0\x01no-trailer-here".to_vec();
        body.extend_from_slice(&[0u8; FRAME_INFO_LEN]);
        assert!(push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 1, 1, 0, &body)).is_none());
    }

    /// Seen when joining a stream: the tail of a keyframe, with a valid trailer.
    #[test]
    fn frame_without_a_start_code_is_dropped() {
        let mut v = VideoAssembler::default();
        let body = video_body(b"tail of a keyframe", true, 1);
        assert!(push(&mut v, &media_payload(CHANNEL_VIDEO, 0x01, 1, 1, 0, &body)).is_none());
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

    /// Trailers captured from the robot at every level it encodes.
    #[test]
    fn frame_info_validation() {
        const KEY_480P: [u8; 16] = [
            0x50, 0, 0x01, 0, 0x01, 0, 0x01, 0, 0x95, 0x01, 0, 0, 0x19, 0x80, 0x09, 0,
        ];
        const DELTA_480P: [u8; 16] = [
            0x50, 0, 0, 0, 0x01, 0, 0x01, 0, 0x96, 0x01, 0, 0, 0x3a, 0x80, 0x09, 0,
        ];
        const KEY_1080P: [u8; 16] = [
            0x50, 0, 0x01, 0, 0x01, 0, 0, 0x01, 0x5d, 0x01, 0, 0, 0x88, 0x58, 0x0b, 0,
        ];
        // Two clients were connected, so fi[4] reads 2 rather than 1.
        const DELTA_1080P: [u8; 16] = [
            0x50, 0, 0, 0, 0x02, 0, 0, 0x01, 0x9e, 0, 0, 0, 0xaa, 0x3f, 0x0b, 0,
        ];
        // Three clients were connected, and the stream was H264.
        const DELTA_H264: [u8; 16] = [
            0x4e, 0, 0, 0, 0x03, 0, 0x01, 0, 0x01, 0x01, 0, 0, 0x69, 0x67, 0x1c, 0,
        ];

        assert!(valid_frame_info(&KEY_480P, true));
        assert!(valid_frame_info(&KEY_1080P, true));
        assert!(valid_frame_info(&DELTA_480P, false));
        assert!(valid_frame_info(&DELTA_1080P, false));
        assert!(valid_frame_info(&DELTA_H264, false));

        assert!(
            !valid_frame_info(&KEY_480P, false),
            "a trailer that contradicts the chunk kind is not a trailer"
        );
        assert!(!valid_frame_info(&DELTA_480P, true));
        let mut audio = DELTA_480P;
        audio[0] = 0x8a;
        assert!(!valid_frame_info(&audio, false));
        assert!(!valid_frame_info(&[0u8; 16], true));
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

    fn queued(seqs: &[u16]) -> ChunkQueue {
        let mut queue = ChunkQueue::default();
        for seq in seqs {
            queue.push(*seq, seq.to_le_bytes().to_vec());
        }
        queue
    }

    fn popped(queue: &mut ChunkQueue) -> Vec<u16> {
        std::iter::from_fn(|| queue.pop())
            .map(|packet| u16::from_le_bytes([packet[0], packet[1]]))
            .collect()
    }

    #[test]
    fn chunks_wait_for_a_missing_one() {
        let mut queue = queued(&[0, 1, 3, 4, 6]);
        assert_eq!(popped(&mut queue), [0, 1]);
        assert_eq!((queue.next, queue.last()), (2, 6));
        assert_eq!(queue.missing(), [1, 4]);

        queue.push(2, vec![2, 0]);
        queue.push(3, vec![3, 0]);
        queue.push(0, vec![0, 0]);
        assert_eq!(popped(&mut queue), [2, 3, 4]);

        std::thread::sleep(RESEND_TIMEOUT);
        assert_eq!(popped(&mut queue), [6]);
        assert_eq!(queue.missing(), Vec::<u16>::new());
    }

    #[test]
    fn chunk_numbers_wrap() {
        let mut queue = ChunkQueue {
            next: u16::MAX,
            ..ChunkQueue::default()
        };
        queue.push(0, vec![0, 0]);
        assert_eq!(queue.missing(), [1]);
        queue.push(u16::MAX, vec![0xff, 0xff]);
        assert_eq!(popped(&mut queue), [u16::MAX, 0]);
    }

    #[test]
    fn a_probe_is_echoed_with_the_loss() {
        let mut probe = Probe {
            packet: 10,
            received: 15,
        };
        let mut packet = [0u8; 16];
        packet[4] = 30;
        packet[8..10].copy_from_slice(&[0x34, 0x12]);
        let reply = probe.answer(&packet);
        assert_eq!(
            hex::encode(reply),
            "0b000d0000000000341214000f00190000000000"
        );
        assert_eq!((probe.packet, probe.received), (30, 0));
    }

    #[test]
    fn a_resent_chunk_reads_as_the_original() {
        let mut packet = [0u8; 40];
        packet[0] = 0x0c;
        for (sent, kind) in [
            (4, CHANNEL_AUDIO),
            (6, CHANNEL_VIDEO),
            (8, CHANNEL_VIDEO_DELTA),
        ] {
            packet[16] = sent;
            assert_eq!(MediaChunk::parse(&packet).expect("chunk").kind, kind);
        }
        packet[16] = PARITY;
        assert!(MediaChunk::parse(&packet).is_none());
    }
}
