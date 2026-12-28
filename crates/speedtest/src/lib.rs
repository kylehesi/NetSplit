//! Measures internet connections, several at the same time if wanted.
//!
//! A test has three parts. First the lines are left alone and only watched with small
//! packets, which shows outages and unsteady answers. Then they are filled, one direction
//! after the other, while the watch goes on: a line that is fast but takes a second to
//! answer under load is no good for games or calls.
//!
//! Every socket is bound to its adapter, so routing being on doesn't change the result.
//! Nothing is written to disk and no result is sent anywhere.

mod http;
mod probe;
pub mod server;
pub mod stats;
mod throughput;

use std::fmt;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use netsplit_common::AdapterInfo;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::Instant;

pub use http::Refusal;
use probe::Recorder;
use server::Server;
use stats::{Latency, Probe, Speed};
use throughput::Direction;

/// Lets the queues that one part has filled run empty before the next.
const PAUSE: Duration = Duration::from_millis(1500);

/// An internet connection to measure.
#[derive(Debug, Clone)]
pub struct Line {
    pub if_index: u32,
    /// The adapter's own address.
    pub address: Ipv4Addr,
    pub router: Option<Ipv4Addr>,
    /// Stop a direction once it has used this much, for connections with a data limit.
    pub max_bytes: Option<u64>,
}

impl Line {
    /// `None` if the adapter has no IPv4 internet connection.
    pub fn new(adapter: &AdapterInfo) -> Option<Self> {
        Some(Self {
            if_index: adapter.if_index,
            address: adapter.ipv4.iter().find_map(|ip| ip.parse().ok())?,
            router: Some(adapter.ipv4_gateway()?.parse().ok()?),
            max_bytes: None,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Plan {
    /// How long to watch the idle lines.
    pub quiet: Duration,
    /// The longest a direction is measured; it ends earlier once the speed is steady.
    pub transfer: Duration,
}

impl Default for Plan {
    fn default() -> Self {
        Self {
            quiet: Duration::from_secs(60),
            transfer: Duration::from_secs(10),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Quiet,
    Download,
    Upload,
}

/// What happens while a test runs, for live graphs. `line` is the position in the list
/// given to [`run`].
#[derive(Debug, Clone, Copy)]
pub enum Event {
    Phase(Phase),
    Speed { line: usize, mbps: f64 },
    Internet { line: usize, probe: Probe },
    Router { line: usize, probe: Probe },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Load {
    pub download: f64,
    pub upload: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Failure {
    /// The test server doesn't want to serve us (any more).
    Refused(Refusal),
    /// `max_bytes` was used up before the speed could be told.
    DataLimit,
    Network(String),
}

impl From<http::Error> for Failure {
    fn from(e: http::Error) -> Self {
        match e {
            http::Error::Refused(refusal) => Self::Refused(refusal),
            http::Error::Network(e) => Self::Network(e.to_string()),
        }
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::Refused(refusal) => {
                write!(f, "the test server refused (HTTP {})", refusal.status)?;
                if let Some(wait) = refusal.retry_after {
                    let minutes = wait.as_secs().div_ceil(60);
                    write!(f, ", try again in {minutes} min")?;
                }
                Ok(())
            }
            Self::DataLimit => write!(f, "the data limit is too small for a line this fast"),
            Self::Network(e) => write!(f, "{e}"),
        }
    }
}

/// `None` in the latency fields means it could not be measured.
#[derive(Debug, Clone)]
pub struct Report {
    /// What other programs were using, in Mbps, before the test loaded the line. If they went
    /// on, the speeds are too low by about this much.
    pub others: Load,
    pub download: Result<Speed, Failure>,
    pub upload: Result<Speed, Failure>,
    pub quiet: Option<Latency>,
    pub while_downloading: Option<Latency>,
    pub while_uploading: Option<Latency>,
    /// To the router or phone, with the line idle.
    pub router: Option<Latency>,
}

/// Measures the lines and returns one report for each. Dropping the future cancels the test.
pub async fn run(
    lines: &[Line],
    plan: Plan,
    server: &'static Server,
    events: UnboundedSender<Event>,
) -> Vec<Report> {
    let mut targets = JoinSet::new();
    for (i, line) in lines.iter().enumerate() {
        let if_index = line.if_index;
        targets.spawn(async move { (i, probe::find_target(if_index).await) });
    }
    let targets = targets.join_all().await;

    let start = Instant::now();
    let recorder = |line, event| Recorder {
        start,
        probes: Default::default(),
        events: events.clone(),
        event,
        line,
    };
    let mut watches = JoinSet::new(); // aborts them when dropped
    let (stop, stopped) = watch::channel(());
    let mut router_watches = Vec::new();
    let mut recorders = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let internet = recorder(i, |line, probe| Event::Internet { line, probe });
        let router = recorder(i, |line, probe| Event::Router { line, probe });
        if let Some((_, Some(target))) = targets.iter().find(|(line, _)| *line == i) {
            watches.spawn(probe::watch_internet(
                line.if_index,
                *target,
                internet.clone(),
                stopped.clone(),
            ));
        }
        if let Some(address) = line.router {
            router_watches.push(probe::watch_router(line.address, address, router.clone()));
        }
        recorders.push((internet, router));
    }

    let _ = events.send(Event::Phase(Phase::Quiet));
    let before = adapter_bytes(lines).await;
    tokio::time::sleep(plan.quiet).await;
    let after = adapter_bytes(lines).await;
    let quiet = Duration::ZERO..start.elapsed();
    let others = before.iter().zip(after).map(|(before, after)| {
        let load = |from: u64, to: u64| stats::mbps(to.saturating_sub(from), quiet.end);
        Load {
            download: load(before.0, after.0),
            upload: load(before.1, after.1),
        }
    });

    let address = resolve(server).await;
    let transfer = async |phase, direction| {
        let _ = events.send(Event::Phase(phase));
        let from = start.elapsed();
        let speeds = match &address {
            Ok(address) => {
                throughput::measure(lines, server, *address, direction, plan.transfer, &events)
                    .await
            }
            Err(e) => vec![Err(e.clone()); lines.len()],
        };
        let to = start.elapsed();
        tokio::time::sleep(PAUSE).await;
        // At first the connections are still being made.
        (speeds, (from + PAUSE).min(to)..to)
    };
    let (downloads, downloading) = transfer(Phase::Download, Direction::Download).await;
    let (uploads, uploading) = transfer(Phase::Upload, Direction::Upload).await;
    drop(router_watches);
    let _ = stop.send(());
    while watches.join_next().await.is_some() {}

    downloads
        .into_iter()
        .zip(uploads)
        .zip(recorders)
        .zip(others)
        .map(|(((download, upload), (internet, router)), others)| {
            let internet = |part: &std::ops::Range<Duration>| {
                stats::latency(&internet.between(part.start, part.end))
            };
            Report {
                others,
                download,
                upload,
                quiet: internet(&quiet),
                while_downloading: internet(&downloading),
                while_uploading: internet(&uploading),
                router: stats::latency(&router.between(quiet.start, quiet.end)),
            }
        })
        .collect()
}

/// `(received, sent)` so far by each line's adapter, for every program together.
async fn adapter_bytes(lines: &[Line]) -> Vec<(u64, u64)> {
    let adapters = tokio::task::spawn_blocking(netsplit_sys::adapters::list_adapters).await;
    let adapters = adapters.ok().and_then(Result::ok).unwrap_or_default();
    let of_line = |line: &Line| {
        let adapter = adapters.iter().find(|a| a.if_index == line.if_index);
        adapter.map_or((0, 0), |a| (a.rx_bytes, a.tx_bytes))
    };
    lines.iter().map(of_line).collect()
}

async fn resolve(server: &Server) -> Result<SocketAddr, Failure> {
    let host = server.host;
    let mut addresses = tokio::net::lookup_host((host, server.port))
        .await
        .map_err(|e| Failure::Network(format!("could not find {host}: {e}")))?;
    addresses
        .find(SocketAddr::is_ipv4)
        .ok_or_else(|| Failure::Network(format!("{host} has no IPv4 address")))
}
