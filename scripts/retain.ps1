#Requires -Version 7.4
<#
.SYNOPSIS
Picks the GitHub releases to delete and, without -DryRun, deletes them.

.DESCRIPTION
Reads the output of `gh release list --limit 200 --json tagName,isPrerelease,isDraft`.
Tags are v<major>.<minor>.<patch>[-<pre-release>] in ASCII (a capital V, a build
suffix or anything else is never touched) and are ordered as semantic versions
by PowerShell's [semver], never by text or date. The newest -Keep stable
releases stay and the older ones are deleted. A pre-release is deleted when it is
older than the newest stable release. Drafts and tags of any other form are never
touched. With fewer than -Keep stable releases nothing is deleted. The tag in
-Current (the release being made) is never deleted: it is dropped from the
list with a warning on stderr. The tags to delete are written one per line.
Malformed JSON or -Keep below 1 stops with exit code 2.
#>
[CmdletBinding()]
param(
    [int]$Keep = 5,
    [Parameter(Mandatory)][string]$ReleasesJson,
    [switch]$DryRun,
    [string]$Current = ''
)

$ErrorActionPreference = 'Stop'

function Stop-Refused([string]$Message) {
    [Console]::Error.WriteLine("retain: $Message")
    exit 2
}

if ($Keep -lt 1) { Stop-Refused "-Keep must be at least 1 (got $Keep)" }

try {
    $releases = Get-Content -LiteralPath $ReleasesJson -Raw | ConvertFrom-Json -NoEnumerate
} catch {
    Stop-Refused "cannot read $ReleasesJson as JSON: $($_.Exception.Message)"
}
if ($releases -isnot [array]) { Stop-Refused 'the JSON must be an array of releases' }

$stable = [System.Collections.Generic.List[object]]::new()
$pre = [System.Collections.Generic.List[object]]::new()
foreach ($r in $releases) {
    if ($r -isnot [pscustomobject] -or $r.tagName -isnot [string] -or $r.isDraft -isnot [bool] -or $r.isPrerelease -isnot [bool]) {
        Stop-Refused 'every release needs a string tagName and boolean isDraft and isPrerelease'
    }
    if ($r.isDraft) { continue }
    # Case-sensitive and ASCII only, before [semver] sees the text. [semver] reads
    # 01.2.3 as 1.2.3, so a number with a leading zero is not matched here.
    if ($r.tagName -cnotmatch '^v(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)\.(0|[1-9][0-9]*)(-[0-9A-Za-z.-]+)?$') { continue }
    $version = $null
    if (-not [semver]::TryParse($r.tagName.Substring(1), [ref]$version)) { continue }
    $entry = [pscustomobject]@{ Tag = $r.tagName; Version = $version }
    if (-not $r.isPrerelease -and -not $version.PreReleaseLabel) {
        $stable.Add($entry)
    } elseif ($r.isPrerelease -and $version.PreReleaseLabel) {
        $pre.Add($entry)
    }
}

if ($stable.Count -lt $Keep) { return }

$sorted = @($stable | Sort-Object -Property Version -Descending)
$newest = $sorted[0].Version
$doomed = [System.Collections.Generic.List[string]]::new()
foreach ($s in ($sorted | Select-Object -Skip $Keep)) { $doomed.Add($s.Tag) }
foreach ($p in $pre) {
    if ($p.Version -lt $newest) { $doomed.Add($p.Tag) }
}

foreach ($tag in ($doomed | Select-Object -Unique)) {
    if ($Current -and $tag -ceq $Current) {
        [Console]::Error.WriteLine("retain: warning: $tag is the release being made and is kept although the rules select it")
        continue
    }
    Write-Output $tag
    if (-not $DryRun) {
        gh release delete $tag --cleanup-tag --yes | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "gh release delete $tag failed ($LASTEXITCODE)" }
    }
}
