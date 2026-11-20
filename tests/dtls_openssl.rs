#![warn(clippy::pedantic)]

//! Interoperability test for the minimal DTLS client against OpenSSL's
//! `s_server` (an independent DTLS 1.2 implementation).
//!
//! The test is skipped when OpenSSL or the required PSK cipher suite is not
//! available.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use ebo_rs::tutk::dtls::{DtlsSession, DtlsTransport, derive_psk};
use tokio::net::UdpSocket;

struct UdpTransport {
    socket: UdpSocket,
}

#[async_trait::async_trait]
impl DtlsTransport for UdpTransport {
    async fn send_record(&self, record: &[u8]) -> anyhow::Result<()> {
        self.socket.send(record).await?;
        Ok(())
    }

    async fn recv_record(&mut self) -> anyhow::Result<Vec<u8>> {
        let mut buf = vec![0u8; 4096];
        let n = self.socket.recv(&mut buf).await?;
        buf.truncate(n);
        Ok(buf)
    }
}

struct Server(Child);
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn openssl_supports_test() -> bool {
    let Ok(out) = Command::new("openssl")
        .args(["ciphers", "-v", "ECDHE-PSK-CHACHA20-POLY1305"])
        .output()
    else {
        return false;
    };
    out.status.success()
        && String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.starts_with("ECDHE-PSK-CHACHA20-POLY1305"))
}

fn free_udp_port() -> u16 {
    let s = std::net::UdpSocket::bind("127.0.0.1:0").expect("bind");
    s.local_addr().expect("local addr").port()
}

#[tokio::test]
async fn openssl_ecdhe_psk_chacha20_handshake_and_echo() {
    if !openssl_supports_test() {
        eprintln!("skipping: OpenSSL does not support ECDHE-PSK-CHACHA20-POLY1305");
        return;
    }

    let account = "testaccount";
    let token = "correct horse battery staple";
    let psk = hex::encode(derive_psk(token));
    let port = free_udp_port();

    let child = Command::new("openssl")
        .args([
            "s_server",
            "-dtls1_2",
            "-nocert",
            "-accept",
            &format!("127.0.0.1:{port}"),
            "-psk",
            &psk,
            "-psk_identity",
            &format!("AUTHTKN_{account}"),
            "-psk_hint",
            "tutk-test-hint",
            "-cipher",
            "ECDHE-PSK-CHACHA20-POLY1305",
            "-quiet",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn openssl s_server");
    let mut server = Server(child);

    // Give s_server a moment to bind. If it exits, show its stderr.
    tokio::time::sleep(Duration::from_millis(250)).await;
    if let Some(status) = server.0.try_wait().expect("try_wait") {
        let mut err = String::new();
        if let Some(mut stderr) = server.0.stderr.take() {
            let _ = stderr.read_to_string(&mut err);
        }
        panic!("openssl s_server exited early: {status}\n{err}");
    }

    let socket = UdpSocket::bind("127.0.0.1:0").await.expect("bind client");
    socket
        .connect(("127.0.0.1", port))
        .await
        .expect("connect client");

    let mut dtls = tokio::time::timeout(
        Duration::from_secs(10),
        DtlsSession::connect(Box::new(UdpTransport { socket }), account, token),
    )
    .await
    .expect("DTLS handshake timeout")
    .expect("DTLS handshake");

    // In quiet mode s_server forwards its stdin to the DTLS peer. This checks
    // the server -> client application-data direction; the handshake and the
    // server's Finished already authenticate the client -> server direction.
    // s_server -quiet prints received plaintext to stdout; use that as an
    // independent check of the client -> server application-data direction.
    let server_stdout = server.0.stdout.take().expect("child stdout");
    let (line_tx, line_rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(server_stdout).lines().map_while(Result::ok) {
            if line_tx.send(line).is_err() {
                break;
            }
        }
    });

    dtls.send_app(b"from client\n").await.expect("send app");
    let received = line_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("server stdout timeout");
    assert_eq!(received, "from client");

    let mut server_stdin = server.0.stdin.take().expect("child stdin");
    server_stdin
        .write_all(b"from server\n")
        .expect("write stdin");
    server_stdin.flush().expect("flush stdin");

    let reply = tokio::time::timeout(Duration::from_secs(5), dtls.recv_app())
        .await
        .expect("response timeout")
        .expect("recv app");
    assert_eq!(reply, b"from server\n");
}
