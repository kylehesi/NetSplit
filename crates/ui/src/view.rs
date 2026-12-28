//! Turns the service's raw data into what the panel shows.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::time::Instant;

use netsplit_common::{AdapterInfo, AdapterKind, AppInfo, Rule, Status, BLOCK_TARGET};
use netsplit_sys::shell;
use serde::{Deserialize, Serialize};
use slint::{Color, Rgba8Pixel, SharedPixelBuffer};

use crate::Connection;

/// Bigger than the 24 px it is drawn at, so it stays sharp on scaled displays.
const ICON_SIZE: u32 = 48;

const TINTS: [u32; 5] = [0x8fc1ff, 0xffb27a, 0x9fd8a0, 0xd9b3ff, 0xf5df8a];

pub struct Snapshot {
    pub status: Status,
    pub adapters: Vec<AdapterInfo>,
    pub apps: Vec<AppInfo>,
    pub rules: Vec<Rule>,
}

pub struct View {
    pub routing: bool,
    pub notice: String,
    pub notice_is_error: bool,
    /// Routing couldn't start; restarting the service may help.
    pub can_restart: bool,
    pub connections: Vec<Connection>,
    /// What each choice on an app row means: `None` = automatic, otherwise the rule target.
    pub targets: Vec<Option<String>>,
    pub apps: Vec<AppView>,
}

#[derive(Clone)]
pub struct AppView {
    pub exe: String,
    pub name: String,
    pub path: Option<String>,
    pub icon: Option<SharedPixelBuffer<Rgba8Pixel>>,
    pub choice: i32,
    pub running: bool,
}

/// Names of things a rule refers to, kept on disk so an unplugged phone or a closed
/// app still shows up under its own name.
#[derive(Default, Clone, PartialEq, Serialize, Deserialize)]
struct Known {
    #[serde(default)]
    adapters: BTreeMap<String, KnownAdapter>,
    /// exe -> full path
    #[serde(default)]
    apps: BTreeMap<String, String>,
}

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct KnownAdapter {
    label: String,
    name: String,
}

type AppLook = (String, Option<SharedPixelBuffer<Rgba8Pixel>>);

/// State carried from one refresh to the next.
pub struct Builder {
    file: Option<PathBuf>,
    known: Known,
    /// guid -> (time, bytes received)
    received: HashMap<String, (Instant, u64)>,
    /// Apps that had a connection while the panel was open. They stay listed as long as
    /// they run, so rows don't jump around whenever an app happens to be idle.
    seen: HashSet<String>,
    looks: HashMap<String, AppLook>,
}

impl Builder {
    pub fn new() -> Self {
        let file = std::env::var_os("LOCALAPPDATA")
            .map(|dir| PathBuf::from(dir).join("NetSplit").join("known.json"));
        let known = file
            .as_ref()
            .and_then(|f| std::fs::read(f).ok())
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        Self {
            file,
            known,
            received: HashMap::new(),
            seen: HashSet::new(),
            looks: HashMap::new(),
        }
    }

    pub fn build(&mut self, s: &Snapshot, all_apps: bool) -> View {
        let before = self.known.clone();
        let (connections, guids) = self.connections(s);
        let mut targets = vec![None];
        targets.extend(guids.into_iter().map(Some));
        targets.push(Some(BLOCK_TARGET.into()));
        let apps = self.apps(s, &targets, all_apps);
        if self.known != before {
            self.save();
        }

        let online = connections.iter().filter(|c| c.available).count();
        let (notice, notice_is_error) = notice(&s.status, online);
        View {
            routing: s.status.routing,
            notice,
            notice_is_error,
            can_restart: s.status.error.is_some(),
            connections,
            targets,
            apps,
        }
    }

    fn connections(&mut self, s: &Snapshot) -> (Vec<Connection>, Vec<String>) {
        let mut adapters: Vec<&AdapterInfo> = s.adapters.iter().filter(|a| online(a)).collect();
        adapters.sort_by_key(|a| (kind_label(a), a.friendly_name.clone()));
        adapters.sort_by_key(|a| a.kind != AdapterKind::Wifi);

        let mut connections = Vec::new();
        let mut guids: Vec<String> = Vec::new();
        for a in adapters {
            let base = kind_label(a);
            let same = connections
                .iter()
                .filter(|c: &&Connection| c.label.starts_with(base))
                .count();
            let label = match same {
                0 => base.to_string(),
                n => format!("{base} {}", n + 1),
            };
            let name = match (&a.ssid, base) {
                (Some(ssid), _) => ssid.clone(),
                (None, "Phone") => label.clone(),
                (None, _) => a.friendly_name.clone(),
            };
            let detail = match (a.signal_quality, base) {
                (Some(q), _) => format!("Wi-Fi, signal {q}%"),
                (None, "Phone") => "USB tethering".into(),
                (None, "Cable") => "Ethernet".into(),
                (None, _) => a.description.clone(),
            };
            let known = KnownAdapter {
                label: label.clone(),
                name: name.clone(),
            };
            self.known.adapters.insert(a.guid.clone(), known);
            connections.push(Connection {
                label: label.into(),
                name: name.into(),
                speed: self.speed(a).into(),
                detail: detail.into(),
                tint: tint(connections.len()),
                available: true,
            });
            guids.push(a.guid.clone());
        }

        // Connections that rules refer to but that aren't up right now.
        for rule in &s.rules {
            if rule.adapter_guid == BLOCK_TARGET || guids.contains(&rule.adapter_guid) {
                continue;
            }
            let (label, name) = match self.known.adapters.get(&rule.adapter_guid) {
                Some(k) => (k.label.clone(), k.name.clone()),
                None => ("Other".into(), "Unknown".into()),
            };
            connections.push(Connection {
                label: label.into(),
                name: name.into(),
                speed: "Offline".into(),
                detail: "Apps use Auto".into(),
                tint: tint(connections.len()),
                available: false,
            });
            guids.push(rule.adapter_guid.clone());
        }
        (connections, guids)
    }

    /// Download speed since the previous refresh.
    fn speed(&mut self, a: &AdapterInfo) -> String {
        let now = Instant::now();
        let before = self
            .received
            .insert(a.guid.clone(), (now, a.rx_bytes))
            .map(|(at, bytes)| (now - at, a.rx_bytes.saturating_sub(bytes)));
        let mbps = match before {
            Some((elapsed, bytes)) if elapsed.as_secs_f64() > 0.1 => {
                bytes as f64 * 8.0 / 1e6 / elapsed.as_secs_f64()
            }
            _ => 0.0,
        };
        format_mbps(mbps)
    }

    fn apps(&mut self, s: &Snapshot, targets: &[Option<String>], all: bool) -> Vec<AppView> {
        let choice_of: HashMap<&str, i32> = s
            .rules
            .iter()
            .map(|r| {
                let choice = targets
                    .iter()
                    .position(|t| t.as_deref() == Some(r.adapter_guid.as_str()));
                (r.exe.as_str(), choice.unwrap_or(0) as i32)
            })
            .collect();

        let mut rows = Vec::new();
        for app in &s.apps {
            let ruled = choice_of.contains_key(app.exe.as_str());
            if is_own(&app.exe) {
                continue;
            }
            if app.tcp_connections > 0 {
                self.seen.insert(app.exe.clone());
            }
            if ruled {
                if let Some(path) = &app.path {
                    self.known.apps.insert(app.exe.clone(), path.clone());
                }
            }
            let listed = self.seen.contains(&app.exe) && !is_system(app.path.as_deref());
            if all || ruled || listed {
                rows.push((app.exe.clone(), app.path.clone(), true));
            }
        }
        for rule in &s.rules {
            if !s.apps.iter().any(|a| a.exe == rule.exe) {
                let path = self.known.apps.get(&rule.exe).cloned();
                rows.push((rule.exe.clone(), path, false));
            }
        }

        let mut views: Vec<AppView> = rows
            .into_iter()
            .map(|(exe, path, running)| {
                let (name, icon) = self.look(&exe, path.as_deref());
                AppView {
                    choice: choice_of.get(exe.as_str()).copied().unwrap_or(0),
                    exe,
                    name,
                    path,
                    icon,
                    running,
                }
            })
            .collect();
        views.sort_by_cached_key(|v| (v.name.to_lowercase(), v.exe.clone()));
        views
    }

    fn look(&mut self, exe: &str, path: Option<&str>) -> AppLook {
        let plain = || exe.strip_suffix(".exe").unwrap_or(exe).to_string();
        let Some(path) = path else {
            return (plain(), None);
        };
        self.looks
            .entry(path.to_string())
            .or_insert_with(|| {
                let icon = shell::exe_icon(path, ICON_SIZE)
                    .map(|i| SharedPixelBuffer::clone_from_slice(&i.rgba, i.size, i.size));
                (shell::file_description(path).unwrap_or_else(plain), icon)
            })
            .clone()
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        // Only cosmetic data; losing it is not worth bothering the user.
        let _ = file.parent().map(std::fs::create_dir_all);
        if let Ok(json) = serde_json::to_vec_pretty(&self.known) {
            let _ = std::fs::write(file, json);
        }
    }
}

fn notice(status: &Status, online: usize) -> (String, bool) {
    if let Some(error) = &status.error {
        return (format!("Routing couldn't start: {error}"), true);
    }
    let text = match (status.routing, online) {
        (_, 0) => "No internet connection.",
        (_, 1) => "Only one connection is up. Add another, such as a phone over USB or a second Wi-Fi adapter, to split your apps.",
        (false, _) => "Routing is off. Windows picks the connection for every app.",
        (true, _) => "",
    };
    (text.into(), false)
}

/// Same rule the routing engine uses to decide whether an adapter can carry traffic.
fn online(a: &AdapterInfo) -> bool {
    a.connected && a.ipv4_gateway().is_some() && !a.ipv4.is_empty()
}

pub fn kind_label(a: &AdapterInfo) -> &'static str {
    // Tethered phones show up as Ethernet adapters: Android as RNDIS, iPhones as Apple.
    let phone = ["NDIS", "Apple Mobile"];
    match a.kind {
        AdapterKind::Wifi => "Wi-Fi",
        AdapterKind::Cellular => "SIM",
        AdapterKind::Ethernet if phone.iter().any(|p| a.description.contains(p)) => "Phone",
        AdapterKind::Ethernet if a.hardware => "Cable",
        _ => "Other",
    }
}

fn is_own(exe: &str) -> bool {
    matches!(exe, "netsplit.exe" | "netsplit-service.exe")
}

/// Windows components, and protected processes whose path can't be read.
fn is_system(path: Option<&str>) -> bool {
    path.is_none_or(|p| p.to_lowercase().starts_with(r"c:\windows\"))
}

fn tint(index: usize) -> Color {
    Color::from_argb_encoded(0xff00_0000 | TINTS[index % TINTS.len()])
}

pub fn format_mbps(mbps: f64) -> String {
    if mbps < 0.05 {
        "0 Mbps".into()
    } else if mbps < 100.0 {
        format!("{mbps:.1} Mbps")
    } else {
        format!("{mbps:.0} Mbps")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn adapter(guid: &str, kind: AdapterKind, description: &str, up: bool) -> AdapterInfo {
        AdapterInfo {
            guid: guid.into(),
            if_index: 1,
            luid: 1,
            friendly_name: format!("name-{guid}"),
            description: description.into(),
            kind,
            hardware: true,
            connected: up,
            ssid: (kind == AdapterKind::Wifi).then(|| "Home".into()),
            signal_quality: None,
            ipv4: vec!["10.0.0.2".into()],
            ipv6: vec![],
            gateways: if up { vec!["10.0.0.1".into()] } else { vec![] },
            ipv4_metric: 1,
            link_speed_bps: 0,
            rx_bytes: 0,
            tx_bytes: 0,
        }
    }

    fn app(exe: &str, path: &str, tcp: u32) -> AppInfo {
        AppInfo {
            exe: exe.into(),
            path: Some(path.into()),
            pids: vec![1],
            tcp_connections: tcp,
            udp_endpoints: 0,
        }
    }

    fn rule(exe: &str, target: &str) -> Rule {
        Rule {
            exe: exe.into(),
            adapter_guid: target.into(),
            on_unavailable: Default::default(),
        }
    }

    fn builder() -> Builder {
        Builder {
            file: None,
            known: Known::default(),
            received: HashMap::new(),
            seen: HashSet::new(),
            looks: HashMap::new(),
        }
    }

    fn snapshot() -> Snapshot {
        Snapshot {
            status: Status {
                version: "0".into(),
                routing: true,
                error: None,
            },
            adapters: vec![
                adapter(
                    "phone",
                    AdapterKind::Ethernet,
                    "Remote NDIS based Internet Sharing Device",
                    true,
                ),
                adapter("wifi", AdapterKind::Wifi, "Intel Wi-Fi", true),
                adapter("lan", AdapterKind::Ethernet, "Realtek GbE", false),
            ],
            apps: vec![
                app("game.exe", r"D:\game.exe", 3),
                app("idle.exe", r"D:\idle.exe", 0),
                app("svchost.exe", r"C:\Windows\System32\svchost.exe", 5),
                app("netsplit.exe", r"D:\netsplit.exe", 1),
            ],
            rules: vec![rule("game.exe", "phone"), rule("chat.exe", BLOCK_TARGET)],
        }
    }

    #[test]
    fn choices_map_to_rule_targets() {
        let view = builder().build(&snapshot(), false);
        let labels: Vec<_> = view.connections.iter().map(|c| c.label.as_str()).collect();
        assert_eq!(
            labels,
            ["Wi-Fi", "Phone"],
            "unused, disconnected adapters are left out"
        );
        let targets: Vec<_> = view.targets.iter().map(|t| t.as_deref()).collect();
        assert_eq!(
            targets,
            [None, Some("wifi"), Some("phone"), Some(BLOCK_TARGET)]
        );

        let rows: Vec<_> = view
            .apps
            .iter()
            .map(|a| (a.exe.as_str(), a.choice, a.running))
            .collect();
        assert_eq!(rows, [("chat.exe", 3, false), ("game.exe", 2, true)]);
        assert_eq!(view.notice, "");
    }

    #[test]
    fn all_apps_lists_everything_but_ourselves() {
        let view = builder().build(&snapshot(), true);
        let exes: Vec<_> = view.apps.iter().map(|a| a.exe.as_str()).collect();
        assert!(exes.contains(&"svchost.exe") && exes.contains(&"idle.exe"));
        assert!(!exes.contains(&"netsplit.exe"));
    }

    #[test]
    fn unplugged_phone_keeps_its_name_and_its_apps() {
        let mut builder = builder();
        let mut s = snapshot();
        builder.build(&s, false);
        s.adapters.remove(0);
        let view = builder.build(&s, false);
        let phone = &view.connections[1];
        assert_eq!((phone.label.as_str(), phone.available), ("Phone", false));
        let game = view.apps.iter().find(|a| a.exe == "game.exe").unwrap();
        assert_eq!(
            game.choice, 2,
            "the rule must not look as if it had been removed"
        );
        assert!(view.notice.starts_with("Only one connection"));
    }

    #[test]
    fn idle_apps_stay_listed_while_they_run() {
        let mut builder = builder();
        let mut s = snapshot();
        s.rules.clear();
        builder.build(&s, false);
        s.apps[0].tcp_connections = 0;
        assert_eq!(builder.build(&s, false).apps.len(), 1);
        s.apps.remove(0);
        assert!(builder.build(&s, false).apps.is_empty());
    }

    #[test]
    fn formats_speed() {
        assert_eq!(format_mbps(0.0), "0 Mbps");
        assert_eq!(format_mbps(12.72), "12.7 Mbps");
        assert_eq!(format_mbps(431.4), "431 Mbps");
    }
}
