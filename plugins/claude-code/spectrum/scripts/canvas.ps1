#requires -Version 5.1
# Opens Spectrum Canvas on one window, after the same check of the programs that the
# MCP server gets. -Title is a part of the window's title that only it has.
param([Parameter(Mandatory = $true)][string] $Title)
$ErrorActionPreference = 'Stop'
$folder = & powershell -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $PSScriptRoot 'fetch.ps1')
if ($LASTEXITCODE -ne 0 -or -not $folder) { exit 1 }
$exe = Join-Path (Split-Path -Parent $PSScriptRoot) "bin\$folder\spectrum-canvas.exe"
# Start-Process joins its arguments without quoting them.
$target = '"window:' + ($Title -replace '"', '') + '"'
Start-Process -FilePath $exe -ArgumentList '--observe', $target
