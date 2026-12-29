<#
.SYNOPSIS
    Install PGArbor CLI on Windows from GitHub Releases with SHA256SUMS verification.

.DESCRIPTION
    Downloads the Windows x64 archive and SHA256SUMS from GitHub Releases, verifies the
    SHA-256 digest strictly, extracts pgarbor.exe into -InstallDir, and optionally adds
    -InstallDir to the user PATH.

.EXAMPLE
    .\install.ps1 -Version v0.1.0-pre-alpha.5 -DryRun

.EXAMPLE
    .\install.ps1 -Version v0.1.0-pre-alpha.5 -InstallDir "$env:LOCALAPPDATA\Programs\pgarbor\bin"
#>
[CmdletBinding()]
param(
    [string]$Version = $(if ($env:PGARBOR_VERSION) { $env:PGARBOR_VERSION } else { "v0.1.0-pre-alpha.5" }),
    [string]$InstallDir = $(
        if ($env:PGARBOR_INSTALL_DIR) {
            $env:PGARBOR_INSTALL_DIR
        } elseif ($env:LOCALAPPDATA) {
            Join-Path $env:LOCALAPPDATA "Programs\pgarbor\bin"
        } elseif ($HOME) {
            Join-Path $HOME ".local/bin"
        } else {
            ""
        }
    ),
    [string]$Repo = $(if ($env:PGARBOR_REPO) { $env:PGARBOR_REPO } else { "alliecatowo/pgarbor" }),
    [switch]$DryRun,
    [switch]$NoPathUpdate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

# Ensure TLS 1.2 on Windows PowerShell 5.1.
if ($PSVersionTable.PSVersion.Major -lt 6) {
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
}

if (-not $InstallDir) {
    throw "Could not determine install directory; specify -InstallDir or PGARBOR_INSTALL_DIR"
}

if ($Repo -notmatch '^[A-Za-z0-9._-]+/[A-Za-z0-9._-]+$') {
    throw "Invalid repository name (expected owner/repo): $Repo"
}

$archRaw = if ($env:PROCESSOR_ARCHITEW6432) {
    $env:PROCESSOR_ARCHITEW6432
} elseif ($env:PROCESSOR_ARCHITECTURE) {
    $env:PROCESSOR_ARCHITECTURE
} else {
    [System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture.ToString()
}

switch ($archRaw.ToUpperInvariant()) {
    "AMD64" { $arch = "x64" }
    "X64"   { $arch = "x64" }
    "X86_64" { $arch = "x64" }
    default { throw "Unsupported Windows architecture: $archRaw (currently supported: x64)" }
}

$platform = "windows-$arch"
$asset = "pgarbor-$platform.zip"

function Resolve-PGArborTag {
    param([string]$RequestedVersion, [string]$Repository)
    if ($RequestedVersion -eq "latest") {
        $headers = @{
            "Accept" = "application/vnd.github+json"
            "User-Agent" = "pgarbor-installer"
        }
        $releases = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repository/releases?per_page=20" -Headers $headers
        $stable = @($releases | Where-Object { -not $_.draft -and -not $_.prerelease -and $_.tag_name })
        $candidates = if ($stable.Count -gt 0) { $stable } else { @($releases | Where-Object { -not $_.draft -and $_.tag_name }) }
        if ($candidates.Count -eq 0) {
            throw "No published releases found for $Repository"
        }
        $RequestedVersion = [string]$candidates[0].tag_name
    }
    $tag = if ($RequestedVersion.StartsWith("v")) { $RequestedVersion } else { "v$RequestedVersion" }
    if ($tag -notmatch '^v[A-Za-z0-9._+-]+$') {
        throw "Invalid version tag: $RequestedVersion"
    }
    return $tag
}

function Get-ExpectedSha256 {
    param([string]$SumsPath, [string]$TargetName)
    $matchesList = New-Object System.Collections.Generic.List[string]
    foreach ($rawLine in Get-Content -LiteralPath $SumsPath -Encoding UTF8) {
        $line = $rawLine.Trim()
        if (-not $line -or $line.StartsWith("#")) { continue }
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$') {
            $digest = $Matches[1].ToLowerInvariant()
            $name = $Matches[2].Trim()
            if ($name.StartsWith("./")) { $name = $name.Substring(2) }
            if ($name -eq $TargetName) {
                if (-not $matchesList.Contains($digest)) {
                    $matchesList.Add($digest)
                }
            }
        }
    }
    if ($matchesList.Count -eq 0) {
        throw "Asset '$TargetName' not found in SHA256SUMS"
    }
    if ($matchesList.Count -gt 1) {
        throw "Conflicting SHA256SUMS entries found for '$TargetName'"
    }
    return $matchesList[0]
}

$tag = if ($DryRun -and $Version -eq "latest") { "latest" } else { Resolve-PGArborTag -RequestedVersion $Version -Repository $Repo }
$baseUrl = "https://github.com/$Repo/releases/download/$tag"
$archiveUrl = "$baseUrl/$asset"
$sumsUrl = "$baseUrl/SHA256SUMS"

if ($DryRun) {
    Write-Host "PGArbor install (dry-run)"
    Write-Host "  repository:   $Repo"
    Write-Host "  version:      $tag"
    Write-Host "  platform:     $platform"
    Write-Host "  archive:      $archiveUrl"
    Write-Host "  checksums:    $sumsUrl"
    Write-Host "  install dir:  $InstallDir"
    return
}

$workDir = Join-Path ([System.IO.Path]::GetTempPath()) ("pgarbor-install-" + [Guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Path $workDir | Out-Null

try {
    $sumsPath = Join-Path $workDir "SHA256SUMS"
    $archivePath = Join-Path $workDir $asset
    $extractDir = Join-Path $workDir "extract"

    Write-Host "Downloading $asset ($tag)..."
    Invoke-WebRequest -Uri $sumsUrl -OutFile $sumsPath -UseBasicParsing
    Invoke-WebRequest -Uri $archiveUrl -OutFile $archivePath -UseBasicParsing

    $expected = Get-ExpectedSha256 -SumsPath $sumsPath -TargetName $asset
    $actual = (Get-FileHash -LiteralPath $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA256 mismatch for ${asset}: expected $expected, got $actual"
    }
    Write-Host "Verified SHA256: $actual"

    Expand-Archive -LiteralPath $archivePath -DestinationPath $extractDir -Force
    $binary = Get-ChildItem -Path $extractDir -Recurse -File -Filter "pgarbor.exe" | Select-Object -First 1
    if (-not $binary) {
        throw "Could not locate pgarbor.exe inside $asset"
    }

    if (-not (Test-Path -LiteralPath $InstallDir)) {
        New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
    }
    $destPath = Join-Path $InstallDir "pgarbor.exe"
    $tmpDest = Join-Path $InstallDir (".pgarbor.exe.tmp." + [Guid]::NewGuid().ToString("N"))
    try {
        Copy-Item -LiteralPath $binary.FullName -Destination $tmpDest -Force
        Move-Item -LiteralPath $tmpDest -Destination $destPath -Force
    } finally {
        if (Test-Path -LiteralPath $tmpDest) {
            Remove-Item -LiteralPath $tmpDest -Force -ErrorAction SilentlyContinue
        }
    }
    Write-Host "Installed PGArbor to $destPath"

    if (-not $NoPathUpdate) {
        $regKey = $null
        try {
            $regKey = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey("Environment", $true)
            if (-not $regKey) {
                $regKey = [Microsoft.Win32.Registry]::CurrentUser.CreateSubKey("Environment")
            }
            $valueKind = [Microsoft.Win32.RegistryValueKind]::ExpandString
            $rawPath = ""
            if ($regKey.GetValueNames() -contains "Path") {
                $valueKind = $regKey.GetValueKind("Path")
                $rawObj = $regKey.GetValue("Path", "", [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames)
                if ($null -ne $rawObj) { $rawPath = [string]$rawObj }
            }
            $entries = @()
            if ($rawPath) { $entries = @($rawPath.Split(";") | Where-Object { $_ }) }
            $targetNorm = [Environment]::ExpandEnvironmentVariables($InstallDir).TrimEnd("\")
            $alreadyPresent = $entries | Where-Object {
                $rawNorm = $_.TrimEnd("\")
                $expNorm = [Environment]::ExpandEnvironmentVariables($_).TrimEnd("\")
                ($rawNorm -ieq $InstallDir.TrimEnd("\")) -or ($expNorm -ieq $targetNorm)
            }
            if (-not $alreadyPresent) {
                $newPath = (@($entries) + $InstallDir) -join ";"
                $regKey.SetValue("Path", $newPath, $valueKind)
                Write-Host "Added $InstallDir to your User PATH (restart your terminal to pick it up)."
            }
        } finally {
            if ($regKey) { $regKey.Dispose() }
        }
    }
} finally {
    if (Test-Path -LiteralPath $workDir) {
        Remove-Item -LiteralPath $workDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
