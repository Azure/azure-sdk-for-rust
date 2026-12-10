# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore TEAMPROJECTID HOMEDIRECTORY

# Load common ES scripts
. "$PSScriptRoot\..\..\..\..\eng\common\scripts\common.ps1"
. ([System.IO.Path]::Combine($PSScriptRoot, 'CosmosSpecConfig.ps1'))

& ([System.IO.Path]::Combine($PSScriptRoot, 'Publish-CosmosSpecResults.ps1'))

if ($env:COSSPEC_BACKEND -eq 'live') {
    return
}

$ShutdownTimeout = 30

if ($env:AZURE_COSMOS_EMULATOR_FLAVOR -in @('inmemory-v1', 'inmemory-v2')) {
    if ($env:AZURE_COSMOS_INMEMORY_EMULATOR_PID) {
        $hostProcess = Get-Process -Id ([int]$env:AZURE_COSMOS_INMEMORY_EMULATOR_PID) -ErrorAction SilentlyContinue
    }
    else {
        $hostProcess = $null
    }
    if ($hostProcess) {
        $hostProcess | Stop-Process -Force -ErrorAction SilentlyContinue
        $hostProcess | Wait-Process -Timeout 10 -ErrorAction SilentlyContinue
    }
    if ($env:AZURE_COSMOS_INMEMORY_RUN_DIRECTORY) {
        $ownershipMarker = ([System.IO.Path]::Combine(
            $env:AZURE_COSMOS_INMEMORY_RUN_DIRECTORY,
            '.azure-data-cosmos-emulator-run'))
        $ownedRunId = if (Test-Path -LiteralPath $ownershipMarker) {
            Get-Content -LiteralPath $ownershipMarker -Raw
        }
        if ($env:AZURE_COSMOS_INMEMORY_RUN_ID -and
            $ownedRunId -eq $env:AZURE_COSMOS_INMEMORY_RUN_ID) {
            Remove-Item `
                -LiteralPath $env:AZURE_COSMOS_INMEMORY_RUN_DIRECTORY `
                -Recurse `
                -Force `
                -ErrorAction SilentlyContinue
        }
        else {
            LogWarning "Refusing to delete unowned emulator run directory '$env:AZURE_COSMOS_INMEMORY_RUN_DIRECTORY'."
        }
    }
}

elseif ($env:AZURE_COSMOS_EMULATOR_FLAVOR -eq 'vnext') {
    . ([System.IO.Path]::Combine($PSScriptRoot, 'CosmosVNext.ps1'))
    Complete-CosmosVNext
    $env:AZURE_COSMOS_CONNECTION_STRING = $null
    $env:AZURE_COSMOS_EMULATOR_SERVER_CERT_VALIDATION_DISABLED = $null
}
elseif ($IsWindows) {
    $EmulatorPath = & "$PSScriptRoot\Get-CosmosEmulatorPath.ps1"
    if ($null -eq $EmulatorPath) {
        Write-Host "Unable to confirm Cosmos DB Emulator location, skipping shutdown."
    }
    else {
        Write-Host "Shutting down Cosmos DB Emulator at '$EmulatorPath'."
        & $EmulatorPath /shutdown

        Write-Host "Waiting up to ${ShutdownTimeout}s for Cosmos DB Emulator to shut down..."
        $deadline = [DateTimeOffset]::Now.AddSeconds($ShutdownTimeout)
        $emulatorDown = $false
        while ([DateTimeOffset]::Now -lt $deadline) {
            # Check via /getstatus: exit code 3 means stopped.
            $statusProcess = Start-Process $EmulatorPath -ArgumentList "/getstatus" -PassThru -Wait
            if ($statusProcess.ExitCode -eq 3) {
                Write-Host "Cosmos DB Emulator has stopped (getstatus)."
                $emulatorDown = $true
                break
            }

            Start-Sleep -Seconds 2
        }

        if (-not $emulatorDown) {
            Write-Warning "Cosmos DB Emulator did not shut down within ${ShutdownTimeout} seconds."
        }
    }
}
elseif (Get-Command docker -ErrorAction SilentlyContinue) {
    $containerName = "cosmosdb-emulator-test"
    $containerStatus = docker ps -a --filter "name=$containerName" --format "{{.Status}}"
    if (-not $containerStatus) {
        Write-Host "No Cosmos DB Emulator container found, skipping cleanup."
    }
    else {
        Write-Host "Stopping and removing Cosmos DB Emulator container '$containerName'."
        Invoke-LoggedCommand "docker rm -f $containerName"

        Write-Host "Waiting up to ${ShutdownTimeout}s for Cosmos DB Emulator to shut down..."
        $deadline = [DateTimeOffset]::Now.AddSeconds($ShutdownTimeout)
        $emulatorDown = $false
        while ([DateTimeOffset]::Now -lt $deadline) {
            # Check whether the container is still present.
            $remaining = docker ps -a --filter "name=$containerName" --format "{{.Names}}"
            if (-not $remaining) {
                Write-Host "Cosmos DB Emulator container has been removed."
                $emulatorDown = $true
                break
            }

            Start-Sleep -Seconds 2
        }

        if (-not $emulatorDown) {
            Write-Warning "Cosmos DB Emulator did not shut down within ${ShutdownTimeout} seconds."
        }
    }
}
else {
    Write-Host "No Cosmos DB Emulator found to clean up."
}

# Clear env vars set by Test-Setup.ps1 so that subsequent packages in the same
# pipeline run get a clean environment and are not skipped by their own setup.
# Only clear AZURE_COSMOS_CONNECTION_STRING if it was set to "emulator" by
# Test-Setup.ps1. When the pipeline deploys a live Cosmos account, the connection
# string is injected as a pipeline variable and must survive across packages.
Write-Host "Clearing emulator environment variables."
if ($env:AZURE_COSMOS_CONNECTION_STRING -eq "emulator" -or
    $env:AZURE_COSMOS_EMULATOR_FLAVOR -in @('inmemory-v1', 'inmemory-v2')) {
    $env:AZURE_COSMOS_CONNECTION_STRING = $null
}
if ($env:AZURE_COSMOS_E2E_PROFILE -and
    $env:AZURE_COSMOS_EMULATOR_FLAVOR -in @('inmemory-v1', 'inmemory-v2')) {
    $env:AZURE_COSMOS_DEFAULT_CONSISTENCY = $null
}
$env:AZURE_COSMOS_TEST_MODE = $null
$env:AZURE_COSMOS_EMULATOR_HOST = $null
$env:AZURE_COSMOS_INMEMORY_EMULATOR_PID = $null
$env:AZURE_COSMOS_INMEMORY_MANAGEMENT_ENDPOINT = $null
$env:AZURE_COSMOS_INMEMORY_ACCOUNT_ENDPOINT = $null
$env:AZURE_COSMOS_INMEMORY_RUN_DIRECTORY = $null
$env:AZURE_COSMOS_INMEMORY_RUN_ID = $null
$env:AZURE_COSMOS_VNEXT_READY_FLAGS = $null
Clear-CosmosSpecEmulatorConfig
# Remove any --cfg=test_category="..." flag added by Test-Setup.ps1 or COSMOS_RUSTFLAGS.
# The next package's setup will re-add the correct flag from COSMOS_RUSTFLAGS
# (or from AZURE_COSMOS_EMULATOR_FLAVOR=vnext when running the vnext stage).
$env:RUSTFLAGS = $env:RUSTFLAGS -replace '\s*--cfg=test_category="[^"]*"', ''
# Also strip the cosmos_aad_supported marker cfg so the next package's setup
# starts from a clean slate.
$env:RUSTFLAGS = $env:RUSTFLAGS -replace '\s*--cfg=cosmos_aad_supported', ''
Write-Host "RUSTFLAGS after cleanup: $env:RUSTFLAGS"
