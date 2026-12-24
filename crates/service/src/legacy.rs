//! Moves an installation from before the app was renamed (App-Router) over to NetSplit.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context, Result};
use tracing::warn;
use windows_service::service::{ServiceAccess, ServiceState};
use windows_service::service_manager::{ServiceManager, ServiceManagerAccess};

const SERVICE: &str = "RouterService";
const UI_EXE: &str = "app-router.exe";
const FILES: [&str; 3] = ["router-service.exe", UI_EXE, "wintun.dll"];
const FIREWALL_RULE: &str = "Router TUN";

/// Removes the old service, firewall rule, shortcut and program files, and copies the
/// rules and the routing switch to `data_dir`. Does nothing unless the old service is
/// really ours: "RouterService" is a name another program could be using too.
pub fn migrate(data_dir: &Path) -> Result<()> {
    let program_data = folder("ProgramData", r"C:\ProgramData");
    let dir = folder("ProgramFiles", r"C:\Program Files").join("App-Router");

    let manager = ServiceManager::local_computer(None::<&str>, ServiceManagerAccess::CONNECT)?;
    let access = ServiceAccess::QUERY_CONFIG
        | ServiceAccess::QUERY_STATUS
        | ServiceAccess::STOP
        | ServiceAccess::DELETE;
    let Ok(service) = manager.open_service(SERVICE, access) else {
        return Ok(());
    };
    let command = service.query_config()?.executable_path;
    if !is_ours(&command.to_string_lossy(), &dir) {
        return Ok(());
    }
    copy_settings(&program_data.join("Router"), data_dir);

    // Two services routing at the same time would fight over the routes, so the new one
    // must not start before the old one is gone.
    if service.query_status()?.current_state != ServiceState::Stopped {
        service.stop().context("failed to stop the old service")?;
        for _ in 0..50 {
            if service.query_status()?.current_state == ServiceState::Stopped {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    service
        .delete()
        .context("failed to remove the old service")?;
    drop(service);

    // The rest is leftovers; failing to remove them doesn't get in the way.
    close_old_ui(&dir.join(UI_EXE));
    if let Err(e) = netsplit_sys::firewall::remove_rule_named(FIREWALL_RULE) {
        warn!("failed to remove the old firewall rule: {e}");
    }
    let start_menu = program_data.join(r"Microsoft\Windows\Start Menu\Programs");
    let _ = std::fs::remove_file(start_menu.join("App-Router.lnk"));
    for name in FILES {
        let _ = std::fs::remove_file(dir.join(name));
    }
    let _ = std::fs::remove_dir(dir); // only succeeds if nothing else is in there
    Ok(())
}

/// Does this service command line run the exe we installed into `dir`?
fn is_ours(command: &str, dir: &Path) -> bool {
    let exe = dir.join(FILES[0]).to_string_lossy().to_lowercase();
    command
        .trim_start_matches('"')
        .to_lowercase()
        .starts_with(&exe)
}

/// Ends the old tray app, which would keep its exe locked. Matches the full path, never
/// just the file name.
fn close_old_ui(exe: &Path) {
    let exe = exe.to_string_lossy().to_lowercase();
    let running = netsplit_sys::processes::list_processes().unwrap_or_default();
    for process in running {
        let path = netsplit_sys::processes::process_path(process.pid);
        if path.is_some_and(|p| p.to_lowercase() == exe) {
            let _ = Command::new("taskkill")
                .args(["/PID", &process.pid.to_string(), "/F"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            std::thread::sleep(Duration::from_millis(500)); // until the exe is unlocked
        }
    }
}

/// Never overwrites settings that NetSplit already has.
fn copy_settings(from: &Path, to: &Path) {
    let _ = std::fs::create_dir_all(to);
    for name in ["rules.json", "settings.json"] {
        let (old, new) = (from.join(name), to.join(name));
        if old.exists() && !new.exists() {
            if let Err(e) = std::fs::copy(&old, &new) {
                warn!("failed to copy {}: {e}", old.display());
            }
        }
    }
}

fn folder(variable: &str, default: &str) -> PathBuf {
    std::env::var_os(variable).map_or_else(|| PathBuf::from(default), PathBuf::from)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_service_is_recognized() {
        let dir = Path::new(r"C:\Program Files\App-Router");
        assert!(is_ours(
            r#""C:\Program Files\App-Router\router-service.exe" service"#,
            dir
        ));
        assert!(is_ours(
            r"C:\Program Files\App-Router\router-service.exe service",
            dir
        ));
        assert!(!is_ours(r"C:\Vendor\router-service.exe service", dir));
        assert!(!is_ours(r"C:\Windows\System32\svchost.exe -k netsvcs", dir));
    }

    #[test]
    fn settings_are_copied_once() {
        let base = std::env::temp_dir().join(format!("netsplit-legacy-{}", std::process::id()));
        let (old, new) = (base.join("old"), base.join("new"));
        std::fs::create_dir_all(&old).unwrap();
        std::fs::write(old.join("rules.json"), "old").unwrap();

        copy_settings(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("rules.json")).unwrap(),
            "old"
        );
        assert!(!new.join("settings.json").exists());

        std::fs::write(new.join("rules.json"), "newer").unwrap();
        copy_settings(&old, &new);
        assert_eq!(
            std::fs::read_to_string(new.join("rules.json")).unwrap(),
            "newer"
        );
        std::fs::remove_dir_all(base).unwrap();
    }
}
