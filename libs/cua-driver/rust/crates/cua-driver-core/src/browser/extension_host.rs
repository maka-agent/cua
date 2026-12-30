// SPDX-License-Identifier: MIT

//! Pure extension-host entry discrimination and registration planning.
//!
//! An origin argument selects an explicitly configured adapter. It does not
//! authenticate Chrome or attest an extension signature. Sibling `extension_process`
//! owns the finite Chrome process and retains current-user IPC and claim boundaries.

use serde::{Deserialize, Serialize};
use std::{
    ffi::OsString,
    path::{Path, PathBuf},
};

pub(crate) const MAKA_HOST_NAME: &str = "org.apache.maka.browser_connector";
/// Official Chrome Web Store extension ID for Maka Browser Connector.
pub const OFFICIAL_MAKA_EXTENSION_ID: &str = "hpmobaogfkdhjgnhgollmjijdopkepni";

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtensionOrigin {
    id: String,
    origin: String,
}

impl ExtensionOrigin {
    pub(crate) fn id(&self) -> &str {
        &self.id
    }
    pub(crate) fn from_id(id: &str) -> Result<Self, HostError> {
        if id.len() != 32 || !id.bytes().all(|byte| (b'a'..=b'p').contains(&byte)) {
            return Err(HostError::InvalidExtensionId);
        }
        Ok(Self {
            id: id.to_owned(),
            origin: format!("chrome-extension://{id}/"),
        })
    }

    #[allow(dead_code)]
    pub(crate) fn validate_hello_id(&self, actual: &str) -> Result<(), HostError> {
        if actual != self.id {
            return Err(HostError::HelloIdentityMismatch);
        }
        Ok(())
    }
}

/// Values come from trusted installation configuration, never a page or tool.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AdapterRegistration {
    host_name: String,
    extension: ExtensionOrigin,
}

impl AdapterRegistration {
    #[allow(dead_code)]
    pub(crate) fn host_name(&self) -> &str {
        &self.host_name
    }

    pub(crate) fn maka(extension: ExtensionOrigin) -> Self {
        Self {
            host_name: MAKA_HOST_NAME.to_owned(),
            extension,
        }
    }

    /// Construct an explicitly selected compatibility registration plan.
    ///
    /// This selects an exact host namespace and extension origin; it does not
    /// implement a foreign protocol or overwrite an existing registration.
    pub(crate) fn selected_adapter(
        host_name: &str,
        extension: ExtensionOrigin,
    ) -> Result<Self, HostError> {
        if !valid_host_name(host_name) {
            return Err(HostError::InvalidHostName);
        }
        Ok(Self {
            host_name: host_name.to_owned(),
            extension,
        })
    }

    /// Recognize only this adapter's exact registered origin argument.
    ///
    /// `arguments` excludes argv[0]. Call before application logging or CLI
    /// setup. `None` means the normal application path; no side effects occur.
    pub(crate) fn invocation(
        &self,
        arguments: &[OsString],
        platform: Platform,
    ) -> Result<Option<ExtensionInvocation>, HostError> {
        let origin = self.extension.origin.as_str();
        let is_origin = |arg: &OsString| arg.to_str() == Some(origin);
        let parent_window = match arguments {
            [only] if is_origin(only) => None,
            [first, second] if is_origin(first) => {
                if platform != Platform::Windows {
                    return Err(HostError::InvalidInvocation);
                }
                Some(parse_parent_window(second).ok_or(HostError::InvalidInvocation)?)
            }
            [first, second] if is_origin(second) => {
                if platform != Platform::Windows {
                    return Err(HostError::InvalidInvocation);
                }
                Some(parse_parent_window(first).ok_or(HostError::InvalidInvocation)?)
            }
            args if args.iter().any(is_origin) => return Err(HostError::InvalidInvocation),
            _ => return Ok(None),
        };
        Ok(Some(ExtensionInvocation {
            host_name: self.host_name.clone(),
            declared_origin: self.extension.origin.clone(),
            parent_window,
        }))
    }
}

fn parse_parent_window(arg: &OsString) -> Option<i128> {
    let number = arg.to_str()?.strip_prefix("--parent-window=")?;
    if let Some(digits) = number.strip_prefix('-') {
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        number.parse::<i64>().ok().map(i128::from)
    } else {
        if number.is_empty() || !number.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        number.parse::<u64>().ok().map(i128::from)
    }
}

fn valid_host_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.ends_with('.')
        && !name.contains("..")
        && name.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'.')
        })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Platform {
    Linux,
    Macos,
    Windows,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ExtensionInvocation {
    pub(crate) host_name: String,
    pub(crate) declared_origin: String,
    /// Chrome's optional Windows parent-window value is metadata, not authority.
    pub(crate) parent_window: Option<i128>,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HostError {
    #[error("extension id must contain exactly 32 lowercase characters a through p")]
    InvalidExtensionId,
    #[error("extension-host name is invalid")]
    InvalidHostName,
    #[error("extension-host invocation has unexpected arguments")]
    InvalidInvocation,
    #[error("extension hello id differs from the selected registered-origin claim")]
    #[allow(dead_code)]
    HelloIdentityMismatch,
    #[error("registration path must be an absolute Unicode path")]
    InvalidPath,
    #[error("Windows requires an explicitly selected own manifest directory")]
    MissingWindowsManifestDirectory,
    #[error("existing registration differs; refusing to overwrite it")]
    RegistrationConflict,
    #[error("registration JSON is invalid: {0}")]
    Json(#[from] serde_json::Error),
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
struct ExtensionManifest {
    name: String,
    description: String,
    path: String,
    #[serde(rename = "type")]
    kind: &'static str,
    allowed_origins: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistryEntry {
    pub(crate) key: String,
    pub(crate) value: String,
}

/// An inert plan: no directory, manifest, registry or profile is modified.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RegistrationPlan {
    pub(crate) manifest_path: PathBuf,
    pub(crate) manifest_json: String,
    pub(crate) registry: Option<RegistryEntry>,
    pub(crate) sidecar_path: PathBuf,
    pub(crate) sidecar_json: String,
}

/// Connector selection retained by explicit setup or a handoff supervisor.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(crate) struct InstalledHostConfig {
    pub(crate) protocol: u32,
    pub(crate) adapter: String,
    pub(crate) expected_extension_id: String,
    pub(crate) executable: PathBuf,
    pub(crate) private_state_directory: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) handoff: Option<super::host_handoff::BrowserFamily>,
}

impl InstalledHostConfig {
    pub(crate) fn matches_normalized(&self, other: &Self) -> bool {
        self.protocol == other.protocol
            && self.adapter == other.adapter
            && self.expected_extension_id == other.expected_extension_id
            && self.handoff == other.handoff
            && super::paths_match_ignoring_windows_verbatim(&self.executable, &other.executable)
            && super::paths_match_ignoring_windows_verbatim(
                &self.private_state_directory,
                &other.private_state_directory,
            )
    }
}

pub(crate) fn installed_sidecar_path(executable: &Path) -> Result<PathBuf, HostError> {
    absolute_unicode(executable)?;
    if executable.file_name().is_none() {
        return Err(HostError::InvalidPath);
    }
    Ok(executable.with_extension("browser-connector.json"))
}

pub(crate) fn installed_catalog_directory(executable: &Path) -> Result<PathBuf, HostError> {
    absolute_unicode(executable)?;
    if executable.file_name().is_none() {
        return Err(HostError::InvalidPath);
    }
    Ok(executable.with_extension("browser-connectors"))
}

pub(crate) fn installed_adapter_path(
    executable: &Path,
    adapter: &str,
) -> Result<PathBuf, HostError> {
    if !valid_host_name(adapter) {
        return Err(HostError::InvalidHostName);
    }
    Ok(installed_catalog_directory(executable)?.join(format!("{adapter}.json")))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ExistingRegistration {
    Create,
    Unchanged,
    Replace,
}

fn normalize_json_path_fields(value: &serde_json::Value, fields: &[&str]) -> serde_json::Value {
    let mut normalized = value.clone();
    if let Some(map) = normalized.as_object_mut() {
        for field in fields {
            if let Some(serde_json::Value::String(raw)) = map.get_mut(*field) {
                let stripped = super::strip_windows_verbatim_str(raw);
                if stripped.as_ref() != raw.as_str() {
                    *raw = stripped.into_owned();
                }
            }
        }
    }
    normalized
}

impl RegistrationPlan {
    pub(crate) fn inspect_existing_sidecar(
        &self,
        existing: Option<&[u8]>,
    ) -> Result<ExistingRegistration, HostError> {
        let Some(bytes) = existing else {
            return Ok(ExistingRegistration::Create);
        };
        let expected: serde_json::Value = serde_json::from_str(&self.sidecar_json)?;
        let current: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| HostError::RegistrationConflict)?;
        if current == expected {
            return Ok(ExistingRegistration::Unchanged);
        }
        if normalize_json_path_fields(&current, &["executable", "privateStateDirectory"])
            == normalize_json_path_fields(&expected, &["executable", "privateStateDirectory"])
        {
            return Ok(ExistingRegistration::Replace);
        }
        Err(HostError::RegistrationConflict)
    }
    /// A future installer must check before writing; changed entries refuse.
    pub(crate) fn inspect_existing_manifest(
        &self,
        existing: Option<&[u8]>,
    ) -> Result<ExistingRegistration, HostError> {
        let Some(bytes) = existing else {
            return Ok(ExistingRegistration::Create);
        };
        let expected: serde_json::Value = serde_json::from_str(&self.manifest_json)?;
        let current: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|_| HostError::RegistrationConflict)?;
        if current == expected {
            return Ok(ExistingRegistration::Unchanged);
        }
        if normalize_json_path_fields(&current, &["path"])
            == normalize_json_path_fields(&expected, &["path"])
        {
            return Ok(ExistingRegistration::Replace);
        }
        Err(HostError::RegistrationConflict)
    }

    #[cfg(any(windows, test))]
    pub(crate) fn inspect_existing_registry_value(
        &self,
        existing: Option<&str>,
    ) -> Result<ExistingRegistration, HostError> {
        match (&self.registry, existing) {
            (Some(entry), Some(value)) if entry.value == value => {
                Ok(ExistingRegistration::Unchanged)
            }
            (Some(entry), Some(value))
                if super::strip_windows_verbatim_str(value)
                    == super::strip_windows_verbatim_str(&entry.value) =>
            {
                Ok(ExistingRegistration::Replace)
            }
            (_, None) => Ok(ExistingRegistration::Create),
            _ => Err(HostError::RegistrationConflict),
        }
    }
}

fn absolute_unicode(path: &Path) -> Result<&str, HostError> {
    if !path.is_absolute() {
        return Err(HostError::InvalidPath);
    }
    path.to_str().ok_or(HostError::InvalidPath)
}

/// Generate a current-user Google Chrome registration plan for extension paths.
///
/// Call with the actual installation platform and its extension absolute paths.
/// Other Chromium-family browsers need independently reviewed registration
/// adapters. This function neither verifies executables nor installs anything.
pub(crate) fn registration_plan(
    adapter: &AdapterRegistration,
    platform: Platform,
    home: &Path,
    executable: &Path,
    windows_manifest_directory: Option<&Path>,
) -> Result<RegistrationPlan, HostError> {
    absolute_unicode(home)?;
    let executable_path = executable;
    let executable = absolute_unicode(executable)?;
    let directory = match platform {
        Platform::Linux => home.join(".config/google-chrome/NativeMessagingHosts"),
        Platform::Macos => {
            home.join("Library/Application Support/Google/Chrome/NativeMessagingHosts")
        }
        Platform::Windows => {
            let directory =
                windows_manifest_directory.ok_or(HostError::MissingWindowsManifestDirectory)?;
            absolute_unicode(directory)?;
            directory.to_path_buf()
        }
    };
    let manifest_path = directory.join(format!("{}.json", adapter.host_name));
    let manifest = ExtensionManifest {
        name: adapter.host_name.clone(),
        description: "Maka browser connector".to_owned(),
        path: super::strip_windows_verbatim_str(executable).into_owned(),
        kind: "stdio",
        allowed_origins: vec![adapter.extension.origin.clone()],
    };
    let registry = if platform == Platform::Windows {
        Some(RegistryEntry {
            key: format!(
                "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\{}",
                adapter.host_name
            ),
            value: super::strip_windows_verbatim_str(absolute_unicode(&manifest_path)?)
                .into_owned(),
        })
    } else {
        None
    };
    let private_state_directory = if platform == Platform::Windows {
        directory
    } else {
        home.join(".maka-browser")
    };
    let sidecar = InstalledHostConfig {
        handoff: None,
        protocol: 1,
        adapter: adapter.host_name.clone(),
        expected_extension_id: adapter.extension.id.clone(),
        executable: executable_path.to_owned(),
        private_state_directory,
    };
    Ok(RegistrationPlan {
        manifest_path,
        manifest_json: serde_json::to_string_pretty(&manifest)? + "\n",
        registry,
        sidecar_path: installed_adapter_path(executable_path, &adapter.host_name)?,
        sidecar_json: serde_json::to_string_pretty(&sidecar)? + "\n",
    })
}


#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct LinuxConfigEnv {
    pub(crate) chrome_config_home: Option<PathBuf>,
    pub(crate) xdg_config_home: Option<PathBuf>,
}

impl LinuxConfigEnv {
    #[cfg(target_os = "linux")]
    pub(crate) fn current() -> Self {
        let abs_env = |name: &str| {
            std::env::var_os(name)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .filter(|p| p.is_absolute())
        };
        Self {
            chrome_config_home: abs_env("CHROME_CONFIG_HOME"),
            xdg_config_home: abs_env("XDG_CONFIG_HOME"),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ChromiumBrowserTarget {
    pub(crate) profile_root: PathBuf,
    pub(crate) hosts_dir: PathBuf,
}

#[cfg(any(unix, test))]
pub(crate) fn chromium_native_messaging_dirs(
    platform: Platform,
    home: &Path,
    linux_env: &LinuxConfigEnv,
) -> Vec<ChromiumBrowserTarget> {
    match platform {
        Platform::Macos => [
            "Library/Application Support/Google/Chrome",
            "Library/Application Support/Google/Chrome Beta",
            "Library/Application Support/Google/Chrome Canary",
            "Library/Application Support/Chromium",
            "Library/Application Support/Microsoft Edge",
            "Library/Application Support/BraveSoftware/Brave-Browser",
            "Library/Application Support/Arc/User Data",
            "Library/Application Support/Vivaldi",
            "Library/Application Support/Dia/User Data",
        ]
        .iter()
        .map(|rel| {
            let profile_root = home.join(rel);
            let hosts_dir = profile_root.join("NativeMessagingHosts");
            ChromiumBrowserTarget {
                profile_root,
                hosts_dir,
            }
        })
        .collect(),
        Platform::Linux => {
            let xdg_base = linux_env
                .xdg_config_home
                .clone()
                .unwrap_or_else(|| home.join(".config"));
            let chrome_base = linux_env
                .chrome_config_home
                .clone()
                .unwrap_or_else(|| xdg_base.clone());
            [
                (&chrome_base, "google-chrome"),
                (&chrome_base, "google-chrome-beta"),
                (&chrome_base, "chromium"),
                (&xdg_base, "microsoft-edge"),
                (&xdg_base, "BraveSoftware/Brave-Browser"),
                (&xdg_base, "vivaldi"),
            ]
            .into_iter()
            .map(|(base, rel)| {
                let profile_root = base.join(rel);
                let hosts_dir = profile_root.join("NativeMessagingHosts");
                ChromiumBrowserTarget {
                    profile_root,
                    hosts_dir,
                }
            })
            .collect()
        }
        Platform::Windows => Vec::new(),
    }
}

#[cfg(any(windows, test))]
pub(crate) fn chromium_windows_registry_targets(host_name: &str) -> Vec<(String, String)> {
    const PREFIXES: &[&str] = &[
        r"Software\Google\Chrome",
        r"Software\Chromium",
        r"Software\Microsoft\Edge",
        r"Software\BraveSoftware\Brave-Browser",
        r"Software\Vivaldi",
    ];
    PREFIXES
        .iter()
        .map(|prefix| {
            (
                (*prefix).to_owned(),
                format!(r"HKCU\{prefix}\NativeMessagingHosts\{host_name}"),
            )
        })
        .collect()
}

pub(crate) fn parse_maka_manifest_dev_ids(bytes: &[u8]) -> Result<Vec<String>, HostError> {
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| HostError::RegistrationConflict)?;
    if value.get("name").and_then(serde_json::Value::as_str) != Some(MAKA_HOST_NAME)
        || value.get("type").and_then(serde_json::Value::as_str) != Some("stdio")
    {
        return Err(HostError::RegistrationConflict);
    }
    let mut dev_ids = Vec::new();
    if let Some(arr) = value
        .get("allowed_origins")
        .and_then(serde_json::Value::as_array)
    {
        for entry in arr {
            let Some(origin) = entry.as_str() else {
                return Err(HostError::RegistrationConflict);
            };
            if let Some(id) = origin
                .strip_prefix("chrome-extension://")
                .and_then(|rest| rest.strip_suffix('/'))
            {
                if ExtensionOrigin::from_id(id).is_ok()
                    && id != OFFICIAL_MAKA_EXTENSION_ID
                    && !dev_ids.iter().any(|existing| existing == id)
                {
                    dev_ids.push(id.to_owned());
                }
            }
        }
    }
    Ok(dev_ids)
}

pub(crate) fn parse_maka_manifest_path(bytes: &[u8]) -> Result<PathBuf, HostError> {
    parse_maka_manifest_dev_ids(bytes)?;
    let value: serde_json::Value =
        serde_json::from_slice(bytes).map_err(|_| HostError::RegistrationConflict)?;
    let path = value
        .get("path")
        .and_then(serde_json::Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or(HostError::RegistrationConflict)?;
    Ok(PathBuf::from(path))
}

pub(crate) fn merge_maka_manifest(
    existing: Option<&[u8]>,
    executable: &Path,
    extra_dev_ids: &[String],
) -> Result<Option<String>, HostError> {
    let executable = absolute_unicode(executable)?;
    let official_origin = ExtensionOrigin::from_id(OFFICIAL_MAKA_EXTENSION_ID)?.origin;
    let mut origins = vec![official_origin];

    let existing_value = if let Some(bytes) = existing {
        let dev_ids = parse_maka_manifest_dev_ids(bytes)?;
        for id in dev_ids {
            let origin = ExtensionOrigin::from_id(&id)?.origin;
            if !origins.iter().any(|o| o == &origin) {
                origins.push(origin);
            }
        }
        Some(serde_json::from_slice::<serde_json::Value>(bytes)?)
    } else {
        None
    };

    for id in extra_dev_ids {
        let origin = ExtensionOrigin::from_id(id)?.origin;
        if !origins.iter().any(|o| o == &origin) {
            origins.push(origin);
        }
    }

    let manifest = ExtensionManifest {
        name: MAKA_HOST_NAME.to_owned(),
        description: "Maka browser connector".to_owned(),
        path: super::strip_windows_verbatim_str(executable).into_owned(),
        kind: "stdio",
        allowed_origins: origins,
    };
    let desired_value = serde_json::to_value(&manifest)?;
    if existing_value.as_ref() == Some(&desired_value) {
        return Ok(None);
    }
    Ok(Some(serde_json::to_string_pretty(&manifest)? + "\n"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn maka() -> AdapterRegistration {
        AdapterRegistration::maka(
            ExtensionOrigin::from_id("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
        )
    }

    #[test]
    fn only_the_selected_exact_origin_dispatches_native_mode() {
        let adapter = maka();
        for argument in [
            "--help",
            "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/",
            "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "https://example.test/",
        ] {
            assert!(
                adapter
                    .invocation(&[argument.into()], Platform::Linux)
                    .unwrap()
                    .is_none(),
                "unexpected extension dispatch for {argument}"
            );
        }
        let invocation = adapter
            .invocation(
                &["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()],
                Platform::Linux,
            )
            .unwrap()
            .unwrap();
        assert_eq!(invocation.host_name, MAKA_HOST_NAME);
        assert!(invocation.parent_window.is_none());
        assert!(adapter
            .extension
            .validate_hello_id("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
            .is_err());
    }

    #[test]
    fn windows_parent_window_is_optional_decimal_metadata_only() {
        let origin: OsString = "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into();
        for (raw, expected) in [
            ("--parent-window=0", 0_i128),
            ("--parent-window=123456", 123_456_i128),
            ("--parent-window=-1", -1_i128),
            ("--parent-window=-9223372036854775808", i128::from(i64::MIN)),
            (
                "--parent-window=18446744073709551615",
                i128::from(u64::MAX),
            ),
        ] {
            assert_eq!(
                maka()
                    .invocation(&[origin.clone(), raw.into()], Platform::Windows)
                    .unwrap()
                    .unwrap()
                    .parent_window,
                Some(expected),
                "after origin: {raw}"
            );
            assert_eq!(
                maka()
                    .invocation(&[raw.into(), origin.clone()], Platform::Windows)
                    .unwrap()
                    .unwrap()
                    .parent_window,
                Some(expected),
                "before origin: {raw}"
            );
        }
        for extra in [
            "--parent-window=+1",
            "--parent-window=-",
            "--parent-window=--1",
            "--parent-window=",
            "--parent-window=18446744073709551616",
            "--parent-window=-9223372036854775809",
            "--silent-debugger-extension-api",
        ] {
            assert!(
                maka()
                    .invocation(&[origin.clone(), extra.into()], Platform::Windows)
                    .is_err(),
                "unexpected invocation after origin: {extra}"
            );
            assert!(
                maka()
                    .invocation(&[extra.into(), origin.clone()], Platform::Windows)
                    .is_err(),
                "unexpected invocation before origin: {extra}"
            );
        }
        assert!(maka()
            .invocation(
                &[
                    "--parent-window=1".into(),
                    origin.clone(),
                    "--parent-window=2".into()
                ],
                Platform::Windows
            )
            .is_err());
        assert!(maka()
            .invocation(&[origin.clone(), "--parent-window=0".into()], Platform::Linux)
            .is_err());
        assert!(maka()
            .invocation(&["--parent-window=0".into(), origin], Platform::Linux)
            .is_err());
    }

    #[test]
    fn maka_manifest_is_exact_and_changed_existing_registration_refuses() {
        let home = std::env::temp_dir().join("maka-source-only-home");
        let executable = home.join("bin/maka");
        let plan = registration_plan(&maka(), Platform::Linux, &home, &executable, None).unwrap();
        let json: serde_json::Value = serde_json::from_str(&plan.manifest_json).unwrap();
        assert_eq!(json["name"], MAKA_HOST_NAME);
        assert_eq!(json["type"], "stdio");
        assert_eq!(
            json["allowed_origins"],
            serde_json::json!(["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/"])
        );
        assert_eq!(json["path"], executable.to_str().unwrap());
        assert!(
            json.get("args").is_none(),
            "Chrome manifest has no executable argument field"
        );
        assert_eq!(
            plan.inspect_existing_manifest(Some(plan.manifest_json.as_bytes()))
                .unwrap(),
            ExistingRegistration::Unchanged
        );
        assert!(matches!(
            plan.inspect_existing_manifest(Some(b"{\"name\":\"other.host\"}")),
            Err(HostError::RegistrationConflict)
        ));
        assert!(matches!(
            plan.inspect_existing_manifest(Some(b"malformed")),
            Err(HostError::RegistrationConflict)
        ));
    }

    #[test]
    fn compatibility_requires_explicit_identity_and_preserves_foreign_entries() {
        let extension = ExtensionOrigin::from_id("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb").unwrap();
        for name in [
            "",
            ".invalid",
            "invalid.",
            "invalid..host",
            "Invalid.host",
            "invalid/host",
        ] {
            assert!(
                AdapterRegistration::selected_adapter(name, extension.clone()).is_err(),
                "invalid host {name}"
            );
        }
        let adapter = AdapterRegistration::selected_adapter("example.compat", extension).unwrap();
        let home = std::env::temp_dir().join("maka-source-only-home");
        let plan = registration_plan(
            &adapter,
            Platform::Windows,
            &home,
            &home.join("maka.exe"),
            Some(&home.join("own-manifest")),
        )
        .unwrap();
        let registry = plan.registry.as_ref().unwrap();
        assert_eq!(
            registry.key,
            "HKCU\\Software\\Google\\Chrome\\NativeMessagingHosts\\example.compat"
        );
        let sidecar: InstalledHostConfig = serde_json::from_str(&plan.sidecar_json).unwrap();
        assert_eq!(sidecar.adapter, "example.compat");
        assert_eq!(
            sidecar.expected_extension_id,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
        );
        assert_eq!(sidecar.executable, home.join("maka.exe"));
        assert!(matches!(
            plan.inspect_existing_registry_value(Some("other-installed-host.json")),
            Err(HostError::RegistrationConflict)
        ));
        assert_eq!(
            plan.inspect_existing_registry_value(Some(&registry.value))
                .unwrap(),
            ExistingRegistration::Unchanged
        );
    }

    #[test]
    fn relative_paths_never_produce_an_install_plan() {
        assert!(matches!(
            registration_plan(
                &maka(),
                Platform::Linux,
                Path::new("relative"),
                Path::new("maka"),
                None
            ),
            Err(HostError::InvalidPath)
        ));
        let home = std::env::temp_dir();
        assert!(matches!(
            registration_plan(
                &maka(),
                Platform::Windows,
                &home,
                &home.join("maka.exe"),
                None
            ),
            Err(HostError::MissingWindowsManifestDirectory)
        ));
    }

    #[test]
    fn merge_maka_manifest_updates_path_preserves_dev_origin_and_respects_linux_env() {
        let dir = tempfile::tempdir().unwrap();
        let exe1 = dir.path().join("downloads").join("maka");
        let exe2 = dir.path().join("applications").join("maka");
        let created = merge_maka_manifest(None, &exe1, &[]).unwrap().unwrap();
        let val: serde_json::Value = serde_json::from_str(&created).unwrap();
        assert_eq!(val["path"], exe1.to_str().unwrap());
        assert_eq!(
            val["allowed_origins"],
            serde_json::json!([format!("chrome-extension://{OFFICIAL_MAKA_EXTENSION_ID}/")])
        );
        assert!(merge_maka_manifest(Some(created.as_bytes()), &exe1, &[])
            .unwrap()
            .is_none());

        let dev = serde_json::json!({
            "name": MAKA_HOST_NAME,
            "description": "Maka browser connector",
            "path": exe1.to_str().unwrap(),
            "type": "stdio",
            "allowed_origins": ["chrome-extension://fnfmlnagfkpoeadlbbojdeidoapkdihk/"]
        })
        .to_string();
        let merged = merge_maka_manifest(Some(dev.as_bytes()), &exe2, &[])
            .unwrap()
            .unwrap();
        let merged_val: serde_json::Value = serde_json::from_str(&merged).unwrap();
        assert_eq!(merged_val["path"], exe2.to_str().unwrap());
        assert_eq!(
            merged_val["allowed_origins"],
            serde_json::json!([
                format!("chrome-extension://{OFFICIAL_MAKA_EXTENSION_ID}/"),
                "chrome-extension://fnfmlnagfkpoeadlbbojdeidoapkdihk/"
            ])
        );
        let foreign = br#"{"name":"other.host","type":"stdio","path":"/bin/true"}"#;
        assert!(merge_maka_manifest(Some(foreign), &exe2, &[]).is_err());

        let win_targets = chromium_windows_registry_targets(MAKA_HOST_NAME);
        assert!(win_targets.len() >= 5);

        let linux_env = LinuxConfigEnv {
            chrome_config_home: Some(dir.path().join("custom-chrome")),
            xdg_config_home: Some(dir.path().join("custom-xdg")),
        };
        let linux_targets = chromium_native_messaging_dirs(Platform::Linux, dir.path(), &linux_env);
        assert_eq!(
            linux_targets[0].profile_root,
            dir.path().join("custom-chrome").join("google-chrome")
        );
        assert_eq!(
            linux_targets[2].profile_root,
            dir.path().join("custom-chrome").join("chromium")
        );
        assert_eq!(
            linux_targets[3].profile_root,
            dir.path().join("custom-xdg").join("microsoft-edge")
        );
    }

    #[test]
    fn legacy_windows_verbatim_chatgpt_registrations_request_replace_while_real_conflicts_refuse() {
        let manifest_path = PathBuf::from(
            r"C:\Users\Alice\AppData\Local\MakaBrowserConnectors\com.openai.codexextension.json",
        );
        let expected_cfg = InstalledHostConfig {
            handoff: None,
            protocol: 1,
            adapter: "com.openai.codexextension".to_owned(),
            expected_extension_id: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_owned(),
            executable: PathBuf::from(r"C:\Users\Alice\maka.exe"),
            private_state_directory: PathBuf::from(
                r"C:\Users\Alice\AppData\Local\MakaBrowserConnectors",
            ),
        };
        let manifest_json = serde_json::to_string_pretty(&ExtensionManifest {
            name: "com.openai.codexextension".to_owned(),
            description: "Maka browser connector".to_owned(),
            path: r"C:\Users\Alice\maka.exe".to_owned(),
            kind: "stdio",
            allowed_origins: vec![
                "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".to_owned()
            ],
        })
        .unwrap();
        let sidecar_json = serde_json::to_string_pretty(&expected_cfg).unwrap();
        let plan = RegistrationPlan {
            manifest_path: manifest_path.clone(),
            manifest_json,
            registry: Some(RegistryEntry {
                key: r"HKCU\Software\Google\Chrome\NativeMessagingHosts\com.openai.codexextension"
                    .to_owned(),
                value: manifest_path.to_str().unwrap().to_owned(),
            }),
            sidecar_path: PathBuf::from(
                r"C:\Users\Alice\maka.browser-connectors\com.openai.codexextension.json",
            ),
            sidecar_json,
        };

        let mut legacy_manifest: serde_json::Value =
            serde_json::from_str(&plan.manifest_json).unwrap();
        legacy_manifest["path"] = serde_json::json!(r"\\?\C:\Users\Alice\maka.exe");
        assert_eq!(
            plan.inspect_existing_manifest(Some(&serde_json::to_vec(&legacy_manifest).unwrap()))
                .unwrap(),
            ExistingRegistration::Replace
        );

        let mut legacy_sidecar: serde_json::Value =
            serde_json::from_str(&plan.sidecar_json).unwrap();
        legacy_sidecar["executable"] = serde_json::json!(r"\\?\C:\Users\Alice\maka.exe");
        legacy_sidecar["privateStateDirectory"] = serde_json::json!(
            r"\\?\C:\Users\Alice\AppData\Local\MakaBrowserConnectors"
        );
        assert_eq!(
            plan.inspect_existing_sidecar(Some(&serde_json::to_vec(&legacy_sidecar).unwrap()))
                .unwrap(),
            ExistingRegistration::Replace
        );

        let legacy_cfg: InstalledHostConfig = serde_json::from_value(legacy_sidecar).unwrap();
        assert!(legacy_cfg.matches_normalized(&expected_cfg));

        let legacy_reg = format!(r"\\?\{}", plan.registry.as_ref().unwrap().value);
        assert_eq!(
            plan.inspect_existing_registry_value(Some(&legacy_reg))
                .unwrap(),
            ExistingRegistration::Replace
        );

        // Different executable path still refuses as conflict.
        legacy_manifest["path"] = serde_json::json!(r"\\?\C:\Other\maka.exe");
        assert!(matches!(
            plan.inspect_existing_manifest(Some(&serde_json::to_vec(&legacy_manifest).unwrap())),
            Err(HostError::RegistrationConflict)
        ));
    }
}
