<#
.SYNOPSIS
  Fail early and clearly when the runner image lacks something the release build needs, and log the versions.
.DESCRIPTION
  Checks Visual Studio 2022+ with the MSVC tools for each target (x64: ...VC.Tools.x86.x64, arm64: ...VC.Tools.ARM64),
  clang-cl (PATH, or the Visual Studio LLVM folder), the Windows SDK fxc.exe, rustup and cargo. Nothing is installed.
  release.ps1 repeats these checks; this step exists so a changed runner image shows up as one readable list.
.PARAMETER Arch  arm64, x64 or all.
#>
#requires -Version 7
[CmdletBinding()]
param([ValidateSet('arm64', 'x64', 'all')][string]$Arch = 'all')
$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
$arches = if ($Arch -eq 'all') { @('arm64', 'x64') } else { @($Arch) }
$component = @{ arm64 = 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'; x64 = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64' }
$missing = [System.Collections.Generic.List[string]]::new()
$pf86 = ${env:ProgramFiles(x86)}

$vswhere = Join-Path $pf86 'Microsoft Visual Studio\Installer\vswhere.exe'
$vsRoots = @()
if (-not (Test-Path -LiteralPath $vswhere)) { $missing.Add('vswhere.exe (Visual Studio Installer) not found') }
else {
    foreach ($a in $arches) {
        $p = & $vswhere -latest -products '*' -requires $component[$a] -property installationPath | Select-Object -First 1
        if ($p) { $vsRoots += $p; Write-Host "ok  MSVC tools for $a in $p" }
        else { $missing.Add("Visual Studio component $($component[$a]) (MSVC tools for $a)") }
    }
    $ver = & $vswhere -latest -products '*' -property catalog_productDisplayVersion | Select-Object -First 1
    Write-Host "    Visual Studio $ver"
}

$clang = Get-Command clang-cl.exe -ErrorAction SilentlyContinue
if ($clang) { $clangPath = $clang.Source }
else {
    $clangPath = $null
    foreach ($r in $vsRoots) { foreach ($s in 'ARM64', 'x64') { $c = Join-Path $r "VC\Tools\Llvm\$s\bin\clang-cl.exe"; if (-not $clangPath -and (Test-Path -LiteralPath $c)) { $clangPath = $c } } }
}
if ($clangPath) { Write-Host "ok  clang-cl $clangPath"; & $clangPath --version | Select-Object -First 1 | ForEach-Object { Write-Host "    $_" } }
else { $missing.Add('clang-cl (on PATH, or Visual Studio component "C++ Clang tools for Windows")') }

$fxc = $null
$kits = Join-Path $pf86 'Windows Kits\10\bin'
if (Test-Path -LiteralPath $kits) {
    $fxc = Get-ChildItem -LiteralPath $kits -Directory | Where-Object { $_.Name -match '^\d+(\.\d+){3}$' } | Sort-Object { [version]$_.Name } -Descending |
        ForEach-Object { foreach ($h in 'arm64', 'x64') { $f = Join-Path $_.FullName "$h\fxc.exe"; if (Test-Path -LiteralPath $f) { $f } } } | Select-Object -First 1
}
if ($fxc) { Write-Host "ok  fxc.exe $fxc" } else { $missing.Add('fxc.exe from the Windows SDK (Windows Kits\10\bin\<version>\<arch>\fxc.exe)') }

# rustup 1.28+ installs the toolchain of rust-toolchain.toml the first time `rustup --version` or a proxy (rustc,
# cargo) runs, and two such installs at once break each other (the v0.2.0-rc.5 run: a failed rustfmt download on arm64,
# a cargo.exe conflict and a rustup panic on x64). This step only looks; the next step installs the toolchain itself.
$env:RUSTUP_AUTO_INSTALL = '0'
foreach ($tool in 'rustup', 'git') {
    if (Get-Command "$tool.exe" -ErrorAction SilentlyContinue) { Write-Host ("ok  " + (& "$tool.exe" --version 2>$null | Select-Object -First 1)) } else { $missing.Add("$tool.exe on PATH") }
}
# cargo is a rustup proxy that needs the toolchain to run, so only its presence is checked here.
$cargo = Get-Command cargo.exe -ErrorAction SilentlyContinue
if ($cargo) { Write-Host "ok  cargo $($cargo.Source)" } else { $missing.Add('cargo.exe on PATH') }

if ($missing.Count) {
    Write-Host '::error::The runner image is missing build prerequisites. See the list above and the job log.'
    foreach ($m in $missing) { Write-Host "MISSING: $m" }
    exit 2
}
Write-Host 'Build tools present.'
exit 0
