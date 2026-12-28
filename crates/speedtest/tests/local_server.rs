//! Measures a server on this computer whose speed is known. It isn't Cloudflare, so this
//! also shows that nothing but `Server` depends on who runs the servers.

use std::net::Ipv4Addr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netsplit_speedtest::server::Server;
use netsplit_speedtest::{run, Event, Failure, Line, Plan, Refusal, Report};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpSocket, TcpStream};
use tokio::sync::mpsc;

/// Windows' loopback adapter.
const LOOPBACK: u32 = 1;
const CHUNK: usize = 8 * 1024;

/// Shares a fixed speed between all connections.
struct Limit {
    mbps: f64,
    next: Mutex<Instant>,
}

impl Limit {
    async fn wait(&self, bytes: usize) {
        let until = {
            let mut next = self.next.lock().unwrap();
            let start = (*next).max(Instant::now() - Duration::from_millis(20));
            *next = start + Duration::from_secs_f64(bytes as f64 * 8.0 / 1e6 / self.mbps);
            *next
        };
        tokio::time::sleep_until(until.into()).await;
    }
}

async fn serve(stream: TcpStream, limit: Arc<Limit>) -> std::io::Result<()> {
    let mut stream = BufReader::with_capacity(CHUNK, stream);
    loop {
        let (mut first, mut length) = (String::new(), 0usize);
        loop {
            let mut line = String::new();
            if stream.read_line(&mut line).await? == 0 {
                return Ok(());
            }
            if first.is_empty() {
                first = line.clone();
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                length = value.trim().parse().unwrap();
            }
            if line == "\r\n" {
                break;
            }
        }
        let mut chunk = [0u8; CHUNK];
        if let Some(size) = first.strip_prefix("GET /garbage/") {
            let mut left: usize = size.split(' ').next().unwrap().parse().unwrap();
            // Without a length, the way some servers do it: the end is a closed connection.
            stream.write_all(b"HTTP/1.1 200 OK\r\n\r\n").await?;
            while left > 0 {
                let n = left.min(CHUNK);
                limit.wait(n).await;
                stream.write_all(&chunk[..n]).await?;
                left -= n;
            }
            return Ok(());
        } else if first.starts_with("POST /empty ") {
            while length > 0 {
                let n = stream.read(&mut chunk[..length.min(CHUNK)]).await?;
                if n == 0 {
                    return Ok(());
                }
                limit.wait(n).await;
                length -= n;
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
                .await?;
        } else {
            stream
                .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 90\r\nContent-Length: 0\r\n\r\n")
                .await?;
        }
    }
}

async fn start_server(
    mbps: f64,
    request_bytes: u64,
    download: fn(u64) -> String,
) -> &'static Server {
    let socket = TcpSocket::new_v4().unwrap();
    // Otherwise Windows takes in megabytes that this server hasn't read yet.
    socket.set_recv_buffer_size(64 * 1024).unwrap();
    socket.bind((Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let listener = socket.listen(64).unwrap();
    let port = listener.local_addr().unwrap().port();
    let limit = Arc::new(Limit {
        mbps,
        next: Mutex::new(Instant::now()),
    });
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(serve(stream, limit.clone()));
        }
    });
    Box::leak(Box::new(Server {
        name: "Local",
        host: "127.0.0.1",
        port,
        tls: false,
        download,
        upload: |_| "/empty".into(),
        headers: "X-Test: 1\r\n",
        request_bytes,
    }))
}

fn line(max_bytes: Option<u64>) -> Line {
    Line {
        if_index: LOOPBACK,
        address: Ipv4Addr::LOCALHOST,
        router: Some(Ipv4Addr::LOCALHOST),
        max_bytes,
    }
}

async fn test(server: &'static Server, lines: &[Line]) -> (Vec<Report>, Vec<Event>) {
    let plan = Plan {
        quiet: Duration::from_millis(500),
        transfer: Duration::from_secs(6),
    };
    let (events, mut received) = mpsc::unbounded_channel();
    let reports = run(lines, plan, server, events).await;
    let mut all = Vec::new();
    while let Some(event) = received.recv().await {
        all.push(event);
    }
    (reports, all)
}

fn assert_close(what: &str, measured: f64, expected: f64) {
    assert!(
        (measured - expected).abs() <= expected * 0.1,
        "{what}: measured {measured:.1} Mbps, expected {expected}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn measures_the_real_speed_and_splits_it_between_lines() {
    let server = start_server(80.0, 50_000_000, |bytes| {
        // Small, so that connections have to ask again and again.
        format!("/garbage/{}", bytes.min(2_000_000))
    })
    .await;
    let (reports, events) = test(server, &[line(None), line(None)]).await;
    let speeds = |f: fn(&Report) -> f64| reports.iter().map(f).sum::<f64>();
    assert_close(
        "download",
        speeds(|r| r.download.as_ref().unwrap().mbps),
        80.0,
    );
    assert_close("upload", speeds(|r| r.upload.as_ref().unwrap().mbps), 80.0);
    assert!(reports.iter().all(|r| r.router.is_some()));
    for wanted in [0, 1] {
        let live = |e: &&Event| matches!(e, Event::Speed { line, .. } if *line == wanted);
        assert!(events.iter().filter(live).count() > 50);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn measures_a_slow_line() {
    let server = start_server(3.0, 50_000_000, |bytes| format!("/garbage/{bytes}")).await;
    let (reports, _) = test(server, &[line(None)]).await;
    assert_close("download", reports[0].download.as_ref().unwrap().mbps, 3.0);
    assert_close("upload", reports[0].upload.as_ref().unwrap().mbps, 3.0);
}

#[tokio::test(flavor = "multi_thread")]
async fn stops_at_the_data_limit() {
    let server = start_server(80.0, 2_000_000, |bytes| format!("/garbage/{bytes}")).await;
    let (reports, _) = test(server, &[line(Some(20_000_000))]).await;
    for speed in [&reports[0].download, &reports[0].upload] {
        let used = speed.as_ref().unwrap().bytes;
        assert!((20_000_000..23_000_000).contains(&used), "used {used}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn says_so_when_the_data_limit_is_too_small() {
    let server = start_server(80.0, 2_000_000, |bytes| format!("/garbage/{bytes}")).await;
    let (reports, _) = test(server, &[line(Some(2_000_000))]).await;
    assert_eq!(reports[0].download, Err(Failure::DataLimit));
}

#[tokio::test(flavor = "multi_thread")]
async fn says_so_when_the_server_refuses() {
    let server = start_server(80.0, 2_000_000, |_| "/not-for-you".into()).await;
    let (reports, _) = test(server, &[line(None)]).await;
    let refusal = Refusal {
        status: 429,
        retry_after: Some(Duration::from_secs(90)),
    };
    assert_eq!(reports[0].download, Err(Failure::Refused(refusal)));
    assert!(reports[0].upload.is_ok(), "the other direction still works");
}
