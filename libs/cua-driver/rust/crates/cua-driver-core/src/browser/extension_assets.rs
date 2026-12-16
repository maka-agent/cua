// SPDX-License-Identifier: MIT
//! Maka extension source embedded in the maka CLI build.

pub(super) const EXTENSION_ASSETS: &[(&str, &[u8])] = &[
    (
        "manifest.json",
        include_bytes!("extension_assets/manifest.json"),
    ),
    (
        "chunking.mjs",
        include_bytes!("extension_assets/chunking.mjs"),
    ),
    (
        "background.mjs",
        include_bytes!("extension_assets/background.mjs"),
    ),
    (
        "icon-16.png",
        include_bytes!("extension_assets/icon-16.png"),
    ),
    (
        "icon-32.png",
        include_bytes!("extension_assets/icon-32.png"),
    ),
    (
        "icon-48.png",
        include_bytes!("extension_assets/icon-48.png"),
    ),
    (
        "icon-128.png",
        include_bytes!("extension_assets/icon-128.png"),
    ),
];
