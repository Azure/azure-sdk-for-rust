#!/usr/bin/env pwsh

# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

#Requires -Version 7.0
[CmdletBinding(DefaultParameterSetName = 'ManifestDir')]
param(
  [Parameter(Position = 0, ParameterSetName = 'ManifestDir')]
  [string[]] $ManifestDir,

  [string] $OutputPath,

  [Parameter(ParameterSetName = 'PackageName')]
  [alias('PackageNames')]
  [string[]] $PackageName,

  [Parameter(ParameterSetName = 'PackageInfo')]
  [string] $PackageInfoDirectory,

  [switch] $Release,
  # Temporary testing switch; may be removed in a future version.
  [switch] $APIReview,
  [switch] $NoVerify,
  [string] $OutBuildOrderFile
)

$ErrorActionPreference = 'Stop'

. ([System.IO.Path]::Combine($PSScriptRoot, '..', 'common', 'scripts', 'common.ps1'))
. ([System.IO.Path]::Combine($PSScriptRoot, 'shared', 'common.ps1'))

Write-Host @"
Packing crates with
    RUSTFLAGS: '${env:RUSTFLAGS}'
"@

[string[]] $script:manifestPath = Get-CargoManifestPaths `
  -PackageName $PackageName `
  -ManifestDir $ManifestDir `
  -PackageInfoDirectory $PackageInfoDirectory

function Get-PackagesToBuild() {
  $packages = Get-CargoPackages
  [string[]] $outputPackageNames = Get-OutputPackageNames $packages
  [array]$packagesToBuild = $packages | Where-Object { $outputPackageNames.Contains($_.name) }

  if ($Release) {
    return $packagesToBuild
  }

  # If not releasing, expand dependencies into list of packages to build
  $toProcess = $packagesToBuild
  while ($toProcess.Length -gt 0) {
    $package = $toProcess[0]
    $toProcess = $toProcess -ne $package

    foreach ($dependency in $package.UnreleasedDependencies) {
      if (
        (Test-CargoPackagePublishable $dependency) -and
        !$packagesToBuild.Contains($dependency) -and
        !$toProcess.Contains($dependency)
      ) {
        $packagesToBuild += $dependency
        $toProcess += $dependency
      }
    }
  }

  return $packagesToBuild
}

function Get-OutputPackageNames($packages) {
  $names = @()
  switch ($PSCmdlet.ParameterSetName) {
    # Falls through to default case if empty.
    { $ManifestDir } {
      LogDebug "Packing manifest(s) '$( $manifestPath -join "', '" )' and dependencies"
    }

    'PackageName' {
      LogDebug "Packing package(s) '$( $PackageName -join "', '" )' and dependencies"
    }

    'PackageInfo' {
      LogDebug "Packing packages from '$PackageInfoDirectory'"
    }

    default {
      LogDebug "Packing all packages in workspace"
      return $packages.Where({ Test-CargoPackagePublishable $_ }).name
    }
  }

  $names = (Get-CargoPackagesFromManifestPaths -ManifestPath $manifestPath -WorkspacePackages $packages).name

  foreach ($name in $names) {
    $package = $packages | Where-Object -Property name -EQ -Value $name | Select-Object -First 1
    if (-not $package) {
      LogError "Package '$name' is not in the workspace"
      exit 1
    }

    if (-not (Test-CargoPackagePublishable $package)) {
      LogError "Package '$name' has publish = false and cannot be packed for publishing"
      exit 1
    }
  }

  return $names
}

function New-ApiFile(
  $package,
  [string] $Format,
  [string] $OutputDirectory
) {
  $manifestPath = $package.manifest_path
  $generateApiManifestPath = [System.IO.Path]::Combine($RepoRoot, 'eng', 'tools', 'generate_api', 'Cargo.toml')
  $reviewArgument = $Format -eq 'markdown' ? ' --review' : ''
  $command = "cargo run --manifest-path `"$generateApiManifestPath`" -- --manifest-path `"$manifestPath`" --format $Format --output-dir `"$OutputDirectory`"$reviewArgument"
  Invoke-LoggedCommand $command -GroupOutput | Out-Host

  $fileName = switch ($Format) {
    'markdown' { 'api.md' }
    'apiview' { 'apiview.json' }
    default {
      LogError "Unsupported API output format '$Format'"
      exit 1
    }
  }

  return [System.IO.Path]::Combine($OutputDirectory, $fileName)
}

function Get-CratePath(
  $package,
  [bool] $ReleaseBuild
) {
  $crateFileName = "$($package.name)-$($package.version).crate"
  $rootCratePath = [System.IO.Path]::Combine($RepoRoot, "target", "package", $crateFileName)
  $tmpCratePath = [System.IO.Path]::Combine($RepoRoot, "target", "package", "tmp-crate", $crateFileName)
  $candidatePaths = if ($ReleaseBuild) {
    @($tmpCratePath, $rootCratePath)
  }
  else {
    @($rootCratePath, $tmpCratePath)
  }

  foreach ($candidatePath in $candidatePaths) {
    if (Test-Path -Path $candidatePath) {
      return $candidatePath
    }
  }

  LogError "Failed to find packaged crate for '$($package.name)'. Checked '$($candidatePaths -join "', '")'."
  exit 1
}

$originalLocation = Get-Location
try {
  Set-Location $RepoRoot

  [array]$packages = Get-PackagesToBuild
  $packageParams = if ($packages.Count -gt 1) {
    @('--manifest-path', ([System.IO.Path]::Combine($RepoRoot, 'Cargo.toml')))
  }
  else {
    @('--manifest-path', "'$($packages[0].manifest_path)'")
  }

  if ($packages.Count -gt 1) {
    foreach ($package in $packages) {
      $packageParams += '--package', $package.name
    }
  }

  if ($NoVerify) {
    $packageParams += '--no-verify'
  }

  # Some packages are not publishable, in cases where the script is not in a
  # release context, run cargo package` instead of `cargo publish --dry-run`.
  # The two are equivalent (https://doc.rust-lang.org/cargo/reference/publishing.html)
  # though `cargo publish` has additional checks like publishability.
  $subCommand = @("package")
  if ($Release) {
    $subCommand = @("publish", "--dry-run")
  }

  $packResult = Invoke-LoggedCommand `
    "cargo $($subCommand -join ' ') --locked --allow-dirty $($packageParams -join ' ') 2>&1" `
    -GroupOutput `
    -DoNotExitOnFailedExitCode `
    -OutputProcessor {
      param($line)
      Write-Host $line -ForegroundColor Gray
      $line
    }

  if ($LASTEXITCODE) {
    if ($packResult -match 'cannot update the lock file') {
      LogWarning "cargo package could not update the lock file. Rebase on the main branch and try again."
    }

    LogError "cargo $($subCommand -join ' ') failed with exit code $LASTEXITCODE"
    exit $LASTEXITCODE
  }
  Write-Host "Finished packing crates"

  if ($APIReview) {
    foreach ($package in $packages) {
      $packagePath = Split-Path -Path $package.manifest_path -Parent
      Write-Host "Creating API review markdown at '$packagePath'"
      New-ApiFile -package $package -Format 'markdown' -OutputDirectory $packagePath | Out-Null
    }
  }

  if ($OutputPath) {
    $OutputPath = New-Item -ItemType Directory -Path $OutputPath -Force | Select-Object -ExpandProperty FullName
    Copy-Item -LiteralPath ([System.IO.Path]::Combine($PSScriptRoot, 'Publish-CratesToDevFeed.ps1')) -Destination $OutputPath -Force

    foreach ($package in $packages) {
      $sourcePath = [System.IO.Path]::Combine($RepoRoot, "target", "package", "$($package.name)-$($package.version)")

      # Cargo uses different .crate output locations depending on command and version.
      # Prefer the expected layout for the current build mode, but fall back to the
      # other known location for compatibility with Cargo's alternate layout.
      $cratePath = Get-CratePath -package $package -ReleaseBuild $Release

      $targetPath = [System.IO.Path]::Combine($OutputPath, $package.name)
      $targetContentsPath = [System.IO.Path]::Combine($targetPath, "contents")
      $targetApiReviewFile = [System.IO.Path]::Combine($targetPath, "$($package.name).rust.json")

      if (Test-Path -Path $targetContentsPath) {
        Remove-Item -Path $targetContentsPath -Recurse -Force
      }

      Write-Host "Copying package contents '$($package.name)' to '$targetContentsPath'"
      New-Item -ItemType Directory -Path $targetContentsPath -Force | Out-Null
      Copy-Item -Path $sourcePath/* -Destination $targetContentsPath -Recurse

      Write-Host "Copying .crate file for '$($package.name)' to '$targetPath'"
      Copy-Item -Path $cratePath -Destination $targetPath -Force

      # Use the normalized manifest so path-only dev-dependencies omitted by Cargo are not published.
      $packedManifest = [System.IO.Path]::Combine($sourcePath, 'Cargo.toml')
      $packedMetadata = Invoke-LoggedCommand "cargo metadata --offline --no-deps --format-version 1 --manifest-path `"$packedManifest`"" |
        ConvertFrom-Json -Depth 100
      $publishMetadataPath = [System.IO.Path]::Combine($targetPath, "$($package.name)-$($package.version).publish.json")
      Get-CargoPublishMetadata $packedMetadata.packages[0] | ConvertTo-Json -Depth 100 | Set-Content $publishMetadataPath

      if (-not $APIReview) {
        Write-Host "Creating API review file"
        $apiReviewFile = New-ApiFile -package $package -Format 'apiview' -OutputDirectory $targetPath

        Write-Host "Copying API review file to '$targetApiReviewFile'"
        Copy-Item -Path $apiReviewFile -Destination $targetApiReviewFile -Force
        Remove-Item -Path $apiReviewFile -Force
      }
    }
  }

  if ($OutBuildOrderFile) {
    $buildOrder = @()
    foreach ($line in $packResult) {
      if ($line -match '^\s*Packaging (\w*) ([\w\d\.-]*)') {
        $buildOrder += $matches[1]
      }
    }

    Write-Host "Build Order: $($buildOrder -join ', ')"
    ConvertTo-Json $buildOrder -Depth 100 | Set-Content $OutBuildOrderFile
  }
}
finally {
  Set-Location $originalLocation
}
