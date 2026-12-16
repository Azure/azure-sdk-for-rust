#!/usr/bin/env pwsh

# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

#Requires -Version 7.0
[CmdletBinding()]
param(
  [Parameter(Mandatory)]
  [string] $ArtifactPath,

  [Parameter(Mandatory)]
  [string] $PackageNames,

  [ValidatePattern('^[a-zA-Z0-9._-]+/[a-zA-Z0-9._-]+$')]
  [string] $FeedName = 'public/azure-sdk-for-rust-public'
)

$ErrorActionPreference = 'Stop'

if (!$env:SYSTEM_ACCESSTOKEN) {
  throw 'SYSTEM_ACCESSTOKEN is required to publish packages to the dev feed.'
}

$selectedPackages = @($PackageNames.Split(',', [System.StringSplitOptions]::RemoveEmptyEntries).Trim())
if (!$selectedPackages.Count) {
  throw 'At least one package must be selected.'
}

$orderPath = [System.IO.Path]::Combine($ArtifactPath, 'release-order.json')
$releaseOrder = @(Get-Content -Raw $orderPath | ConvertFrom-Json)
foreach ($name in $selectedPackages) {
  if ($name -notmatch '^[a-zA-Z0-9][a-zA-Z0-9_-]*$' -or $name -notin $releaseOrder) {
    throw "Selected package '$name' is not in the release order or has an invalid name."
  }
}

$project, $feed = $FeedName.Split('/')
# Direct publication avoids the crates.io upstream's cooldown for newly released versions.
$feedUrl = "https://pkgs.dev.azure.com/azure-sdk/$project/_packaging/$feed~force-auth/Cargo"
$headers = @{ Authorization = "Bearer $env:SYSTEM_ACCESSTOKEN" }

foreach ($name in $releaseOrder | Where-Object { $_ -in $selectedPackages } | Select-Object -Unique) {
  $metadataPath = [System.IO.Path]::Combine($ArtifactPath, 'PackageInfo', "$name.json")
  $metadata = Get-Content -Raw $metadataPath | ConvertFrom-Json
  $version = $metadata.version
  if ($version -notmatch '^\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?(?:\+[0-9A-Za-z.-]+)?$') {
    throw "Invalid release version '$version' for '$name'."
  }

  $cratePath = [System.IO.Path]::Combine($ArtifactPath, $name, "$name-$version.crate")
  $expectedHash = (Get-FileHash -LiteralPath $cratePath -Algorithm SHA256).Hash
  $publishMetadataPath = [System.IO.Path]::Combine($ArtifactPath, $name, "$name-$version.publish.json")
  $publishJson = Get-Content -Raw $publishMetadataPath
  $publishMetadata = $publishJson | ConvertFrom-Json -Depth 100
  if ($publishMetadata.name -ne $name -or $publishMetadata.vers -ne $version) {
    throw "Publish metadata does not match $name@$version."
  }

  $uploadPath = [System.IO.Path]::GetTempFileName()
  $downloadPath = [System.IO.Path]::GetTempFileName()
  try {
    # Cargo's registry API accepts length-prefixed UTF-8 metadata followed by the exact .crate bytes.
    # https://doc.rust-lang.org/cargo/reference/registry-web-api.html#publish
    $stream = [System.IO.File]::Create($uploadPath)
    $writer = [System.IO.BinaryWriter]::new($stream)
    try {
      $metadataBytes = [System.Text.Encoding]::UTF8.GetBytes($publishJson)
      $writer.Write([uint32]$metadataBytes.Length)
      $writer.Write($metadataBytes)
      $crate = [System.IO.File]::OpenRead($cratePath)
      try {
        $writer.Write([uint32]$crate.Length)
        $crate.CopyTo($stream)
      }
      finally {
        $crate.Dispose()
      }
    }
    finally {
      $writer.Dispose()
    }

    Write-Host "Publishing $name@$version to $FeedName"
    $response = Invoke-WebRequest -Method Put -Uri "$feedUrl/api/v1/crates/new" `
      -Headers ($headers + @{ Accept = 'application/json' }) -ContentType 'application/octet-stream' -InFile $uploadPath `
      -SkipHttpErrorCheck -MaximumRetryCount 3 -RetryIntervalSec 10 -TimeoutSec 120

    if ($response.StatusCode -eq 409) {
      Write-Host "$name@$version already exists; verifying its contents"
    }
    elseif ($response.StatusCode -lt 200 -or $response.StatusCode -ge 300) {
      throw "Publishing $name@$version failed (HTTP $($response.StatusCode)): $($response.Content)"
    }
    elseif ($response.Content) {
      $result = $response.Content | ConvertFrom-Json -Depth 100
      if ($result.errors) {
        throw "Publishing $name@$version failed: $($result.errors.detail -join '; ')"
      }
      foreach ($warning in $result.warnings.other) {
        Write-Host "Registry warning: $warning"
      }
    }

    $escapedVersion = [System.Uri]::EscapeDataString($version)
    $uri = "$feedUrl/api/v1/crates/$name/$escapedVersion/download"
    # Also verify reruns and uploads racing with another publisher, rather than accepting every conflict.
    Invoke-WebRequest -Uri $uri -Headers $headers -OutFile $downloadPath `
      -MaximumRetryCount 6 -RetryIntervalSec 10 -TimeoutSec 120 | Out-Null

    $actualHash = (Get-FileHash -LiteralPath $downloadPath -Algorithm SHA256).Hash
    if ($actualHash -ne $expectedHash) {
      throw "The dev feed's $name@$version does not match the approved release artifact."
    }

    Write-Host "Verified $name@$version in $FeedName (SHA256: $actualHash)"
  }
  finally {
    Remove-Item -LiteralPath $uploadPath, $downloadPath -Force
  }
}
