//! Frame-level test of the IOTC discovery/session/data path against a tiny
//! mock robot. This does not replace testing against real hardware, but it
//! catches framing and obfuscation regressions.

use std::net::Ipv4Addr;
use std::time::Duration;

use ebo_rs::tutk::iotc::Iotc;
use ebo_rs::tutk::transcode::{reverse_transcode_blob, transcode_blob};
use tokio::net::UdpSocket;

fn put16(b: &mut [u8], off: usize, v: u16) {
    b[off..off + 2].copy_from_slice(&v.to_le_bytes());
}

fn put32(b: &mut [u8], off: usize, v: u32) {
    b[off..off + 4].copy_from_slice(&v.to_le_bytes());
}

fn cmd(data: &[u8]) -> u16 {
    if data.len() < 10 {
        return 0;
    }
    u16::from_le_bytes([data[8], data[9]])
}

fn response(cmd_id: u16) -> Vec<u8> {
    let mut b = vec![0u8; 32];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x02]);
    put16(&mut b, 4, 16);
    put16(&mut b, 8, cmd_id);
    put16(&mut b, 10, 0x0021);
    transcode_blob(&b)
}

fn data_rx(channel: u8, payload: &[u8]) -> Vec<u8> {
    let body = 12 + payload.len();
    let mut b = vec![0u8; 16 + body];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x0b]);
    put16(
        &mut b,
        4,
        u16::try_from(body).expect("test packet fits in u16"),
    );
    put16(&mut b, 8, 0x0408);
    put16(&mut b, 10, 0x0021);
    b[14] = channel;
    b[15] = 1;
    put32(&mut b, 16, 0x0c);
    b[28..].copy_from_slice(payload);
    transcode_blob(&b)
}

#[tokio::test]
async fn discovery_session_and_data_roundtrip() {
    // An ephemeral port, passed to the client as `robot_port`: binding the
    // protocol's fixed port would make this test skip itself whenever anything
    // else holds it, including the sibling mock test running in parallel.
    let server = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .expect("bind mock robot");
    let port = server.local_addr().expect("mock robot address").port();

    let server_task = tokio::spawn(async move {
        let mut buf = [0u8; 2048];
        let mut client = None;
        loop {
            let Ok((n, from)) = server.recv_from(&mut buf).await else {
                return;
            };
            let data = reverse_transcode_blob(&buf[..n]);
            match cmd(&data) {
                0x0601 => {
                    let _ = server.send_to(&response(0x0602), from).await;
                }
                0x0401 => {
                    client = Some(from);
                    let _ = server.send_to(&response(0x0404), from).await;
                }
                0x0407 => {
                    assert_eq!(data[14], 0, "client data should use IOTC channel 0");
                    assert_eq!(&data[28..], b"ping");
                    let Some(to) = client else { continue };
                    let _ = server.send_to(&data_rx(0, b"pong"), to).await;
                }
                _ => {}
            }
        }
    });

    let iotc = Iotc::connect(
        "0123456789ABCDEFGHIJ",
        "ABC12345",
        Some(Ipv4Addr::LOCALHOST),
        Some(port),
        None,
    )
    .await
    .expect("mock discovery/session");
    let (sender, mut main_rx, _rdt_rx, _speaker_rx) = iotc.split();
    sender.send_dtls(0, b"ping").await.expect("send data");

    let pong = tokio::time::timeout(Duration::from_secs(3), main_rx.recv())
        .await
        .expect("data timeout")
        .expect("data");
    assert_eq!(pong, b"pong");

    server_task.abort();
}
