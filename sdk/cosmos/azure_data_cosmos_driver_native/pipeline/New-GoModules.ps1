# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cspell:ignore syso

#Requires -Version 7.0

<#
.SYNOPSIS
    Generate the per-target Go modules for the Azure/azure-cosmos-driver
    repository layout.

.DESCRIPTION
    Reads build-matrix.json and the per-artifact
    rust-driver-native-interface-metadata.json files produced by
    Build-NativeMatrix.ps1, then emits — for each matrix row — the m x n files:

        <module_path>/go.mod
        <module_path>/link_<goos>_<goarch>.go
        <module_path>/libazurecosmosdriver.a
        <module_path>/azurecosmosdriver.h
        <module_path>/NOTICE.txt              (only with -NoticeRoot)
        <module_path>/sbom.spdx.json          (only with -IncludeTargetSbom)
        <module_path>/sbom.spdx3.json         (only with -IncludeTargetSbom)
        <module_path>/libazurecosmosdriver.spdx.json (only with -IncludeTargetSbom)

    The captured `native-static-libs` from each metadata file and any
    target-specific static runtime flags from build-matrix.json are spliced into
    the cgo `#cgo LDFLAGS:` line.

    Linux glibc and musl use distinct modules. The unmarked linux/<arch> module
    contains glibc, while linux/<arch>-musl contains musl. This follows the Go
    distribution design and avoids requiring consumers to select the native
    archive with a custom build tag.

.PARAMETER ArtifactRoot
    Directory containing <target-id>/ produced by Build-NativeMatrix.ps1.
    Default: ./artifacts under this folder.

.PARAMETER OutputRoot
    Root of the generated Azure/azure-cosmos-driver layout.
    Default: ./generated/azure-cosmos-driver under this folder.

.PARAMETER TargetId
    Optional filter: generate the matching matrix row id(s).

.PARAMETER SkipNativeCopy
    Skip copying the static archive (e.g. when it is fetched separately in CI).
    The header and per-target metadata remain required.

.PARAMETER NoticeRoot
    Directory containing <module_path>/NOTICE.txt for every selected target,
    produced by the third-party notice generator. When set, each module gets
    its NOTICE.txt and provenance.json moves to schema 3, binding every notice
    by SHA256. Run this before 1ES SBOM generation so the signature covers
    the notices.

.PARAMETER IncludeTargetSbom
    Copy each target's 1ES SBOMs, <ArtifactRoot>/<target-id>/_manifest/
    spdx_2.2/manifest.spdx.json and spdx_3.0/manifest.spdx.json, into its
    module as sbom.spdx.json and sbom.spdx3.json, alongside the SPDX 2.3
    libazurecosmosdriver.spdx.json from New-NativeDriverSbom.ps1. Bind all
    three in schema 3 provenance. The original 1ES bytes are needed to
    resolve the combined SBOM's external document references.
#>
[CmdletBinding()]
param(
    [string]   $ArtifactRoot,
    [string]   $OutputRoot,
    [string[]] $TargetId,
    [switch]   $SkipNativeCopy,
    [string]   $MatrixPath = (Join-Path $PSScriptRoot 'build-matrix.json'),
    [string]   $ToolchainConfigPath,
    [string]   $NoticeRoot,
    [switch]   $IncludeTargetSbom
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$PipelineDir = $PSScriptRoot
$MetadataFilename = 'rust-driver-native-interface-metadata.json'
. ([System.IO.Path]::Combine(
    $PipelineDir,
    '..',
    '..',
    '..',
    '..',
    'eng',
    'common',
    'scripts',
    'common.ps1'
))
if (-not (Get-Variable -Name RepoRoot -ValueOnly -ErrorAction Ignore)) {
    throw "eng/common/scripts/common.ps1 did not define RepoRoot."
}
. ([System.IO.Path]::Combine($RepoRoot, 'eng', 'scripts', 'shared', 'common.ps1'))

if (-not $ToolchainConfigPath) {
    $ToolchainConfigPath = [System.IO.Path]::Combine(
        $RepoRoot,
        'eng',
        'templates',
        'ms-rust-toolchain.toml'
    )
}
$microsoftRustConfig = Get-MicrosoftRustToolchainConfiguration -Path $ToolchainConfigPath

if (-not $ArtifactRoot) { $ArtifactRoot = Join-Path $PipelineDir 'artifacts' }
if (-not $OutputRoot)   { $OutputRoot   = Join-Path $PipelineDir 'generated' 'azure-cosmos-driver' }

$matrix = Get-Content $MatrixPath -Raw | ConvertFrom-Json
$allRows = @($matrix.targets)
$rows = $allRows
if ($TargetId) {
    $rows = @($allRows | Where-Object { $TargetId -contains $_.id })
}
if (-not $rows) { throw "No matching targets for filter: $($TargetId -join ', ')" }

function Test-Property {
    param(
        [Parameter(Mandatory = $true)]
        [object]$Object,

        [Parameter(Mandatory = $true)]
        [string]$Name
    )

    $null -ne $Object -and $Object.PSObject.Properties.Name -contains $Name
}

function Assert-MetadataValue {
    param(
        [Parameter(Mandatory = $true)]
        [string]$TargetId,

        [Parameter(Mandatory = $true)]
        [object]$Metadata,

        [Parameter(Mandatory = $true)]
        [string]$Name,

        [AllowNull()]
        [object]$Expected
    )

    if (-not (Test-Property -Object $Metadata -Name $Name)) {
        throw "[$TargetId] metadata is missing '$Name'."
    }

    $actual = $Metadata.$Name
    if ($null -eq $Expected) {
        if ($null -ne $actual) {
            throw "[$TargetId] metadata '$Name' mismatch: expected null, found '$actual'."
        }
        return
    }

    if ([string]$actual -cne [string]$Expected) {
        throw "[$TargetId] metadata '$Name' mismatch: expected '$Expected', found '$actual'."
    }
}

function Get-RequiredMetadataString {
    param(
        [Parameter(Mandatory = $true)]
        [string]$TargetId,

        [Parameter(Mandatory = $true)]
        [object]$Object,

        [Parameter(Mandatory = $true)]
        [string]$Name
    )

    if (
        -not (Test-Property -Object $Object -Name $Name) -or
        [string]::IsNullOrWhiteSpace([string]$Object.$Name)
    ) {
        throw "[$TargetId] metadata is missing non-empty '$Name'."
    }

    return [string]$Object.$Name
}

function Get-FileSha256 {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    (Get-FileHash $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function Assert-FileHash {
    param(
        [Parameter(Mandatory = $true)]
        [string]$TargetId,

        [Parameter(Mandatory = $true)]
        [string]$Description,

        [Parameter(Mandatory = $true)]
        [string]$Path,

        [Parameter(Mandatory = $true)]
        [string]$ExpectedHash
    )

    $actualHash = Get-FileSha256 -Path $Path
    if ($actualHash -cne $ExpectedHash.ToLowerInvariant()) {
        throw "[$TargetId] $Description SHA256 mismatch: metadata records '$ExpectedHash', file is '$actualHash'."
    }
}

function Write-GeneratedTextFile {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path,

        [Parameter(Mandatory = $true)]
        [string]$Content
    )

    $normalizedContent = $Content.Replace("`r`n", "`n").Replace("`r", "`n")
    if (-not $normalizedContent.EndsWith("`n")) {
        $normalizedContent += "`n"
    }
    [IO.File]::WriteAllText($Path, $normalizedContent, [Text.UTF8Encoding]::new($false))
}

$verifiedArtifacts = @{}
$releaseIdentity = $null
$releaseHeaderHash = $null

foreach ($row in $rows) {
    $targetRoot = Join-Path $ArtifactRoot $row.id
    $manifestPath = Join-Path $targetRoot $MetadataFilename
    if (-not (Test-Path $manifestPath -PathType Leaf)) {
        throw "[$($row.id)] missing $MetadataFilename; run Build-NativeMatrix.ps1 first."
    }

    $metadata = Get-Content $manifestPath -Raw | ConvertFrom-Json
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'schema_version' -Expected 4
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'artifact_id' -Expected $row.id
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'triple' -Expected $row.triple
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'goos' -Expected $row.goos
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'goarch' -Expected $row.goarch
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'libc' -Expected $row.libc
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'native_interface_crate' -Expected $matrix.native_interface_crate
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata -Name 'rust_driver_crate' -Expected $matrix.rust_driver_crate

    foreach ($name in @(
        'source_commit',
        'native_interface_version',
        'rust_driver_version',
        'rustc_native_static_libs',
        'native_static_libs',
        'static_library',
        'header',
        'toolchain'
    )) {
        if (-not (Test-Property -Object $metadata -Name $name)) {
            throw "[$($row.id)] metadata is missing '$name'."
        }
    }
    if (-not $metadata.source_commit) {
        throw "[$($row.id)] metadata 'source_commit' must not be empty."
    }
    if (-not $metadata.native_interface_version -or -not $metadata.rust_driver_version) {
        throw "[$($row.id)] metadata package versions must not be empty."
    }

    $toolchain = $metadata.toolchain
    $provider = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'provider'
    if ($provider -cne 'microsoft') {
        throw "[$($row.id)] metadata toolchain provider must be 'microsoft', found '$provider'."
    }

    if (-not (Test-Property -Object $toolchain -Name 'manager')) {
        throw "[$($row.id)] metadata toolchain is missing 'manager'."
    }
    $managerExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain.manager `
        -Name 'executable'
    $managerName = [System.IO.Path]::GetFileNameWithoutExtension($managerExecutable)
    if ($managerName -cne 'msrustup') {
        throw "[$($row.id)] metadata toolchain manager must be msrustup, found '$managerExecutable'."
    }
    $managerVersion = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain.manager `
        -Name 'version'

    $channel = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'channel'
    if ($channel -notmatch '^ms-prod-\d+(?:\.\d+)+$') {
        throw "[$($row.id)] metadata Microsoft Rust channel '$channel' is not explicitly pinned."
    }
    if ($channel -cne $microsoftRustConfig.Channel) {
        throw "[$($row.id)] metadata Microsoft Rust channel mismatch: expected '$($microsoftRustConfig.Channel)', found '$channel'."
    }

    $selectedToolchain = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'selected_toolchain'
    if ($selectedToolchain -cne $channel) {
        throw "[$($row.id)] metadata selected toolchain '$selectedToolchain' does not match '$channel'."
    }

    $selectedRustSysroot = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'sysroot'
    $rustcExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'rustc_executable'
    $cargoExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'cargo_executable'
    $installerRustcExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'installer_rustc_executable'
    $installerCargoExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'installer_cargo_executable'
    $rustcVerboseVersion = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'rustc_verbose_version'
    $installerPackageVersion = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'installer_package_version'
    $rustcRelease = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'rustc_release'
    $verboseReleaseMatches = [regex]::Matches(
        $rustcVerboseVersion,
        '(?m)^release:\s*(\S+)\s*$'
    )
    if ($verboseReleaseMatches.Count -ne 1) {
        throw "[$($row.id)] metadata rustc identity must report exactly one release."
    }
    $verboseRustcRelease = $verboseReleaseMatches[0].Groups[1].Value
    if ($verboseRustcRelease -cne $rustcRelease) {
        throw "[$($row.id)] metadata rustc release '$rustcRelease' does not match rustc identity release '$verboseRustcRelease'."
    }
    $rustcCommitMatches = [regex]::Matches(
        $rustcVerboseVersion,
        '(?m)^commit-hash:\s*(\S+)\s*$'
    )
    if ($rustcCommitMatches.Count -ne 1) {
        throw "[$($row.id)] metadata rustc identity must report exactly one commit hash."
    }
    $rustcCommitHash = $rustcCommitMatches[0].Groups[1].Value
    $channelRelease = $channel.Substring('ms-prod-'.Length)
    if ($rustcRelease -notmatch "^$([regex]::Escape($channelRelease))(?:\.|$)") {
        throw "[$($row.id)] metadata Microsoft Rust release '$rustcRelease' does not match pinned channel '$channel'."
    }
    if ($installerPackageVersion -notmatch "^$([regex]::Escape($rustcRelease))-ms-\S+$") {
        throw "[$($row.id)] metadata installer package '$installerPackageVersion' does not identify Microsoft Rust release '$rustcRelease'."
    }
    $cargoVersion = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain `
        -Name 'cargo_version'
    Assert-MetadataValue `
        -TargetId $row.id `
        -Metadata $toolchain `
        -Name 'target' `
        -Expected $row.triple

    if (-not (Test-Property -Object $toolchain -Name 'linker')) {
        throw "[$($row.id)] metadata toolchain is missing 'linker'."
    }
    $linkerCommand = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain.linker `
        -Name 'command'
    $linkerExecutable = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain.linker `
        -Name 'executable'
    $linkerVersion = Get-RequiredMetadataString `
        -TargetId $row.id `
        -Object $toolchain.linker `
        -Name 'version'

    if (-not (Test-Property -Object $metadata.static_library -Name 'sha256')) {
        throw "[$($row.id)] metadata static library is missing 'sha256'."
    }
    if (-not (Test-Property -Object $metadata.header -Name 'sha256')) {
        throw "[$($row.id)] metadata header is missing 'sha256'."
    }
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata.static_library -Name 'filename' -Expected $matrix.static_lib_filename
    Assert-MetadataValue -TargetId $row.id -Metadata $metadata.header -Name 'filename' -Expected $matrix.header_filename
    if (-not $metadata.header.sha256) {
        throw "[$($row.id)] metadata header SHA256 must not be empty."
    }

    $headerPath = Join-Path $targetRoot $matrix.header_filename
    if (-not (Test-Path $headerPath -PathType Leaf)) {
        throw "[$($row.id)] missing $($matrix.header_filename); build the complete module first."
    }
    Assert-FileHash -TargetId $row.id -Description 'header' -Path $headerPath -ExpectedHash $metadata.header.sha256

    $staticLibraryPath = Join-Path $targetRoot $matrix.static_lib_filename
    if (-not $SkipNativeCopy) {
        if (-not (Test-Path $staticLibraryPath -PathType Leaf)) {
            throw "[$($row.id)] missing $($matrix.static_lib_filename); build the complete module first."
        }
        if (-not $metadata.static_library.sha256) {
            throw "[$($row.id)] metadata static-library SHA256 must not be empty."
        }
        Assert-FileHash -TargetId $row.id -Description 'static library' -Path $staticLibraryPath -ExpectedHash $metadata.static_library.sha256
    }

    $identity = [ordered]@{
        source_commit = [string]$metadata.source_commit
        native_interface_version = [string]$metadata.native_interface_version
        rust_driver_version = [string]$metadata.rust_driver_version
        rust_toolchain_provider = $provider
        rust_toolchain_manager = $managerName
        rust_toolchain_manager_version = $managerVersion
        rust_toolchain_channel = $channel
        rustc_release = $rustcRelease
        rust_toolchain_installer_package_version = $installerPackageVersion
        rustc_commit_hash = $rustcCommitHash
        cargo_version = $cargoVersion
    }
    if ($null -eq $releaseIdentity) {
        $releaseIdentity = $identity
    } else {
        foreach ($name in $identity.Keys) {
            if ($identity[$name] -cne $releaseIdentity[$name]) {
                throw "[$($row.id)] release identity '$name' mismatch: expected '$($releaseIdentity[$name])', found '$($identity[$name])'."
            }
        }
    }

    $headerHash = ([string]$metadata.header.sha256).ToLowerInvariant()
    if ($null -eq $releaseHeaderHash) {
        $releaseHeaderHash = $headerHash
    } elseif ($headerHash -cne $releaseHeaderHash) {
        throw "[$($row.id)] header SHA256 differs from the other selected targets: expected '$releaseHeaderHash', found '$headerHash'."
    }

    $verifiedArtifacts[$row.id] = [pscustomobject]@{
        Metadata = $metadata
        HeaderPath = $headerPath
        StaticLibraryPath = $staticLibraryPath
        Toolchain = [ordered]@{
            selected_toolchain    = $selectedToolchain
            sysroot               = $selectedRustSysroot
            rustc_executable      = $rustcExecutable
            cargo_executable      = $cargoExecutable
            installer_rustc_executable = $installerRustcExecutable
            installer_cargo_executable = $installerCargoExecutable
            rustc_verbose_version = $rustcVerboseVersion
            target                = [string]$toolchain.target
            linker = [ordered]@{
                command    = $linkerCommand
                executable = $linkerExecutable
                version    = $linkerVersion
            }
        }
    }
}

$targetSboms = @(
    @{ Source = '_manifest/spdx_2.2/manifest.spdx.json'; File = 'sbom.spdx.json'; Field = 'sbom_sha256' }
    @{ Source = '_manifest/spdx_3.0/manifest.spdx.json'; File = 'sbom.spdx3.json'; Field = 'sbom_spdx3_sha256' }
    @{ Source = 'libazurecosmosdriver.spdx.json'; File = 'libazurecosmosdriver.spdx.json'; Field = 'component_sbom_sha256' }
)

New-Item -ItemType Directory -Force -Path $OutputRoot | Out-Null

$writtenGoMods = @{}
$writtenModuleHeaders = @{}
foreach ($row in $rows) {
    $verifiedArtifact = $verifiedArtifacts[$row.id]
    $moduleDir = Join-Path $OutputRoot ($row.module_path -replace '/', [IO.Path]::DirectorySeparatorChar)
    New-Item -ItemType Directory -Force -Path $moduleDir | Out-Null
    $obsoleteNativeDirectory = Join-Path $moduleDir 'native'
    if (Test-Path $obsoleteNativeDirectory) {
        Remove-Item $obsoleteNativeDirectory -Recurse -Force
    }
    $obsoleteSyso = Join-Path $moduleDir (
        [IO.Path]::GetFileNameWithoutExtension($matrix.static_lib_filename) + '.syso'
    )
    if (Test-Path $obsoleteSyso) {
        Remove-Item $obsoleteSyso -Force
    }

    # go.mod is written once per module_path.
    if (-not $writtenGoMods.ContainsKey($row.module_path)) {
        $modulePathFull = "$($matrix.module_root)/$($row.module_path)"
        $goModContent = @"
module $modulePathFull

go $($matrix.go_version)
"@
        Write-GeneratedTextFile -Path (Join-Path $moduleDir 'go.mod') -Content $goModContent
        $writtenGoMods[$row.module_path] = $true
    }

    $aSrc = $verifiedArtifact.StaticLibraryPath
    $hSrc = $verifiedArtifact.HeaderPath
    if (-not $writtenModuleHeaders.ContainsKey($row.module_path)) {
        Copy-Item $hSrc $moduleDir -Force
        $writtenModuleHeaders[$row.module_path] = $true
    }

    if (-not $SkipNativeCopy) {
        Copy-Item $aSrc $moduleDir -Force
    }

    if ($NoticeRoot) {
        $noticeSource = Join-Path $NoticeRoot ($row.module_path -replace '/', [IO.Path]::DirectorySeparatorChar) 'NOTICE.txt'
        if (-not (Test-Path $noticeSource -PathType Leaf)) {
            throw "[$($row.id)] missing generated notice: $noticeSource"
        }
        Copy-Item $noticeSource $moduleDir -Force
    }

    if ($IncludeTargetSbom) {
        foreach ($sbom in $targetSboms) {
            $sbomSource = Join-Path $ArtifactRoot $row.id $sbom.Source
            if (-not (Test-Path $sbomSource -PathType Leaf)) {
                throw "[$($row.id)] missing target SBOM: $sbomSource"
            }
            Copy-Item $sbomSource (Join-Path $moduleDir $sbom.File) -Force
        }
    }

    # Build constraint + cgo link file.
    $tag = "cgo && $($row.goos) && $($row.goarch)"
    if ($row.build_tag_extra) { $tag += " && $($row.build_tag_extra)" }

    $syslibs = @($verifiedArtifact.Metadata.native_static_libs) -join ' '
    $staticRuntimeLdflags = if ($row.PSObject.Properties.Name -contains 'static_runtime_ldflags') {
        @($row.static_runtime_ldflags) -join ' '
    } else {
        ''
    }
    $ldflags = @(
        '-L${SRCDIR}'
        "-l$($matrix.lib_basename)"
        $staticRuntimeLdflags
        $syslibs
    ) | Where-Object { $_ }
    $ldflags = $ldflags -join ' '

    $suffix = if ($row.native_subdir) { "_$($row.native_subdir)" } else { '' }
    $linkName = "link_$($row.goos)_$($row.goarch)$suffix.go"

    $linkFileContent = @"
// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

// Code generated by New-GoModules.ps1; DO NOT EDIT.
// Target: $($row.id)  triple: $($row.triple)

//go:build $tag

package $($matrix.go_package)

// #cgo LDFLAGS: $ldflags
// #include "$($matrix.header_filename)"
import "C"
"@
    Write-GeneratedTextFile -Path (Join-Path $moduleDir $linkName) -Content $linkFileContent

    Write-Host "[$($row.id)] -> $($row.module_path)/$linkName  (tag: $tag)"
}

# Consolidated, human-readable release provenance for the whole generated tree.
# It is written at the scan root ($OutputRoot) so the 1ES SBOM COSE signature
# covers it, binding the Rust driver version and source commit into the signed
# artifact. $releaseIdentity was cross-validated across every selected target in
# the verification loop above, so it is the single agreed release identity.
$provenanceTargets = foreach ($row in $rows) {
    $targetMetadata = $verifiedArtifacts[$row.id].Metadata
    $provenanceTarget = [ordered]@{
        id                    = [string]$row.id
        triple                = [string]$row.triple
        module_path           = [string]$row.module_path
        static_library_path   = "$($row.module_path)/$($matrix.static_lib_filename)"
        static_library_sha256 = ([string]$targetMetadata.static_library.sha256).ToLowerInvariant()
        header_sha256         = ([string]$targetMetadata.header.sha256).ToLowerInvariant()
    }
    $moduleOutput = Join-Path $OutputRoot ($row.module_path -replace '/', [IO.Path]::DirectorySeparatorChar)
    if ($NoticeRoot) {
        $provenanceTarget['notice_sha256'] = (Get-FileHash (Join-Path $moduleOutput 'NOTICE.txt') -Algorithm SHA256).Hash.ToLowerInvariant()
    }
    if ($IncludeTargetSbom) {
        foreach ($sbom in $targetSboms) {
            $provenanceTarget[$sbom.Field] = (Get-FileHash (Join-Path $moduleOutput $sbom.File) -Algorithm SHA256).Hash.ToLowerInvariant()
        }
    }
    $provenanceTarget['toolchain'] = $verifiedArtifacts[$row.id].Toolchain
    $provenanceTarget
}

$provenance = [ordered]@{
    schema_version           = if ($NoticeRoot -or $IncludeTargetSbom) { 3 } else { 2 }
    source_commit            = $releaseIdentity['source_commit']
    native_interface_crate   = [string]$matrix.native_interface_crate
    native_interface_version = $releaseIdentity['native_interface_version']
    rust_driver_crate        = [string]$matrix.rust_driver_crate
    rust_driver_version      = $releaseIdentity['rust_driver_version']
    rust_toolchain = [ordered]@{
        provider        = $releaseIdentity['rust_toolchain_provider']
        manager         = $releaseIdentity['rust_toolchain_manager']
        manager_version = $releaseIdentity['rust_toolchain_manager_version']
        channel         = $releaseIdentity['rust_toolchain_channel']
        installer_package_version = $releaseIdentity['rust_toolchain_installer_package_version']
        rustc_release   = $releaseIdentity['rustc_release']
        rustc_commit_hash = $releaseIdentity['rustc_commit_hash']
        cargo_version   = $releaseIdentity['cargo_version']
    }
    targets                  = @($provenanceTargets)
}

$provenanceJson = $provenance | ConvertTo-Json -Depth 8
Write-GeneratedTextFile -Path (Join-Path $OutputRoot 'provenance.json') -Content $provenanceJson
Write-Host "Wrote provenance.json (commit $($releaseIdentity['source_commit']), rust_driver v$($releaseIdentity['rust_driver_version']))"

Write-Host ''
Write-Host "Generated Go modules under: $OutputRoot"
