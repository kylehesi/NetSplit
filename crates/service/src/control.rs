//! Turns the routing engine on and off while the service runs, and remembers the choice.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use netsplit_common::Status;
use netsplit_engine::flows::FlowTable;
use netsplit_engine::{Engine, EngineConfig, FULL_TUNNEL};
use tokio::sync::{watch, Mutex};
use tracing::{error, info, warn};

use crate::monitor;
use crate::policy::RulePolicy;
use crate::rules::RuleStore;

struct Running {
    engine: Engine,
    flows: Arc<FlowTable>,
    stop_monitor: watch::Sender<bool>,
}

#[derive(Default)]
struct Inner {
    running: Option<Running>,
    error: Option<String>,
}

pub struct EngineControl {
    rules: Arc<RuleStore>,
    settings: PathBuf,
    inner: Mutex<Inner>,
}

impl EngineControl {
    pub fn load(rules: Arc<RuleStore>, settings: PathBuf) -> Self {
        Self {
            rules,
            settings,
            inner: Mutex::default(),
        }
    }

    /// Turns routing on if it was on the last time the user touched the switch.
    pub async fn restore(&self) {
        let on = std::fs::read(&self.settings)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
            .and_then(|v| v["routing"].as_bool())
            .unwrap_or(false);
        if on {
            self.start().await;
        }
    }

    pub async fn set_routing(&self, enabled: bool) {
        let json = serde_json::json!({ "routing": enabled }).to_string();
        let saved = self
            .settings
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&self.settings, json));
        if let Err(e) = saved {
            warn!("failed to save {}: {e}", self.settings.display());
        }
        if enabled {
            self.start().await;
        } else {
            self.stop().await;
        }
    }

    pub async fn status(&self) -> Status {
        let inner = self.inner.lock().await;
        Status {
            version: env!("CARGO_PKG_VERSION").into(),
            routing: inner.running.is_some(),
            error: inner.error.clone(),
        }
    }

    /// Closes the app's connections so it reconnects under its new rule.
    pub async fn reset_app(&self, exe: &str) {
        if let Some(running) = &self.inner.lock().await.running {
            let reset = running.flows.reset_app(exe);
            info!(exe, reset, "rule changed, the app's connections were reset");
        }
    }

    async fn start(&self) {
        let mut inner = self.inner.lock().await;
        if inner.running.is_some() {
            return;
        }
        match start_engine(self.rules.clone()).await {
            Ok(running) => {
                inner.running = Some(running);
                inner.error = None;
            }
            Err(e) => {
                error!("failed to start engine: {e:#}");
                inner.error = Some(format!("{e:#}"));
            }
        }
    }

    pub async fn stop(&self) {
        let mut inner = self.inner.lock().await;
        inner.error = None;
        if let Some(running) = inner.running.take() {
            let _ = running.stop_monitor.send(true);
            // Dropping the engine removes the routes and joins its reader thread.
            let _ = tokio::task::spawn_blocking(move || drop(running.engine)).await;
        }
    }
}

async fn start_engine(rules: Arc<RuleStore>) -> Result<Running> {
    let policy = Arc::new(RulePolicy::new(rules, None));
    let config = EngineConfig {
        wintun_dll: crate::wintun_path()?,
        routes: FULL_TUNNEL.to_vec(),
    };
    let engine = Engine::start(config, policy.clone()).await?;
    policy.set_tun_if_index(engine.if_index());
    let flows = engine.flows();
    let (stop_monitor, stopped) = watch::channel(false);
    tokio::spawn(monitor::run(policy, flows.clone(), stopped));
    Ok(Running {
        engine,
        flows,
        stop_monitor,
    })
}
