#requires -Version 7.0
<#
.SYNOPSIS
Build and register the local Spectrum MCP for Codex and/or Claude Code.
.EXAMPLE
pwsh -File ./scripts/install-mcp.ps1
.EXAMPLE
pwsh -File ./scripts/install-mcp.ps1 -Target Claude
#>
[CmdletBinding()]
param(
    [ValidateSet('Codex', 'Claude')]
    [string[]] $Target = @('Codex', 'Claude'),
    [switch] $SkipBuild
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
if (-not $IsWindows) { throw 'This installer currently supports Windows only.' }
if (-not $env:LOCALAPPDATA) { throw 'LOCALAPPDATA is required.' }

function Find-Exe([string] $name) {
    $found = Get-Command "$name.exe" -CommandType Application -ErrorAction SilentlyContinue | Select-Object -First 1
    if (-not $found) { throw "$name.exe was not found in PATH." }
    return $found.Source
}

# ArgumentList preserves each native argument, including paths containing spaces.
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
        return [pscustomobject]@{
            ExitCode = $process.ExitCode
            Out = $outText.Substring(0, [Math]::Min($outText.Length, $maxChars))
            Err = $errText.Substring(0, [Math]::Min($errText.Length, $maxChars))
            Truncated = $outText.Length -gt $maxChars -or $errText.Length -gt $maxChars
        }
    } finally { $process.Dispose() }
}

function Require-Success($result, [string] $what) {
    if ($result.ExitCode -ne 0) { throw "$what failed (exit $($result.ExitCode)): $($result.Err) $($result.Out)" }
}

$targets = @($Target | Select-Object -Unique)
$commands = @{}
foreach ($targetName in $targets) { $commands[$targetName] = Find-Exe ($targetName.ToLowerInvariant()) }

if (-not $SkipBuild) {
    $cargo = Find-Exe 'cargo'
    Write-Host 'Building the MCP and Canvas app (release)...'
    $r = Invoke-Exe $cargo @('build', '--release', '-p', 'canvas-client', '--target-dir', (Join-Path $repo 'target'))
    Require-Success $r 'canvas-client build'
    $r = Invoke-Exe $cargo @('build', '--release', '--manifest-path', (Join-Path $repo 'apps/canvas/Cargo.toml'), '--target-dir', (Join-Path $repo 'apps/canvas/target'))
    Require-Success $r 'Canvas build'
}

$client = Join-Path $repo 'target/release/canvas.exe'
$app = Join-Path $repo 'apps/canvas/target/release/spectrum-canvas.exe'
foreach ($source in @($client, $app)) {
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Release binary not found: $source" }
}
$clientHash = (Get-FileHash -LiteralPath $client -Algorithm SHA256).Hash
$appHash = (Get-FileHash -LiteralPath $app -Algorithm SHA256).Hash
$installDir = Join-Path $env:LOCALAPPDATA ("UniverseSpectrum/builds/{0}-{1}" -f $clientHash.Substring(0, 12), $appHash.Substring(0, 12))
New-Item -ItemType Directory -Path $installDir -Force | Out-Null
foreach ($source in @($client, $app)) {
    $destination = Join-Path $installDir (Split-Path -Leaf $source)
    if (Test-Path -LiteralPath $destination) {
        if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne (Get-FileHash -LiteralPath $destination -Algorithm SHA256).Hash) {
            throw "Existing file does not match the build: $destination"
        }
    } else { Copy-Item -LiteralPath $source -Destination $destination }
}
$installedClient = Join-Path $installDir 'canvas.exe'
$installedApp = Join-Path $installDir 'spectrum-canvas.exe'

foreach ($targetName in $targets) {
    $exe = $commands[$targetName]
    if ($targetName -eq 'Codex') {
        $r = Invoke-Exe $exe @('mcp', 'get', 'spectrum', '--json') 30
        if ($r.Truncated) { throw 'Codex MCP configuration output was truncated; no registration was changed.' }
        if ($r.ExitCode -eq 0) {
            $config = $r.Out | ConvertFrom-Json
            $existing = $config.transport.command
            $same = $config.enabled -and $config.transport.type -eq 'stdio' -and @($config.transport.args).Count -eq 1 -and $config.transport.args[0] -eq 'mcp' -and (Test-Path -LiteralPath $existing -PathType Leaf) -and (Get-FileHash -LiteralPath $existing -Algorithm SHA256).Hash -eq $clientHash
            if (-not $same) { throw 'Codex already has a different or disabled spectrum server. It was not changed; inspect with codex mcp get spectrum.' }
            Write-Host 'Codex: matching spectrum server already registered.'
        } elseif (($r.Out + $r.Err) -match "No MCP server named 'spectrum' found") {
            $r = Invoke-Exe $exe @('mcp', 'add', 'spectrum', '--', $installedClient, 'mcp') 30
            Require-Success $r 'Codex MCP registration'
            Write-Host 'Codex: spectrum registered.'
        } else { throw "Cannot inspect Codex MCP configuration: $($r.Err) $($r.Out)" }
    } else {
        $r = Invoke-Exe $exe @('mcp', 'get', 'spectrum') 30
        if ($r.Truncated) { throw 'Claude MCP configuration output was truncated; no registration was changed.' }
        if ($r.ExitCode -eq 0) {
            # Inspect the effective entry without replacing a local, project or user entry.
            $commandMatch = [regex]::Match($r.Out, '(?m)^\s*Command:\s*(.*?)\s*$')
            $existing = $commandMatch.Groups[1].Value.Trim()
            $same = $commandMatch.Success -and $r.Out -match '(?m)^\s*Scope:\s*User config\b' -and $r.Out -match '(?m)^\s*Type:\s*stdio\s*$' -and $r.Out -match '(?m)^\s*Args:\s*mcp\s*$' -and (Test-Path -LiteralPath $existing -PathType Leaf) -and (Get-FileHash -LiteralPath $existing -Algorithm SHA256).Hash -eq $clientHash
            if (-not $same) { throw 'Claude already has a different or non-user spectrum server. It was not changed; inspect with claude mcp get spectrum.' }
            Write-Host 'Claude: matching user spectrum server already registered.'
        } elseif (($r.Out + $r.Err) -match 'No MCP server named "spectrum"') {
            $r = Invoke-Exe $exe @('mcp', 'add', '--scope', 'user', '--transport', 'stdio', 'spectrum', '--', $installedClient, 'mcp') 30
            Require-Success $r 'Claude MCP registration'
            Write-Host 'Claude: spectrum registered for this user.'
        } else { throw "Cannot inspect Claude MCP configuration: $($r.Err) $($r.Out)" }
    }
}

Write-Host "Canvas app: $installedApp"
Write-Host 'Start the app with --provider none, select a window, then start a new Codex or Claude Code session.'
