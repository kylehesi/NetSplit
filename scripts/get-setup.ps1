# Puts the setup of the newest release into the project folder, replacing an older one.
# Run it after every release. The file isn't committed; GitHub Releases has all versions.

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$file = Join-Path (Split-Path -Parent $PSScriptRoot) 'NetSplit-Setup.exe'
$release = Invoke-RestMethod 'https://api.github.com/repos/kylehesi/NetSplit/releases/latest'
$asset = $release.assets | Where-Object name -eq 'NetSplit-Setup.exe'
$expected = $asset.digest -replace '^sha256:'

function Hash($path) { (Get-FileHash $path -Algorithm SHA256).Hash }
if ((Test-Path $file) -and (Hash $file) -eq $expected) {
    Write-Host "NetSplit-Setup.exe is already $($release.tag_name)"
    return
}
$new = "$file.new"
Invoke-WebRequest $asset.browser_download_url -OutFile $new -UseBasicParsing
if ((Hash $new) -ne $expected) {
    Remove-Item $new
    throw 'The download is damaged. Try again.'
}
Move-Item $new $file -Force
Write-Host "NetSplit-Setup.exe is now $($release.tag_name)"
