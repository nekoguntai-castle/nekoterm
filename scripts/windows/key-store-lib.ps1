# Writing the DPAPI key store blob safely; dot-sourced by store-release-key.ps1 and test-local-signing.ps1.

# Writes $Blob to $Store.
#  - The store folder: created here with inheritance removed and only the current user granted, or, when it exists, used as
#    it is (its ACL is NOT touched) if it is empty or holds only a store (the blob, .new, .bak). Any other non-empty folder is
#    refused, so a wrong -StorePath never changes the ACL of a folder with other content.
#  - An existing blob is replaced only with $Force. It is copied to <store>.bak first and kept until $Verify (a script block
#    taking the store path and returning $true when the blob reads back correctly) has passed; on any failure the old blob is
#    put back. A leftover <store>.new is removed. A leftover <store>.bak is not overwritten (it may be the only good copy).
function Install-KeyStoreBlob([string]$Store, [byte[]]$Blob, [scriptblock]$Verify, [bool]$Force = $false) {
    $dir = Split-Path -Parent $Store
    $leaf = Split-Path -Leaf $Store
    $new = "$Store.new"; $bak = "$Store.bak"
    if (Test-Path -LiteralPath $dir) {
        if (-not (Test-Path -LiteralPath $dir -PathType Container)) { throw "$dir is not a folder" }
        $foreign = @(Get-ChildItem -LiteralPath $dir -Force | Where-Object { $_.Name -notin @($leaf, "$leaf.new", "$leaf.bak") })
        if ($foreign.Count) { throw "$dir already exists and holds other files (for example $($foreign[0].Name)): it is not a key store. Use a folder that does not exist or is empty; nothing was changed." }
    } else {
        New-Item -ItemType Directory -Path $dir | Out-Null
        $sid = [System.Security.Principal.WindowsIdentity]::GetCurrent().User.Value
        & icacls.exe $dir /inheritance:r /grant:r "*${sid}:(OI)(CI)F" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "icacls failed on $dir" }
    }
    if (Test-Path -LiteralPath $bak) { throw "$bak is left from an earlier run and may be the only good copy of the key blob: check it, then move or delete it, and run this again." }
    if (Test-Path -LiteralPath $new) { Remove-Item -LiteralPath $new -Force }
    $had = Test-Path -LiteralPath $Store
    if ($had) {
        if (-not $Force) { throw "a key is already stored at $Store; add -Force to replace it" }
        Copy-Item -LiteralPath $Store -Destination $bak
    }
    try {
        [IO.File]::WriteAllBytes($new, $Blob)
        Move-Item -LiteralPath $new -Destination $Store -Force
        if (-not (& $Verify $Store)) { throw 'the stored blob does not decrypt to the key' }
    } catch {
        $msg = $_.Exception.Message
        Remove-Item -LiteralPath $new -Force -ErrorAction SilentlyContinue
        if ($had) { Move-Item -LiteralPath $bak -Destination $Store -Force; $msg += '; the previous stored key was restored' }
        else { Remove-Item -LiteralPath $Store -Force -ErrorAction SilentlyContinue; $msg += '; removed it' }
        throw $msg
    }
    if ($had) { Remove-Item -LiteralPath $bak -Force }
}
