#requires -Version 5.1
<#
Makes sure this plugin's two programs, and the licences of what is compiled into
them, are present and are the files named in ..\release.json, and prints the name of the folder under ..\bin that holds them.
The folder is named after the release and both hashes, so another release never
reuses these files. Every file is hashed on every call; anything missing or
different is downloaded again, and all of it checked before any is put in place.
One download runs at a time. Without a release.json (a package assembled from a
checkout) the programs in ..\bin itself are used as they are. Keep this file ASCII.
#>
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$names = 'spectrum.exe', 'spectrum-canvas.exe'
$root = Split-Path -Parent $PSScriptRoot
$bin = Join-Path $root 'bin'
$spec = Join-Path $root 'release.json'
function Say([string] $Text) { [Console]::Error.WriteLine("Spectrum: $Text") }

if (-not (Test-Path -LiteralPath $spec)) {
    foreach ($name in $names) {
        if (-not (Test-Path -LiteralPath (Join-Path $bin $name) -PathType Leaf)) {
            Say 'the programs are missing. In a source checkout run scripts\package-claude-plugin.ps1 -Build -Install.'
            exit 1
        }
    }
    '.'
    exit 0
}

$lock = $null
$staging = $null
try {
    $release = Get-Content -LiteralPath $spec -Raw | ConvertFrom-Json
    if ($release.tag -notmatch '^[A-Za-z0-9._-]+$') { throw 'release.json has an unusable tag.' }
    # The programs are not installed without their third-party licences.
    $programs = $names
    $names += 'THIRD_PARTY_LICENSES.txt'
    $want = @{}
    foreach ($name in $names) {
        $hash = [string] $release.files.$name
        if ($hash -notmatch '^[0-9A-Fa-f]{64}$') { throw "release.json has no SHA-256 for $name." }
        $want[$name] = $hash.ToUpperInvariant()
    }
    $key = '{0}-{1}-{2}' -f $release.tag, $want[$programs[0]].Substring(0, 12), $want[$programs[1]].Substring(0, 12)
    $dir = Join-Path $bin $key

    function Test-File([string] $Path, [string] $Hash) {
        try { return (Test-Path -LiteralPath $Path -PathType Leaf) -and (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash -eq $Hash }
        catch { return $false }
    }
    function Get-Wrong { @($names | Where-Object { -not (Test-File (Join-Path $dir $_) $want[$_]) }) }

    if (@(Get-Wrong).Count -eq 0) { $key; exit 0 }

    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    # The OS releases this handle if the process dies, so a killed install does not
    # leave the lock behind.
    $deadline = (Get-Date).AddSeconds(100)
    while (-not $lock) {
        try { $lock = [IO.File]::Open((Join-Path $bin '.install-lock'), 'OpenOrCreate', 'ReadWrite', 'None') }
        catch [IO.IOException] {
            if ((Get-Date) -gt $deadline) { throw 'another session has been installing Spectrum for too long; try again.' }
            Start-Sleep -Milliseconds 300
        }
    }
    # Whoever held the lock before us may have done all of it.
    $wrong = @(Get-Wrong)
    if ($wrong.Count -gt 0) {
        Get-ChildItem -LiteralPath $bin -Directory -Filter '.staging-*' -ErrorAction SilentlyContinue |
            Remove-Item -Recurse -Force -ErrorAction SilentlyContinue
        $staging = Join-Path $bin ('.staging-{0}' -f $PID)
        New-Item -ItemType Directory -Force -Path $staging | Out-Null
        [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12
        foreach ($name in $wrong) {
            $partial = Join-Path $staging $name
            for ($try = 1; ; $try++) {
                Say "downloading $name ($($release.tag))"
                try {
                    Invoke-WebRequest -UseBasicParsing -TimeoutSec 30 -Uri "$($release.base)/$($release.tag)/$name" -OutFile $partial
                    if (-not (Test-File $partial $want[$name])) { throw "$name does not match its published SHA-256; it was not kept." }
                    break
                } catch {
                    if ($try -ge 3) { throw }
                    Say "$($_.Exception.Message) Trying again."
                    Start-Sleep -Seconds $try
                }
            }
        }
        foreach ($name in $wrong) {
            $target = Join-Path $dir $name
            # Windows lets a running program be renamed but not overwritten.
            if (Test-Path -LiteralPath $target) {
                Move-Item -LiteralPath $target -Destination ('{0}.replaced-{1}' -f $target, [guid]::NewGuid().ToString('N'))
            }
            Move-Item -LiteralPath (Join-Path $staging $name) -Destination $target
        }
    }
    Get-ChildItem -LiteralPath $dir -Filter '*.replaced-*' -ErrorAction SilentlyContinue |
        ForEach-Object { try { Remove-Item -LiteralPath $_.FullName -Force } catch { } }
    $key
    exit 0
} catch {
    Say $_.Exception.Message
    exit 1
} finally {
    if ($staging -and (Test-Path -LiteralPath $staging)) { Remove-Item -LiteralPath $staging -Recurse -Force -ErrorAction SilentlyContinue }
    if ($lock) { $lock.Dispose() }
}
