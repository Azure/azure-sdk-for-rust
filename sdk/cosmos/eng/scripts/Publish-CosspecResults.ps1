# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

param(
  [Parameter(Mandatory)]
  [string] $OutputDirectory
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version 2.0
. ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))

$metadata = Invoke-LoggedCommand 'cargo metadata --no-deps --format-version 1' -ExecutePath $RepoRoot |
  ConvertFrom-Json -AsHashtable
if (!$metadata.ContainsKey('target_directory') -or !$metadata.target_directory) {
  throw 'Cargo metadata did not provide a target directory.'
}
$targetDirectory = $metadata.target_directory
if (!(Test-Path -LiteralPath $targetDirectory -PathType Container)) {
  Write-Host 'Skipping cosspec artifact publication because no target directory exists.'
  return
}

# Cross-compilation puts results beneath the target triple rather than the target root.
$roots = @($targetDirectory) + @(Get-ChildItem -LiteralPath $targetDirectory -Directory | ForEach-Object FullName)
$found = $false
foreach ($root in $roots) {
  $results = [System.IO.Path]::Combine($root, 'cosspec-results')
  if (!(Test-Path -LiteralPath $results -PathType Container) -or
    !(Get-ChildItem -LiteralPath $results -File -Recurse | Select-Object -First 1)) {
    continue
  }
  $relativePath = [System.IO.Path]::GetRelativePath($targetDirectory, $results)
  $destination = [System.IO.Path]::Combine($OutputDirectory, $relativePath)
  New-Item -ItemType Directory -Force ([System.IO.Path]::GetDirectoryName($destination)) | Out-Null
  Copy-Item -LiteralPath $results -Destination $destination -Recurse -Force
  Write-Host "Staged cosspec diagnostics from $results"
  $found = $true
}

if ($found) {
  $archive = "$OutputDirectory.zip"
  Compress-Archive -LiteralPath $OutputDirectory -DestinationPath $archive -Force
  $artifactName = "cosspec-results-$($env:SYSTEM_JOBID)-$($env:SYSTEM_JOBATTEMPT)"
  Write-Host "##vso[artifact.upload containerfolder=$artifactName;artifactname=$artifactName;]$archive"
}
else {
  Write-Host 'Skipping cosspec artifact publication because no results were produced.'
}
