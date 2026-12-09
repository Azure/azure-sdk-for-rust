# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
    $sourceScripts = [System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'common', 'scripts')
    $sourceRustScripts = [System.IO.Path]::Combine($PSScriptRoot, '..')
    $repositoryRoot = [System.IO.Path]::Combine($TestDrive, 'repo')
    $fixtureScripts = [System.IO.Path]::Combine($repositoryRoot, 'eng', 'common', 'scripts')
    $fixtureHelpers = [System.IO.Path]::Combine($fixtureScripts, 'Helpers')
    New-Item -ItemType Directory -Force $fixtureHelpers | Out-Null
    foreach ($file in @('Package-Properties.ps1', 'logging.ps1')) {
        Copy-Item ([System.IO.Path]::Combine($sourceScripts, $file)) $fixtureScripts
    }
    foreach ($file in @('Package-Helpers.ps1', 'PSModule-Helpers.ps1')) {
        Copy-Item ([System.IO.Path]::Combine($sourceScripts, 'Helpers', $file)) $fixtureHelpers
    }
    . ([System.IO.Path]::Combine($fixtureScripts, 'Package-Properties.ps1'))
    $rustScripts = [System.IO.Path]::Combine($repositoryRoot, 'eng', 'scripts')
    $rustHelpers = [System.IO.Path]::Combine($rustScripts, 'shared')
    New-Item -ItemType Directory -Force $rustHelpers | Out-Null
    foreach ($file in @('common.ps1', 'Cargo.ps1', 'Process.ps1', 'MicrosoftRust.ps1', 'Rustup.ps1')) {
        Copy-Item ([System.IO.Path]::Combine($sourceRustScripts, 'shared', $file)) $rustHelpers
    }
    Copy-Item ([System.IO.Path]::Combine($sourceRustScripts, 'Language-Settings.ps1')) $rustScripts
    $RepoRoot = $repositoryRoot
    $EngCommonScriptsDir = $fixtureScripts
    . ([System.IO.Path]::Combine($rustScripts, 'Language-Settings.ps1'))
}

Describe 'Rust validation package CI initialization' {
    BeforeEach {
        $originalTeamProject = $env:SYSTEM_TEAMPROJECTID
        $originalGitHubActions = $env:GITHUB_ACTIONS
        $env:SYSTEM_TEAMPROJECTID = 'package-properties-test'
        $env:GITHUB_ACTIONS = $null
        $serviceDirectory = [System.IO.Path]::Combine($repositoryRoot, 'sdk', 'ci-fixture')
        $packageDirectory = [System.IO.Path]::Combine($serviceDirectory, 'package')
        $scriptsDirectory = [System.IO.Path]::Combine($repositoryRoot, 'eng', 'scripts')
        New-Item -ItemType Directory -Force $packageDirectory, $scriptsDirectory | Out-Null
        Set-Content ([System.IO.Path]::Combine($repositoryRoot, 'Cargo.toml')) ''
        $ciPath = [System.IO.Path]::Combine($serviceDirectory, 'ci.yml')
        @'
extends:
  parameters:
    Artifacts:
    - name: shipping
      releaseInBatch: true
      triggeringPaths:
      - /Cargo.toml
    TriggeringPaths:
    - /eng/scripts
    MatrixConfigs:
    - Name: Standard
      Path: standard-matrix.json
      Selection: all
    - ${{ if eq(variables['Build.Reason'], 'Schedule') }}:
      - Name: Scheduled
        Path: scheduled-matrix.json
    AdditionalMatrixConfigs:
    - Name: Additional
      Path: additional-matrix.json
      Selection: all
'@ | Set-Content $ciPath
    }

    AfterEach {
        $env:SYSTEM_TEAMPROJECTID = $originalTeamProject
        $env:GITHUB_ACTIONS = $originalGitHubActions
    }

    It 'inherits service settings without a matching artifact' {
        $package = [RustPackageProps]::new('test-only', '0.0.0', $packageDirectory, 'ci-fixture')
        @($package.CIParameters.CIMatrixConfigs.Name) | Should -Be @('Standard', 'Additional')
        $package.ArtifactDetails.Contains('releaseInBatch') | Should -BeFalse
        $package.ArtifactDetails.triggeringPaths | Should -Contain '/eng/scripts'
        $package.ArtifactDetails.triggeringPaths | Should -Not -Contain '/Cargo.toml'
    }

    It 'preserves matching artifact settings and concrete service matrices' {
        $package = [RustPackageProps]::new('shipping', '1.0.0', $packageDirectory, 'ci-fixture')
        $package.ArtifactDetails.releaseInBatch | Should -BeTrue
        @($package.CIParameters.CIMatrixConfigs.Name) | Should -Be @('Standard', 'Additional')
        $package.ArtifactDetails.triggeringPaths | Should -Contain '/eng/scripts'
        $package.ArtifactDetails.triggeringPaths | Should -Contain '/Cargo.toml'
    }

    It 'does not change the behavior of the shared package class' {
        $package = [PackageProps]::new('test-only', '0.0.0', $packageDirectory, 'ci-fixture')
        @($package.CIParameters.CIMatrixConfigs).Count | Should -Be 0
        $package.ArtifactDetails | Should -BeNullOrEmpty
    }

    It 'does not guess between multiple service pipelines without a matching artifact' {
        $secondCi = [System.IO.Path]::Combine($serviceDirectory, 'ci-other.yml')
        Copy-Item $ciPath $secondCi
        $package = [RustPackageProps]::new('test-only', '0.0.0', $packageDirectory, 'ci-fixture')
        @($package.CIParameters.CIMatrixConfigs).Count | Should -Be 0
        $package.ArtifactDetails | Should -BeNullOrEmpty
    }
}
