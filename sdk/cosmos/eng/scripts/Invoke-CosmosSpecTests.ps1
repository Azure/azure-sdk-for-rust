# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore TEAMPROJECTID

[CmdletBinding()]
param(
  [ValidateSet('inmemory', 'emulator', 'live')]
  [string] $Backend = 'inmemory'
)

$ErrorActionPreference = 'Stop'
. ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))

$global:LASTEXITCODE = 0
$repoRoot = (Resolve-Path ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..'))).Path
$inAzurePipelines = [bool]$env:SYSTEM_TEAMPROJECTID -or $env:TF_BUILD -eq 'true'
$harnessArgs = @()
if ($Backend -ne 'inmemory') {
  $configName = if ($Backend -eq 'live') { 'live-job.toml' } else { 'emulator-only.toml' }
  $config = ([System.IO.Path]::Combine($repoRoot, 'sdk', 'cosmos', 'cosspec', 'configs', $configName))
  $harnessArgs += @('--config', $config)
}
if ($env:COSSPEC_TEST_GROUPS) {
  foreach ($group in $env:COSSPEC_TEST_GROUPS.Split(',')) {
    $harnessArgs += @('--group', $group.Trim())
  }
}
if ($inAzurePipelines) {
  $harnessArgs += '--no-prune'
}

$quotedArgs = ($harnessArgs | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }) -join ' '
$testCommands = @(
  'cargo test -p cosspec --all-features --lib'
  'cargo test -p cosspec --all-features --doc'
  "cargo test -p cosspec --all-features --test spec -- $quotedArgs"
)
$testExitCode = 1
$emulatorScript = ([System.IO.Path]::Combine($repoRoot, 'sdk', 'cosmos', 'cosspec', 'pipelines', 'emulator.ps1'))
Push-Location $repoRoot
try {
  if ($Backend -eq 'emulator' -and $inAzurePipelines) {
    & $emulatorScript
  }
  foreach ($command in $testCommands) {
    Invoke-LoggedCommand $command -GroupOutput -DoNotExitOnFailedExitCode
    $testExitCode = $LASTEXITCODE
    if ($testExitCode -ne 0) {
      break
    }
  }
}
finally {
  Pop-Location
  try {
    & ([System.IO.Path]::Combine($PSScriptRoot, 'Publish-CosmosSpecResults.ps1'))
  }
  finally {
    if ($Backend -eq 'emulator' -and $inAzurePipelines -and $env:COSSPEC_EMULATOR_STARTED -eq 'true') {
      & $emulatorScript -Stop
    }
  }
}

if ($testExitCode -ne 0) {
  LogError "cosspec $Backend tests failed with exit code $testExitCode."
  exit $testExitCode
}
