#requires -Version 7.0
<# Install the repository's local Spectrum skills without replacing existing skills. #>
[CmdletBinding()]
param(
    [ValidateSet('Codex', 'Claude')]
    [string[]] $Target = @('Codex', 'Claude')
)
$ErrorActionPreference = 'Stop'
if (-not $env:USERPROFILE) { throw 'USERPROFILE is required.' }
$repo = Split-Path -Parent $PSScriptRoot
$codexHome = if ($env:CODEX_HOME) { $env:CODEX_HOME } else { Join-Path $env:USERPROFILE '.codex' }
$claudeHome = if ($env:CLAUDE_CONFIG_DIR) { $env:CLAUDE_CONFIG_DIR } else { Join-Path $env:USERPROFILE '.claude' }
$homes = @{ Codex = $codexHome; Claude = $claudeHome }
$names = @('spectrum-computer', 'spectrum-design-qa')
$plan = [Collections.Generic.List[object]]::new()
foreach ($name in $names) {
    $sourceDir = Join-Path $repo "skills/$name"
    $source = Join-Path $sourceDir 'SKILL.md'
    if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing skill: $source" }
    $items = @(Get-ChildItem -LiteralPath $sourceDir -Force)
    if ($items.Count -ne 1 -or $items[0].Name -cne 'SKILL.md') { throw "Unexpected skill files in $sourceDir; installation needs review." }
    $hash = (Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash
    foreach ($provider in @($Target | Select-Object -Unique)) {
        $parent = Join-Path $homes[$provider] 'skills'
        $destination = Join-Path $parent $name
        if (Test-Path -LiteralPath $destination) {
            $existing = Get-Item -LiteralPath $destination -Force
            $file = Join-Path $destination 'SKILL.md'
            if (-not $existing.PSIsContainer -or ($existing.Attributes -band [IO.FileAttributes]::ReparsePoint) -or
                -not (Test-Path -LiteralPath $file -PathType Leaf) -or
                (Get-FileHash -LiteralPath $file -Algorithm SHA256).Hash -cne $hash) {
                throw "$provider skill $name already exists with different or unsupported content; nothing was installed."
            }
            $action = 'unchanged'
        } else { $action = 'install' }
        $plan.Add([pscustomobject]@{ Provider=$provider; Name=$name; Source=$source; Parent=$parent; Destination=$destination; Action=$action; Hash=$hash })
    }
}
foreach ($entry in $plan) {
    if ($entry.Action -eq 'install') {
        New-Item -ItemType Directory -Path $entry.Parent -Force | Out-Null
        New-Item -ItemType Directory -Path $entry.Destination -ErrorAction Stop | Out-Null
        Copy-Item -LiteralPath $entry.Source -Destination (Join-Path $entry.Destination 'SKILL.md') -ErrorAction Stop
        if ((Get-FileHash -LiteralPath (Join-Path $entry.Destination 'SKILL.md') -Algorithm SHA256).Hash -cne $entry.Hash) {
            throw "Installed skill hash mismatch at $($entry.Destination)."
        }
    }
    Write-Host "$($entry.Provider) : $($entry.Name) $($entry.Action)"
}
Write-Host 'Start a new provider session to discover newly installed skills. Skills do not grant Spectrum scope.'
