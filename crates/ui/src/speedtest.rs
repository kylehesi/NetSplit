//! The speed test page. The test runs right here in the panel's process; the service has
//! no part in it.

use std::collections::BTreeSet;
use std::fmt::Write;
use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};

use netsplit_common::{AdapterInfo, BLOCK_TARGET};
use netsplit_speedtest::stats::{self, Latency, Probe, Speed};
use netsplit_speedtest::{run, server, Event, Failure, Line, Phase, Plan, Report};
use netsplit_sys::adapters::list_adapters;
use slint::{Color, ComponentHandle, Model, ModelRc, VecModel};
use tokio::sync::{mpsc, oneshot};

use crate::view::{format_mbps, kind_label};
use crate::{sync_model, MainWindow, Shared, TestColumn, TestState, PANEL_SIZE};

/// The most a test uses in each direction, by connection. A smaller limit would end the
/// test of a fast line before its speed is known.
const MAX_BYTES: u64 = 250_000_000;
const MAX_BYTES_MOBILE: u64 = 100_000_000;
const REDRAW: Duration = Duration::from_millis(100);
/// Everything in a column that isn't chart: padding on both sides and the scale.
const BESIDE_CHART: f32 = 32.0 + 24.0;
const CHART_HEIGHT: f32 = 84.0;
/// Speeds in the charts are averages over this many samples, a tenth of a second each.
const SMOOTH: usize = 5;
/// Other programs using more than this share of a line get mentioned.
const NOTEWORTHY: f64 = 0.1;

type Points = Vec<(Duration, f64)>;

/// What is known about one connection so far.
struct Column {
    name: String,
    tint: Color,
    phone: bool,
    /// Live measurements since the start of each direction.
    download: Points,
    upload: Points,
    idle: Vec<Probe>,
    router: Vec<Probe>,
    report: Option<Report>,
}

struct Board {
    columns: Vec<Column>,
    phase: Phase,
    since: Instant,
    plan: Plan,
}

/// Everything the page shows, ready to be handed to the UI thread.
struct Page {
    columns: Vec<TestColumn>,
    status: String,
    notice: String,
    download_scale: String,
    upload_scale: String,
}

pub fn connect(ui: &MainWindow, shared: &Arc<Shared>) {
    ui.set_test_columns(ModelRc::new(VecModel::<TestColumn>::default()));
    ui.set_test_chart_height(CHART_HEIGHT);

    let weak = ui.as_weak();
    ui.on_open_test(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_test_data_note(data_note(&ui).into());
        ui.set_test_open(true);
    });
    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_start_test(move || {
        if let Some(ui) = weak.upgrade() {
            start(&ui, &state);
        }
    });
    let state = shared.clone();
    ui.on_stop_test(move || drop(state.speedtest.lock().unwrap().take()));
}

fn data_note(ui: &MainWindow) -> String {
    let phones = ui
        .get_connections()
        .iter()
        .any(|c| c.available && is_mobile(&c.label));
    let megabytes = |limit| 2 * limit / 1_000_000;
    let phone = if phones {
        format!(", {} MB on a phone", megabytes(MAX_BYTES_MOBILE))
    } else {
        String::new()
    };
    format!(
        "The faster a connection, the more data this uses: up to about {} MB each{phone}. The test servers are run by {}. Results stay on this PC.",
        megabytes(MAX_BYTES),
        server::DEFAULT.name,
    )
}

fn is_mobile(label: &str) -> bool {
    label.starts_with("Phone") || label.starts_with("SIM")
}

fn start(ui: &MainWindow, shared: &Arc<Shared>) {
    // The same connections in the same order and colors as on the cards.
    let targets = shared.targets.lock().unwrap();
    let guids = targets.iter().flatten().filter(|t| *t != BLOCK_TARGET);
    let connections: Vec<_> = guids
        .cloned()
        .zip(ui.get_connections().iter())
        .filter(|(_, connection)| connection.available)
        .map(|(guid, connection)| (guid, connection.name.to_string(), connection.tint))
        .collect();
    drop(targets);

    let (stop, stopped) = oneshot::channel();
    *shared.speedtest.lock().unwrap() = Some(stop);
    ui.set_test_state(TestState::Running);
    ui.set_test_status("Starting".into());
    ui.set_test_notice("".into());
    sync_model(&ui.get_test_columns(), Vec::new());

    let weak = ui.as_weak();
    std::thread::spawn(move || {
        let result = measure(connections, &weak, stopped);
        let _ = weak.upgrade_in_event_loop(move |ui| match result {
            Ok(Some(page)) => {
                show(&ui, page);
                ui.set_test_state(TestState::Done);
            }
            // Stopped by the user.
            Ok(None) => ui.set_test_state(TestState::Ready),
            Err(e) => {
                ui.set_test_notice(format!("The test couldn't start: {e}").into());
                ui.set_test_state(TestState::Ready);
            }
        });
    });
}

fn measure(
    connections: Vec<(String, String, Color)>,
    ui: &slint::Weak<MainWindow>,
    stopped: oneshot::Receiver<()>,
) -> io::Result<Option<Page>> {
    let adapters = list_adapters()?;
    let (mut lines, mut columns) = (Vec::new(), Vec::new());
    for (guid, name, tint) in connections {
        let Some(adapter) = adapters.iter().find(|a| a.guid == guid) else {
            continue;
        };
        if let Some(line) = Line::new(adapter) {
            lines.push(Line {
                max_bytes: Some(max_bytes(adapter)),
                ..line
            });
            columns.push(Column::new(name, tint, kind_label(adapter) == "Phone"));
        }
    }
    if lines.is_empty() {
        return Err(io::Error::other("there is no internet connection"));
    }

    let plan = Plan::default();
    let mut board = Board {
        columns,
        phase: Phase::Quiet,
        since: Instant::now(),
        plan,
    };
    let runtime = tokio::runtime::Runtime::new()?;
    let result = runtime.block_on(async {
        let (events, mut received) = mpsc::unbounded_channel();
        let test = run(&lines, plan, server::DEFAULT, events);
        let mut redraw = tokio::time::interval(REDRAW);
        tokio::pin!(test, stopped);
        loop {
            tokio::select! {
                reports = &mut test => return Some(reports),
                _ = &mut stopped => return None,
                Some(event) = received.recv() => board.add(event),
                _ = redraw.tick() => {
                    let page = board.page();
                    let _ = ui.upgrade_in_event_loop(move |ui| show(&ui, page));
                }
            }
        }
    });
    // Don't wait for a name lookup that hangs.
    runtime.shutdown_timeout(Duration::ZERO);
    Ok(result.map(|reports| {
        for (column, report) in board.columns.iter_mut().zip(reports) {
            column.report = Some(report);
        }
        board.page()
    }))
}

fn max_bytes(adapter: &AdapterInfo) -> u64 {
    if is_mobile(kind_label(adapter)) {
        MAX_BYTES_MOBILE
    } else {
        MAX_BYTES
    }
}

fn show(ui: &MainWindow, page: Page) {
    ui.set_test_chart_width(chart_width(page.columns.len()));
    ui.set_test_status(page.status.into());
    ui.set_test_notice(page.notice.into());
    ui.set_test_download_scale(page.download_scale.into());
    ui.set_test_upload_scale(page.upload_scale.into());
    sync_model(&ui.get_test_columns(), page.columns);
}

fn chart_width(columns: usize) -> f32 {
    ((PANEL_SIZE.0 - 2.0) / columns.max(1) as f32 - BESIDE_CHART).max(1.0)
}

impl Column {
    fn new(name: String, tint: Color, phone: bool) -> Self {
        Self {
            name,
            tint,
            phone,
            download: Vec::new(),
            upload: Vec::new(),
            idle: Vec::new(),
            router: Vec::new(),
            report: None,
        }
    }
}

impl Board {
    fn add(&mut self, event: Event) {
        match event {
            Event::Phase(phase) => {
                self.phase = phase;
                self.since = Instant::now();
            }
            Event::Speed { line, mbps } => {
                let column = &mut self.columns[line];
                let points = match self.phase {
                    Phase::Upload => &mut column.upload,
                    _ => &mut column.download,
                };
                points.push((self.since.elapsed(), mbps));
            }
            // Under load the numbers only mean something once the test is over.
            Event::Internet { line, probe } if self.phase == Phase::Quiet => {
                insert(&mut self.columns[line].idle, probe);
            }
            Event::Router { line, probe } if self.phase == Phase::Quiet => {
                insert(&mut self.columns[line].router, probe);
            }
            Event::Internet { .. } | Event::Router { .. } => {}
        }
    }

    fn page(&self) -> Page {
        let done = self.columns.iter().all(|c| c.report.is_some());
        let downloads = Charts::new(self, |c| &c.download, Phase::Download);
        let uploads = Charts::new(self, |c| &c.upload, Phase::Upload);
        let columns = self.columns.iter().map(|c| {
            let (download_line, download_area) = downloads.draw(&c.download);
            let (upload_line, upload_area) = uploads.draw(&c.upload);
            let report = c.report.as_ref();
            let live = |probes: &[Probe]| match report {
                None => stats::latency(probes),
                Some(_) => None,
            };
            let idle = report.map_or_else(|| live(&c.idle), |r| r.quiet.clone());
            let router = report.map_or_else(|| live(&c.router), |r| r.router.clone());
            TestColumn {
                name: c.name.as_str().into(),
                tint: c.tint,
                download: speed(report.map(|r| &r.download), &c.download).into(),
                upload: speed(report.map(|r| &r.upload), &c.upload).into(),
                download_line: download_line.into(),
                download_area: download_area.into(),
                upload_line: upload_line.into(),
                upload_area: upload_area.into(),
                idle: delay(idle.as_ref(), done).into(),
                downloading: delay(report.and_then(|r| r.while_downloading.as_ref()), done).into(),
                uploading: delay(report.and_then(|r| r.while_uploading.as_ref()), done).into(),
                router_label: if c.phone {
                    "To the phone"
                } else {
                    "To the router"
                }
                .into(),
                router: delay(router.as_ref(), done).into(),
                breaks: breaks(idle.as_ref(), done).into(),
            }
        });
        Page {
            columns: columns.collect(),
            status: self.status(done),
            notice: self.notice(),
            download_scale: downloads.scale(),
            upload_scale: uploads.scale(),
        }
    }

    fn status(&self, done: bool) -> String {
        if done {
            let reports = self.columns.iter().flat_map(|c| &c.report);
            let bytes: u64 = reports
                .flat_map(|r| [&r.download, &r.upload])
                .flatten()
                .map(|speed| speed.bytes)
                .sum();
            return format!("Used {:.0} MB", bytes as f64 / 1e6);
        }
        match self.phase {
            Phase::Quiet => {
                let left = self.plan.quiet.saturating_sub(self.since.elapsed());
                format!("Watching for breaks, {} s left", left.as_secs())
            }
            Phase::Download => "Downloading".into(),
            Phase::Upload => "Uploading".into(),
        }
    }

    /// What went wrong, or what makes the result less reliable.
    fn notice(&self) -> String {
        let mut notes = BTreeSet::new();
        for report in self.columns.iter().flat_map(|c| &c.report) {
            let directions = [
                ("Download", &report.download, report.others.download),
                ("Upload", &report.upload, report.others.upload),
            ];
            for (what, speed, others) in directions {
                match speed {
                    Err(e) => {
                        notes.insert(format!("{what} not measured: {e}."));
                    }
                    Ok(speed) if others > NOTEWORTHY * speed.mbps => {
                        notes.insert(
                            "Other programs were using the internet, so the speeds may be too low."
                                .into(),
                        );
                    }
                    Ok(_) => {}
                }
            }
        }
        notes.into_iter().collect::<Vec<_>>().join(" ")
    }
}

/// Keeps the probes in the order they were sent; lost ones are reported late.
fn insert(probes: &mut Vec<Probe>, probe: Probe) {
    let at = probes.partition_point(|p| p.at <= probe.at);
    probes.insert(at, probe);
}

/// The charts of one direction. They share their scale, so the connections can be compared.
struct Charts {
    size: (f32, f32),
    time: Duration,
    max: f64,
}

impl Charts {
    fn new(board: &Board, points: fn(&Column) -> &Points, phase: Phase) -> Self {
        let all = || board.columns.iter().map(points);
        let last = all().filter_map(|p| p.last()).map(|p| p.0).max();
        let done = board.phase != phase || board.columns.iter().all(|c| c.report.is_some());
        let time = match last {
            Some(last) if done => last,
            last => board.plan.transfer.max(last.unwrap_or_default()),
        };
        let fastest = all().flat_map(smooth).map(|p| p.1).fold(0.0, f64::max);
        Self {
            size: (chart_width(board.columns.len()), CHART_HEIGHT),
            time,
            max: round_up(fastest),
        }
    }

    fn scale(&self) -> String {
        if self.max > 0.0 {
            self.max.to_string()
        } else {
            String::new()
        }
    }

    /// SVG path commands for the line and the area below it.
    fn draw(&self, points: &Points) -> (String, String) {
        if points.len() < 2 || self.max <= 0.0 {
            return Default::default();
        }
        let (width, height) = self.size;
        // Half the line's thickness, so it isn't cut off at the edges.
        let (top, bottom) = (1.0, height - 1.0);
        let x = |at: Duration| at.as_secs_f32() / self.time.as_secs_f32() * width;
        let mut line = String::new();
        for (at, mbps) in smooth(points) {
            let y = bottom - (mbps / self.max) as f32 * (bottom - top);
            let command = if line.is_empty() { 'M' } else { 'L' };
            let _ = write!(line, "{command} {:.1} {y:.1} ", x(at));
        }
        let (first, last) = (x(points[0].0), x(points[points.len() - 1].0));
        let area = format!("{line}L {last:.1} {bottom:.1} L {first:.1} {bottom:.1} Z");
        (line, area)
    }
}

fn smooth(points: &Points) -> impl Iterator<Item = (Duration, f64)> + '_ {
    (0..points.len()).map(|i| {
        let window = &points[(i + 1).saturating_sub(SMOOTH)..=i];
        let sum: f64 = window.iter().map(|p| p.1).sum();
        (points[i].0, sum / window.len() as f64)
    })
}

/// The next number that looks good on a scale: 1, 2 or 5 times a power of ten.
fn round_up(mbps: f64) -> f64 {
    if mbps <= 0.0 {
        return 0.0;
    }
    let power = 10f64.powf(mbps.log10().floor()).max(1.0);
    let steps = [1.0, 2.0, 5.0, 10.0].map(|step| step * power);
    steps.into_iter().find(|s| *s >= mbps).unwrap_or(steps[3])
}

fn speed(result: Option<&Result<Speed, Failure>>, live: &Points) -> String {
    match result {
        Some(Ok(speed)) => format_mbps(speed.mbps),
        Some(Err(_)) => "Not measured".into(),
        None => smooth(live)
            .last()
            .map_or(String::new(), |p| format_mbps(p.1)),
    }
}

fn delay(latency: Option<&Latency>, done: bool) -> String {
    match latency {
        Some(l) => format_delay(l.median),
        None if done => "no answer".into(),
        None => String::new(),
    }
}

fn format_delay(delay: Duration) -> String {
    let ms = delay.as_secs_f64() * 1000.0;
    if ms < 9.95 {
        format!("{ms:.1} ms")
    } else if ms < 999.5 {
        format!("{ms:.0} ms")
    } else {
        format!("{:.1} s", ms / 1000.0)
    }
}

fn breaks(latency: Option<&Latency>, done: bool) -> String {
    match latency {
        Some(l) if l.outages > 0 => {
            format!("{} ({:.1} s)", l.outages, l.longest_outage.as_secs_f64())
        }
        Some(_) => "0".into(),
        None if done => "no answer".into(),
        None => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn board(names: &[&str]) -> Board {
        let column = |name: &&str| Column::new(name.to_string(), Color::default(), false);
        Board {
            columns: names.iter().map(column).collect(),
            phase: Phase::Quiet,
            since: Instant::now(),
            plan: Plan::default(),
        }
    }

    fn report(download: Result<Speed, Failure>) -> Report {
        Report {
            others: netsplit_speedtest::Load {
                download: 0.0,
                upload: 0.0,
            },
            download,
            upload: Ok(Speed {
                mbps: 5.0,
                low_mbps: 4.0,
                bytes: 6_000_000,
            }),
            quiet: None,
            while_downloading: None,
            while_uploading: None,
            router: None,
        }
    }

    #[test]
    fn scales_are_round_numbers() {
        assert_eq!(round_up(0.0), 0.0);
        assert_eq!(round_up(0.3), 1.0);
        assert_eq!(round_up(18.5), 20.0);
        assert_eq!(round_up(20.0), 20.0);
        assert_eq!(round_up(61.0), 100.0);
        assert_eq!(round_up(2600.0), 5000.0);
    }

    #[test]
    fn delays_are_easy_to_read() {
        let format = |us| format_delay(Duration::from_micros(us));
        assert_eq!(format(1_620), "1.6 ms");
        assert_eq!(format(60_200), "60 ms");
        assert_eq!(format(999_700), "1.0 s");
        assert_eq!(format(1_828_000), "1.8 s");
    }

    #[test]
    fn connections_share_one_scale() {
        let mut board = board(&["a", "b"]);
        board.add(Event::Phase(Phase::Download));
        for _ in 0..10 {
            board.add(Event::Speed {
                line: 0,
                mbps: 40.0,
            });
            board.add(Event::Speed { line: 1, mbps: 4.0 });
        }
        let page = board.page();
        assert_eq!(page.download_scale, "50");
        assert_eq!(page.upload_scale, "");
        assert_eq!(page.columns[0].download, "40.0 Mbps");
        assert_eq!(page.columns[1].download, "4.0 Mbps");
        assert!(page.columns[1].download_line.starts_with("M "));
        assert!(page.columns[1].download_area.ends_with('Z'));
        assert_eq!(page.columns[1].upload_line, "");
        // 4 of 50 Mbps stays close to the ground.
        let y: f32 = page.columns[1]
            .download_line
            .split(' ')
            .nth(2)
            .unwrap()
            .parse()
            .unwrap();
        assert!(y > CHART_HEIGHT * 0.9, "{y}");
    }

    #[test]
    fn breaks_show_while_the_test_runs() {
        let mut board = board(&["a"]);
        for i in (0..30u64).filter(|i| !(10..20).contains(i)) {
            let probe = Probe {
                at: Duration::from_millis(i * 100),
                rtt: Some(Duration::from_millis(20)),
            };
            board.add(Event::Internet { line: 0, probe });
        }
        let page = board.page();
        assert_eq!(page.columns[0].idle, "20 ms");
        assert_eq!(page.columns[0].breaks, "1 (1.1 s)");
        assert_eq!(page.columns[0].uploading, "", "not known yet");
        assert!(page.status.starts_with("Watching"));
    }

    #[test]
    fn what_was_not_measured_is_said_once() {
        let mut board = board(&["a", "b"]);
        for column in &mut board.columns {
            column.report = Some(report(Err(Failure::DataLimit)));
        }
        let page = board.page();
        assert_eq!(page.status, "Used 12 MB");
        assert_eq!(page.columns[0].download, "Not measured");
        assert_eq!(page.columns[0].idle, "no answer");
        assert_eq!(page.notice.matches("Download not measured").count(), 1);
    }
}
