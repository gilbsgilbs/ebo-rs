//! Mock-robot test of the RDT packet layer (hello, server data + ack, client
//! data). This validates our framing, not the robot's exact state machine.

use std::net::Ipv4Addr;
use std::time::Duration;

use anyhow::{Result, ensure};
use ebo_rs::tutk::iotc::Iotc;
use ebo_rs::tutk::rdt::RdtChannel;
use ebo_rs::tutk::transcode::{reverse_transcode_blob, transcode_blob};
use tokio::net::UdpSocket;

const RDT_MAGIC: [u8; 4] = [0x5a, 0x97, 0xc2, 0xf1];
/// The instance id the mock robot announces.
const ROBOT_ID: u8 = 0x2b;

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

fn iotc_response(cmd_id: u16) -> Vec<u8> {
    let mut b = vec![0u8; 32];
    b[..4].copy_from_slice(&[0x04, 0x02, 0x1e, 0x02]);
    put16(&mut b, 4, 16);
    put16(&mut b, 8, cmd_id);
    put16(&mut b, 10, 0x0021);
    transcode_blob(&b)
}

fn iotc_data(channel: u8, payload: &[u8]) -> Vec<u8> {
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

fn rdt_seq(rdt: &[u8]) -> u64 {
    u64::from_le_bytes(rdt[8..16].try_into().expect("RDT sequence field"))
}

fn rdt_packet(kind: u8, seq: u64, local_id: u8, payload: &[u8]) -> Vec<u8> {
    let mut b = vec![0u8; 20];
    b[0..4].copy_from_slice(&RDT_MAGIC);
    b[4] = kind;
    b[5] = 5;
    put16(
        &mut b,
        6,
        u16::try_from(payload.len()).expect("test payload fits in u16"),
    );
    b[8..16].copy_from_slice(&seq.to_le_bytes());
    b[16] = u8::from(kind == 0x02);
    b[17] = local_id;
    b.extend_from_slice(payload);
    b
}

async fn mock_robot(server: UdpSocket) -> Result<()> {
    let mut buf = [0u8; 4096];
    let mut client = None;
    let mut hello = false;
    let mut data = false;
    let mut ack = false;
    while !(hello && data && ack) {
        let (n, from) = server.recv_from(&mut buf).await?;
        let p = reverse_transcode_blob(&buf[..n]);
        match cmd(&p) {
            0x0601 => {
                server.send_to(&iotc_response(0x0602), from).await?;
            }
            0x0401 => {
                client = Some(from);
                server.send_to(&iotc_response(0x0404), from).await?;
            }
            0x0407 => {
                ensure!(p[14] == 1, "RDT must use IOTC channel 1");
                let rdt = &p[28..];
                ensure!(rdt.len() >= 20, "short RDT packet");
                ensure!(rdt[0..4] == RDT_MAGIC, "bad RDT magic");
                let kind = rdt[4];
                let len = u16::from_le_bytes([rdt[6], rdt[7]]) as usize;
                let payload = &rdt[20..20 + len];
                match kind {
                    0x01 => {
                        hello = true;
                        let local_id = rdt[17];
                        let to = client.expect("session address");
                        server
                            .send_to(&iotc_data(1, &rdt_packet(0x01, 0, ROBOT_ID, b"")), to)
                            .await?;
                        server
                            .send_to(&iotc_data(1, &rdt_packet(0x02, 0, local_id, b"status")), to)
                            .await?;
                    }
                    // Data is type 0x02 in both directions and 0x46 is only
                    // ever an acknowledgement. The robot discards a payload
                    // sent as 0x46, so the mock must not accept one either.
                    0x02 => {
                        ensure!(payload == b"mav", "unexpected RDT payload");
                        ensure!(rdt[17] == ROBOT_ID, "data must carry the robot's id");
                        data = true;
                        let to = client.expect("session address");
                        server
                            .send_to(&iotc_data(1, &rdt_packet(0x46, rdt_seq(rdt), 0, b"")), to)
                            .await?;
                    }
                    0x46 => {
                        ensure!(payload.is_empty(), "0x46 is an ack and carries no payload");
                        ack = true;
                    }
                    other => anyhow::bail!("unexpected RDT type 0x{other:02x}"),
                }
            }
            _ => {}
        }
    }
    Ok(())
}

#[tokio::test]
async fn rdt_hello_data_and_ack() {
    let server = UdpSocket::bind(("127.0.0.1", 0))
        .await
        .expect("bind mock robot");
    let port = server.local_addr().expect("mock robot address").port();

    let mock = tokio::spawn(mock_robot(server));

    let iotc = Iotc::connect(
        "0123456789ABCDEFGHIJ",
        "ABC12345",
        Some(Ipv4Addr::LOCALHOST),
        Some(port),
        None,
    )
    .await
    .expect("mock discovery/session");
    let (sender, _main_rx, rdt_rx, _speaker_rx) = iotc.split();
    let mut rdt = RdtChannel::open(sender, rdt_rx).await.expect("open");
    let payload = tokio::time::timeout(Duration::from_secs(3), rdt.recv(Duration::from_secs(2)))
        .await
        .expect("recv timeout")
        .expect("recv")
        .expect("payload");
    assert_eq!(payload, b"status");

    rdt.send(b"mav").await.expect("send");
    tokio::time::timeout(Duration::from_secs(3), mock)
        .await
        .expect("mock timeout")
        .expect("mock task")
        .expect("mock result");
}
