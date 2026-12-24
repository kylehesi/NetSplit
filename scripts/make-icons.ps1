# Draws the app and tray icons (one line in, two lines out) into crates\ui\ui.
# Only needed when the icon design changes; the results are committed.

$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$out = Join-Path (Split-Path -Parent $PSScriptRoot) 'crates\ui\ui'

function New-Icon([int]$size, [string]$upper, [string]$lower, [bool]$tile) {
    $bmp = New-Object Drawing.Bitmap $size, $size
    $g = [Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.ScaleTransform($size / 32, $size / 32)
    if ($tile) {
        $path = New-Object Drawing.Drawing2D.GraphicsPath
        foreach ($c in (0, 0, 180), (20, 0, 270), (20, 20, 0), (0, 20, 90)) { $path.AddArc($c[0], $c[1], 12, 12, $c[2], 90) }
        $path.CloseFigure()
        $g.FillPath((New-Object Drawing.SolidBrush ([Drawing.ColorTranslator]::FromHtml('#262726'))), $path)
        $g.TranslateTransform(16, 16); $g.ScaleTransform(0.74, 0.74); $g.TranslateTransform(-16, -16)
    }
    foreach ($line in @($lower, 26), @($upper, 6)) {
        $pen = New-Object Drawing.Pen ([Drawing.ColorTranslator]::FromHtml($line[0])), 5
        $pen.StartCap = 'Round'; $pen.EndCap = 'Round'
        $p = New-Object Drawing.Drawing2D.GraphicsPath
        $p.AddLine(3, 16, 9, 16)
        $p.AddBezier(9, 16, 17, 16, 14, $line[1], 22, $line[1])
        $p.AddLine(22, $line[1], 29, $line[1])
        $g.DrawPath($pen, $p)
    }
    $g.Dispose()
    $bmp
}

(New-Icon 64 '#8fc1ff' '#ffb27a' $false).Save("$out\tray-on.png")
(New-Icon 64 '#9a9d9a' '#9a9d9a' $false).Save("$out\tray-off.png")
(New-Icon 64 '#8fc1ff' '#ffb27a' $true).Save("$out\app.png")

# .ico container with PNG images, readable by Windows Vista and later.
$images = foreach ($size in 16, 24, 32, 48, 64, 256) {
    $ms = New-Object IO.MemoryStream
    (New-Icon $size '#8fc1ff' '#ffb27a' $true).Save($ms, [Drawing.Imaging.ImageFormat]::Png)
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
