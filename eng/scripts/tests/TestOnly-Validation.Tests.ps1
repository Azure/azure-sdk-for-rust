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
          name = $name; manifest_path = $manifest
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
}
