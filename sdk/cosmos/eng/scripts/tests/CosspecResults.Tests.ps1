# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  . ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..', '..', '..', 'eng', 'common', 'scripts', 'common.ps1'))
  $publishScript = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Publish-CosspecResults.ps1')
  $repositoryRoot = $RepoRoot
}

Describe 'Cosspec diagnostic artifact publication' {
  BeforeEach {
    $target = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString(), 'custom target')
    $output = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString(), 'artifacts')
    New-Item -ItemType Directory -Force $target | Out-Null
    Mock Invoke-LoggedCommand { @{ target_directory = $target } | ConvertTo-Json }
    Mock Write-Host
  }

  It 'retains all diagnostic files after <Status> tests' -ForEach @(
    @{ Status = 'successful' }
    @{ Status = 'failed' }
  ) {
    $global:LASTEXITCODE = if ($Status -eq 'failed') { 1 } else { 0 }
    foreach ($prefix in @('', 'x86_64-unknown-linux-gnu')) {
      $run = [System.IO.Path]::Combine($target, $prefix, 'cosspec-results', 'run')
      New-Item -ItemType Directory -Force $run | Out-Null
      foreach ($file in @('manifest.json', 'spec.json', 'run-logs.json')) {
        Set-Content ([System.IO.Path]::Combine($run, $file)) "$Status $prefix $file"
      }
    }

    & $publishScript -OutputDirectory $output

    foreach ($prefix in @('', 'x86_64-unknown-linux-gnu')) {
      foreach ($file in @('manifest.json', 'spec.json', 'run-logs.json')) {
        Get-Content ([System.IO.Path]::Combine($output, $prefix, 'cosspec-results', 'run', $file)) |
          Should -Be "$Status $prefix $file"
      }
    }
    Should -Invoke Write-Host -Times 1 -Exactly -ParameterFilter {
      $Object -like '##vso?artifact.upload *'
    }
    Test-Path "$output.zip" | Should -BeTrue
    $expanded = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString())
    Expand-Archive -LiteralPath "$output.zip" -DestinationPath $expanded
    foreach ($prefix in @('', 'x86_64-unknown-linux-gnu')) {
      foreach ($file in @('manifest.json', 'spec.json', 'run-logs.json')) {
        Get-Content ([System.IO.Path]::Combine($expanded, 'artifacts', $prefix, 'cosspec-results', 'run', $file)) |
          Should -Be "$Status $prefix $file"
      }
    }
  }

  It 'does not publish <State> results' -ForEach @(
    @{ State = 'missing' }
    @{ State = 'empty' }
    @{ State = 'unbuilt' }
  ) {
    if ($State -eq 'empty') {
      New-Item -ItemType Directory ([System.IO.Path]::Combine($target, 'cosspec-results')) | Out-Null
    }
    elseif ($State -eq 'unbuilt') {
      $target = [System.IO.Path]::Combine($target, 'missing')
    }
    & $publishScript -OutputDirectory $output
    Test-Path $output | Should -BeFalse
    Should -Invoke Write-Host -Times 0 -Exactly -ParameterFilter {
      $Object -like '##vso?artifact.upload *'
    }
  }

  It 'surfaces invalid Cargo metadata' {
    Mock Invoke-LoggedCommand { '{}' }
    { & $publishScript -OutputDirectory $output } | Should -Throw '*target directory*'
  }

  It 'has no cosspec-specific publication in shared pipeline job templates' {
    foreach ($job in @('ci.tests.yml', 'live.tests.yml')) {
      $path = [System.IO.Path]::Combine($repositoryRoot, 'eng', 'pipelines', 'templates', 'jobs', $job)
      Get-Content $path -Raw | Should -Not -Match 'cosspec'
    }
  }
}

Describe 'Cosspec package-owned cleanup' {
  BeforeEach {
    $savedEnvironment = @{}
    foreach ($name in @('TF_BUILD', 'BUILD_ARTIFACTSTAGINGDIRECTORY', 'SYSTEM_JOBATTEMPT')) {
      $savedEnvironment[$name] = [Environment]::GetEnvironmentVariable($name)
    }
    $root = [System.IO.Path]::Combine($TestDrive, [guid]::NewGuid().ToString())
    $package = [System.IO.Path]::Combine($root, 'cosspec')
    $scripts = [System.IO.Path]::Combine($root, 'eng', 'scripts')
    New-Item -ItemType Directory -Force $package, $scripts | Out-Null
    $cleanup = [System.IO.Path]::Combine($package, 'Test-Cleanup.ps1')
    Copy-Item ([System.IO.Path]::Combine($repositoryRoot, 'sdk', 'cosmos', 'cosspec', 'Test-Cleanup.ps1')) $cleanup
    Set-Content ([System.IO.Path]::Combine($scripts, 'Publish-CosspecResults.ps1')) @'
param([string]$OutputDirectory)
Set-Content ([System.IO.Path]::Combine($PSScriptRoot, 'published')) $OutputDirectory
if (Test-Path ([System.IO.Path]::Combine($PSScriptRoot, 'fail-publication'))) {
  throw 'Publication failed.'
}
'@
    Set-Content ([System.IO.Path]::Combine($scripts, 'Invoke-CosmosTestCleanup.ps1')) @'
Set-Content ([System.IO.Path]::Combine($PSScriptRoot, 'cleaned')) 'yes'
'@
    $env:TF_BUILD = 'True'
    $env:BUILD_ARTIFACTSTAGINGDIRECTORY = [System.IO.Path]::Combine($root, 'staging')
    $env:SYSTEM_JOBATTEMPT = '2'
  }

  AfterEach {
    foreach ($name in $savedEnvironment.Keys) {
      [Environment]::SetEnvironmentVariable($name, $savedEnvironment[$name])
    }
  }

  It 'publishes through the cosspec cleanup hook in Azure Pipelines' {
    & $cleanup
    Get-Content ([System.IO.Path]::Combine($scripts, 'published')) |
      Should -Be ([System.IO.Path]::Combine($env:BUILD_ARTIFACTSTAGINGDIRECTORY, 'cosspec-results-2'))
    Get-Content ([System.IO.Path]::Combine($scripts, 'cleaned')) | Should -Be 'yes'
  }

  It 'does not publish artifacts when TF_BUILD is <Value>' -ForEach @(
    @{ Value = $null }
    @{ Value = 'False' }
  ) {
    $env:TF_BUILD = $Value
    & $cleanup
    Test-Path ([System.IO.Path]::Combine($scripts, 'published')) | Should -BeFalse
    Get-Content ([System.IO.Path]::Combine($scripts, 'cleaned')) | Should -Be 'yes'
  }

  It 'still releases Cosmos resources when publication fails' {
    Set-Content ([System.IO.Path]::Combine($scripts, 'fail-publication')) ''
    { & $cleanup } | Should -Throw '*Publication failed*'
    Get-Content ([System.IO.Path]::Combine($scripts, 'cleaned')) | Should -Be 'yes'
  }
}
