#requires -Version 5.1
# Fetches this plugin's two programs from the GitHub release named in ..\release.json,
# and keeps each only if its SHA-256 is the one written there. Runs once, on first use.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$root = Split-Path -Parent $PSScriptRoot
$spec = Join-Path $root 'release.json'
if (-not (Test-Path -LiteralPath $spec)) {
    [Console]::Error.WriteLine('Spectrum: the programs are missing. In a source checkout run scripts\package-claude-plugin.ps1 -Build -Install.')
    exit 1
}
$release = Get-Content -LiteralPath $spec -Raw | ConvertFrom-Json
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
$bin = Join-Path $root 'bin'
New-Item -ItemType Directory -Force -Path $bin | Out-Null
foreach ($file in $release.files.PSObject.Properties) {
    $target = Join-Path $bin $file.Name
    if (Test-Path -LiteralPath $target) { continue }
    $partial = '{0}.partial-{1}' -f $target, $PID
    try {
        [Console]::Error.WriteLine("Spectrum: downloading $($file.Name) ($($release.tag))")
        Invoke-WebRequest -UseBasicParsing -Uri "$($release.base)/$($release.tag)/$($file.Name)" -OutFile $partial
        $got = (Get-FileHash -LiteralPath $partial -Algorithm SHA256).Hash
        if ($got -ne $file.Value) { throw "$($file.Name) does not match its published SHA-256; it was not kept." }
        # Another session may have finished the same download first.
        if (-not (Test-Path -LiteralPath $target)) { Move-Item -LiteralPath $partial -Destination $target }
    } catch {
        [Console]::Error.WriteLine("Spectrum: $($_.Exception.Message)")
        exit 1
    } finally {
        if (Test-Path -LiteralPath $partial) { Remove-Item -LiteralPath $partial -Force }
    }
}
