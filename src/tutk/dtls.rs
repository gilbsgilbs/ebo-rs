//! Minimal DTLS 1.2 PSK client for the TUTK/Kalay AV channel.
//!
//! TUTK uses a standard TLS 1.2 ECDHE-PSK handshake with the cipher suite
//! `TLS_ECDHE_PSK_WITH_CHACHA20_POLY1305_SHA256` (0xCCAC). The DTLS records
//! travel inside IOTC data packets; this module only deals with the raw DTLS
//! record stream and leaves the IOTC framing to [`super::iotc::Iotc`].
//!
//! The PSK identity is `AUTHTKN_<account>` and the PSK is
//! `SHA-256(token)` with bytes after the first NUL cleared, matching the
//! TUTK's C-string handling.

use std::collections::VecDeque;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use sha2::{Digest, Sha256};
use tokio::time::timeout;
use x25519_dalek::{PublicKey, StaticSecret};

use super::iotc::{IotcReceiver, IotcSender};

/// Raw DTLS record transport (IOTC in production, a UDP socket in tests).
#[async_trait::async_trait]
pub trait DtlsTransport: Send {
    async fn send_record(&self, record: &[u8]) -> Result<()>;
    async fn recv_record(&mut self) -> Result<Vec<u8>>;
}

/// IOTC channel 0 transport.
pub struct IotcTransport {
    sender: IotcSender,
    rx: IotcReceiver,
}

impl IotcTransport {
    #[must_use]
    pub fn new(sender: IotcSender, rx: IotcReceiver) -> Self {
        Self { sender, rx }
    }
}

#[async_trait::async_trait]
impl DtlsTransport for IotcTransport {
    async fn send_record(&self, record: &[u8]) -> Result<()> {
        self.sender.send_data(0, record).await
    }

    async fn recv_record(&mut self) -> Result<Vec<u8>> {
        self.rx.recv().await
    }
}

/// Send a single `DTLS` `ClientHello` as a probe, without waiting for a reply.
///
/// The EBO's `AV` server uses the presence of a `DTLS` `ClientHello` on channel 0 to
/// switch into its AV login mode; it answers with a debug string rather than a
/// `DTLS` handshake. This matches the TUTK handshake's first packet.
///
/// # Errors
/// Returns an error if the probe record cannot be sent.
pub async fn send_client_hello_probe(
    sender: &IotcSender,
    identity: &str,
    identity_prefix: &str,
) -> Result<()> {
    struct ProbeTransport(IotcSender);
    #[async_trait::async_trait]
    impl DtlsTransport for ProbeTransport {
        async fn send_record(&self, record: &[u8]) -> Result<()> {
            self.0.send_data(0, record).await
        }
        async fn recv_record(&mut self) -> Result<Vec<u8>> {
            bail!("probe transport does not receive")
        }
    }
    let mut handshake = Handshake::new(
        Box::new(ProbeTransport(sender.clone())),
        identity,
        "",
        identity_prefix,
    );
    let record = handshake.build_client_hello(None);
    sender.send_data(0, &record).await
}

const CIPHER_ECDHE_PSK_CHACHA20_POLY1305_SHA256: u16 = 0xccac;

const CONTENT_CHANGE_CIPHER_SPEC: u8 = 20;
const CONTENT_ALERT: u8 = 21;
const CONTENT_HANDSHAKE: u8 = 22;
const CONTENT_APPLICATION_DATA: u8 = 23;

const HANDSHAKE_CLIENT_HELLO: u8 = 1;
const HANDSHAKE_SERVER_HELLO: u8 = 2;
const HANDSHAKE_HELLO_VERIFY_REQUEST: u8 = 3;
const HANDSHAKE_NEW_SESSION_TICKET: u8 = 4;
const HANDSHAKE_SERVER_KEY_EXCHANGE: u8 = 12;
const HANDSHAKE_SERVER_HELLO_DONE: u8 = 14;
const HANDSHAKE_CLIENT_KEY_EXCHANGE: u8 = 16;
const HANDSHAKE_FINISHED: u8 = 20;

const DTLS_VERSION: [u8; 2] = [0xfe, 0xfd]; // DTLS 1.2

/// A decrypted DTLS record: (content type, epoch, sequence, plaintext).
type OpenedRecord = Option<(u8, u16, u64, Vec<u8>)>;

/// A completed DTLS session with an encrypted record channel.
pub struct DtlsSession {
    transport: Box<dyn DtlsTransport>,
    write_key: [u8; 32],
    write_iv: [u8; 12],
    read_key: [u8; 32],
    read_iv: [u8; 12],
    write_epoch: u16,
    write_seq: u64,
    /// DTLS records received in the same datagram as the last consumed one.
    records: VecDeque<Vec<u8>>,
}

impl DtlsSession {
    /// Perform the ECDHE-PSK handshake over an established IOTC session.
    ///
    /// `identity` is the account (TUTK prefixes it with `AUTHTKN_`);
    /// `token` is the TUTK token/password.
    ///
    /// # Errors
    /// Returns an error if the DTLS handshake fails, times out, or is rejected
    /// by the robot.
    pub async fn connect(
        transport: Box<dyn DtlsTransport>,
        identity: &str,
        token: &str,
    ) -> Result<Self> {
        Self::connect_with_prefix(transport, identity, token, "AUTHTKN_").await
    }

    /// Like [`DtlsSession::connect`], but with a custom PSK identity prefix.
    ///
    /// TUTK's newer peer-DTLS mode uses `AUTHTKN2` instead of `AUTHTKN_`.
    ///
    /// # Errors
    /// Returns an error if the DTLS handshake fails, times out, or is rejected
    /// by the robot.
    pub async fn connect_with_prefix(
        transport: Box<dyn DtlsTransport>,
        identity: &str,
        token: &str,
        identity_prefix: &str,
    ) -> Result<Self> {
        Handshake::new(transport, identity, token, identity_prefix)
            .run()
            .await
    }

    /// Send an application-data record (`AV` login, `IOCtrl`, ...).
    ///
    /// # Errors
    /// Returns an error if the record cannot be encrypted or sent.
    pub async fn send_app(&mut self, payload: &[u8]) -> Result<()> {
        tracing::trace!(len = payload.len(), "DTLS app TX");
        let record = self.seal_record(CONTENT_APPLICATION_DATA, payload)?;
        self.transport.send_record(&record).await
    }

    /// Receive the next application-data payload.
    ///
    /// Non-application records (post-handshake messages, alerts, ...) are
    /// handled or skipped.
    ///
    /// # Errors
    /// Returns an error if the transport fails or the robot sends an alert.
    pub async fn recv_app(&mut self) -> Result<Vec<u8>> {
        loop {
            let record = self.read_record().await?;
            let Some((content_type, _epoch, _seq, plaintext)) = self.open_record(&record)? else {
                continue;
            };
            tracing::trace!(content_type, len = plaintext.len(), "DTLS app RX");
            match content_type {
                CONTENT_APPLICATION_DATA => return Ok(plaintext),
                CONTENT_ALERT => {
                    let level = plaintext.first().copied().unwrap_or(0);
                    let desc = plaintext.get(1).copied().unwrap_or(0);
                    bail!("DTLS alert from robot (level={level}, description={desc})");
                }
                _ => {}
            }
        }
    }

    fn seal_record(&mut self, content_type: u8, payload: &[u8]) -> Result<Vec<u8>> {
        let epoch = self.write_epoch;
        let seq = self.write_seq;
        self.write_seq += 1;

        let cipher = ChaCha20Poly1305::new((&self.write_key).into());
        let nonce = record_nonce(&self.write_iv, epoch, seq);
        let aad = record_aad(epoch, seq, content_type, payload.len());
        let ciphertext = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: payload,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("DTLS record encryption failed"))?;

        Ok(build_record(content_type, epoch, seq, &ciphertext))
    }

    /// Returns `Some((content_type, epoch, seq, plaintext))` for a valid record.
    fn open_record(&self, record: &[u8]) -> Result<OpenedRecord> {
        let Some((content_type, epoch, seq, ciphertext)) = parse_record(record) else {
            tracing::trace!(
                len = record.len(),
                hex = %hex::encode(&record[..record.len().min(32)]),
                "ignoring non-DTLS channel-0 payload"
            );
            return Ok(None);
        };
        if epoch == 0 {
            return Ok(Some((content_type, epoch, seq, ciphertext.to_vec())));
        }
        let cipher = ChaCha20Poly1305::new((&self.read_key).into());
        let nonce = record_nonce(&self.read_iv, epoch, seq);
        let aad = record_aad(
            epoch,
            seq,
            content_type,
            ciphertext.len().saturating_sub(16),
        );
        let plaintext = cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("DTLS record authentication failed"))?;
        Ok(Some((content_type, epoch, seq, plaintext)))
    }

    async fn read_record(&mut self) -> Result<Vec<u8>> {
        if let Some(record) = self.records.pop_front() {
            return Ok(record);
        }
        let payload = self.transport.recv_record().await?;
        split_records(payload, &mut self.records);
        self.records
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("empty DTLS record"))
    }
}

struct Handshake {
    transport: Box<dyn DtlsTransport>,
    identity: String,
    identity_prefix: String,
    token: String,
    client_random: [u8; 32],
    server_random: [u8; 32],
    transcript: Vec<u8>,
    client_msg_seq: u16,
    server_msg_seq: u16,
    server_public: Option<[u8; 32]>,
    master_secret: [u8; 48],
    write_key: [u8; 32],
    write_iv: [u8; 12],
    read_key: [u8; 32],
    read_iv: [u8; 12],
    client_ecdhe_secret: StaticSecret,
    client_ecdhe_public: PublicKey,
    /// Record sequence numbers, per epoch.
    write_seq0: u64,
    write_seq1: u64,
    /// The complete last client flight, for DTLS retransmission.
    last_flight: Vec<Vec<u8>>,
    /// DTLS records received in one transport payload but not yet consumed.
    records: VecDeque<Vec<u8>>,
}

impl Handshake {
    fn new(
        transport: Box<dyn DtlsTransport>,
        identity: &str,
        token: &str,
        identity_prefix: &str,
    ) -> Self {
        let mut client_random = [0u8; 32];
        crate::random::fill(&mut client_random);
        let client_ecdhe_secret = StaticSecret::from(crate::random::bytes::<32>());
        let client_ecdhe_public = PublicKey::from(&client_ecdhe_secret);
        Self {
            transport,
            identity: identity.to_string(),
            identity_prefix: identity_prefix.to_string(),
            token: token.to_string(),
            client_random,
            server_random: [0; 32],
            transcript: Vec::new(),
            client_msg_seq: 0,
            server_msg_seq: 0,
            server_public: None,
            master_secret: [0; 48],
            write_key: [0; 32],
            write_iv: [0; 12],
            read_key: [0; 32],
            read_iv: [0; 12],
            client_ecdhe_secret,
            client_ecdhe_public,
            write_seq0: 0,
            write_seq1: 0,
            last_flight: Vec::new(),
            records: VecDeque::new(),
        }
    }

    async fn run(mut self) -> Result<DtlsSession> {
        self.handshake().await?;
        Ok(DtlsSession {
            transport: self.transport,
            write_key: self.write_key,
            write_iv: self.write_iv,
            read_key: self.read_key,
            read_iv: self.read_iv,
            write_epoch: 1,
            write_seq: self.write_seq1,
            records: self.records,
        })
    }

    async fn handshake(&mut self) -> Result<()> {
        let hello = self.build_client_hello(None);
        self.send_handshake(&hello).await?;
        self.transcript.extend_from_slice(&hello);

        let mut retransmits = 0u32;
        loop {
            let record = match self.next_record(Duration::from_secs(3)).await {
                Ok(r) => r,
                Err(_) if retransmits < 6 => {
                    retransmits += 1;
                    self.retransmit_last_flight().await;
                    continue;
                }
                Err(e) => return Err(e),
            };

            let Some((content_type, _epoch, _seq, plaintext)) = self.open_record(&record)? else {
                continue;
            };

            match content_type {
                CONTENT_HANDSHAKE => {
                    for msg in split_handshake(&plaintext) {
                        if msg.msg_type == HANDSHAKE_HELLO_VERIFY_REQUEST {
                            let cookie = parse_hello_verify_request(&msg.body)?;
                            // Cookie exchange restarts the transcript. The
                            // HelloVerifyRequest is message 0, so the next
                            // client/server messages are message 1.
                            self.transcript.clear();
                            self.client_msg_seq = 1;
                            self.server_msg_seq = 1;
                            self.server_public = None;
                            let hello = self.build_client_hello(Some(&cookie));
                            self.send_handshake(&hello).await?;
                            self.transcript.extend_from_slice(&hello);
                            continue;
                        }

                        if msg.message_seq < self.server_msg_seq {
                            // A retransmission of a message we already have.
                            // Resend our flight in case the server missed it.
                            self.retransmit_last_flight().await;
                            continue;
                        }
                        ensure!(
                            msg.message_seq == self.server_msg_seq,
                            "unexpected handshake message_seq {} (wanted {})",
                            msg.message_seq,
                            self.server_msg_seq
                        );
                        self.server_msg_seq += 1;

                        tracing::debug!(
                            msg_type = msg.msg_type,
                            seq = msg.message_seq,
                            "DTLS handshake RX"
                        );
                        match msg.msg_type {
                            HANDSHAKE_SERVER_HELLO => {
                                self.parse_server_hello(&msg.body)?;
                                self.transcript.extend_from_slice(&msg.raw);
                            }
                            HANDSHAKE_SERVER_KEY_EXCHANGE => {
                                self.parse_server_key_exchange(&msg.body)?;
                                self.transcript.extend_from_slice(&msg.raw);
                            }
                            HANDSHAKE_SERVER_HELLO_DONE => {
                                self.transcript.extend_from_slice(&msg.raw);
                                self.send_client_flight().await?;
                            }
                            HANDSHAKE_NEW_SESSION_TICKET => {
                                self.transcript.extend_from_slice(&msg.raw);
                            }
                            HANDSHAKE_FINISHED => {
                                self.verify_server_finished(&msg.body)?;
                                return Ok(());
                            }
                            other => bail!("unexpected DTLS handshake type {other}"),
                        }
                    }
                }
                CONTENT_CHANGE_CIPHER_SPEC => {
                    ensure!(plaintext == [1], "invalid ChangeCipherSpec");
                }
                CONTENT_ALERT => bail!("DTLS alert during handshake: {plaintext:?}"),
                _ => {}
            }
        }
    }

    async fn send_client_flight(&mut self) -> Result<()> {
        // ClientKeyExchange: ECDHE public key + PSK identity.
        let psk_identity = psk_identity(&self.identity_prefix, &self.identity);
        let mut body = Vec::with_capacity(2 + psk_identity.len() + 1 + 32);
        body.extend_from_slice(
            &u16::try_from(psk_identity.len())
                .expect("PSK identity fits in u16")
                .to_be_bytes(),
        );
        body.extend_from_slice(psk_identity.as_bytes());
        body.push(32);
        body.extend_from_slice(self.client_ecdhe_public.as_bytes());
        let cke = self.build_handshake(HANDSHAKE_CLIENT_KEY_EXCHANGE, &body);
        self.transcript.extend_from_slice(&cke);

        // Derive the master secret from the ECDHE shared secret and PSK.
        let server_pub = self
            .server_public
            .ok_or_else(|| anyhow::anyhow!("missing ServerKeyExchange"))?;
        let shared = self
            .client_ecdhe_secret
            .diffie_hellman(&PublicKey::from(server_pub));
        let psk = derive_psk(&self.token);
        let mut premaster = Vec::with_capacity(2 + 32 + 2 + 32);
        premaster.extend_from_slice(
            &u16::try_from(shared.as_bytes().len())
                .expect("ECDHE secret fits in u16")
                .to_be_bytes(),
        );
        premaster.extend_from_slice(shared.as_bytes());
        premaster.extend_from_slice(
            &u16::try_from(psk.len())
                .expect("PSK fits in u16")
                .to_be_bytes(),
        );
        premaster.extend_from_slice(&psk);
        self.master_secret = prf(
            &premaster,
            b"master secret",
            &[&self.client_random[..], &self.server_random[..]].concat(),
            48,
        )
        .try_into()
        .map_err(|_| anyhow::anyhow!("bad master secret length"))?;

        let key_block = prf(
            &self.master_secret,
            b"key expansion",
            &[&self.server_random[..], &self.client_random[..]].concat(),
            2 * 32 + 2 * 12,
        );
        self.write_key.copy_from_slice(&key_block[0..32]);
        self.read_key.copy_from_slice(&key_block[32..64]);
        self.write_iv.copy_from_slice(&key_block[64..76]);
        self.read_iv.copy_from_slice(&key_block[76..88]);

        // Finished is computed over the transcript up to (but not including)
        // the Finished message itself.
        let verify =
            finished_verify_data(&self.master_secret, b"client finished", &self.transcript);
        let fin = self.build_handshake(HANDSHAKE_FINISHED, &verify);
        self.transcript.extend_from_slice(&fin);

        let cke_record = build_record(CONTENT_HANDSHAKE, 0, self.write_seq0, &cke);
        self.write_seq0 += 1;
        let ccs_record = build_record(CONTENT_CHANGE_CIPHER_SPEC, 0, self.write_seq0, &[1]);
        self.write_seq0 += 1;

        let epoch = 1;
        let seq = self.write_seq1;
        self.write_seq1 += 1;
        let cipher = ChaCha20Poly1305::new((&self.write_key).into());
        let nonce = record_nonce(&self.write_iv, epoch, seq);
        let aad = record_aad(epoch, seq, CONTENT_HANDSHAKE, fin.len());
        let ct = cipher
            .encrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: &fin,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("Finished encryption failed"))?;
        let fin_record = build_record(CONTENT_HANDSHAKE, epoch, seq, &ct);

        self.last_flight = vec![cke_record, ccs_record, fin_record];
        for record in &self.last_flight {
            self.transport.send_record(record).await?;
        }
        Ok(())
    }

    fn parse_server_hello(&mut self, body: &[u8]) -> Result<()> {
        ensure!(body.len() >= 38, "short ServerHello");
        ensure!(body.starts_with(&DTLS_VERSION), "server is not DTLS 1.2");
        self.server_random.copy_from_slice(&body[2..34]);
        let mut p = 34;
        let sid_len = body[p] as usize;
        p += 1 + sid_len;
        ensure!(p + 3 <= body.len(), "short ServerHello cipher");
        let suite = u16::from_be_bytes([body[p], body[p + 1]]);
        ensure!(
            suite == CIPHER_ECDHE_PSK_CHACHA20_POLY1305_SHA256,
            "server selected unsupported cipher 0x{suite:04x}"
        );
        p += 2;
        ensure!(body[p] == 0, "unsupported compression method");
        Ok(())
    }

    fn parse_server_key_exchange(&mut self, body: &[u8]) -> Result<()> {
        // RFC 5489 orders the optional PSK identity hint *before* the ECDHE
        // parameters. Some implementations omit the hint entirely instead of
        // encoding a zero-length hint; accept both forms.
        let mut p = 0;
        if body.first().copied() != Some(3) {
            ensure!(body.len() >= 2, "short ServerKeyExchange hint");
            let hint_len = u16::from_be_bytes([body[0], body[1]]) as usize;
            p = 2 + hint_len;
            ensure!(p <= body.len(), "short ServerKeyExchange hint body");
        }
        ensure!(body.len() >= p + 4, "short ServerKeyExchange");
        ensure!(body[p] == 3, "expected named_curve");
        let curve = u16::from_be_bytes([body[p + 1], body[p + 2]]);
        ensure!(curve == 29, "expected X25519 (got curve {curve})");
        let len = body[p + 3] as usize;
        ensure!(body.len() >= p + 4 + len, "short server public key");
        ensure!(len == 32, "unexpected X25519 key length {len}");
        let mut public = [0u8; 32];
        public.copy_from_slice(&body[p + 4..p + 4 + 32]);
        self.server_public = Some(public);
        Ok(())
    }

    fn verify_server_finished(&mut self, body: &[u8]) -> Result<()> {
        ensure!(body.len() == 12, "unexpected Finished length");
        let expected =
            finished_verify_data(&self.master_secret, b"server finished", &self.transcript);
        ensure!(body == expected, "server Finished verification failed");
        Ok(())
    }

    fn open_record(&self, record: &[u8]) -> Result<OpenedRecord> {
        let Some((content_type, epoch, seq, ciphertext)) = parse_record(record) else {
            return Ok(None);
        };
        if epoch == 0 {
            return Ok(Some((content_type, epoch, seq, ciphertext.to_vec())));
        }
        let cipher = ChaCha20Poly1305::new((&self.read_key).into());
        let nonce = record_nonce(&self.read_iv, epoch, seq);
        let aad = record_aad(
            epoch,
            seq,
            content_type,
            ciphertext.len().saturating_sub(16),
        );
        let plaintext = cipher
            .decrypt(
                &Nonce::from(nonce),
                Payload {
                    msg: ciphertext,
                    aad: &aad,
                },
            )
            .map_err(|_| anyhow::anyhow!("DTLS handshake record authentication failed"))?;
        Ok(Some((content_type, epoch, seq, plaintext)))
    }

    async fn next_record(&mut self, wait: Duration) -> Result<Vec<u8>> {
        if let Some(record) = self.records.pop_front() {
            return Ok(record);
        }
        let payload = timeout(wait, self.transport.recv_record())
            .await
            .context("DTLS handshake timeout")??;
        split_records(payload, &mut self.records);
        self.records
            .pop_front()
            .ok_or_else(|| anyhow::anyhow!("empty DTLS record"))
    }

    async fn send_handshake(&mut self, msg: &[u8]) -> Result<()> {
        let record = build_record(CONTENT_HANDSHAKE, 0, self.write_seq0, msg);
        self.write_seq0 += 1;
        self.last_flight = vec![record.clone()];
        self.transport.send_record(&record).await
    }

    async fn retransmit_last_flight(&mut self) {
        let flight = self.last_flight.clone();
        for record in &flight {
            let _ = self.transport.send_record(record).await;
        }
    }

    fn build_client_hello(&mut self, cookie: Option<&[u8]>) -> Vec<u8> {
        let mut body = Vec::with_capacity(128);
        body.extend_from_slice(&DTLS_VERSION);
        body.extend_from_slice(&self.client_random);
        body.push(0); // session id length
        let cookie = cookie.unwrap_or(&[]);
        body.push(u8::try_from(cookie.len()).expect("DTLS cookie fits in u8"));
        body.extend_from_slice(cookie);
        body.extend_from_slice(&2u16.to_be_bytes());
        body.extend_from_slice(&CIPHER_ECDHE_PSK_CHACHA20_POLY1305_SHA256.to_be_bytes());
        body.push(1);
        body.push(0); // null compression

        let mut ext = Vec::new();
        // supported_groups: x25519
        ext.extend_from_slice(&0x000au16.to_be_bytes());
        ext.extend_from_slice(&4u16.to_be_bytes());
        ext.extend_from_slice(&2u16.to_be_bytes());
        ext.extend_from_slice(&29u16.to_be_bytes());
        // ec_point_formats: uncompressed
        ext.extend_from_slice(&0x000bu16.to_be_bytes());
        ext.extend_from_slice(&2u16.to_be_bytes());
        ext.extend_from_slice(&[1, 0]);
        // renegotiation_info: empty
        ext.extend_from_slice(&0xff01u16.to_be_bytes());
        ext.extend_from_slice(&1u16.to_be_bytes());
        ext.push(0);

        body.extend_from_slice(
            &u16::try_from(ext.len())
                .expect("ClientHello extensions fit in u16")
                .to_be_bytes(),
        );
        body.extend_from_slice(&ext);
        self.build_handshake(HANDSHAKE_CLIENT_HELLO, &body)
    }

    fn build_handshake(&mut self, msg_type: u8, body: &[u8]) -> Vec<u8> {
        let seq = self.client_msg_seq;
        self.client_msg_seq += 1;
        build_handshake(msg_type, seq, body)
    }
}

/// Split a transport payload into complete DTLS records. Some peers coalesce
/// several records (e.g. `ChangeCipherSpec` + `Finished`) into one datagram.
fn split_records(payload: Vec<u8>, out: &mut VecDeque<Vec<u8>>) {
    if payload.is_empty() {
        return;
    }
    let mut pos = 0;
    let mut found = false;
    while pos + 13 <= payload.len() {
        let len = u16::from_be_bytes([payload[pos + 11], payload[pos + 12]]) as usize;
        if pos + 13 + len > payload.len() {
            break;
        }
        out.push_back(payload[pos..pos + 13 + len].to_vec());
        pos += 13 + len;
        found = true;
    }
    if !found {
        out.push_back(payload);
    } else if pos < payload.len() {
        out.push_back(payload[pos..].to_vec());
    }
}

fn parse_record(record: &[u8]) -> Option<(u8, u16, u64, &[u8])> {
    if record.len() < 13 {
        return None;
    }
    let content_type = record[0];
    let version = [record[1], record[2]];
    if version != DTLS_VERSION {
        return None;
    }
    let epoch = u16::from_be_bytes([record[3], record[4]]);
    let seq = u64::from_be_bytes([
        0, 0, record[5], record[6], record[7], record[8], record[9], record[10],
    ]);
    let len = u16::from_be_bytes([record[11], record[12]]) as usize;
    if record.len() < 13 + len {
        return None;
    }
    Some((content_type, epoch, seq, &record[13..13 + len]))
}

fn build_record(content_type: u8, epoch: u16, seq: u64, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(13 + payload.len());
    b.push(content_type);
    b.extend_from_slice(&DTLS_VERSION);
    b.extend_from_slice(&epoch.to_be_bytes());
    b.extend_from_slice(&seq.to_be_bytes()[2..8]);
    b.extend_from_slice(
        &u16::try_from(payload.len())
            .expect("DTLS record payload fits in u16")
            .to_be_bytes(),
    );
    b.extend_from_slice(payload);
    b
}

fn build_handshake(msg_type: u8, seq: u16, body: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(12 + body.len());
    b.push(msg_type);
    b.extend_from_slice(
        &u32::try_from(body.len())
            .expect("DTLS handshake body fits in u32")
            .to_be_bytes()[1..4],
    );
    b.extend_from_slice(&seq.to_be_bytes());
    b.extend_from_slice(&0u32.to_be_bytes()[1..4]);
    b.extend_from_slice(
        &u32::try_from(body.len())
            .expect("DTLS handshake body fits in u32")
            .to_be_bytes()[1..4],
    );
    b.extend_from_slice(body);
    b
}

struct HandshakeMsg {
    msg_type: u8,
    message_seq: u16,
    body: Vec<u8>,
    raw: Vec<u8>,
}

fn split_handshake(data: &[u8]) -> Vec<HandshakeMsg> {
    let mut out = Vec::new();
    let mut p = 0;
    while p + 12 <= data.len() {
        let msg_type = data[p];
        let len =
            ((data[p + 1] as usize) << 16) | ((data[p + 2] as usize) << 8) | data[p + 3] as usize;
        let message_seq = u16::from_be_bytes([data[p + 4], data[p + 5]]);
        let frag_off =
            ((data[p + 6] as usize) << 16) | ((data[p + 7] as usize) << 8) | data[p + 8] as usize;
        let frag_len =
            ((data[p + 9] as usize) << 16) | ((data[p + 10] as usize) << 8) | data[p + 11] as usize;
        if p + 12 + frag_len > data.len() {
            break;
        }
        if frag_off == 0 && frag_len == len {
            out.push(HandshakeMsg {
                msg_type,
                message_seq,
                body: data[p + 12..p + 12 + frag_len].to_vec(),
                raw: data[p..p + 12 + frag_len].to_vec(),
            });
        }
        p += 12 + frag_len;
    }
    out
}

fn parse_hello_verify_request(body: &[u8]) -> Result<Vec<u8>> {
    ensure!(body.len() >= 3, "short HelloVerifyRequest");
    // OpenSSL replies with a DTLS 1.0 version here even for a DTLS 1.2
    // ClientHello; accept any DTLS version byte pair.
    ensure!(
        body.len() >= 2 && body[0] == 0xfe,
        "unexpected HelloVerifyRequest version"
    );
    let len = body[2] as usize;
    ensure!(body.len() >= 3 + len, "short cookie");
    Ok(body[3..3 + len].to_vec())
}

/// TUTK's PSK identity: a prefix followed by the account.
fn psk_identity(prefix: &str, account: &str) -> String {
    format!("{prefix}{account}")
}

/// TUTK's PSK: SHA-256 of the token, with everything from the first NUL byte
/// onward cleared. TUTK stores the digest as a C string.
#[must_use]
pub fn derive_psk(token: &str) -> [u8; 32] {
    let digest = Sha256::digest(token.as_bytes());
    let mut psk = [0u8; 32];
    psk.copy_from_slice(&digest);
    if let Some(pos) = psk.iter().position(|&b| b == 0) {
        psk[pos..].fill(0);
    }
    psk
}

fn record_nonce(iv: &[u8; 12], epoch: u16, seq: u64) -> [u8; 12] {
    let mut nonce = *iv;
    let seq_bytes = seq.to_be_bytes();
    let epoch_bytes = epoch.to_be_bytes();
    nonce[4] ^= epoch_bytes[0];
    nonce[5] ^= epoch_bytes[1];
    for i in 0..6 {
        nonce[6 + i] ^= seq_bytes[2 + i];
    }
    nonce
}

fn record_aad(epoch: u16, seq: u64, content_type: u8, plaintext_len: usize) -> [u8; 13] {
    let mut aad = [0u8; 13];
    aad[0..2].copy_from_slice(&epoch.to_be_bytes());
    aad[2..8].copy_from_slice(&seq.to_be_bytes()[2..8]);
    aad[8] = content_type;
    aad[9..11].copy_from_slice(&DTLS_VERSION);
    aad[11..13].copy_from_slice(
        &u16::try_from(plaintext_len)
            .expect("DTLS plaintext length fits in u16")
            .to_be_bytes(),
    );
    aad
}

/// TLS 1.2 PRF with SHA-256.
#[must_use]
pub fn prf(secret: &[u8], label: &[u8], seed: &[u8], out_len: usize) -> Vec<u8> {
    let mut label_seed = Vec::with_capacity(label.len() + seed.len());
    label_seed.extend_from_slice(label);
    label_seed.extend_from_slice(seed);

    let mut out = Vec::with_capacity(out_len);
    let mut a = hmac_sha256(secret, &label_seed);
    while out.len() < out_len {
        let mut input = Vec::with_capacity(a.len() + label_seed.len());
        input.extend_from_slice(&a);
        input.extend_from_slice(&label_seed);
        out.extend_from_slice(&hmac_sha256(secret, &input));
        a = hmac_sha256(secret, &a);
    }
    out.truncate(out_len);
    out
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    use hmac::digest::KeyInit;
    use hmac::{Hmac, Mac};
    let mut mac = <Hmac<Sha256> as KeyInit>::new_from_slice(key).expect("HMAC key");
    mac.update(data);
    mac.finalize().into_bytes().into()
}

fn finished_verify_data(master_secret: &[u8; 48], label: &[u8], transcript: &[u8]) -> [u8; 12] {
    let hash = Sha256::digest(transcript);
    let out = prf(master_secret, label, &hash, 12);
    out.try_into().expect("12-byte PRF output")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn psk_matches_sdk_rule() {
        let psk = derive_psk("secret");
        let full = Sha256::digest(b"secret");
        assert_eq!(&psk[..], &full[..]);
        for i in 0..10000 {
            let token = format!("tok{i}");
            let d = Sha256::digest(token.as_bytes());
            if let Some(pos) = d.iter().position(|&b| b == 0) {
                let p = derive_psk(&token);
                assert_eq!(&p[..pos], &d[..pos]);
                assert!(p[pos..].iter().all(|&b| b == 0));
                return;
            }
        }
        panic!("no zero byte found in SHA-256 samples");
    }

    #[test]
    fn prf_is_stable() {
        let out = prf(b"secret", b"master secret", b"seed", 48);
        assert_eq!(out.len(), 48);
        assert_ne!(out, vec![0u8; 48]);
    }

    #[test]
    fn record_nonce_layout() {
        let iv = [0u8; 12];
        let n = record_nonce(&iv, 0x0102, 0x0304_0506_0708);
        assert_eq!(&n[4..12], &[0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08]);
    }

    #[test]
    fn handshake_record_roundtrip() {
        let record = build_record(CONTENT_HANDSHAKE, 0, 3, &[1, 2, 3]);
        let (ty, epoch, seq, payload) = parse_record(&record).unwrap();
        assert_eq!((ty, epoch, seq), (CONTENT_HANDSHAKE, 0, 3));
        assert_eq!(payload, &[1, 2, 3]);
    }
}
