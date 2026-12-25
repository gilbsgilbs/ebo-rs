//! Minimal IOTC (TUTK/Kalay) LAN transport.
//!
//! The robot is a TUTK device. On the LAN the client performs a small UDP
//! discovery/session handshake and then carries AV/RDT data in IOTC packets
//! (command `0x0407`, response `0x0408`). The EBO does not answer the classic
//! TUTK port 32761 at all: it listens only on a high UDP port that it picks
//! afresh on every boot, so discovery works by scanning that range -- on the
//! configured `robot_ip`, or on each LAN neighbour when no address is set.
//!
//! Only the direct LAN path is implemented. There is no master server, relay,
//! NAT traversal, or cloud account involved.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::ops::RangeInclusive;
use std::sync::atomic::{AtomicU16, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::time::timeout;

use super::transcode::{reverse_transcode_blob, transcode_blob};

/// Default TUTK LAN search/listen port.
pub const LAN_PORT: u16 = 32761;

const CMD_DISCO_REQ: u16 = 0x0601;
const CMD_DISCO_RES: u16 = 0x0602;
const CMD_SESSION_REQ: u16 = 0x0401;
const CMD_SESSION_ACK: u16 = 0x0402;
const CMD_SESSION_RES: u16 = 0x0404;
const CMD_DATA_TX: u16 = 0x0407;
const CMD_DATA_RX: u16 = 0x0408;
const CMD_SESSION_CLOSE: u16 = 0x0417;
const CMD_KEEPALIVE_REQ: u16 = 0x0427;
const CMD_KEEPALIVE_RES: u16 = 0x0428;

const IOTC_CHANNEL_MAIN: u8 = 0;
/// Channel carrying RDT, and therefore `MAVLink` control and status.
pub const CHANNEL_RDT: u8 = 1;
/// Channel on which the robot receives sound.
pub const CHANNEL_SPEAKER: u8 = 2;

/// TUTK version advertised in the discovery packet: 4.3.9.1, matching the
/// TUTK build loaded by the ROLA app (`4.3.9.1-0-g0289dfa-R1_openssl_android`).
const TUTK_VERSION: [u8; 4] = [0x01, 0x09, 0x03, 0x04];

/// A connected IOTC session before its channels are split.
pub struct Iotc {
    sender: IotcSender,
    main_rx: mpsc::Receiver<Vec<u8>>,
    rdt_rx: mpsc::Receiver<Vec<u8>>,
    speaker_rx: mpsc::Receiver<Vec<u8>>,
    _task: tokio::task::JoinHandle<()>,
}

/// Cloneable write side of an IOTC session.
#[derive(Clone)]
pub struct IotcSender {
    socket: Arc<UdpSocket>,
    remote: Arc<Mutex<SocketAddr>>,
    sid: [u8; 8],
    seq: Arc<AtomicU16>,
}

/// Read side for one IOTC channel.
pub struct IotcReceiver {
    rx: mpsc::Receiver<Vec<u8>>,
    name: &'static str,
}

impl Iotc {
    /// Discover a robot and establish a direct LAN IOTC session. `last_address`
    /// is where it answered before, which is tried ahead of a scan.
    ///
    /// # Errors
    /// Returns an error if no robot responds to discovery, or if the session
    /// handshake times out or fails.
    pub async fn connect(
        uid: &str,
        auth_key: &str,
        robot_ip: Option<Ipv4Addr>,
        robot_port: Option<u16>,
        last_address: Option<SocketAddr>,
    ) -> Result<Self> {
        let socket = UdpSocket::bind("0.0.0.0:0").await?;
        socket.set_broadcast(true)?;

        let targets = discovery_targets(robot_ip, robot_port, last_address);
        let (mut remote, sid) =
            discover_robot(&socket, uid, auth_key, robot_ip, robot_port, &targets).await?;
        remote = session_handshake(&socket, uid, sid, remote).await?;

        let socket = Arc::new(socket);
        let seq = Arc::new(AtomicU16::new(0));
        let sender = IotcSender {
            socket: socket.clone(),
            remote: Arc::new(Mutex::new(remote)),
            sid,
            seq,
        };
        let (main_tx, main_rx) = mpsc::channel(512);
        let (rdt_tx, rdt_rx) = mpsc::channel(64);
        let (speaker_tx, speaker_rx) = mpsc::channel(64);
        let task = tokio::spawn(receive_loop(sender.clone(), main_tx, rdt_tx, speaker_tx));

        Ok(Self {
            sender,
            main_rx,
            rdt_rx,
            speaker_rx,
            _task: task,
        })
    }

    /// Split the session into a write handle and the AV, RDT and speaker readers.
    #[must_use]
    pub fn split(self) -> (IotcSender, IotcReceiver, IotcReceiver, IotcReceiver) {
        let Self {
            sender,
            main_rx,
            rdt_rx,
            speaker_rx,
            _task,
        } = self;
        (
            sender.clone(),
            IotcReceiver {
                rx: main_rx,
                name: "AV",
            },
            IotcReceiver {
                rx: rdt_rx,
                name: "RDT",
            },
            IotcReceiver {
                rx: speaker_rx,
                name: "speaker",
            },
        )
    }

    #[must_use]
    pub fn remote_addr(&self) -> SocketAddr {
        self.sender.remote()
    }
}

impl IotcSender {
    /// Send an IOTC data packet with the DTLS flag set (`b[15] = 1`), used for
    /// the `ClientHello` probe. The EBO's own AV and RDT data is plaintext;
    /// use [`IotcSender::send_plain`] for that.
    ///
    /// # Errors
    /// Returns an error if the UDP datagram cannot be sent.
    pub async fn send_dtls(&self, channel: u8, payload: &[u8]) -> Result<()> {
        self.send_data_flag(channel, payload, 1).await
    }

    /// Send plaintext AV/RDT data (`b[15] = 0`).
    ///
    /// # Errors
    /// Returns an error if the UDP datagram cannot be sent.
    pub async fn send_plain(&self, channel: u8, payload: &[u8]) -> Result<()> {
        self.send_data_flag(channel, payload, 0).await
    }

    /// Tell the robot the session is over, so it stops counting this client.
    ///
    /// # Errors
    /// Returns an error if the UDP datagram cannot be sent.
    pub async fn close(&self) -> Result<()> {
        /// The robot does not acknowledge a close; the TUTK library sends three.
        const COPIES: usize = 3;
        let wire = transcode_blob(&msg_control(CMD_SESSION_CLOSE, &self.sid));
        for _ in 0..COPIES {
            self.socket.send_to(&wire, self.remote()).await?;
        }
        Ok(())
    }

    /// The address this session is currently talking to.
    #[must_use]
    pub fn remote(&self) -> SocketAddr {
        *self
            .remote
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Follow the peer when it moves the session to another port.
    fn set_remote_port(&self, port: u16) {
        self.remote
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .set_port(port);
    }

    async fn send_data_flag(&self, channel: u8, payload: &[u8], flag: u8) -> Result<()> {
        // The packet's body-size field is 16 bits, so an over-long payload is a
        // caller error rather than a panic. `ebo raw-mavlink` takes its bytes
        // straight from the command line.
        let body_size = u16::try_from(DATA_BODY_OVERHEAD + payload.len()).with_context(|| {
            format!(
                "IOTC payload is {} bytes; one packet carries at most {}",
                payload.len(),
                usize::from(u16::MAX) - DATA_BODY_OVERHEAD
            )
        })?;
        let pkt = msg_tx_data(
            self.sid,
            self.seq.fetch_add(1, Ordering::Relaxed),
            channel,
            payload,
            flag,
            body_size,
        );
        let wire = transcode_blob(&pkt);
        tracing::trace!(channel, len = wire.len(), "IOTC TX");
        self.socket.send_to(&wire, self.remote()).await?;
        Ok(())
    }
}

impl IotcReceiver {
    /// Receive the next payload for this channel.
    ///
    /// # Errors
    /// Returns an error when the receive task has stopped.
    pub async fn recv(&mut self) -> Result<Vec<u8>> {
        self.rx
            .recv()
            .await
            .ok_or_else(|| anyhow::anyhow!("{} receive task stopped", self.name))
    }
}

async fn receive_loop(
    sender: IotcSender,
    main_tx: mpsc::Sender<Vec<u8>>,
    rdt_tx: mpsc::Sender<Vec<u8>>,
    speaker_tx: mpsc::Sender<Vec<u8>>,
) {
    let mut buf = vec![0u8; 2048];
    loop {
        let received = tokio::select! {
            received = sender.socket.recv_from(&mut buf) => received,
            () = main_tx.closed() => break,
        };
        let Ok((n, from)) = received else {
            break;
        };
        let remote = sender.remote();
        if from.ip() != remote.ip() {
            continue;
        }
        // TUTK peers may move the session to the source port of their latest
        // packet (the discovery reply port is not always stable).
        if from.port() != remote.port() {
            sender.set_remote_port(from.port());
        }
        let data = reverse_transcode_blob(&buf[..n]);
        if data.len() < 16 {
            continue;
        }
        let command = u16::from_le_bytes([data[8], data[9]]);
        tracing::trace!(
            command = format!("0x{command:04x}"),
            len = data.len(),
            "IOTC RX"
        );
        match command {
            CMD_KEEPALIVE_RES => {
                if data.len() > 24 {
                    let reply = msg_control(CMD_KEEPALIVE_REQ, &data[16..24]);
                    let wire = transcode_blob(&reply);
                    let _ = sender.socket.send_to(&wire, from).await;
                }
            }
            CMD_KEEPALIVE_REQ => {
                let end = 24.min(data.len());
                let reply = msg_control(CMD_KEEPALIVE_REQ, &data[16..end]);
                let wire = transcode_blob(&reply);
                let _ = sender.socket.send_to(&wire, from).await;
            }
            CMD_DATA_RX if data.len() > 28 => {
                let channel = data[14];
                let payload = data[28..].to_vec();
                tracing::trace!(
                    channel,
                    len = payload.len(),
                    hex = %hex::encode(&payload[..payload.len().min(64)]),
                    "IOTC data payload"
                );
                let sent = match channel {
                    IOTC_CHANNEL_MAIN => main_tx.send(payload).await.is_ok(),
                    CHANNEL_RDT => rdt_tx.send(payload).await.is_ok(),
                    CHANNEL_SPEAKER => speaker_tx.send(payload).await.is_ok(),
                    _ => true,
                };
                if !sent {
                    break;
                }
            }
            _ => {}
        }
    }
}

/// Collect the addresses to try for LAN discovery.
async fn discover_robot(
    socket: &UdpSocket,
    uid: &str,
    auth_key: &str,
    robot_ip: Option<Ipv4Addr>,
    robot_port: Option<u16>,
    targets: &[SocketAddr],
) -> Result<(SocketAddr, [u8; 8])> {
    let request_sid = crate::random::bytes::<8>();
    let packet = transcode_blob(&msg_disco(uid, auth_key, request_sid, 1));
    // TUTK's first discovery accepts an all-zero session id; the robot
    // returns the session id it wants us to use.
    let zero_packet = transcode_blob(&msg_disco(uid, auth_key, [0u8; 8], 1));

    // Cheap targets first; twice, so one lost datagram does not cost a scan.
    let attempts = if targets.is_empty() { 0 } else { 2 };
    for _ in 0..attempts {
        for target in targets {
            tracing::trace!(target = %target, "IOTC discovery TX");
            socket.send_to(&packet, *target).await?;
            socket.send_to(&zero_packet, *target).await?;
        }
        if let Some(found) =
            drain_disco_reply(socket, uid, request_sid, Duration::from_millis(700)).await?
        {
            return Ok(found);
        }
    }

    // A pinned port is a promise that there is nothing to search for.
    if let Some(port) = robot_port {
        bail!(
            "no TUTK discovery response from {}:{port}. The EBO picks a new high UDP \
             port on every boot, so a pinned `robot_port` goes stale: remove it and \
             the port is found by scanning",
            robot_ip.map_or_else(|| "the robot".to_string(), |ip| ip.to_string())
        );
    }

    // Then the scan, which is what actually finds an EBO.
    let hosts = match robot_ip {
        Some(ip) => vec![ip],
        None => lan_neighbours(socket, &packet).await,
    };
    if hosts.is_empty() {
        bail!(
            "no LAN neighbour to search: no IPv4 interface or neighbour table entry was \
             found, so there is nowhere to look for the robot. Set `robot_ip` in the \
             configuration"
        );
    }
    if let Some(found) = scan_high_ports(socket, &packet, &hosts, uid, request_sid).await? {
        return Ok(found);
    }

    bail!(
        "no TUTK discovery response after scanning the high UDP ports of {} host(s). \
         The robot may be powered off, still starting, asleep or on another subnet",
        hosts.len()
    )
}

async fn session_handshake(
    socket: &UdpSocket,
    uid: &str,
    sid: [u8; 8],
    mut remote: SocketAddr,
) -> Result<SocketAddr> {
    // Both sides exchange 0x0401 (request), 0x0402 (accept) and 0x0404
    // (ready); the EBO only starts its AV server after receiving our 0x0404.
    let start = tokio::time::Instant::now();
    let mut last_req = start - Duration::from_secs(1);
    let mut sent_ready = false;
    let mut got_ready = false;
    loop {
        let now = tokio::time::Instant::now();
        if now.duration_since(start) > Duration::from_secs(3) {
            break;
        }
        if now.duration_since(last_req) >= Duration::from_millis(250) {
            socket
                .send_to(
                    &transcode_blob(&msg_session(uid, sid, CMD_SESSION_REQ)),
                    remote,
                )
                .await?;
            last_req = now;
        }
        let got = timeout(Duration::from_millis(20), async {
            let mut buf = [0u8; 2048];
            let (n, from) = socket.recv_from(&mut buf).await?;
            let data = reverse_transcode_blob(&buf[..n]);
            Ok::<_, std::io::Error>((from, data))
        })
        .await;
        if let Ok(Ok((from, data))) = got {
            remote = from;
            if data.len() >= 16 {
                let cmd = u16::from_le_bytes([data[8], data[9]]);
                tracing::trace!(cmd = format!("0x{cmd:04x}"), "IOTC session RX");
                match cmd {
                    CMD_SESSION_REQ => {
                        tracing::trace!("IOTC session TX 0x0402");
                        socket
                            .send_to(
                                &transcode_blob(&msg_session(uid, sid, CMD_SESSION_ACK)),
                                remote,
                            )
                            .await?;
                    }
                    CMD_SESSION_ACK => {
                        tracing::trace!("IOTC session TX 0x0402+0x0404");
                        socket
                            .send_to(
                                &transcode_blob(&msg_session(uid, sid, CMD_SESSION_ACK)),
                                remote,
                            )
                            .await?;
                        socket
                            .send_to(
                                &transcode_blob(&msg_session(uid, sid, CMD_SESSION_RES)),
                                remote,
                            )
                            .await?;
                        sent_ready = true;
                    }
                    CMD_SESSION_RES => {
                        got_ready = true;
                        if !sent_ready {
                            tracing::trace!("IOTC session TX 0x0404");
                            socket
                                .send_to(
                                    &transcode_blob(&msg_session(uid, sid, CMD_SESSION_RES)),
                                    remote,
                                )
                                .await?;
                            sent_ready = true;
                        }
                    }
                    _ => {}
                }
            }
        }
        if sent_ready && got_ready && start.elapsed() > Duration::from_millis(500) {
            break;
        }
    }
    Ok(remote)
}

fn parse_disco(data: &[u8], uid: &str, probe: [u8; 8]) -> Option<[u8; 8]> {
    if data.len() < 16 || u16::from_le_bytes([data[8], data[9]]) != CMD_DISCO_RES {
        return None;
    }
    if data.len() >= 36 && &data[16..36] != uid.as_bytes().get(..20).unwrap_or(&[]) {
        return None;
    }
    let mut sid = if data.len() >= 28 {
        let mut sid = [0u8; 8];
        let start = data.len().saturating_sub(12);
        sid.copy_from_slice(&data[start..start + 8]);
        sid
    } else {
        probe
    };
    if sid == [0u8; 8] {
        sid = probe;
    }
    Some(sid)
}

/// Scan the UDP ports of every host in `hosts` for the robot's IOTC endpoint.
async fn scan_high_ports(
    socket: &UdpSocket,
    packet: &[u8],
    hosts: &[Ipv4Addr],
    uid: &str,
    probe: [u8; 8],
) -> Result<Option<(SocketAddr, [u8; 8])>> {
    /// Linux's default range for the ports it picks itself.
    const PORTS: RangeInclusive<u16> = 32768..=60999;
    /// About 640 probes a second for each host. From 1500 on, a small access point
    /// loses the robot's reply and cuts off its other clients.
    const BATCH: usize = 64;
    const GAP: Duration = Duration::from_millis(100);

    let ports: Vec<u16> = PORTS.collect();
    tracing::info!(
        hosts = hosts.len(),
        "searching for the robot's port, which takes up to 45 seconds"
    );
    for batch in ports.chunks(BATCH) {
        for (port, host) in batch.iter().flat_map(|p| hosts.iter().map(move |h| (p, h))) {
            let _ = socket
                .send_to(packet, SocketAddr::from((*host, *port)))
                .await;
        }
        if let Some(found) = drain_disco_reply(socket, uid, probe, GAP).await? {
            return Ok(Some(found));
        }
    }
    drain_disco_reply(socket, uid, probe, Duration::from_secs(1)).await
}

async fn drain_disco_reply(
    socket: &UdpSocket,
    uid: &str,
    probe: [u8; 8],
    duration: Duration,
) -> Result<Option<(SocketAddr, [u8; 8])>> {
    let mut buf = [0u8; 2048];
    let deadline = tokio::time::Instant::now() + duration;
    while tokio::time::Instant::now() < deadline {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Ok(Ok((n, from))) = timeout(
            left.min(Duration::from_millis(200)),
            socket.recv_from(&mut buf),
        )
        .await
        else {
            continue;
        };
        let data = reverse_transcode_blob(&buf[..n]);
        if let Some(sid) = parse_disco(&data, uid, probe) {
            tracing::info!(%from, "found robot IOTC port");
            return Ok(Some((from, sid)));
        }
    }
    Ok(None)
}

/// Hosts to scan when no `robot_ip` is configured. Probing every address on
/// the subnet makes the kernel resolve them, so the neighbour table then lists
/// the live hosts -- the only ones worth scanning every port of.
async fn lan_neighbours(socket: &UdpSocket, packet: &[u8]) -> Vec<Ipv4Addr> {
    /// A scan is one datagram per port per host, so the list is capped.
    const MAX_HOSTS: usize = 32;

    let subnet = subnet_hosts();
    tracing::debug!(
        addresses = subnet.len(),
        "probing the local subnet to find the live hosts"
    );
    for ip in &subnet {
        let _ = socket
            .send_to(packet, SocketAddr::new(IpAddr::V4(*ip), LAN_PORT))
            .await;
    }
    // Wait for the kernel's address resolution, not for a reply.
    tokio::time::sleep(Duration::from_millis(700)).await;

    let mut hosts = neighbours();
    hosts.retain(|ip| subnet.binary_search(ip).is_ok());
    if hosts.len() > MAX_HOSTS {
        tracing::warn!(
            found = hosts.len(),
            scanning = MAX_HOSTS,
            "more LAN neighbours than the scan covers; set `robot_ip` to search directly"
        );
        hosts.truncate(MAX_HOSTS);
    }
    tracing::info!(hosts = hosts.len(), "LAN neighbours to scan for the robot");
    hosts
}

/// Every address on the local IPv4 subnets, excluding this host, the network
/// and the broadcast address. A subnet wider than a `/24` is narrowed to the
/// `/24` around this host, since scanning more than that is not practical.
fn subnet_hosts() -> Vec<Ipv4Addr> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        tracing::debug!("cannot list interfaces; no hosts to scan");
        return Vec::new();
    };
    let mut hosts = Vec::new();
    for iface in interfaces {
        if iface.is_loopback() {
            continue;
        }
        let if_addrs::IfAddr::V4(v4) = iface.addr else {
            continue;
        };
        let (ip, mask) = (u32::from(v4.ip), u32::from(v4.netmask));
        if mask == 0 {
            continue;
        }
        let (mut first, mut last) = ((ip & mask) + 1, (ip | !mask).saturating_sub(1));
        if last.saturating_sub(first) > 254 {
            first = (ip & 0xffff_ff00) + 1;
            last = first | 0xff;
        }
        hosts.extend(
            (first..=last)
                .filter(|&host| host != ip)
                .map(Ipv4Addr::from),
        );
    }
    hosts.sort_unstable();
    hosts.dedup();
    hosts
}

/// The IPv4 neighbours the kernel has resolved.
fn neighbours() -> Vec<Ipv4Addr> {
    let Ok(text) = std::fs::read_to_string("/proc/net/arp") else {
        tracing::debug!("no /proc/net/arp; every address on the subnet is a candidate");
        return subnet_hosts();
    };
    let mut ips: Vec<Ipv4Addr> = text
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut cols = line.split_whitespace();
            let ip = cols.next()?;
            // Columns: address, HW type, flags, HW address, mask, device.
            let hw = cols.nth(2)?;
            (hw != "00:00:00:00:00:00").then(|| ip.parse().ok())?
        })
        .collect();
    ips.sort_unstable();
    ips.dedup();
    ips
}

fn discovery_targets(
    robot_ip: Option<Ipv4Addr>,
    robot_port: Option<u16>,
    last_address: Option<SocketAddr>,
) -> Vec<SocketAddr> {
    if let Some(ip) = robot_ip {
        return match robot_port {
            Some(port) => vec![SocketAddr::from((ip, port))],
            None => last_address.into_iter().filter(|a| a.ip() == ip).collect(),
        };
    }

    // The EBO does not answer LAN_PORT; this only finds a TUTK device that
    // does. The directed broadcast comes from the interface list rather than a
    // route lookup, so it works with no default route.
    let mut targets = vec![SocketAddr::from((Ipv4Addr::BROADCAST, LAN_PORT))];
    targets.extend(last_address);
    targets.extend(
        broadcast_addresses()
            .into_iter()
            .map(|ip| SocketAddr::new(IpAddr::V4(ip), LAN_PORT)),
    );
    targets
}

/// The IPv4 broadcast address of every non-loopback interface.
fn broadcast_addresses() -> Vec<Ipv4Addr> {
    let Ok(interfaces) = if_addrs::get_if_addrs() else {
        tracing::debug!("cannot list interfaces; using the global broadcast address only");
        return Vec::new();
    };
    interfaces
        .into_iter()
        .filter(|iface| !iface.is_loopback())
        .filter_map(|iface| {
            let if_addrs::IfAddr::V4(v4) = iface.addr else {
                return None;
            };
            v4.broadcast.or_else(|| {
                let (ip, mask) = (u32::from(v4.ip), u32::from(v4.netmask));
                (mask != 0).then(|| Ipv4Addr::from((ip & mask) | !mask))
            })
        })
        .collect()
}

fn put16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

/// TUTK discovery packet (`0x0601`) for stage 1 (with auth key) or stage 2.
fn msg_disco(uid: &str, auth_key: &str, sid: [u8; 8], stage: u8) -> Vec<u8> {
    let mut b = vec![0u8; 88];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x02]);
    put16(&mut b, 4, 72);
    put16(&mut b, 8, CMD_DISCO_REQ);
    put16(&mut b, 10, 0x0021);
    let body = &mut b[16..];
    copy_str(&mut body[..20], uid, 20);
    body[36..40].copy_from_slice(&TUTK_VERSION);
    body[40..48].copy_from_slice(&sid);
    body[48] = stage;
    if stage == 1 && !auth_key.is_empty() {
        copy_str(&mut body[58..], auth_key, 8);
    }
    b
}

/// TUTK session state packet (`0x0401` / `0x0402` / `0x0404`).
fn msg_session(uid: &str, sid: [u8; 8], cmd: u16) -> Vec<u8> {
    let mut b = vec![0u8; 52];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x02]);
    put16(&mut b, 4, 36);
    put16(&mut b, 8, cmd);
    put16(&mut b, 10, 0x0033);
    let body = &mut b[16..];
    copy_str(&mut body[..20], uid, 20);
    body[20..28].copy_from_slice(&sid);
    body[32..36].copy_from_slice(&TUTK_VERSION);
    b
}

/// Bytes a data packet's body adds on top of the payload.
const DATA_BODY_OVERHEAD: usize = 12;

/// IOTC data packet carrying a `ClientHello` probe, AV data or an RDT payload.
fn msg_tx_data(
    sid: [u8; 8],
    seq: u16,
    channel: u8,
    payload: &[u8],
    flag: u8,
    body_size: u16,
) -> Vec<u8> {
    let mut b = vec![0u8; 16 + usize::from(body_size)];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x0b]);
    put16(&mut b, 4, body_size);
    put16(&mut b, 6, seq);
    put16(&mut b, 8, CMD_DATA_TX);
    put16(&mut b, 10, 0x0021);
    b[12] = sid[0];
    b[13] = sid[1];
    b[14] = channel;
    b[15] = flag;
    put32(&mut b, 16, 0x0000_000c);
    b[20..28].copy_from_slice(&sid);
    b[28..].copy_from_slice(payload);
    b
}

/// IOTC control packet with an 8-byte body: the echoed payload for a
/// keepalive, the session id for a close.
fn msg_control(cmd: u16, body: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 24];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x0a]);
    put16(&mut b, 4, 8);
    put16(&mut b, 8, cmd);
    put16(&mut b, 10, 0x0021);
    let n = body.len().min(8);
    b[16..16 + n].copy_from_slice(&body[..n]);
    b
}

fn copy_str(dst: &mut [u8], src: &str, max: usize) {
    let n = src.len().min(max).min(dst.len());
    dst[..n].copy_from_slice(&src.as_bytes()[..n]);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disco_packet_shape() {
        let p = msg_disco("0123456789ABCDEFGHIJ", "ABC12345", [1; 8], 1);
        assert_eq!(p.len(), 88);
        assert_eq!(&p[..4], &[0x04, 0x02, 0x1e, 0x02]);
        assert_eq!(u16::from_le_bytes([p[8], p[9]]), CMD_DISCO_REQ);
        assert_eq!(&p[16..36], b"0123456789ABCDEFGHIJ");
        assert_eq!(&p[74..82], b"ABC12345");
    }

    #[test]
    fn tx_data_shape() {
        let p = msg_tx_data([9; 8], 7, 0, &[0xaa, 0xbb], 0, 14);
        assert_eq!(p.len(), 16 + 12 + 2);
        assert_eq!(u16::from_le_bytes([p[4], p[5]]), 14);
        assert_eq!(u16::from_le_bytes([p[6], p[7]]), 7);
        assert_eq!(u16::from_le_bytes([p[8], p[9]]), CMD_DATA_TX);
        assert_eq!(p[14], 0);
        assert_eq!(&p[20..28], &[9; 8]);
        assert_eq!(&p[28..], &[0xaa, 0xbb]);
    }

    /// The bytes `IOTC_Session_Close` builds for a direct LAN session.
    #[test]
    fn close_packet_matches_the_tutk_library() {
        assert_eq!(
            hex::encode(msg_control(CMD_SESSION_CLOSE, &[1, 2, 3, 4, 5, 6, 7, 8])),
            "04021e0a0800000017042100000000000102030405060708"
        );
    }
}
