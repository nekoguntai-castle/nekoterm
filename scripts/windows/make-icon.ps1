<#
.SYNOPSIS
  Generates the NekoTerm logo icon ("Cursor Cat") (crates/nekoterm/windows/icon/nekoterm.ico).
.DESCRIPTION
  Draws the shapes of nekoterm.svg (64-unit grid) natively at each size with
  System.Drawing (anti-aliased), no downloads. Sizes 16-48 are stored as 32-bit BMP/DIB
  entries (widest compatibility), 64 and 256 as PNG. Not final artwork: replace the .ico
  with real artwork when there is some; build.rs embeds whatever .ico is there.
  Windows PowerShell 5.1 or PowerShell 7 on Windows. The PNG-compressed bytes (64 and 256 px) can differ between hosts and PowerShell/.NET versions, so the committed .ico is the reference; regenerating it is not expected to be byte-identical.
.PARAMETER Out
  Output .ico path (default: the committed one).
.PARAMETER PreviewDir
  If given, also writes each size as a PNG there for viewing.
#>
param(
    [string]$Out = (Join-Path $PSScriptRoot '..\..\crates\nekoterm\windows\icon\nekoterm.ico'),
    [string]$PreviewDir
)
$ErrorActionPreference = 'Stop'
Add-Type -AssemblyName System.Drawing
$sizes = 16, 20, 24, 32, 40, 48, 64, 256
$dark1 = [System.Drawing.ColorTranslator]::FromHtml('#2a2540')
$dark2 = [System.Drawing.ColorTranslator]::FromHtml('#15131d')
$mintColor = [System.Drawing.ColorTranslator]::FromHtml('#7ee8c4')

function P($x, $y) { New-Object System.Drawing.PointF([single]$x, [single]$y) }

# Hand-hinted 16 px variant (nekoterm-16.svg): everything on pixel boundaries, only the tile
# corners anti-aliased.
function New-Icon16Bitmap {
    $bmp = New-Object System.Drawing.Bitmap(16, 16, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.Clear([System.Drawing.Color]::Transparent)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $d = 7   # rx = 3.5
    $tile = New-Object System.Drawing.Drawing2D.GraphicsPath
    $tile.AddArc(0, 0, $d, $d, 180, 90); $tile.AddArc(16 - $d, 0, $d, $d, 270, 90)
    $tile.AddArc(16 - $d, 16 - $d, $d, $d, 0, 90); $tile.AddArc(0, 16 - $d, $d, $d, 90, 90)
    $tile.CloseFigure()
    $g.FillPath((New-Object System.Drawing.SolidBrush([System.Drawing.ColorTranslator]::FromHtml('#1f1b2c'))), $tile)
    $g.SmoothingMode = 'None'
    $g.PixelOffsetMode = 'Half'
    $cat = [System.Drawing.PointF[]]@((P 4 13), (P 4 3), (P 5 3), (P 5 4), (P 6 4), (P 6 5), (P 10 5), (P 10 4), (P 11 4), (P 11 3), (P 12 3), (P 12 13))
    $g.FillPolygon((New-Object System.Drawing.SolidBrush($mintColor)), $cat)
    $eye = New-Object System.Drawing.SolidBrush($dark2)
    $g.FillRectangle($eye, 5, 7, 2, 2)
    $g.FillRectangle($eye, 9, 7, 2, 2)
    $g.Dispose()
    return $bmp
}
function New-IconBitmap([int]$size) {
    $bmp = New-Object System.Drawing.Bitmap($size, $size, [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $g = [System.Drawing.Graphics]::FromImage($bmp)
    $g.SmoothingMode = 'AntiAlias'
    $g.PixelOffsetMode = 'HighQuality'
    $g.Clear([System.Drawing.Color]::Transparent)
    $k = $size / 64.0   # the SVG's 64-unit grid -> pixels
    $g.ScaleTransform($k, $k)

    # Tile: rounded rect (2,2,60,60) r=14, vertical gradient #2a2540 -> #15131d.
    $d = 28
    $tile = New-Object System.Drawing.Drawing2D.GraphicsPath
    $tile.AddArc(2, 2, $d, $d, 180, 90); $tile.AddArc(62 - $d, 2, $d, $d, 270, 90)
    $tile.AddArc(62 - $d, 62 - $d, $d, $d, 0, 90); $tile.AddArc(2, 62 - $d, $d, $d, 90, 90)
    $tile.CloseFigure()
    $grad = New-Object System.Drawing.Drawing2D.LinearGradientBrush((P 0 2), (P 0 62), $dark1, $dark2)
    $g.FillPath($grad, $tile)

    # Cursor block with ears: M19 50V13l10 9h6l10-9v37z, fill + 3-unit round-join stroke.
    $cat = [System.Drawing.PointF[]]@((P 19 50), (P 19 13), (P 29 22), (P 35 22), (P 45 13), (P 45 50))
    $mint = New-Object System.Drawing.SolidBrush($mintColor)
    $pen = New-Object System.Drawing.Pen($mintColor, 3)
    $pen.LineJoin = 'Round'
    $g.FillPolygon($mint, $cat)
    $g.DrawPolygon($pen, $cat)

    # Eyes: circles (26.5,34) and (37.5,34), r=3.4. Hinting only for tiny sizes: radius at least
    # 0.75 px and centres on pixel centres so the eyes stay two crisp dots.
    $r = 3.4
    $eyes = @(26.5, 37.5)
    if ($size -le 24) {
        $r = [math]::Max($r, 0.75 / $k)
        $eyes = $eyes | ForEach-Object { ([math]::Round($_ * $k - 0.5) + 0.5) / $k }
    }
    $eyeY = 34
    if ($size -le 24) { $eyeY = ([math]::Round(34 * $k - 0.5) + 0.5) / $k }
    $eyeBrush = New-Object System.Drawing.SolidBrush($dark2)
    foreach ($x in $eyes) { $g.FillEllipse($eyeBrush, [single]($x - $r), [single]($eyeY - $r), [single](2 * $r), [single](2 * $r)) }
    $g.Dispose()
    return $bmp
}
function Get-PngBytes($bmp) {
    $ms = New-Object System.IO.MemoryStream
    $bmp.Save($ms, [System.Drawing.Imaging.ImageFormat]::Png)
    return , $ms.ToArray()
}

# 32-bit DIB for an ICO entry: BITMAPINFOHEADER (height doubled), BGRA rows bottom-up, 1-bpp AND mask.
function Get-DibBytes($bmp) {
    $w = $bmp.Width; $h = $bmp.Height
    $rect = New-Object System.Drawing.Rectangle(0, 0, $w, $h)
    $data = $bmp.LockBits($rect, 'ReadOnly', [System.Drawing.Imaging.PixelFormat]::Format32bppArgb)
    $px = New-Object byte[] ($w * $h * 4)
    [System.Runtime.InteropServices.Marshal]::Copy($data.Scan0, $px, 0, $px.Length)
    $bmp.UnlockBits($data)
    $maskStride = [int]([math]::Ceiling($w / 32.0) * 4)
    $ms = New-Object System.IO.MemoryStream
    $bw = New-Object System.IO.BinaryWriter($ms)
    $bw.Write([uint32]40); $bw.Write([int32]$w); $bw.Write([int32]($h * 2))
    $bw.Write([uint16]1); $bw.Write([uint16]32); $bw.Write([uint32]0)
    $bw.Write([uint32]($w * $h * 4 + $maskStride * $h)); $bw.Write([int32]0); $bw.Write([int32]0)
    $bw.Write([uint32]0); $bw.Write([uint32]0)
    for ($y = $h - 1; $y -ge 0; $y--) { $bw.Write($px, $y * $w * 4, $w * 4) }
    $bw.Write((New-Object byte[] ($maskStride * $h)))   # AND mask all zero: alpha channel rules
    $bw.Flush()
    return , $ms.ToArray()
}

$images = @()
foreach ($s in $sizes) {
    $bmp = if ($s -eq 16) { New-Icon16Bitmap } else { New-IconBitmap $s }
    if ($PreviewDir) {
        New-Item -ItemType Directory -Force $PreviewDir | Out-Null
        $bmp.Save((Join-Path $PreviewDir "icon-$s.png"), [System.Drawing.Imaging.ImageFormat]::Png)
    }
    $bytes = if ($s -ge 64) { Get-PngBytes $bmp } else { Get-DibBytes $bmp }
    $images += [pscustomobject]@{ Size = $s; Bytes = $bytes }
    $bmp.Dispose()
}

$ms = New-Object System.IO.MemoryStream
$bw = New-Object System.IO.BinaryWriter($ms)
$bw.Write([uint16]0); $bw.Write([uint16]1); $bw.Write([uint16]$images.Count)
$offset = 6 + 16 * $images.Count
foreach ($i in $images) {
    $d = if ($i.Size -ge 256) { 0 } else { $i.Size }
    $bw.Write([byte]$d); $bw.Write([byte]$d); $bw.Write([byte]0); $bw.Write([byte]0)
    $bw.Write([uint16]1); $bw.Write([uint16]32)
    $bw.Write([uint32]$i.Bytes.Length); $bw.Write([uint32]$offset)
    $offset += $i.Bytes.Length
}
foreach ($i in $images) { $bw.Write($i.Bytes) }
$bw.Flush()
$outPath = [System.IO.Path]::GetFullPath($Out)
New-Item -ItemType Directory -Force (Split-Path $outPath) | Out-Null
[System.IO.File]::WriteAllBytes($outPath, $ms.ToArray())
Write-Host "wrote $outPath ($($ms.Length) bytes, $($images.Count) images)"

