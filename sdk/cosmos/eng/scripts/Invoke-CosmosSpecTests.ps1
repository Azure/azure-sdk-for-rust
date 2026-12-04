# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore TEAMPROJECTID

[CmdletBinding()]
param()

$ErrorActionPreference = 'Stop'
. ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))

$global:LASTEXITCODE = 0
$repoRoot = (Resolve-Path ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..'))).Path
$inAzurePipelines = [bool]$env:SYSTEM_TEAMPROJECTID -or $env:TF_BUILD -eq 'true'
$config = ([System.IO.Path]::Combine($repoRoot, 'sdk', 'cosmos', 'cosspec', 'configs', 'live-job.toml'))
$harnessArgs = @('--config', $config)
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
  & ([System.IO.Path]::Combine($PSScriptRoot, 'Publish-CosmosSpecResults.ps1'))
}

if ($testExitCode -ne 0) {
  LogError "cosspec live tests failed with exit code $testExitCode."
  exit $testExitCode
}
