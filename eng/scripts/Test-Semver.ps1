#!/usr/bin/env pwsh

# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = "none")]
param(
  [Parameter(ParameterSetName = 'Named')]
  [Alias('PackageNames')]
  [string[]]$PackageName,
  [Parameter(ParameterSetName = 'ManifestDir')]
  [string[]]$ManifestDir,
  [Parameter(ParameterSetName = 'PackageInfo')]
  [string]$PackageInfoDirectory,
  [string]$Toolchain = 'stable',
  [switch]$IgnoreCgManifestVersion
)

. ([System.IO.Path]::Combine($PSScriptRoot, '..', 'common', 'scripts', 'common.ps1'))
. ([System.IO.Path]::Combine($PSScriptRoot, 'shared', 'common.ps1'))

$resolvedToolchain = Get-ResolvedRustToolchain -Toolchain $Toolchain

function Get-OutputPackages($workspacePackages) {
  switch ($PSCmdlet.ParameterSetName) {
    'Named' {
      Write-Verbose 'Getting named packages from workspace'
      return Get-CargoSelectedPackages -PackageName $PackageName
    }

    'ManifestDir' {
      Write-Verbose 'Getting packages from manifest directories'
      return Get-CargoSelectedPackages -ManifestDir $ManifestDir
    }

    'PackageInfo' {
      Write-Verbose "Getting packages from $PackageInfoDirectory"
      return Get-CargoSelectedPackages -PackageInfoDirectory $PackageInfoDirectory
    }

    default {
      Write-Verbose 'Getting all workspace packages'
      return $workspacePackages
    }
  }
}

function Get-BaselineVersion($package) {
  $prefix = "$($package.name)@"
  $currentVersion = [AzureEngSemanticVersion]::ParseVersionString($package.version)
  if (!$currentVersion) {
    LogError "Package '$($package.name)' has invalid version '$($package.version)'"
    exit 1
  }

  $tags = @(Invoke-LoggedCommand "git tag -l '$prefix*'" -ExecutePath $RepoRoot)
  $latestVersion = $null
  $latestStableVersion = $null

  foreach ($tag in $tags) {
    $version = [AzureEngSemanticVersion]::ParseVersionString($tag.Substring($prefix.Length))
    if (!$version -or $version.CompareTo($currentVersion) -gt 0) {
      continue
    }

    if (!$latestVersion -or $version.CompareTo($latestVersion) -gt 0) {
      $latestVersion = $version
    }

    if (
      !$version.PrereleaseLabel `
        -and (!$latestStableVersion -or $version.CompareTo($latestStableVersion) -gt 0)
    ) {
      $latestStableVersion = $version
    }
  }

  $baselineVersion = if ($latestStableVersion) { $latestStableVersion } else { $latestVersion }
  if ($baselineVersion) {
    return $baselineVersion.RawVersion
  }

  return $null
}

$packages = Get-CargoPackages
$outputPackages = @(Get-OutputPackages $packages | Where-Object { Test-CargoPackagePublishable $_ })
if (!$outputPackages) {
  Write-Host 'No publishable packages selected for SemVer comparison.'
  return
}

$versionParams = @()
if (!$IgnoreCgManifestVersion) {
  $versionParams = Get-VersionParamsFromCgManifest cargo-semver-checks
}

Invoke-LoggedCommand "cargo install cargo-semver-checks --locked $($versionParams -join ' ')" -GroupOutput

$packageExemptions = @{
  # cargo-semver-checks resolves the latest compatible transitive dependencies in generated
  # packages. fe2o3-amqp 0.14 and 0.18 fail to compile with tokio-util 0.7.20. The fix is
  # merged but not released or backported: https://github.com/minghuaw/fe2o3-amqp/pull/420.
  azure_core_amqp = 'its fe2o3-amqp dependency does not compile with the resolved tokio-util version'
  azure_messaging_eventhubs = 'its fe2o3-amqp dependency does not compile with the resolved tokio-util version'
  azure_messaging_eventhubs_checkpointstore_blob = 'its fe2o3-amqp dependency does not compile with the resolved tokio-util version'
}

$finalExitCode = 0
foreach ($package in $outputPackages) {
  $currentPackageName = $package.name

  if ($packageExemptions.ContainsKey($currentPackageName)) {
    LogWarning "Skipping $currentPackageName because $($packageExemptions[$currentPackageName])"
    continue
  }

  $manifestPath = $package.manifest_path
  $baselineVersion = Get-BaselineVersion $package
  if (!$baselineVersion) {
    LogWarning "$currentPackageName has not been published yet and will be ignored"
    continue
  }

  # Let Cargo authenticate and cache upstream releases before semver-checks reads the public index.
  Invoke-LoggedCommand "cargo +$resolvedToolchain info '$currentPackageName@$baselineVersion' --registry crates-io" -DoNotExitOnFailedExitCode -GroupOutput
  if ($LASTEXITCODE) {
    $finalExitCode = $finalExitCode -bor $LASTEXITCODE
    continue
  }

  $output = Invoke-LoggedCommand "cargo +$resolvedToolchain semver-checks --manifest-path '$manifestPath' --baseline-version '$baselineVersion'" -DoNotExitOnFailedExitCode -GroupOutput 2>&1
  if ($output -match 'error: no library targets found in package `(?<name>[\w_]+)`' -and $Matches['name'] -eq $currentPackageName) {
    LogWarning "$currentPackageName base version is a placeholder and will be ignored"
    continue
  }

  if ($output -match 'error: no crates with library targets selected') {
    LogWarning "$currentPackageName is not a lib crate and will be ignored"
    continue
  }

  $finalExitCode = $finalExitCode -bor $LASTEXITCODE
  $output | Write-Host
}

if ($finalExitCode) {
  LogError "SemVer checks failed"
  exit $finalExitCode
}

# Explicitly return 0, to clear LASTEXITCODE in case there were any failures that were ignored due to the above conditions
exit 0
