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
use tokio::time::{Instant, MissedTickBehavior};

use crate::stats::Probe;
use crate::Event;

/// An answer later than this counts as lost. Generous, because a phone connection that is
/// busy uploading can take two seconds.
pub const TIMEOUT: Duration = Duration::from_secs(3);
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

/// Probes `target` until the task is aborted.
pub async fn watch_internet(if_index: u32, target: SocketAddr, recorder: Recorder) {
    let Ok(socket) = bind::bind_udp(false, if_index).await else {
        return;
    };
    let mut ticker = tokio::time::interval(INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut waiting = HashMap::<u16, Instant>::new();
    let mut id = 0u16;
    let mut buf = [0u8; 1500];
    loop {
        tokio::select! {
            _ = ticker.tick() => {
                waiting.retain(|_, sent| {
                    let in_time = sent.elapsed() < TIMEOUT;
                    if !in_time {
                        recorder.record(*sent, None);
                    }
                    in_time
                });
                id = id.wrapping_add(1);
                waiting.insert(id, Instant::now());
                // An error means the adapter is down; the probe then times out as lost.
                let _ = socket.send_to(&query(id), target).await;
            }
            received = socket.recv_from(&mut buf) => {
                let Ok((2.., from)) = received else { continue };
                let id = u16::from_be_bytes([buf[0], buf[1]]);
                if from != target {
                    continue;
                }
                if let Some(sent) = waiting.remove(&id) {
                    let rtt = sent.elapsed();
                    recorder.record(sent, Some(rtt).filter(|rtt| *rtt < TIMEOUT));
                }
            }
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
