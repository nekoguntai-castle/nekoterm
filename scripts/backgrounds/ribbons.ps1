# Adds flowing line ribbons on top of a generated mesh backdrop (so Blur visibly frosts them).
param([string]$In, [string]$Out, [string]$Rgb = '255,255,255', [int]$Lines = 46, [double]$Phase = 0.0, [double]$Y0 = 0.55, [double]$Amp = 0.16)
Add-Type -AssemblyName System.Drawing
$img = [System.Drawing.Bitmap]::FromFile($In)
$g = [System.Drawing.Graphics]::FromImage($img); $g.SmoothingMode = 'AntiAlias'
$W = $img.Width; $H = $img.Height; $c = $Rgb -split ',' | ForEach-Object { [int]$_ }
for ($i = 0; $i -lt $Lines; $i++) {
  $t = $i / $Lines
  $alpha = [int](18 + 70 * [math]::Pow([math]::Sin([math]::PI * $t), 2))
  $pen = New-Object System.Drawing.Pen ([System.Drawing.Color]::FromArgb($alpha, $c[0], $c[1], $c[2])), (2.2 * $W / 2560)
  $pts = New-Object System.Collections.Generic.List[System.Drawing.PointF]
  for ($x = -40; $x -le $W + 40; $x += [int](16 * $W / 2560)) {
    $u = $x / $W
    $y = $H * ($Y0 + $Amp * [math]::Sin(2.2 * $u * [math]::PI + $Phase + $t * 1.4) + 0.10 * [math]::Sin(5.0 * $u + $t * 3.0 + $Phase) - 0.18 * $t + 0.08)
    $pts.Add((New-Object System.Drawing.PointF $x, $y))
  }
  $g.DrawCurve($pen, $pts.ToArray(), 0.5); $pen.Dispose()
}
$g.Dispose(); $img.Save($Out, [System.Drawing.Imaging.ImageFormat]::Png); $img.Dispose()
