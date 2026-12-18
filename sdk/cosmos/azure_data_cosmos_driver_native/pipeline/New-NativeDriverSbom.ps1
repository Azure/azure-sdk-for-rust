# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cspell:ignore spdx purl NOASSERTION addr2line gimli hashbrown memchr miniz rustc demangle absvdi2 addvdi3 cmpdi2

#Requires -Version 7.0

<#
.SYNOPSIS
    Write the SPDX 2.3 component SBOM for one target's libazurecosmosdriver.a.

.DESCRIPTION
    Describes runtime candidates for the static library built by
    Build-NativeMatrix.ps1 for -TargetId, with each component's declared license:

    - Crates: the locked Cargo graph of the native interface crate for the
      target triple (normal edges, proc-macros excluded). Graph membership
      does not prove that the linker retained a crate. licenseDeclared comes
      from Cargo.toml and must be present; registry checksums come from Cargo.lock.
    - Rust toolchain: the standard library, the crates it vendors, and
      compiler_builtins with LLVM compiler-rt, as recorded in the archive.

    The archive is checked against the build before anything is written: its
    SHA256 must match the metadata, the rustc commit it embeds must match the
    metadata toolchain, and every registry crate it references must be in the
    Cargo graph. licenseConcluded is NOASSERTION: the document records
    declarations, not a license review.

    Writes <ArtifactRoot>/<TargetId>/libazurecosmosdriver.spdx.json.

.PARAMETER TargetId
    The build-matrix.json row whose artifact to describe.

.PARAMETER ArtifactRoot
    Directory containing <TargetId>/ produced by Build-NativeMatrix.ps1.

.PARAMETER RepoRoot
    Repository root holding the Cargo workspace and Cargo.lock.

.PARAMETER CargoToolchain
    Toolchain passed to cargo as +<name>. Default: the toolchain recorded in
    the target metadata.

.PARAMETER CargoTreePath
    Read the Cargo graph from this file instead of running cargo tree. The
    file must hold `cargo tree --prefix depth --format '{p}|{l}|{r}'` output.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string] $TargetId,

    [Parameter(Mandatory = $true)]
    [string] $ArtifactRoot,

    [string] $RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '../../../..')).Path,

    [string] $CargoToolchain,

    [string] $CargoTreePath
)

Set-StrictMode -Version 3.0
$ErrorActionPreference = 'Stop'

$MetadataFilename = 'rust-driver-native-interface-metadata.json'
$SbomFilename = 'libazurecosmosdriver.spdx.json'
$CargoTreeFormat = '{p}|{l}|{r}'

# Declared licenses (crates.io Cargo.toml) of crates the Rust standard library
# vendors. Used only when the vendored version is not also in the Cargo graph;
# an unlisted crate fails generation so it is reviewed before it ships.
$RustStdVendoredLicenses = @{
    'addr2line'      = 'Apache-2.0 OR MIT'
    'gimli'          = 'MIT OR Apache-2.0'
    'hashbrown'      = 'MIT OR Apache-2.0'
    'libc'           = 'MIT OR Apache-2.0'
    'memchr'         = 'Unlicense OR MIT'
    'miniz_oxide'    = 'MIT OR Zlib OR Apache-2.0'
    'object'         = 'Apache-2.0 OR MIT'
    'rustc-demangle' = 'MIT OR Apache-2.0'
}
$RustStdLicense = 'MIT OR Apache-2.0'
$CompilerBuiltinsLicense = 'MIT AND Apache-2.0 WITH LLVM-exception AND (MIT OR Apache-2.0)'
$CompilerRtLicense = 'Apache-2.0 WITH LLVM-exception AND (NCSA OR MIT)'
$CompilerRtMemberPattern = '(?<![A-Za-z0-9_])(absvdi2|addvdi3|cmpdi2)\.o(?![A-Za-z0-9_])'

function ConvertTo-SpdxLicense([string] $License, [string] $Package) {
    $expression = $License.Trim()
    if ($expression -in '', 'NONE', 'NOASSERTION') {
        throw "[$TargetId] $Package declares no license. Review its Cargo.toml before publishing."
    }
    if ($expression.Contains('/')) {
        if ($expression -match '\s(AND|OR|WITH)\s') {
            throw "[$TargetId] $Package declares an ambiguous license '$License'."
        }
        # Cargo's legacy separator means a choice between licenses.
        $expression = ($expression.Split('/') | ForEach-Object { $_.Trim() }) -join ' OR '
    }
    if ($expression -notmatch '^[A-Za-z0-9.+\-() ]+$') {
        throw "[$TargetId] $Package declares an unsupported license expression '$License'."
    }
    return $expression
}

function ConvertTo-SpdxId([string] $Value) {
    'SPDXRef-' + ($Value -replace '[^A-Za-z0-9.-]', '-')
}

function Split-CrateVersion([string] $Value) {
    $match = [regex]::Match($Value, '^(?<name>.+?)-(?<version>\d+\.\d+\.\d+\S*)$')
    if (-not $match.Success) {
        throw "[$TargetId] cannot read a crate name and version from '$Value'."
    }
    [pscustomobject]@{ Name = $match.Groups['name'].Value; Version = $match.Groups['version'].Value }
}

function Read-CargoLockChecksums([string] $Path) {
    $checksums = @{}
    foreach ($block in ((Get-Content $Path -Raw) -split '(?m)^\[\[package\]\]\s*$')) {
        $name = [regex]::Match($block, '(?m)^name = "([^"]+)"').Groups[1].Value
        $version = [regex]::Match($block, '(?m)^version = "([^"]+)"').Groups[1].Value
        $checksum = [regex]::Match($block, '(?m)^checksum = "([0-9a-f]{64})"').Groups[1].Value
        if ($name -and $version -and $checksum) {
            $checksums["$name@$version"] = $checksum
        }
    }
    $checksums
}

function Get-Single([object[]] $Values, [string] $Description) {
    $unique = @($Values | Sort-Object -Unique)
    if ($unique.Count -ne 1) {
        throw "[$TargetId] expected one $Description, found $($unique.Count): $($unique -join ', ')"
    }
    $unique[0]
}

$targetDirectory = Join-Path $ArtifactRoot $TargetId
$metadataPath = Join-Path $targetDirectory $MetadataFilename
if (-not (Test-Path $metadataPath -PathType Leaf)) {
    throw "[$TargetId] missing $MetadataFilename in $targetDirectory"
}
$metadataJson = Get-Content $metadataPath -Raw
$metadata = $metadataJson | ConvertFrom-Json
if ($metadata.artifact_id -ne $TargetId) {
    throw "[$TargetId] metadata describes '$($metadata.artifact_id)'."
}
# ConvertFrom-Json turns timestamps into local DateTime values; keep the recorded text.
$generatedUtc = [regex]::Match($metadataJson, '"generated_utc"\s*:\s*"([^"]+)"').Groups[1].Value
if (-not $generatedUtc) {
    throw "[$TargetId] metadata lacks generated_utc."
}
$archivePath = Join-Path $targetDirectory $metadata.static_library.filename
$archiveSha256 = (Get-FileHash $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
$archiveSha1 = (Get-FileHash $archivePath -Algorithm SHA1).Hash.ToLowerInvariant()
if ($archiveSha256 -ne $metadata.static_library.sha256) {
    throw "[$TargetId] $($metadata.static_library.filename) sha256 $archiveSha256 does not match metadata $($metadata.static_library.sha256)."
}
$rustcVersion = $metadata.toolchain.rustc_verbose_version
$rustcCommit = [regex]::Match($rustcVersion, '(?m)^commit-hash:\s*([0-9a-f]{40})\s*$').Groups[1].Value
$rustcRelease = [regex]::Match($rustcVersion, '(?m)^release:\s*(\S+)\s*$').Groups[1].Value
if (-not $rustcCommit -or -not $rustcRelease) {
    throw "[$TargetId] metadata toolchain.rustc_verbose_version lacks commit-hash or release."
}

# Normal dependencies for this build target, excluding proc-macro subtrees.
if ($CargoTreePath) {
    $treeLines = Get-Content $CargoTreePath
}
else {
    if (-not $CargoToolchain) { $CargoToolchain = $metadata.toolchain.selected_toolchain }
    $cargoArguments = @(
        "+$CargoToolchain", 'tree', '--locked',
        '-p', $metadata.native_interface_crate,
        '--target', $metadata.triple,
        '--edges', 'normal,no-proc-macro',
        '--prefix', 'depth',
        '--format', $CargoTreeFormat
    )
    Push-Location $RepoRoot
    try {
        $treeLines = & cargo @cargoArguments
        if ($LASTEXITCODE -ne 0) {
            throw "[$TargetId] cargo $($cargoArguments -join ' ') failed with exit code $LASTEXITCODE."
        }
    }
    finally { Pop-Location }
}

$linePattern = '^(?<depth>\d+)(?<name>\S+) v(?<version>\S+)(?: \((?<location>[^)]*)\))?\|(?<license>[^|]*)\|(?<repository>.*?)(?: \(\*\))?$'
$crates = [ordered]@{}
$dependencies = [Collections.Generic.HashSet[string]]::new()
$parents = @{}
foreach ($line in $treeLines) {
    if ([string]::IsNullOrWhiteSpace($line)) { continue }
    $match = [regex]::Match($line, $linePattern)
    if (-not $match.Success) {
        throw "[$TargetId] unrecognized cargo tree line: $line"
    }
    $depth = [int] $match.Groups['depth'].Value
    $key = "$($match.Groups['name'].Value)@$($match.Groups['version'].Value)"
    $crate = [pscustomobject]@{
        Name       = $match.Groups['name'].Value
        Version    = $match.Groups['version'].Value
        License    = $match.Groups['license'].Value
        Repository = $match.Groups['repository'].Value
        Location   = $match.Groups['location'].Value
    }
    if ($crates.Contains($key)) {
        $existing = $crates[$key]
        if ($existing.License -ne $crate.License -or $existing.Location -ne $crate.Location) {
            throw "[$TargetId] cargo tree reports $key twice with different license or source."
        }
    }
    else {
        $crates[$key] = $crate
    }
    $parents[$depth] = $key
    if ($depth -gt 0) {
        if (-not $parents.ContainsKey($depth - 1)) {
            throw "[$TargetId] cargo tree line has no parent: $line"
        }
        [void] $dependencies.Add("$($parents[$depth - 1])|$key")
    }
}
if ($crates.Count -eq 0) {
    throw "[$TargetId] cargo tree returned no packages."
}
$rootKey = @($crates.Keys)[0]
if ($rootKey -ne "$($metadata.native_interface_crate)@$($metadata.native_interface_version)") {
    throw "[$TargetId] cargo tree root $rootKey does not match metadata $($metadata.native_interface_crate)@$($metadata.native_interface_version)."
}

# What the archive records about its own contents.
$archiveText = [Text.Encoding]::Latin1.GetString([IO.File]::ReadAllBytes($archivePath))
$libraryMatches = [regex]::Matches($archiveText, '/rustc/(?<commit>[0-9a-f]{40})/library/(?<library>[A-Za-z0-9_-]+)')
if ($libraryMatches.Count -eq 0) {
    throw "[$TargetId] archive records no Rust standard library source paths."
}
$archiveCommit = Get-Single @($libraryMatches | ForEach-Object { $_.Groups['commit'].Value }) 'rustc commit in the archive'
if ($archiveCommit -ne $rustcCommit) {
    throw "[$TargetId] archive was built by rustc $archiveCommit, but metadata records $rustcCommit."
}
$libraries = @($libraryMatches | ForEach-Object { $_.Groups['library'].Value } | Sort-Object -Unique)
$vendored = @(
    [regex]::Matches($archiveText, '/rust/deps/([A-Za-z0-9_.+-]+)') |
        ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique |
        ForEach-Object { Split-CrateVersion $_ }
)
$missing = @(
    [regex]::Matches($archiveText, 'registry/src/[^/\x00]+/([A-Za-z0-9_.+-]+)') |
        ForEach-Object { $_.Groups[1].Value } | Sort-Object -Unique |
        ForEach-Object { Split-CrateVersion $_ } |
        Where-Object { -not $crates.Contains("$($_.Name)@$($_.Version)") } |
        ForEach-Object { "$($_.Name)-$($_.Version)" }
)
if ($missing) {
    throw "[$TargetId] archive contains registry crates not in the Cargo graph: $($missing -join ', ')"
}
$hasCompilerBuiltins = $libraries -contains 'compiler-builtins'
$hasCompilerRt = [regex]::IsMatch($archiveText, $CompilerRtMemberPattern)

# Document.
$checksums = Read-CargoLockChecksums (Join-Path $RepoRoot 'Cargo.lock')
$packages = [Collections.Generic.List[object]]::new()
$relationships = [Collections.Generic.List[object]]::new()
$packageIds = @{}

function Add-Relationship([string] $From, [string] $Type, [string] $To) {
    $relationships.Add([ordered]@{ spdxElementId = $From; relationshipType = $Type; relatedSpdxElement = $To })
}

function Add-Package([string] $Key, [System.Collections.IDictionary] $Package) {
    $id = $Package.SPDXID
    if ($packageIds.Values -contains $id) {
        throw "[$TargetId] SPDX identifier collision for $Key ($id)."
    }
    $packageIds[$Key] = $id
    $packages.Add($Package)
}

function New-CratePackage([string] $Name, [string] $Version, [string] $License, [string] $Checksum) {
    $package = [ordered]@{
        SPDXID           = ConvertTo-SpdxId "Package-cargo-$Name-$Version"
        name             = $Name
        versionInfo      = $Version
        supplier         = 'NOASSERTION'
        downloadLocation = "https://crates.io/api/v1/crates/$Name/$Version/download"
        filesAnalyzed    = $false
    }
    if ($Checksum) {
        $package.checksums = @([ordered]@{ algorithm = 'SHA256'; checksumValue = $Checksum })
    }
    $package.licenseConcluded = 'NOASSERTION'
    $package.licenseDeclared = $License
    $package.copyrightText = 'NOASSERTION'
    $package.externalRefs = @([ordered]@{
            referenceCategory = 'PACKAGE-MANAGER'
            referenceType     = 'purl'
            referenceLocator  = "pkg:cargo/$Name@$Version"
        })
    $package.primaryPackagePurpose = 'LIBRARY'
    $package
}

function New-ToolchainPackage([string] $Id, [string] $Name, [string] $License, [string] $Comment) {
    [ordered]@{
        SPDXID                = ConvertTo-SpdxId "Package-rust-toolchain-$Id-$rustcRelease"
        name                  = $Name
        versionInfo           = $rustcRelease
        supplier              = 'NOASSERTION'
        downloadLocation      = 'NOASSERTION'
        filesAnalyzed         = $false
        licenseConcluded      = 'NOASSERTION'
        licenseDeclared       = $License
        copyrightText         = 'NOASSERTION'
        primaryPackagePurpose = 'LIBRARY'
        comment               = $Comment
    }
}

foreach ($key in $crates.Keys) {
    $crate = $crates[$key]
    $license = ConvertTo-SpdxLicense $crate.License $key
    if ($crate.Location) {
        if ($crate.Location -match '^[a-z+]+://') {
            throw "[$TargetId] $key comes from $($crate.Location); only crates.io and workspace crates are supported."
        }
        $relativePath = [IO.Path]::GetRelativePath($RepoRoot, $crate.Location).Replace('\', '/')
        if ($relativePath.StartsWith('..') -or [IO.Path]::IsPathRooted($relativePath)) {
            throw "[$TargetId] $key comes from $($crate.Location), outside the repository."
        }
        $repository = $crate.Repository.TrimEnd('/')
        if (-not $repository) {
            throw "[$TargetId] workspace crate $key declares no repository."
        }
        Add-Package $key ([ordered]@{
                SPDXID                = ConvertTo-SpdxId "Package-cargo-$($crate.Name)-$($crate.Version)"
                name                  = $crate.Name
                versionInfo           = $crate.Version
                supplier              = 'Organization: Microsoft Corporation'
                downloadLocation      = "git+$repository.git@$($metadata.source_commit)#$relativePath"
                filesAnalyzed         = $false
                licenseConcluded      = 'NOASSERTION'
                licenseDeclared       = $license
                copyrightText         = 'NOASSERTION'
                primaryPackagePurpose = 'LIBRARY'
            })
        continue
    }
    if (-not $checksums.ContainsKey($key)) {
        throw "[$TargetId] Cargo.lock has no checksum for registry crate $key."
    }
    Add-Package $key (New-CratePackage $crate.Name $crate.Version $license $checksums[$key])
}
$rootId = $packageIds[$rootKey]
foreach ($dependency in $dependencies) {
    $from, $to = $dependency.Split('|')
    Add-Relationship $packageIds[$from] 'DEPENDS_ON' $packageIds[$to]
}

$stdKey = 'rust-toolchain:std'
Add-Package $stdKey (New-ToolchainPackage 'std' 'Rust standard library' $RustStdLicense `
        "std, core, alloc and their runtime crates from $(($rustcVersion -split "`n")[0]); archive records library/$($libraries -join ', library/').")
Add-Relationship $rootId 'DEPENDS_ON' $packageIds[$stdKey]
foreach ($crate in $vendored) {
    $key = "$($crate.Name)@$($crate.Version)"
    if (-not $packageIds.ContainsKey($key)) {
        if (-not $RustStdVendoredLicenses.ContainsKey($crate.Name)) {
            throw "[$TargetId] Rust standard library vendors $key, which has no recorded license. Add its crates.io Cargo.toml license to `$RustStdVendoredLicenses."
        }
        Add-Package $key (New-CratePackage $crate.Name $crate.Version $RustStdVendoredLicenses[$crate.Name] $null)
    }
    Add-Relationship $packageIds[$stdKey] 'DEPENDS_ON' $packageIds[$key]
}
if ($hasCompilerBuiltins) {
    $builtinsKey = 'rust-toolchain:compiler_builtins'
    Add-Package $builtinsKey (New-ToolchainPackage 'compiler-builtins' 'compiler_builtins' $CompilerBuiltinsLicense `
            "In-tree crate of Rust $rustcRelease.")
    Add-Relationship $packageIds[$stdKey] 'DEPENDS_ON' $packageIds[$builtinsKey]
    if ($hasCompilerRt) {
        $compilerRtKey = 'rust-toolchain:compiler-rt'
        Add-Package $compilerRtKey (New-ToolchainPackage 'compiler-rt' 'LLVM compiler-rt builtins' $CompilerRtLicense `
                "C builtins compiled into compiler_builtins by the Rust $rustcRelease distribution; declared license from compiler-rt/LICENSE.TXT.")
        Add-Relationship $packageIds[$builtinsKey] 'DEPENDS_ON' $packageIds[$compilerRtKey]
    }
}

$fileId = ConvertTo-SpdxId "File-$($metadata.static_library.filename)"
Add-Relationship 'SPDXRef-DOCUMENT' 'DESCRIBES' $fileId
Add-Relationship $fileId 'GENERATED_FROM' $rootId

$created = [datetime]::Parse(
    $generatedUtc,
    [Globalization.CultureInfo]::InvariantCulture,
    [Globalization.DateTimeStyles]::AdjustToUniversal -bor [Globalization.DateTimeStyles]::AssumeUniversal
)
$document = [ordered]@{
    spdxVersion       = 'SPDX-2.3'
    dataLicense       = 'CC0-1.0'
    SPDXID            = 'SPDXRef-DOCUMENT'
    name              = "$($metadata.static_library.filename) ($TargetId)"
    comment           = 'Cargo runtime candidates and identified Rust toolchain components. Graph membership does not prove that the linker retained a package. License declarations are not legal conclusions.'
    documentNamespace = "https://github.com/Azure/azure-sdk-for-rust/spdx/$($metadata.native_interface_crate)-$($metadata.native_interface_version)/$TargetId/$archiveSha256"
    creationInfo      = [ordered]@{
        created  = $created.ToString('yyyy-MM-ddTHH:mm:ssZ', [Globalization.CultureInfo]::InvariantCulture)
        creators = @('Organization: Microsoft Corporation', 'Tool: New-NativeDriverSbom.ps1')
    }
    files             = @([ordered]@{
            SPDXID           = $fileId
            fileName         = "./$($metadata.static_library.filename)"
            checksums        = @(
                [ordered]@{ algorithm = 'SHA1'; checksumValue = $archiveSha1 },
                [ordered]@{ algorithm = 'SHA256'; checksumValue = $archiveSha256 }
            )
            licenseConcluded = 'NOASSERTION'
            copyrightText    = 'NOASSERTION'
        })
    packages          = $packages.ToArray()
    relationships     = $relationships.ToArray()
}

$outputPath = Join-Path $targetDirectory $SbomFilename
$json = ($document | ConvertTo-Json -Depth 10).Replace("`r`n", "`n") + "`n"
[IO.File]::WriteAllText($outputPath, $json, [Text.UTF8Encoding]::new($false))
$toolchainCount = @($packageIds.Keys | Where-Object { $_.StartsWith('rust-toolchain:') }).Count
Write-Host "[$TargetId] wrote $SbomFilename`: $($crates.Count) Cargo crates, $($vendored.Count) std-vendored crates, $toolchainCount toolchain components, $($relationships.Count) relationships"
