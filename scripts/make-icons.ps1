# Draws the logo (assets\logo.svg: half an Ethernet plug, half a Wi-Fi symbol) into the
# app and tray icons in crates\ui\ui. Only needed when the logo changes; the results are
# committed.

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$root = Split-Path -Parent $PSScriptRoot
$out = Join-Path $root 'crates\ui\ui'

function New-Icon([int]$size, [string]$plug, [string]$waves) {
    $bmp = New-Object Drawing.Bitmap $size, $size
    $g = [Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    # The logo spans 24..254 x 50..216; fill the square with it, centered.
    $scale = $size / 236
    $g.ScaleTransform($scale, $scale)
    $g.TranslateTransform(-21, -15)

    $p = New-Object Drawing.Drawing2D.GraphicsPath
    $p.AddArc(24, 50, 24, 24, 180, 90)
    $p.AddLines([Drawing.PointF[]]@('120,50', '120,216', '92,216', '92,194', '64,194', '64,168' | ForEach-Object {
        $x, $y = $_ -split ','; New-Object Drawing.PointF ([float]$x), ([float]$y) }))
    $p.AddArc(24, 144, 24, 24, 90, 90)
    $p.CloseFigure()
    foreach ($x in 44, 72, 100) { $p.AddRectangle((New-Object Drawing.Rectangle $x, 70, 14, 40)) }
    $g.FillPath((New-Object Drawing.SolidBrush ([Drawing.ColorTranslator]::FromHtml($plug))), $p)

    $brush = New-Object Drawing.SolidBrush ([Drawing.ColorTranslator]::FromHtml($waves))
    foreach ($ring in @(0, 42), @(64, 104), @(126, 166)) {
        $inner, $outer = $ring
        $w = New-Object Drawing.Drawing2D.GraphicsPath
        $w.AddArc(136 - $outer, 216 - $outer, 2 * $outer, 2 * $outer, -90, 45)
        if ($inner) { $w.AddArc(136 - $inner, 216 - $inner, 2 * $inner, 2 * $inner, -45, -45) }
        else { $w.AddLine(136, 216, 136, 216) }
        $w.CloseFigure()
        $g.FillPath($brush, $w)
    }
    $g.Dispose()
    $bmp
}

$blue, $orange = '#2a7bf5', '#ff7a1a'
(New-Icon 64 $blue $orange).Save("$out\tray-on.png")
(New-Icon 64 '#8b8e8b' '#a9aca9').Save("$out\tray-off.png")
(New-Icon 64 $blue $orange).Save("$out\app.png")
(New-Icon 220 $blue $orange).Save("$root\installer\logo.png")

# .ico container with PNG images, readable by Windows Vista and later.
$images = foreach ($size in 16, 20, 24, 32, 40, 48, 64, 256) {
    $ms = New-Object IO.MemoryStream
    (New-Icon $size $blue $orange).Save($ms, [Drawing.Imaging.ImageFormat]::Png)
    , @($size, $ms.ToArray())
}
$w = New-Object IO.BinaryWriter ([IO.File]::Create("$out\app.ico"))
$w.Write([uint16]0); $w.Write([uint16]1); $w.Write([uint16]$images.Count)
$offset = 6 + 16 * $images.Count
foreach ($i in $images) {
    $w.Write([byte]($i[0] % 256)); $w.Write([byte]($i[0] % 256)); $w.Write([uint16]0)
    $w.Write([uint16]1); $w.Write([uint16]32)
    $w.Write([uint32]$i[1].Length); $w.Write([uint32]$offset)
    $offset += $i[1].Length
}
foreach ($i in $images) { $w.Write([byte[]]$i[1]) }
$w.Close()
