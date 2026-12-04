# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore noexplorer noui enablepreview disableratelimiting getstatus

[CmdletBinding()]
param(
  [switch] $Stop
)

$ErrorActionPreference = 'Stop'
. ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))

if (-not $IsWindows) {
  throw 'The cosspec public-emulator job requires Windows.'
}
$global:LASTEXITCODE = 0
$findEmulator = ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'eng', 'scripts', 'Get-CosmosEmulatorPath.ps1'))
$emulator = & $findEmulator
if ($Stop) {
  if ($env:COSSPEC_EMULATOR_STARTED -ne 'true') {
    throw 'Refusing to stop an emulator not started by this job.'
  }
  if (-not $emulator) {
    throw 'The job-owned Cosmos DB Emulator executable was not found.'
  }
  Invoke-LoggedCommand "& `"$emulator`" /shutdown" -GroupOutput
  $env:COSSPEC_EMULATOR_STARTED = 'false'
  exit 0
}

$emulatorScript = ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'Cosmos-Emulator.ps1'))
if (-not $emulator) {
  & $emulatorScript -Stage Install
  $emulator = & $findEmulator
  if (-not $emulator) {
    throw 'Cosmos DB Emulator installation did not produce the expected executable.'
  }
}

Invoke-LoggedCommand "& `"$emulator`" /getstatus" -GroupOutput `
  -AllowedExitCodes @(1, 2, 3) -DoNotExitOnFailedExitCode
$status = $LASTEXITCODE
if ($status -eq 3) {
  $env:COSSPEC_EMULATOR_STARTED = 'true'
}
elseif ($status -notin @(1, 2)) {
  throw "Cosmos DB Emulator returned unexpected status $status."
}
& $emulatorScript -Stage Launch -Emulator $emulator `
  -StartParameters '/noexplorer /noui /enablepreview /disableratelimiting /consistency=Strong'

for ($attempt = 1; $attempt -le 30; $attempt++) {
  try {
    $response = Invoke-WebRequest -Uri 'https://localhost:8081/' -SkipCertificateCheck `
      -SkipHttpErrorCheck -TimeoutSec 5
  }
  catch [System.Net.Http.HttpRequestException], [System.Threading.Tasks.TaskCanceledException] {
    if ($attempt -eq 30) {
      throw 'Cosmos DB Emulator did not respond at https://localhost:8081/ before the readiness deadline.'
    }
    Start-Sleep -Seconds 5
    continue
  }
  if ([int]$response.StatusCode -lt 500) {
    Write-Host "Cosmos DB Emulator is ready (HTTP $([int]$response.StatusCode))."
    $global:LASTEXITCODE = 0
    exit 0
  }
  if ($attempt -eq 30) {
    throw "Cosmos DB Emulator readiness failed with HTTP $([int]$response.StatusCode)."
  }
  Start-Sleep -Seconds 5
}
