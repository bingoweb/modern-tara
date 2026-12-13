#Requires -Version 7.6
# Installs the external tools modern-tara runs, at the exact versions in
# tools.toml, for the current user only. Every download is checked against
# its SHA-256 in tools.toml. Safe to run again: a tool that is already at its
# pinned version is left alone.
#
#   ruff, ast-grep    GitHub release archive for this platform, the
#                     executable copied to -BinDir
#   PSScriptAnalyzer  Save-PSResource -AsNupkg to a temp folder, checked, then
#                     Install-PSResource -Scope CurrentUser from that folder
#   clang-tidy        official LLVM x64 Windows/Linux archive; otherwise PATH only
#   npm set           npm ci --ignore-scripts in js/ (from js/package-lock.json), when
#                     js/node_modules differs from that lock
param(
    # Where ruff and ast-grep go; modern-tara also looks here when they are not on PATH.
    [string]$BinDir = (Join-Path $HOME '.local' 'bin'),
    # Only these parts (install-tools.sh runs the PSScriptAnalyzer part through this).
    [ValidateSet('ruff', 'ast-grep', 'PSScriptAnalyzer', 'npm', 'clang-tidy')]
    [string[]]$Only = @('ruff', 'ast-grep', 'PSScriptAnalyzer', 'npm', 'clang-tidy')
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

function Read-ToolsToml([string]$Path) {
    $data = @{}
    $section = ''
    foreach ($raw in Get-Content -LiteralPath $Path -Encoding utf8) {
        $line = $raw.Trim()
        if ($line -eq '' -or $line.StartsWith('#')) { continue }
        if ($line -match '^\[([^\]]+)\]$') { $section = $Matches[1].Trim(); $data[$section] = [ordered]@{}; continue }
        if ($section -and $line -match '^"?([^"=]+?)"?\s*=\s*"([^"]*)"\s*(#.*)?$') { $data[$section][$Matches[1].Trim()] = $Matches[2]; continue }
        throw "tools.toml: cannot read this line: $raw"
    }
    $data
}

# The x.y.z in the first line a tool prints, or '' when it cannot run.
function Get-ToolVersion([string]$Exe) {
    if (-not (Test-Path -LiteralPath $Exe -PathType Leaf)) { return '' }
    $line = (& $Exe --version 2>$null | Where-Object { $_ -match '\d+\.\d+\.\d+' } | Select-Object -First 1) -as [string]
    if ($line -match '(\d+\.\d+\.\d+)') { return $Matches[1] }
    ''
}

function Get-Sha256([string]$Name) {
    $sha = $toml['sha256'][$Name]
    if (-not $sha) { throw "tools.toml: [sha256] has no entry for $Name" }
    $sha.ToLowerInvariant()
}

function Assert-Sha256([string]$File, [string]$Name) {
    $got = (Get-FileHash -LiteralPath $File -Algorithm SHA256).Hash.ToLowerInvariant()
    $want = Get-Sha256 $Name
    if ($got -ne $want) { throw "${Name}: SHA-256 is $got, tools.toml expects $want" }
}

function New-TempFolder {
    $dir = Join-Path ([IO.Path]::GetTempPath()) "modern-tara-install-$PID-$([guid]::NewGuid().ToString('n').Substring(0, 8))"
    New-Item -ItemType Directory -Force -Path $dir
}

$arch = switch ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture) {
    'X64' { 'x86_64' }
    'Arm64' { 'aarch64' }
    default { "$_" }
}
$platform = if ($IsWindows) { 'pc-windows-msvc' } elseif ($IsMacOS) { 'apple-darwin' } else { 'unknown-linux-gnu' }
$exeSuffix = if ($IsWindows) { '.exe' } else { '' }

# A release archive from GitHub, checked, its executable copied to $BinDir.
function Install-ReleaseBinary([string]$Tool, [string]$Version, [string]$Url, [string]$Asset) {
    $target = Join-Path $BinDir "$Tool$exeSuffix"
    if ((Get-ToolVersion $target) -eq $Version) { return "$Tool ${Version}: already installed" }
    $null = Get-Sha256 $Asset
    $tmp = New-TempFolder
    try {
        $archive = Join-Path $tmp $Asset
        Invoke-WebRequest -Uri $Url -OutFile $archive -MaximumRetryCount 3 -ConnectionTimeoutSeconds 30 -OperationTimeoutSeconds 600
        Assert-Sha256 $archive $Asset
        $out = Join-Path $tmp 'x'
        New-Item -ItemType Directory -Path $out | Out-Null
        if ($Asset.EndsWith('.zip')) { Expand-Archive -LiteralPath $archive -DestinationPath $out -Force } else { & tar -xzf $archive -C $out }
        $exe = Get-ChildItem -LiteralPath $out -Recurse -File -Filter "$Tool$exeSuffix" | Select-Object -First 1
        if (-not $exe) { throw "${Asset}: no $Tool$exeSuffix inside" }
        New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
        Copy-Item -LiteralPath $exe.FullName -Destination $target -Force
        if (-not $IsWindows) { & chmod 0755 $target }
        "$Tool ${Version}: installed to $target"
    } finally {
        Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$toml = Read-ToolsToml (Join-Path $root 'tools.toml')
$pins = $toml['tools']
foreach ($name in 'ruff', 'ast-grep', 'PSScriptAnalyzer') {
    if (-not $pins -or -not $pins[$name]) { throw "tools.toml: [tools] has no $name" }
}

if ('ruff' -in $Only) {
    $v = $pins['ruff']
    $asset = if ($IsWindows) { "ruff-$arch-$platform.zip" } else { "ruff-$arch-$platform.tar.gz" }
    Install-ReleaseBinary 'ruff' $v "https://github.com/astral-sh/ruff/releases/download/$v/$asset" $asset
}

if ('ast-grep' -in $Only) {
    $v = $pins['ast-grep']
    $asset = "app-$arch-$platform.zip"
    Install-ReleaseBinary 'ast-grep' $v "https://github.com/ast-grep/ast-grep/releases/download/$v/$asset" $asset
}


# LLVM needs its resource headers and runtime libraries beside clang-tidy.
if ('clang-tidy' -in $Only) {
    $v = $pins['clang-tidy']
    if ($v -notmatch '^\d+\.\d+\.\d+$') { throw 'tools.toml: clang-tidy needs an exact version' }
    $asset = if ($IsWindows -and $arch -eq 'x86_64') { "clang+llvm-$v-x86_64-pc-windows-msvc.tar.xz" }
        elseif ($IsLinux -and $arch -eq 'x86_64') { "LLVM-$v-Linux-X64.tar.xz" } else { '' }
    if (-not $asset) {
        $onPath = Get-Command clang-tidy -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
        if ($onPath) { "clang-tidy: using PATH ($($onPath.Source)); tools.toml pins $v" }
        else { "clang-tidy: PATH-only on this platform (no verified official LLVM $v asset); cpp will be skipped" }
    } else {
        $base = [IO.Path]::GetFullPath($BinDir)
        $target = [IO.Path]::GetFullPath((Join-Path $base "llvm-$v"))
        if (-not $target.StartsWith($base.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) {
            throw 'LLVM installation folder must stay inside BinDir'
        }
        $exe = Join-Path $target "bin/clang-tidy$exeSuffix"
        if ((Get-ToolVersion $exe) -eq $v) { "clang-tidy $($v): already installed" }
        else {
            $null = Get-Sha256 $asset
            $tmp = New-TempFolder
            try {
                $archive = Join-Path $tmp $asset
                Invoke-WebRequest -Uri "https://github.com/llvm/llvm-project/releases/download/llvmorg-$v/$asset" -OutFile $archive -MaximumRetryCount 3 -ConnectionTimeoutSeconds 30 -OperationTimeoutSeconds 1200
                Assert-Sha256 $archive $asset
                $out = Join-Path $tmp 'llvm'
                New-Item -ItemType Directory -Path $out | Out-Null
                & tar -xJf $archive -C $out
                if ($LASTEXITCODE -ne 0) { throw 'LLVM archive extraction failed' }
                $native = Get-ChildItem -LiteralPath $out -Directory | Where-Object {
                    Test-Path -LiteralPath (Join-Path $_.FullName "bin/clang-tidy$exeSuffix") -PathType Leaf
                } | Select-Object -First 1
                if (-not $native) { throw "$asset has no clang-tidy" }
                if ((Get-ToolVersion (Join-Path $native.FullName "bin/clang-tidy$exeSuffix")) -ne $v) { throw 'LLVM archive has the wrong clang-tidy version or cannot run' }
                New-Item -ItemType Directory -Force -Path $base | Out-Null
                if (Test-Path -LiteralPath $target) { Remove-Item -LiteralPath $target -Recurse -Force }
                Move-Item -LiteralPath $native.FullName -Destination $target
                "clang-tidy $($v): installed with its libraries and headers to $target"
            } finally {
                $resolvedTmp = [IO.Path]::GetFullPath($tmp)
                if ($resolvedTmp.StartsWith([IO.Path]::GetFullPath([IO.Path]::GetTempPath()), [StringComparison]::OrdinalIgnoreCase)) {
                    Remove-Item -LiteralPath $resolvedTmp -Recurse -Force -ErrorAction SilentlyContinue
                }
            }
        }
    }
}

if ('PSScriptAnalyzer' -in $Only) {
    $v = $pins['PSScriptAnalyzer']
    if (Get-Module -ListAvailable -Name PSScriptAnalyzer | Where-Object { $_.Version -eq [version]$v }) {
        "PSScriptAnalyzer ${v}: already installed"
    } else {
        $name = "PSScriptAnalyzer.$v.nupkg"
        $null = Get-Sha256 $name
        # A run killed between Register-PSResourceRepository and the finally below leaves its
        # modern-tara-<PID> repository registered: drop the ones whose process is gone.
        foreach ($stale in @(Get-PSResourceRepository -Name 'modern-tara-*' -ErrorAction SilentlyContinue)) {
            $owner = 0
            if ($stale.Name -match '^modern-tara-(\d+)$' -and [int]::TryParse($Matches[1], [ref]$owner) -and -not (Get-Process -Id $owner -ErrorAction SilentlyContinue)) {
                Unregister-PSResourceRepository -Name $stale.Name -ErrorAction SilentlyContinue
            }
        }
        $tmp = New-TempFolder
        $repo = "modern-tara-$PID"
        try {
            Save-PSResource -Name PSScriptAnalyzer -Version $v -Repository PSGallery -AsNupkg -Path $tmp -TrustRepository -Quiet
            $nupkg = Get-ChildItem -LiteralPath $tmp -File -Filter '*.nupkg' | Where-Object { $_.Name -ieq $name } | Select-Object -First 1
            if (-not $nupkg) { throw "Save-PSResource did not write $name" }
            Assert-Sha256 $nupkg.FullName $name
            Register-PSResourceRepository -Name $repo -Uri $tmp -Trusted
            Install-PSResource -Name PSScriptAnalyzer -Version $v -Repository $repo -Scope CurrentUser -TrustRepository -Quiet
            "PSScriptAnalyzer ${v}: installed"
        } finally {
            Unregister-PSResourceRepository -Name $repo -ErrorAction SilentlyContinue
            Remove-Item -LiteralPath $tmp -Recurse -Force -ErrorAction SilentlyContinue
        }
    }
}

# True when js/node_modules holds every package of js/package-lock.json at its
# locked version (npm writes what it installed to node_modules/.package-lock.json);
# an optional package may be missing, as npm leaves out other platforms' builds.
function Test-NpmSet([string]$Js) {
    try {
        $want = (Get-Content -LiteralPath (Join-Path $Js 'package-lock.json') -Raw | ConvertFrom-Json -AsHashtable)['packages']
        $have = (Get-Content -LiteralPath (Join-Path $Js 'node_modules' '.package-lock.json') -Raw | ConvertFrom-Json -AsHashtable)['packages']
    } catch {
        return $false
    }
    if ($null -eq $want -or $null -eq $have) { return $false }
    foreach ($key in $want.Keys) {
        if (-not $key.StartsWith('node_modules/')) { continue }
        $got = $have[$key]
        if ($null -eq $got) {
            if (-not $want[$key]['optional']) { return $false }
        } elseif ($got['version'] -ne $want[$key]['version']) {
            return $false
        }
    }
    $true
}

if ('npm' -in $Only) {
    # npm ci only when js/node_modules differs from the lock; no install scripts run.
    $js = Join-Path $root 'js'
    if (Test-NpmSet $js) {
        'npm set: already installed'
    } else {
        if (-not (Get-Command npm -ErrorAction SilentlyContinue)) { throw 'npm not found: install Node.js 26 or newer first.' }
        Push-Location $js
        try {
            # The set is devDependencies: --include=dev keeps them under NODE_ENV=production.
            npm ci --ignore-scripts --include=dev --no-audit --no-fund
            if ($LASTEXITCODE -ne 0) { throw "npm ci failed ($LASTEXITCODE)" }
        } finally {
            Pop-Location
        }
    }
}

# Every failure above throws. A tool's failed `--version` probe leaves its exit
# code behind, which a caller that runs this script with `&` would read as failure.
exit 0
