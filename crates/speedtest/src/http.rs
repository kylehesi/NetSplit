//! Just enough HTTP/1.1 to move bytes through one network adapter.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use netsplit_engine::bind;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_native_tls::native_tls;

use crate::server::Server;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(8);
const CHUNK: usize = 16 * 1024;
/// What Windows buffers for us per connection. Fixed, because that is how we know how much
/// of what we have written is still on this computer: while uploading, the buffer is full.
/// Large enough for 80 Mbps per connection to a server 100 ms away.
const SEND_BUFFER: usize = 1024 * 1024;
/// Servers may limit how much an address asks for, no matter how much of it is used. So the
/// first download is small and each one after it twice as large, up to `request_bytes`.
const FIRST_DOWNLOAD: u64 = 10_000_000;
const MAX_HEAD: usize = 16 * 1024;

trait Io: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refusal {
    /// HTTP status, 429 if we have used the server too much.
    pub status: u16,
    /// When the server says to try again.
    pub retry_after: Option<Duration>,
}

#[derive(Debug)]
pub enum Error {
    /// The server answered, but didn't do what we asked.
    Refused(Refusal),
    Network(io::Error),
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Self::Network(e)
    }
}

struct Head {
    status: u16,
    /// `None`: the body goes on until the server closes the connection.
    length: Option<u64>,
    retry_after: Option<Duration>,
}

pub struct Connection {
    io: Box<dyn Io>,
    server: &'static Server,
    next_download: u64,
    /// Payload that got through, added up for all connections of a line.
    moved: Arc<AtomicU64>,
    /// How much of `SEND_BUFFER` hasn't been filled yet.
    buffer_left: u64,
    /// The start of a body that arrived together with its head.
    early: usize,
    chunk: Vec<u8>,
}

impl Connection {
    pub async fn open(
        server: &'static Server,
        address: SocketAddr,
        if_index: u32,
        moved: Arc<AtomicU64>,
    ) -> io::Result<Self> {
        let open = async {
            let tcp = bind::connect_tcp(address, if_index).await?;
            // Closing must not send megabytes that are still buffered.
            tcp.set_zero_linger()?;
            socket2::SockRef::from(&tcp).set_send_buffer_size(SEND_BUFFER)?;
            let io: Box<dyn Io> = if server.tls {
                let tls = native_tls::TlsConnector::new().map_err(io::Error::other)?;
                let tls = tokio_native_tls::TlsConnector::from(tls);
                let stream = tls.connect(server.host, tcp).await;
                Box::new(stream.map_err(io::Error::other)?)
            } else {
                Box::new(tcp)
            };
            Ok(Self {
                io,
                server,
                next_download: FIRST_DOWNLOAD,
                moved,
                buffer_left: SEND_BUFFER as u64,
                early: 0,
                chunk: vec![0; CHUNK],
            })
        };
        tokio::time::timeout(CONNECT_TIMEOUT, open)
            .await
            .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "timed out"))?
    }

    /// Fetches one request's worth of data and throws it away. `false`: the connection
    /// can't be used again.
    pub async fn download(&mut self) -> Result<bool, Error> {
        let path = (self.server.download)(self.next_download.min(self.server.request_bytes));
        self.next_download *= 2;
        self.send_head("GET", &path, None).await?;
        self.finish(true).await
    }

    /// Sends one request's worth of zeros (TLS makes them look random on the way).
    pub async fn upload(&mut self) -> Result<bool, Error> {
        let bytes = self.server.request_bytes;
        let path = (self.server.upload)(bytes);
        self.send_head("POST", &path, Some(bytes)).await?;
        self.chunk.fill(0);
        let mut left = bytes;
        while left > 0 {
            let n = left.min(CHUNK as u64) as usize;
            if let Err(e) = self.io.write_all(&self.chunk[..n]).await {
                // A server that refuses may answer and hang up without reading on.
                let answer = tokio::time::timeout(Duration::from_secs(1), self.finish(false)).await;
                return match answer {
                    Ok(Err(refused @ Error::Refused(_))) => Err(refused),
                    _ => Err(e.into()),
                };
            }
            left -= n as u64;
            // The first megabyte only fills the buffer. After that, there is room for more
            // exactly when the server has confirmed as much.
            let buffered = self.buffer_left.min(n as u64);
            self.buffer_left -= buffered;
            self.moved.fetch_add(n as u64 - buffered, Ordering::Relaxed);
        }
        self.io.flush().await?;
        self.finish(false).await
    }

    async fn send_head(&mut self, method: &str, path: &str, body: Option<u64>) -> io::Result<()> {
        let Server { host, headers, .. } = self.server;
        let body = body.map_or(String::new(), |bytes| {
            format!("Content-Type: application/octet-stream\r\nContent-Length: {bytes}\r\n")
        });
        let head = format!(
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: NetSplit\r\nAccept: */*\r\n{headers}{body}\r\n"
        );
        self.io.write_all(head.as_bytes()).await?;
        self.io.flush().await
    }

    /// Reads the answer to the end; `count`: it is what we are measuring.
    async fn finish(&mut self, count: bool) -> Result<bool, Error> {
        let head = self.read_head().await?;
        if !(200..300).contains(&head.status) {
            return Err(Error::Refused(Refusal {
                status: head.status,
                retry_after: head.retry_after,
            }));
        }
        let mut read = 0;
        let mut arrived = |n: usize| {
            if count {
                self.moved.fetch_add(n as u64, Ordering::Relaxed);
            }
            read += n as u64;
            read
        };
        let mut read = arrived(self.early);
        while head.length.is_none_or(|length| read < length) {
            match self.io.read(&mut self.chunk).await? {
                0 if head.length.is_none() => return Ok(false),
                0 => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                n => read = arrived(n),
            }
        }
        Ok(true)
    }

    async fn read_head(&mut self) -> io::Result<Head> {
        let mut data = Vec::new();
        loop {
            let n = self.io.read(&mut self.chunk).await?;
            if n == 0 {
                return Err(io::ErrorKind::UnexpectedEof.into());
            }
            data.extend_from_slice(&self.chunk[..n]);
            if let Some(end) = data.windows(4).position(|w| w == b"\r\n\r\n") {
                self.early = data.len() - end - 4;
                return parse_head(&String::from_utf8_lossy(&data[..end]))
                    .ok_or_else(|| io::Error::other("the server's answer isn't HTTP"));
            }
            if data.len() > MAX_HEAD {
                return Err(io::Error::other("the server's answer isn't HTTP"));
            }
        }
    }
}

fn parse_head(head: &str) -> Option<Head> {
    let mut lines = head.split("\r\n");
    let status = lines.next()?.strip_prefix("HTTP/1.")?;
    let status = status.split(' ').nth(1)?.parse().ok()?;
    let fields: Vec<_> = lines.filter_map(|line| line.split_once(':')).collect();
    let number = |wanted: &str| {
        let (_, value) = fields
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(wanted))?;
        value.trim().parse().ok()
    };
    Some(Head {
        status,
        length: number("content-length"),
        retry_after: number("retry-after").map(Duration::from_secs),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn understands_answers() {
        let head = parse_head("HTTP/1.1 200 OK\r\ncontent-length: 25\r\nServer: x").unwrap();
        assert_eq!((head.status, head.length), (200, Some(25)));
        let head = parse_head("HTTP/1.1 403 Forbidden").unwrap();
        assert_eq!((head.status, head.length), (403, None));
        let head = parse_head("HTTP/1.1 429 Too Many Requests\r\nRetry-After: 60").unwrap();
        assert_eq!(head.retry_after, Some(Duration::from_secs(60)));
        assert!(parse_head("SSH-2.0-OpenSSH").is_none());
    }
}
