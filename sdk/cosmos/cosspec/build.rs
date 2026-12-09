// Copyright (c) Microsoft Corporation. All rights reserved.
// Licensed under the MIT License.

fn main() {
    println!(
        "cargo:rustc-check-cfg=cfg(test_category, values(\"emulator_vnext\", \"emulator_vnext_gateway_v2\", \"emulator_vnext_binary\"))"
    );
}
