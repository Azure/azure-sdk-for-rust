# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

[CmdletBinding()]
param(
  [ValidatePattern('^\d+$')]
  [string] $BuildId = $env:BUILD_BUILDID,

  [string] $BuildJob = $env:AGENT_JOBNAME,

  [string] $AksFrontendIp = $env:IDENTITY_AKS_DIAGNOSTIC_IP
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

if ([string]::IsNullOrWhiteSpace($BuildId) -or [string]::IsNullOrWhiteSpace($BuildJob)) {
  throw 'BuildId and BuildJob are required to scope identity deployment diagnostics'
}

if ($AksFrontendIp) {
  $address = $null
  if ([System.Net.IPAddress]::TryParse($AksFrontendIp, [ref] $address)) {
    $AksFrontendIp = $address.ToString()
  } else {
    Write-Warning 'Ignoring an invalid AKS diagnostic frontend IP'
    $AksFrontendIp = $null
  }
}

function Invoke-IdentityAzDiagnostic {
  param([string] $Label, [string[]] $Arguments)

  Write-Host "Identity deployment diagnostic: $Label"
  try {
    $output = & az @Arguments --only-show-errors --output json 2>&1
    if ($LASTEXITCODE -ne 0) {
      $detail = ($output -join "`n")
      if ($detail.Length -gt 2048) {
        $detail = $detail.Substring(0, 2048) + ' [truncated]'
      }
      Write-Warning "$Label failed (exit $LASTEXITCODE): $detail"
      return
    }
    ($output -join "`n") | ConvertFrom-Json
  }
  catch {
    Write-Warning "$Label unavailable: $($_.Exception.Message)"
  }
}

function Write-IdentityDiagnosticRecords {
  param([string] $Label, [object[]] $Records)

  if (!$Records.Count) {
    Write-Host "No records returned for $Label; resources or deployment history may already have been removed. See any diagnostic warnings above."
    return
  }
  foreach ($record in $Records) {
    # Activity Log status messages may contain serialized provider error details.
    if ($null -ne $record.message) {
      $message = if ($record.message -is [string]) { $record.message } else { $record.message | ConvertTo-Json -Depth 10 -Compress }
      if ($message.Length -gt 2048) {
        $record.message = $message.Substring(0, 2048) + ' [truncated]'
      }
    }
    Write-Host ($record | ConvertTo-Json -Depth 10)
  }
}

function Write-IdentityActivityFailures {
  param([string] $ResourceGroup)

  $records = @(Invoke-IdentityAzDiagnostic -Label "Activity Log for $ResourceGroup" -Arguments @(
    'monitor', 'activity-log', 'list', '--resource-group', $ResourceGroup,
    '--offset', '2h', '--max-events', '50', '--status', 'Failed',
    '--query', '[].{time:eventTimestamp,operation:operationName.value,status:status.value,resource:resourceId,correlationId:correlationId,message:properties.statusMessage}'
  ))
  Write-IdentityDiagnosticRecords -Label "failed operations in $ResourceGroup" -Records $records
}

function Write-IdentityLoadBalancerDiagnostics {
  param([string] $NodeResourceGroup, [string] $FrontendIp)

  $publicIps = @(Invoke-IdentityAzDiagnostic -Label 'AKS Service public IP' -Arguments @(
    'network', 'public-ip', 'list', '--resource-group', $NodeResourceGroup,
    '--query', "[?ipAddress=='$FrontendIp'].{id:id,address:ipAddress,state:provisioningState}"
  ))
  Write-IdentityDiagnosticRecords -Label 'AKS Service public IP' -Records $publicIps
  if (!$publicIps.Count) {
    return
  }

  $loadBalancers = @(Invoke-IdentityAzDiagnostic -Label 'AKS load balancers' -Arguments @(
    'network', 'lb', 'list', '--resource-group', $NodeResourceGroup,
    '--query', '[].{id:id,sku:sku.name,state:provisioningState,frontends:frontendIpConfigurations[].{id:id,publicIp:publicIPAddress.id},rules:loadBalancingRules,probes:probes,backends:backendAddressPools}'
  ))
  $matched = $false
  foreach ($lb in $loadBalancers) {
    $frontends = @($lb.frontends | Where-Object { $_.publicIp -and $_.publicIp -in $publicIps.id })
    if (!$frontends.Count) {
      continue
    }
    $matched = $true
    $rules = @($lb.rules | Where-Object {
      $_.frontendIpConfiguration.id -in $frontends.id -and $_.frontendPort -eq 8080
    })
    if (!$rules.Count) {
      Write-Warning 'The AKS Service frontend has no load-balancing rule for port 8080'
    }
    Write-IdentityDiagnosticRecords -Label 'AKS Service load balancer' -Records @(@{
      id = $lb.id
      sku = $lb.sku
      state = $lb.state
      frontends = $frontends
      rules = $rules
      probes = @($lb.probes | Where-Object { $_.id -in $rules.probe.id })
      backends = @($lb.backends | Where-Object {
        $_.id -in $rules.backendAddressPool.id -or $_.id -in $rules.backendAddressPools.id
      })
    })
    $metrics = @(Invoke-IdentityAzDiagnostic -Label 'AKS Service load balancer health' -Arguments @(
      'monitor', 'metrics', 'list', '--resource', $lb.id, '--metrics', 'DipAvailability', 'VipAvailability',
      '--aggregation', 'Average', '--interval', 'PT1M',
      '--start-time', [DateTime]::UtcNow.AddMinutes(-20).ToString('o'),
      '--filter', "FrontendIPAddress eq '$FrontendIp' and FrontendPort eq '8080'",
      '--query', 'value[].{metric:name.value,series:timeseries[].{dimensions:metadatavalues,points:data[?average!=`null`]}}'
    ))
    Write-IdentityDiagnosticRecords -Label 'AKS Service load balancer health' -Records $metrics
  }
  if (!$matched) {
    Write-Warning 'No AKS load balancer frontend could be correlated with the Service public IP'
  }
}

function Write-IdentityNodeNetworkDiagnostics {
  param([string] $NodeResourceGroup, [string] $ScaleSet)

  $interfaces = @(Invoke-IdentityAzDiagnostic -Label "Network interfaces for $ScaleSet" -Arguments @(
    'vmss', 'nic', 'list', '--resource-group', $NodeResourceGroup, '--vmss-name', $ScaleSet,
    '--query', '[].{id:id,nsg:networkSecurityGroup.id,subnets:ipConfigurations[].subnet.id}'
  ))
  Write-IdentityDiagnosticRecords -Label "network interfaces for $ScaleSet" -Records $interfaces

  foreach ($interface in $interfaces) {
    if ($interface.id -match '/providers/Microsoft\.Network/networkInterfaces/[^/]+$') {
      $effectiveRules = @(Invoke-IdentityAzDiagnostic -Label 'AKS node effective security rules' -Arguments @(
        'network', 'nic', 'list-effective-nsg', '--ids', $interface.id
      ))
      Write-IdentityDiagnosticRecords -Label 'AKS node effective security rules' -Records $effectiveRules
      $effectiveRoutes = @(Invoke-IdentityAzDiagnostic -Label 'AKS node effective routes' -Arguments @(
        'network', 'nic', 'show-effective-route-table', '--ids', $interface.id
      ))
      Write-IdentityDiagnosticRecords -Label 'AKS node effective routes' -Records $effectiveRoutes
    } else {
      Write-Host "Using attached NSG and subnet configuration for scale-set NIC $($interface.id); the NIC effective-rule commands require a standalone NIC ID."
    }
  }

  $nsgIds = @($interfaces.nsg)
  $subnetIds = @($interfaces | ForEach-Object { $_.subnets } | Where-Object { $_ } | Sort-Object -Unique)
  foreach ($subnetId in $subnetIds) {
    $subnet = Invoke-IdentityAzDiagnostic -Label 'AKS node subnet' -Arguments @(
      'network', 'vnet', 'subnet', 'show', '--ids', $subnetId,
      '--query', '{id:id,nsg:networkSecurityGroup.id,routeTable:routeTable.id}'
    )
    Write-IdentityDiagnosticRecords -Label 'AKS node subnet' -Records @($subnet | Where-Object { $_ })
    $nsgIds += $subnet.nsg
    if ($subnet.routeTable) {
      $routes = @(Invoke-IdentityAzDiagnostic -Label 'AKS node subnet route table' -Arguments @(
        'network', 'route-table', 'show', '--ids', $subnet.routeTable,
        '--query', '{id:id,disableBgpRoutePropagation:disableBgpRoutePropagation,routes:routes}'
      ))
      Write-IdentityDiagnosticRecords -Label 'AKS node subnet route table' -Records $routes
    }
  }
  foreach ($nsgId in ($nsgIds | Where-Object { $_ } | Sort-Object -Unique)) {
    $rules = @(Invoke-IdentityAzDiagnostic -Label 'AKS node inbound security rules' -Arguments @(
      'network', 'nsg', 'show', '--ids', $nsgId,
      '--query', '{id:id,custom:securityRules[?direction==`Inbound`],defaults:defaultSecurityRules[?direction==`Inbound`]}'
    ))
    Write-IdentityDiagnosticRecords -Label 'AKS node inbound security rules' -Records $rules
  }
}

$groups = @(Invoke-IdentityAzDiagnostic -Label 'Find resource group for this build and job' -Arguments @(
  'group', 'list', '--tag', "BuildId=$BuildId",
  '--query', '[].{name:name,state:properties.provisioningState,tags:tags}'
))
$matchingGroups = @($groups | Where-Object {
  $_.tags.BuildId -ceq $BuildId -and $_.tags.BuildJob -ceq $BuildJob -and $_.tags.ServiceDirectory -ceq 'identity'
})
if ($matchingGroups.Count -ne 1) {
  Write-Warning "Expected one identity resource group for build $BuildId and job $BuildJob, found $($matchingGroups.Count). Discovery may be unavailable or cleanup may have removed it; no other resource groups will be inspected."
  return
}

$group = $matchingGroups[0]
Write-Host "Identity resource group: $($group.name), state: $($group.state)"
$deployments = @(Invoke-IdentityAzDiagnostic -Label 'Deployment state' -Arguments @(
  'deployment', 'group', 'list', '--resource-group', $group.name,
  '--query', '[].{name:name,state:properties.provisioningState,time:properties.timestamp,correlationId:properties.correlationId,errorCode:properties.error.code,message:properties.error.message}'
))
if ($deployments.Count) {
  Write-IdentityDiagnosticRecords -Label 'deployments' -Records $deployments
} else {
  Write-Host 'No ARM deployment records returned. The deployment wrapper may remove completed records while retaining the resources.'
}
foreach ($deployment in $deployments) {
  $operations = @(Invoke-IdentityAzDiagnostic -Label "Operations for $($deployment.name)" -Arguments @(
    'deployment', 'operation', 'group', 'list', '--resource-group', $group.name, '--name', $deployment.name,
    '--query', '[?properties.provisioningState!=`Succeeded`].{time:properties.timestamp,state:properties.provisioningState,resource:properties.targetResource.id,message:properties.statusMessage}'
  ))
  Write-IdentityDiagnosticRecords -Label 'incomplete deployment operations' -Records $operations
}
Write-IdentityActivityFailures -ResourceGroup $group.name

$clusters = @(Invoke-IdentityAzDiagnostic -Label 'AKS provisioning state' -Arguments @(
  'aks', 'list', '--resource-group', $group.name,
  '--query', '[].{name:name,state:provisioningState,location:location,version:currentKubernetesVersion,nodeResourceGroup:nodeResourceGroup,network:networkProfile,pools:agentPoolProfiles[].{name:name,state:provisioningState}}'
))
Write-IdentityDiagnosticRecords -Label 'AKS clusters' -Records $clusters
foreach ($cluster in $clusters) {
  if ([string]::IsNullOrWhiteSpace($cluster.nodeResourceGroup)) {
    Write-Warning "No node resource group is available for $($cluster.name)"
    continue
  }
  if ($AksFrontendIp) {
    Write-IdentityLoadBalancerDiagnostics -NodeResourceGroup $cluster.nodeResourceGroup -FrontendIp $AksFrontendIp
  }
  $scaleSets = @(Invoke-IdentityAzDiagnostic -Label "Worker scale sets for $($cluster.name)" -Arguments @(
    'vmss', 'list', '--resource-group', $cluster.nodeResourceGroup,
    '--query', '[].{name:name,state:provisioningState,capacity:sku.capacity}'
  ))
  Write-IdentityDiagnosticRecords -Label 'worker scale sets' -Records $scaleSets
  foreach ($scaleSet in $scaleSets) {
    if ($AksFrontendIp) {
      Write-IdentityNodeNetworkDiagnostics -NodeResourceGroup $cluster.nodeResourceGroup -ScaleSet $scaleSet.name
    }
    $instances = @(Invoke-IdentityAzDiagnostic -Label "Instances in $($scaleSet.name)" -Arguments @(
      'vmss', 'list-instances', '--resource-group', $cluster.nodeResourceGroup, '--name', $scaleSet.name,
      '--expand', 'instanceView',
      '--query', '[].{instance:instanceId,state:provisioningState,statuses:instanceView.statuses[].{code:code,message:message}}'
    ))
    Write-IdentityDiagnosticRecords -Label 'worker instances' -Records $instances
  }
  Write-IdentityActivityFailures -ResourceGroup $cluster.nodeResourceGroup
}
