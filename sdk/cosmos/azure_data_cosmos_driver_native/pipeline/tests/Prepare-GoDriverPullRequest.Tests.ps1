# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

$script:RequiredEvidenceFiles = @(
    'manifest.spdx.json'
    'manifest.spdx.json.sha256'
    'manifest.spdx.cose'
    'manifest.cat'
    'bsi.json'
    'bsi.cose'
)

Describe 'Prepare-GoDriverPullRequest generated tree synchronization' {
    BeforeAll {
        $PipelineDirectory = Split-Path -Parent $PSScriptRoot
        $ScriptPath = Join-Path $PipelineDirectory 'Prepare-GoDriverPullRequest.ps1'
        $MatrixPath = Join-Path $PipelineDirectory 'build-matrix.json'
        $Matrix = Get-Content $MatrixPath -Raw | ConvertFrom-Json

        function Write-TestFile {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Path,

                [Parameter(Mandatory = $true)]
                [string]$Content
            )

            New-Item -ItemType Directory -Path (Split-Path -Parent $Path) -Force | Out-Null
            $normalizedContent = $Content.Replace("`r`n", "`n").Replace("`r", "`n")
            [IO.File]::WriteAllText($Path, $normalizedContent, [Text.UTF8Encoding]::new($false))
        }

        function Invoke-TestGit {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Root,

                [Parameter(Mandatory = $true)]
                [string[]]$Arguments
            )

            & git -C $Root @Arguments
            if ($LASTEXITCODE -ne 0) {
                throw "git $($Arguments -join ' ') failed with exit code $LASTEXITCODE."
            }
        }

        function New-GeneratedFixture {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Root
            )

            foreach ($modulePath in @($Matrix.targets.module_path | Sort-Object -Unique)) {
                $moduleRoot = Join-Path $Root $modulePath
                Write-TestFile -Path (Join-Path $moduleRoot 'go.mod') -Content @"
module $($Matrix.module_root)/$modulePath

go $($Matrix.go_version)
"@
                Write-TestFile `
                    -Path (Join-Path $moduleRoot $Matrix.header_filename) `
                    -Content "int azure_cosmos_test(void);`n"
            }

            $checksumLines = [Collections.Generic.List[string]]::new()
            $provenanceTargets = [Collections.Generic.List[object]]::new()
            foreach ($target in $Matrix.targets) {
                $moduleRoot = Join-Path $Root $target.module_path
                $libraryPath = Join-Path $moduleRoot $Matrix.static_lib_filename
                Write-TestFile -Path $libraryPath -Content "archive-$($target.id)"

                $tag = "cgo && $($target.goos) && $($target.goarch)"
                if ($target.build_tag_extra) {
                    $tag += " && $($target.build_tag_extra)"
                }
                $linkSuffix = if ($target.native_subdir) { "_$($target.native_subdir)" } else { '' }
                $linkPath = Join-Path $moduleRoot "link_$($target.goos)_$($target.goarch)$linkSuffix.go"
                $runtimeFlags = if ($target.PSObject.Properties.Name -contains 'static_runtime_ldflags') {
                    " $(@($target.static_runtime_ldflags) -join ' ')"
                }
                else {
                    ''
                }
                $linkContent = @"
// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

//go:build $tag

package driver

// #cgo LDFLAGS: -L`${SRCDIR} -l$($Matrix.lib_basename)$runtimeFlags
// #include "$($Matrix.header_filename)"
import "C"
"@
                Write-TestFile -Path $linkPath -Content "$linkContent`n"

                $relativeLibraryPath = "$($target.module_path)/$($Matrix.static_lib_filename)"
                $hash = (Get-FileHash $libraryPath -Algorithm SHA256).Hash.ToLowerInvariant()
                $checksumLines.Add("$hash  $relativeLibraryPath")
                $headerHash = (Get-FileHash `
                    (Join-Path $moduleRoot $Matrix.header_filename) `
                    -Algorithm SHA256).Hash.ToLowerInvariant()
                $provenanceTargets.Add([ordered]@{
                    id = [string]$target.id
                    triple = [string]$target.triple
                    module_path = [string]$target.module_path
                    static_library_path = $relativeLibraryPath
                    static_library_sha256 = $hash
                    header_sha256 = $headerHash
                })
            }
            Write-TestFile -Path (Join-Path $Root 'SHA256SUMS') -Content ($checksumLines -join "`n")
            $provenance = [ordered]@{
                schema_version = 2
                source_commit = '0123456789abcdef0123456789abcdef01234567'
                native_interface_crate = $Matrix.native_interface_crate
                native_interface_version = '0.1.0'
                rust_driver_crate = $Matrix.rust_driver_crate
                rust_driver_version = '0.7.0'
                targets = @($provenanceTargets)
            }
            Write-TestFile `
                -Path (Join-Path $Root 'provenance.json') `
                -Content ($provenance | ConvertTo-Json -Depth 6)
        }

        function Add-TestModuleEvidence {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Root,

                [Parameter(Mandatory = $true)]
                [string]$File,

                [Parameter(Mandatory = $true)]
                [string]$Field
            )

            $provenancePath = Join-Path $Root 'provenance.json'
            $provenance = Get-Content $provenancePath -Raw | ConvertFrom-Json
            $provenance.schema_version = 3
            foreach ($target in @($provenance.targets)) {
                $evidencePath = Join-Path $Root $target.module_path $File
                Write-TestFile -Path $evidencePath -Content "$File for $($target.id)`n"
                $target | Add-Member -NotePropertyName $Field -NotePropertyValue (
                    (Get-FileHash $evidencePath -Algorithm SHA256).Hash.ToLowerInvariant()
                )
            }
            Write-TestFile -Path $provenancePath -Content ($provenance | ConvertTo-Json -Depth 6)
        }

        function Add-TestNotices {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Root
            )

            Add-TestModuleEvidence -Root $Root -File 'NOTICE.txt' -Field 'notice_sha256'
        }

        function Add-TestSboms {
            param(
                [Parameter(Mandatory = $true)]
                [string]$Root
            )

            Add-TestModuleEvidence -Root $Root -File 'sbom.spdx.json' -Field 'sbom_sha256'
            Add-TestModuleEvidence -Root $Root -File 'sbom.spdx3.json' -Field 'sbom_spdx3_sha256'
            Add-TestModuleEvidence -Root $Root -File 'libazurecosmosdriver.spdx.json' -Field 'component_sbom_sha256'
        }
    }

    BeforeEach {
        Mock go {
            $global:LASTEXITCODE = 0
        }

        $GeneratedRoot = Join-Path $TestDrive 'generated'
        $CheckoutRoot = Join-Path $TestDrive 'checkout'
        Remove-Item $GeneratedRoot, $CheckoutRoot -Recurse -Force -ErrorAction SilentlyContinue
        New-GeneratedFixture -Root $GeneratedRoot
        foreach ($evidenceFile in $RequiredEvidenceFiles) {
            Write-TestFile `
                -Path (Join-Path $GeneratedRoot "_manifest/spdx_2.2/$evidenceFile") `
                -Content "evidence-$evidenceFile`n"
        }
        $DiagnosticLogName = "ESRPClientLogs$([DateTime]::UtcNow.ToString('yyyyMMddHHmmssfff')).json"
        Write-TestFile `
            -Path (Join-Path $GeneratedRoot "_manifest/spdx_2.2/$DiagnosticLogName") `
            -Content "restricted diagnostics`n"
        Write-TestFile `
            -Path (Join-Path $GeneratedRoot '_manifest/spdx_2.2/unrelated-evidence.tmp') `
            -Content "unrelated evidence`n"

        New-Item -ItemType Directory -Path $CheckoutRoot | Out-Null
        Invoke-TestGit -Root $CheckoutRoot -Arguments @('init', '--quiet')
        Invoke-TestGit -Root $CheckoutRoot -Arguments @('config', 'user.name', 'Pipeline Test')
        Invoke-TestGit -Root $CheckoutRoot -Arguments @('config', 'user.email', 'pipeline-test@example.com')
        Write-TestFile -Path (Join-Path $CheckoutRoot 'README.md') -Content "hand maintained`n"
        Write-TestFile `
            -Path (Join-Path $CheckoutRoot 'linux/arm64/retired-link.go') `
            -Content "package retired`n"
        Write-TestFile `
            -Path (Join-Path $CheckoutRoot 'windows/arm64/native/libazurecosmosdriver.a') `
            -Content 'retired archive'
        Invoke-TestGit -Root $CheckoutRoot -Arguments @('add', '-A')
        Invoke-TestGit -Root $CheckoutRoot -Arguments @('commit', '--quiet', '-m', 'Seed downstream checkout')
    }

    It 'omits artifact diagnostics from the generated downstream PR' {
        Test-Path (Join-Path $GeneratedRoot "_manifest/spdx_2.2/$DiagnosticLogName") |
            Should -BeTrue

        & $ScriptPath `
            -GeneratedRoot $GeneratedRoot `
            -CheckoutRoot $CheckoutRoot `
            -MatrixPath $MatrixPath

        $stagedChanges = @(& git -C $CheckoutRoot diff --cached --name-status)
        $stagedChanges | Should -Contain "D`tlinux/arm64/retired-link.go"
        $stagedChanges | Should -Contain "D`twindows/arm64/native/libazurecosmosdriver.a"
        $stagedChanges | Should -Contain "A`tlinux/amd64/libazurecosmosdriver.a"
        $stagedChanges | Where-Object {
            $_ -match '^A\t.+/native/(libazurecosmosdriver\.a|azurecosmosdriver\.h)$'
        } | Should -BeNullOrEmpty
        Get-Content (Join-Path $CheckoutRoot 'README.md') -Raw | Should -Be "hand maintained`n"
        $stagedChanges | Where-Object { $_ -match 'README\.md$' } | Should -BeNullOrEmpty
        $publishedEvidence = @(
            Get-ChildItem (Join-Path $CheckoutRoot '_manifest/spdx_2.2') -File |
                ForEach-Object { $_.Name } |
                Sort-Object
        )
        $publishedEvidence | Should -Be @($RequiredEvidenceFiles | Sort-Object)
        Test-Path (Join-Path $CheckoutRoot "_manifest/spdx_2.2/$DiagnosticLogName") |
            Should -BeFalse
        Test-Path (Join-Path $CheckoutRoot '_manifest/spdx_2.2/unrelated-evidence.tmp') |
            Should -BeFalse
        $stagedPaths = @(& git -C $CheckoutRoot diff --cached --name-only)
        $stagedPaths | Where-Object { $_ -match 'ClientLogs|\.log$|unrelated-evidence' } |
            Should -BeNullOrEmpty
        foreach ($evidenceFile in $RequiredEvidenceFiles) {
            $stagedChanges | Should -Contain "A`t_manifest/spdx_2.2/$evidenceFile"
        }
        $stagedChanges | Should -Contain "A`tprovenance.json"
    }

    It 'rejects a provenance archive path that differs from the module layout' {
        $provenancePath = Join-Path $GeneratedRoot 'provenance.json'
        $provenance = Get-Content $provenancePath -Raw | ConvertFrom-Json
        $provenance.targets[0].static_library_path =
            "$($provenance.targets[0].module_path)/native/libazurecosmosdriver.a"
        Write-TestFile `
            -Path $provenancePath `
            -Content ($provenance | ConvertTo-Json -Depth 6)

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw '*invalid static_library_path*'
    }

    It 'stages per-module notices bound by schema 3 provenance' {
        Add-TestNotices -Root $GeneratedRoot

        & $ScriptPath `
            -GeneratedRoot $GeneratedRoot `
            -CheckoutRoot $CheckoutRoot `
            -MatrixPath $MatrixPath

        $stagedChanges = @(& git -C $CheckoutRoot diff --cached --name-status)
        foreach ($modulePath in @($Matrix.targets.module_path | Sort-Object -Unique)) {
            $stagedChanges | Should -Contain "A`t$modulePath/NOTICE.txt"
        }
    }

    It 'rejects a notice whose bytes differ from provenance' {
        Add-TestNotices -Root $GeneratedRoot
        Write-TestFile -Path (Join-Path $GeneratedRoot 'linux/amd64/NOTICE.txt') -Content "edited`n"

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw '*invalid notice_sha256*'
    }

    It 'rejects a notice that schema 2 provenance does not bind' {
        Write-TestFile -Path (Join-Path $GeneratedRoot 'linux/amd64/NOTICE.txt') -Content "notices`n"

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw '*unexpected*linux/amd64/NOTICE.txt*'
    }

    It 'stages per-module SBOMs bound by schema 3 provenance alongside notices' {
        Add-TestNotices -Root $GeneratedRoot
        Add-TestSboms -Root $GeneratedRoot

        & $ScriptPath `
            -GeneratedRoot $GeneratedRoot `
            -CheckoutRoot $CheckoutRoot `
            -MatrixPath $MatrixPath

        $stagedChanges = @(& git -C $CheckoutRoot diff --cached --name-status)
        foreach ($modulePath in @($Matrix.targets.module_path | Sort-Object -Unique)) {
            foreach ($file in 'NOTICE.txt', 'sbom.spdx.json', 'sbom.spdx3.json', 'libazurecosmosdriver.spdx.json') {
                $stagedChanges | Should -Contain "A`t$modulePath/$file"
            }
        }
    }

    It 'stages per-module SBOMs without notices' {
        Add-TestSboms -Root $GeneratedRoot

        & $ScriptPath `
            -GeneratedRoot $GeneratedRoot `
            -CheckoutRoot $CheckoutRoot `
            -MatrixPath $MatrixPath

        $stagedChanges = @(& git -C $CheckoutRoot diff --cached --name-status)
        $stagedChanges | Should -Contain "A`tlinux/amd64/sbom.spdx3.json"
        $stagedChanges | Should -Contain "A`tlinux/amd64/libazurecosmosdriver.spdx.json"
        $stagedChanges | Where-Object { $_ -match 'NOTICE\.txt$' } | Should -BeNullOrEmpty
    }

    It 'rejects an incomplete SBOM bundle even when all its files match provenance' {
        Add-TestModuleEvidence -Root $GeneratedRoot -File 'sbom.spdx.json' -Field 'sbom_sha256'
        Add-TestModuleEvidence -Root $GeneratedRoot -File 'sbom.spdx3.json' -Field 'sbom_spdx3_sha256'

        {
            & $ScriptPath -GeneratedRoot $GeneratedRoot -CheckoutRoot $CheckoutRoot -MatrixPath $MatrixPath
        } | Should -Throw '*must bind all three SBOMs*'
    }

    It 'rejects <File> whose bytes differ from provenance' -ForEach @(
        @{ File = 'sbom.spdx3.json'; Field = 'sbom_spdx3_sha256' }
        @{ File = 'libazurecosmosdriver.spdx.json'; Field = 'component_sbom_sha256' }
    ) {
        Add-TestSboms -Root $GeneratedRoot
        Write-TestFile -Path (Join-Path $GeneratedRoot 'darwin/arm64' $File) -Content "edited`n"

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw "*invalid $Field*"
    }

    It 'rejects an SBOM that schema 2 provenance does not bind' {
        Write-TestFile -Path (Join-Path $GeneratedRoot 'linux/amd64/sbom.spdx.json') -Content "{}`n"

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw '*unexpected*linux/amd64/sbom.spdx.json*'
    }

    It 'rejects unexpected files outside the managed roots' {
        Write-TestFile -Path (Join-Path $GeneratedRoot 'unexpected.txt') -Content "unexpected`n"

        {
            & $ScriptPath `
                -GeneratedRoot $GeneratedRoot `
                -CheckoutRoot $CheckoutRoot `
                -MatrixPath $MatrixPath
        } | Should -Throw '*unexpected.txt*'
    }

    It 'fails closed when any required evidence bundle file is missing' {
        foreach ($evidenceFile in $RequiredEvidenceFiles) {
            $evidencePath = Join-Path $GeneratedRoot "_manifest/spdx_2.2/$evidenceFile"
            $evidenceContent = Get-Content $evidencePath -Raw
            Remove-Item $evidencePath

            {
                & $ScriptPath `
                    -GeneratedRoot $GeneratedRoot `
                    -CheckoutRoot $CheckoutRoot `
                    -MatrixPath $MatrixPath
            } | Should -Throw "*missing required 1ES evidence bundle files*$evidenceFile*"

            Write-TestFile -Path $evidencePath -Content $evidenceContent
        }
    }
}
