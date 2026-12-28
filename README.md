![NetSplit: two internet connections, one PC. You decide which app uses which.](assets/banner.png)

[![CI](https://github.com/kylehesi/NetSplit/actions/workflows/ci.yml/badge.svg)](https://github.com/kylehesi/NetSplit/actions/workflows/ci.yml)

Windows sends everything through one internet connection, even when two are up. NetSplit lets
you pick the connection per app. Keep the game and Discord on the Wi-Fi, let Steam download over
your phone, and cut off the app that has no business being online.

It is a small panel that lives next to the clock. Each app has one button per connection, and a
click is all it takes to move it. The app's open connections are closed and it reconnects over the
new one, so you don't have to restart it.

## What you need

- Windows 10 or 11 (64-bit)
- Two internet connections that Windows sees as two network adapters

One Wi-Fi card can only be on one network at a time, so the second connection has to come from
something else. The easiest is a phone on a USB cable with USB tethering turned on. A USB Wi-Fi
adapter or a network cable works just as well.

## Install

1. Download `NetSplit-Setup.exe` from [Releases](https://github.com/kylehesi/NetSplit/releases/latest)
   and run it.
2. Open NetSplit from the desktop or the Start menu. It lives next to the clock from then on.

New versions install over the old one and keep your rules. To remove NetSplit, uninstall it like any
other program under **Settings > Apps**; that also takes back everything setup changed.

Releases aren't [code-signed](docs/code-signing.md) yet, so Windows may say "Windows protected your
PC". Choose **More info > Run anyway** if you trust the download, or
[build it yourself](#build-it-yourself). `SHA256SUMS.txt` on the release page has the checksum of the
installer.

## Use it

Turn on the switch at the top, then choose for each app:

| Button | What the app does |
|---|---|
| **Auto** | Uses whichever connection Windows prefers |
| **Wi-Fi**, **Phone**, **Cable** | Uses that connection |
| **Off** | Gets no internet at all |

Closing or minimizing the panel leaves it in the tray, behind the `^` arrow. If a connection drops,
its apps move to the one that still works. **Quit** turns routing off too, until you open NetSplit
again. Turn the switch off and Windows is back in charge, as if
NetSplit weren't there.

The gauge in the corner of the connection cards opens **Speedtest**. It measures all your connections
at the same time: speed, how slow they get while they are busy, and whether they break off for a
moment. It takes about a minute and a half and only runs when you start it.

## Good to know

- It doesn't add two connections together to make one download faster. Each app uses one of them.
- `ping` and `tracert` don't get answers while routing is on.
- Traffic goes over IPv4 only. Apps that try IPv6 first fall back to IPv4 on their own.
- Rules go by file name, so two programs that are both called `launcher.exe` share a rule.
- There is no server, account or VPN. Traffic goes straight from your PC to the connection you
  picked. Only the speed test uses servers, run by Cloudflare, and its results stay on your PC.

## How it works

NetSplit adds a virtual network adapter with [Wintun](https://www.wintun.net), and Windows sends its
traffic there. For every new connection, a background service looks up which program opened it, finds
your rule, and passes the traffic on through the adapter you chose. If the service stops, the virtual
adapter disappears and your network goes back to normal.

The details are in [docs/internals.md](docs/internals.md), and the plans are in [TODO.md](TODO.md).

## Build it yourself

You need Rust (stable, MSVC) and the Visual Studio 2022 Build Tools with C++ and the Windows SDK.

```powershell
cargo build --release
powershell -ExecutionPolicy Bypass -File scripts\fetch-wintun.ps1
target\release\netsplit.exe
```

The second line downloads `wintun.dll` from wintun.net and checks that it is signed by WireGuard. If
the build stops with `os error 4551`, Windows Smart App Control is blocking Rust's build scripts.

Press **Set up** in the panel to install the service from your own build.

## License

[MIT](LICENSE). Use it, change it, share it, sell it; just keep the license text. The libraries inside
have their own licenses, which the installer puts in `C:\Program Files\NetSplit\licenses`.
