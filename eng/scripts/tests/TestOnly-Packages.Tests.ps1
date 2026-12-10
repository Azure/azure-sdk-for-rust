# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  . ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'common', 'scripts', 'common.ps1'))

  function New-PackageFixture([string] $Name, [string] $Service = 'example', [switch] $Private, [switch] $TestOnly) {
    $directory = [System.IO.Path]::Combine($RepoRoot, 'sdk', $Service, $Name)
    New-Item -ItemType Directory -Force $directory | Out-Null
    @{
      name = $Name
      version = '0.0.0'
      manifest_path = [System.IO.Path]::Combine($directory, 'Cargo.toml')
      publish = if ($Private) { ,@() } else { $null }
      metadata = if ($TestOnly) { @{ azsdk = @{ 'test-only' = $true } } } else { @{} }
      dependencies = @()
    }
  }

  function New-DependencyFixture($Package, [string] $Kind = 'normal') {
    @{
      name = $Package.name
      path = [System.IO.Path]::GetDirectoryName($Package.manifest_path)
      kind = if ($Kind -eq 'normal') { $null } else { $Kind }
    }
  }

  function Get-SelectedFixturePackages(
    [string[]] $ChangedFiles,
    [string[]] $DeletedFiles = @(),
    [string[]] $ExcludePaths = @()
  ) {
    $diffPath = [System.IO.Path]::Combine($TestDrive, 'diff.json')
    @{
      ChangedFiles = $ChangedFiles
      DeletedFiles = $DeletedFiles
      ExcludePaths = $ExcludePaths
    } | ConvertTo-Json | Set-Content $diffPath
    @(Get-PrPkgProperties $diffPath)
  }
}

Describe 'Cosmos CI template contract' {
  It 'declares the parameters supplied by the Cosmos pipeline' {
    $pipeline = LoadFrom-Yaml ([System.IO.Path]::Combine($RepoRoot, 'sdk', 'cosmos', 'ci.yml'))
    $template = LoadFrom-Yaml ([System.IO.Path]::Combine($RepoRoot, $pipeline.extends.template.TrimStart('/')))
    foreach ($argument in $pipeline.extends.parameters.Keys) {
      $template.parameters.name | Should -Contain $argument
    }
  }
}

Describe 'Test-only package discovery and PR selection' {
  BeforeEach {
    $RepoRoot = [System.IO.Path]::Combine($TestDrive, 'repo')
    $oldTeamProject = $env:SYSTEM_TEAMPROJECTID
    $oldGitHubActions = $env:GITHUB_ACTIONS
    $env:SYSTEM_TEAMPROJECTID = $null
    $env:GITHUB_ACTIONS = $null
    $sdk = New-PackageFixture 'sdk'
    $driver = New-PackageFixture 'driver'
    $helper = New-PackageFixture 'helper' -Private
    $spec = New-PackageFixture 'spec' -Private -TestOnly
    $other = New-PackageFixture 'other' -Service 'other'
    $sdk.dependencies = @((New-DependencyFixture $driver))
    $spec.dependencies = @((New-DependencyFixture $sdk), (New-DependencyFixture $helper))
    $fixtures = @($sdk, $driver, $helper, $spec, $other)
    Mock Get-CargoPackages { $fixtures }
  }

  AfterEach {
    $env:SYSTEM_TEAMPROJECTID = $oldTeamProject
    $env:GITHUB_ACTIONS = $oldGitHubActions
  }

  It 'discovers shipping and opted-in crates without exposing ordinary helpers' {
    $packages = @(Get-AllPackageInfoFromRepo)
    ($packages.Name | Sort-Object) | Should -Be @('driver', 'other', 'sdk', 'spec')
    $roundTrip = $packages | ConvertTo-Json -Depth 100 | ConvertFrom-Json
    ($roundTrip | Where-Object Name -eq 'spec').TestOnly | Should -BeTrue
    ($roundTrip | Where-Object Name -eq 'sdk').TestOnly | Should -BeFalse
  }

  It 'retains service filtering' {
    @((Get-AllPackageInfoFromRepo -ServiceDirectory other).Name) | Should -Be @('other')
  }

  It 'inherits Cosmos matrices without declaring a shipping artifact' {
    $env:SYSTEM_TEAMPROJECTID = 'test-only-validation'
    $RepoRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..'))
    $fixtures = @(@{
      name = 'cosspec'; version = '0.0.0'
      manifest_path = [System.IO.Path]::Combine($RepoRoot, 'sdk', 'cosmos', 'cosspec', 'Cargo.toml')
      publish = @(); metadata = @{ azsdk = @{ 'test-only' = $true } }; dependencies = @()
    })
    $selectedSpec = Get-AllPackageInfoFromRepo cosmos | Where-Object Name -eq cosspec
    @($selectedSpec.CIParameters.CIMatrixConfigs.Name) | Should -Contain 'Cosmos_vnext_emulator'
    @($selectedSpec.CIParameters.CIMatrixConfigs | Where-Object { !$_.Contains('Path') }).Count | Should -Be 0
    @($selectedSpec.ArtifactDetails.triggeringPaths | ForEach-Object { $_.TrimStart('/') }) |
      Should -Contain 'sdk/cosmos/ci.yml'
    $selectedSpec.ArtifactDetails.Contains('releaseInBatch') | Should -BeFalse
  }

  It 'does not opt in an absent or false marker' {
    Test-CargoPackageTestOnly $helper | Should -BeFalse
    $helper.metadata = @{ azsdk = @{ 'test-only' = $false } }
    Test-CargoPackageTestOnly $helper | Should -BeFalse
    @((Get-AllPackageInfoFromRepo).Name) | Should -Not -Contain 'helper'
  }

  It 'selects Cosmos consumers for <Change> runtime-host files' -ForEach @(
    @{ Change = 'changed'; Deleted = $false; Excluded = $false }
    @{ Change = 'deleted'; Deleted = $true; Excluded = $false }
    @{ Change = 'excluded'; Deleted = $false; Excluded = $true }
  ) {
    $env:SYSTEM_TEAMPROJECTID = 'test-only-validation'
    $RepoRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..'))
    $fixtures = @(
      foreach ($name in @('azure_data_cosmos', 'azure_data_cosmos_driver', 'cosspec', 'azure_data_cosmos_emulator')) {
        @{
          name = $name; version = '0.0.0'
          manifest_path = [System.IO.Path]::Combine($RepoRoot, 'sdk', 'cosmos', $name, 'Cargo.toml')
          publish = if ($name -in @('cosspec', 'azure_data_cosmos_emulator')) { ,@() } else { $null }
          metadata = if ($name -eq 'cosspec') { @{ azsdk = @{ 'test-only' = $true } } } else { @{} }
          dependencies = @()
        }
      }
    )
    $path = 'sdk/cosmos/azure_data_cosmos_emulator/src/main.rs'
    $selected = Get-SelectedFixturePackages `
      -ChangedFiles $(if ($Deleted) { @() } else { @($path) }) `
      -DeletedFiles $(if ($Deleted) { @($path) } else { @() }) `
      -ExcludePaths $(if ($Excluded) { @('sdk/cosmos/azure_data_cosmos_emulator/') } else { @() })
    if ($Excluded) {
      @($selected).Count | Should -Be 0
    }
    else {
      @($selected.Name | Sort-Object) | Should -Be @('azure_data_cosmos', 'azure_data_cosmos_driver', 'cosspec')
      foreach ($package in $selected) {
        @($package.CIParameters.CIMatrixConfigs.Name) | Should -Contain 'Cosmos_inmemory_emulator'
        @($package.CIParameters.CIMatrixConfigs.Name) | Should -Contain 'Cosmos_e2e_core_operations'
      }
    }
  }

  It 'rejects malformed or contradictory metadata' {
    $helper.metadata = @{ azsdk = @{ 'test-only' = 'true' } }
    { Test-CargoPackageTestOnly $helper } | Should -Throw '*must be a boolean*'
    $helper.metadata = @{ azsdk = 'test-only' }
    { Test-CargoPackageTestOnly $helper } | Should -Throw '*must be a table*'
    $sdk.metadata = @{ azsdk = @{ 'test-only' = $true } }
    { Test-CargoPackageTestOnly $sdk } | Should -Throw '*publish = false*'
  }

  It 'selects specs with the correct direct or indirect classification for <Path>' -ForEach @(
    @{ Path = 'sdk/example/spec/src/lib.rs'; Indirect = $false }
    @{ Path = 'sdk/example/sdk/src/lib.rs'; Indirect = $true }
    @{ Path = 'sdk/example/driver/src/lib.rs'; Indirect = $true }
    @{ Path = 'sdk/example/helper/src/lib.rs'; Indirect = $true }
    @{ Path = 'sdk/example/ci.yml'; Indirect = $true }
  ) {
    $selectedSpec = Get-SelectedFixturePackages @($Path) | Where-Object Name -eq spec
    $selectedSpec | Should -Not -BeNullOrEmpty
    $selectedSpec.IncludedForValidation | Should -Be $Indirect
  }

  It 'collects eligible dependents without using dependency trigger paths' {
    $packages = @(Get-AllPackageInfoFromRepo)
    $driverProperties = $packages | Where-Object Name -eq driver
    $driverProperties.AdditionalValidationPackages | Should -Contain ([System.IO.Path]::GetDirectoryName($spec.manifest_path))
    foreach ($package in $packages) {
      $package.ArtifactDetails | Should -BeNullOrEmpty
    }
  }

  It 'traverses unpublished helpers and every dependency kind' -ForEach @(
    @{ Kind = 'normal' }
    @{ Kind = 'dev' }
    @{ Kind = 'build' }
  ) {
    $helper.dependencies = @((New-DependencyFixture $other -Kind $Kind))
    $helper.dependencies[0].rename = 'renamed_dependency'
    $helper.dependencies[0].target = 'cfg(windows)'
    $selectedSpec = Get-SelectedFixturePackages @('sdk/other/other/src/lib.rs') | Where-Object Name -eq spec
    $selectedSpec.IncludedForValidation | Should -BeTrue
  }

  It 'selects only dependent tests for an unpublished helper change' {
    $selected = Get-SelectedFixturePackages @('sdk/example/helper/src/lib.rs')
    @($selected.Name) | Should -Be @('spec')
  }

  It 'selects dependent tests for a deleted helper file' {
    $selected = Get-SelectedFixturePackages @() -DeletedFiles @('sdk/example/helper/src/deleted.rs')
    @($selected.Name) | Should -Be @('spec')
    $selected.IncludedForValidation | Should -BeTrue
  }

  It 'normalizes changed helper path separators' {
    $selected = Get-SelectedFixturePackages @('sdk\example\helper\src\lib.rs')
    @($selected.Name) | Should -Be @('spec')
    $selected.IncludedForValidation | Should -BeTrue
  }

  It 'does not treat an unrelated private helper as a service-wide change' {
    $unrelated = New-PackageFixture unrelated -Private
    $fixtures += $unrelated
    @(Get-SelectedFixturePackages @('sdk/example/unrelated/src/lib.rs')).Count | Should -Be 0
  }

  It 'honors excluded helper paths' {
    @(Get-SelectedFixturePackages @('sdk/example/helper/src/lib.rs') `
      -ExcludePaths @('sdk/example/helper/')).Count | Should -Be 0
  }

  It 'does not broaden shipping validation to dev dependencies' {
    $sdk.dependencies += New-DependencyFixture $other -Kind dev
    @((Get-SelectedFixturePackages @('sdk/other/other/src/lib.rs')).Name | Sort-Object) |
      Should -Be @('other', 'spec')
  }

  It 'matches deleted dependency files and deduplicates cycles and selections' {
    $driver.dependencies = @((New-DependencyFixture $spec))
    $selected = Get-SelectedFixturePackages @('sdk/example/spec/src/lib.rs', 'sdk/example/sdk/src/lib.rs') `
      @('sdk/example/driver/src/deleted.rs')
    @($selected | Where-Object Name -eq 'spec').Count | Should -Be 1
  }

  It 'does not match unrelated services or same-name external dependencies' {
    $spec.dependencies += @{ name = 'other'; kind = $null }
    @((Get-SelectedFixturePackages @('sdk/other/other/src/lib.rs')).Name) | Should -Be @('other')
  }
}
