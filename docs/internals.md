# How NetSplit works inside

For the short version and the install steps, see the [README](../README.md).

## Parts

```
+----------------+  named pipe (JSON)  +----------------------------------------------+
| netsplit       | <-----------------> | netsplit-service  (Windows service, SYSTEM)  |
| Slint, Rust    |                     |  - ipc    : talks to the UI                  |
| normal user    |                     |  - rules  : exe -> adapter GUID rules        |
+----------------+                     |  - engine : TUN + routing                    |
                                       +----------------------------------------------+
```

| Crate | Purpose |
|---|---|
| `crates/common` | Shared types and the IPC protocol |
| `crates/sys` | Windows APIs: adapters + SSID, processes, socket->PID tables, interface address/MTU/routes, firewall rule, privileges, policy |
| `crates/engine` | Wintun TUN, packet parsing and rewriting, TCP NAT, UDP sessions, interface-bound sockets (`IP_UNICAST_IF`) |
| `crates/speedtest` | Speed and stability test, several connections at the same time |
| `crates/service` | Background service + diagnostic commands |
| `crates/ui` | Desktop UI |

## How routing works

- A Wintun TUN adapter is created at `198.18.0.1/30`. This is the RFC 2544 benchmarking range,
  so it does not clash with home or office networks.
- Routes `0.0.0.0/1` and `128.0.0.0/1` send IPv4 traffic into the TUN. They are more specific
  than the default route, so the real default routes stay untouched. `2000::/3` covers IPv6.
- **TCP** uses "system stack" NAT: packets are rewritten in place (with incremental checksum
  updates) and handed to a local listener in Windows' own TCP stack. Windows keeps handling
  windowing and congestion control; the service only relays bytes to the chosen adapter.
- **UDP** gets one interface-bound socket per application port (full cone), so games, QUIC and
  STUN work.
- For every new connection: socket -> PID -> exe -> rule -> adapter. Socket table scans are
  shared between concurrent lookups (a scan that started after a lookup began always contains
  its socket), so a burst of 50 new connections costs a couple of scans instead of 50. Exe
  names are cached per process instance (PID + start time, since Windows reuses PIDs).
- Outbound sockets are pinned to their adapter with `IP_UNICAST_IF`, so they never loop back
  into the TUN.
- The TUN MTU is 9000.
- **Failover:** the service listens for Windows network change notifications. When an adapter
  stops being usable (unplugged, disconnected, lost its IPv4 gateway), every TCP connection on
  it is reset with RST and every UDP session on it is closed. Apps reconnect right away and the
  new connections follow the rule's fallback instead of hanging on a dead link. A UDP session
  also ends as soon as sending through its adapter fails.
- **IPv6 is not carried yet.** Internet IPv6 is still routed into the TUN and TCP attempts are
  rejected with RST, so applications fall back to IPv4 and rules cannot be bypassed over IPv6.
- If the service stops or crashes, the routes and the TUN disappear and networking returns to
  normal.

## Why this design

- **No driver signing needed:** Wintun is signed by WireGuard and shipped next to the exe.
- **Rust:** C/C++ speed without garbage collector pauses, plus memory safety.
- **Statically linked CRT** (`crt-static`): no VC++ Redistributable to install.

## Speed test

`crates/speedtest` runs in the calling program (the panel, or the `speedtest` command), not in the
service, and binds every socket to its adapter, so the result is the same with routing on or off.
All connections are measured at the same moment, in three parts:

1. **Idle, 60 s:** a small DNS query every 100 ms to a public DNS server and a ping every
   200 ms to the router. This shows outages and unsteady answers, and whether they come from
   the Wi-Fi or from the internet behind it.
2. **Download, up to 10 s:** two connections, up to six on a fast line. The first 2 s are
   ramp-up and don't count. It ends early once the speed is steady, to save data. The queries
   go on, which shows how slow the line gets to answer while it is busy.
3. **Upload, up to 10 s:** the same in the other direction.

Speeds count the data itself, without protocol overhead. An upload only counts once the other
side has confirmed it, or data waiting inside Windows would look like speed. What can't be
measured is reported as such, never as zero. Nothing is written to disk and results stay on
the PC.

The test servers are Cloudflare's. Everything that depends on them is in
`crates/speedtest/src/server.rs`; if they stop working for us, describe another HTTP server
there and release an update. The tests in `crates/speedtest/tests` already measure a server
with different addresses.

## Files

- Rules: `%ProgramData%\NetSplit\rules.json`, routing switch: `settings.json` next to it
- Service log: `%ProgramData%\NetSplit\service.log`

## Firewall rule

The `NetSplit TUN` rule allows inbound TCP only from `198.18.0.2` to `198.18.0.1`. It is needed
because TCP is relayed through a local listener.

## Diagnostic commands

```powershell
netsplit-service adapters                  # adapters, SSIDs, IPs, gateways
netsplit-service apps                      # applications using the network
netsplit-service probe "<adapter>"         # public IP through this adapter
netsplit-service speedtest                 # speed and stability of all connections at once
netsplit-service doctor                    # is the system ready?
netsplit-service tun-test                  # does Wintun work? (administrator)
netsplit-service engine-test ["<adapter>"] # end-to-end engine test (administrator)
netsplit-service watch                     # show adapters becoming available/unavailable live
```

`engine-test` routes only a few test addresses into the TUN and checks TCP, UDP/DNS, IPv6
rejection and failover (an open connection is reset when its adapter is marked unavailable)
end to end; all other traffic is left untouched.

## Continuous integration

Every push and pull request checks formatting, clippy and the tests, builds the installer
(`installer/netsplit.iss`) and then uses it on the build machine: install, engine test with real
traffic, update over a running copy, uninstall, and a check that nothing is left behind
(`scripts/test-installer.ps1`). A tag such as `v0.4.0` also publishes the installer; the tag has to
match the version in `Cargo.toml`. After a release, `scripts/get-setup.ps1` puts its setup into the
project folder.

## What setup changes on the PC

| Change | Undone by uninstalling |
|---|---|
| Files in `C:\Program Files\NetSplit`, Start menu and desktop shortcuts | yes |
| `NetSplit` service, runs as SYSTEM | yes |
| `NetSplit TUN` firewall rule | yes |
| `fMinimizeConnections = 0`, so Windows keeps two connections up | yes, the old value is put back |
| Rules and settings in `C:\ProgramData\NetSplit` | the uninstaller asks |
