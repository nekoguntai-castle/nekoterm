# Rebuilds assets/backgrounds/*.jpg from scratch: mesh gradient, line ribbons, JPEG, then the 320x180 previews in thumbs/ (embedded in the app).
# Run with Windows PowerShell 5.1:  powershell -ExecutionPolicy Bypass -File scripts\backgrounds\make.ps1
$here = $PSScriptRoot
$tmp = Join-Path $here 'out'
$dest = Join-Path $here '..\..\assets\backgrounds'
& "$here\genbg.ps1" -W 5120 -H 2880 -Out $tmp
$ribbons = @{ aurora = @('255,220,250', 0.4, 0.55); lagoon = @('200,255,240', 2.0, 0.5); ember = @('255,236,200', 4.0, 0.6); dawn = @('120,90,200', 1.0, 0.55) }
foreach ($n in $ribbons.Keys) {
  $r = $ribbons[$n]
  & "$here\ribbons.ps1" -In "$tmp\$n.png" -Out "$tmp\$n-ribbons.png" -Rgb $r[0] -Phase $r[1] -Y0 $r[2]
  & "$here\tojpg.ps1" -In "$tmp\$n-ribbons.png" -Out (Join-Path (Resolve-Path $dest) "$n.jpg") -Q 90
  $thumbs = Join-Path (Resolve-Path $dest) 'thumbs'
  New-Item -ItemType Directory -Force $thumbs | Out-Null
  & "$here\thumb.ps1" -In (Join-Path (Resolve-Path $dest) "$n.jpg") -Out (Join-Path $thumbs "$n.jpg")
}
# The other pictures are drawn by Gen.cs (patterns, scenery, abstract).
Add-Type -ReferencedAssemblies System.Drawing -Path (Join-Path $here 'Gen.cs')
$thumbs = Join-Path (Resolve-Path $dest) 'thumbs'
foreach ($n in 'sakura','sakura-branch','sakura-mist','sakura-hills','sakura-lake','sakura-moon','sakura-waves','dunes','contours','graphite','bokeh','lowpoly','flow','marble','prism','borealis') {
  [Gen]::Render($n, 5120, 2880, "$tmp\$n.png")
  & "$here\tojpg.ps1" -In "$tmp\$n.png" -Out (Join-Path (Resolve-Path $dest) "$n.jpg") -Q 90
  & "$here\thumb.ps1" -In (Join-Path (Resolve-Path $dest) "$n.jpg") -Out (Join-Path $thumbs "$n.jpg")
}
Remove-Item -Recurse -Force $tmp
