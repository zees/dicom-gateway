#Requires -RunAsAdministrator

<#
.SYNOPSIS
    Installs a DICOM Gateway configuration as a Windows service.

.DESCRIPTION
    A thin wrapper around `dicom-gateway service install`, which holds the
    actual platform logic. Prefer calling that directly:

        dicom-gateway.exe --config gateway.toml service install --scope system

    One service is installed per configuration file, named
    DicomGateway$<stem>, so several instances can run side by side. Services
    run in place: the registered image path points at the binary and the .toml
    where they already are, and logs\ stays next to the config.

    Windows has no user-scope services, so system scope (and therefore an
    elevated prompt) is the only option.

.PARAMETER ConfigPath
    Configuration file. Defaults to config.toml beside this script.

.PARAMETER BinaryPath
    dicom-gateway.exe. Defaults to the copy beside this script.

.PARAMETER Manual
    Install without enabling automatic start at boot.

.EXAMPLE
    .\install-service.ps1
    .\install-service.ps1 -ConfigPath C:\DicomGateway\gateway.toml
#>

param(
    [string]$ConfigPath = (Join-Path $PSScriptRoot "config.toml"),
    [string]$BinaryPath = (Join-Path $PSScriptRoot "dicom-gateway.exe"),
    [switch]$Manual
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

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

$Instance = [System.IO.Path]::GetFileNameWithoutExtension($ConfigPath)
$ServiceName = "DicomGateway`$$Instance"

Write-Host "Binary  : $BinaryPath"
Write-Host "Config  : $ConfigPath"
Write-Host "Service : $ServiceName"

# ── Remove any existing installation ──────────────────────────────────────────

$existing = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($existing) {
    Write-Host "Existing service found — removing..."
    # `service uninstall` stops the service and waits for it before deleting,
    # which is what keeps a reinstall from hitting "marked for deletion".
    & $BinaryPath --config $ConfigPath service uninstall --scope system
    if ($LASTEXITCODE -ne 0) {
        Write-Error "Could not remove the existing service (exit code $LASTEXITCODE)."
        exit 1
    }
}

# ── Install ───────────────────────────────────────────────────────────────────

Write-Host "Installing service..."
$installArgs = @("--config", $ConfigPath, "service", "install", "--scope", "system")
if ($Manual) { $installArgs += "--manual" }

& $BinaryPath @installArgs
if ($LASTEXITCODE -ne 0) {
    Write-Error "Install failed (exit code $LASTEXITCODE)."
    exit 1
}

# ── Verify ────────────────────────────────────────────────────────────────────

Write-Host "Waiting $StartupDelay seconds..."
Start-Sleep -Seconds $StartupDelay

& $BinaryPath --config $ConfigPath service status --scope system

$svc = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
if ($svc -and $svc.Status -eq "Running") {
    Write-Host "Service '$ServiceName' is running." -ForegroundColor Green
} else {
    $state = if ($svc) { $svc.Status } else { "not installed" }
    $logDir = Join-Path (Split-Path -Parent $ConfigPath) "logs"
    Write-Error "Service '$ServiceName' is not running (status: $state). Check $logDir."
    exit 1
}
