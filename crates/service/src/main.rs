//! NetSplit background service and diagnostic commands.

mod control;
mod diag;
mod ipc;
mod monitor;
mod policy;
mod rules;
mod winsvc;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::{Context, Result};
use tokio::sync::watch;
use tracing::info;

const HELP: &str = "NetSplit service

Usage: netsplit-service <command>

  run [--engine]  Run in the console (development; stop with Ctrl+C).
                  --engine: also start routing (all traffic; administrator)
  install         Copy to Program Files, install and start the service (administrator)
  uninstall       Stop and remove the service (administrator)
  firewall        Add the firewall rule for the TUN adapter (administrator)

Diagnostics:
  adapters        List network adapters with their SSIDs
  apps            List applications using the network
  probe <name>    Show the public IP via the given adapter (e.g. probe \"Wi-Fi 2\")
  speedtest [--quick] [--max-mb N] [name...]
                  Measure speed and stability of all connections at the same time,
                  or only the named ones. Uses data; --max-mb limits each direction
  tun-test        Create the Wintun adapter and capture packets for 10 s (administrator)
  engine-test [name]
                  Run the engine for a few test addresses only and check TCP and
                  UDP relaying end to end; other traffic is untouched (administrator)
  watch           Show adapters becoming available/unavailable live (Ctrl+C to stop)
  doctor          Check whether the system is ready
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("run") => run_console(args.iter().any(|a| a == "--engine")),
        Some("service") => winsvc::run_dispatcher(),
        Some("install") => {
            let result = winsvc::install();
            // The UI runs this without a console window; leave the reason where it can find it.
            let log = rules::data_dir().join(netsplit_common::SETUP_ERROR_FILE);
            let _ = match &result {
                Ok(()) => std::fs::remove_file(log),
                Err(e) => std::fs::create_dir_all(rules::data_dir())
                    .and_then(|()| std::fs::write(log, format!("{e:#}"))),
            };
            result
        }
        Some("uninstall") => winsvc::uninstall(),
        Some("firewall") => diag::firewall(),
        Some("adapters") => diag::adapters(),
        Some("apps") => diag::apps(),
        Some("probe") => diag::probe(args.get(1).map(String::as_str)),
        Some("speedtest") => diag::speedtest(&args[1..]),
        Some("tun-test") => diag::tun_test(),
        Some("engine-test") => diag::engine_test(args.get(1).map(String::as_str)),
        Some("watch") => diag::watch(),
        Some("doctor") => diag::doctor(),
        _ => {
            print!("{HELP}");
            Ok(())
        }
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("Error: {e:#}");
            ExitCode::FAILURE
        }
    }
}

/// The service's actual work; both console mode and the Windows service run this.
/// `force_routing` turns routing on regardless of the remembered setting.
/// A stuck engine must not keep the service from stopping.
const STOP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

pub async fn run_core(shutdown: watch::Receiver<bool>, force_routing: bool) -> Result<()> {
    let rules = Arc::new(rules::RuleStore::load(
        rules::data_dir().join("rules.json"),
    )?);
    info!(count = rules.list().len(), "rules loaded");

    let engine = Arc::new(control::EngineControl::load(
        rules.clone(),
        rules::data_dir().join("settings.json"),
    ));
    if force_routing {
        engine.set_routing(true).await;
    } else {
        engine.restore().await;
    }

    let state = Arc::new(ipc::State {
        rules,
        engine: engine.clone(),
        restart: Default::default(),
    });
    let result = ipc::serve(state, shutdown).await;
    // Routes are removed and traffic goes back to normal; the setting is kept.
    if tokio::time::timeout(STOP_TIMEOUT, engine.stop())
        .await
        .is_err()
    {
        tracing::error!("routing didn't stop in time, ending anyway");
    }
    result
}

/// wintun.dll ships next to the exe.
pub fn wintun_path() -> Result<PathBuf> {
    let exe = std::env::current_exe()?;
    Ok(exe
        .parent()
        .context("could not determine the exe directory")?
        .join("wintun.dll"))
}

fn run_console(with_engine: bool) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(env_filter())
        .with_ansi(netsplit_sys::console::enable_ansi())
        .init();
    let rt = tokio::runtime::Runtime::new()?;
    rt.block_on(async {
        let (tx, rx) = watch::channel(false);
        tokio::spawn(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("stopping");
            let _ = tx.send(true);
        });
        run_core(rx, with_engine).await
    })
}

/// `wintun=off`: Wintun logs an "adapter not found" error when the adapter does
/// not exist yet; that is expected (we create it right away). Real Wintun errors
/// are returned to us as `Result` anyway.
pub fn env_filter() -> tracing_subscriber::EnvFilter {
    tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info,wintun=off"))
}
