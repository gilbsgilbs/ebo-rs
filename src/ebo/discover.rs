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

/// A robot's locally reported TUTK credentials.
#[derive(Debug, Clone)]
pub struct Discovered {
    pub ip: Ipv4Addr,
    pub uid: String,
    pub token: String,
    pub token_id: String,
    pub privilege: u8,
}

/// Wait for the robot's provisioning announcement on UDP 9989.
///
/// # Errors
/// Returns an error on socket failure, timeout, or when the robot reports
/// that it is already linked to another account.
pub async fn wait_for_announcement(wait: Duration) -> Result<Ipv4Addr> {
    let socket = UdpSocket::bind(("0.0.0.0", 9989))
        .await
        .context("bind UDP 9989 (is another app listening?)")?;
    let mut buf = [0u8; 1024];
    let deadline = Instant::now() + wait;
    loop {
        let now = Instant::now();
        if now >= deadline {
            bail!("no robot announcement on UDP 9989 (put the robot in pairing mode and retry)");
        }
        let left = deadline - now;
        let got = timeout(left, socket.recv_from(&mut buf)).await;
        let Ok(Ok((n, from))) = got else {
            continue;
        };
        let text = String::from_utf8_lossy(&buf[..n]);
        if text.contains("I am ebo, please link me") {
            if let std::net::IpAddr::V4(ip) = from.ip() {
                return Ok(ip);
            }
        }
        if text.contains("I am ebo, do not link me") {
            bail!("robot is already linked to another account (pairing mode refused)");
        }
    }
}

/// Send a `UID_REQUEST` to the robot and parse `UID_REPORT`.
///
/// # Errors
/// Returns an error if the TCP connection, request, or response parsing fails.
pub async fn query_uid(ip: Ipv4Addr, user_id: &str) -> Result<Discovered> {
    let addr = SocketAddr::from((ip, 9990));
    let mut stream = timeout(Duration::from_secs(5), TcpStream::connect(addr))
        .await
        .context("TCP 9990 connect timeout")?
        .with_context(|| format!("connect to robot at {addr}"))?;

    let mut user = [0u8; 65];
    let bytes = user_id.as_bytes();
    let n = bytes.len().min(user.len());
    user[..n].copy_from_slice(&bytes[..n]);

    // UID_REQUEST (16), CRC extra 37.
    let request = mavlink::frame(16, &user, 37);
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
            Ok(Ok(0)) => bail!("robot closed TCP 9990 before replying"),
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e.into()),
            Err(_) => continue,
        };
        buf.extend_from_slice(&chunk[..n]);
        if let Some(report) = find_uid_report(&buf)? {
            return Ok(Discovered {
                ip,
                uid: report.uid,
                token: report.token,
                token_id: report.token_id,
                privilege: report.privilege,
            });
        }
        if buf.len() > 64 * 1024 {
            bail!("too much data before UID_REPORT");
        }
    }
}

struct UidReport {
    uid: String,
    token: String,
    token_id: String,
    privilege: u8,
}

fn find_uid_report(data: &[u8]) -> Result<Option<UidReport>> {
    let mut i = 0;
    while i < data.len() {
        let (header_len, payload_len, msgid): (usize, usize, u32) = match data[i] {
            0xfe => {
                if i + 6 > data.len() {
                    return Ok(None);
                }
                (6, data[i + 1] as usize, u32::from(data[i + 5]))
            }
            0xfd => {
                if i + 10 > data.len() {
                    return Ok(None);
                }
                let msgid = u32::from(data[i + 7])
                    | (u32::from(data[i + 8]) << 8)
                    | (u32::from(data[i + 9]) << 16);
                (10, data[i + 1] as usize, msgid)
            }
            _ => {
                i += 1;
                continue;
            }
        };
        let end = i + header_len + payload_len + 2;
        if end > data.len() {
            return Ok(None); // wait for more bytes
        }
        if msgid == 17 {
            let payload = &data[i + header_len..i + header_len + payload_len];
            if payload.len() < 33 + 65 + 65 + 1 {
                bail!("short UID_REPORT ({} bytes)", payload.len());
            }
            let uid = c_string(&payload[0..33]);
            let token = c_string(&payload[33..98]);
            let token_id = c_string(&payload[98..163]);
            let privilege = payload[163];
            return Ok(Some(UidReport {
                uid,
                token,
                token_id,
                privilege,
            }));
        }
        i = end;
    }
    Ok(None)
}

fn c_string(bytes: &[u8]) -> String {
    let end = bytes.iter().position(|&b| b == 0).unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uid_report_parses() {
        let mut payload = vec![0u8; 164];
        payload[..20].copy_from_slice(b"0123456789ABCDEFGHIJ");
        payload[33..33 + 4].copy_from_slice(b"tokn");
        payload[98..98 + 4].copy_from_slice(b"uuid");
        payload[163] = 1;
        let mut frame = vec![0xfe, 164, 0, 0, 0, 17];
        frame.extend_from_slice(&payload);
        frame.extend_from_slice(&[0, 0]);
        let r = find_uid_report(&frame).unwrap().unwrap();
        assert_eq!(r.uid, "0123456789ABCDEFGHIJ");
        assert_eq!(r.token, "tokn");
        assert_eq!(r.token_id, "uuid");
        assert_eq!(r.privilege, 1);
    }
}
