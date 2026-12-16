#requires -Version 5.1
<# Install the optional PP-OCRv5 OCR engine that Spectrum uses for secret masking
   (crates/spectrum-observe/src/ppocr). Opt-in: nothing runs unless you start this script
   with -Apply, and Spectrum uses the engine only when this directory exists (or
   SPECTRUM_OCR_ENGINE names one).

   What it puts in -Destination (default %LOCALAPPDATA%\UniverseSpectrum\ocr-engine):
   - onnxruntime.dll: ONNX Runtime 1.24.4 with the DirectML EP, MIT, from Microsoft's
     NuGet package Microsoft.ML.OnnxRuntime.DirectML 1.24.4 (package SHA-512 pinned
     below), with its LICENSE and ThirdPartyNotices.txt. DirectML.dll itself is NOT
     installed: Spectrum uses the copy Windows ships in System32 and refuses any other.
   - ch_PP-OCRv5_det_mobile.onnx, korean_PP-OCRv5_rec_mobile.onnx: PaddleOCR PP-OCRv5
     models, Apache-2.0, as RapidOCR 3.10.0 publishes them on ModelScope (SHA-256 pinned
     below and again in the product).

   -Source <dir>: take files already downloaded instead (the .nupkg and/or the two
   .onnx files); they are checked against the same hashes. Missing ones are downloaded.
   -OrtLibrary <path>: copy this onnxruntime.dll instead of the NuGet one. It is not
   hash-pinned; Spectrum still checks its version (1.21 to 1.30) when loading it.
   Without -Apply, prints what would be downloaded and written, and changes nothing.
   Runs on Windows PowerShell 5.1 and PowerShell 7. Keep this file ASCII. #>
[CmdletBinding()]
param(
    [string] $Destination,
    [string] $Source,
    [string] $OrtLibrary,
    [switch] $Apply
)
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT -or -not $env:LOCALAPPDATA) { throw 'Windows and LOCALAPPDATA are required.' }
if (-not $Destination) { $Destination = Join-Path $env:LOCALAPPDATA 'UniverseSpectrum\ocr-engine' }
$Destination = [IO.Path]::GetFullPath($Destination)

$nuget = @{
    Name = 'microsoft.ml.onnxruntime.directml.1.24.4.nupkg'
    Url = 'https://api.nuget.org/v3-flatcontainer/microsoft.ml.onnxruntime.directml/1.24.4/microsoft.ml.onnxruntime.directml.1.24.4.nupkg'
    # nuget.org catalog packageHash (SHA512, base64), 12,458,649 bytes.
    Sha512 = 'ZjOyv495vhfVXoTJp2utRyn8ir1TFIvCj0B9JP8QZGBXS0oFx+lY7ZCZqSdnVShQX6EtxYi2T3VOtYXcmBTV4A=='
}
$models = @(
    @{ Name = 'ch_PP-OCRv5_det_mobile.onnx'
       Url = 'https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/det/ch_PP-OCRv5_det_mobile.onnx'
       Sha256 = '4d97c44a20d30a81aad087d6a396b08f786c4635742afc391f6621f5c6ae78ae' },
    @{ Name = 'korean_PP-OCRv5_rec_mobile.onnx'
       Url = 'https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/rec/korean_PP-OCRv5_rec_mobile.onnx'
       Sha256 = 'cd6e2ea50f6943ca7271eb8c56a877a5a90720b7047fe9c41a2e541a25773c9b' }
)

function Get-Sha256Hex([string] $path) { (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant() }
function Get-Sha512Base64([string] $path) {
    $sha = [Security.Cryptography.SHA512]::Create()
    $stream = [IO.File]::OpenRead($path)
    try { return [Convert]::ToBase64String($sha.ComputeHash($stream)) } finally { $stream.Dispose(); $sha.Dispose() }
}
# A local copy from -Source, or $null.
function Get-SourceFile([string] $name) {
    if (-not $Source) { return $null }
    $candidate = Join-Path $Source $name
    if (Test-Path -LiteralPath $candidate -PathType Leaf) { return (Resolve-Path -LiteralPath $candidate).Path }
    return $null
}

$plan = New-Object Collections.Generic.List[string]
$ortFrom = if ($OrtLibrary) { "copy $OrtLibrary (not hash-pinned; version checked at load)" }
    elseif (Get-SourceFile $nuget.Name) { "extract from $(Get-SourceFile $nuget.Name) (SHA-512 checked)" }
    else { "download $($nuget.Url) (12.5 MB, SHA-512 checked), extract runtimes/win-x64/native/onnxruntime.dll" }
$plan.Add("onnxruntime.dll: $ortFrom")
foreach ($m in $models) {
    $local = Get-SourceFile $m.Name
    $from = if ($local) { "copy $local" } else { "download $($m.Url)" }
    $plan.Add("$($m.Name): $from (SHA-256 $($m.Sha256))")
}
Write-Output "Destination: $Destination"
$plan | ForEach-Object { Write-Output "  $_" }
if (-not $Apply) { Write-Output 'Nothing changed. Run again with -Apply to install.'; return }

if (Test-Path -LiteralPath (Join-Path $Destination 'DirectML.dll')) { throw "Remove $Destination\DirectML.dll first: Spectrum accepts only System32's DirectML.dll." }
$work = Join-Path ([IO.Path]::GetTempPath()) ("spectrum-ocr-engine-" + [Guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $work | Out-Null
try {
    function Get-Checked([hashtable] $item, [string] $algorithm) {
        $file = Get-SourceFile $item.Name
        if (-not $file) {
            $file = Join-Path $work $item.Name
            Write-Host "Downloading $($item.Url)"
            Invoke-WebRequest -Uri $item.Url -OutFile $file -UseBasicParsing
        }
        if ($algorithm -eq 'sha512') { $actual = Get-Sha512Base64 $file; $expected = $item.Sha512 }
        else { $actual = Get-Sha256Hex $file; $expected = $item.Sha256 }
        if ($actual -ne $expected) { throw "$($item.Name) does not match its pinned hash (expected $expected, got $actual)." }
        return $file
    }
    $staged = Join-Path $work 'staged'
    New-Item -ItemType Directory -Path $staged | Out-Null
    foreach ($m in $models) { Copy-Item -LiteralPath (Get-Checked $m 'sha256') -Destination (Join-Path $staged $m.Name) }
    if ($OrtLibrary) {
        Copy-Item -LiteralPath $OrtLibrary -Destination (Join-Path $staged 'onnxruntime.dll')
    } else {
        $package = Get-Checked $nuget 'sha512'
        Add-Type -AssemblyName System.IO.Compression.FileSystem
        $zip = [IO.Compression.ZipFile]::OpenRead($package)
        try {
            $wanted = @{ 'runtimes/win-x64/native/onnxruntime.dll' = 'onnxruntime.dll'; 'LICENSE' = 'LICENSE-onnxruntime.txt'; 'ThirdPartyNotices.txt' = 'ThirdPartyNotices-onnxruntime.txt' }
            foreach ($entry in $zip.Entries) {
                if ($wanted.ContainsKey($entry.FullName)) {
                    [IO.Compression.ZipFileExtensions]::ExtractToFile($entry, (Join-Path $staged $wanted[$entry.FullName]), $true)
                }
            }
        } finally { $zip.Dispose() }
        if (-not (Test-Path -LiteralPath (Join-Path $staged 'onnxruntime.dll'))) { throw 'The package has no runtimes/win-x64/native/onnxruntime.dll.' }
    }
    $readme = @(
        'Spectrum OCR engine (optional). Installed by scripts/install-ocr-engine.ps1.',
        'onnxruntime.dll: ONNX Runtime, MIT License, Copyright (c) Microsoft Corporation.',
        '  See LICENSE-onnxruntime.txt and ThirdPartyNotices-onnxruntime.txt when present.',
        'ch_PP-OCRv5_det_mobile.onnx, korean_PP-OCRv5_rec_mobile.onnx: PaddleOCR PP-OCRv5',
        '  models (PaddlePaddle Authors), Apache License 2.0, converted to ONNX by RapidOCR.',
        '  https://www.apache.org/licenses/LICENSE-2.0',
        'DirectML.dll is not part of this directory; Windows provides it.'
    )
    Set-Content -LiteralPath (Join-Path $staged 'README.txt') -Value $readme -Encoding ASCII
    New-Item -ItemType Directory -Force -Path $Destination | Out-Null
    Get-ChildItem -LiteralPath $staged | ForEach-Object { Copy-Item -LiteralPath $_.FullName -Destination (Join-Path $Destination $_.Name) -Force }
    Write-Output "Installed. Spectrum processes started from now on use it; set SPECTRUM_OCR_ENGINE=off to turn it off."
} finally {
    Remove-Item -LiteralPath $work -Recurse -Force -ErrorAction SilentlyContinue
}
