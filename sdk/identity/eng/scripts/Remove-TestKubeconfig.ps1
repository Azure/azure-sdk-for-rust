# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

[CmdletBinding()]
param(
  [string] $Kubeconfig = $env:IDENTITY_AKS_KUBECONFIG,
  [string] $TempDirectory = $env:AGENT_TEMPDIRECTORY
)

$ErrorActionPreference = 'Stop'
if (!$Kubeconfig) {
  return
}

if (!$TempDirectory -or ![System.IO.Path]::IsPathFullyQualified($Kubeconfig) -or
    [System.IO.Path]::GetFileName($Kubeconfig) -cnotmatch '^identity-aks-[0-9a-f]{32}\.kubeconfig$' -or
    [System.IO.Path]::GetDirectoryName([System.IO.Path]::GetFullPath($Kubeconfig)) -cne
    [System.IO.Path]::TrimEndingDirectorySeparator([System.IO.Path]::GetFullPath($TempDirectory))) {
  throw 'Refusing to remove a kubeconfig outside the expected identity test path'
}

if (Test-Path -LiteralPath $Kubeconfig -PathType Leaf) {
  Remove-Item -LiteralPath $Kubeconfig -Force
}
