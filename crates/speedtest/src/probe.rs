//! Watches a line with small packets for as long as the test runs: is it alive, and how
//! fast does it answer? The whole watch uses about 100 bytes per probe.

use std::collections::HashMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use netsplit_engine::bind;
use netsplit_sys::icmp::Pinger;
use tokio::net::UdpSocket;
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{Instant, MissedTickBehavior};

use crate::stats::Probe;
use crate::Event;

/// An answer later than this counts as lost. Generous, because a phone connection that is
/// busy uploading can take more than three seconds without losing anything.
const TIMEOUT: Duration = Duration::from_secs(10);
const ROUTER_TIMEOUT: Duration = Duration::from_secs(1);
const INTERVAL: Duration = Duration::from_millis(100);
const ROUTER_INTERVAL: Duration = Duration::from_millis(200);

/// Public DNS servers: they are close to everyone, answer at once and, unlike ping, UDP
/// takes the same path as games and calls. The one that answers fastest is used.
const TARGETS: [Ipv4Addr; 3] = [
    Ipv4Addr::new(1, 1, 1, 1),
    Ipv4Addr::new(8, 8, 8, 8),
    Ipv4Addr::new(9, 9, 9, 9),
];
const TRIES: u16 = 5;
/// How long to wait for the last answers while looking for the closest one.
const SEARCH: Duration = Duration::from_millis(500);

/// Where the probes of one line and target end up.
#[derive(Clone)]
pub struct Recorder {
    pub start: Instant,
    pub probes: Arc<Mutex<Vec<Probe>>>,
    pub events: UnboundedSender<Event>,
    pub event: fn(usize, Probe) -> Event,
    pub line: usize,
}

impl Recorder {
    fn record(&self, sent: Instant, rtt: Option<Duration>) {
        let probe = Probe {
            at: sent - self.start,
            rtt,
        };
        self.probes.lock().unwrap().push(probe);
        let _ = self.events.send((self.event)(self.line, probe));
    }

    /// The probes sent in this part of the test, oldest first.
    pub fn between(&self, from: Duration, to: Duration) -> Vec<Probe> {
        let probes = self.probes.lock().unwrap();
        let mut probes: Vec<Probe> = probes
            .iter()
            .filter(|p| (from..to).contains(&p.at))
            .copied()
            .collect();
        probes.sort_by_key(|p| p.at); // lost ones are recorded late
        probes
    }
}

/// Asks for the start of the root zone, which every DNS server has at hand.
fn query(id: u16) -> [u8; 17] {
    let mut packet = [0, 0, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 6, 0, 1];
    packet[..2].copy_from_slice(&id.to_be_bytes());
    packet
}

/// The closest target, or `None` if none of them answers.
pub async fn find_target(if_index: u32) -> Option<SocketAddr> {
    let mut socket = bind::bind_udp(false, if_index).await.ok()?;
    let mut best = HashMap::<SocketAddr, Duration>::new();
    let mut sent = Vec::new();
    for try_ in 0..TRIES {
        for target in TARGETS {
            let _ = socket.send_to(&query(try_), (target, 53)).await;
        }
        sent.push(Instant::now());
        collect(&mut socket, &sent, &mut best, INTERVAL).await;
    }
    collect(&mut socket, &sent, &mut best, SEARCH).await;
    best.into_iter().min_by_key(|&(_, rtt)| rtt).map(|(t, _)| t)
}

async fn collect(
    socket: &mut UdpSocket,
    sent: &[Instant],
    best: &mut HashMap<SocketAddr, Duration>,
    time: Duration,
) {
    let mut buf = [0u8; 1500];
    let deadline = Instant::now() + time;
    while let Ok(received) = tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
        let Ok((2.., from)) = received else { continue };
        let id = usize::from(u16::from_be_bytes([buf[0], buf[1]]));
        if let Some(sent) = sent.get(id) {
            let rtt = sent.elapsed();
            let best = best.entry(from).or_insert(rtt);
            *best = rtt.min(*best);
        }
    }
}

/// Probes `target` until `stop` changes, then waits for the answers still on their way.
pub async fn watch_internet(
    if_index: u32,
    target: SocketAddr,
    recorder: Recorder,
    mut stop: watch::Receiver<()>,
) {
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut probes = JoinSet::new(); // aborts them when dropped
    for id in (0..=u16::MAX).cycle() {
        tokio::select! {
            _ = ticker.tick() => {}
            _ = stop.changed() => break,
        }
        while probes.try_join_next().is_some() {}
        let recorder = recorder.clone();
        probes.spawn(async move {
            let sent = Instant::now();
            // An error means the adapter is down, which is as good as no answer.
            let answer = tokio::time::timeout(TIMEOUT, ask(if_index, target, id)).await;
            let rtt = matches!(answer, Ok(Ok(()))).then(|| sent.elapsed());
            if rtt.is_none() {
                tokio::time::sleep_until(sent + TIMEOUT).await;
            }
            recorder.record(sent, rtt);
        });
    }
    while probes.join_next().await.is_some() {}
}

/// Every query has its own socket, as with any DNS client. Some routers close the way back
/// after the first answer, so further queries waiting on the same socket would look lost.
async fn ask(if_index: u32, target: SocketAddr, id: u16) -> std::io::Result<()> {
    let socket = bind::bind_udp(false, if_index).await?;
    socket.send_to(&query(id), target).await?;
    let mut buf = [0u8; 1500];
    loop {
        let (length, from) = socket.recv_from(&mut buf).await?;
        if from == target && length > 2 && buf[..2] == id.to_be_bytes() {
            return Ok(());
        }
    }
}

/// Stops its watch when dropped.
pub struct RouterWatch(Arc<AtomicBool>);

impl Drop for RouterWatch {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Pings the router (or phone), to tell a bad Wi-Fi link from a bad internet connection.
pub fn watch_router(address: Ipv4Addr, router: Ipv4Addr, recorder: Recorder) -> RouterWatch {
    let stop = Arc::new(AtomicBool::new(false));
    let stopped = stop.clone();
    // Pinging blocks, so it gets its own thread.
    std::thread::spawn(move || {
        let Ok(pinger) = Pinger::new() else { return };
        while !stopped.load(Ordering::Relaxed) {
            let sent = Instant::now();
            let rtt = pinger.ping(address, router, ROUTER_TIMEOUT);
            if !stopped.load(Ordering::Relaxed) {
                recorder.record(sent, rtt);
            }
            std::thread::sleep(ROUTER_INTERVAL.saturating_sub(sent.elapsed()));
        }
    });
    RouterWatch(stop)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Like some routers do: only one answer gets through per port, the rest are dropped.
    #[tokio::test]
    async fn answers_get_through_routers_that_let_in_only_one() {
        const LOOPBACK: u32 = 1;
        let server = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let target = server.local_addr().unwrap();
        tokio::spawn(async move {
            let mut answered = std::collections::HashSet::new();
            let mut buf = [0u8; 1500];
            while let Ok((length, from)) = server.recv_from(&mut buf).await {
                if !answered.insert(from.port()) {
                    continue;
                }
                let (server, answer) = (server.clone(), buf[..length].to_vec());
                tokio::spawn(async move {
                    // Longer than the time between two probes.
                    tokio::time::sleep(INTERVAL * 3).await;
                    let _ = server.send_to(&answer, from).await;
                });
            }
        });
        let recorder = Recorder {
            start: Instant::now(),
            probes: Arc::default(),
            events: tokio::sync::mpsc::unbounded_channel().0,
            event: |line, probe| Event::Internet { line, probe },
            line: 0,
        };
        let (stop, stopped) = watch::channel(());
        let watching = tokio::spawn(watch_internet(LOOPBACK, target, recorder.clone(), stopped));
        tokio::time::sleep(INTERVAL * 20).await;
        stop.send(()).unwrap();
        // Doesn't wait any longer than the answers take.
        let answers = tokio::time::timeout(INTERVAL * 10, watching).await;
        answers.unwrap().unwrap();
        let probes = recorder.between(Duration::ZERO, TIMEOUT);
        assert!(probes.len() > 10, "{}", probes.len());
        assert!(probes.iter().all(|p| p.rtt.is_some()), "{probes:?}");
    }
}
