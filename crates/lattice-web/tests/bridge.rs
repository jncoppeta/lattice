//! Live attach: a real `latticed`, a loopback bridge, and a second bridge that
//! reaches the first the way a remote PC is reached (a loopback forward).

use std::time::Duration;

use lattice_web::{ServeConfig, serve_listener};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

fn post(path: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
}

async fn http(addr: std::net::SocketAddr, request: &str) -> (u16, String) {
    let mut stream = TcpStream::connect(addr).await.unwrap();
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut buf))
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&buf);
    let status = text
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body = text.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
    (status, body)
}

#[tokio::test]
async fn local_bridge_controls_latticed_and_a_second_bridge_reaches_it() {
    let dir = tempfile::tempdir().unwrap();
    let runtime = dir.path().join("run");
    let data = dir.path().join("data");
    let daemon = latticed::RunningDaemon::start(&data, &runtime).unwrap();

    let remote_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let remote_addr = remote_listener.local_addr().unwrap();
    let remote_runtime = runtime.clone();
    let remote_state = dir.path().join("remote-state");
    let remote = tokio::spawn(async move {
        serve_listener(
            remote_listener,
            ServeConfig {
                runtime_dir: remote_runtime,
                state_dir: remote_state,
                token: None,
            },
        )
        .await
    });

    let (status, body) = http(
        remote_addr,
        "GET /api/health HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("lattice-web"));

    let (status, body) = http(
        remote_addr,
        "GET /api/bridge HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("\"daemon_ok\":true"), "{body}");

    let (status, body) = http(
        remote_addr,
        "GET /api/health HTTP/1.1\r\nHost: lui.omni-project.com\r\nX-Forwarded-For: 203.0.113.8\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(status, 200, "{body}");

    let (status, body) = http(
        remote_addr,
        &post(
            "/api/rpc?watch=1",
            r#"{"method":"seat.spawn_shell","params":{"seat_id":"web:shell"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 403, "{body}");

    let (status, body) = http(
        remote_addr,
        &post(
            "/api/rpc",
            r#"{"method":"seat.spawn_shell","params":{"seat_id":"web:shell","program":"sh"}}"#,
        ),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("web:shell"), "{body}");

    let mut local = Ws::open(remote_addr, "/ws?seat_id=web:shell").await;
    local.send_text(r#"{"type":"input","data":"echo lattice-web-ok\n"}"#).await;
    let seen = local.read_until("lattice-web-ok", Duration::from_secs(5)).await;
    assert!(
        seen.contains("lattice-web-ok"),
        "local attach did not show the shell output:\n{seen}"
    );

    let here = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let here_addr = here.local_addr().unwrap();
    let here_state = dir.path().join("here-state");
    let here_runtime = dir.path().join("here-run");
    let here_srv = tokio::spawn(async move {
        serve_listener(
            here,
            ServeConfig {
                runtime_dir: here_runtime,
                state_dir: here_state,
                token: None,
            },
        )
        .await
    });
    let add = post(
        "/api/machines",
        &format!(
            r#"{{"mode":"ssh","label":"remote","ssh":"127.0.0.1","remote_port":{}}}"#,
            remote_addr.port()
        ),
    );
    let (status, body) = http(here_addr, &add).await;
    assert_eq!(status, 201, "{body}");

    let mut remote_bridge = String::new();
    for _ in 0..40 {
        let (status, body) = http(
            here_addr,
            "GET /api/machines/m1/api/bridge HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
        )
        .await;
        if status == 200 && body.contains("\"daemon_ok\":true") {
            remote_bridge = body;
            break;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
    assert!(
        remote_bridge.contains("\"daemon_ok\":true"),
        "ssh forward did not reach the remote daemon: {remote_bridge}"
    );

    let mut far = Ws::open(here_addr, "/api/machines/m1/ws?seat_id=web:shell").await;
    let far_seen = far.read_until("lattice-web-ok", Duration::from_secs(5)).await;
    assert!(
        far_seen.contains("lattice-web-ok"),
        "remote attach did not show the seat:\n{far_seen}"
    );

    drop(local);
    drop(far);
    remote.abort();
    here_srv.abort();
    daemon.shutdown().await;
}

struct Ws {
    stream: TcpStream,
    buf: Vec<u8>,
}

impl Ws {
    async fn open(addr: std::net::SocketAddr, path: &str) -> Self {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n"
        );
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = Vec::new();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            if tokio::time::Instant::now() > deadline {
                panic!("no websocket upgrade: {}", String::from_utf8_lossy(&buf));
            }
            let mut byte = [0u8; 1];
            stream.read_exact(&mut byte).await.unwrap();
            buf.push(byte[0]);
        }
        let head = String::from_utf8_lossy(&buf);
        assert!(head.starts_with("HTTP/1.1 101"), "{head}");
        assert!(head.contains("s3pPLMBiTxaQ9kYGzzhZRbK+xOo="), "{head}");
        Self { stream, buf: Vec::new() }
    }

    async fn send_text(&mut self, text: &str) {
        let payload = text.as_bytes();
        let mask = [0x11u8, 0x22, 0x33, 0x44];
        let mut frame = Vec::new();
        frame.push(0x81);
        assert!(payload.len() < 126);
        frame.push(0x80 | payload.len() as u8);
        frame.extend_from_slice(&mask);
        for (i, byte) in payload.iter().enumerate() {
            frame.push(byte ^ mask[i % 4]);
        }
        self.stream.write_all(&frame).await.unwrap();
        self.stream.flush().await.unwrap();
    }

    async fn read_until(&mut self, needle: &str, limit: Duration) -> String {
        let deadline = tokio::time::Instant::now() + limit;
        let mut text = String::new();
        while tokio::time::Instant::now() < deadline {
            if let Some(payload) = self.next_payload().await {
                text.push_str(&String::from_utf8_lossy(&payload));
                if text.contains(needle) {
                    return text;
                }
            }
        }
        text
    }

    async fn next_payload(&mut self) -> Option<Vec<u8>> {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        loop {
            if let Some(payload) = take_frame(&mut self.buf) {
                return Some(payload);
            }
            if tokio::time::Instant::now() > deadline {
                return None;
            }
            let mut chunk = [0u8; 4096];
            match tokio::time::timeout(Duration::from_millis(200), self.stream.read(&mut chunk)).await {
                Ok(Ok(0)) | Ok(Err(_)) | Err(_) => return None,
                Ok(Ok(n)) => self.buf.extend_from_slice(&chunk[..n]),
            }
        }
    }
}

fn take_frame(buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    if buf.len() < 2 {
        return None;
    }
    let mut len = (buf[1] & 0x7f) as usize;
    let masked = buf[1] & 0x80 != 0;
    let mut pos = 2;
    if len == 126 {
        if buf.len() < 4 {
            return None;
        }
        len = u16::from_be_bytes([buf[2], buf[3]]) as usize;
        pos = 4;
    }
    if masked {
        pos += 4;
    }
    if buf.len() < pos + len {
        return None;
    }
    let mut payload = buf[pos..pos + len].to_vec();
    if masked {
        let mask = buf[pos - 4..pos].to_vec();
        for (i, byte) in payload.iter_mut().enumerate() {
            *byte ^= mask[i % 4];
        }
    }
    buf.drain(..pos + len);
    Some(payload)
}
