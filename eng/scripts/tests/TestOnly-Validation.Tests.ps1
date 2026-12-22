# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  . ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'common', 'scripts', 'common.ps1'))
  $sourceScripts = [System.IO.Path]::Combine($PSScriptRoot, '..')
}

Describe 'Test-only package validation commands' {
  BeforeEach {
    $RepoRoot = [System.IO.Path]::Combine($TestDrive, 'repo')
    $scripts = [System.IO.Path]::Combine($RepoRoot, 'eng', 'scripts')
    $common = [System.IO.Path]::Combine($RepoRoot, 'eng', 'common', 'scripts')
    $shared = [System.IO.Path]::Combine($scripts, 'shared')
    $info = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString())
    New-Item -ItemType Directory -Force $scripts, $common, $shared, $info | Out-Null
    # Keep command execution mocked while exercising each script's selection and control flow.
    Set-Content ([System.IO.Path]::Combine($common, 'common.ps1')) ''
    Set-Content ([System.IO.Path]::Combine($shared, 'common.ps1')) ''
    Set-Content ([System.IO.Path]::Combine($shared, 'Cargo.ps1')) ''
    foreach ($name in @('Analyze-Code', 'Test-Packages', 'Test-Semver')) {
      Copy-Item ([System.IO.Path]::Combine($sourceScripts, "$name.ps1")) $scripts
    }
    Set-Content ([System.IO.Path]::Combine($RepoRoot, 'Cargo.toml')) ''
    $workspacePackages = @(
      foreach ($name in @('spec', 'azure_core')) {
        $directory = [System.IO.Path]::Combine($RepoRoot, 'sdk', 'example', $name)
        New-Item -ItemType Directory -Force $directory | Out-Null
        $manifest = [System.IO.Path]::Combine($directory, 'Cargo.toml')
        Set-Content $manifest ''
        @{
          name = $name; manifest_path = $manifest; version = '1.2.0-beta.3'
          publish = if ($name -eq 'spec') { ,@() } else { $null }
        }
      }
    )
    @{
      Name = 'spec'; DirectoryPath = 'sdk/example/spec'; TestOnly = $true
    } | ConvertTo-Json | Set-Content ([System.IO.Path]::Combine($info, 'spec.json'))
    $global:LASTEXITCODE = 0
    Mock Get-CargoPackages { $workspacePackages }
    Mock Get-ResolvedRustToolchain { 'nightly-2026-04-14' }
    Mock Test-IsNightlyRustToolchain { $true }
    Mock Get-VersionParamsFromCgManifest { @('--version', '1.0.0') }
    Mock Invoke-LoggedCommand { $global:LASTEXITCODE = 0 }
  }

  It 'runs standard all-feature targets without canary fallback' {
    & ([System.IO.Path]::Combine($scripts, 'Test-Packages.ps1')) -PackageInfoDirectory $info
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*cargo build*spec?Cargo.toml*--all-features*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*cargo test --lib --bins --tests --examples*spec?Cargo.toml*--all-features*--format json -Z unstable-options*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*cargo test --doc*spec?Cargo.toml*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*cargo test --benches*spec?Cargo.toml*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly -ParameterFilter { $Command -like '*azure_canary*' }
  }

  It 'runs source checks without API export or docs.rs checks for a test-only selection' {
    & ([System.IO.Path]::Combine($scripts, 'Analyze-Code.ps1')) -PackageInfoDirectory $info -Toolchain nightly
    foreach ($check in @('check', 'fmt', 'clippy', 'doc')) {
      Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
        $Command -like "*cargo $check --manifest-path*spec?Cargo.toml*"
      }
    }
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*verify-dependencies.rs*spec?Cargo.toml*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly -ParameterFilter {
      $Command -like '*Export-API*' -or $Command -like '*docs-rs*'
    }
  }

  It 'preserves publication checks for a mixed selection' {
    @{ Name = 'azure_core' } | ConvertTo-Json |
      Set-Content ([System.IO.Path]::Combine($info, 'azure_core.json'))
    & ([System.IO.Path]::Combine($scripts, 'Analyze-Code.ps1')) -PackageInfoDirectory $info -Toolchain nightly
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*Export-API*azure_core*' -and $Command -notlike '*spec*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '* docs-rs --manifest-path*azure_core?Cargo.toml*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly -ParameterFilter {
      $Command -like '* docs-rs --manifest-path*spec?Cargo.toml*'
    }
  }

  It 'does not install or run SemVer tools for a test-only selection' {
    & ([System.IO.Path]::Combine($scripts, 'Test-Semver.ps1')) -PackageInfoDirectory $info
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly
  }

  It 'compares the latest eligible stable version without materializing a Git baseline' {
    $commands = [System.Collections.Generic.List[string]]::new()
    Mock Invoke-LoggedCommand {
      $global:LASTEXITCODE = 0
      $commands.Add($Command)
      if ($Command -like 'git tag -l *') {
        'azure_core@1.0.0', 'azure_core@1.0.2', 'azure_core@1.2.0-beta.2', 'azure_core@2.0.0', 'azure_core@invalid'
      }
    }

    & ([System.IO.Path]::Combine($scripts, 'Test-Semver.ps1'))

    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like "*semver-checks --manifest-path*--baseline-version '1.0.2'"
    }
    $prefetch = @($commands | Where-Object { $_ -like "* info 'azure_core@1.0.2' --registry crates-io" })
    $comparison = @($commands | Where-Object { $_ -like '*semver-checks --manifest-path*' })
    $prefetch.Count | Should -Be 1
    $commands.IndexOf($prefetch[0]) | Should -BeLessThan $commands.IndexOf($comparison[0])
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly -ParameterFilter {
      $Command -like '*--baseline-rev*' -or $Command -like 'git archive *' -or $Command -like 'git rev-parse *'
    }
  }

  It 'uses the latest eligible preview when no stable version exists' {
    Mock Invoke-LoggedCommand {
      $global:LASTEXITCODE = 0
      if ($Command -like 'git tag -l *') {
        'azure_core@1.2.0-beta.1', 'azure_core@1.2.0-beta.2', 'azure_core@1.2.0-beta.4'
      }
    }

    & ([System.IO.Path]::Combine($scripts, 'Test-Semver.ps1'))

    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like "*semver-checks --manifest-path*--baseline-version '1.2.0-beta.2'"
    }
  }

  It 'reports a failed baseline fetch while continuing other comparisons' {
    $workspacePackages += @{
      name = 'azure_identity'; version = '1.1.0'; publish = $null
      manifest_path = ([System.IO.Path]::Combine($RepoRoot, 'identity', 'Cargo.toml'))
    }
    Mock LogError { throw 'Baseline fetch failure was reported' }
    Mock Invoke-LoggedCommand {
      $global:LASTEXITCODE = 0
      if ($Command -like "git tag -l 'azure_core@*'") {
        return 'azure_core@1.0.0'
      }
      if ($Command -like "git tag -l 'azure_identity@*'") {
        return 'azure_identity@1.0.0'
      }
      if ($Command -like "* info 'azure_core@1.0.0' --registry crates-io") {
        $global:LASTEXITCODE = 23
      }
    }

    { & ([System.IO.Path]::Combine($scripts, 'Test-Semver.ps1')) } |
      Should -Throw 'Baseline fetch failure was reported'
    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like '*semver-checks --manifest-path*identity?Cargo.toml*'
    }
    Should -Invoke Invoke-LoggedCommand -Times 0 -Exactly -ParameterFilter {
      $Command -like '*semver-checks --manifest-path*azure_core?Cargo.toml*'
    }
  }

  It 'checks published sources for <Package> instead of skipping historical symlinks' -ForEach @(
    @{ Package = 'azure_security_keyvault_certificates' }
    @{ Package = 'azure_security_keyvault_secrets' }
  ) {
    $workspacePackages[1].name = $Package
    $baselineTag = "$Package@1.0.0"
    Mock Invoke-LoggedCommand {
      $global:LASTEXITCODE = 0
      if ($Command -like 'git tag -l *') {
        $baselineTag
      }
    }

    & ([System.IO.Path]::Combine($scripts, 'Test-Semver.ps1'))

    Should -Invoke Invoke-LoggedCommand -Times 1 -Exactly -ParameterFilter {
      $Command -like "*semver-checks --manifest-path*--baseline-version '1.0.0'"
    }
  }
}

Describe 'Package cleanup after test execution' {
  It 'runs cleanup and preserves the exit code after <Stage>' -ForEach @(
    @{ Stage = 'success'; Pattern = 'no-command-matches'; ExitCode = 0 }
    @{ Stage = 'build failure'; Pattern = 'cargo build *'; ExitCode = 23 }
    @{ Stage = 'doc test failure'; Pattern = 'cargo test --doc *'; ExitCode = 23 }
    @{ Stage = 'integration test failure'; Pattern = 'cargo test --lib *'; ExitCode = 23 }
    @{ Stage = 'benchmark failure'; Pattern = 'cargo test --benches *'; ExitCode = 23 }
  ) {
    $root = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString())
    $scripts = [System.IO.Path]::Combine($root, 'eng', 'scripts')
    $common = [System.IO.Path]::Combine($root, 'eng', 'common', 'scripts')
    $shared = [System.IO.Path]::Combine($scripts, 'shared')
    $package = [System.IO.Path]::Combine($root, 'sdk', 'example', 'spec')
    $info = [System.IO.Path]::Combine($root, 'info')
    New-Item -ItemType Directory -Force $scripts, $common, $shared, $package, $info | Out-Null
    Copy-Item ([System.IO.Path]::Combine($sourceScripts, 'Test-Packages.ps1')) $scripts
    Set-Content ([System.IO.Path]::Combine($shared, 'Cargo.ps1')) ''
    Set-Content ([System.IO.Path]::Combine($package, 'Test-Cleanup.ps1')) @'
Set-Content ([System.IO.Path]::Combine($PSScriptRoot, 'cleanup-ran')) 'yes'
Write-Host 'cleanup-output'
$global:LASTEXITCODE = 0
'@
    @{
      Name = 'spec'; DirectoryPath = 'sdk/example/spec'
    } | ConvertTo-Json | Set-Content ([System.IO.Path]::Combine($info, 'spec.json'))
    $commonScript = @'
$RepoRoot = [System.IO.Path]::GetFullPath([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..'))
$global:LASTEXITCODE = 0
function Get-ResolvedRustToolchain { 'stable' }
function Test-IsNightlyRustToolchain { $false }
function Get-PackagesFromPackageInfo($directory) {
  Get-Content ([System.IO.Path]::Combine($directory, 'spec.json')) -Raw | ConvertFrom-Json
}
function LogError($message) { Write-Host $message }
function Invoke-LoggedCommand {
  param([string]$Command, [switch]$GroupOutput, [switch]$DoNotExitOnFailedExitCode)
  if ($Command -like '*Test-Cleanup.ps1') {
    & $Command
    return
  }
  $global:LASTEXITCODE = if ($Command -like '__FAILURE_PATTERN__') { 23 } else { 0 }
  if ($LASTEXITCODE -and !$DoNotExitOnFailedExitCode) { exit $LASTEXITCODE }
}
'@
    Set-Content ([System.IO.Path]::Combine($common, 'common.ps1')) $commonScript.Replace('__FAILURE_PATTERN__', $Pattern)
    $shell = (Get-Process -Id $PID).Path
    $result = & $shell -NoLogo -NoProfile -File ([System.IO.Path]::Combine($scripts, 'Test-Packages.ps1')) `
      -PackageInfoDirectory $info 2>&1
    $LASTEXITCODE | Should -Be $ExitCode -Because ($result -join "`n")
    ($result -join "`n") | Should -Match 'cleanup-output'
    Get-Content ([System.IO.Path]::Combine($package, 'cleanup-ran')) | Should -Be 'yes'
  }
}
