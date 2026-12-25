# Collects the licenses of every library that ends up in the program into
# target\third-party.txt, which the installer ships. Most of them require it.

$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot
$target = 'x86_64-pc-windows-msvc'

$packages = @{}
$metadata = cargo metadata --format-version 1 --locked --filter-platform $target | Out-String | ConvertFrom-Json
foreach ($p in $metadata.packages) { $packages["$($p.name) v$($p.version)"] = $p }

$used = cargo tree --manifest-path "$root\Cargo.toml" --workspace --edges normal --target $target --prefix none --format '{p}' |
    ForEach-Object { ($_ -split ' ')[0..1] -join ' ' } | Where-Object { $_ } | Sort-Object -Unique

$out = New-Object Text.StringBuilder
[void]$out.AppendLine("NetSplit is built with the open source libraries below. Each is used under the license`r`nlisted with it; where a library offers a choice, NetSplit uses the permissive one. Slint is`r`nused under the Slint Royalty-free License 2.0.")
$missing = @()
foreach ($name in $used) {
    $p = $packages[$name]
    if (-not $p -or -not $p.source) { continue } # our own crates
    [void]$out.AppendLine("`r`n$('=' * 80)`r`n$name  ($($p.license))`r`n$($p.repository)`r`n")
    $dir = Split-Path -Parent $p.manifest_path
    $files = @(Get-ChildItem $dir -File | Where-Object Name -match '^(licen[sc]e|copying|notice|unlicense)')
    if (Test-Path "$dir\LICENSES") { $files += Get-ChildItem "$dir\LICENSES" -File | Where-Object Name -match 'Royalty-free|MIT|Apache|BSD' }
    if (-not $files) { $missing += $name }
    foreach ($f in $files) { [void]$out.AppendLine([IO.File]::ReadAllText($f.FullName).Trim() + "`r`n") }
}
New-Item -ItemType Directory -Force "$root\target" | Out-Null
[IO.File]::WriteAllText("$root\target\third-party.txt", $out.ToString())
Write-Host "Wrote target\third-party.txt: $($used.Count) packages, $([math]::Round($out.Length / 1KB)) KB"
if ($missing) { Write-Host "No license file in the package (license named only): $($missing -join ', ')" }
