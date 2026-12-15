# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  $scriptPath = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Publish-CratesToDevFeed.ps1')
  . ([System.IO.Path]::Combine($PSScriptRoot, '..', 'shared', 'common.ps1'))
}

Describe 'Publish released crates to the dev feed' {
  BeforeEach {
    $ErrorActionPreference = 'Stop'
    $oldToken = $env:SYSTEM_ACCESSTOKEN
    $env:SYSTEM_ACCESSTOKEN = 'test-token'
    $artifactPath = [System.IO.Path]::Combine($TestDrive, 'artifacts')
    $metadataPath = [System.IO.Path]::Combine($artifactPath, 'PackageInfo')
    New-Item -ItemType Directory -Path $metadataPath -Force | Out-Null
    @('dependency', 'consumer', 'unselected') | ConvertTo-Json |
      Set-Content ([System.IO.Path]::Combine($artifactPath, 'release-order.json'))
    foreach ($name in 'dependency', 'consumer', 'unselected') {
      $directory = [System.IO.Path]::Combine($artifactPath, $name)
      New-Item -ItemType Directory -Path $directory -Force | Out-Null
      @{ version = '1.0.1-beta.1' } | ConvertTo-Json |
        Set-Content ([System.IO.Path]::Combine($metadataPath, "$name.json"))
      Set-Content ([System.IO.Path]::Combine($directory, "$name-1.0.1-beta.1.crate")) "approved $name"
      @{ name = $name; vers = '1.0.1-beta.1'; readme = "Readme $([char]0xE9)" } | ConvertTo-Json |
        Set-Content ([System.IO.Path]::Combine($directory, "$name-1.0.1-beta.1.publish.json"))
    }
    $requestedPackages = [System.Collections.Generic.List[string]]::new()
    $downloadPaths = [System.Collections.Generic.List[string]]::new()
    $uploadPaths = [System.Collections.Generic.List[string]]::new()
    $uploads = [System.Collections.Generic.List[object]]::new()
    Mock Invoke-WebRequest {
      if ($Method -eq 'Put') {
        $uploadPaths.Add($InFile)
        $reader = [System.IO.BinaryReader]::new([System.IO.File]::OpenRead($InFile))
        try {
          $metadataBytes = $reader.ReadBytes($reader.ReadUInt32())
          $metadata = [System.Text.Encoding]::UTF8.GetString($metadataBytes) | ConvertFrom-Json
          $crateBytes = $reader.ReadBytes($reader.ReadUInt32())
          $uploads.Add(@{
            Metadata = $metadata
            CrateBytes = $crateBytes
            TrailingBytes = $reader.BaseStream.Length - $reader.BaseStream.Position
          })
        }
        finally {
          $reader.Dispose()
        }
        return @{ StatusCode = 200; Content = '{"ok":true}' }
      }
      $name = ($Uri -split '/')[-3]
      $requestedPackages.Add($name)
      $downloadPaths.Add($OutFile)
      Copy-Item ([System.IO.Path]::Combine($artifactPath, $name, "$name-1.0.1-beta.1.crate")) $OutFile -Force
    }
  }

  AfterEach {
    $env:SYSTEM_ACCESSTOKEN = $oldToken
  }

  It 'uploads exact approved crate bytes without consulting upstream and preserves dependency order' {
    & $scriptPath -ArtifactPath $artifactPath -PackageNames 'consumer,dependency'
    $requestedPackages.ToArray() | Should -Be @('dependency', 'consumer')
    $uploads.Metadata.name | Should -Be @('dependency', 'consumer')
    Should -Invoke Invoke-WebRequest -Times 2 -Exactly -ParameterFilter {
      $Method -eq 'Put' -and
      $Uri -eq 'https://pkgs.dev.azure.com/azure-sdk/public/_packaging/azure-sdk-for-rust-public~force-auth/Cargo/api/v1/crates/new' -and
      $Headers.Authorization -eq 'Bearer test-token' -and $ContentType -eq 'application/octet-stream'
    }
    Should -Invoke Invoke-WebRequest -Times 2 -Exactly -ParameterFilter {
      $Method -ne 'Put' -and
      $Uri -like 'https://pkgs.dev.azure.com/azure-sdk/public/_packaging/azure-sdk-for-rust-public~force-auth/Cargo/api/v1/crates/*/1.0.1-beta.1/download' -and
      $Headers.Authorization -eq 'Bearer test-token' -and
      $MaximumRetryCount -eq 6 -and $RetryIntervalSec -eq 10
    }
    foreach ($upload in $uploads) {
      $upload.Metadata.readme | Should -Be "Readme $([char]0xE9)"
      $upload.TrailingBytes | Should -Be 0
      $name = $upload.Metadata.name
      $original = [System.IO.File]::ReadAllBytes(
        ([System.IO.Path]::Combine($artifactPath, $name, "$name-1.0.1-beta.1.crate")))
      $upload.CrateBytes | Should -Be $original
    }
    foreach ($path in @($downloadPaths) + @($uploadPaths)) {
      Test-Path -LiteralPath $path | Should -BeFalse
    }
  }

  It 'accepts an existing version only after verifying identical contents' {
    Mock Invoke-WebRequest { @{ StatusCode = 409; Content = 'Already exists' } } -ParameterFilter { $Method -eq 'Put' }
    & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency
    Should -Invoke Invoke-WebRequest -Times 2 -Exactly
  }

  It 'fails on different feed contents and removes the temporary download' {
    Mock Invoke-WebRequest {
      $downloadPaths.Add($OutFile)
      Set-Content $OutFile 'different crate'
    } -ParameterFilter { $Method -ne 'Put' }
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*does not match the approved release artifact*'
    Test-Path -LiteralPath $downloadPaths[0] | Should -BeFalse
  }

  It 'propagates download failures and removes temporary files' {
    Mock Invoke-WebRequest {
      $downloadPaths.Add($OutFile)
      throw 'Feed access denied'
    } -ParameterFilter { $Method -ne 'Put' }
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*Feed access denied*'
    Test-Path -LiteralPath $downloadPaths[0] | Should -BeFalse
    Test-Path -LiteralPath $uploadPaths[0] | Should -BeFalse
  }

  It 'rejects registry errors even in HTTP 200 responses' {
    Mock Invoke-WebRequest {
      @{ StatusCode = 200; Content = '{"errors":[{"detail":"Invalid package"}]}' }
    } -ParameterFilter { $Method -eq 'Put' }
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*Invalid package*'
    Should -Invoke Invoke-WebRequest -Times 0 -ParameterFilter { $Method -ne 'Put' }
  }

  It 'propagates authentication failures instead of treating them as duplicate versions' {
    Mock Invoke-WebRequest {
      @{ StatusCode = 403; Content = 'Feed access denied' }
    } -ParameterFilter { $Method -eq 'Put' }
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*HTTP 403*'
    Should -Invoke Invoke-WebRequest -Times 0 -ParameterFilter { $Method -ne 'Put' }
  }

  It 'rejects conflicting versions with different contents' {
    Mock Invoke-WebRequest { @{ StatusCode = 409; Content = 'Already exists' } } -ParameterFilter { $Method -eq 'Put' }
    Mock Invoke-WebRequest { Set-Content $OutFile 'different crate' } -ParameterFilter { $Method -ne 'Put' }
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*does not match the approved release artifact*'
  }

  It 'requires credentials without making network requests' {
    $env:SYSTEM_ACCESSTOKEN = $null
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*SYSTEM_ACCESSTOKEN is required*'
    Should -Invoke Invoke-WebRequest -Times 0
  }

  It 'rejects packages missing from the release order before making network requests' {
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames 'dependency,missing' } |
      Should -Throw '*missing*not in the release order*'
    Should -Invoke Invoke-WebRequest -Times 0
  }

  It 'rejects a missing approved artifact instead of accepting arbitrary feed contents' {
    Remove-Item ([System.IO.Path]::Combine($artifactPath, 'dependency', 'dependency-1.0.1-beta.1.crate'))
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } | Should -Throw
    Should -Invoke Invoke-WebRequest -Times 0
  }

  It 'rejects mismatched publish metadata before making network requests' {
    @{ name = 'another'; vers = '1.0.1-beta.1' } | ConvertTo-Json |
      Set-Content ([System.IO.Path]::Combine($artifactPath, 'dependency', 'dependency-1.0.1-beta.1.publish.json'))
    { & $scriptPath -ArtifactPath $artifactPath -PackageNames dependency } |
      Should -Throw '*Publish metadata does not match*'
    Should -Invoke Invoke-WebRequest -Times 0
  }
}

Describe 'Cargo publish metadata' {
  It 'preserves renamed, optional, target, build, and alternate-registry dependencies' {
    $package = @{
      name = 'example'; version = '1.0.1'
      manifest_path = [System.IO.Path]::Combine($TestDrive, 'Cargo.toml')
      features = @{ default = @('dep:renamed') }
      dependencies = @(
        @{
          name = 'original'; rename = 'renamed'; req = '^1.2'; kind = $null
          features = @('extra-traits'); optional = $true; uses_default_features = $false
          target = 'cfg(unix)'; registry = $null
        },
        @{
          name = 'builder'; req = '^2'; kind = 'build'; features = @()
          optional = $false; uses_default_features = $true
          target = $null; registry = 'sparse+https://example.test/index/'
        }
      )
    }
    $metadata = Get-CargoPublishMetadata $package | ConvertTo-Json -Depth 100 | ConvertFrom-Json
    $metadata.vers | Should -Be '1.0.1'
    $metadata.features.default | Should -Be @('dep:renamed')
    $dependency = $metadata.deps[0]
    $dependency.name | Should -Be 'original'
    $dependency.explicit_name_in_toml | Should -Be 'renamed'
    $dependency.version_req | Should -Be '^1.2'
    $dependency.features | Should -Be @('extra-traits')
    $dependency.optional | Should -BeTrue
    $dependency.default_features | Should -BeFalse
    $dependency.target | Should -Be 'cfg(unix)'
    $dependency.kind | Should -Be 'normal'
    $dependency.registry | Should -Be 'https://github.com/rust-lang/crates.io-index'
    $metadata.deps[1].kind | Should -Be 'build'
    $metadata.deps[1].registry | Should -Be 'sparse+https://example.test/index/'
  }

  It 'includes readme contents and preserves empty arrays for packages without dependencies' {
    Set-Content ([System.IO.Path]::Combine($TestDrive, 'README.md')) 'Package readme' -NoNewline
    $package = @{
      name = 'example'; version = '1.0.1'; readme = 'README.md'
      manifest_path = [System.IO.Path]::Combine($TestDrive, 'Cargo.toml')
      dependencies = @(); features = @{}; authors = @(); keywords = @(); categories = @()
      rust_version = '1.88'; license = 'MIT'
    }
    $metadata = Get-CargoPublishMetadata $package | ConvertTo-Json -Depth 100 | ConvertFrom-Json
    $metadata.readme | Should -Be 'Package readme'
    $metadata.readme_file | Should -Be 'README.md'
    $metadata.rust_version | Should -Be '1.88'
    $metadata.license | Should -Be 'MIT'
    $metadata.deps.Count | Should -Be 0
    $metadata.authors.Count | Should -Be 0
    $metadata.keywords.Count | Should -Be 0
    $metadata.categories.Count | Should -Be 0
  }
}
