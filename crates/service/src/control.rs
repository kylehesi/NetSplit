//! Turns the routing engine on and off while the service runs, and remembers the choice.

use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use netsplit_common::Status;
use netsplit_engine::flows::FlowTable;
use netsplit_engine::{Engine, EngineConfig, FULL_TUNNEL};
use serde::{Deserialize, Serialize};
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

/// Survives restarts of the service.
#[derive(Default, Serialize, Deserialize)]
struct Settings {
    routing: bool,
    /// The user quit NetSplit while routing was on; it stays off until they open it again.
    #[serde(default)]
    paused: bool,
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
        let saved = self.saved();
        if saved.routing && !saved.paused {
            self.start().await;
        }
    }

    fn saved(&self) -> Settings {
        std::fs::read(&self.settings)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, settings: &Settings) {
        let saved = self
            .settings
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| std::fs::write(&self.settings, serde_json::to_vec(settings)?));
        if let Err(e) = saved {
            warn!("failed to save {}: {e}", self.settings.display());
        }
    }

    /// Turns routing off without forgetting that the user had it on.
    pub async fn pause(&self) {
        let routing = self.saved().routing;
        self.save(&Settings {
            routing,
            paused: routing,
        });
        self.stop().await;
    }

    /// Undoes [`EngineControl::pause`]; does nothing if routing wasn't paused.
    pub async fn resume(&self) {
        let saved = self.saved();
        if saved.paused {
            self.set_routing(saved.routing).await;
        }
    }

    pub async fn set_routing(&self, enabled: bool) {
        self.save(&Settings {
            routing: enabled,
            paused: false,
        });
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
            running.engine.stop().await;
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

#[cfg(test)]
mod tests {
    use super::*;

    fn control(name: &str, settings: &str) -> EngineControl {
        let dir = std::env::temp_dir().join(format!("netsplit-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), settings).unwrap();
        let rules = Arc::new(RuleStore::load(dir.join("rules.json")).unwrap());
        EngineControl::load(rules, dir.join("settings.json"))
    }

    /// There is no wintun.dll next to the tests, so starting always leaves an error behind.
    async fn tried_to_start(control: &EngineControl) -> bool {
        control.status().await.error.is_some()
    }

    #[tokio::test]
    async fn quitting_keeps_routing_off_until_the_app_is_opened() {
        let control = control("pause", r#"{"routing":true}"#);
        control.pause().await;
        control.restore().await; // the PC was restarted
        assert!(!tried_to_start(&control).await);
        control.resume().await;
        assert!(tried_to_start(&control).await);
        assert!(!control.saved().paused);
    }

    #[tokio::test]
    async fn opening_the_app_does_not_turn_routing_on_by_itself() {
        let control = control("resume", r#"{"routing":false}"#);
        control.pause().await;
        control.resume().await;
        assert!(!tried_to_start(&control).await);
        assert!(!control.saved().routing);
    }
}
