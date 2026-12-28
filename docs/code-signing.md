# Code signing policy

**Status: releases are not signed yet.** NetSplit plans to apply to
[SignPath Foundation](https://signpath.org), which signs open source projects for free. This page
describes how signing will work and will be updated when it does.

## Rules

- Only files built by [GitHub Actions](https://github.com/kylehesi/NetSplit/actions) from this
  repository are signed, never files from someone's PC.
- Every signing request is approved by hand, once per release.
- `wintun.dll` comes unchanged from [wintun.net](https://www.wintun.net) and keeps WireGuard's own
  signature.

## Roles

| Role | Who |
|---|---|
| Author, reviewer, approver | [kylehesi](https://github.com/kylehesi) |

Changes from anyone else come in as pull requests and are reviewed before they are merged.

## Privacy

This program will not transfer any information to other networked systems unless specifically
requested by the user or the person installing or operating it. NetSplit passes on the traffic of
your apps, but doesn't record, inspect or send it anywhere else. It contacts a server on its own
only when you start one of these: the speed test, in the panel or with the `speedtest` command,
exchanges meaningless data with `speed.cloudflare.com` and sends small queries to a public DNS server
(1.1.1.1, 8.8.8.8 or 9.9.9.9), and the commands `probe` and `engine-test` ask `api.ipify.org` for
your public IP address. As with any website, those servers see your IP address. The results of the
speed test stay on your PC.

## Reporting a problem

Please open an [issue](https://github.com/kylehesi/NetSplit/issues) if a NetSplit file looks tampered
with or behaves unexpectedly.
