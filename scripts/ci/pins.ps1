# Shared helpers for the pinned downloads of the Windows release workflow. Dot-source this file.
#   Read-Pin <file>                  -> object with Version, Url, Sha256 (format: see scripts/ci/minisign.sha256)
#   Save-Verified <pin> <path>       -> downloads the pin's url (3 tries); fails unless its SHA-256 matches (file deleted on mismatch)

function Read-Pin([string]$File) {
    $url = $null; $ver = $null; $sha = $null
    foreach ($line in Get-Content -LiteralPath $File) {
        $t = $line.Trim()
        if (-not $t -or $t.StartsWith('#')) { continue }
        if ($t -match '^version\s+(\S+)$') { $ver = $Matches[1] }
        elseif ($t -match '^url\s+(https://\S+)$') { $url = $Matches[1] }
        elseif ($t -match '^[0-9a-f]{64}$') { if (-not $sha) { $sha = $t } }
        else { throw "$File : unrecognised line '$t'" }
    }
    if (-not $ver -or -not $url) { throw "$File : needs a 'version' line and an 'https://' 'url' line" }
    [pscustomobject]@{ Version = $ver; Url = $url; Sha256 = $sha; File = $File }
}

function Save-Verified([pscustomobject]$Pin, [string]$Path) {
    $ProgressPreference = 'SilentlyContinue'
    Invoke-WebRequest -Uri $Pin.Url -OutFile $Path -MaximumRetryCount 3 -RetryIntervalSec 5
    $got = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
    if (-not $Pin.Sha256) {
        Remove-Item -LiteralPath $Path -Force
        throw "no checksum recorded in $($Pin.File). Computed for $($Pin.Url):`n  $got`nReview what you are accepting, then put exactly that line at the end of the file."
    }
    if ($got -ne $Pin.Sha256) {
        Remove-Item -LiteralPath $Path -Force
        throw "SHA-256 mismatch for $($Pin.Url)`n  pinned   $($Pin.Sha256)`n  computed $got"
    }
    Write-Host "ok  sha256 $got  $($Pin.Url)"
}
