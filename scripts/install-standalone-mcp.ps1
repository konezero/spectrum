#requires -Version 7.0
<#
.SYNOPSIS
Build and register the standalone Spectrum MCP for Codex and Claude Code. Input is enabled by default.
.EXAMPLE
pwsh -File ./scripts/install-standalone-mcp.ps1 -Observe 'window:Calculator'
.EXAMPLE
pwsh -File ./scripts/install-standalone-mcp.ps1 -AllowInput:$false
#>
[CmdletBinding()]
param(
    [string] $Observe,
    [ValidateSet('Codex', 'Claude')]
    [string[]] $Target = @('Codex', 'Claude'),
    [switch] $SkipBuild,
    [switch] $AllowInput = $true,
    [switch] $DesktopScope,
    # Experimental full-display capture; masking has documented timing and coverage limits.
    [switch] $AllowDisplay
)

$ErrorActionPreference = 'Stop'
if (-not $IsWindows) { throw 'This installer currently supports Windows only.' }
if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is required.' }
if ($Observe -and $Observe -cnotmatch '\A(window:.+|pid:[0-9]+)\z') { throw 'Observe must be window:TITLE or pid:N.' }
if ($Observe -and $Observe.StartsWith('pid:', [System.StringComparison]::Ordinal)) {
    $parsedPid = [uint32] 0
    if (-not [uint32]::TryParse($Observe.Substring(4), [ref] $parsedPid)) {
        throw 'Observe PID must fit in an unsigned 32-bit integer.'
    }
}
if ($AllowDisplay -and (-not $DesktopScope -or $Observe)) { throw 'AllowDisplay requires DesktopScope without Observe.' }
$repo = Split-Path -Parent $PSScriptRoot

function Find-Exe([string] $name) {
    $found = Get-Command "$name.exe" -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $found) { throw "$name.exe was not found in PATH." }
    $found.Source
}

function Invoke-Exe([string] $exe, [string[]] $cliArgs, [int] $timeoutSeconds = 600) {
    $info = [System.Diagnostics.ProcessStartInfo]::new()
    $info.FileName = $exe
    $info.WorkingDirectory = $repo
    $info.UseShellExecute = $false
    $info.CreateNoWindow = $true
    $info.RedirectStandardOutput = $true
    $info.RedirectStandardError = $true
    $info.StandardOutputEncoding = [System.Text.Encoding]::UTF8
    $info.StandardErrorEncoding = [System.Text.Encoding]::UTF8
    foreach ($arg in $cliArgs) { [void] $info.ArgumentList.Add($arg) }
    $process = [System.Diagnostics.Process]::Start($info)
    try {
        $stdout = $process.StandardOutput.ReadToEndAsync()
        $stderr = $process.StandardError.ReadToEndAsync()
        if (-not $process.WaitForExit($timeoutSeconds * 1000)) {
            $process.Kill()
            throw "$exe timed out; only the direct process was stopped."
        }
        $outText = $stdout.GetAwaiter().GetResult()
        $errText = $stderr.GetAwaiter().GetResult()
        $maxChars = 20000
        [pscustomobject]@{
            ExitCode = $process.ExitCode
            Out = $outText.Substring(0, [Math]::Min($outText.Length, $maxChars))
            Err = $errText.Substring(0, [Math]::Min($errText.Length, $maxChars))
            Truncated = $outText.Length -gt $maxChars -or $errText.Length -gt $maxChars
        }
    } finally { $process.Dispose() }
}

$targets = @($Target | Select-Object -Unique)
$commands = @{}
foreach ($name in $targets) { $commands[$name] = Find-Exe ($name.ToLowerInvariant()) }
if (-not $SkipBuild) {
    $r = Invoke-Exe (Find-Exe 'cargo') @('build', '--release', '-p', 'spectrum-cli')
    if ($r.ExitCode -ne 0) { throw "Spectrum build failed: $($r.Err) $($r.Out)" }
}
$source = Join-Path $repo 'target/release/spectrum.exe'
if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Release binary not found: $source" }
$hash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
$installDir = Join-Path $env:LOCALAPPDATA ("UniverseSpectrum/core/{0}" -f $hash.Substring(0, 12))
$installed = Join-Path $installDir 'spectrum.exe'

# Inspect every provider before changing any registration. Never replace an existing
# server: the existing `spectrum` entry may still provide Canvas-only features.
foreach ($name in $targets) {
    $providerArgs = if ($name -eq 'Codex') { @('mcp', 'get', 'spectrum', '--json') } else { @('mcp', 'get', 'spectrum') }
    $r = Invoke-Exe $commands[$name] $providerArgs 30
    if ($r.Truncated) { throw "$name MCP configuration was truncated; nothing was registered." }
    if ($r.ExitCode -eq 0) { throw "$name already has a spectrum server. The existing registration was not changed." }
    $missing = if ($name -eq 'Codex') { ($r.Out + $r.Err) -match "No MCP server named 'spectrum' found" } else { ($r.Out + $r.Err) -match 'No MCP server named "spectrum"' }
    if (-not $missing) { throw "Cannot inspect $name MCP configuration: $($r.Err) $($r.Out)" }
}
New-Item -ItemType Directory -Path $installDir -Force | Out-Null
if (Test-Path -LiteralPath $installed) {
    if ((Get-FileHash -LiteralPath $installed -Algorithm SHA256).Hash -ne $hash) { throw 'Existing installed binary does not match the build.' }
} else { Copy-Item -LiteralPath $source -Destination $installed }
foreach ($name in $targets) {
    $providerArgs = if ($name -eq 'Codex') {
        @('mcp', 'add', 'spectrum', '--', $installed, 'mcp')
    } else {
        @('mcp', 'add', '--scope', 'user', '--transport', 'stdio', 'spectrum', '--', $installed, 'mcp')
    }
    if ($Observe) { $providerArgs += @('--observe', $Observe) }
    if ($DesktopScope) { $providerArgs += @('--scope', 'desktop') }
    if ($AllowInput) { $providerArgs += '--allow-input' }
    if ($AllowDisplay) { $providerArgs += '--allow-display' }
    $r = Invoke-Exe $commands[$name] $providerArgs 30
    if ($r.ExitCode -ne 0) { throw "$name registration failed; earlier registrations may have succeeded: $($r.Err) $($r.Out)" }
    Write-Host "$name : spectrum registered."
}
Write-Host "Spectrum core: $installed"
if ($AllowDisplay) { Write-Warning 'Display capture is experimental; privacy masking has timing and coverage limits. See docs/roadmap.md.' }
if ($DesktopScope) {
    Write-Host 'Start a new provider session. Select a task window before window observation or input.'
} elseif ($Observe) {
    Write-Host 'Start a new provider session. The startup-selected window is ready for observation.'
} else {
    Write-Host 'Start a new provider session. No window is preselected; call display_image for an overview of all connected displays.'
}
if ($AllowInput) {
    Write-Host 'MCP input is enabled in the startup options. Use -AllowInput:$false for a read-only registration.'
} else {
    Write-Host 'MCP input is disabled.'
}
