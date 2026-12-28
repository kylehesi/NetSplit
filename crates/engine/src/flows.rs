//! Registry of active relays (TCP connections and UDP sessions) by outbound
//! interface and app, so that flows can be torn down the moment their adapter
//! becomes unavailable or their app's rule changes. Apps then reconnect and get a
//! fresh routing decision instead of hanging on a dead link or keeping the old one.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

use crate::policy::{Decision, Proto, Route};

struct Entry {
    /// `None`: a blocked session that only swallows packets.
    if_index: Option<u32>,
    app: Option<String>,
    proto: Proto,
    kill: oneshot::Sender<()>,
}

#[derive(Default)]
pub struct FlowTable {
    next_id: AtomicU64,
    entries: Mutex<HashMap<u64, Entry>>,
}

/// Removes the flow from the table when the relay ends.
pub struct FlowGuard {
    table: Arc<FlowTable>,
    id: u64,
}

impl Drop for FlowGuard {
    fn drop(&mut self) {
        self.table.entries.lock().unwrap().remove(&self.id);
    }
}

impl FlowTable {
    /// Registers a flow with the decision it was given. The receiver fires when the
    /// flow must be torn down; keep the guard alive for as long as the relay runs.
    pub fn register(
        self: &Arc<Self>,
        decision: &Decision,
        proto: Proto,
    ) -> (FlowGuard, oneshot::Receiver<()>) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (kill, rx) = oneshot::channel();
        self.entries.lock().unwrap().insert(
            id,
            Entry {
                if_index: match decision.route {
                    Route::Interface(if_index) => Some(if_index),
                    Route::Block => None,
                },
                app: decision.app.clone(),
                proto,
                kill,
            },
        );
        (
            FlowGuard {
                table: self.clone(),
                id,
            },
            rx,
        )
    }

    /// Tears down every flow on `if_index`; returns how many were signalled.
    pub fn reset_interface(&self, if_index: u32) -> usize {
        self.reset(|e| e.if_index == Some(if_index))
    }

    /// Tears down every flow of `app` (lowercase exe name), blocked ones included.
    pub fn reset_app(&self, app: &str) -> usize {
        self.reset(|e| e.app.as_deref() == Some(app))
    }

    /// Tears down every flow; used when the engine stops.
    pub fn reset_all(&self) -> usize {
        self.reset(|_| true)
    }

    fn reset(&self, matches: impl Fn(&Entry) -> bool) -> usize {
        let mut entries = self.entries.lock().unwrap();
        let ids: Vec<u64> = entries
            .iter()
            .filter(|(_, e)| matches(e))
            .map(|(&id, _)| id)
            .collect();
        for id in &ids {
            if let Some(entry) = entries.remove(id) {
                let _ = entry.kill.send(());
            }
        }
        ids.len()
    }

    /// `(if_index, proto)` of every flow that carries traffic.
    pub fn active(&self) -> Vec<(u32, Proto)> {
        self.entries
            .lock()
            .unwrap()
            .values()
            .filter_map(|e| Some((e.if_index?, e.proto)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn via(if_index: u32, app: &str) -> Decision {
        Decision {
            route: Route::Interface(if_index),
            app: Some(app.into()),
        }
    }

    #[test]
    fn reset_only_hits_the_given_interface() {
        let table = Arc::new(FlowTable::default());
        let (_a, mut kill_a) = table.register(&via(7, "a.exe"), Proto::Tcp);
        let (_b, mut kill_b) = table.register(&via(7, "b.exe"), Proto::Udp);
        let (_c, mut kill_c) = table.register(&via(9, "a.exe"), Proto::Tcp);

        assert_eq!(table.reset_interface(7), 2);
        assert!(kill_a.try_recv().is_ok());
        assert!(kill_b.try_recv().is_ok());
        assert!(
            kill_c.try_recv().is_err(),
            "flow on another interface must survive"
        );
        assert_eq!(table.active(), vec![(9, Proto::Tcp)]);
        assert_eq!(table.reset_interface(7), 0, "already reset");
    }

    #[test]
    fn reset_app_includes_blocked_sessions() {
        let table = Arc::new(FlowTable::default());
        let (_a, mut kill_a) = table.register(&via(7, "a.exe"), Proto::Tcp);
        let (_b, mut kill_b) = table.register(&via(7, "b.exe"), Proto::Tcp);
        let blocked = Decision {
            route: Route::Block,
            app: Some("a.exe".into()),
        };
        let (_c, mut kill_c) = table.register(&blocked, Proto::Udp);
        assert_eq!(table.active().len(), 2, "blocked sessions carry no traffic");

        assert_eq!(table.reset_app("a.exe"), 2);
        assert!(kill_a.try_recv().is_ok());
        assert!(kill_c.try_recv().is_ok());
        assert!(kill_b.try_recv().is_err(), "other apps must survive");
    }

    #[test]
    fn guard_removes_finished_flows() {
        let table = Arc::new(FlowTable::default());
        let (guard, _kill) = table.register(&via(3, "a.exe"), Proto::Tcp);
        assert_eq!(table.active().len(), 1);
        drop(guard);
        assert!(table.active().is_empty());
        assert_eq!(table.reset_interface(3), 0);
    }

    #[test]
    fn reset_all_includes_blocked_sessions() {
        let table = Arc::new(FlowTable::default());
        let (_a, mut kill_a) = table.register(&via(7, "a.exe"), Proto::Tcp);
        let blocked = Decision {
            route: Route::Block,
            app: None,
        };
        let (_b, mut kill_b) = table.register(&blocked, Proto::Udp);
        assert_eq!(table.reset_all(), 2);
        assert!(kill_a.try_recv().is_ok());
        assert!(kill_b.try_recv().is_ok());
    }
}
