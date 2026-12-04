# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore TEAMPROJECTID JOBNAME JOBATTEMPT ARTIFACTSTAGINGDIRECTORY artifactname

[CmdletBinding()]
param(
  [ValidateSet('inmemory', 'emulator', 'live')]
  [string] $Backend = 'inmemory'
)

$ErrorActionPreference = 'Stop'
. ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))

$global:LASTEXITCODE = 0
$repoRoot = (Resolve-Path ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..'))).Path
$inAzurePipelines = [bool]$env:SYSTEM_TEAMPROJECTID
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
$resultsDir = $null
if ($inAzurePipelines -and $env:BUILD_ARTIFACTSTAGINGDIRECTORY) {
  $resultsDir = ([System.IO.Path]::Combine($env:BUILD_ARTIFACTSTAGINGDIRECTORY, 'cosspec-results'))
  $harnessArgs += @('--results-dir', $resultsDir)
}

$quotedArgs = ($harnessArgs | ForEach-Object { "'" + $_.Replace("'", "''") + "'" }) -join ' '
$testCommands = @(
  'cargo test -p cosspec --all-features --lib'
  'cargo test -p cosspec --all-features --doc'
  "cargo test -p cosspec --all-features --test spec -- $quotedArgs"
)
$testExitCode = 1
Push-Location $repoRoot
try {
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
  if ($inAzurePipelines -and $resultsDir -and (Test-Path $resultsDir)) {
    $leg = "$env:AGENT_JOBNAME-$env:SYSTEM_JOBATTEMPT" -replace '[^A-Za-z0-9_.-]', '_'
    Write-Host "Publishing cosspec results as 'cosspec-results-$leg'."
    Write-Host "##vso[artifact.upload artifactname=cosspec-results-$leg]$resultsDir"
  }
}

if ($testExitCode -ne 0) {
  LogError "cosspec $Backend tests failed with exit code $testExitCode."
  exit $testExitCode
}
