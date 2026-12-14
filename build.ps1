#requires -Version 5.1
[CmdletBinding()]
param(
    [string] $ProjectDir = $PSScriptRoot
)

$ErrorActionPreference = 'Stop'
if ([string]::IsNullOrEmpty($ProjectDir)) {
    $ProjectDir = (Get-Location).Path
}

Push-Location -LiteralPath $ProjectDir
try {
    & cargo build --locked --release
    if ($LASTEXITCODE -ne 0) {
        throw "Cargo build failed (exit $LASTEXITCODE)."
    }

    $targetDir = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { 'target' }
    $built = Join-Path $targetDir 'release\JiahaoToolbox.exe'
    $outDir = Join-Path $ProjectDir 'publish'
    $outExe = Join-Path $outDir 'JiahaoToolbox.exe'
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
    Copy-Item -LiteralPath $built -Destination $outExe -Force

    $exe = Get-Item -LiteralPath $outExe
    $sha256 = (Get-FileHash -LiteralPath $outExe -Algorithm SHA256).Hash
    Write-Host "Output   $($exe.FullName)"
    Write-Host "Bytes    $($exe.Length)"
    Write-Host "SHA-256  $sha256"
}
finally {
    Pop-Location
}
