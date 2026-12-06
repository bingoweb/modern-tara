#Requires -Version 7.4
<#
.SYNOPSIS
Picks the GitHub releases to delete and, without -DryRun, deletes them.

.DESCRIPTION
Reads the output of `gh release list --limit 200 --json tagName,isPrerelease,isDraft`.
Stable tags (v1.2.3) are ordered by their numbers, never by text or date; the newest
-Keep of them stay and the older ones are deleted. Pre-releases (v1.2.3-rc.1) whose
base version is not newer than the newest stable release are deleted too. Drafts and
tags of any other form are never touched. With fewer than -Keep stable releases
nothing is deleted. The tags to delete are written one per line. Malformed JSON or
-Keep below 1 stops with exit code 2.
#>
[CmdletBinding()]
param(
    [int]$Keep = 5,
    [Parameter(Mandatory)][string]$ReleasesJson,
    [switch]$DryRun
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
    if (-not $r.isPrerelease -and $r.tagName -match '^v(\d+)\.(\d+)\.(\d+)$') {
        $stable.Add([pscustomobject]@{ Tag = $r.tagName; Key = @([bigint]$Matches[1], [bigint]$Matches[2], [bigint]$Matches[3]) })
    } elseif ($r.isPrerelease -and $r.tagName -match '^v(\d+)\.(\d+)\.(\d+)-.+$') {
        $pre.Add([pscustomobject]@{ Tag = $r.tagName; Key = @([bigint]$Matches[1], [bigint]$Matches[2], [bigint]$Matches[3]) })
    }
}

function Compare-Key($a, $b) {
    for ($i = 0; $i -lt 3; $i++) {
        $c = $a[$i].CompareTo($b[$i])
        if ($c -ne 0) { return $c }
    }
    0
}

if ($stable.Count -lt $Keep) { return }

$sorted = @($stable | Sort-Object -Property { $_.Key[0] }, { $_.Key[1] }, { $_.Key[2] } -Descending)
$newest = $sorted[0].Key
$doomed = [System.Collections.Generic.List[string]]::new()
foreach ($s in ($sorted | Select-Object -Skip $Keep)) { $doomed.Add($s.Tag) }
foreach ($p in $pre) {
    if ((Compare-Key $p.Key $newest) -le 0) { $doomed.Add($p.Tag) }
}

foreach ($tag in ($doomed | Select-Object -Unique)) {
    Write-Output $tag
    if (-not $DryRun) {
        gh release delete $tag --cleanup-tag --yes | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "gh release delete $tag failed ($LASTEXITCODE)" }
    }
}
