// SPDX-License-Identifier: MIT
//! Maka extension source embedded in the maka CLI build.

pub(super) const EXTENSION_ASSETS: &[(&str, &str)] = &[
    (
        "manifest.json",
        include_str!("extension_assets/manifest.json"),
    ),
    (
        "chunking.mjs",
        include_str!("extension_assets/chunking.mjs"),
    ),
    (
        "background.mjs",
        include_str!("extension_assets/background.mjs"),
    ),
];
