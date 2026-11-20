//! Phone-free credential discovery.
//!
//! The ROLA app provisions a robot over a small local `MAVLink` service:
//! the robot announces itself on UDP 9989 and accepts a TCP connection on
//! port 9990. A `UID_REQUEST` (message 16) carrying the numeric Enabot user
//! id is answered with `UID_REPORT` (message 17) containing the TUTK UID,
//! token value and token id. No cloud login is involved.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UdpSocket};
use tokio::time::{Instant, timeout};

use super::mavlink;

/// UDP port the robot announces itself on while unlinked.
const ANNOUNCE_PORT: u16 = 9989;
/// TCP port serving the local provisioning `MAVLink` service.
const PROVISION_PORT: u16 = 9990;
/// What an unlinked robot broadcasts, and what a linked one answers instead.
const ANNOUNCE_READY: &str = "I am ebo, please link me";
const ANNOUNCE_LINKED: &str = "I am ebo, do not link me";

/// A robot's locally reported TUTK credentials.
#[derive(Debug, Clone)]
pub struct Discovered {
    pub ip: Ipv4Addr,
    pub report: mavlink::UidReport,
}

/// Wait for the robot's provisioning announcement on UDP 9989.
///
/// # Errors
/// Returns an error on socket failure, timeout, or when the robot reports
/// that it is already linked to another account.
pub async fn wait_for_announcement(wait: Duration) -> Result<Ipv4Addr> {
    let socket = UdpSocket::bind(("0.0.0.0", ANNOUNCE_PORT))
        .await
        .with_context(|| format!("bind UDP {ANNOUNCE_PORT} (is another app listening?)"))?;
    let mut buf = [0u8; 1024];
    let deadline = Instant::now() + wait;
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!(
                "no robot announcement on UDP {ANNOUNCE_PORT} \
                 (put the robot in pairing mode and retry)"
            );
        }
        let left = deadline - now;
        let got = timeout(left, socket.recv_from(&mut buf)).await;
        let Ok(Ok((n, from))) = got else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf[..n]);
        if text.contains(ANNOUNCE_READY)
            && let std::net::IpAddr::V4(ip) = from.ip()
        {
            return Ok(ip);
        }
        if text.contains(ANNOUNCE_LINKED) {
            bail!("robot is already linked to another account (pairing mode refused)");
        }
    }
}

/// Send a `UID_REQUEST` to the robot and parse `UID_REPORT`.
///
/// # Errors
/// Returns an error if the TCP connection, request, or response parsing fails.
pub async fn query_uid(ip: Ipv4Addr, user_id: &str) -> Result<Discovered> {
    let addr = SocketAddr::from((ip, PROVISION_PORT));
    let mut stream = timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .with_context(|| format!("TCP {PROVISION_PORT} connect timeout"))?
        .with_context(|| {
            format!(
                "connect to robot at {addr}: the provisioning service only listens while \
                 the robot is unlinked, so put it in pairing mode first"
            )
        })?;

    let request = mavlink::uid_request_frame(user_id);
    stream.write_all(&request).await?;
    stream.flush().await?;

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut buf = Vec::new();
    let mut chunk = [0u8; 512];
    let mut last_send = Instant::now();
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!(
                "no UID_REPORT from robot (check the user id and that the robot is \
                 in pairing/local mode)"
            );
        }
        if last_send.elapsed() >= Duration::from_secs(1) {
            stream.write_all(&request).await?;
            stream.flush().await?;
            last_send = now;
        }
        let left = (deadline - now).min(Duration::from_secs(1));
        let n = match timeout(left, stream.read(&mut chunk)).await {
            Ok(Ok(0)) => bail!("robot closed TCP {PROVISION_PORT} before replying"),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => continue,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(frame) = mavlink::frames(&buf).find(|f| f.msgid == mavlink::MSG_UID_REPORT) {
            let report = mavlink::UidReport::parse(frame.payload)?;
            return Ok(Discovered { ip, report });
        }
        if buf.len() > 64 * 1024 {
            bail!("too much data before UID_REPORT");
        }
    }
}
