# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

function Set-CosmosSpecEmulatorConfig {
    param(
        [ValidateSet('emulator', 'emulator-vnext')]
        [string] $Backend = 'emulator'
    )

    if (-not (Test-Path Env:COSSPEC_CONFIG)) {
        $env:COSSPEC_CONFIG = [System.IO.Path]::GetFullPath(
            [System.IO.Path]::Combine($PSScriptRoot, '..', '..', 'cosspec', 'configs', "$Backend.toml"))
        $env:COSSPEC_SETUP_CONFIG = $env:COSSPEC_CONFIG
    }
}

function Clear-CosmosSpecEmulatorConfig {
    if ($env:COSSPEC_SETUP_CONFIG -and $env:COSSPEC_CONFIG -ceq $env:COSSPEC_SETUP_CONFIG) {
        $env:COSSPEC_CONFIG = $null
    }
    $env:COSSPEC_SETUP_CONFIG = $null
}
