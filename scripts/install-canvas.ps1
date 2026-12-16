#requires -Version 5.1
<#
.SYNOPSIS
Install or update the Spectrum Canvas app (spectrum-canvas.exe) for the current user.
Without -Apply it only inspects and prints what it would change.
.DESCRIPTION
Layout (per user, nothing global, nothing registered):
  %LOCALAPPDATA%\UniverseSpectrum\canvas\<first 12 hex of SHA-256>\spectrum-canvas.exe
  %LOCALAPPDATA%\UniverseSpectrum\canvas\current.json   (points at the newest install)
  %APPDATA%\Microsoft\Windows\Start Menu\Programs\Spectrum Canvas.lnk
A hash directory is immutable: it is created once, verified, and never overwritten.
A running Canvas is never closed, replaced or launched. If one runs, the new build is
installed next to it and the shortcut moves to it; restart Canvas when convenient.
Provider (Codex, Claude) registrations are never touched; `spectrum mcp` finds a running
Canvas through its own discovery file and needs nothing from this script.

The binary comes from -Source (a prebuilt exe; give -ExpectedSha256 to apply) or from
-Build (cargo build --release in apps/canvas), or else from an existing
apps/canvas/target/release/spectrum-canvas.exe. Nothing is downloaded.
WebView2 is only checked, never installed.

Runs on Windows PowerShell 5.1 and PowerShell 7. Keep this file ASCII.
Tests redirect everything with -Destination, -StartMenuDirectory or LOCALAPPDATA/APPDATA.
.EXAMPLE
powershell -NoProfile -File .\scripts\install-canvas.ps1 -Build
powershell -NoProfile -File .\scripts\install-canvas.ps1 -Build -Apply
.EXAMPLE
powershell -NoProfile -File .\scripts\install-canvas.ps1 -Source C:\x\spectrum-canvas.exe -ExpectedSha256 <hex> -Apply
.EXAMPLE
powershell -NoProfile -File .\scripts\install-canvas.ps1 -Uninstall -Apply
#>
[CmdletBinding()]
param(
    # A prebuilt spectrum-canvas.exe.
    [string] $Source,
    # Required to apply a -Source exe; checked before and after the copy.
    [string] $ExpectedSha256,
    # Run `cargo build --release --locked` in apps/canvas first (nothing is launched).
    [switch] $Build,
    # Run `<exe> version` on a -Source exe. A -Build exe is always asked. Only use it with
    # a build that has the `version` command: older builds would open their windows.
    [switch] $CheckVersion,
    # Install root; default %LOCALAPPDATA%\UniverseSpectrum\canvas.
    [string] $Destination,
    # Start Menu folder for the shortcut; default the user's Programs folder.
    [string] $StartMenuDirectory,
    [switch] $SkipShortcut,
    # Remove the shortcut and the install root (refused while a Canvas runs from it).
    [switch] $Uninstall,
    [switch] $Apply
)
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) { throw 'This installer currently supports Windows only.' }
if (-not $Destination) {
    if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is required (or pass -Destination).' }
    $Destination = Join-Path $env:LOCALAPPDATA 'UniverseSpectrum/canvas'
}
$root = [IO.Path]::GetFullPath($Destination)
if (-not $StartMenuDirectory -and -not $SkipShortcut) {
    if (-not $env:APPDATA) { throw 'APPDATA is required (or pass -StartMenuDirectory or -SkipShortcut).' }
    $StartMenuDirectory = Join-Path $env:APPDATA 'Microsoft/Windows/Start Menu/Programs'
}
$shortcutPath = if ($StartMenuDirectory) { Join-Path ([IO.Path]::GetFullPath($StartMenuDirectory)) 'Spectrum Canvas.lnk' } else { $null }
$repo = Split-Path -Parent $PSScriptRoot
$canvasDir = Join-Path $repo 'apps/canvas'

function Get-PathUnder([string] $base, [string] $full) {
    $prefix = $base.TrimEnd('\', '/') + [IO.Path]::DirectorySeparatorChar
    if ($full.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { return $full.Substring($prefix.Length) }
    return $null
}

# Canvas processes whose executable is in this install root, and any others by name.
function Get-CanvasProcesses {
    $found = @()
    foreach ($p in @(Get-Process -Name 'spectrum-canvas' -ErrorAction SilentlyContinue)) {
        $path = $null
        try { $path = $p.Path } catch { $path = $null }
        $found += [pscustomobject]@{ Id = $p.Id; Path = $path; Managed = ($path -and ($null -ne (Get-PathUnder $root ([IO.Path]::GetFullPath($path))))) }
    }
    return $found
}

function Get-WebView2Version {
    $guid = '{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}'
    foreach ($key in @("HKLM:\SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\$guid", "HKLM:\SOFTWARE\Microsoft\EdgeUpdate\Clients\$guid", "HKCU:\Software\Microsoft\EdgeUpdate\Clients\$guid")) {
        try {
            $pv = (Get-ItemProperty -LiteralPath $key -Name pv -ErrorAction Stop).pv
            if ($pv -and $pv -ne '0.0.0.0') { return [string] $pv }
        } catch { }
    }
    return $null
}

function Read-Current {
    $file = Join-Path $root 'current.json'
    if (-not (Test-Path -LiteralPath $file -PathType Leaf)) { return $null }
    try { return (Get-Content -LiteralPath $file -Raw | ConvertFrom-Json) } catch { return $null }
}

function Remove-Shortcut {
    if ($shortcutPath -and (Test-Path -LiteralPath $shortcutPath -PathType Leaf)) { Remove-Item -LiteralPath $shortcutPath -Force }
}

# --- Report the present state (always) -------------------------------------------------
$running = @(Get-CanvasProcesses)
$current = Read-Current
Write-Host "Install root: $root"
if ($current) { Write-Host "Installed now: $($current.build) at $($current.path)" } else { Write-Host 'Installed now: nothing recorded (no current.json).' }
if ($running.Count -gt 0) {
    foreach ($p in $running) { Write-Host "Canvas is RUNNING: pid $($p.Id)$(if ($p.Path) { " from $($p.Path)" }). It will not be closed or replaced." }
} else { Write-Host 'Canvas is not running.' }
$webview = Get-WebView2Version
if ($webview) { Write-Host "WebView2 runtime: $webview" }
else { Write-Host 'WARNING: the WebView2 runtime was not found. Canvas cannot show its windows without it. Install the Evergreen runtime from https://developer.microsoft.com/microsoft-edge/webview2/ (this script does not download or install it).' }

# --- Uninstall -------------------------------------------------------------------------
if ($Uninstall) {
    $inside = @($running | Where-Object { $_.Managed -or -not $_.Path })
    Write-Host "Would remove: the install root $root$(if ($shortcutPath) { " and the shortcut $shortcutPath" })."
    if (-not $Apply) { Write-Host 'Inspection only; nothing was changed.'; return }
    if ($inside.Count -gt 0) { throw 'A Canvas is running from (or cannot be located relative to) the install root; close it yourself, then uninstall.' }
    Remove-Shortcut
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
    Write-Host 'Canvas uninstalled. Canvas settings and keys are not touched (the key lives in the Windows credential store; `spectrum-canvas key` manages it).'
    return
}

# --- Pick and verify the binary --------------------------------------------------------
$buildId = $null
if ($Build) {
    if ($Source) { throw 'Use either -Build or -Source.' }
    $commit = ([string] (& git -C $repo rev-parse HEAD)).Trim()
    if ($LASTEXITCODE -ne 0 -or $commit -notmatch '\A[0-9a-f]{40}\z') { throw 'Cannot read the commit.' }
    $dirty = @(& git -C $repo status --porcelain --untracked-files=no).Count -gt 0
    $manifest = Get-Content -LiteralPath (Join-Path $canvasDir 'Cargo.toml') -Raw
    $m = [regex]::Match($manifest, '(?m)^version\s*=\s*"([^"]+)"')
    if (-not $m.Success) { throw 'Cannot read the Canvas version.' }
    $buildId = "$($m.Groups[1].Value)+g$($commit.Substring(0, 12))"
    if ($dirty) { $buildId += '.dirty' }
    Write-Host "Building Canvas $buildId (release, static CRT; nothing is launched)..."
    $previous = $env:SPECTRUM_BUILD_ID
    Push-Location $canvasDir
    try {
        $env:SPECTRUM_BUILD_ID = $buildId
        & cargo build --release --locked | Out-Host
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed with exit code $LASTEXITCODE" }
    } finally { $env:SPECTRUM_BUILD_ID = $previous; Pop-Location }
    $Source = Join-Path $canvasDir 'target/release/spectrum-canvas.exe'
    $CheckVersion = $true
} elseif (-not $Source) {
    $Source = Join-Path $canvasDir 'target/release/spectrum-canvas.exe'
}
if (-not (Test-Path -LiteralPath $Source -PathType Leaf)) { throw "No Canvas binary at $Source; pass -Build or -Source." }
$Source = [IO.Path]::GetFullPath($Source)
$hash = (Get-FileHash -LiteralPath $Source -Algorithm SHA256).Hash
if ($ExpectedSha256 -and ($hash -ne $ExpectedSha256.Trim())) { throw "SHA-256 mismatch: the file is $hash, expected $ExpectedSha256." }
if ($CheckVersion) {
    # Piped: PowerShell does not wait for a windowed (release) exe otherwise.
    $line = (& $Source 'version' | Out-String).Trim()
    if ($LASTEXITCODE -ne 0 -or $line -notmatch '\Aspectrum-canvas \S+ \((.+)\)\z') { throw "The binary did not report a version ('$line')." }
    $reported = $Matches[1]
    if ($buildId -and $reported -cne $buildId) { throw "The binary reports build '$reported', expected '$buildId'." }
    $buildId = $reported
}
if (-not $buildId) { $buildId = 'unknown (not asked; use -CheckVersion with a build that has the version command)' }
$short = $hash.Substring(0, 12)
$target = Join-Path (Join-Path $root $short) 'spectrum-canvas.exe'
Write-Host "Source: $Source"
Write-Host "SHA-256: $hash"
Write-Host "Build: $buildId"
$exists = Test-Path -LiteralPath $target -PathType Leaf
Write-Host "Would $(if ($exists) { 'keep the existing verified copy at' } else { 'install to' }) $target"
if ($current -and $current.sha256 -ceq $hash) { Write-Host 'This build is already the current one.' }
Write-Host "Would point current.json$(if ($shortcutPath) { " and the shortcut $shortcutPath" }) at it."
if ($running.Count -gt 0) { Write-Host 'The running Canvas keeps running its old build; restart it from the shortcut when ready.' }
if (-not $Apply) { Write-Host 'Inspection only; nothing was changed.'; return }
if (-not $ExpectedSha256 -and -not $Build -and $PSBoundParameters.ContainsKey('Source')) { throw 'Applying a -Source binary needs -ExpectedSha256 (the hash shown above, if you trust this file).' }

# --- Apply -----------------------------------------------------------------------------
New-Item -ItemType Directory -Path $root -Force | Out-Null
if ($exists) {
    if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $hash) { throw 'The existing install directory does not match its hash; refusing to overwrite it.' }
} else {
    $staging = Join-Path $root (".staging-" + [Guid]::NewGuid().ToString('N'))
    New-Item -ItemType Directory -Path $staging | Out-Null
    try {
        $staged = Join-Path $staging 'spectrum-canvas.exe'
        Copy-Item -LiteralPath $Source -Destination $staged
        if ((Get-FileHash -LiteralPath $staged -Algorithm SHA256).Hash -ne $hash) { throw 'Copied binary hash mismatch.' }
        $record = [ordered]@{ sha256 = $hash; build = $buildId; installed = (Get-Date).ToUniversalTime().ToString('o') }
        [IO.File]::WriteAllText((Join-Path $staging 'install.json'), (($record | ConvertTo-Json) + "`n"), (New-Object Text.UTF8Encoding $false))
        Move-Item -LiteralPath $staging -Destination (Join-Path $root $short)
    } finally {
        if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Recurse -Force }
    }
    if ((Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash -ne $hash) { throw 'Installed binary hash mismatch.' }
}

# The pointer: written next to the target and renamed over the old one.
$pointer = [ordered]@{ path = $target; sha256 = $hash; build = $buildId; updated = (Get-Date).ToUniversalTime().ToString('o') }
$tmpPointer = Join-Path $root ("current.json." + [Guid]::NewGuid().ToString('N') + '.tmp')
[IO.File]::WriteAllText($tmpPointer, (($pointer | ConvertTo-Json) + "`n"), (New-Object Text.UTF8Encoding $false))
Move-Item -LiteralPath $tmpPointer -Destination (Join-Path $root 'current.json') -Force

if ($shortcutPath) {
    New-Item -ItemType Directory -Path (Split-Path -Parent $shortcutPath) -Force | Out-Null
    $shell = New-Object -ComObject WScript.Shell
    try {
        $link = $shell.CreateShortcut($shortcutPath)
        $link.TargetPath = $target
        $link.WorkingDirectory = Split-Path -Parent $target
        $link.Description = "Spectrum Canvas $buildId"
        $link.Save()
    } finally { [void] [Runtime.InteropServices.Marshal]::ReleaseComObject($shell) }
}
Write-Host "Canvas installed: $target"
if ($running.Count -gt 0) { Write-Host 'A Canvas was running and was left alone; the next start from the shortcut uses the new build.' }
