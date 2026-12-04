# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore TEAMPROJECTID JOBNAME JOBATTEMPT artifactname

[CmdletBinding()]
param(
  [string] $ResultsDirectory = ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'target', 'cosspec-results'))
)

$ErrorActionPreference = 'Stop'
if (-not $env:SYSTEM_TEAMPROJECTID -and $env:TF_BUILD -ne 'true') {
  return
}
if (-not (Test-Path -LiteralPath $ResultsDirectory -PathType Container)) {
  Write-Host "No cosspec results found at '$ResultsDirectory'."
  return
}

$published = @($env:COSSPEC_PUBLISHED_RESULTS -split ';' | Where-Object { $_ })
foreach ($run in Get-ChildItem -LiteralPath $ResultsDirectory -Directory) {
  if ($run.Name -in $published -or
      -not (Get-ChildItem -LiteralPath $run.FullName -File -Recurse | Select-Object -First 1)) {
    continue
  }
  $artifact = "cosspec-results-$env:AGENT_JOBNAME-$env:SYSTEM_JOBATTEMPT-$($run.Name)" -replace '[^A-Za-z0-9_.-]', '_'
  Write-Host "Publishing cosspec results as '$artifact'."
  Write-Host "##vso[artifact.upload artifactname=$artifact]$($run.FullName)"
  $published += $run.Name
}

$env:COSSPEC_PUBLISHED_RESULTS = $published -join ';'
Write-Host "##vso[task.setvariable variable=COSSPEC_PUBLISHED_RESULTS]$env:COSSPEC_PUBLISHED_RESULTS"
