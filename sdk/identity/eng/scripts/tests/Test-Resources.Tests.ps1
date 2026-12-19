# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  $identityRoot = [System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..')
  $postScript = [System.IO.Path]::Combine($identityRoot, 'test-resources-post.ps1')
  $diagnosticScript = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Get-DeploymentDiagnostics.ps1')
  $cleanupScript = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Remove-TestKubeconfig.ps1')
  $tokens = $errors = $null
  $ast = [System.Management.Automation.Language.Parser]::ParseFile($postScript, [ref] $tokens, [ref] $errors)
  if ($errors.Count) {
    throw ($errors -join "`n")
  }
  # Load functions without running the provisioning entry point.
  $functions = $ast.EndBlock.Statements |
    Where-Object { $_ -is [System.Management.Automation.Language.FunctionDefinitionAst] } |
    ForEach-Object { $_.Extent.Text }
  . ([scriptblock]::Create($functions -join "`n"))
  function kubectl {}
  function az {}
}

Describe 'AKS manifest deployment' {
  BeforeEach {
    $ReadinessTimeoutSeconds = 180
    $deployment = @{ Kubeconfig = 'test-config'; Manifest = 'test-pod'; PodName = 'identity'; StorageName = 'storage' }
    Mock kubectl {}
    Mock Wait-IdentityAksEndpoint {}
    Mock Write-IdentityAksDiagnostics {}
    Mock Publish-IdentityVariable {}
  }

  It 'publishes the pod and kubeconfig after in-pod validation' {
    Deploy-IdentityAksManifest @deployment
    Should -Invoke Wait-IdentityAksEndpoint -Exactly -Times 1 -ParameterFilter {
      $Kubeconfig -eq 'test-config' -and $PodName -eq 'identity' -and $StorageName -eq 'storage'
    }
    Should -Invoke Publish-IdentityVariable -Exactly -Times 1 -ParameterFilter {
      $Name -eq 'IDENTITY_AKS_KUBECONFIG' -and $Value -eq 'test-config'
    }
    Should -Invoke Publish-IdentityVariable -Exactly -Times 1 -ParameterFilter {
      $Name -eq 'IDENTITY_AKS_POD_NAME' -and $Value -eq 'identity'
    }
  }

  It 'preserves the endpoint failure and does not publish credentials' {
    Mock Wait-IdentityAksEndpoint { throw 'storage not ready' }
    Mock Write-IdentityAksDiagnostics { throw 'diagnostics unavailable' }
    { Deploy-IdentityAksManifest @deployment } | Should -Throw '*storage not ready*'
    Should -Invoke Write-IdentityAksDiagnostics -Exactly -Times 1
    Should -Invoke Publish-IdentityVariable -Exactly -Times 0
  }

  It 'does not probe or publish when pod readiness fails' {
    Mock kubectl { throw 'pod not ready' } -ParameterFilter { $args -contains '--for=condition=Ready' }
    { Deploy-IdentityAksManifest @deployment } | Should -Throw '*pod not ready*'
    Should -Invoke Write-IdentityAksDiagnostics -Exactly -Times 1
    Should -Invoke Wait-IdentityAksEndpoint -Exactly -Times 0
    Should -Invoke Publish-IdentityVariable -Exactly -Times 0
  }
}

Describe 'AKS endpoint readiness' {
  BeforeEach {
    $AksEndpointReadinessTimeoutSeconds = 10
    $script:clock = [DateTime]::new(2026, 1, 1)
    Mock Get-Date { $script:clock }
    Mock Start-Sleep { $script:clock = $script:clock.AddSeconds(5) }
    $probe = @{ Kubeconfig = 'test-config'; PodName = 'identity'; StorageName = 'storage' }
  }

  It 'retries a transient HTTP error against the pod loopback endpoint' {
    Mock Invoke-IdentityAksProbe {
      if ($TimeoutSeconds -eq 10) { @{ Failure = 'HTTP 500: storage not ready' } } else { @{} }
    }
    Wait-IdentityAksEndpoint @probe
    Should -Invoke Invoke-IdentityAksProbe -Exactly -Times 2 -ParameterFilter {
      $Uri.AbsoluteUri -eq 'http://127.0.0.1:8080/api?test=workload-identity&storage-name=storage'
    }
  }

  It 'reports the last exec failure when the deadline expires' {
    Mock Invoke-IdentityAksProbe { @{ Failure = 'kubectl exec timed out' } }
    { Wait-IdentityAksEndpoint @probe } | Should -Throw '*Timed out waiting for AKS*kubectl exec timed out*'
    Should -Invoke Invoke-IdentityAksProbe -Exactly -Times 2
  }

  It 'does not retry a missing curl executable' {
    Mock Invoke-IdentityAksProbe { @{ Failure = 'curl: executable file not found'; Permanent = $true } }
    { Wait-IdentityAksEndpoint @probe } | Should -Throw '*executable file not found*'
    Should -Invoke Start-Sleep -Exactly -Times 0
  }
}

Describe 'AKS probe subprocess' -Skip:$IsWindows {
  BeforeEach {
    $previousPath = $env:PATH
    $env:PATH = "$TestDrive$([System.IO.Path]::PathSeparator)$previousPath"
    $kubectlPath = [System.IO.Path]::Combine($TestDrive, 'kubectl')
    $command = @{ Kubeconfig = 'path with spaces'; PodName = 'identity'; Uri = 'http://127.0.0.1:8080/api?test=workload-identity&storage-name=storage'; TimeoutSeconds = 5 }
  }

  AfterEach {
    $env:PATH = $previousPath
  }

  It 'checks the exit code and HTTP status from the native process' {
    Set-Content -LiteralPath $kubectlPath -Value @'
#!/bin/sh
[ "$2" = "path with spaces" ] || exit 1
for last do :; done
[ "$last" = "http://127.0.0.1:8080/api?test=workload-identity&storage-name=storage" ] || exit 1
printf '\n503'
'@
    [System.IO.File]::SetUnixFileMode($kubectlPath, [System.IO.UnixFileMode]'UserRead, UserWrite, UserExecute')
    (Invoke-IdentityAksProbe @command).Failure | Should -Be 'HTTP 503: '
    Set-Content -LiteralPath $kubectlPath -Value "#!/bin/sh`nprintf '\n200'`nexit 1"
    (Invoke-IdentityAksProbe @command).Failure | Should -BeLike 'kubectl exec exited with code 1:*'
  }
}

Describe 'Identity kubeconfig cleanup' {
  It 'removes only the generated file and tolerates repeated cleanup' {
    $path = [System.IO.Path]::Combine($TestDrive, 'identity-aks-0123456789abcdef0123456789abcdef.kubeconfig')
    Set-Content -LiteralPath $path -Value 'temporary'
    & $cleanupScript -Kubeconfig $path -TempDirectory $TestDrive
    & $cleanupScript -Kubeconfig $path -TempDirectory $TestDrive
    $path | Should -Not -Exist
  }

  It 'rejects a matching filename outside the agent temporary directory' {
    $path = [System.IO.Path]::Combine($TestDrive, 'identity-aks-0123456789abcdef0123456789abcdef.kubeconfig')
    Set-Content -LiteralPath $path -Value 'do not delete'
    { & $cleanupScript -Kubeconfig $path -TempDirectory ([System.IO.Path]::Combine($TestDrive, 'other')) } |
      Should -Throw '*outside the expected identity test path*'
    $path | Should -Exist
  }
}

Describe 'Azure deployment diagnostic scoping' {
  It 'does not inspect resources when the build and job do not match' {
    Mock az {
      $global:LASTEXITCODE = 0
      '[{"name":"other-job-group","tags":{"BuildId":"123","BuildJob":"other-job","ServiceDirectory":"identity"}}]'
    }
    & $diagnosticScript -BuildId '123' -BuildJob 'this-job'
    Should -Invoke az -Exactly -Times 1
  }
}
