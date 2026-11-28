# Shared by sign-release-assets.ps1 and verify-release-assets.ps1. Dot-source this file.
#   Get-ReleaseAssetNames <version> <arches> -> the file names a release has: exactly what release.ps1 writes
#                                               (zip, setup exe, portable exe per architecture; the .sha256 files are not published)
#   ConvertFrom-B64Line <line>               -> bytes of a minisign key or signature line
#   Get-KeyId <bytes> <offset>               -> 16 upper-case hex digits, the way minisign prints a key id

function Get-ReleaseAssetNames([string]$Version, [string[]]$Arches) {
    foreach ($a in $Arches) {
        "NekoTerm-$Version-windows-$a.zip"
        "NekoTerm-Setup-$Version-$a.exe"
        "NekoTerm-portable-$Version-$a.exe"
    }
}
function ConvertFrom-B64Line([string]$Line) { [Convert]::FromBase64String($Line.Trim()) }
function Get-KeyId([byte[]]$Bytes, [int]$Offset) {
    $id = $Bytes[$Offset..($Offset + 7)]   # stored little-endian
    [Array]::Reverse($id)
    ($id | ForEach-Object { $_.ToString('X2') }) -join ''
}
