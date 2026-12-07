# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  . ([System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'common', 'scripts', 'common.ps1'))
  $stageScript = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Stage-CosspecResults.ps1')
  $repositoryRoot = $RepoRoot
}

Describe 'Cosspec diagnostic artifact staging' {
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

    & $stageScript -OutputDirectory $output

    foreach ($prefix in @('', 'x86_64-unknown-linux-gnu')) {
      foreach ($file in @('manifest.json', 'spec.json', 'run-logs.json')) {
        Get-Content ([System.IO.Path]::Combine($output, $prefix, 'cosspec-results', 'run', $file)) |
          Should -Be "$Status $prefix $file"
      }
    }
    Should -Invoke Write-Host -Times 1 -Exactly -ParameterFilter {
      $Object -eq '##vso[task.setvariable variable=HasCosspecResults]true'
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
    & $stageScript -OutputDirectory $output
    Test-Path $output | Should -BeFalse
    Should -Invoke Write-Host -Times 0 -Exactly -ParameterFilter {
      $Object -eq '##vso[task.setvariable variable=HasCosspecResults]true'
    }
  }

  It 'surfaces invalid Cargo metadata' {
    Mock Invoke-LoggedCommand { '{}' }
    { & $stageScript -OutputDirectory $output } | Should -Throw '*target directory*'
  }

  It 'stages after test failures and publishes through the shared artifact template in both job types' {
    $templatePath = '/eng/pipelines/templates/steps/publish-cosspec-results.yml'
    $template = LoadFrom-Yaml ([System.IO.Path]::Combine($repositoryRoot, $templatePath.TrimStart('/')))
    $template.steps[0].condition | Should -Be 'succeededOrFailed()'
    $template.steps[1].template | Should -Be '/eng/common/pipelines/templates/steps/publish-1es-artifact.yml'
    $template.steps[1].parameters.CustomCondition | Should -Be "eq(variables['HasCosspecResults'], 'true')"
    $template.steps[1].parameters.ArtifactName | Should -Be 'cosspec-results-$(System.JobId)-$(System.JobAttempt)'
    foreach ($job in @('ci.tests.yml', 'live.tests.yml')) {
      $pipeline = LoadFrom-Yaml ([System.IO.Path]::Combine($repositoryRoot, 'eng', 'pipelines', 'templates', 'jobs', $job))
      @($pipeline.jobs[0].steps | Where-Object template -eq $templatePath).Count | Should -Be 1
    }
  }
}
