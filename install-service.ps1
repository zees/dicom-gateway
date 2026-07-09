#Requires -RunAsAdministrator

<#
.SYNOPSIS
    Installs and starts the DicomGateway Windows service.

.PARAMETER ConfigPath
    Full path to the config.toml file.
    Defaults to config.toml in the same directory as this script.

.PARAMETER BinaryPath
    Full path to dicom-gateway.exe.
    Defaults to dicom-gateway.exe in the same directory as this script.

.EXAMPLE
    .\install-service.ps1
    .\install-service.ps1 -ConfigPath C:\DicomGateway\config.toml
#>

param(
    [string]$ConfigPath = (Join-Path $PSScriptRoot "config.toml"),
    [string]$BinaryPath = (Join-Path $PSScriptRoot "dicom-gateway.exe")
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$ServiceName = "DicomGateway"
$StartupDelay = 5   # seconds to wait before checking service health

# ── Validate inputs ───────────────────────────────────────────────────────────

if (-not (Test-Path $BinaryPath)) {
    Write-Error "Binary not found: $BinaryPath"
    exit 1
}

if (-not (Test-Path $ConfigPath)) {
    Write-Error "Config file not found: $ConfigPath"
    exit 1
}

Write-Host "Binary : $BinaryPath"
Write-Host "Config : $ConfigPath"

# ── Remove existing installation if present ───────────────────────────────────

$existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($existing) {
    Write-Host "Existing service found — removing..."
    if ($existing.Status -eq "Running") {
        & $BinaryPath stop | Out-Null
        Start-Sleep -Seconds 2
    }
    & $BinaryPath uninstall
    Start-Sleep -Seconds 1
}

# ── Install ───────────────────────────────────────────────────────────────────

Write-Host "Installing service..."
& $BinaryPath --config $ConfigPath install
if ($LASTEXITCODE -ne 0) {
    Write-Error "Install command failed (exit code $LASTEXITCODE)."
    exit 1
}

# ── Ensure Automatic start type ───────────────────────────────────────────────

Set-Service -Name $ServiceName -StartupType Automatic
Write-Host "Start type set to Automatic."

# ── Start the service ─────────────────────────────────────────────────────────

Write-Host "Starting service..."
Start-Service -Name $ServiceName
Write-Host "Waiting $StartupDelay seconds..."
Start-Sleep -Seconds $StartupDelay

# ── Verify the service is still running ───────────────────────────────────────

$svc = Get-Service -Name $ServiceName
if ($svc.Status -eq "Running") {
    Write-Host "Service '$ServiceName' is running." -ForegroundColor Green
} else {
    Write-Error "Service '$ServiceName' is not running (status: $($svc.Status)). Check the log file for details."
    exit 1
}
