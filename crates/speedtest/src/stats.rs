//! Turns raw samples into the numbers people see.

use std::time::Duration;

/// This long without any answer arriving is an outage. Late answers alone are not: a full
/// line can take seconds to answer and still be alive.
const OUTAGE: Duration = Duration::from_millis(600);
/// Connections need this long to get up to speed; it says nothing about the line.
pub const RAMP_UP: Duration = Duration::from_secs(2);
const LOW_WINDOW: Duration = Duration::from_millis(500);

/// Running total of bytes at a moment of the test.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sample {
    pub at: Duration,
    pub bytes: u64,
}

/// One probe: when it was sent and how long the answer took. `None`: lost.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Probe {
    pub at: Duration,
    pub rtt: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Speed {
    /// Average once the connections are up to speed.
    pub mbps: f64,
    /// What is left in the weak moments: a tenth of the time it was slower than this.
    pub low_mbps: f64,
    /// Data the test moved.
    pub bytes: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Latency {
    pub median: Duration,
    /// 95 out of 100 answers were at least this fast.
    pub p95: Duration,
    /// Average difference between one answer and the next.
    pub jitter: Duration,
    pub sent: usize,
    pub lost: usize,
    pub outages: usize,
    pub longest_outage: Duration,
}

pub fn mbps(bytes: u64, time: Duration) -> f64 {
    if time.is_zero() {
        return 0.0;
    }
    bytes as f64 * 8.0 / 1e6 / time.as_secs_f64()
}

/// Average speed between two samples.
pub fn rate(from: &Sample, to: &Sample) -> f64 {
    mbps(to.bytes.saturating_sub(from.bytes), to.at - from.at)
}

/// `(average, low)` in Mbps, or `None` if there is too little to go by.
pub fn speed(samples: &[Sample]) -> Option<(f64, f64)> {
    let samples = steady(samples)?;
    let average = rate(samples.first()?, samples.last()?);
    let mut windows: Vec<f64> = samples
        .iter()
        .filter_map(|from| {
            let to = samples.iter().find(|to| to.at >= from.at + LOW_WINDOW)?;
            Some(rate(from, to))
        })
        .collect();
    windows.sort_by(f64::total_cmp);
    let low = windows.get(windows.len() / 10).copied()?;
    Some((average, low.min(average)))
}

/// The samples without the ramp-up. A test that was cut short keeps its second half.
fn steady(samples: &[Sample]) -> Option<&[Sample]> {
    let (first, last) = (samples.first()?, samples.last()?);
    let length = last.at - first.at;
    let from = first.at + RAMP_UP.min(length / 2);
    let start = samples.iter().position(|s| s.at >= from)?;
    (last.at - samples[start].at >= LOW_WINDOW).then_some(&samples[start..])
}

/// Has the speed stopped changing? Then measuring on would only use up data.
pub fn settled(samples: &[Sample]) -> bool {
    const PARTS: u32 = 6;
    /// The average must not drift, and no part may stray far from it. Averages alone are
    /// not enough: on a restless line two of them soon match by chance.
    const DRIFT: f64 = 0.05;
    const STRAY: f64 = 0.15;
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return false;
    };
    if last.at - first.at < RAMP_UP + LOW_WINDOW * PARTS {
        return false;
    }
    let before = |parts: u32| {
        let ago = LOW_WINDOW * parts;
        samples.iter().rev().find(|s| s.at + ago <= last.at)
    };
    let Some(edges) = (0..=PARTS).map(before).collect::<Option<Vec<_>>>() else {
        return false;
    };
    let (start, middle) = (edges[PARTS as usize], edges[PARTS as usize / 2]);
    let average = rate(start, last);
    let near = |mbps: f64, tolerance: f64| (mbps - average).abs() <= tolerance * average;
    average > 0.0
        && (rate(middle, last) - rate(start, middle)).abs() <= DRIFT * average
        && edges.windows(2).all(|e| near(rate(e[1], e[0]), STRAY))
}

/// `None`: nothing ever answered, so there is no telling whether the line is dead or the
/// target just doesn't answer.
pub fn latency(probes: &[Probe]) -> Option<Latency> {
    let answers: Vec<Duration> = probes.iter().filter_map(|p| p.rtt).collect();
    let mut sorted = answers.clone();
    sorted.sort();
    let last = sorted.len().checked_sub(1)?;
    let steps: Duration = answers.windows(2).map(|w| w[0].abs_diff(w[1])).sum();
    let median = sorted[last / 2];
    let outages = outages(probes, median);
    Some(Latency {
        median,
        p95: sorted[last * 95 / 100],
        jitter: steps / last.max(1) as u32,
        sent: probes.len(),
        lost: probes.len() - answers.len(),
        outages: outages.len(),
        longest_outage: outages.into_iter().max().unwrap_or_default(),
    })
}

/// Length of every stretch in which no answer arrived.
fn outages(probes: &[Probe], usual: Duration) -> Vec<Duration> {
    // When the first and last answer should have come, so silence at the edges counts too.
    let edges = [probes.first(), probes.last()].map(|p| p.map(|p| p.at + usual));
    let answers = probes.iter().filter_map(|p| Some(p.at + p.rtt?));
    let mut arrivals: Vec<Duration> = answers.chain(edges.into_iter().flatten()).collect();
    arrivals.sort();
    let gaps = arrivals.windows(2).map(|w| w[1] - w[0]);
    gaps.filter(|gap| *gap >= OUTAGE).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// One sample every 100 ms; `rate` gives the Mbps at a moment.
    fn samples(seconds: u64, rate: impl Fn(u64) -> f64) -> Vec<Sample> {
        let mut bytes = 0.0;
        (0..=seconds * 10)
            .map(|i| {
                if i > 0 {
                    bytes += rate(i * 100) * 1e6 / 8.0 / 10.0;
                }
                Sample {
                    at: ms(i * 100),
                    bytes: bytes as u64,
                }
            })
            .collect()
    }

    fn probes(rtts: &[Option<u64>]) -> Vec<Probe> {
        let probe = |(i, rtt): (usize, &Option<u64>)| Probe {
            at: ms(i as u64 * 100),
            rtt: rtt.map(ms),
        };
        rtts.iter().enumerate().map(probe).collect()
    }

    #[test]
    fn ramp_up_does_not_lower_the_speed() {
        let samples = samples(8, |at| if at <= 1500 { 5.0 } else { 80.0 });
        let (average, low) = speed(&samples).unwrap();
        assert!((average - 80.0).abs() < 0.5, "{average}");
        assert!((low - 80.0).abs() < 0.5, "{low}");
        assert!(settled(&samples));
    }

    #[test]
    fn unsteady_line_shows_in_the_low_value() {
        // Drops to 4 Mbps for one second out of every three.
        let samples = samples(10, |at| if at / 1000 % 3 == 2 { 4.0 } else { 60.0 });
        let (average, low) = speed(&samples).unwrap();
        assert!(average > 30.0 && low < 6.0, "{average} {low}");
        assert!(!settled(&samples));
    }

    #[test]
    fn too_little_data_gives_no_speed() {
        assert_eq!(speed(&[]), None);
        assert_eq!(speed(&samples(0, |_| 50.0)), None);
        assert!(!settled(&samples(4, |_| 50.0)));
    }

    #[test]
    fn matching_averages_do_not_hide_a_restless_line() {
        // Every 1.5 seconds average the same, but half a second of each is slow.
        let samples = samples(10, |at| if at % 1500 < 500 { 2.0 } else { 20.0 });
        assert!((50..=samples.len()).all(|end| !settled(&samples[..end])));
    }

    #[test]
    fn a_dead_line_is_not_settled() {
        assert!(!settled(&samples(8, |_| 0.0)));
    }

    #[test]
    fn single_losses_are_not_outages() {
        let mut rtts = vec![Some(20); 20];
        (rtts[3], rtts[9], rtts[10]) = (None, None, None);
        let latency = latency(&probes(&rtts)).unwrap();
        assert_eq!((latency.sent, latency.lost, latency.outages), (20, 3, 0));
        assert_eq!(latency.median, ms(20));
        assert_eq!(latency.jitter, ms(0));
    }

    #[test]
    fn outages_are_counted_and_measured() {
        let mut rtts = vec![Some(20); 40];
        rtts[5..11].fill(None); // from the answer at 0.4 s to the one at 1.1 s
        rtts[30..].fill(None); // from 2.9 s until the end
        let latency = latency(&probes(&rtts)).unwrap();
        assert_eq!(latency.outages, 2);
        assert_eq!(latency.longest_outage, ms(1000));
    }

    #[test]
    fn a_stall_is_an_outage_even_if_nothing_is_lost() {
        // Everything sent during one second arrives at its end.
        let mut rtts = vec![Some(20); 40];
        for (i, rtt) in (10..20).zip(&mut rtts[10..]) {
            *rtt = Some((20 - i) * 100 + 20);
        }
        let latency = latency(&probes(&rtts)).unwrap();
        assert_eq!((latency.lost, latency.outages), (0, 1));
        assert_eq!(latency.longest_outage, ms(1100));
    }

    #[test]
    fn slow_answers_are_not_an_outage() {
        let latency = latency(&probes(&[Some(1800); 40])).unwrap();
        assert_eq!((latency.lost, latency.outages), (0, 0));
    }

    #[test]
    fn jitter_is_the_step_between_answers() {
        let latency = latency(&probes(&[Some(10), Some(30), Some(10), Some(30)])).unwrap();
        assert_eq!(latency.jitter, ms(20));
    }

    #[test]
    fn silence_is_not_a_measurement() {
        assert_eq!(latency(&probes(&[None, None])), None);
        assert_eq!(latency(&[]), None);
    }
}
