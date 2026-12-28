//! Fills the lines with traffic and measures how much gets through.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedSender;
use tokio::task::JoinSet;
use tokio::time::Instant;

use crate::http::{Connection, Error};
use crate::server::Server;
use crate::stats::{self, Sample, Speed};
use crate::{Event, Failure, Line};

/// One connection rarely fills a fast line; browsers use up to six. A slow line would
/// choke on that many, so more are only added while the ones there are do well.
const CONNECTIONS: std::ops::RangeInclusive<usize> = 2..=6;
/// Speed per connection that calls for more of them, and how often to look.
const DOING_WELL: f64 = 2.0;
const ADD_EVERY: Duration = Duration::from_millis(400);
const SAMPLE: Duration = Duration::from_millis(100);
/// How long to wait for the first byte.
const PATIENCE: Duration = Duration::from_secs(10);
const RETRY: Duration = Duration::from_millis(300);
/// If the server cuts us off, this much is still enough for a result.
const MIN_LENGTH: Duration = Duration::from_secs(3);
/// Less than this is no measurement.
const MIN_BYTES: u64 = 50_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Download,
    Upload,
}

struct Running<'a> {
    line: &'a Line,
    server: &'static Server,
    address: SocketAddr,
    direction: Direction,
    /// Bytes that got through.
    moved: Arc<AtomicU64>,
    trouble: Arc<Mutex<Option<Failure>>>,
    /// Dropping it closes the connections.
    connections: Option<JoinSet<()>>,
    samples: Vec<Sample>,
}

/// Measures all lines at the same moment, because that is how they are used.
pub async fn measure(
    lines: &[Line],
    server: &'static Server,
    address: SocketAddr,
    direction: Direction,
    time: Duration,
    events: &UnboundedSender<Event>,
) -> Vec<Result<Speed, Failure>> {
    let start = Instant::now();
    let mut running: Vec<Running> = lines
        .iter()
        .map(|line| {
            let mut running = Running {
                line,
                server,
                address,
                direction,
                moved: Arc::default(),
                trouble: Arc::default(),
                connections: Some(JoinSet::new()),
                samples: Vec::new(),
            };
            for _ in 0..*CONNECTIONS.start() {
                running.add_connection();
            }
            running
        })
        .collect();

    let mut ticker = tokio::time::interval(SAMPLE);
    while running.iter().any(|r| r.connections.is_some()) {
        ticker.tick().await;
        for (i, r) in running.iter_mut().enumerate() {
            if r.connections.is_none() {
                continue;
            }
            r.sample(start);
            if let [.., from, to] = r.samples[..] {
                let mbps = stats::rate(&from, &to);
                let _ = events.send(Event::Speed { line: i, mbps });
            }
            r.add_connections();
            if r.is_over(start, time) {
                r.connections = None;
            }
        }
        // A line that is done early keeps going, or the others would suddenly have more
        // room if they share a connection further on.
        let busy = |r: &&Running| r.connections.is_some();
        if running
            .iter()
            .filter(busy)
            .all(|r| stats::settled(&r.samples))
        {
            break;
        }
    }
    running.into_iter().map(Running::result).collect()
}

/// Moves data over one connection until the server ends it.
async fn transfer(
    server: &'static Server,
    address: SocketAddr,
    if_index: u32,
    direction: Direction,
    moved: Arc<AtomicU64>,
) -> Result<(), Error> {
    let mut connection = Connection::open(server, address, if_index, moved).await?;
    while match direction {
        Direction::Download => connection.download().await?,
        Direction::Upload => connection.upload().await?,
    } {}
    Ok(())
}

impl Running<'_> {
    fn add_connection(&mut self) {
        let (moved, trouble) = (self.moved.clone(), self.trouble.clone());
        let (server, address, direction) = (self.server, self.address, self.direction);
        let if_index = self.line.if_index;
        let Some(connections) = &mut self.connections else {
            return;
        };
        connections.spawn(async move {
            loop {
                match transfer(server, address, if_index, direction, moved.clone()).await {
                    Ok(()) => continue,
                    Err(e) => {
                        let mut trouble = trouble.lock().unwrap();
                        // Being refused explains more than any network error.
                        if !matches!(*trouble, Some(Failure::Refused(_))) {
                            *trouble = Some(e.into());
                        }
                    }
                }
                tokio::time::sleep(RETRY).await;
            }
        });
    }

    /// Only during the ramp-up: a new connection later would disturb the measurement.
    fn add_connections(&mut self) {
        const TICKS: usize = (ADD_EVERY.as_millis() / SAMPLE.as_millis()) as usize;
        let count = self.connections.as_ref().map_or(0, JoinSet::len);
        let due = self.samples.len() > 1 && self.samples.len() % TICKS == 1;
        if !due || self.length() + ADD_EVERY > stats::RAMP_UP {
            return;
        }
        let from = &self.samples[self.samples.len() - 1 - TICKS];
        let to = &self.samples[self.samples.len() - 1];
        if stats::rate(from, to) >= DOING_WELL * count as f64 {
            for _ in count..(count * 2).min(*CONNECTIONS.end()) {
                self.add_connection();
            }
        }
    }

    fn sample(&mut self, start: Instant) {
        let bytes = self.moved.load(Ordering::Relaxed);
        if bytes > 0 {
            self.samples.push(Sample {
                at: start.elapsed(),
                bytes,
            });
        }
    }

    /// Time since the first byte.
    fn length(&self) -> Duration {
        match (self.samples.first(), self.samples.last()) {
            (Some(first), Some(last)) => last.at - first.at,
            _ => Duration::ZERO,
        }
    }

    fn used(&self) -> u64 {
        self.samples.last().map_or(0, |s| s.bytes)
    }

    fn limit_reached(&self) -> bool {
        self.line.max_bytes.is_some_and(|max| self.used() >= max)
    }

    fn is_over(&self, start: Instant, time: Duration) -> bool {
        self.length() >= time
            || self.samples.is_empty() && start.elapsed() >= PATIENCE
            || self.limit_reached()
            || matches!(*self.trouble.lock().unwrap(), Some(Failure::Refused(_)))
    }

    fn result(self) -> Result<Speed, Failure> {
        let trouble = self.trouble.lock().unwrap().clone();
        let refused = matches!(trouble, Some(Failure::Refused(_)));
        let speed = stats::speed(&self.samples)
            .filter(|_| self.used() >= MIN_BYTES && (!refused || self.length() >= MIN_LENGTH));
        let Some((mbps, low_mbps)) = speed else {
            if self.limit_reached() {
                return Err(Failure::DataLimit);
            }
            return Err(trouble.unwrap_or_else(|| Failure::Network("no data arrived".into())));
        };
        Ok(Speed {
            mbps,
            low_mbps,
            bytes: self.used(),
        })
    }
}
