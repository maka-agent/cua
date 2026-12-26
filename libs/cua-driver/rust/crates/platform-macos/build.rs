// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

fn main() {
    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os != "macos" {
        return;
    }

    let source = "src/sck_bridge.m";
    println!("cargo:rerun-if-changed={source}");
    cc::Build::new()
        .file(source)
        .flag("-fobjc-arc")
        .flag("-Wall")
        .flag("-Wextra")
        .flag_if_supported("-fno-objc-msgsend-class-selector-stubs")
        .compile("cua_sck_bridge");

    // Link system frameworks explicitly so downstream binaries propagate them.
    // Under MACOSX_DEPLOYMENT_TARGET=11.0, Clang marks all API_AVAILABLE(macos(12.3+))
    // ScreenCaptureKit symbols N_WEAK_REF, so ld64 and ld64.lld automatically emit
    // LC_LOAD_WEAK_DYLIB for ScreenCaptureKit without non-propagating link-arg flags.
    for framework in [
        "AppKit",
        "AVFoundation",
        "CoreGraphics",
        "CoreMedia",
        "CoreVideo",
        "Foundation",
        "QuartzCore",
        "ScreenCaptureKit",
    ] {
        println!("cargo:rustc-link-lib=framework={framework}");
    }
}
