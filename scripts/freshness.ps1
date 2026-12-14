#Requires -Version 7.0
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$holds = @{
    typescript = @{
        Major = 7
        Reason = 'typescript-eslint peer range excludes 7'
        Lift = {
            $peer = (Invoke-RestMethod -Uri 'https://registry.npmjs.org/typescript-eslint/latest' -TimeoutSec 30).peerDependencies.typescript
            if ([string]::IsNullOrWhiteSpace($peer)) { throw 'No typescript-eslint TypeScript peer range returned' }
            foreach ($bound in [regex]::Matches($peer, '<\s*(\d+)(?:\.(\d+))?(?:\.(\d+))?')) {
                $upper = [version]::new([int]$bound.Groups[1].Value, [int]$bound.Groups[2].Value, [int]$bound.Groups[3].Value)
                if ($upper -le [version]'7.0.0') { return $false }
            }
            return $true
        }
    }
    'eslint-plugin-unicorn' = @{
        Major = 81
        Reason = 'prefer-top-level-await is module-only from 81 (P-5)'
    }
}

$root = Split-Path -Parent $PSScriptRoot

function Read-ToolPins([string]$Path) {
    $pins = [ordered]@{}
    $section = ''
    foreach ($raw in Get-Content -LiteralPath $Path -Encoding utf8) {
        $line = $raw.Trim()
        if ($line -eq '' -or $line.StartsWith('#')) { continue }
        if ($line -match '^\[([^\]]+)\]$') { $section = $Matches[1]; continue }
        if ($section -ne 'tools') { continue }
        if ($line -notmatch '^"?([^"=]+?)"?\s*=\s*"([^"]+)"\s*(#.*)?$') {
            throw "tools.toml: cannot read this line: $raw"
        }
        $pins[$Matches[1].Trim()] = $Matches[2]
    }
    foreach ($name in 'ruff', 'ast-grep', 'clang-tidy', 'PSScriptAnalyzer') {
        if (-not $pins.Contains($name)) { throw "tools.toml: [tools] has no $name" }
    }
    $pins
}

function Get-GitHubVersion([string]$Repository) {
    $tag = & gh api "repos/$Repository/releases/latest" --jq .tag_name
    if ($LASTEXITCODE -ne 0 -or -not $tag) {
        throw "GitHub release lookup failed: $Repository"
    }
    $tag -replace '^v', ''
}

function Get-GalleryVersion {
    $uri = "https://www.powershellgallery.com/api/v2/FindPackagesById()?id='PSScriptAnalyzer'"
    $versions = [System.Collections.Generic.List[string]]::new()
    while ($uri) {
        $response = Invoke-WebRequest -Uri $uri -TimeoutSec 30
        [xml]$feed = $response.Content
        foreach ($entry in $feed.SelectNodes("/*[local-name()='feed']/*[local-name()='entry']")) {
            $version = $entry.SelectSingleNode("*[local-name()='properties']/*[local-name()='Version']")
            if ($null -ne $version -and $version.InnerText -match '^\d+(\.\d+){1,3}$') {
                $versions.Add($version.InnerText)
            }
        }
        $next = $feed.SelectSingleNode("/*[local-name()='feed']/*[local-name()='link'][@rel='next']")
        $uri = if ($null -ne $next) { $next.GetAttribute('href') } else { $null }
    }
    $latest = $versions | Sort-Object { [version]$_ } -Descending | Select-Object -First 1
    if (-not $latest) { throw 'PowerShell Gallery returned no stable PSScriptAnalyzer version' }
    $latest
}

function Get-ToolLatest([string]$Name) {
    switch ($Name) {
        'ruff' { Get-GitHubVersion 'astral-sh/ruff' }
        'ast-grep' { Get-GitHubVersion 'ast-grep/ast-grep' }
        'clang-tidy' { (Get-GitHubVersion 'llvm/llvm-project') -replace '^llvmorg-', '' }
        'PSScriptAnalyzer' { Get-GalleryVersion }
        default { throw "Unknown tool: $Name" }
    }
}

function Get-NpmLatest([string]$Name) {
    $escaped = [uri]::EscapeDataString($Name)
    $package = Invoke-RestMethod -Uri "https://registry.npmjs.org/$escaped/latest" -TimeoutSec 30
    $package.version
}

function Write-PinStatus([string]$Name, [string]$Pinned, [string]$Latest) {
    if ([string]::IsNullOrWhiteSpace($Latest)) { throw 'No latest version returned' }
    if ($holds.ContainsKey($Name) -and ([semver]$Latest).Major -ge $holds[$Name].Major) {
        $hold = $holds[$Name]
        if (-not $hold.ContainsKey('Lift') -or -not (& $hold.Lift)) {
            Write-Output "$Name $Pinned $Latest held ($($hold.Reason))"
            return
        }
        Write-Output "$Name held, but the hold can be lifted"
    }
    $status = if ($Pinned -eq $Latest) { 'ok' } else { 'outdated' }
    Write-Output "$Name $Pinned $Latest $status"
}

try {
    $pins = Read-ToolPins (Join-Path $root 'tools.toml')
    $package = Get-Content -LiteralPath (Join-Path $root 'js/package.json') -Raw | ConvertFrom-Json -AsHashtable
} catch {
    [Console]::Error.WriteLine("freshness: cannot read pins: $_")
    exit 2
}

$exitCode = 0
foreach ($group in 'tools', 'npm') {
    $entries = if ($group -eq 'tools') { $pins } else { $package.devDependencies }
    foreach ($entry in $entries.GetEnumerator()) {
        $name = $entry.Key
        try {
            $latest = if ($group -eq 'tools') { Get-ToolLatest $name } else { Get-NpmLatest $name }
            $lines = @(Write-PinStatus $name $entry.Value $latest)
            Write-Output $lines
            if ($lines[-1].EndsWith(' outdated') -and $exitCode -eq 0) { $exitCode = 1 }
        } catch {
            [Console]::Error.WriteLine("freshness: lookup failed for $($name): $_")
            $exitCode = 2
        }
    }
}
exit $exitCode
