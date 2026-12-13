#Requires -Version 7.6
# Builds the release zip: the executable next to js/ (without node_modules),
# rules/, ps/, scripts/install-tools.* (not the maintainers' retain.ps1 and
# package.ps1), sgconfig.yml, tools.toml and LICENSE. release.yml
# ships this zip and ci.yml tests it, so both get the same layout.
#
#   scripts/package.ps1 -Binary target/release/modern-tara -Zip dist/modern-tara-x86_64-unknown-linux-gnu.zip -Stage $env:RUNNER_TEMP/stage
#
# On Linux and macOS the zip comes from `zip -X`, which keeps the executable bit.
param(
    # The built executable.
    [Parameter(Mandatory)]
    [string]$Binary,
    # The zip to write; its folder is made when missing, an older file is replaced.
    [Parameter(Mandatory)]
    [string]$Zip,
    # The folder the layout is copied to first; it is emptied when it exists.
    [Parameter(Mandatory)]
    [string]$Stage
)
$ErrorActionPreference = 'Stop'
$root = Split-Path -Parent $PSScriptRoot

$binary = (Get-Item -LiteralPath $Binary).FullName
$zip = [IO.Path]::GetFullPath($Zip, $PWD.ProviderPath)
$stage = [IO.Path]::GetFullPath($Stage, $PWD.ProviderPath)

Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
New-Item -ItemType Directory -Force -Path $stage | Out-Null
Copy-Item -LiteralPath $binary -Destination $stage
foreach ($d in 'rules', 'ps') { Copy-Item -LiteralPath (Join-Path $root $d) -Destination (Join-Path $stage $d) -Recurse }
# Only what users run; retain.ps1 and this script are for the maintainers.
$scripts = New-Item -ItemType Directory -Path (Join-Path $stage 'scripts')
Get-ChildItem -LiteralPath (Join-Path $root 'scripts') -Filter 'install-tools.*' | Copy-Item -Destination $scripts
$js = New-Item -ItemType Directory -Path (Join-Path $stage 'js')
Get-ChildItem -LiteralPath (Join-Path $root 'js') -Force | Where-Object Name -NE 'node_modules' | Copy-Item -Destination $js -Recurse
foreach ($f in 'sgconfig.yml', 'tools.toml', 'LICENSE') { Copy-Item -LiteralPath (Join-Path $root $f) -Destination $stage }

New-Item -ItemType Directory -Force -Path (Split-Path -Parent $zip) | Out-Null
Remove-Item -LiteralPath $zip -Force -ErrorAction SilentlyContinue
if ($IsWindows) {
    Compress-Archive -Path (Join-Path $stage '*') -DestinationPath $zip
} else {
    Push-Location -LiteralPath $stage
    try {
        zip -q -r -X $zip .
        if ($LASTEXITCODE -ne 0) { throw "zip exited $LASTEXITCODE" }
    } finally {
        Pop-Location
    }
}
$zip
