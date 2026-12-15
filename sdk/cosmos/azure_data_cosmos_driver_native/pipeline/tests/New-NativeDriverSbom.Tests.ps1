# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cspell:ignore spdx purl absvdi2 rustc hashbrown memchr

Describe 'New-NativeDriverSbom' {
BeforeAll {
    $PipelineDirectory = Split-Path -Parent $PSScriptRoot
    $ScriptPath = Join-Path $PipelineDirectory 'New-NativeDriverSbom.ps1'
    $TargetId = 'linux-amd64-glibc'
    $RustcCommit = 'ed80dadd6a554c8b82a54f4b9a22ec7b36b514a7'
    $SourceCommit = '0123456789abcdef0123456789abcdef01234567'
    $AlphaChecksum = 'a' * 64
    $BetaChecksum = 'b' * 64
    $MemchrChecksum = 'c' * 64

    function New-TestBuild {
        param(
            [string]$Root,
            [string[]]$ArchiveStrings = @(),
            [string]$MetadataSha256
        )

        $repoRoot = Join-Path $Root 'repo'
        $artifactRoot = Join-Path $Root 'artifacts'
        $targetDirectory = Join-Path $artifactRoot $TargetId
        New-Item -ItemType Directory -Path $repoRoot, $targetDirectory -Force | Out-Null
        $registry = 'source = "registry+https://github.com/rust-lang/crates.io-index"'
        [IO.File]::WriteAllText((Join-Path $repoRoot 'Cargo.lock'), @"
version = 4

[[package]]
name = "alpha"
version = "1.0.0"
$registry
checksum = "$AlphaChecksum"

[[package]]
name = "beta"
version = "2.0.0"
$registry
checksum = "$BetaChecksum"

[[package]]
name = "memchr"
version = "2.7.6"
$registry
checksum = "$MemchrChecksum"

[[package]]
name = "native_root"
version = "0.4.0"
"@)
        $repository = 'https://github.com/azure/azure-sdk-for-rust'
        $treePath = Join-Path $Root 'tree.txt'
        Set-Content -Path $treePath -Value @(
            "0native_root v0.4.0 ($(Join-Path $repoRoot 'sdk/native_root'))|MIT|$repository"
            "1first_party v1.1.1 ($(Join-Path $repoRoot 'sdk/first_party'))|MIT|$repository"
            '2alpha v1.0.0|MIT/Apache-2.0|https://github.com/example/alpha'
            '1beta v2.0.0|Apache-2.0 OR MIT|https://github.com/example/beta'
            '2alpha v1.0.0|MIT/Apache-2.0|https://github.com/example/alpha (*)'
            '1memchr v2.7.6|Unlicense OR MIT|https://github.com/BurntSushi/memchr'
        )

        $strings = @(
            "/rustc/$RustcCommit/library/std/src/lib.rs"
            "/rustc/$RustcCommit/library/compiler-builtins/src/lib.rs"
            '/rust/deps/memchr-2.7.6'
            '/rust/deps/hashbrown-0.16.1/src/raw.rs'
            '/home/cloudtest/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/alpha-1.0.0/src/lib.rs'
            '45a1d3e5c0a7b9f2-absvdi2.o'
        ) + $ArchiveStrings
        $archivePath = Join-Path $targetDirectory 'libazurecosmosdriver.a'
        [IO.File]::WriteAllText($archivePath, "!<arch>`n" + ($strings -join "`0") + "`0")
        $archiveSha256 = (Get-FileHash $archivePath -Algorithm SHA256).Hash.ToLowerInvariant()
        $metadata = [ordered]@{
            schema_version           = 4
            artifact_id              = $TargetId
            triple                   = 'x86_64-unknown-linux-gnu'
            native_interface_crate   = 'native_root'
            native_interface_version = '0.4.0'
            source_commit            = $SourceCommit
            static_library           = [ordered]@{
                filename = 'libazurecosmosdriver.a'
                sha256   = if ($MetadataSha256) { $MetadataSha256 } else { $archiveSha256 }
            }
            toolchain                = [ordered]@{
                selected_toolchain    = 'ms-prod-1.95'
                rustc_verbose_version = "rustc 1.95.0 (ed80dadd6a 2026-06-18)`nbinary: rustc`ncommit-hash: $RustcCommit`nrelease: 1.95.0"
            }
            generated_utc            = '2026-12-08T00:54:26.6646396Z'
        }
        $metadata | ConvertTo-Json -Depth 5 |
            Set-Content -Path (Join-Path $targetDirectory 'rust-driver-native-interface-metadata.json')

        [pscustomobject]@{
            RepoRoot      = $repoRoot
            ArtifactRoot  = $artifactRoot
            TreePath      = $treePath
            ArchiveSha256 = $archiveSha256
            SbomPath      = Join-Path $targetDirectory 'libazurecosmosdriver.spdx.json'
        }
    }

    function Invoke-Generator {
        param([object]$Build)

        & $ScriptPath -TargetId $TargetId -ArtifactRoot $Build.ArtifactRoot `
            -RepoRoot $Build.RepoRoot -CargoTreePath $Build.TreePath 6>$null
    }

    function Get-Package {
        param([object]$Document, [string]$Name, [string]$Version)

        @($Document.packages | Where-Object { $_.name -eq $Name -and (-not $Version -or $_.versionInfo -eq $Version) })
    }

    function Get-DependsOn {
        param([object]$Document, [string]$FromId)

        @($Document.relationships |
            Where-Object { $_.spdxElementId -eq $FromId -and $_.relationshipType -eq 'DEPENDS_ON' } |
            ForEach-Object relatedSpdxElement | Sort-Object)
    }
}

    BeforeEach {
        $TestRoot = Join-Path ([IO.Path]::GetTempPath()) ([guid]::NewGuid().ToString())
    }

    AfterEach {
        Remove-Item -Recurse -Force $TestRoot -ErrorAction SilentlyContinue
    }

    It 'describes the archive with the target Cargo graph and declared licenses' {
        $build = New-TestBuild -Root $TestRoot
        Invoke-Generator -Build $build
        $document = Get-Content $build.SbomPath -Raw | ConvertFrom-Json

        $document.spdxVersion | Should -Be 'SPDX-2.3'
        Get-Content $build.SbomPath -Raw | Should -Match '"created": "2026-12-08T00:54:26Z"'
        $file = $document.files[0]
        $file.fileName | Should -Be './libazurecosmosdriver.a'
        ($file.checksums | Where-Object algorithm -eq 'SHA256').checksumValue | Should -Be $build.ArchiveSha256

        $root = Get-Package $document 'native_root'
        $firstParty = Get-Package $document 'first_party'
        $alpha = Get-Package $document 'alpha'
        $beta = Get-Package $document 'beta'
        @($document.relationships | Where-Object relationshipType -eq 'DESCRIBES').relatedSpdxElement |
            Should -Be $file.SPDXID
        ($document.relationships | Where-Object { $_.spdxElementId -eq $file.SPDXID }).relatedSpdxElement |
            Should -Be $root.SPDXID

        $alpha.Count | Should -Be 1
        $alpha.licenseDeclared | Should -Be 'MIT OR Apache-2.0'
        $alpha.licenseConcluded | Should -Be 'NOASSERTION'
        $alpha.checksums[0].checksumValue | Should -Be $AlphaChecksum
        $alpha.externalRefs[0].referenceLocator | Should -Be 'pkg:cargo/alpha@1.0.0'
        $firstParty.supplier | Should -Be 'Organization: Microsoft Corporation'
        $firstParty.downloadLocation |
            Should -Be "git+https://github.com/azure/azure-sdk-for-rust.git@$SourceCommit#sdk/first_party"
        Get-DependsOn $document $firstParty.SPDXID | Should -Be $alpha.SPDXID
        Get-DependsOn $document $beta.SPDXID | Should -Be $alpha.SPDXID
    }

    It 'adds the Rust toolchain components recorded in the archive' {
        $build = New-TestBuild -Root $TestRoot
        Invoke-Generator -Build $build
        $document = Get-Content $build.SbomPath -Raw | ConvertFrom-Json

        $std = Get-Package $document 'Rust standard library'
        $builtins = Get-Package $document 'compiler_builtins'
        $compilerRt = Get-Package $document 'LLVM compiler-rt builtins'
        $memchr = Get-Package $document 'memchr'
        $hashbrown = Get-Package $document 'hashbrown'

        $std.versionInfo | Should -Be '1.95.0'
        $std.licenseDeclared | Should -Be 'MIT OR Apache-2.0'
        $builtins.licenseDeclared | Should -Be 'MIT AND Apache-2.0 WITH LLVM-exception AND (MIT OR Apache-2.0)'
        $compilerRt.licenseDeclared | Should -Be 'Apache-2.0 WITH LLVM-exception AND (NCSA OR MIT)'
        $memchr.Count | Should -Be 1 -Because 'the std copy matches the Cargo graph version'
        $hashbrown.licenseDeclared | Should -Be 'MIT OR Apache-2.0'
        $hashbrown.externalRefs[0].referenceLocator | Should -Be 'pkg:cargo/hashbrown@0.16.1'
        $hashbrown.PSObject.Properties.Name | Should -Not -Contain 'checksums'

        Get-DependsOn $document (Get-Package $document 'native_root').SPDXID | Should -Contain $std.SPDXID
        Get-DependsOn $document $std.SPDXID |
            Should -Be (@($memchr.SPDXID, $hashbrown.SPDXID, $builtins.SPDXID) | Sort-Object)
        Get-DependsOn $document $builtins.SPDXID | Should -Be $compilerRt.SPDXID
    }

    It 'rejects a Cargo package with license "<License>"' -ForEach @(
        @{ License = '' }
        @{ License = 'NONE' }
        @{ License = 'NOASSERTION' }
    ) {
        $build = New-TestBuild -Root $TestRoot
        $tree = Get-Content $build.TreePath -Raw
        [IO.File]::WriteAllText($build.TreePath, $tree.Replace('MIT/Apache-2.0', $License))

        { Invoke-Generator -Build $build } | Should -Throw '*alpha@1.0.0 declares no license*'
        $build.SbomPath | Should -Not -Exist
    }

    It 'rejects <Case>' -ForEach @(
        @{ Case = 'an archive that does not match its metadata'; MetadataSha256 = ('0' * 64); ArchiveStrings = @(); Error = '*does not match metadata*' }
        @{ Case = 'a registry crate missing from the Cargo graph'; MetadataSha256 = $null; ArchiveStrings = @('registry/src/index.crates.io-1949cf8c6b5b557f/gamma-3.0.0/src/lib.rs'); Error = '*not in the Cargo graph: gamma-3.0.0*' }
        @{ Case = 'an archive built by another rustc'; MetadataSha256 = $null; ArchiveStrings = @("/rustc/$('f' * 40)/library/core/src/lib.rs"); Error = '*expected one rustc commit*' }
        @{ Case = 'an unrecorded std vendored crate'; MetadataSha256 = $null; ArchiveStrings = @('/rust/deps/mystery-1.0.0/src/lib.rs'); Error = '*vendors mystery@1.0.0*no recorded license*' }
    ) {
        $build = New-TestBuild -Root $TestRoot -ArchiveStrings $ArchiveStrings -MetadataSha256 $MetadataSha256

        { Invoke-Generator -Build $build } | Should -Throw $Error
        $build.SbomPath | Should -Not -Exist
    }
}
