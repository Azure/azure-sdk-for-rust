# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.
# cSpell:ignore ARTIFACTSTAGINGDIRECTORY JOBATTEMPT

try {
    if ($env:TF_BUILD -eq 'True') {
        $output = [System.IO.Path]::Combine(
            $env:BUILD_ARTIFACTSTAGINGDIRECTORY, "cosspec-results-$($env:SYSTEM_JOBATTEMPT)")
        & ([System.IO.Path]::Combine($PSScriptRoot, '..', 'eng', 'scripts', 'Publish-CosspecResults.ps1')) `
            -OutputDirectory $output
    }
}
finally {
    . ([System.IO.Path]::Combine($PSScriptRoot, '..', 'eng', 'scripts', 'Invoke-CosmosTestCleanup.ps1'))
}
