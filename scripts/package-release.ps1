#requires -Version 5.1
<#
.SYNOPSIS
Build a versioned, verifiable Spectrum package for Windows. It does not install,
register or start anything.
.DESCRIPTION
Builds `spectrum.exe` in release mode with a build identifier
(`<crate version>+g<commit>`), checks that the binary reports that identifier through
`spectrum version` and `spectrum diagnose` (neither captures, sends input or enumerates
windows), then writes a directory and a zip with `manifest.json` (version, build,
commit, toolchain, SHA-256 of each file) under target/package.

An integrating host such as Universe Desktop installs from the package by copying
`spectrum.exe` to a content-addressed path, as the managed updater does
(`%LOCALAPPDATA%\UniverseSpectrum\core\<first 12 hex of SHA-256>\spectrum.exe`), and
verifying the hash from the manifest. Provider registrations are never changed here.

Runs on Windows PowerShell 5.1 and PowerShell 7. Keep this file ASCII.
.EXAMPLE
powershell -NoProfile -File .\scripts\package-release.ps1
.EXAMPLE
powershell -NoProfile -File .\scripts\package-release.ps1 -AllowDirty -SkipBuild
#>
[CmdletBinding()]
param(
    [string] $OutputDirectory,
    # Use an existing target/release/spectrum.exe; it must already report this build.
    [switch] $SkipBuild,
    # Package uncommitted changes; the build identifier then ends in ".dirty".
    [switch] $AllowDirty
)
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) { throw 'This packaging script currently supports Windows only.' }
$repo = Split-Path -Parent $PSScriptRoot
if (-not $OutputDirectory) { $OutputDirectory = Join-Path $repo 'target/package' }

function Invoke-Native([string] $file, [string[]] $arguments) {
    $output = & $file @arguments
    if ($LASTEXITCODE -ne 0) { throw "$file $($arguments -join ' ') failed with exit code $LASTEXITCODE" }
    return $output
}

$commit = ([string] (Invoke-Native 'git' @('-C', $repo, 'rev-parse', 'HEAD'))).Trim()
if ($commit -notmatch '\A[0-9a-f]{40}\z') { throw 'Cannot read the commit.' }
$dirty = @(Invoke-Native 'git' @('-C', $repo, 'status', '--porcelain', '--untracked-files=no')).Count -gt 0
if ($dirty -and -not $AllowDirty) { throw 'The worktree has uncommitted changes; commit them or pass -AllowDirty.' }

$pkgid = ([string] (Invoke-Native 'cargo' @('pkgid', '--manifest-path', (Join-Path $repo 'Cargo.toml'), '-p', 'spectrum-cli'))).Trim()
$versionMatch = [regex]::Match($pkgid, '[@#]([0-9]+\.[0-9]+\.[0-9]+[0-9A-Za-z.+-]*)\z')
if (-not $versionMatch.Success) { throw "Cannot read the spectrum-cli version from '$pkgid'." }
$version = $versionMatch.Groups[1].Value
$build = "$version+g$($commit.Substring(0, 12))"
if ($dirty) { $build += '.dirty' }

$rustcInfo = @(Invoke-Native 'rustc' @('-vV'))
$hostLine = $rustcInfo | Where-Object { $_ -like 'host: *' } | Select-Object -First 1
if (-not $hostLine) { throw 'Cannot read the Rust host target.' }
$targetTriple = $hostLine.Substring(6).Trim()
$rustc = ([string] $rustcInfo[0]).Trim()

$binary = Join-Path $repo 'target/release/spectrum.exe'
if (-not $SkipBuild) {
    $previous = $env:SPECTRUM_BUILD_ID
    try {
        $env:SPECTRUM_BUILD_ID = $build
        Invoke-Native 'cargo' @('build', '--release', '--locked', '--manifest-path', (Join-Path $repo 'Cargo.toml'), '-p', 'spectrum-cli', '--bin', 'spectrum') | Out-Host
    } finally {
        $env:SPECTRUM_BUILD_ID = $previous
    }
}
if (-not (Test-Path -LiteralPath $binary -PathType Leaf)) { throw 'target/release/spectrum.exe is missing; build without -SkipBuild.' }

# The binary must identify itself as this build; these commands observe nothing.
$reported = ([string] (Invoke-Native $binary @('version'))).Trim()
$expected = "spectrum $version ($build)"
if ($reported -cne $expected) { throw "The binary reports '$reported', expected '$expected'." }
$diagnosis = (Invoke-Native $binary @('diagnose')) -join "`n" | ConvertFrom-Json
if ($diagnosis.build -cne $build -or $diagnosis.version -cne $version) { throw 'spectrum diagnose does not report this build.' }

$name = "spectrum-$build-$targetTriple"
$staging = Join-Path $OutputDirectory $name
$archive = Join-Path $OutputDirectory "$name.zip"
foreach ($path in @($staging, $archive, "$archive.sha256")) {
    if (Test-Path -LiteralPath $path) { throw "$path already exists; remove it or choose another -OutputDirectory." }
}
New-Item -ItemType Directory -Path $staging -Force | Out-Null
Copy-Item -LiteralPath $binary -Destination (Join-Path $staging 'spectrum.exe')
$hash = (Get-FileHash -LiteralPath (Join-Path $staging 'spectrum.exe') -Algorithm SHA256).Hash.ToLowerInvariant()
# A package without its licences is not written: the generator fails on a crate with no text.
Copy-Item -LiteralPath (Join-Path $repo 'LICENSE') -Destination (Join-Path $staging 'LICENSE')
try {
    Invoke-Native 'python' @('-I', (Join-Path $PSScriptRoot 'third-party-licenses.py'), $repo, (Join-Path $staging 'THIRD_PARTY_LICENSES.txt')) | Out-Host
} catch {
    Remove-Item -LiteralPath $staging -Recurse -Force
    throw
}
$files = @(foreach ($entry in 'spectrum.exe', 'LICENSE', 'THIRD_PARTY_LICENSES.txt') {
    $path = Join-Path $staging $entry
    [ordered]@{ path = $entry; sha256 = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant(); bytes = (Get-Item -LiteralPath $path).Length }
})
$manifest = [ordered]@{
    schema = 1
    name = 'spectrum'
    version = $version
    build = $build
    commit = $commit
    dirty = $dirty
    target = $targetTriple
    rustc = $rustc
    files = $files
    managed_path = "UniverseSpectrum/core/$($hash.Substring(0, 12).ToUpperInvariant())/spectrum.exe"
    entry_points = [ordered]@{ mcp = 'spectrum.exe mcp'; version = 'spectrum.exe version'; diagnose = 'spectrum.exe diagnose' }
    license = 'AGPL-3.0-only'
}
$json = $manifest | ConvertTo-Json -Depth 5
# UTF-8 without a byte order mark, in both PowerShell editions.
[IO.File]::WriteAllText((Join-Path $staging 'manifest.json'), $json + "`n", (New-Object Text.UTF8Encoding $false))
Compress-Archive -Path (Join-Path $staging '*') -DestinationPath $archive
$archiveHash = (Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash.ToLowerInvariant()
[IO.File]::WriteAllText("$archive.sha256", "$archiveHash  $name.zip`n", (New-Object Text.UTF8Encoding $false))
[ordered]@{ build = $build; directory = $staging; archive = $archive; archive_sha256 = $archiveHash; spectrum_sha256 = $hash } | ConvertTo-Json
