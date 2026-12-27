param(
    [switch]$UpgradeService,
    [switch]$Sign,
    [switch]$SignedUpgradeService,
    [string]$ManifestPath,
    [UInt64]$UpdateSequence = 0,
    [switch]$PhoneCosign,
    [string]$PhoneCosignaturePath
)

$ErrorActionPreference = 'Stop'
$serviceName = 'teamy-mft-daemon'
$serviceExe = Join-Path $env:ProgramData 'teamy_mft\bin\teamy-mft.exe'

if ($UpgradeService -and $SignedUpgradeService) {
    Write-Error "Cannot combine -UpgradeService (elevated) and -SignedUpgradeService (unprivileged signed self-update)."
    exit 1
}

if (($PhoneCosign -or $PSBoundParameters.ContainsKey('PhoneCosignaturePath')) -and -not $SignedUpgradeService) {
    Write-Error "-PhoneCosign and -PhoneCosignaturePath require -SignedUpgradeService."
    exit 1
}

if ($PSBoundParameters.ContainsKey('PhoneCosignaturePath') -and [string]::IsNullOrWhiteSpace($PhoneCosignaturePath)) {
    Write-Error "-PhoneCosignaturePath must not be empty."
    exit 1
}

if (-not $PhoneCosign -and $PhoneCosignaturePath -and -not (Test-Path -LiteralPath $PhoneCosignaturePath)) {
    Write-Error "Phone co-signature file was not found at $PhoneCosignaturePath."
    exit 1
}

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

$buildUnixMs = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
$env:TEAMY_MFT_BUILD_UNIX_MS = $buildUnixMs.ToString()
cargo install --path . --force --frozen
if ($LASTEXITCODE -ne 0) {
    exit $LASTEXITCODE
}

if ($Sign -or $SignedUpgradeService) {
    $brokerCmd = Get-Command teamy-broker -ErrorAction SilentlyContinue
    if (-not $brokerCmd) {
        Write-Error "teamy-broker was not found on PATH. Install teamy-broker or omit -Sign / -SignedUpgradeService for standalone unsigned builds."
        exit 1
    }

    $installedCliExe = (Get-Command teamy-mft -ErrorAction Stop).Source

    if ($SignedUpgradeService) {
        $manifestOut = if ($ManifestPath) {
            $ManifestPath
        } else {
            Join-Path $env:TEMP "teamy-mft-update-$buildUnixMs.manifest.json"
        }
        $sequence = if ($UpdateSequence -gt 0) { $UpdateSequence } else { [UInt64]$buildUnixMs }
        $gitRevision = (git rev-parse --short HEAD).Trim()
        $cargoToml = Get-Content -Path (Join-Path $PSScriptRoot 'Cargo.toml') -Raw
        $versionMatch = [regex]::Match($cargoToml, '(?m)^version\s*=\s*"([^"]+)"')
        if (-not $versionMatch.Success) {
            Write-Error "Failed to parse package version from Cargo.toml."
            exit 1
        }
        $appVersion = $versionMatch.Groups[1].Value

        $brokerArgs = @(
            'sign',
            $installedCliExe,
            '--tier', 'privileged-service-update',
            '--target-app', $serviceName,
            '--purpose', "Sign teamy-mft-daemon update $appVersion ($gitRevision)",
            '--requesting-app', 'teamy-mft-install',
            '--target-service', $serviceName,
            '--app-version', $appVersion,
            '--git-revision', $gitRevision,
            '--build-unix-ms', $buildUnixMs.ToString(),
            '--update-sequence', $sequence.ToString(),
            '--manifest-out', $manifestOut
        )

        $cosigOut = $null
        if ($PhoneCosign) {
            $cosigOut = if ($PhoneCosignaturePath) {
                $PhoneCosignaturePath
            } else {
                Join-Path $env:TEMP "teamy-mft-update-$buildUnixMs.cosig.txt"
            }
            $brokerArgs += @('--phone-cosign', '--cosignature-out', $cosigOut)
        }

        & $brokerCmd.Source @brokerArgs
        if ($LASTEXITCODE -ne 0) {
            exit $LASTEXITCODE
        }
        if (-not (Test-Path -LiteralPath $manifestOut)) {
            Write-Error "teamy-broker sign did not produce manifest file at $manifestOut."
            exit 1
        }

        $upgradeArgs = @(
            'service', 'upgrade',
            '--signed',
            '--manifest', $manifestOut,
            '--candidate', $installedCliExe
        )
        if ($PhoneCosign) {
            if (-not (Test-Path -LiteralPath $cosigOut)) {
                Write-Error "teamy-broker sign did not produce phone co-signature file at $cosigOut."
                exit 1
            }
            $upgradeArgs += @('--phone-cosignature-file', $cosigOut)
        } elseif ($PhoneCosignaturePath) {
            $upgradeArgs += @('--phone-cosignature-file', $PhoneCosignaturePath)
        }

        & $installedCliExe @upgradeArgs
        exit $LASTEXITCODE
    }

    & $brokerCmd.Source sign `
        $installedCliExe `
        --tier app-code-signing `
        --target-app teamy-mft `
        --purpose "Sign teamy-mft CLI binary" `
        --requesting-app teamy-mft-install
    if ($LASTEXITCODE -ne 0) {
        exit $LASTEXITCODE
    }
}

if ($UpgradeService) {
    & teamy-mft service upgrade
    exit $LASTEXITCODE
}

# The unprivileged install only refreshed the CLI. If the daemon is reachable,
# compare its build metadata and point the user at the elevated or signed upgrade path.
$status = @(& teamy-mft service status 2>$null)
$matching = $status | Select-String -Pattern '^machine-daemon-build-fully-matching=' | Select-Object -First 1
$serviceState = $status | Select-String -Pattern '^machine-service-state=' | Select-Object -First 1
$pinnedSigner = $status | Select-String -Pattern '^machine-signed-update-pinned-signer=' | Select-Object -First 1
$phoneCosignerPinned = $status | Select-String -Pattern '^machine-signed-update-phone-cosigner-pinned=true$' | Select-Object -First 1
$daemonNeedsUpgrade = ($matching -and $matching.Line.Trim() -eq 'machine-daemon-build-fully-matching=false') -or
    (-not $matching -and $serviceState -and $serviceState.Line.Trim() -eq 'machine-service-state=running')
if ($daemonNeedsUpgrade) {
    if ($pinnedSigner -and $phoneCosignerPinned) {
        Write-Host "Run './install.ps1 -SignedUpgradeService -PhoneCosign' (unprivileged phone co-signed update) or 'teamy-mft service upgrade' (elevated) to update the privileged daemon binary."
    } elseif ($pinnedSigner) {
        Write-Host "Run './install.ps1 -SignedUpgradeService' (unprivileged signed update) or 'teamy-mft service upgrade' (elevated) to update the privileged daemon binary."
    } else {
        Write-Host "Run 'teamy-mft service upgrade' (elevated) or './install.ps1 -UpgradeService' to update the privileged daemon binary."
    }
}
