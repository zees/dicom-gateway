<#
.SYNOPSIS
    Removes DICOM Gateway services directly through the SCM.

.DESCRIPTION
    A fallback for when `dicom-gateway service uninstall` or the tray cannot
    remove a service. It talks to sc.exe only, so it needs no gateway binary
    and no working configuration, and it reports the SCM's own error codes
    rather than a wrapped message.

    Before deleting anything it prints, per service, the run state, the
    registered image path and the service object's own DACL (`sc sdshow`) —
    enough to tell an access-control problem from a stuck handle.

    About stuck handles: DeleteService only removes a service once the last
    open handle to it closes. While any process holds one — services.msc, the
    Services tab of Task Manager, or the DICOM Gateway tray, which polls
    `service status` every few seconds — the delete instead leaves the service
    "marked for deletion" (error 1072), and a reinstall under the same name
    fails until it clears. Quit those first, or pass -StopTray.

.PARAMETER Name
    Service names to remove. Defaults to every DicomGateway$* service.

.PARAMETER StopTray
    Stop dicom-gateway-tray.exe first, so its status polling cannot hold a
    handle open across the delete.

.PARAMETER Force
    Skip the confirmation prompt.

.PARAMETER NoElevate
    Fail instead of re-launching elevated. Useful in scripts.

.EXAMPLE
    .\uninstall-services.ps1
    .\uninstall-services.ps1 -StopTray -Force
    .\uninstall-services.ps1 -Name 'DicomGateway$gateway'
#>

param(
    [string[]]$Name,
    [switch]$StopTray,
    [switch]$Force,
    [switch]$NoElevate
)

Set-StrictMode -Version Latest
$ErrorActionPreference = "Stop"

$StopTimeout = 20   # seconds to wait for a service to reach Stopped

# What the SCM's exit codes mean here, in the operator's terms.
$Explain = @{
    0    = "removed"
    5    = "access denied - this process is not really elevated, or the service DACL denies DELETE (see its sdshow line above)"
    1060 = "no such service - already gone"
    1072 = "MARKED FOR DELETION - a handle is still open, so the removal is pending. Close services.msc / Task Manager's Services tab / the tray, then re-run"
    1051 = "another service depends on it"
}

# ── Elevation ─────────────────────────────────────────────────────────────────

function Test-Elevated {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    (New-Object Security.Principal.WindowsPrincipal($id)).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator)
}

if (-not (Test-Elevated)) {
    if ($NoElevate) {
        Write-Error "The SCM requires Administrator. Re-run elevated, or drop -NoElevate."
        exit 1
    }

    # -NoExit keeps the elevated window open: it is where the report and any
    # prompt appear, and this window cannot see either.
    # Both quotings matter: the deployment folder can contain spaces, and a
    # service name contains a `$` that the child shell would otherwise expand.
    $argv = @("-NoExit", "-ExecutionPolicy", "Bypass", "-File", ('"{0}"' -f $PSCommandPath))
    if ($Name)     { $argv += "-Name"; $argv += ($Name | ForEach-Object { "'{0}'" -f $_ }) }
    if ($StopTray) { $argv += "-StopTray" }
    if ($Force)    { $argv += "-Force" }

    Write-Host "Not elevated - asking for Administrator..." -ForegroundColor Yellow
    Start-Process -FilePath (Join-Path $PSHOME "powershell.exe") -Verb RunAs -ArgumentList $argv
    Write-Host "Continue in the elevated window."
    exit 0
}

$who = [Security.Principal.WindowsIdentity]::GetCurrent().Name
Write-Host "Elevated as $who" -ForegroundColor Green
Write-Host ""

# ── Find the services ─────────────────────────────────────────────────────────

if (-not $Name -or $Name.Count -eq 0) {
    $Name = @(
        Get-Service -Name 'DicomGateway$*' -ErrorAction SilentlyContinue |
            Select-Object -ExpandProperty Name
    )
}

if ($Name.Count -eq 0) {
    Write-Host "No DicomGateway services are installed - nothing to do."
    exit 0
}

# ── Report before touching anything ───────────────────────────────────────────

Write-Host "Services to remove" -ForegroundColor Cyan
Write-Host "------------------"
foreach ($svc in $Name) {
    $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
    if ($null -eq $s) {
        Write-Host "  $svc  (not installed)"
        continue
    }

    $cim = Get-CimInstance Win32_Service -Filter "Name='$svc'" -ErrorAction SilentlyContinue
    Write-Host "  $svc"
    Write-Host "      state   : $($s.Status)"
    if ($null -ne $cim) {
        Write-Host "      account : $($cim.StartName)"
        Write-Host "      image   : $($cim.PathName)"
    }
    # The service object's DACL. If a delete fails with 5 rather than 1072,
    # this is the line that says why.
    $sd = (@(& sc.exe sdshow $svc) -join " ").Trim()
    Write-Host "      dacl    : $sd"
}
Write-Host ""

# ── Anything that would hold a handle open ────────────────────────────────────

$tray = @(Get-Process -Name "dicom-gateway-tray" -ErrorAction SilentlyContinue)
if ($tray.Count -gt 0) {
    if ($StopTray) {
        Write-Host "Stopping the tray so its status polling cannot hold a handle open..." -ForegroundColor Yellow
        $tray | Stop-Process -Force -Confirm:$false
        Start-Sleep -Milliseconds 500
    } else {
        $pids = $tray.Id -join ", "
        Write-Warning "dicom-gateway-tray.exe is running (PID $pids). It polls service status, so a delete may land as 'marked for deletion' instead. Quit it, or re-run with -StopTray."
    }
}

$gw = @(Get-Process -Name "dicom-gateway" -ErrorAction SilentlyContinue)
if ($gw.Count -gt 0) {
    $pids = $gw.Id -join ", "
    Write-Warning "dicom-gateway.exe is running (PID $pids) - a hand-started instance, or a service the SCM has not finished stopping."
}

foreach ($p in @("mmc", "taskmgr")) {
    $open = @(Get-Process -Name $p -ErrorAction SilentlyContinue)
    if ($open.Count -gt 0) {
        Write-Warning "$p.exe is running. If it is showing services, it holds handles that defer the delete."
    }
}

# ── Confirm ───────────────────────────────────────────────────────────────────

if (-not $Force) {
    Write-Host ""
    $answer = Read-Host "Remove $($Name.Count) service(s)? [y/N]"
    if ($answer -notmatch '^(y|yes)$') {
        Write-Host "Cancelled."
        exit 0
    }
}

# ── Stop and delete ───────────────────────────────────────────────────────────

$results = @()

foreach ($svc in $Name) {
    Write-Host ""
    Write-Host "== $svc" -ForegroundColor Cyan

    $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
    if ($null -eq $s) {
        Write-Host "   not installed - skipping"
        $results += [pscustomobject]@{ Service = $svc; Code = 1060; Result = "was not installed" }
        continue
    }

    # Deleting a running service is what leaves it marked for deletion, so stop
    # it first and wait for the SCM to agree that it is stopped.
    if ($s.Status -ne "Stopped") {
        Write-Host "   stopping (currently $($s.Status))..."
        try {
            Stop-Service -Name $svc -Force -ErrorAction Stop
        } catch {
            Write-Warning "   Stop-Service failed: $($_.Exception.Message)"
            & sc.exe stop $svc | Out-Null
        }

        $deadline = (Get-Date).AddSeconds($StopTimeout)
        while ((Get-Date) -lt $deadline) {
            $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
            if ($null -eq $s -or $s.Status -eq "Stopped") { break }
            Start-Sleep -Milliseconds 250
        }

        $s = Get-Service -Name $svc -ErrorAction SilentlyContinue
        if ($null -ne $s -and $s.Status -ne "Stopped") {
            Write-Warning "   still $($s.Status) after ${StopTimeout}s - deleting anyway, which will defer to a handle close"
        } else {
            Write-Host "   stopped"
        }
    }

    $out = & sc.exe delete $svc
    $code = $LASTEXITCODE
    foreach ($line in $out) {
        if ("$line".Trim().Length -gt 0) { Write-Host "   $line" }
    }

    $meaning = "sc.exe exited $code"
    if ($Explain.ContainsKey($code)) { $meaning = $Explain[$code] }

    if ($code -eq 0) {
        Write-Host "   $meaning" -ForegroundColor Green
    } else {
        Write-Host "   $meaning" -ForegroundColor Red
    }

    $results += [pscustomobject]@{ Service = $svc; Code = $code; Result = $meaning }
}

# ── Verify ────────────────────────────────────────────────────────────────────

Write-Host ""
Write-Host "Verification" -ForegroundColor Cyan
Write-Host "------------"

$pending = 0
foreach ($svc in $Name) {
    $still = Get-Service -Name $svc -ErrorAction SilentlyContinue
    $key = Test-Path "HKLM:\SYSTEM\CurrentControlSet\Services\$svc"

    if ($null -eq $still -and -not $key) {
        Write-Host "  $svc  gone" -ForegroundColor Green
    } else {
        $pending++
        $what = @()
        if ($null -ne $still) { $what += "still listed by the SCM ($($still.Status))" }
        if ($key)             { $what += "registry key still present" }
        Write-Host "  $svc  $($what -join '; ')" -ForegroundColor Yellow
    }
}

Write-Host ""
$results | Format-Table -AutoSize

if ($pending -gt 0) {
    Write-Host "$pending service(s) did not go away." -ForegroundColor Yellow
    Write-Host "If the code was 1072 the removal is pending, not refused: close every window that"
    Write-Host "lists services (services.msc, Task Manager's Services tab, the tray), and it"
    Write-Host "completes when the last handle closes. A reboot always clears it."
    exit 1
}

Write-Host "All requested services removed." -ForegroundColor Green
exit 0
