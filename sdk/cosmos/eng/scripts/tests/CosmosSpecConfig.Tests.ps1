# Copyright (c) Microsoft Corporation. All rights reserved.
# Licensed under the MIT License.

BeforeAll {
    . ([System.IO.Path]::Combine($PSScriptRoot, '..', 'CosmosSpecConfig.ps1'))
}

Describe 'Cosmos spec emulator config selection' {
    BeforeEach {
        $originalConfig = $env:COSSPEC_CONFIG
        $originalSetupConfig = $env:COSSPEC_SETUP_CONFIG
        Remove-Item Env:COSSPEC_CONFIG, Env:COSSPEC_SETUP_CONFIG -ErrorAction Ignore
    }

    AfterEach {
        $env:COSSPEC_CONFIG = $originalConfig
        $env:COSSPEC_SETUP_CONFIG = $originalSetupConfig
    }

    It 'selects and cleans up the <Backend> config' -ForEach @(
        @{ Backend = 'emulator' }
        @{ Backend = 'emulator-vnext' }
    ) {
        Set-CosmosSpecEmulatorConfig -Backend $Backend
        [System.IO.Path]::GetFileName($env:COSSPEC_CONFIG) | Should -Be "$Backend.toml"
        Test-Path -LiteralPath $env:COSSPEC_CONFIG | Should -BeTrue
        Clear-CosmosSpecEmulatorConfig
        $env:COSSPEC_CONFIG | Should -BeNullOrEmpty
    }

    It 'preserves an explicit caller config for vNext' {
        $env:COSSPEC_CONFIG = 'custom.toml'
        Set-CosmosSpecEmulatorConfig -Backend emulator-vnext
        Clear-CosmosSpecEmulatorConfig
        $env:COSSPEC_CONFIG | Should -Be 'custom.toml'
    }
}
