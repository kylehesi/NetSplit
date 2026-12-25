# Installs, updates and uninstalls NetSplit for real and checks every trace of it.
# Needs administrator rights. Meant for CI: don't run it where NetSplit is in use.

$ErrorActionPreference = 'Stop'
$setup = Join-Path (Split-Path -Parent $PSScriptRoot) 'target\installer\NetSplit-Setup.exe'
$app = "$env:ProgramFiles\NetSplit"
$shortcut = "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\NetSplit.lnk"
$desktop = "$env:PUBLIC\Desktop\NetSplit.lnk"
$run = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run'
$policy = 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\WcmSvc\GroupPolicy'
$silent = '/VERYSILENT', '/SUPPRESSMSGBOXES', '/NORESTART'

function Check([string]$what, [bool]$ok) {
    if (-not $ok) { throw "FAILED: $what" }
    Write-Host "ok  $what"
}
function Policy { (Get-ItemProperty $policy -ErrorAction SilentlyContinue).fMinimizeConnections }
function FirewallRule { [bool](Get-NetFirewallRule -DisplayName 'NetSplit TUN' -ErrorAction SilentlyContinue) }
function Install([string]$file = $setup, [string[]]$options = @()) {
    $p = Start-Process $file -ArgumentList ($silent + $options + "/LOG=$env:TEMP\netsplit-setup.log") -Wait -PassThru
    if ($p.ExitCode -ne 0) { Get-Content "$env:TEMP\netsplit-setup.log" -Tail 40 }
    Check "setup exits with 0" ($p.ExitCode -eq 0)
    if (Test-Path "$env:ProgramData\NetSplit\setup-error.txt") { Get-Content "$env:ProgramData\NetSplit\setup-error.txt" }
    Check "service runs" ((Get-Service NetSplit -ErrorAction SilentlyContinue).Status -eq 'Running')
}

function Uninstall {
    $p = Start-Process "$app\unins000.exe" -ArgumentList $silent -Wait -PassThru
    Start-Sleep 5 # the uninstaller finishes from a temporary copy
    Check "uninstaller exits with 0" ($p.ExitCode -eq 0)
    Check "service is gone" (-not (Get-Service NetSplit -ErrorAction SilentlyContinue))
    Check "files are gone" (-not (Test-Path $app))
    Check "shortcuts are gone" (-not (Test-Path $shortcut) -and -not (Test-Path $desktop))
    Check "firewall rule is gone" (-not (FirewallRule))
    Check "simultaneous connections policy is back to what it was" ((Policy) -eq $before)
    Check "no longer starts with Windows" (-not (Get-ItemProperty $run).NetSplit)
}

Check "NetSplit isn't installed yet" (-not (Test-Path $app))
$before = Policy

Install
Check "files are in Program Files" ((Test-Path "$app\netsplit.exe") -and (Test-Path "$app\licenses\Third-party.txt"))
Check "Start menu shortcut" (Test-Path $shortcut)
Check "desktop shortcut opens the panel" ((New-Object -ComObject WScript.Shell).CreateShortcut($desktop).TargetPath -eq "$app\netsplit.exe")
Start-Process "$app\netsplit.exe" -ArgumentList '--start-with-windows' -Wait
Check "start with Windows" ((Get-ItemProperty $run).NetSplit -eq "`"$app\netsplit.exe`" --hidden")
Check "firewall rule" (FirewallRule)
Check "simultaneous connections allowed" ((Policy) -eq 0)

# Real traffic through the virtual adapter, on a few test addresses only.
& "$app\netsplit-service.exe" engine-test
Check "routing engine test" ($LASTEXITCODE -eq 0)

# Updating must replace files that are in use and keep the user's data.
$panel = Start-Process "$app\netsplit.exe" -ArgumentList '--hidden' -PassThru
$rules = "$env:ProgramData\NetSplit\rules.json"
Set-Content $rules '[{"exe":"test.exe","adapter_guid":"block"}]' -NoNewline
Install -options '/MERGETASKS=!desktopicon'
Check "update closed the old panel" ($panel.HasExited)
Check "update kept the rules" ((Get-Content $rules -Raw) -match 'test.exe')
Check "unticking the desktop shortcut removes it" (-not (Test-Path $desktop))
Install
Check "the next update remembers that" (-not (Test-Path $desktop))

Uninstall
Check "rules are kept unless the user says otherwise" (Test-Path $rules)

# The way real users update: from the release that is out now.
$old = Join-Path $env:TEMP 'NetSplit-released.exe'
Invoke-WebRequest 'https://github.com/kylehesi/NetSplit/releases/latest/download/NetSplit-Setup.exe' -OutFile $old
Install $old
Install
Check "updating the released version adds the desktop shortcut" (Test-Path $desktop)
Uninstall
Write-Host "`nInstall, update and uninstall all work."
