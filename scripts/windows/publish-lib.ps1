# Pure helpers of publish-github-release.ps1 (no network calls here); dot-sourced by it and by test-local-signing.ps1.
. (Join-Path $PSScriptRoot '..\ci\release-assets.ps1')

function Test-FinalVersion([string]$Version) { $Version -match '^[0-9]+\.[0-9]+\.[0-9]+$' }

# A final release needs the owner's go, which is given by -AllowFinal.
function Assert-VersionAllowed([string]$Version, [bool]$AllowFinal) {
    if ($Version -notmatch $ReleaseVersionPattern) { throw "version '$Version' is not X.Y.Z or X.Y.Z-rc.N" }
    if ((Test-FinalVersion $Version) -and -not $AllowFinal) { throw "$Version is a final version: a final release needs the owner's go. Add -AllowFinal once he has given it." }
}

# $Releases: the releases of the repository (objects with tag_name and draft). A published one for the tag stops us; a
# draft for the tag also does (resuming a half-uploaded draft is not done automatically: delete it on GitHub first).
function Assert-NoExistingRelease([object[]]$Releases, [string]$Tag, [string]$Where = 'GitHub') {
    foreach ($r in @($Releases)) {
        if ($r.tag_name -ceq $Tag) {
            if ($r.draft) { throw "a draft release for $Tag already exists. Check it on $Where and delete it, then run this again." }
            throw "a release for $Tag is already published. A published release is never replaced (clients may already have its files); release the next version."
        }
    }
}

function Assert-TagMatches([string]$Tag, [string]$LocalCommit, [string]$RemoteCommit, [string]$Where = 'GitHub') {
    if (-not $RemoteCommit) {
        if ($Where -eq 'GitHub') { throw "tag $Tag does not exist on GitHub yet (the Forgejo mirror has to copy it first)" }
        throw "tag $Tag does not exist on $Where yet (push it there first)"
    }
    if ($RemoteCommit -cne $LocalCommit) { throw "tag $Tag points at $RemoteCommit on $Where but at $LocalCommit locally" }
}

# An architecture list as given on the command line: `pwsh -File x.ps1 -MacOsArches arm64,x64` passes ONE string
# "arm64,x64", so commas are split here. Only arm64 and x64 are known; a repeat is refused.
function Split-ArchList([string[]]$List, [string]$What) {
    $out = @(foreach ($s in @($List)) { foreach ($p in ($s -split ',')) { $p.Trim() } }) | Where-Object { $_ }
    $out = @($out)
    foreach ($a in $out) { if ($a -cnotin @('arm64', 'x64')) { throw "${What}: unknown architecture '$a' (arm64 or x64)" } }
    if (@($out | Select-Object -Unique).Count -ne $out.Count) { throw "${What}: an architecture is given twice" }
    , $out
}

# The release notes text. Edit this template to change what every release says.
# Without -MacOsArches and -LinuxArches it is the Windows-only text.
function Get-ReleaseNotesText([string]$Version, [string]$PubKeyLine, [string[]]$Arches = @('arm64', 'x64'), [string[]]$MacOsArches = @(), [string[]]$LinuxArches = @(), [bool]$Backgrounds = $false) {
    $nl = "`n"
    $all = @(Get-ReleaseAssetNames $Version $Arches $MacOsArches $LinuxArches)
    if ($Backgrounds) { $all += @(Get-BackgroundAssetNames $Version) }
    $names = ($all | ForEach-Object { "- ``$_``" }) -join $nl
    $fence = '```'
    $unix = ($MacOsArches.Count + $LinuxArches.Count) -gt 0
    $oses = @('Windows') + @(if ($MacOsArches.Count) { 'macOS' }) + @(if ($LinuxArches.Count) { 'Linux' })
    $forOs = if ($oses.Count -eq 1) { $oses[0] } elseif ($oses.Count -eq 2) { $oses -join ' and ' } else { ($oses[0..($oses.Count - 2)] -join ', ') + ' and ' + $oses[-1] }
    $lines = @("NekoTerm $Version for $forOs.", '')
    # The README's hero screenshot, pinned to this release's tag so the picture matches the build.
    $lines += @("![NekoTerm](https://raw.githubusercontent.com/nekoguntai-castle/nekoterm/v$Version/docs/img/screenshot-hero.png)", '', 'More screenshots: https://github.com/nekoguntai-castle/nekoterm#screenshots', '')
    if (-not (Test-FinalVersion $Version)) { $lines += @('This is a release candidate: a test build, not for general use.', '') }
    if ($unix) {
        $label = @{ arm64 = 'ARM64'; x64 = 'x64' }
        $macLabel = @{ arm64 = 'Apple silicon'; x64 = 'Intel' }
        $files = @('Files: a zip, a setup installer and a single-file portable exe for Windows (' + (($Arches | ForEach-Object { $label[$_] }) -join ', ') + ')')
        if ($MacOsArches.Count) { $files += 'a `.dmg` for macOS (' + (($MacOsArches | ForEach-Object { $macLabel[$_] }) -join ', ') + ')' }
        if ($LinuxArches.Count) { $files += 'a `.tar.gz` for Linux (' + (($LinuxArches | ForEach-Object { $label[$_] }) -join ', ') + ')' }
        $lines += @((($files -join '; ') + '. Every file has a matching `.minisig` signature.'), '')
    } else {
        $lines += @('Files: a zip, a setup installer and a single-file portable exe, each for Windows ARM64 and for Windows x64. Every file has a matching `.minisig` signature.', '')
    }
    $lines += @(
        $names,
        '',
        'Check a download with minisign (https://jedisct1.github.io/minisign/); the public key id is EA8BA53E8E3CAB99:',
        '',
        $fence,
        "minisign -Vm <file> -P $PubKeyLine",
        $fence,
        '',
        "The printed trusted comment must read ``file:<file name> version:$Version``. The signature covers the file; there are no separate checksum files. The $(if ($unix) { 'Windows programs' } else { 'programs' }) are not Authenticode-signed, so SmartScreen may warn. NekoTerm's in-app update check verifies these signatures itself."
    )
    if ($Backgrounds) { $lines += @('', 'The `-background-<name>.jpg` files are optional pictures: NekoTerm downloads them from this release when you ask for them in Settings > Background. They are not part of the installers.') }
    if ($MacOsArches.Count) { $lines += @('', 'The macOS app is not notarized by Apple. The first time, macOS refuses to open it: allow it under System Settings > Privacy & Security > Open Anyway.') }
    if ($unix) {
        $untested = (@(if ($MacOsArches.Count) { 'macOS' }) + @(if ($LinuxArches.Count) { 'Linux' })) -join ' and '
        $lines += @('', "The $untested builds have not been tested on real hardware yet.")
    }
    ($lines -join $nl) + $nl
}

# make_latest for the GitHub API: never for a candidate; a final release goes by the usual rule (date and version order).
function Get-MakeLatest([bool]$IsRc) { if ($IsRc) { 'false' } else { 'legacy' } }

# True when an exception from Invoke-RestMethod / HttpClient is an HTTP 404.
function Test-HttpNotFound([Exception]$E) {
    $code = $null
    if ($E.PSObject.Properties['Response'] -and $E.Response -and $E.Response.PSObject.Properties['StatusCode']) { $code = [int]$E.Response.StatusCode }
    elseif ($E.PSObject.Properties['StatusCode'] -and $null -ne $E.StatusCode) { $code = [int]$E.StatusCode }
    $code -eq 404
}

# $Get: a script block taking a URL and returning the parsed JSON. The first 100 releases are listed (this also finds a draft,
# which the tag lookup does not return), and the tag is looked up by name too, so more than 100 releases cannot hide one.
function Assert-NoReleaseForTag([scriptblock]$Get, [string]$Api, [string]$Tag, [string]$Where = 'GitHub') {
    $found = Find-ReleaseForTag $Get $Api $Tag
    if ($found) { Assert-NoExistingRelease @($found) $Tag $Where }
}

# The release (published or draft) for the tag, or $null: the whole list, then a lookup of the tag by name.
function Find-ReleaseForTag([scriptblock]$Get, [string]$Api, [string]$Tag) {
    # Page through the list (50 a page, which is the usual server cap) until a page comes back empty; at most 40 pages.
    for ($page = 1; $page -le 40; $page++) {
        # Invoke-RestMethod returns a JSON array as one Object[]: unroll it, or the loop below sees a list, not releases.
        $items = @(& $Get "$Api/releases?per_page=50&page=$page" | ForEach-Object { $_ })
        if ($items.Count -eq 0) { break }
        foreach ($r in $items) { if ($r.tag_name -ceq $Tag) { return $r } }
    }
    try { $one = & $Get "$Api/releases/tags/$([uri]::EscapeDataString($Tag))" }
    catch { if (Test-HttpNotFound $_.Exception) { return $null }; throw }
    if ($one -and $one.tag_name -ceq $Tag) { return $one }
    $null
}

# The built files must come from the tagged commit: no uncommitted changes (untracked files under -ExcludePath, such as the
# output folder, do not count) and HEAD is exactly the commit of tag v<Version>. Returns that commit.
function Assert-BuildMatchesTag([string]$RepoRoot, [string]$Version, [string[]]$ExcludePath = @()) {
    $tag = "v$Version"
    $tagCommit = @(& git -C $RepoRoot rev-parse --verify --quiet "$tag^{commit}" 2>$null)[0]
    if ($LASTEXITCODE -ne 0 -or -not $tagCommit) { throw "tag $tag does not exist in this repository (git rev-parse $tag^{commit}); create the tag on the commit to release first" }
    $head = @(& git -C $RepoRoot rev-parse --verify HEAD 2>$null)[0]
    if ($LASTEXITCODE -ne 0 -or -not $head) { throw 'cannot read HEAD of this repository' }
    $spec = @('.') + @($ExcludePath | ForEach-Object { ':(exclude)' + ($_ -replace '\\', '/') })
    $dirty = @(& git -C $RepoRoot status --porcelain -- @spec 2>&1)
    if ($LASTEXITCODE -ne 0) { throw "git status failed: $($dirty -join ' ')" }
    if ($dirty.Count) { throw "the working tree has uncommitted changes ($($dirty.Count) entries, first: $($dirty[0])); a release is built from the tagged commit only" }
    if ($head -cne $tagCommit) { throw "HEAD $head is not the commit of tag $tag ($tagCommit); check out the tag before building" }
    $head
}

# The commit the files in -Dir were built at is recorded next to the folder (not inside it: the folder holds exactly the assets).
function Get-CommitRecordPath([string]$Dir) { $Dir.TrimEnd('\', '/') + '.commit.txt' }

function Assert-CommitRecord([string]$Dir, [string]$TagCommit) {
    $p = Get-CommitRecordPath $Dir
    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "no commit record at ${p}: it is written by release.ps1 -Sign next to the folder, and says which commit the files were built at. Without it nothing ties these files to the tag." }
    $c = (Get-Content -LiteralPath $p -Raw).Trim()
    if ($c -notmatch '^[0-9a-f]{40}$') { throw "the commit record $p does not hold a 40-digit commit hash" }
    if ($c -cne $TagCommit) { throw "the files in $Dir were built at $c but the tag points at $TagCommit; build again from the tagged commit" }
}

# ---------------------------------------------------------------- Forgejo mirror (publish-forgejo-release.ps1)

# API root, owner and repository of a git remote URL, with any credentials dropped. The result is always https on the same
# host name (an ssh remote maps to https on that name; an ssh port does not carry over). Handles
# https://[user[:pw]@]host[:port][/prefix]/owner/repo[.git], ssh://[user@]host[:port]/[prefix/]owner/repo[.git] and
# user@host:owner/repo[.git]. The host is lower-cased and must be a plain DNS name, IPv4 address or bracketed IPv6 literal (with an
# optional port); GitHub's own hosts (github.com, githubusercontent.com and their sub-domains) are refused, because this is the
# place the Forgejo token goes. $PinHost (the FORGEJO_URL variable or -ForgejoHost: a host or an https URL) must match the remote's
# host when given. The URL itself is never put in a message.
function Get-ForgejoRemote([string]$RemoteUrl, [string]$PinHost = '') {
    $u = $RemoteUrl.Trim()
    $hostPort = ''; $path = ''
    if ($u -match '^(?<s>[A-Za-z][A-Za-z0-9+.-]*)://(?<rest>.+)$') {
        $sch = $Matches.s.ToLowerInvariant(); $rest = $Matches.rest
        $slash = $rest.IndexOf('/')
        if ($slash -lt 0) { throw 'the git remote URL has no repository path' }
        $auth = $rest.Substring(0, $slash); $path = $rest.Substring($slash)
        $hostPort = $auth.Substring($auth.LastIndexOf('@') + 1)
        if ($sch -in @('ssh', 'git+ssh', 'ssh+git')) { $hostPort = $hostPort -replace ':[0-9]*$', '' }
        elseif ($sch -ne 'https') { throw "the git remote must be an https or ssh URL (not $sch): the token is only sent over https" }
    } elseif ($u -match '^(?:[^@/:]+@)?(?<h>[^/:@]+):(?<p>[^/].*)$') {
        $hostPort = $Matches.h; $path = '/' + $Matches.p
    } else { throw 'the git remote URL has a form this script does not know (https://<host>/owner/repo, ssh://<host>/owner/repo or git@<host>:owner/repo)' }
    $hostPort = $hostPort.ToLowerInvariant()
    if ($hostPort -notmatch '^([a-z0-9.-]+|\[[0-9a-f:]+\])(:[0-9]{1,5})?$') { throw 'the git remote URL has no usable host (letters, digits, dots and dashes, or an IPv6 literal, with an optional port)' }
    $hostOnly = $hostPort -replace ':[0-9]+$', ''
    foreach ($d in 'github.com', 'githubusercontent.com') {
        if ($hostOnly -eq $d -or $hostOnly.EndsWith(".$d")) { throw "the git remote points at GitHub ($d): the Forgejo mirror needs the remote of the Forgejo repository" }
    }
    if ($PinHost) {
        $pin = (($PinHost.Trim().ToLowerInvariant() -replace '^https://', '') -replace '/.*$', '')
        if ($pin -ne $hostPort) { throw 'the git remote host does not match the pinned Forgejo host (FORGEJO_URL or -ForgejoHost)' }
    }
    $segs = @($path.Trim('/') -split '/' | Where-Object { $_ })
    if ($segs.Count -lt 2) { throw 'the git remote URL does not name an owner and a repository' }
    $repo = $segs[-1] -replace '\.git$', ''
    $owner = $segs[-2]
    if (-not $repo -or -not $owner) { throw 'the git remote URL does not name an owner and a repository' }
    $prefix = if ($segs.Count -gt 2) { '/' + (($segs[0..($segs.Count - 3)]) -join '/') } else { '' }
    $base = "https://$hostPort$prefix"
    [pscustomobject]@{ Base = $base; Owner = $owner; Repo = $repo; Api = "$base/api/v1/repos/$owner/$repo" }
}

# The value of an environment variable: this process first, then the User scope (the way the GitHub token is stored).
function Get-EnvSecret([string]$Name) {
    $v = [Environment]::GetEnvironmentVariable($Name)
    if (-not $v) { $v = [Environment]::GetEnvironmentVariable($Name, 'User') }
    $v
}

# Get-ForgejoRemote for the URL of a git remote of the repository ($RemoteUrl, when given, is used instead: tests). The pin
# defaults to the FORGEJO_URL environment variable.
function Get-ForgejoRemoteFromGit([string]$RepoRoot, [string]$Remote, [string]$RemoteUrl = '', [string]$PinHost = '') {
    if (-not $RemoteUrl) {
        $RemoteUrl = @(& git -C $RepoRoot remote get-url $Remote 2>$null)[0]
        if ($LASTEXITCODE -ne 0 -or -not $RemoteUrl) { throw "cannot read the git remote '$Remote' (git remote get-url $Remote)" }
    }
    if (-not $PinHost) { $PinHost = Get-EnvSecret 'FORGEJO_URL' }
    Get-ForgejoRemote $RemoteUrl $PinHost
}

# $Text with every given secret replaced by ***, and with ANSI sequences and control characters removed (the text may come from a
# server): nothing printed through this can move the cursor, recolour the terminal or fake a line.
function Hide-Secret([string]$Text, [string[]]$Secrets) {
    foreach ($s in @($Secrets)) { if ($s -and $s.Length -ge 4) { $Text = $Text.Replace($s, '***') } }
    $Text = $Text -replace '\x1b\[[0-9;?]*[ -/]*[@-~]', ''
    $Text = $Text -replace '[\r\n\t]+', ' '
    $Text -replace '[\x00-\x1f\x7f-\x9f]', ''
}

function Get-FileSha256([string]$Path) { (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant() }

# Where to download a Forgejo asset: the path of the address the server gives, on this script's own base (the server's ROOT_URL may
# differ from the remote in case or port). The token is never sent anywhere else.
function Get-RebasedUrl([string]$Base, [string]$AssetUrl) {
    $a = $null
    if (-not [uri]::TryCreate($AssetUrl, [UriKind]::Absolute, [ref]$a) -or $a.Scheme -notin @('http', 'https')) { throw 'Forgejo gave an asset address that is not a web address' }
    $b = [uri]$Base
    $pq = $a.PathAndQuery
    $bp = $b.AbsolutePath.TrimEnd('/')
    if ($bp -and $pq.StartsWith($bp + '/', [StringComparison]::Ordinal)) { return $b.GetLeftPart([UriPartial]::Authority) + $pq }
    $Base.TrimEnd('/') + $pq
}

# The commit of tag $Tag on Forgejo, or $null when there is no such tag.
function Get-ForgejoTagCommit([scriptblock]$Http, [string]$Api, [string]$Tag) {
    try { (& $Http -Method GET -Url "$Api/tags/$([uri]::EscapeDataString($Tag))").commit.sha }
    catch { if (Test-HttpNotFound $_.Exception) { $null } else { throw } }
}

# Before GitHub is touched: the tag is on Forgejo at the expected commit.
function Assert-ForgejoPreflight([object]$Fj, [scriptblock]$Http, [string]$Tag, [string]$ExpectedCommit) {
    Assert-TagMatches $Tag $ExpectedCommit (Get-ForgejoTagCommit $Http $Fj.Api $Tag) 'Forgejo'
}

# Run the mirror script after a successful GitHub publish. Returns $true when it succeeded; on any failure (exit code or exception)
# prints that only the mirror failed and returns $false. Never throws.
function Invoke-ForgejoMirror([string]$Script, [hashtable]$Params, [string[]]$Secrets = @()) {
    $global:LASTEXITCODE = 0
    $ok = $false
    try { $null = & $Script @Params; $ok = ($LASTEXITCODE -eq 0) }
    catch { Write-Host "FAILED: $(Hide-Secret $_.Exception.Message $Secrets)" -ForegroundColor Red }
    if (-not $ok) { Write-Host 'The GitHub release is published and unchanged; only the Forgejo mirror failed. Fix the cause and run publish-forgejo-release.ps1 (-FromGitHub backfills it).' -ForegroundColor Yellow }
    $ok
}

# The real HTTP function of publish-forgejo-release.ps1: a script block (Method, Url, Body, InFile, OutFile, Accept) that
# returns the parsed JSON. The first request must go to the Forgejo host (https) or api.github.com; redirects are followed by hand
# (a download only, at most 5 hops, https only), and a header with a token is added per request, only when that request's host is
# the Forgejo host (Forgejo token) or api.github.com (GitHub token, when given). No token goes anywhere else, never in a URL or on
# a command line. HTTP errors surface as an HttpRequestException with the status code (Test-HttpNotFound reads it). Tests pass
# their own function instead.
function New-HttpInvoker([string]$ForgejoBase, [string]$ForgejoToken, [string]$GitHubToken = '', [switch]$AllowLoopbackHttp) {
    {
        param([string]$Method, [string]$Url, $Body = $null, [string]$InFile = '', [string]$OutFile = '', [string]$Accept = 'application/json')
        $ErrorActionPreference = 'Stop'
        Set-StrictMode -Version 2.0
        $fjAuthority = ([uri]$ForgejoBase).Authority
        $first = [uri]$Url
        $okScheme = { param([uri]$u) $u.Scheme -eq 'https' -or ($AllowLoopbackHttp -and $u.Scheme -eq 'http' -and $u.Host -eq '127.0.0.1') }
        if (-not (& $okScheme $first) -or -not ($first.Authority -ieq $fjAuthority -or $first.Host -ieq 'api.github.com')) { throw 'refusing a request to an unexpected host' }
        $cur = $Url
        for ($hop = 0; $hop -le 5; $hop++) {
            $x = [uri]$cur
            $h = @{ Accept = $Accept; 'User-Agent' = 'nekoterm-release-script' }
            if ($x.Authority -ieq $fjAuthority) { $h.Authorization = "token $ForgejoToken" }
            elseif ($x.Host -ieq 'api.github.com') {
                $h['X-GitHub-Api-Version'] = '2022-11-28'
                if ($GitHubToken) { $h.Authorization = "Bearer $GitHubToken" }
            }
            if ($OutFile -and $Method -eq 'GET') {
                # A download goes through HttpClient, which hands back the 3xx answer and its Location without following it.
                # Invoke-RestMethod / Invoke-WebRequest with -MaximumRedirection 0 and -OutFile fail on the 302 itself (an
                # InvalidOperationException, "Operation is not valid due to the current state of the object").
                $hc = [System.Net.Http.HttpClient]::new([System.Net.Http.HttpClientHandler]@{ AllowAutoRedirect = $false })
                try {
                    $hc.Timeout = [TimeSpan]::FromSeconds(1800)
                    $rq = [System.Net.Http.HttpRequestMessage]::new([System.Net.Http.HttpMethod]::Get, $cur)
                    foreach ($k in $h.Keys) { [void]$rq.Headers.TryAddWithoutValidation($k, [string]$h[$k]) }
                    $rs = $hc.SendAsync($rq, [System.Net.Http.HttpCompletionOption]::ResponseHeadersRead).GetAwaiter().GetResult()
                    try {
                        $code = [int]$rs.StatusCode
                        if ($code -in 301, 302, 303, 307, 308) {
                            $loc = if ($rs.Headers.Location) { $rs.Headers.Location.OriginalString } else { $null }
                            if (-not $loc) { throw 'a redirect without a Location' }
                            $next = [uri]::new([uri]$cur, $loc)
                            if (-not (& $okScheme $next)) { throw 'refusing a redirect to a non-https address' }
                            $cur = $next.AbsoluteUri
                            continue
                        }
                        if ($code -ge 400) { throw [System.Net.Http.HttpRequestException]::new("HTTP $code", $null, [System.Net.HttpStatusCode]$code) }
                        $fs = [System.IO.File]::Create($OutFile)
                        try { $rs.Content.CopyToAsync($fs).GetAwaiter().GetResult() } finally { $fs.Dispose() }
                        return $null
                    } finally { $rs.Dispose() }
                } finally { $hc.Dispose() }
            }
            $p = @{ Method = $(if ($hop -eq 0) { $Method } else { 'GET' }); Uri = $cur; Headers = $h; TimeoutSec = 1800; MaximumRedirection = 0; SkipHttpErrorCheck = $true; StatusCodeVariable = 'fjStatus'; ResponseHeadersVariable = 'fjHeaders' }
            if ($hop -eq 0) {
                if ($null -ne $Body) { $p.Body = ($Body | ConvertTo-Json -Depth 5); $p.ContentType = 'application/json' }
                if ($InFile) { $p.Form = @{ attachment = (Get-Item -LiteralPath $InFile) } }
            }
            Remove-Variable -Name fjStatus, fjHeaders -Scope Local -ErrorAction Ignore
            $res = Invoke-RestMethod @p
            $statusVar = Get-Variable -Name fjStatus -Scope Local -ErrorAction Ignore
            $code = if ($statusVar) { [int]$statusVar.Value } else { 0 }
            if ($code -in 301, 302, 303, 307, 308) {
                throw "unexpected redirect (HTTP $code) from the server"
            }
            if ($code -ge 400) { throw [System.Net.Http.HttpRequestException]::new("HTTP $code", $null, [System.Net.HttpStatusCode]$code) }
            return $res
        }
        throw 'too many redirects'
    }.GetNewClosure()
}
