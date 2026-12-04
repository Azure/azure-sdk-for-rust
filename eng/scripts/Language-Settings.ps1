$Language = "rust"
$LanguageDisplayName = "Rust"
$PackageRepository = "crates.io"
$packagePattern = "*.crate"
#$MetadataUri = "https://raw.githubusercontent.com/Azure/azure-sdk/main/_data/releases/latest/rust-packages.csv"
$GithubUri = "https://github.com/Azure/azure-sdk-for-rust"
$PackageRepositoryUri = "https://crates.io/crates"
$SupportsTestResourcesDotenv = $true

. (Join-Path $EngCommonScriptsDir "Helpers" "PSModule-Helpers.ps1")
. ([System.IO.Path]::Combine($PSScriptRoot, 'shared', 'common.ps1'))

# Channel aliases used throughout scripts to pin channels.
# Lazy-initialized static property accessors cache values on first access.
class Channels {
  hidden static [string] $_repoRoot = $null

  # Also update all the ./*.rs scripts to use the same nightly channel.
  hidden static [string] $_nightly = 'nightly-2026-04-14'
  hidden static [string] $_stable = $null
  hidden static [string] $_msrv = $null

  static [string] Nightly() {
    return [Channels]::_nightly
  }

  static [string] Stable() {
    if (-not [Channels]::_stable) {
      $path = [System.IO.Path]::Combine([Channels]::_repoRoot, 'rust-toolchain.toml')
      [string] $content = Get-Content -Raw $path
      [Channels]::_stable = if ($content -Match 'channel\s+=\s+"([^"]+)"') {
        $Matches[1]
      }
      else {
        Write-Warning "Failed to get stable channel from $path"
        'stable'
      }
    }
    return [Channels]::_stable
  }

  static [string] MSRV() {
    if (-not [Channels]::_msrv) {
      $path = [System.IO.Path]::Combine([Channels]::_repoRoot, 'Cargo.toml')
      [string] $content = Get-Content -Raw $path
      [Channels]::_msrv = if ($content -Match 'rust-version\s+=\s+"([^"]+)"') {
        $Matches[1]
      }
      else {
        Write-Warning "Failed to get MSRV from $path"
        'stable'
      }
    }
    return [Channels]::_msrv
  }

  # Resolves a toolchain alias ('stable', 'nightly', 'msrv') to its pinned version.
  # Any other value (e.g. an explicit version) is passed through unchanged.
  static [string] Resolve([string] $toolchain) {
    $resolved = switch ($toolchain.ToLower()) {
      'stable' { [Channels]::Stable() }
      'nightly' { [Channels]::Nightly() }
      'msrv' { [Channels]::MSRV() }
      default { $toolchain }
    }
    return $resolved
  }
}
[Channels]::_repoRoot = $RepoRoot

function SetPackageVersion ($PackageName, $Version, $ServiceDirectory, $ReleaseDate, $ReplaceLatestEntryTitle = $true) {
  if ($null -eq $ReleaseDate) {
    $ReleaseDate = Get-Date -Format "yyyy-MM-dd"
  }
  & "$EngDir/scripts/Update-PackageVersion.ps1" -ServiceDirectory $ServiceDirectory -PackageName $PackageName `
    -NewVersionString $Version -ReleaseDate $ReleaseDate -ReplaceLatestEntryTitle $ReplaceLatestEntryTitle
}

function GetExistingPackageVersions ($PackageName, $GroupId = $null) {
  try {
    $PackageName = $PackageName.ToLower()
    $response = Invoke-RestMethod -Method GET -Uri "https://crates.io/api/v1/crates/${PackageName}/versions"
    $existingVersions = $response.versions `
    | Sort-Object { [AzureEngSemanticVersion]::new($_.num) } `
    | Select-Object -ExpandProperty num
    return $existingVersions
  }
  catch {
    if ($_.Exception.Response.StatusCode -ne 404) {
      LogError "Failed to retrieve package versions for ${PackageName}. $($_.Exception.Message)"
    }
    return $null
  }
}

# Reuse shared CI initialization for validation packages that aren't release artifacts.
class RustPackageProps : PackageProps {
  RustPackageProps([string] $name, [string] $version, [string] $directoryPath, [string] $serviceDirectory) :
    base($name, $version, $directoryPath, $serviceDirectory) {
    # YAML template expressions aren't concrete PR matrix entries.
    $this.CIParameters['CIMatrixConfigs'] = @(
      $this.CIParameters['CIMatrixConfigs'] | Where-Object { $_.Contains('Path') }
    )
  }

  [PSCustomObject] GetCIYmlForArtifact() {
    $ci = ([PackageProps] $this).GetCIYmlForArtifact()
    if ($ci -and $null -eq $ci.ArtifactConfig) {
      $ci.ArtifactConfig = @{}
    }
    return $ci
  }
}

function Get-AllPackageInfoFromRepo ([string] $ServiceDirectory) {
  $allPackageProps = @()
  Push-Location $RepoRoot
  try {
    $searchPath = Join-Path $RepoRoot 'sdk' -Resolve

    if ($ServiceDirectory -and $ServiceDirectory -ne 'auto') {
      $searchPath = Join-Path $searchPath $ServiceDirectory -Resolve
    }

    $workspacePackages = @(Get-CargoPackages)
    $validationGraph = Get-CargoPackageValidationGraph -WorkspacePackages $workspacePackages
    $packages = @(
      foreach ($package in $workspacePackages) {
        $testOnly = Test-CargoPackageTestOnly $package
        if ($package.manifest_path.StartsWith("$searchPath$([System.IO.Path]::DirectorySeparatorChar)") -and
          ((Test-CargoPackagePublishable $package) -or $testOnly)) {
          $package.TestOnly = $testOnly
          $package
        }
      }
    )

    if (!$packages) {
      LogWarning "No publishable or test-only packages found in service directory: $ServiceDirectory"
      return @()
    }

    $packageManifests = @{}
    foreach ($package in $packages) {
      if ($package.manifest_path -replace '\\', '/' -match '/sdk/([^/]+)/') {
        $package.ServiceDirectoryName = $Matches[1]
      }
      else {
        # ignore manifests that are not in a service directory
        continue
      }

      $package.DirectoryPath = Split-Path $package.manifest_path -Parent
      $packageManifests[$package.name] = $package
    }
  }
  finally {
    Pop-Location
  }

  foreach ($package in $packageManifests.Values) {
    $pkgProp = [RustPackageProps]::new($package.name, $package.version, $package.DirectoryPath, $package.ServiceDirectoryName)
    $pkgProp.IsNewSdk = $true
    $pkgProp.ArtifactName = $package.name
    $pkgProp | Add-Member -NotePropertyName TestOnly -NotePropertyValue $package.TestOnly

    if ($package.name -match "^azure_resourcemanager_") {
      $pkgProp.SdkType = "mgmt"
    }
    else {
      $pkgProp.SdkType = "client"
    }

    $dependents = @(
      Get-CargoPackageDependents -ManifestPath $package.manifest_path -Graph $validationGraph
      Get-CargoPackageDependents -ManifestPath $package.manifest_path -Graph $validationGraph -TestOnly
    )
    $pkgProp.AdditionalValidationPackages = @(
      $dependents | Where-Object { $packageManifests.ContainsKey($_.name) } |
        ForEach-Object { Split-Path $_.manifest_path -Parent } | Sort-Object -Unique
    )

    $allPackageProps += $pkgProp
  }

  return $allPackageProps
}

function Get-rust-AdditionalValidationPackagesFromPackageSet ($packagesWithChanges, $diff, $allPackageProperties) {
  $additionalPackages = @()

  [array]$allChangedFiles = Update-TargetedFilesForExclude `
    -TargetedFiles ($diff.ChangedFiles + $diff.DeletedFiles) -ExcludePaths $diff.ExcludePaths |
    ForEach-Object { $_ -replace '\\', '/' }
  $changedPaths = @($allChangedFiles | ForEach-Object {
      [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($RepoRoot, $_)).Replace('\', '/')
    })
  $workspacePackages = @(Get-CargoPackages)
  $propertiesByName = @{}
  foreach ($package in $allPackageProperties) {
    $propertiesByName[$package.Name] = $package
  }

  # Unpublished helpers aren't directly selectable, but their dependents still need validation.
  $validationGraph = $null
  foreach ($package in $workspacePackages) {
    if ($propertiesByName.ContainsKey($package.name)) {
      continue
    }
    $directory = (Split-Path $package.manifest_path -Parent).Replace('\', '/')
    $changed = $changedPaths | Where-Object { $_.StartsWith("$directory/", [System.StringComparison]::Ordinal) }
    if (!$changed) {
      continue
    }
    if (!$validationGraph) {
      $validationGraph = Get-CargoPackageValidationGraph -WorkspacePackages $workspacePackages
    }
    foreach ($dependent in (Get-CargoPackageDependents -ManifestPath $package.manifest_path -Graph $validationGraph -TestOnly)) {
      $property = $propertiesByName[$dependent.name]
      if ($property -and $packagesWithChanges -notcontains $property -and $additionalPackages -notcontains $property) {
        $property.IncludedForValidation = $true
        $additionalPackages += $property
      }
    }
  }

  # If Cargo.lock is changed, add azure_core and typespec_client_core packages to validation set
  if ($allChangedFiles -contains "Cargo.lock") {
    foreach ($corePkgName in @("azure_core", "typespec_client_core")) {
      $corePackage = $allPackageProperties | Where-Object { $_.Name -eq $corePkgName }
      $alreadyIncluded = ($packagesWithChanges | Where-Object { $_.Name -eq $corePkgName }).Count -gt 0
      if ($corePackage -and -not $alreadyIncluded) {
        $corePackage.IncludedForValidation = $true
        $additionalPackages += $corePackage
      }
    }
  }

  # if the change was in a service directory, but not in a package directory, test all the packages in the service directory
  [array]$serviceFiles = $allChangedFiles | Where-Object { $_ -match "^sdk/.+/" }

  # remove files that target any specific package
  foreach ($package in $workspacePackages) {
    $directory = (Split-Path $package.manifest_path -Parent).Replace('\', '/')
    $packagePathPattern = "^$( [Regex]::Escape($directory) )/"
    $serviceFiles = $serviceFiles | Where-Object { "$RepoRoot/$_".Replace('\', '/') -notmatch $packagePathPattern }
  }

  $affectedServiceDirectories = $serviceFiles | ForEach-Object { $_ -replace '^sdk/(.+?)/.*', '$1' } | Sort-Object -Unique

  $affectedPackages = @($allPackageProperties | Where-Object { $affectedServiceDirectories -contains $_.ServiceDirectory })
  $serviceAdditionalPackages = @($affectedPackages | Where-Object { $packagesWithChanges -notcontains $_ -and $additionalPackages -notcontains $_ })

  foreach ($package in $serviceAdditionalPackages) {
    $package.IncludedForValidation = $true
  }

  $additionalPackages += $serviceAdditionalPackages

  return $additionalPackages ?? @()
}

# $GetPackageInfoFromPackageFileFn = "Get-${Language}-PackageInfoFromPackageFile"
function Get-rust-PackageInfoFromPackageFile([IO.FileInfo]$pkg, [string]$workingDirectory) {
  # Create a temporary folder for extraction
  $extractionPath = [System.IO.Path]::Combine([System.IO.Path]::GetTempPath(), [System.IO.Path]::GetRandomFileName())
  New-Item -ItemType Directory -Path $extractionPath | Out-Null

  # Extract the .crate file (which is a tarball) to the temporary folder
  tar -xvf $pkg.FullName -C $extractionPath
  $cargoTomlPath = [System.IO.Path]::Combine($extractionPath, $pkg.BaseName, 'Cargo.toml')

  Write-Host "Reading package info from $cargoTomlPath"
  if (!(Test-Path $cargoTomlPath)) {
    $message = "The Cargo.toml file was not found in the package artifact at $cargoTomlPath"
    LogError $message
    throw $message
  }

  $package = cargo read-manifest --manifest-path $cargoTomlPath | ConvertFrom-Json

  $packageName = $package.name
  $packageVersion = $package.version

  $packageAssetPath = [System.IO.Path]::Combine($extractionPath, "$packageName-$packageVersion")

  $changeLogLoc = Get-ChildItem -Path $packageAssetPath -Filter "CHANGELOG.md" | Select-Object -First 1
  $readmeContentLoc = Get-ChildItem -Path $packageAssetPath -Filter "README.md" | Select-Object -First 1

  if ($changeLogLoc) {
    $releaseNotes = Get-ChangeLogEntryAsString -ChangeLogLocation $changeLogLoc -VersionString $packageVersion
  }

  if ($readmeContentLoc) {
    $readmeContent = Get-Content -Raw $readmeContentLoc
  }

  return @{
    PackageId      = $packageName
    PackageVersion = $packageVersion
    ReleaseTag     = "$packageName@$packageVersion"
    # GetExistingPackageVersions is blocked by CFS so Deployable is always $true
    # Checking with crates.io was in addition to the repository tag.
    Deployable     = $true
    ReleaseNotes   = $releaseNotes
    ReadmeContent  = $readmeContent
  }
}

function Find-rust-Artifacts-For-Apireview([string]$ArtifactPath, [string]$packageName) {
  [array]$files = Get-ChildItem -Path $ArtifactPath -Recurse -Filter "$packageName.rust.json"

  if (!$files) {
    Write-Host "$($packageName) does not have api review json"
    return $null
  }
  elseif ($files.Count -ne 1) {
    Write-Host "$($artifactPath) should contain only one api review for $($packageName)"
    Write-Host "Number of files $($files.Count)"
    return $null
  }
  $packages = @{
    $files[0].Name = $files[0].FullName
  }
  return $packages
}
