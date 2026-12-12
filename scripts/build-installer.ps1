#Requires -Version 5.1
<#
.SYNOPSIS
    Build the per-user Windows installer for Posthaste.

.DESCRIPTION
    Requires the target/dist-staging output of scripts/build-dist.ps1, adds the
    project LICENSE to that staging directory, resolves makensis, compiles
    resources/installer/posthaste.nsi with the package version, and writes
    dist/SHA256SUMS covering the portable archive and the installer.

    makensis is resolved from PATH, then a portable NSIS directory (NSIS_DIR,
    then D:\tools\nsis), then the default NSIS installation under
    %ProgramFiles(x86)%\NSIS. A portable copy is the official zip unpacked by
    hand, so it needs no administrator rights. The installer output replaces any
    earlier posthaste-*-windows-x86_64-setup.exe in dist.

.EXAMPLE
    pwsh scripts/build-installer.ps1
#>
[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$Root = Split-Path -Parent $PSScriptRoot
$Staging = Join-Path $Root 'target/dist-staging'
$Dist = Join-Path $Root 'dist'
$Icon = Join-Path $Root 'resources/icons/posthaste.ico'
$Nsi = Join-Path $Root 'resources/installer/posthaste.nsi'

function Resolve-Makensis {
    $command = Get-Command 'makensis' -ErrorAction SilentlyContinue
    if ($command) {
        return $command.Source
    }

    # A portable NSIS (the official zip unpacked by hand) needs no
    # administrator rights. NSIS_DIR names one anywhere; D:\tools\nsis is the
    # portable location used on the development machine.
    $candidates = @()
    foreach ($directory in @($env:NSIS_DIR, 'D:\tools\nsis')) {
        if ($directory) {
            $candidates += Join-Path $directory 'makensis.exe'
            $candidates += Join-Path $directory 'Bin/makensis.exe'
        }
    }
    if (${env:ProgramFiles(x86)}) {
        $candidates += Join-Path ${env:ProgramFiles(x86)} 'NSIS/makensis.exe'
    }
    if ($env:ProgramFiles) {
        $candidates += Join-Path $env:ProgramFiles 'NSIS/makensis.exe'
    }
    foreach ($candidate in $candidates) {
        if (Test-Path -LiteralPath $candidate) {
            return $candidate
        }
    }

    throw "Required command 'makensis' was not found on PATH, in NSIS_DIR, in D:\tools\nsis, or in %ProgramFiles(x86)%\NSIS. Install NSIS 3 (for example 'winget install NSIS.NSIS'), or unpack the official NSIS zip anywhere, set NSIS_DIR to that directory, and run again."
}

function Get-FourPartVersion {
    param([Parameter(Mandatory)][string]$Version)
    $core = ($Version -split '[-+]')[0]
    $parts = @(0, 0, 0, 0)
    $index = 0
    foreach ($part in $core.Split('.')) {
        if ($index -ge 4) {
            break
        }
        $value = 0
        if ([int]::TryParse($part, [ref]$value) -and $value -ge 0 -and $value -le 65535) {
            $parts[$index] = $value
        }
        $index++
    }
    return ($parts -join '.')
}

function Invoke-Native {
    param(
        [Parameter(Mandatory)][string]$Description,
        [Parameter(Mandatory)][scriptblock]$Command
    )
    & $Command
    if ($LASTEXITCODE -ne 0) {
        throw "$Description failed with exit code $LASTEXITCODE."
    }
}

Push-Location $Root
try {
    $makensis = Resolve-Makensis

    foreach ($name in @('posthaste.exe', 'README.md', 'OFL.txt')) {
        $path = Join-Path $Staging $name
        if (-not (Test-Path -LiteralPath $path)) {
            throw "$path does not exist. Run 'pwsh scripts/build-dist.ps1' first."
        }
    }
    $license = Join-Path $Root 'LICENSE'
    if (-not (Test-Path -LiteralPath $license)) {
        throw "$license does not exist."
    }
    if (-not (Test-Path -LiteralPath $Icon)) {
        throw "$Icon does not exist."
    }
    if (-not (Test-Path -LiteralPath $Nsi)) {
        throw "$Nsi does not exist."
    }

    # build-dist.ps1 stages the archive contents; the installer also ships the
    # project licence, so add it to the same staging directory before compiling.
    Copy-Item -LiteralPath $license -Destination (Join-Path $Staging 'LICENSE') -Force

    $metadata = cargo metadata --no-deps --format-version 1 | ConvertFrom-Json
    $package = $metadata.packages | Where-Object { $_.name -eq 'posthaste-app' } | Select-Object -First 1
    if (-not $package) {
        throw 'cargo metadata did not report a posthaste-app package.'
    }
    $version = $package.version
    $fileVersion = Get-FourPartVersion -Version $version

    New-Item -ItemType Directory -Force -Path $Dist | Out-Null
    $archive = Join-Path $Dist "posthaste-$version-windows-x86_64.zip"
    if (-not (Test-Path -LiteralPath $archive)) {
        throw "$archive does not exist. Run 'pwsh scripts/build-dist.ps1' first."
    }

    # A rebuild replaces prior output instead of accumulating stale installers.
    Get-ChildItem -Path $Dist -Filter 'posthaste-*-windows-x86_64-setup.exe' -File |
        Remove-Item -Force
    $sumFile = Join-Path $Dist 'SHA256SUMS'
    if (Test-Path -LiteralPath $sumFile) {
        Remove-Item -LiteralPath $sumFile -Force
    }

    $installer = Join-Path $Dist "posthaste-$version-windows-x86_64-setup.exe"
    $sourceDir = [System.IO.Path]::GetFullPath($Staging)
    $outputPath = [System.IO.Path]::GetFullPath($installer)
    $iconPath = [System.IO.Path]::GetFullPath($Icon)
    $nsiPath = [System.IO.Path]::GetFullPath($Nsi)
    Write-Host "Compiling the Posthaste $version installer with $makensis..."
    Invoke-Native -Description 'makensis' -Command {
        & $makensis `
            "/DVERSION=$version" `
            "/DFILE_VERSION=$fileVersion" `
            "/DSOURCE_DIR=$sourceDir" `
            "/DOUTPUT=$outputPath" `
            "/DICON=$iconPath" `
            $nsiPath
    }

    if (-not (Test-Path -LiteralPath $installer)) {
        throw "makensis finished but $installer does not exist."
    }

    $sums = foreach ($path in @($archive, $installer)) {
        $hash = (Get-FileHash -LiteralPath $path -Algorithm SHA256).Hash.ToLowerInvariant()
        "$hash  $(Split-Path -Leaf $path)"
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [System.IO.File]::WriteAllText($sumFile, (($sums -join "`n") + "`n"), $utf8NoBom)

    Write-Host "Created $installer"
    foreach ($line in $sums) {
        Write-Host "  $line"
    }
    Write-Host "  release checksums at $sumFile"
} finally {
    Pop-Location
}
