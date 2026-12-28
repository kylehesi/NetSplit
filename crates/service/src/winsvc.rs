//! Windows service lifecycle: install, uninstall and startup from the SCM.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use netsplit_common::SERVICE_NAME;
use tokio::sync::watch;
use tracing::{error, info, warn};
use windows_service::service::{
    Service, ServiceAccess, ServiceAction, ServiceActionType, ServiceControl, ServiceControlAccept,
    ServiceErrorControl, ServiceExitCode, ServiceFailureActions, ServiceFailureResetPeriod,
    ServiceInfo, ServiceStartType, ServiceState, ServiceStatus, ServiceType,
};
use windows_service::service_control_handler::{self, ServiceControlHandlerResult};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};
use windows_service::{define_windows_service, service_dispatcher};

use crate::rules::data_dir;

const DISPLAY_NAME: &str = "NetSplit";
const DESCRIPTION: &str =
    "Lets you choose which internet connection (Wi-Fi, hotspot, Ethernet) each application uses.";

define_windows_service!(ffi_service_main, service_main);

/// Called when the SCM starts us as `netsplit-service.exe service`.
pub fn run_dispatcher() -> Result<()> {
    service_dispatcher::start(SERVICE_NAME, ffi_service_main)
        .context("failed to start the service dispatcher (this command is only meant to be invoked by Windows)")
}

fn service_main(_args: Vec<OsString>) {
    init_file_logging();
    if let Err(e) = run_service() {
        error!("service stopped with an error: {e:#}");
    }
}

fn run_service() -> Result<()> {
    let (tx, rx) = watch::channel(false);
    let handler = move |event| match event {
        ServiceControl::Stop | ServiceControl::Shutdown => {
            let _ = tx.send(true);
            ServiceControlHandlerResult::NoError
        }
        ServiceControl::Interrogate => ServiceControlHandlerResult::NoError,
        _ => ServiceControlHandlerResult::NotImplemented,
    };
    let status = service_control_handler::register(SERVICE_NAME, handler)?;
    let set_state = |state: ServiceState, accept: ServiceControlAccept, code: u32| {
        status.set_service_status(ServiceStatus {
            service_type: ServiceType::OWN_PROCESS,
            current_state: state,
            controls_accepted: accept,
            exit_code: ServiceExitCode::Win32(code),
            checkpoint: 0,
            wait_hint: Duration::default(),
            process_id: None,
        })
    };

    set_state(
        ServiceState::Running,
        ServiceControlAccept::STOP | ServiceControlAccept::SHUTDOWN,
        0,
    )?;
    info!("service started");

    let result = tokio::runtime::Runtime::new()
        .context("failed to start tokio")
        .and_then(|rt| {
            let result = rt.block_on(crate::run_core(rx, false));
            rt.shutdown_timeout(Duration::from_secs(5)); // a plain drop could wait forever
            result
        });

    // Non-zero code on error: the SCM counts it as a crash and restarts us per the recovery settings.
    let code = if result.is_ok() { 0 } else { 1 };
    info!("service stopped"); // before reporting it: Windows may end the process right after
    set_state(ServiceState::Stopped, ServiceControlAccept::empty(), code)?;
    result
}

fn init_file_logging() {
    let dir = data_dir();
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("service.log"))
    {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(crate::env_filter())
            .with_ansi(false)
            .with_writer(Mutex::new(file))
            .try_init();
    }
}

/// Files that make up the app; they live side by side.
const SERVICE_EXE: &str = "netsplit-service.exe";
const UI_EXE: &str = "netsplit.exe";
const FILES: [&str; 3] = [SERVICE_EXE, UI_EXE, "wintun.dll"];

fn install_dir() -> PathBuf {
    std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"))
        .join("NetSplit")
}

/// Copies the app into Program Files. The service runs as SYSTEM, so its files must
/// not be in a folder that any program of the user can write to.
fn copy_files(target: &Path) -> Result<()> {
    let exe = std::env::current_exe()?;
    let source = exe.parent().context("no exe directory")?;
    if source.canonicalize().ok() == target.canonicalize().ok() {
        return Ok(());
    }
    std::fs::create_dir_all(target)?;
    for name in FILES {
        let (from, to) = (source.join(name), target.join(name));
        if !from.exists() {
            bail!("{} is missing", from.display());
        }
        // A running exe can't be overwritten, but it can be renamed out of the way.
        let old = to.with_extension("old");
        let _ = std::fs::remove_file(&old);
        if to.exists() {
            std::fs::rename(&to, &old)?;
        }
        std::fs::copy(&from, &to).with_context(|| format!("failed to copy {name}"))?;
        let _ = std::fs::remove_file(&old);
    }
    Ok(())
}

fn shortcut() -> PathBuf {
    std::env::var_os("ProgramData")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\ProgramData"))
        .join(r"Microsoft\Windows\Start Menu\Programs\NetSplit.lnk")
}

fn create_shortcut(target: &Path) -> Result<()> {
    let script = format!(
        "$s=(New-Object -ComObject WScript.Shell).CreateShortcut('{}');$s.TargetPath='{}';$s.Save()",
        shortcut().display(),
        target.display()
    );
    let status = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .status()?;
    if !status.success() {
        bail!("powershell exited with {status}");
    }
    Ok(())
}

/// Stops the service and waits up to 5 s.
fn stop(service: &Service) -> Result<()> {
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop()?;
        for _ in 0..50 {
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    Ok(())
}

/// Holds the policy value from before the installation, so uninstalling can put it back.
fn policy_backup() -> PathBuf {
    data_dir().join("previous-policy.json")
}

fn keep_all_connections_up() -> std::io::Result<()> {
    let previous = netsplit_sys::policy::minimize_connections();
    if previous == Some(0) {
        return Ok(()); // already allowed, by an earlier installation or by the user
    }
    std::fs::create_dir_all(data_dir())?;
    std::fs::write(policy_backup(), serde_json::to_vec(&previous)?)?;
    netsplit_sys::policy::allow_simultaneous_connections()
}

fn restore_policy() -> Result<()> {
    let Ok(saved) = std::fs::read(policy_backup()) else {
        return Ok(()); // we never changed it
    };
    netsplit_sys::policy::restore(serde_json::from_slice(&saved)?)?;
    std::fs::remove_file(policy_backup())?;
    Ok(())
}

/// Installs the app, or updates and restarts it if it is already installed.
pub fn install() -> Result<()> {
    let manager = ServiceManager::local_computer(
        None::<&str>,
        ServiceManagerAccess::CONNECT | ServiceManagerAccess::CREATE_SERVICE,
    )
    .context("cannot access the Service Control Manager (run as administrator)")?;
    let access = ServiceAccess::CHANGE_CONFIG
        | ServiceAccess::QUERY_STATUS
        | ServiceAccess::START
        | ServiceAccess::STOP;
    let existing = manager.open_service(SERVICE_NAME, access).ok();
    if let Some(service) = &existing {
        stop(service).context("failed to stop the running service")?;
    }

    let dir = install_dir();
    copy_files(&dir)?;
    let info = ServiceInfo {
        name: SERVICE_NAME.into(),
        display_name: DISPLAY_NAME.into(),
        service_type: ServiceType::OWN_PROCESS,
        start_type: ServiceStartType::AutoStart,
        error_control: ServiceErrorControl::Normal,
        executable_path: dir.join(SERVICE_EXE),
        launch_arguments: vec!["service".into()],
        dependencies: vec![],
        account_name: None, // LocalSystem
        account_password: None,
    };
    let service = match existing {
        Some(service) => {
            service.change_config(&info)?;
            service
        }
        None => manager
            .create_service(&info, access)
            .context("failed to create the service")?,
    };
    service.set_description(DESCRIPTION)?;

    // Restart automatically: right away the first time (also used by "Restart service" in
    // the panel), then after 5 s in case the service keeps crashing.
    let restart = |seconds| ServiceAction {
        action_type: ServiceActionType::Restart,
        delay: Duration::from_secs(seconds),
    };
    service.update_failure_actions(ServiceFailureActions {
        reset_period: ServiceFailureResetPeriod::After(Duration::from_secs(24 * 60 * 60)),
        reboot_msg: None,
        command: None,
        actions: Some(vec![restart(1), restart(5), restart(5)]),
    })?;
    service.set_failure_actions_on_non_crash_failures(true)?;

    // Stops Windows from dropping the second connection on its own.
    if let Err(e) = keep_all_connections_up() {
        warn!("failed to set the simultaneous connections policy: {e}");
    }
    netsplit_sys::firewall::ensure_rule(netsplit_engine::TUN_IP, netsplit_engine::PEER_IP)
        .context("failed to add the firewall rule")?;
    println!(
        "Firewall rule added ('{}').",
        netsplit_sys::firewall::RULE_NAME
    );

    service
        .start::<&str>(&[])
        .context("failed to start the service")?;
    if let Err(e) = create_shortcut(&dir.join(UI_EXE)) {
        warn!("failed to create the Start menu shortcut: {e:#}");
    }
    println!("Installed to {} and started.", dir.display());
    Ok(())
}

pub fn uninstall() -> Result<()> {
    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)
        .context("cannot access the Service Control Manager (run as administrator)")?;
    let service = manager
        .open_service(
            SERVICE_NAME,
            ServiceAccess::QUERY_STATUS | ServiceAccess::STOP | ServiceAccess::DELETE,
        )
        .context("service not found")?;

    stop(&service)?;
    service.delete()?;
    if netsplit_sys::firewall::rule_exists() {
        netsplit_sys::firewall::remove_rule()?;
    }
    if let Err(e) = restore_policy() {
        warn!("failed to restore the simultaneous connections policy: {e:#}");
    }
    let _ = std::fs::remove_file(shortcut());
    println!("Service, firewall rule and shortcut removed.");
    Ok(())
}
