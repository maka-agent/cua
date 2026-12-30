// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Platform-agnostic browser-tool v1 core.
//!
//! Typed browser inspection, preparation, navigation, input, dialog, upload,
//! and download tools over an exact-or-refused binding model:
//!
//! - The extension entrypoint is `pid + window_id`. Browser target ids,
//!   tab ids, and page refs (`p<snapshot>:<index>`) are opaque,
//!   session-scoped capabilities minted by core.
//! - Mutation is permitted only for **exact** bindings (unique
//!   bounds-correlated, optionally title-tie-broken). Heuristic
//!   bindings are read-only; everything else is a structured refusal
//!   with a stable code (see [`refusal::BrowserRefusalCode`]).
//! - Core owns schemas, semantics, CDP target handling, the target/ref
//!   store, lifecycle cleanup and correlation. Platform adapters
//!   implement [`platform::BrowserPlatform`] for process identity,
//!   endpoint ownership, extension window metadata, classification and
//!   explicit setup — without depending on core internals.
//!
//! Wiring (per platform crate):
//! ```ignore
//! let engine = BrowserEngine::new(Arc::new(MyPlatformAdapter::new()));
//! register_browser_tools(&engine, &mut registry);
//! ```
//!
//! The legacy `crate::page` contract remains separate because its first-page
//! and URL-hint semantics predate exact browser capabilities. Its CDP paths
//! nevertheless reuse the pooled, loopback-validated WebSocket transport in
//! [`cdp_ws`] so the repository has one event-capable demultiplexer.
//!
//! v2 DOM-ref slice: snapshots compose shadow DOM (piercing, minus
//! user-agent roots), same-process iframes (via `contentDocument`),
//! and — only when the capability is proven live — OOPIF child targets
//! auto-attached beneath the bound tab's maka session. Every ref
//! carries its frame's document identity (frame id + loader id), which
//! is re-proven before any mutation; frames whose identity or
//! capability cannot be proven are omitted or refused, never guessed.

pub(crate) mod action_outcome;
mod adapter_support;
pub mod binding;
pub mod cdp_ws;
pub use cdp_ws::CdpFailureDisposition;
pub mod download;
pub mod engine;
mod extension_broker;
mod extension_catalog;
mod extension_framing;
mod extension_host;
mod extension_install;
pub mod extension_process;
mod extension_provider;
mod grant;
pub mod host_handoff;
mod input;
mod js_string;
pub use js_string::JsonStringLiteral;
mod keyed_gates;
mod local_ipc;
pub mod managed_policy;
#[cfg(test)]
pub(crate) mod mock_cdp;
mod motion_policy;
mod mutation;
pub mod platform;
pub mod pointer;
mod prepare;
mod reconnect;
pub mod refusal;
mod semantic;
mod setup_descriptor;
pub mod store;
pub mod tools;
pub mod types;
#[cfg(test)]
mod v2_tests;

pub use adapter_support::{
    fetch_json_version_ws_url, is_electron_app_layout, is_firefox, loopback_websocket_port,
    parse_devtools_active_port, BrowserCursorTracker,
};
pub use engine::BrowserEngine;
pub use platform::{
    BrowserConsentOutcome, BrowserConsentRequest, BrowserForegroundWatch, BrowserPlatform,
    BrowserVisualAction, BrowserVisualActionKind, ExistingProfileSetupOutcome,
    ExistingProfileSetupRequest, IsolatedBrowserProcess, PrepareAction, PrepareAttachment,
    PrepareAttachmentKind, PrepareOutcome, PrepareProfile, PrepareProfileMode, PrepareRequest,
    PrepareSideEffects, PrepareStrategy,
};
pub use refusal::{BrowserRefusal, BrowserRefusalCode};

pub use setup_descriptor::{
    existing_profile_setup_descriptor, BrowserSetupDescriptor, EXISTING_PROFILE_SETUP_READY_TIMEOUT,
};
pub use tools::register_browser_tools;
pub use types::{
    BindingQuality, BrowserClassification, BrowserEngineFamily, BrowserProduct,
    EndpointOwnershipMethod, EndpointOwnershipProof, NativeOwnershipMethod, NativeOwnershipProof,
    NativeWindowInfo, OwnedEndpoint, ProcessFingerprint, Rect,
};

pub(crate) fn session_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": format!(
            "{} Browser targets, tabs, and refs belong to the resolved lifecycle session.",
            cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION
        )
    })
}

pub(crate) fn required_session_schema() -> serde_json::Value {
    serde_json::json!({
        "type": "string",
        "description": "For multi-call work, prefer a short public session label and repeat it on every call that accepts it. This tool requires the label that owns its browser target, tab, and refs."
    })
}

fn is_dos_reserved_device_name(name: &str) -> bool {
    let bytes = name.as_bytes();
    match bytes.len() {
        3 => {
            bytes.eq_ignore_ascii_case(b"CON")
                || bytes.eq_ignore_ascii_case(b"PRN")
                || bytes.eq_ignore_ascii_case(b"AUX")
                || bytes.eq_ignore_ascii_case(b"NUL")
        }
        4 => {
            (bytes[..3].eq_ignore_ascii_case(b"COM") || bytes[..3].eq_ignore_ascii_case(b"LPT"))
                && matches!(bytes[3], b'1'..=b'9')
        }
        _ => false,
    }
}

fn can_strip_windows_verbatim(candidate: &str, prefix_len: usize) -> bool {
    if candidate.encode_utf16().count() >= 260 || candidate.contains('/') {
        return false;
    }
    let tail = &candidate[prefix_len..];
    if tail.is_empty() {
        return true;
    }
    for component in tail.split('\\') {
        if component.is_empty()
            || component == "."
            || component == ".."
            || component.ends_with(' ')
            || component.ends_with('.')
        {
            return false;
        }
        let stem = component
            .split('.')
            .next()
            .unwrap_or(component)
            .trim_end_matches(' ');
        if is_dos_reserved_device_name(stem) {
            return false;
        }
    }
    true
}

/// Strip safe Windows verbatim prefixes (`\\?\X:\...` -> `X:\...` and
/// `\\?\UNC\server\share\...` -> `\\server\share\...`) while preserving
/// original casing and leaving device/volume GUID or Win32-unsafe paths untouched.
pub(crate) fn strip_windows_verbatim_str(raw: &str) -> std::borrow::Cow<'_, str> {
    let Some(rest) = raw.strip_prefix(r"\\?\") else {
        return std::borrow::Cow::Borrowed(raw);
    };
    if rest.len() >= 4 && rest.as_bytes()[..4].eq_ignore_ascii_case(b"UNC\\") {
        let tail = &rest[4..];
        if let Some((server, after)) = tail.split_once('\\') {
            if !server.is_empty() && !after.is_empty() && !after.starts_with('\\') {
                let candidate = format!(r"\\{tail}");
                if can_strip_windows_verbatim(&candidate, 2) {
                    return std::borrow::Cow::Owned(candidate);
                }
            }
        }
        return std::borrow::Cow::Borrowed(raw);
    }
    let bytes = rest.as_bytes();
    if bytes.len() >= 3 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' && bytes[2] == b'\\' {
        if can_strip_windows_verbatim(rest, 3) {
            return std::borrow::Cow::Borrowed(rest);
        }
    }
    std::borrow::Cow::Borrowed(raw)
}

pub(crate) fn paths_match_ignoring_windows_verbatim(
    left: &std::path::Path,
    right: &std::path::Path,
) -> bool {
    if left == right {
        return true;
    }
    match (left.to_str(), right.to_str()) {
        (Some(a), Some(b)) => strip_windows_verbatim_str(a) == strip_windows_verbatim_str(b),
        _ => false,
    }
}

/// Strip a safe Windows `\\?\` verbatim prefix from a complete final path
/// (such as a manifest file, registry target, or executable), returning the
/// normalized path when Win32-safe or the original path otherwise.
#[cfg(any(windows, test))]
pub(crate) fn strip_windows_verbatim_path(path: &std::path::Path) -> std::path::PathBuf {
    if let Some(text) = path.to_str() {
        let stripped = strip_windows_verbatim_str(text);
        if stripped.as_ref() != text {
            return std::path::PathBuf::from(stripped.as_ref());
        }
    }
    path.to_path_buf()
}

/// Canonicalize a host path and normalize away safe Windows `\\?\` verbatim
/// prefixes so native-messaging manifests and registry entries stay usable by
/// Chromium-family browsers.
pub(crate) fn canonical_host_path(path: &std::path::Path) -> std::io::Result<std::path::PathBuf> {
    let canonical = std::fs::canonicalize(path)?;
    #[cfg(windows)]
    {
        return Ok(strip_windows_verbatim_path(&canonical));
    }
    #[cfg(not(windows))]
    Ok(canonical)
}

pub use extension_process::{discover_extension_endpoints, ExtensionAdapterMode};
pub use extension_provider::{
    ExtensionBrowserProvider, ExtensionDownloadInfo, ExtensionProviderError,
    ExtensionProviderEvent, ExtensionTabInfo,
};
pub use local_ipc::{ExtensionEndpointIdentity, IpcError, ValidatedExtensionEndpoint};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn browser_session_schema_keeps_naming_and_capability_guidance_together() {
        let schema = session_schema();
        let description = schema["description"]
            .as_str()
            .expect("browser session description");
        assert!(description.contains("prefer a short public session label"));
        assert!(description.contains("repeat it on every call that accepts it"));
        assert!(description.contains("Browser targets, tabs, and refs"));
    }

    #[test]
    fn required_browser_session_schema_does_not_suggest_omission() {
        let schema = required_session_schema();
        let description = schema["description"]
            .as_str()
            .expect("required browser session description");
        assert!(description.contains("prefer a short public session label"));
        assert!(description.contains("repeat it on every call that accepts it"));
        assert!(description.contains("requires the label"));
        assert!(!description.contains("Omit it"));
    }

    #[test]
    fn strip_windows_verbatim_normalizes_drive_and_unc_without_touching_volumes() {
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\C:\Users\Alice\AppData\Local\Maka.exe"),
            r"C:\Users\Alice\AppData\Local\Maka.exe"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\d:\MixedCase\MakaBrowserConnectors"),
            r"d:\MixedCase\MakaBrowserConnectors"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\UNC\FileServer\Share\Bin\maka.exe"),
            r"\\FileServer\Share\Bin\maka.exe"
        );
        assert_eq!(
            strip_windows_verbatim_str(r"\\?\unc\Server\Share"),
            r"\\Server\Share"
        );
        let volume = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\Maka\maka.exe";
        assert_eq!(strip_windows_verbatim_str(volume), volume);
        // Drive root C:\ is allowed to strip.
        assert_eq!(strip_windows_verbatim_str(r"\\?\C:\"), r"C:\");

        // MAX_PATH boundary: 259 UTF-16 code units strips; 260 stays verbatim.
        let path_259 = format!(r"C:\{}", "a".repeat(256));
        assert_eq!(path_259.encode_utf16().count(), 259);
        assert_eq!(
            strip_windows_verbatim_str(&format!(r"\\?\{path_259}")),
            path_259
        );
        let path_260 = format!(r"C:\{}", "a".repeat(257));
        assert_eq!(path_260.encode_utf16().count(), 260);
        let verbatim_260 = format!(r"\\?\{path_260}");
        assert_eq!(strip_windows_verbatim_str(&verbatim_260), verbatim_260);

        // Surrogate pair counts as 2 UTF-16 code units: 255 ASCII + 1 emoji (2) + "C:\" (3) = 260.
        let emoji_260 = format!(r"\\?\C:\{}😀", "a".repeat(255));
        assert_eq!(strip_windows_verbatim_str(&emoji_260), emoji_260);

        // Non-reserved lookalikes and leading dots are safe to strip.
        for (raw, expected) in [
            (r"\\?\C:\Users\console.exe", r"C:\Users\console.exe"),
            (r"\\?\C:\Users\COM10\app.exe", r"C:\Users\COM10\app.exe"),
            (r"\\?\C:\Users\LPT0\app.exe", r"C:\Users\LPT0\app.exe"),
            (r"\\?\C:\Users\.maka\bin", r"C:\Users\.maka\bin"),
        ] {
            assert_eq!(strip_windows_verbatim_str(raw), expected);
        }

        // Unsafe components, separators, trailing spaces/dots, and DOS reserved names stay verbatim.
        for untouched in [
            r"\\?\Global\foo",
            r"\\?\C:",
            r"\\?\UNC\",
            r"\\?\UNC\onlyserver",
            r"\\?\UNC\\bad",
            r"\\?\C:\Users/Alice\maka.exe",
            r"\\?\C:\Users\\Alice\maka.exe",
            r"\\?\C:\Users\Alice\",
            r"\\?\C:\Users\.\maka.exe",
            r"\\?\C:\Users\..\maka.exe",
            r"\\?\C:\Users\Alice \maka.exe",
            r"\\?\C:\Users\Alice.\maka.exe",
            r"\\?\C:\Users\CON",
            r"\\?\C:\Users\prn.txt",
            r"\\?\C:\Users\Aux .exe",
            r"\\?\C:\Users\nul.tar.gz",
            r"\\?\C:\Users\COM1\maka.exe",
            r"\\?\C:\Users\com9.log",
            r"\\?\C:\Users\LPT1",
            r"\\?\C:\Users\lpt9 .bin",
            r"\\?\UNC\Server\NUL\maka.exe",
            r"\\?\UNC\Server\Share \maka.exe",
            r"C:\Users\Alice\maka.exe",
            "/Users/alice/maka",
        ] {
            assert_eq!(
                strip_windows_verbatim_str(untouched),
                untouched,
                "must keep verbatim: {untouched}"
            );
        }
    }

    #[test]
    fn deferred_stripping_preserves_verbatim_when_parent_is_short_but_final_file_reaches_max_path()
    {
        // Parent directory (< 260) stays canonical until joined with the final manifest filename.
        let parent_dir = format!(r"\\?\C:\{}", "a".repeat(200));
        assert!(strip_windows_verbatim_str(&parent_dir).encode_utf16().count() < 260);

        let final_long_manifest = format!(
            r"{parent_dir}\MakaBrowserConnectors\org.apache.maka.browser_connector.json"
        );
        let stripped_len = final_long_manifest
            .strip_prefix(r"\\?\")
            .unwrap()
            .encode_utf16()
            .count();
        assert!(stripped_len >= 260);
        assert_eq!(
            strip_windows_verbatim_path(std::path::Path::new(&final_long_manifest)),
            std::path::PathBuf::from(&final_long_manifest),
            r"final path >= 260 must retain \\?\ verbatim prefix"
        );

        let short_manifest = r"\\?\C:\Users\Alice\AppData\Local\MakaBrowserConnectors\org.apache.maka.browser_connector.json";
        assert_eq!(
            strip_windows_verbatim_path(std::path::Path::new(short_manifest)),
            std::path::PathBuf::from(
                r"C:\Users\Alice\AppData\Local\MakaBrowserConnectors\org.apache.maka.browser_connector.json"
            )
        );
    }
}
