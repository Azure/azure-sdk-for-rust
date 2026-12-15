# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

<#
.SYNOPSIS
Validates generated Go modules and stages them in an azure-cosmos-driver checkout.

.DESCRIPTION
Verifies SHA256SUMS, requires the complete signed 1ES SPDX evidence bundle,
rejects unexpected generated paths, synchronizes the pipeline-owned platform
roots and the approved evidence files, validates the Go files, and stages the
resulting downstream changes. The script does not push or open a pull request.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$GeneratedRoot,

    [Parameter(Mandatory = $true)]
    [string]$CheckoutRoot,

    [string]$MatrixPath = (Join-Path $PSScriptRoot 'build-matrix.json')
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

function Invoke-CheckedCommand {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Command,

        [Parameter(Mandatory = $true)]
        [string[]]$Arguments
    )

    & $Command @Arguments
    if ($LASTEXITCODE -ne 0) {
        throw "'$Command $($Arguments -join ' ')' failed with exit code $LASTEXITCODE."
    }
}

function Get-NormalizedRelativePath {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Root,

        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    [IO.Path]::GetRelativePath($Root, $Path).Replace('\', '/')
}

$managedRoots = @('windows', 'linux', 'darwin', '_manifest')

# Root-level files (no directory prefix) that the pipeline owns end-to-end. They
# are generated fresh every run, replace any prior copy, and are the only
# non-directory paths permitted at the checkout root.
$managedRootFiles = @('SHA256SUMS', 'provenance.json')

function Test-IsManagedPath {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    foreach ($root in $managedRoots) {
        if ($Path.StartsWith("$root/", [StringComparison]::Ordinal)) {
            return $true
        }
    }
    return $managedRootFiles -contains $Path
}

function Test-Is1EsEvidencePath {
    param(
        [Parameter(Mandatory = $true)]
        [string]$Path
    )

    $Path.StartsWith('_manifest/', [StringComparison]::Ordinal)
}

$requiredEvidenceFiles = @(
    '_manifest/spdx_2.2/manifest.spdx.json'
    '_manifest/spdx_2.2/manifest.spdx.json.sha256'
    '_manifest/spdx_2.2/manifest.spdx.cose'
    '_manifest/spdx_2.2/manifest.cat'
    '_manifest/spdx_2.2/bsi.json'
    '_manifest/spdx_2.2/bsi.cose'
)

$generatedRootPath = (Resolve-Path $GeneratedRoot).Path
$checkoutRootPath = (Resolve-Path $CheckoutRoot).Path
$matrix = Get-Content -Raw $MatrixPath | ConvertFrom-Json

if (-not (Test-Path (Join-Path $checkoutRootPath '.git'))) {
    throw "CheckoutRoot is not a Git checkout: $checkoutRootPath"
}

$modulePaths = @(
    $matrix.targets.module_path |
        Sort-Object -Unique |
        ForEach-Object { $_.Replace('\', '/') }
)
$expectedFiles = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
$expectedLibraries = [Collections.Generic.List[string]]::new()
$expectedProvenanceTargets = @{}
$requiredLinkerFlags = @{}
foreach ($managedRootFile in $managedRootFiles) {
    [void]$expectedFiles.Add($managedRootFile)
}
foreach ($requiredEvidenceFile in $requiredEvidenceFiles) {
    [void]$expectedFiles.Add($requiredEvidenceFile)
}

$provenanceDocument = Get-Content (Join-Path $generatedRootPath 'provenance.json') -Raw | ConvertFrom-Json
# Optional per-module evidence that schema 3 provenance binds by hash.
$moduleEvidence = @(
    [pscustomobject]@{ File = 'NOTICE.txt'; Field = 'notice_sha256' }
    [pscustomobject]@{ File = 'sbom.spdx.json'; Field = 'sbom_sha256' }
    [pscustomobject]@{ File = 'sbom.spdx3.json'; Field = 'sbom_spdx3_sha256' }
    [pscustomobject]@{ File = 'libazurecosmosdriver.spdx.json'; Field = 'component_sbom_sha256' }
)
$boundEvidence = @(
    $moduleEvidence | Where-Object {
        $field = $_.Field
        @($provenanceDocument.targets | Where-Object { $_.PSObject.Properties.Name -contains $field }).Count -gt 0
    }
)
if ($boundEvidence.Count -gt 0 -and $provenanceDocument.schema_version -ne 3) {
    throw "provenance.json binds module evidence but has schema version '$($provenanceDocument.schema_version)'."
}
if ($boundEvidence.Count -eq 0 -and $provenanceDocument.schema_version -eq 3) {
    throw 'provenance.json schema version 3 must bind module evidence.'
}
$boundSboms = @($boundEvidence | Where-Object Field -ne 'notice_sha256')
if ($boundSboms.Count -notin 0, 3) {
    throw 'provenance.json must bind all three SBOMs or none.'
}

foreach ($modulePath in $modulePaths) {
    [void]$expectedFiles.Add("$modulePath/go.mod")
    [void]$expectedFiles.Add("$modulePath/$($matrix.header_filename)")
    foreach ($evidence in $boundEvidence) {
        [void]$expectedFiles.Add("$modulePath/$($evidence.File)")
    }
}

foreach ($target in $matrix.targets) {
    $modulePath = $target.module_path.Replace('\', '/')
    $nativeSubdir = [string]$target.native_subdir
    $linkSuffix = if ($nativeSubdir) { "_$nativeSubdir" } else { '' }

    $libraryPath = "$modulePath/$($matrix.static_lib_filename)"
    $linkPath = "$modulePath/link_$($target.goos)_$($target.goarch)$linkSuffix.go"
    foreach ($path in @($libraryPath, $linkPath)) {
        [void]$expectedFiles.Add($path)
    }
    if ($target.PSObject.Properties.Name -contains 'static_runtime_ldflags') {
        $requiredLinkerFlags[$linkPath] = @($target.static_runtime_ldflags) -join ' '
    }
    $expectedLibraries.Add($libraryPath)
    $expectedProvenanceTargets[[string]$target.id] = [pscustomobject]@{
        Triple = [string]$target.triple
        ModulePath = $modulePath
        StaticLibraryPath = $libraryPath
    }
}

$linkedArtifactPaths = @(
    Get-ChildItem $generatedRootPath -Recurse -Force |
        Where-Object { $_.LinkType -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } |
        ForEach-Object { Get-NormalizedRelativePath -Root $generatedRootPath -Path $_.FullName }
)
if ($linkedArtifactPaths.Count -gt 0) {
    throw "Generated artifact contains links or reparse points: $($linkedArtifactPaths -join ', ')"
}

$actualFiles = @(
    Get-ChildItem $generatedRootPath -Recurse -File |
        ForEach-Object { Get-NormalizedRelativePath -Root $generatedRootPath -Path $_.FullName }
)
$missingEvidenceFiles = @($requiredEvidenceFiles | Where-Object { $_ -notin $actualFiles })
if ($missingEvidenceFiles.Count -gt 0) {
    throw "Generated artifact is missing required 1ES evidence bundle files: $($missingEvidenceFiles -join ', ')"
}

$missingFiles = @($expectedFiles | Where-Object { $_ -notin $actualFiles })
$unexpectedFiles = @(
    $actualFiles |
        Where-Object {
            -not $expectedFiles.Contains($_) -and
            -not (Test-Is1EsEvidencePath -Path $_)
        }
)
if ($missingFiles.Count -gt 0 -or $unexpectedFiles.Count -gt 0) {
    throw "Generated artifact layout does not match build-matrix.json. Missing: [$($missingFiles -join ', ')]; unexpected: [$($unexpectedFiles -join ', ')]."
}

foreach ($entry in $requiredLinkerFlags.GetEnumerator()) {
    $linkFile = Join-Path $generatedRootPath $entry.Key
    $linkFileContents = Get-Content $linkFile -Raw
    if (-not $linkFileContents.Contains($entry.Value)) {
        throw "Generated linker file '$($entry.Key)' is missing required static runtime flags: $($entry.Value)"
    }
    foreach ($target in $matrix.targets) {
        $modulePath = $target.module_path.Replace('\', '/')
        $nativeSubdir = [string]$target.native_subdir
        $linkSuffix = if ($nativeSubdir) { "_$nativeSubdir" } else { '' }
        $linkPath = "$modulePath/link_$($target.goos)_$($target.goarch)$linkSuffix.go"
        $linkFile = Join-Path $generatedRootPath $linkPath
        $linkFileContents = Get-Content $linkFile -Raw
        $rootLinkerDirective = "-L`${SRCDIR} -l$($matrix.lib_basename)"
        if (-not $linkFileContents.Contains($rootLinkerDirective)) {
            throw "Generated linker file '$linkPath' does not link from its module root."
        }
        if ($linkFileContents.Contains('`${SRCDIR}/native') -or
            $linkFileContents.Contains('${SRCDIR}/native')) {
            throw "Generated linker file '$linkPath' references the removed native directory."
        }
    }
}

$checksumPath = Join-Path $generatedRootPath 'SHA256SUMS'
$verifiedLibraries = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($line in Get-Content $checksumPath) {
    if ($line -notmatch '^([0-9a-fA-F]{64})  (.+)$') {
        throw "Invalid SHA256SUMS entry: '$line'"
    }

    $expectedHash = $Matches[1].ToLowerInvariant()
    $relativePath = $Matches[2].Replace('\', '/')
    if ([IO.Path]::IsPathRooted($relativePath) -or $relativePath.Split('/') -contains '..') {
        throw "SHA256SUMS contains an unsafe path: '$relativePath'"
    }
    if (-not $verifiedLibraries.Add($relativePath)) {
        throw "SHA256SUMS contains a duplicate path: '$relativePath'"
    }

    $libraryPath = Join-Path $generatedRootPath $relativePath
    if (-not (Test-Path $libraryPath -PathType Leaf)) {
        throw "SHA256SUMS references a missing file: '$relativePath'"
    }

    $actualHash = (Get-FileHash $libraryPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
        throw "SHA256 mismatch for '$relativePath'."
    }
}

$missingChecksums = @($expectedLibraries | Where-Object { -not $verifiedLibraries.Contains($_) })
$unexpectedChecksums = @($verifiedLibraries | Where-Object { $_ -notin $expectedLibraries })
if ($missingChecksums.Count -gt 0 -or $unexpectedChecksums.Count -gt 0) {
    throw "SHA256SUMS does not match the generated libraries. Missing: [$($missingChecksums -join ', ')]; unexpected: [$($unexpectedChecksums -join ', ')]."
}

$provenancePath = Join-Path $generatedRootPath 'provenance.json'
$provenance = Get-Content $provenancePath -Raw | ConvertFrom-Json
if ($provenance.schema_version -notin 2, 3) {
    throw "Unsupported provenance.json schema version: '$($provenance.schema_version)'."
}
$verifiedProvenanceTargets = [Collections.Generic.HashSet[string]]::new([StringComparer]::Ordinal)
foreach ($target in @($provenance.targets)) {
    $targetId = [string]$target.id
    if (-not $expectedProvenanceTargets.ContainsKey($targetId)) {
        throw "provenance.json contains an unknown target: '$targetId'."
    }
    if (-not $verifiedProvenanceTargets.Add($targetId)) {
        throw "provenance.json contains a duplicate target: '$targetId'."
    }

    $expectedTarget = $expectedProvenanceTargets[$targetId]
    foreach ($field in @(
        @{ Name = 'triple'; Expected = $expectedTarget.Triple },
        @{ Name = 'module_path'; Expected = $expectedTarget.ModulePath },
        @{ Name = 'static_library_path'; Expected = $expectedTarget.StaticLibraryPath }
    )) {
        if ([string]$target.($field.Name) -cne [string]$field.Expected) {
            throw "provenance.json target '$targetId' has an invalid $($field.Name)."
        }
    }

    $libraryPath = Join-Path $generatedRootPath $expectedTarget.StaticLibraryPath
    $libraryHash = (Get-FileHash $libraryPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ([string]$target.static_library_sha256 -cne $libraryHash) {
        throw "provenance.json target '$targetId' has an invalid static_library_sha256."
    }

    $headerPath = Join-Path $generatedRootPath "$($expectedTarget.ModulePath)/$($matrix.header_filename)"
    $headerHash = (Get-FileHash $headerPath -Algorithm SHA256).Hash.ToLowerInvariant()
    if ([string]$target.header_sha256 -cne $headerHash) {
        throw "provenance.json target '$targetId' has an invalid header_sha256."
    }

    foreach ($evidence in $boundEvidence) {
        $evidencePath = Join-Path $generatedRootPath "$($expectedTarget.ModulePath)/$($evidence.File)"
        $evidenceHash = (Get-FileHash $evidencePath -Algorithm SHA256).Hash.ToLowerInvariant()
        $declaredHash = if ($target.PSObject.Properties.Name -contains $evidence.Field) { [string]$target.($evidence.Field) } else { '' }
        if ($declaredHash -cne $evidenceHash) {
            throw "provenance.json target '$targetId' has an invalid $($evidence.Field)."
        }
    }
}
$missingProvenanceTargets = @(
    $expectedProvenanceTargets.Keys |
        Where-Object { -not $verifiedProvenanceTargets.Contains($_) }
)
if ($missingProvenanceTargets.Count -gt 0) {
    throw "provenance.json is missing targets: $($missingProvenanceTargets -join ', ')."
}

foreach ($root in $managedRoots) {
    $managedRootPath = Join-Path $checkoutRootPath $root
    if (-not (Test-Path $managedRootPath)) {
        continue
    }

    $managedRootItem = Get-Item $managedRootPath -Force
    if (-not $managedRootItem.PSIsContainer) {
        throw "Managed generated root is not a directory: '$root'."
    }
    if ($managedRootItem.LinkType -or ($managedRootItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Managed generated root is a link or reparse point: '$root'."
    }
    $linkedManagedPaths = @(
        Get-ChildItem $managedRootPath -Recurse -Force |
            Where-Object { $_.LinkType -or ($_.Attributes -band [IO.FileAttributes]::ReparsePoint) } |
            ForEach-Object { Get-NormalizedRelativePath -Root $checkoutRootPath -Path $_.FullName }
    )
    if ($linkedManagedPaths.Count -gt 0) {
        throw "Managed generated root contains links or reparse points: $($linkedManagedPaths -join ', ')"
    }
    Remove-Item $managedRootPath -Recurse -Force
}

foreach ($managedRootFile in $managedRootFiles) {
    $checkoutManagedFilePath = Join-Path $checkoutRootPath $managedRootFile
    if (Test-Path $checkoutManagedFilePath) {
        $managedFileItem = Get-Item $checkoutManagedFilePath -Force
        if (-not $managedFileItem.PSIsContainer -and
            -not $managedFileItem.LinkType -and
            -not ($managedFileItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
            Remove-Item $checkoutManagedFilePath -Force
        }
        else {
            throw "Managed generated path is not a regular file: '$managedRootFile'."
        }
    }
}

foreach ($relativePath in $expectedFiles) {
    $source = Join-Path $generatedRootPath $relativePath
    $destination = Join-Path $checkoutRootPath $relativePath
    $destinationDirectory = Split-Path -Parent $destination
    New-Item -ItemType Directory -Force -Path $destinationDirectory | Out-Null
    Copy-Item $source $destination -Force
}

$destinationFiles = @(
    foreach ($root in $managedRoots) {
        $managedRootPath = Join-Path $checkoutRootPath $root
        if (Test-Path $managedRootPath) {
            Get-ChildItem $managedRootPath -Recurse -File |
                ForEach-Object { Get-NormalizedRelativePath -Root $checkoutRootPath -Path $_.FullName }
        }
    }
    foreach ($managedRootFile in $managedRootFiles) {
        if (Test-Path (Join-Path $checkoutRootPath $managedRootFile) -PathType Leaf) {
            $managedRootFile
        }
    }
)
$missingDestinationFiles = @($expectedFiles | Where-Object { $_ -notin $destinationFiles })
$unexpectedDestinationFiles = @($destinationFiles | Where-Object { -not $expectedFiles.Contains($_) })
if ($missingDestinationFiles.Count -gt 0 -or $unexpectedDestinationFiles.Count -gt 0) {
    throw "Downstream generated layout does not match the artifact. Missing: [$($missingDestinationFiles -join ', ')]; unexpected: [$($unexpectedDestinationFiles -join ', ')]."
}
foreach ($relativePath in $expectedFiles) {
    $sourceHash = (Get-FileHash (Join-Path $generatedRootPath $relativePath) -Algorithm SHA256).Hash
    $destinationHash = (Get-FileHash (Join-Path $checkoutRootPath $relativePath) -Algorithm SHA256).Hash
    if ($sourceHash -cne $destinationHash) {
        throw "Downstream generated file differs from the artifact: '$relativePath'."
    }
}

$goFiles = @(
    $modulePaths |
        ForEach-Object { Get-ChildItem (Join-Path $checkoutRootPath $_) -Recurse -File -Filter '*.go' }
)
$formatDiff = [Collections.Generic.List[string]]::new()
foreach ($goFile in $goFiles) {
    $fileDiff = @(& gofmt -d $goFile.FullName)
    if ($LASTEXITCODE -ne 0) {
        throw "gofmt failed for '$($goFile.FullName)' with exit code $LASTEXITCODE."
    }
    $formatDiff.AddRange([string[]]$fileDiff)
}
if ($formatDiff.Count -gt 0) {
    throw "Generated Go files are not formatted:`n$($formatDiff -join [Environment]::NewLine)"
}

foreach ($modulePath in $modulePaths) {
    Push-Location (Join-Path $checkoutRootPath $modulePath)
    try {
        Invoke-CheckedCommand -Command 'go' -Arguments @('mod', 'edit', '-json')
    }
    finally {
        Pop-Location
    }
}

$hostModule = Join-Path $checkoutRootPath 'linux/amd64'
if (-not (Test-Path $hostModule -PathType Container)) {
    throw "The Linux AMD64 module required for host validation is missing."
}
Push-Location $hostModule
try {
    Invoke-CheckedCommand -Command 'go' -Arguments @('test', './...')
}
finally {
    Pop-Location
}

Invoke-CheckedCommand -Command 'git' -Arguments @('-C', $checkoutRootPath, 'add', '-A')
$changedPaths = @(
    & git -C $checkoutRootPath diff --cached --name-only |
        ForEach-Object { $_.Replace('\', '/') }
)
if ($LASTEXITCODE -ne 0) {
    throw "Unable to inspect staged downstream changes."
}

$unexpectedChanges = @(
    $changedPaths |
        Where-Object { -not (Test-IsManagedPath -Path $_) }
)
if ($unexpectedChanges.Count -gt 0) {
    throw "Downstream checkout contains changes outside the generated file allowlist: $($unexpectedChanges -join ', ')"
}

Write-Host "Prepared $($modulePaths.Count) Go modules and staged $($changedPaths.Count) downstream paths."
