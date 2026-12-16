#requires -Version 5.1
<#
.SYNOPSIS
Assemble the Spectrum plugin for Claude Code, with its programs, as a local marketplace.
.DESCRIPTION
Copies plugins/claude-code/spectrum, the repository's skills and the two release
programs into <Destination> (default %LOCALAPPDATA%\UniverseSpectrum\plugin). With
-Build both programs are built from this checkout first; otherwise give -SpectrumExe
and -CanvasExe. With -Install the marketplace is added to Claude Code and the plugin
installed for the current user. Nothing is downloaded. Keep this file ASCII.
#>
[CmdletBinding()]
param(
    [switch] $Build,
    [string] $SpectrumExe,
    [string] $CanvasExe,
    [string] $Destination,
    [switch] $Install
)
$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $Destination) { $Destination = Join-Path $env:LOCALAPPDATA 'UniverseSpectrum\plugin' }
if ($Build) {
    $flags = $env:RUSTFLAGS
    $env:RUSTFLAGS = '-C target-feature=+crt-static'
    $preference = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        foreach ($manifest in 'Cargo.toml', 'apps\canvas\Cargo.toml') {
            $cargoArgs = @('build', '--release', '--locked', '--manifest-path', (Join-Path $repo $manifest))
            if ($manifest -eq 'Cargo.toml') { $cargoArgs += '-p', 'spectrum-cli', '--bin', 'spectrum' }
            & cargo @cargoArgs
            if ($LASTEXITCODE -ne 0) { throw "cargo build failed for $manifest" }
        }
    } finally {
        $env:RUSTFLAGS = $flags
        $ErrorActionPreference = $preference
    }
    $rootTarget = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
    $canvasTarget = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'apps\canvas\target' }
    $SpectrumExe = Join-Path $rootTarget 'release\spectrum.exe'
    $CanvasExe = Join-Path $canvasTarget 'release\spectrum-canvas.exe'
}
foreach ($exe in $SpectrumExe, $CanvasExe) {
    if (-not $exe -or -not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw 'Give -Build, or both -SpectrumExe and -CanvasExe.' }
}
$plugin = Join-Path $Destination 'spectrum'
# Files are replaced in place: a Claude Code session or Canvas may be running these
# programs, and Windows lets a running program be renamed but not deleted.
function Install-File([string] $From, [string] $To) {
    New-Item -ItemType Directory -Force -Path (Split-Path -Parent $To) | Out-Null
    if (Test-Path -LiteralPath $To) {
        if ((Get-FileHash -LiteralPath $From).Hash -eq (Get-FileHash -LiteralPath $To).Hash) { return }
        if ($To -like '*.exe') { Move-Item -LiteralPath $To -Destination ('{0}.old-{1}' -f $To, [guid]::NewGuid().ToString('N')) }
    }
    Copy-Item -LiteralPath $From -Destination $To -Force
}
New-Item -ItemType Directory -Force -Path (Join-Path $Destination '.claude-plugin'), $plugin | Out-Null
$source = Join-Path $repo 'plugins\claude-code\spectrum'
foreach ($file in Get-ChildItem -LiteralPath $source -Recurse -File -Force) {
    # release.json pins the published programs; this package holds the ones given here.
    if ($file.Name -eq 'release.json') { continue }
    Install-File $file.FullName (Join-Path $plugin $file.FullName.Substring($source.Length + 1))
}
foreach ($name in 'spectrum-computer', 'spectrum-design-qa') {
    Install-File (Join-Path $repo "skills\$name\SKILL.md") (Join-Path $plugin "skills\$name\SKILL.md")
}
$pin = Join-Path $plugin 'release.json'
if (Test-Path -LiteralPath $pin) { Remove-Item -LiteralPath $pin -Force }
Install-File $SpectrumExe (Join-Path $plugin 'bin\spectrum.exe')
Install-File $CanvasExe (Join-Path $plugin 'bin\spectrum-canvas.exe')
# Programs replaced earlier go once nothing runs them.
foreach ($old in Get-ChildItem -LiteralPath (Join-Path $plugin 'bin') -Filter '*.exe.old-*') {
    try { Remove-Item -LiteralPath $old.FullName -Force -ErrorAction Stop } catch { }
}
$marketplace = @'
{
  "name": "universe-spectrum-local",
  "owner": { "name": "konezero" },
  "plugins": [
    { "name": "spectrum", "source": "./spectrum", "description": "See your screen and get answers drawn on it." }
  ]
}
'@
[IO.File]::WriteAllText((Join-Path $Destination '.claude-plugin\marketplace.json'), $marketplace)
Write-Host "Plugin assembled in $Destination"
if ($Install) {
    $known = (& claude plugin marketplace list | Out-String)
    if ($known -match 'universe-spectrum-local') { & claude plugin marketplace update universe-spectrum-local }
    else { & claude plugin marketplace add $Destination }
    if ($LASTEXITCODE -ne 0) { throw 'claude plugin marketplace failed' }
    & claude plugin install spectrum@universe-spectrum-local
    if ($LASTEXITCODE -ne 0) { throw 'claude plugin install failed' }
    Write-Host 'Installed. Start a new Claude Code session to use it.'
}
