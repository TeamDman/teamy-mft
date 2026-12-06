param(
    [switch]$UpgradeService
)

$ErrorActionPreference = 'Stop'
$serviceName = 'teamy-mft-daemon'
$serviceExe = Join-Path $env:ProgramData 'teamy_mft\bin\teamy-mft.exe'

# The privileged daemon runs from the admin-owned copy, not from CARGO_HOME.
# Exclude it from the "running client" check so we never need to stop it just
# to update the unprivileged CLI.
$servicePid = $null
$service = Get-CimInstance Win32_Service -Filter "Name='$serviceName'" -ErrorAction SilentlyContinue
if ($service) {
    $servicePid = $service.ProcessId
}
$runningClients = @(Get-Process teamy-mft -ErrorAction SilentlyContinue | Where-Object {
        $_.Id -ne $servicePid -and (-not $_.Path -or $_.Path -ne $serviceExe)
    })
if ($runningClients.Count -gt 0) {
    Write-Warning "teamy-mft.exe clients are still running. Close any 'teamy-mft daemon logs -f' or query terminals before reinstalling."
    $runningClients | Select-Object Id, ProcessName, Path | Format-Table -AutoSize
    exit 1
}

$env:TEAMY_MFT_BUILD_UNIX_MS = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds().ToString()
cargo install --path . --force --frozen
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

if ($UpgradeService) {
    & teamy-mft service upgrade
    exit $LASTEXITCODE
}

# The unprivileged install only refreshed the CLI. If the daemon is reachable,
# compare its build metadata and point the user at the elevated upgrade path.
$status = @(& teamy-mft service status 2>$null)
$matching = $status | Select-String -Pattern '^machine-daemon-build-fully-matching=' | Select-Object -First 1
$serviceState = $status | Select-String -Pattern '^machine-service-state=' | Select-Object -First 1
$daemonNeedsUpgrade = ($matching -and $matching.Line.Trim() -eq 'machine-daemon-build-fully-matching=false') -or
    (-not $matching -and $serviceState -and $serviceState.Line.Trim() -eq 'machine-service-state=running')
if ($daemonNeedsUpgrade) {
    Write-Host "Run 'teamy-mft service upgrade' (elevated) or './install.ps1 -UpgradeService' to update the privileged daemon binary."
}
