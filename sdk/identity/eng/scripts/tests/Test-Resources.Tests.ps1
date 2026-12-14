# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
  $identityRoot = [System.IO.Path]::Combine($PSScriptRoot, '..', '..', '..')
  $postScript = [System.IO.Path]::Combine($identityRoot, 'test-resources-post.ps1')
  $diagnosticScript = [System.IO.Path]::Combine($PSScriptRoot, '..', 'Get-DeploymentDiagnostics.ps1')

  function Get-IdentityDiagnosticFunctions([string] $Path) {
    $tokens = $errors = $null
    $ast = [System.Management.Automation.Language.Parser]::ParseFile($Path, [ref] $tokens, [ref] $errors)
    if ($errors.Count) {
      throw ($errors -join "`n")
    }
    $functions = $ast.EndBlock.Statements |
      Where-Object { $_ -is [System.Management.Automation.Language.FunctionDefinitionAst] } |
      ForEach-Object { $_.Extent.Text }
    [scriptblock]::Create($functions -join "`n")
  }

  # Load functions without running the provisioning entry point.
  . (Get-IdentityDiagnosticFunctions $postScript)
  . (Get-IdentityDiagnosticFunctions $diagnosticScript)

  function kubectl {}
  function az {}
}

Describe 'AKS manifest deployment' {
  BeforeEach {
    $ReadinessTimeoutSeconds = 180
    $CI = $false
    $deployment = @{ Kubeconfig = 'test-config'; Manifest = 'test-pod'; PodName = 'identity'; StorageName = 'storage' }
    Mock kubectl {}
    Mock Wait-IdentityAddress { '192.0.2.10' }
    Mock Wait-IdentityEndpoint {}
    Mock Write-IdentityAksDiagnostics {}
    Mock Write-IdentityAksClientRoute {}
    Mock Test-IdentityAksPodEndpoint {}
    Mock Publish-IdentityVariable {}
  }

  It 'publishes the public address only after successful endpoint validation' {
    Deploy-IdentityAksManifest @deployment
    Should -Invoke Wait-IdentityEndpoint -Exactly -Times 1 -ParameterFilter {
      $Uri.Host -eq '192.0.2.10' -and $Uri.Query -eq '?test=workload-identity&storage-name=storage'
    }
    Should -Invoke Publish-IdentityVariable -Exactly -Times 1 -ParameterFilter {
      $Name -eq 'IDENTITY_AKS_IP' -and $Value -eq '192.0.2.10'
    }
    Should -Invoke Test-IdentityAksPodEndpoint -Exactly -Times 0
  }

  It 'does not publish the address even if the pod endpoint diagnostics succeed' {
    Mock Wait-IdentityEndpoint { throw 'public TCP timeout' }
    { Deploy-IdentityAksManifest @deployment } | Should -Throw '*public TCP timeout*'
    Should -Invoke Write-IdentityAksDiagnostics -Exactly -Times 1
    Should -Invoke Test-IdentityAksPodEndpoint -Exactly -Times 1
    Should -Invoke Publish-IdentityVariable -Exactly -Times 0
  }

  It 'collects diagnostics on an early failure and preserves the original error' {
    Mock Wait-IdentityAddress { throw 'Service IP was not assigned' }
    Mock Write-IdentityAksDiagnostics { throw 'diagnostics unavailable' }
    { Deploy-IdentityAksManifest @deployment } | Should -Throw '*Service IP was not assigned*'
    Should -Invoke Write-IdentityAksDiagnostics -Exactly -Times 1
    Should -Invoke Test-IdentityAksPodEndpoint -Exactly -Times 0
    Should -Invoke Publish-IdentityVariable -Exactly -Times 0
  }
}

Describe 'AKS endpoint phases' {
  BeforeEach {
    $EndpointReadinessTimeoutSeconds = 5
    $script:clock = [DateTime]::new(2026, 1, 1)
    Mock Get-Date { $script:clock }
    Mock Start-Sleep { $script:clock = $script:clock.AddSeconds(5) }
    Mock Test-IdentityTcpConnection {}
    Mock Invoke-WebRequest { @{ StatusCode = 404 } } -ParameterFilter { $Uri.AbsolutePath -eq '/' }
    Mock Invoke-WebRequest { @{ StatusCode = 500; Content = 'storage rejected the request' } } -ParameterFilter { $Uri.AbsolutePath -eq '/api' }
  }

  It 'reports TCP failure without calling the application' {
    Mock Test-IdentityTcpConnection { throw [System.TimeoutException]::new('timed out') }
    { Wait-IdentityEndpoint -Name AKS -Uri 'http://192.0.2.10:8080/api' } | Should -Throw '*TCP connectivity: timed out*'
    Should -Invoke Invoke-WebRequest -Exactly -Times 0
  }

  It 'distinguishes a reachable endpoint with a storage failure' {
    { Wait-IdentityEndpoint -Name AKS -Uri 'http://192.0.2.10:8080/api' } |
      Should -Throw '*Authentication and storage access: HTTP 500: storage rejected the request*'
  }
}

Describe 'AKS diagnostic port forwarding' {
  BeforeEach {
    $script:tunnel = [pscustomobject] @{
      StandardOutput = [System.IO.StringReader]::new("Forwarding from 127.0.0.1:12345 -> 8080`n")
      HasExited = $false
      Disposed = $false
    }
    $tunnel | Add-Member -MemberType ScriptMethod -Name Kill -Value { $this.HasExited = $true }
    $tunnel | Add-Member -MemberType ScriptMethod -Name WaitForExit -Value { $true }
    $tunnel | Add-Member -MemberType ScriptMethod -Name Dispose -Value {
      $this.StandardOutput.Dispose()
      $this.Disposed = $true
    }
    Mock Start-IdentityAksPortForward { $script:tunnel }
    Mock Invoke-WebRequest { @{ StatusCode = 200 } }
    $probe = @{ Kubeconfig = 'test-config'; PodName = 'identity'; Uri = 'http://192.0.2.10:8080/api?test=workload-identity' }
  }

  It 'probes the loopback URL and disposes the child process' {
    Test-IdentityAksPodEndpoint @probe
    Should -Invoke Invoke-WebRequest -Exactly -Times 1 -ParameterFilter {
      $NoProxy -and $Uri.AbsoluteUri -eq 'http://127.0.0.1:12345/api?test=workload-identity'
    }
    $tunnel.HasExited | Should -BeTrue
    $tunnel.Disposed | Should -BeTrue
  }

  It 'disposes the child process when the HTTP check throws' {
    Mock Invoke-WebRequest { throw 'probe failed' }
    { Test-IdentityAksPodEndpoint @probe } | Should -Throw '*probe failed*'
    $tunnel.HasExited | Should -BeTrue
    $tunnel.Disposed | Should -BeTrue
  }
}

Describe 'Azure network diagnostic scoping' {
  It 'does not inspect resources when the build and job do not match' {
    Mock az {
      $global:LASTEXITCODE = 0
      '[{"name":"other-job-group","tags":{"BuildId":"123","BuildJob":"other-job","ServiceDirectory":"identity"}}]'
    }
    & $diagnosticScript -BuildId '123' -BuildJob 'this-job' -AksFrontendIp '192.0.2.10'
    Should -Invoke az -Exactly -Times 1
  }

  It 'collects metrics and rules only for the frontend associated with the Service IP' {
    Mock Invoke-IdentityAzDiagnostic { @{ id = '/pip/test' } } -ParameterFilter { $Label -eq 'AKS Service public IP' }
    Mock Invoke-IdentityAzDiagnostic {
      @{ id = '/lb/other'; frontends = @(@{ id = '/frontend/other'; publicIp = '/pip/other' }) }
      @{
        id = '/lb/selected'
        frontends = @(@{ id = '/frontend/selected'; publicIp = '/pip/test' })
        rules = @(
          @{ name = 'selected-rule'; frontendPort = 8080; frontendIpConfiguration = @{ id = '/frontend/selected' } },
          @{ name = 'other-frontend'; frontendPort = 8080; frontendIpConfiguration = @{ id = '/frontend/other' } },
          @{ name = 'other-port'; frontendPort = 80; frontendIpConfiguration = @{ id = '/frontend/selected' } }
        )
      }
    } -ParameterFilter { $Label -eq 'AKS load balancers' }
    Mock Invoke-IdentityAzDiagnostic {} -ParameterFilter { $Label -eq 'AKS Service load balancer health' }
    Mock Write-IdentityDiagnosticRecords {}

    Write-IdentityLoadBalancerDiagnostics -NodeResourceGroup 'test-node-group' -FrontendIp '192.0.2.10'

    Should -Invoke Invoke-IdentityAzDiagnostic -Exactly -Times 1 -ParameterFilter {
      $Label -eq 'AKS Service load balancer health' -and $Arguments -contains '/lb/selected'
    }
    Should -Invoke Write-IdentityDiagnosticRecords -Exactly -Times 1 -ParameterFilter {
      $Label -eq 'AKS Service load balancer' -and $Records[0].rules.name -eq 'selected-rule' -and $Records[0].rules.Count -eq 1
    }
  }
}
