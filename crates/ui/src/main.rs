//! NetSplit's tray panel. It lives in the notification area; minimizing or closing
//! the window only hides it.

// Don't open a console window behind the app in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod client;
mod speedtest;
mod view;

use std::cell::RefCell;
use std::collections::HashMap;
use std::error::Error;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use netsplit_common::{Request, Response, Status, SETUP_ERROR_FILE};
use netsplit_sys::shell::{self, SingleInstance};
use slint::{CloseRequestResponse, Image, Model, ModelRc, PhysicalPosition, VecModel};

use view::{Builder, Snapshot, View};

slint::include_modules!();

const APP_NAME: &str = "NetSplit";
/// Started this way at sign-in: only the tray icon, no window.
const HIDDEN_ARG: &str = "--hidden";
/// Used by the installer: turns on "Start with Windows" for this user and exits.
const AUTOSTART_ARG: &str = "--start-with-windows";
const QUIT_TIMEOUT: Duration = Duration::from_secs(10);
/// After "Restart service": the old service may still answer this long...
const RESTART_BEGINS: Duration = Duration::from_secs(2);
/// ...and the new one may need this long to appear.
const RESTART_TIMEOUT: Duration = Duration::from_secs(20);
const POLL_VISIBLE: Duration = Duration::from_secs(2);
const POLL_HIDDEN: Duration = Duration::from_secs(5);
/// Width and height of `MainWindow` in main.slint.
const PANEL_SIZE: (f32, f32) = (428.0, 556.0);
/// Gap between the panel and the screen edge / taskbar.
const MARGIN: f32 = 12.0;

/// State shared between the UI thread, the poller and one-off request threads.
struct Shared {
    visible: AtomicBool,
    all_apps: AtomicBool,
    /// Counts the user's changes. A refresh that started before the latest change
    /// carries old data and would briefly undo it on screen, so it is dropped.
    changes: AtomicU64,
    /// Rule target behind each choice on the app rows.
    targets: Mutex<Vec<Option<String>>>,
    /// When the user restarted the service; for a while it is normal that it doesn't answer.
    restarted_at: Mutex<Option<Instant>>,
    /// The user chose Quit.
    quitting: AtomicBool,
    /// Dropping it stops the running speed test.
    speedtest: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
    wake: mpsc::Sender<()>,
}

enum Update {
    Panel(View),
    /// While hidden only the tray icon needs data.
    Status(Status),
    NeedsSetup(String),
    Offline(io::Error),
    /// Not answering because it is being restarted.
    Restarting,
}

fn main() -> Result<(), Box<dyn Error>> {
    if std::env::args().any(|a| a == AUTOSTART_ARG) {
        return Ok(start_with_windows(true)?);
    }
    let Some(instance) = SingleInstance::acquire(APP_NAME)? else {
        return Ok(()); // the running instance was asked to show its window
    };

    let ui = MainWindow::new()?;
    let tray = Tray::new()?;
    ui.set_connections(ModelRc::new(VecModel::<Connection>::default()));
    ui.set_apps(ModelRc::new(VecModel::<AppRow>::default()));
    ui.set_version(env!("CARGO_PKG_VERSION").into());
    ui.set_start_with_windows(shell::starts_with_windows(APP_NAME));

    let (wake, woken) = mpsc::channel();
    let shared = Arc::new(Shared {
        visible: AtomicBool::new(false),
        all_apps: AtomicBool::new(false),
        changes: AtomicU64::new(0),
        targets: Mutex::default(),
        restarted_at: Mutex::default(),
        quitting: AtomicBool::new(false),
        speedtest: Mutex::default(),
        wake,
    });

    connect_panel(&ui, &shared);
    speedtest::connect(&ui, &shared);
    connect_tray(&ui, &tray, &shared);

    let (weak, state) = (ui.as_weak(), shared.clone());
    std::thread::spawn(move || loop {
        instance.wait_for_launch();
        let state = state.clone();
        if weak
            .upgrade_in_event_loop(move |ui| show_panel(&ui, &state))
            .is_err()
        {
            break;
        }
    });

    let (weak, weak_tray, state) = (ui.as_weak(), tray.as_weak(), shared.clone());
    std::thread::spawn(move || poll(&weak, &weak_tray, &state, &woken));

    tray.show()?;
    if !std::env::args().any(|a| a == HIDDEN_ARG) {
        show_panel(&ui, &shared);
    }
    slint::run_event_loop()?;
    if shared.quitting.load(Ordering::Relaxed) {
        let _ = (ui.hide(), tray.hide());
        pause_routing();
    }
    Ok(())
}

/// Asks the service to turn routing off until NetSplit is opened again.
fn pause_routing() {
    let (done, wait) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = client::request(&Request::Pause);
        let _ = done.send(());
    });
    // A service that hangs must not keep the app from closing.
    let _ = wait.recv_timeout(QUIT_TIMEOUT);
}

fn quit(shared: &Shared) {
    shared.quitting.store(true, Ordering::Relaxed);
    let _ = slint::quit_event_loop();
}

fn start_with_windows(on: bool) -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let command = format!("\"{}\" {HIDDEN_ARG}", exe.display());
    shell::set_starts_with_windows(APP_NAME, on.then_some(&*command))
}

fn connect_panel(ui: &MainWindow, shared: &Arc<Shared>) {
    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_hide_to_tray(move || {
        if let Some(ui) = weak.upgrade() {
            hide_panel(&ui, &state);
        }
    });
    let state = shared.clone();
    ui.window().on_close_requested(move || {
        state.visible.store(false, Ordering::Relaxed);
        CloseRequestResponse::HideWindow
    });

    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_set_routing(move |on| {
        if let Some(ui) = weak.upgrade() {
            set_routing(&ui, &state, on);
        }
    });

    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_assign(move |exe, choice| {
        let Some(ui) = weak.upgrade() else { return };
        let target = state.targets.lock().unwrap().get(choice as usize).cloned();
        let Some(adapter_guid) = target else { return };
        // Show the choice right away; the next refresh confirms it.
        let apps = ui.get_apps();
        if let Some(i) = apps.iter().position(|a| a.exe == exe) {
            let mut row = apps.row_data(i).unwrap();
            row.choice = choice;
            apps.set_row_data(i, row);
        }
        send_change(
            &ui,
            &state,
            Request::SetRule {
                exe: exe.into(),
                adapter_guid,
            },
        );
    });

    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_view_changed(move || {
        if let Some(ui) = weak.upgrade() {
            state.all_apps.store(ui.get_all_apps(), Ordering::Relaxed);
            let _ = state.wake.send(());
        }
    });

    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_set_up(move || {
        let Some(ui) = weak.upgrade() else { return };
        ui.set_busy(true);
        let (weak, state) = (weak.clone(), state.clone());
        std::thread::spawn(move || {
            let problem = set_up().err().map(|e| e.to_string());
            let _ = weak.upgrade_in_event_loop(move |ui| {
                ui.set_busy(false);
                ui.set_setup_note(problem.unwrap_or_default().into());
            });
            let _ = state.wake.send(());
        });
    });

    let weak = ui.as_weak();
    ui.on_toggle_start_with_windows(move |on| {
        let Some(ui) = weak.upgrade() else { return };
        if start_with_windows(on).is_ok() {
            ui.set_start_with_windows(on);
        }
    });

    let state = shared.clone();
    ui.on_quit(move || quit(&state));

    let (weak, state) = (ui.as_weak(), shared.clone());
    ui.on_restart_service(move || {
        let Some(ui) = weak.upgrade() else { return };
        *state.restarted_at.lock().unwrap() = Some(Instant::now());
        ui.set_can_restart(false);
        ui.set_notice("Restarting the service".into());
        ui.set_notice_is_error(false);
        send_change(&ui, &state, Request::RestartService);
    });
}

fn connect_tray(ui: &MainWindow, tray: &Tray, shared: &Arc<Shared>) {
    let (weak, state) = (ui.as_weak(), shared.clone());
    tray.on_icon_clicked(move || {
        let Some(ui) = weak.upgrade() else { return };
        if state.visible.load(Ordering::Relaxed) {
            hide_panel(&ui, &state);
        } else {
            show_panel(&ui, &state);
        }
    });
    let (weak, state) = (ui.as_weak(), shared.clone());
    tray.on_open(move || {
        if let Some(ui) = weak.upgrade() {
            show_panel(&ui, &state);
        }
    });
    let (weak, weak_tray, state) = (ui.as_weak(), tray.as_weak(), shared.clone());
    tray.on_toggle_routing(move || {
        if let (Some(ui), Some(tray)) = (weak.upgrade(), weak_tray.upgrade()) {
            if !ui.get_busy() {
                set_routing(&ui, &state, !tray.get_routing());
            }
        }
    });
    let state = shared.clone();
    tray.on_quit(move || quit(&state));
}

/// Opens the panel where tray panels live: in the corner next to the clock.
fn show_panel(ui: &MainWindow, shared: &Shared) {
    shared.visible.store(true, Ordering::Relaxed);
    let _ = shared.wake.send(());
    place_in_corner(ui); // avoids a flash at the old position
    if ui.show().is_err() {
        return;
    }
    ui.window().set_minimized(false);
    place_in_corner(ui);
}

fn place_in_corner(ui: &MainWindow) {
    let Some((right, bottom, scale)) = shell::work_area_corner() else {
        return;
    };
    // The window itself only learns its size and the screen's scale once it is on screen.
    ui.window().set_position(PhysicalPosition::new(
        right - ((PANEL_SIZE.0 + MARGIN) * scale) as i32,
        bottom - ((PANEL_SIZE.1 + MARGIN) * scale) as i32,
    ));
}

fn hide_panel(ui: &MainWindow, shared: &Shared) {
    shared.visible.store(false, Ordering::Relaxed);
    ui.set_settings_open(false);
    // A test goes on while the panel is hidden.
    if ui.get_test_state() != TestState::Running {
        ui.set_test_open(false);
    }
    let _ = ui.hide();
}

fn set_routing(ui: &MainWindow, shared: &Arc<Shared>, enabled: bool) {
    ui.set_busy(true);
    ui.set_routing(enabled);
    send_change(ui, shared, Request::SetRouting { enabled });
}

/// Sends a change to the service in the background, then refreshes the panel.
fn send_change(ui: &MainWindow, shared: &Arc<Shared>, request: Request) {
    shared.changes.fetch_add(1, Ordering::SeqCst);
    let (weak, shared) = (ui.as_weak(), shared.clone());
    std::thread::spawn(move || {
        let result = client::request(&request);
        shared.changes.fetch_add(1, Ordering::SeqCst);
        let _ = weak.upgrade_in_event_loop(move |ui| {
            if matches!(request, Request::SetRouting { .. }) {
                ui.set_busy(false);
            }
            if let Err(e) = result {
                ui.set_notice(format!("The change wasn't saved: {e}").into());
                ui.set_notice_is_error(true);
            }
        });
        let _ = shared.wake.send(());
    });
}

/// Installs (or updates) the service; Windows shows its administrator prompt.
fn set_up() -> io::Result<()> {
    const ERROR_CANCELLED: i32 = 1223;
    let installer = std::env::current_exe()?.with_file_name("netsplit-service.exe");
    if !installer.exists() {
        return Err(io::Error::other(format!(
            "{} is missing. Install NetSplit again.",
            installer.display()
        )));
    }
    match shell::run_elevated(&installer, "install") {
        Ok(0) => Ok(()),
        Ok(_) => {
            let log = std::env::var_os("PROGRAMDATA")
                .map(|dir| PathBuf::from(dir).join("NetSplit").join(SETUP_ERROR_FILE))
                .and_then(|file| std::fs::read_to_string(file).ok());
            Err(io::Error::other(format!(
                "Setup failed: {}",
                log.as_deref().unwrap_or("unknown error")
            )))
        }
        Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED) => Err(io::Error::other(
            "Setup needs administrator permission. Nothing was changed.",
        )),
        Err(e) => Err(e),
    }
}

/// Keeps the panel (or just the tray icon, while hidden) up to date.
fn poll(
    ui: &slint::Weak<MainWindow>,
    tray: &slint::Weak<Tray>,
    shared: &Arc<Shared>,
    woken: &mpsc::Receiver<()>,
) {
    let mut builder = Builder::new();
    let mut resumed = false;
    loop {
        // Quitting paused routing. At sign-in the service may need a moment, so keep trying.
        resumed = resumed || client::request(&Request::Resume).is_ok();
        let started_at = shared.changes.load(Ordering::SeqCst);
        let visible = shared.visible.load(Ordering::Relaxed);
        let update = fetch(
            visible,
            &mut builder,
            shared.all_apps.load(Ordering::Relaxed),
        );
        let update = while_restarting(update, *shared.restarted_at.lock().unwrap());

        let status = match &update {
            Update::Panel(view) => Some(view.routing),
            Update::Status(status) => Some(status.routing),
            _ => None,
        };
        let state = shared.clone();
        let is_current = move || state.changes.load(Ordering::SeqCst) == started_at;
        let state = shared.clone();
        let current = is_current.clone();
        let delivered = ui.upgrade_in_event_loop(move |ui| {
            if current() {
                apply(&ui, update, &state);
            }
        });
        let _ = tray.upgrade_in_event_loop(move |tray| {
            tray.set_ready(status.is_some());
            if is_current() {
                tray.set_routing(status.unwrap_or(false));
            }
        });
        if delivered.is_err() {
            return; // the event loop is gone
        }

        let interval = if visible { POLL_VISIBLE } else { POLL_HIDDEN };
        match woken.recv_timeout(interval) {
            // Several wake-ups in a row need only one refresh.
            Ok(()) => while woken.try_recv().is_ok() {},
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// Hides that the service is gone for a moment while it restarts.
fn while_restarting(update: Update, restarted_at: Option<Instant>) -> Update {
    let Some(elapsed) = restarted_at.map(|at| at.elapsed()) else {
        return update;
    };
    let gone = matches!(update, Update::NeedsSetup(_) | Update::Offline(_));
    if elapsed < RESTART_BEGINS || (gone && elapsed < RESTART_TIMEOUT) {
        Update::Restarting
    } else {
        update
    }
}

fn fetch(visible: bool, builder: &mut Builder, all_apps: bool) -> Update {
    let own = env!("CARGO_PKG_VERSION");
    let status = match client::request(&Request::GetStatus) {
        Ok(Response::Status(status)) if status.version == own => status,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Update::NeedsSetup(String::new()),
        // An older service answers with another version or doesn't know the request.
        Ok(_) => {
            return Update::NeedsSetup(format!(
                "The installed service is from another version. Set up again to update it to {own}."
            ))
        }
        Err(e) if e.to_string().starts_with("invalid request") => {
            return Update::NeedsSetup(format!(
                "The installed service is older. Set up again to update it to {own}."
            ))
        }
        Err(e) => return Update::Offline(e),
    };
    if !visible {
        return Update::Status(status);
    }
    match fetch_panel(status) {
        Ok(snapshot) => Update::Panel(builder.build(&snapshot, all_apps)),
        Err(e) => Update::Offline(e),
    }
}

fn fetch_panel(status: Status) -> io::Result<Snapshot> {
    let unexpected = || io::Error::other("unexpected response from the service");
    let Response::Adapters(adapters) = client::request(&Request::ListAdapters)? else {
        return Err(unexpected());
    };
    let Response::Apps(apps) = client::request(&Request::ListApps)? else {
        return Err(unexpected());
    };
    let Response::Rules(rules) = client::request(&Request::GetRules)? else {
        return Err(unexpected());
    };
    Ok(Snapshot {
        status,
        adapters,
        apps,
        rules,
    })
}

fn apply(ui: &MainWindow, update: Update, shared: &Shared) {
    match update {
        Update::Panel(view) => {
            *shared.targets.lock().unwrap() = view.targets;
            ui.set_screen(Screen::Main);
            ui.set_routing(view.routing);
            ui.set_notice(view.notice.into());
            ui.set_notice_is_error(view.notice_is_error);
            ui.set_can_restart(view.can_restart);
            let online = |model: &ModelRc<Connection>| model.iter().filter(|c| c.available).count();
            let before = online(&ui.get_connections());
            sync_model(&ui.get_connections(), view.connections);
            let now = online(&ui.get_connections());
            // When the app has just started, and when there is something to compare.
            if now > before && (before == 0 || now == 2) {
                ui.invoke_remind_of_test();
            }
            sync_model(&ui.get_apps(), view.apps.into_iter().map(app_row).collect());
        }
        Update::Status(status) => ui.set_routing(status.routing),
        Update::NeedsSetup(note) => {
            ui.set_screen(Screen::Setup);
            if !note.is_empty() && ui.get_setup_note().is_empty() {
                ui.set_setup_note(note.into());
            }
        }
        Update::Restarting => {}
        Update::Offline(e) => {
            ui.set_can_restart(false);
            ui.set_notice(format!("The service isn't answering: {e}").into());
            ui.set_notice_is_error(true);
        }
    }
}

thread_local! {
    /// Images can't leave the UI thread, and reusing them lets unchanged rows compare equal.
    static ICONS: RefCell<HashMap<String, Image>> = RefCell::default();
}

fn app_row(app: view::AppView) -> AppRow {
    let icon = match (app.path, app.icon) {
        (Some(path), Some(pixels)) => ICONS.with_borrow_mut(|icons| {
            icons
                .entry(path)
                .or_insert_with(|| Image::from_rgba8(pixels))
                .clone()
        }),
        _ => Image::default(),
    };
    AppRow {
        exe: app.exe.into(),
        name: app.name.into(),
        icon,
        choice: app.choice,
        running: app.running,
    }
}

/// Updates only the rows that changed, so the list keeps its scroll position.
fn sync_model<T: Clone + PartialEq + 'static>(model: &ModelRc<T>, rows: Vec<T>) {
    let Some(vec) = model.as_any().downcast_ref::<VecModel<T>>() else {
        return;
    };
    while vec.row_count() > rows.len() {
        vec.remove(vec.row_count() - 1);
    }
    for (i, row) in rows.into_iter().enumerate() {
        match vec.row_data(i) {
            Some(old) if old == row => {}
            Some(_) => vec.set_row_data(i, row),
            None => vec.push(row),
        }
    }
}
