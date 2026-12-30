// SPDX-License-Identifier: MIT

//! Explicit current-user registration; Maka is the default selection.
//!
//! This does not install an extension, change browser policies or approve sites.
//! An actual installed extension ID is a required setup parameter. Chatgpt
//! compatibility requires the explicit adapter option and actual extension ID.
//! Existing changed registrations refuse; only exactly matched maka entries remove.

use super::host_handoff::BrowserFamily;
use super::{
    extension_catalog,
    extension_host::{
        self, AdapterRegistration, ExistingRegistration, ExtensionOrigin, HostError,
        InstalledHostConfig, Platform, RegistrationPlan, MAKA_HOST_NAME,
        OFFICIAL_MAKA_EXTENSION_ID,
    },
    local_ipc::{self, CreatedInstallationFile, IpcError},
};
use serde_json::Value;
use std::{
    ffi::OsString,
    io,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[path = "extension_assets.rs"]
mod assets;

#[derive(Debug, thiserror::Error)]
pub(crate) enum InstallError {
    #[error(transparent)]
    Ipc(#[from] IpcError),
    #[error(transparent)]
    Host(#[from] HostError),
    #[error(transparent)]
    Catalog(#[from] extension_catalog::CatalogError),
    #[error(transparent)]
    Io(#[from] io::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
    #[error("connector setup refused: {0}")]
    Refused(String),
}

#[derive(Debug)]
pub(crate) struct InstallReport {
    pub(crate) created_entries: usize,
    pub(crate) unchanged_entries: usize,
}

fn current_plan(extension_id: &str) -> Result<RegistrationPlan, InstallError> {
    current_plan_for(AdapterRegistration::maka(ExtensionOrigin::from_id(
        extension_id,
    )?))
}

pub(super) fn current_plan_for(
    adapter: AdapterRegistration,
) -> Result<RegistrationPlan, InstallError> {
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    let home = current_home()?;
    let state = local_ipc::current_user_runtime_directory()?;
    #[cfg(target_os = "linux")]
    let platform = Platform::Linux;
    #[cfg(target_os = "macos")]
    let platform = Platform::Macos;
    #[cfg(target_os = "windows")]
    let platform = Platform::Windows;
    Ok(extension_host::registration_plan(
        &adapter,
        platform,
        &home,
        &executable,
        Some(&state),
    )?)
}

pub(super) fn current_home() -> Result<PathBuf, InstallError> {
    #[cfg(unix)]
    let home = std::env::var_os("HOME");
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE");
    let home = std::fs::canonicalize(PathBuf::from(home.ok_or_else(|| {
        InstallError::Refused("user home is unavailable".to_owned())
    })?))?;
    Ok(home)
}

fn existing(path: &Path) -> Result<Option<Vec<u8>>, InstallError> {
    match local_ipc::load_private_installation_config(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(IpcError::MissingInstallationFile) => Ok(None),
        Err(error) => Err(error.into()),
    }
}

/// Perform only a setup action selected explicitly by the caller.
pub(crate) fn install_current_user(extension_id: &str) -> Result<SyncReport, InstallError> {
    ExtensionOrigin::from_id(extension_id)?;
    let extra = if extension_id == OFFICIAL_MAKA_EXTENSION_ID {
        Vec::new()
    } else {
        vec![extension_id.to_owned()]
    };
    sync_maka_current_user(&extra, SyncMode::Strict)
}

fn chatgpt_registration(extension_id: &str) -> Result<AdapterRegistration, InstallError> {
    Ok(AdapterRegistration::selected_adapter(
        super::extension_process::CHATGPT_HOST_NAME,
        ExtensionOrigin::from_id(extension_id)?,
    )?)
}

fn install_chatgpt(extension_id: &str) -> Result<InstallReport, InstallError> {
    install_plan(current_plan_for(chatgpt_registration(extension_id)?)?)
}

fn on_demand_plan(
    mut plan: RegistrationPlan,
    browser: BrowserFamily,
) -> Result<RegistrationPlan, InstallError> {
    let mut config: InstalledHostConfig = serde_json::from_str(&plan.sidecar_json)?;
    config.handoff = Some(browser);
    plan.sidecar_json = serde_json::to_string_pretty(&config)? + "\n";
    Ok(plan)
}

fn install_plan(plan: RegistrationPlan) -> Result<InstallReport, InstallError> {
    ensure_no_alternate_registration(&plan)?;
    install_entries(plan)
}

fn install_entries(plan: RegistrationPlan) -> Result<InstallReport, InstallError> {
    let sidecar: InstalledHostConfig = serde_json::from_str(&plan.sidecar_json)?;
    let register = sidecar.handoff.is_none();
    let mutation = extension_catalog::Mutation::open(&sidecar.executable)?;
    local_ipc::ensure_private_state_directory(&sidecar.private_state_directory)?;
    mutation.load()?.validate_new_entry(&sidecar)?;
    local_ipc::ensure_installation_directory(
        plan.sidecar_path
            .parent()
            .ok_or_else(|| InstallError::Refused("installation entry lacks parent".to_owned()))?,
    )?;
    if register {
        local_ipc::ensure_installation_directory(
            plan.manifest_path
                .parent()
                .ok_or_else(|| InstallError::Refused("manifest lacks parent".to_owned()))?,
        )?;
    }
    let sidecar_existing = existing(&plan.sidecar_path)?;
    let manifest_existing = if register {
        existing(&plan.manifest_path)?
    } else {
        None
    };
    let manifest_action = if register {
        Some(plan.inspect_existing_manifest(manifest_existing.as_deref())?)
    } else {
        None
    };
    plan.inspect_existing_sidecar(sidecar_existing.as_deref())?;
    #[cfg(windows)]
    let registry_existing =
        if register {
            registry::read(plan.registry.as_ref().ok_or_else(|| {
                InstallError::Refused("Windows registry plan is absent".to_owned())
            })?)?
        } else {
            None
        };
    #[cfg(windows)]
    let registry_action = if register {
        Some(plan.inspect_existing_registry_value(registry_existing.as_deref())?)
    } else {
        None
    };
    // Selected legacy migration commits independently. If a later write fails,
    // roll back only this transaction's new or replaced files, preserving the migrated registration.
    let migrated = mutation.migrate_legacy_for(&sidecar.adapter)?;
    let sidecar_existing = existing(&plan.sidecar_path)?;
    let sidecar_action = plan.inspect_existing_sidecar(sidecar_existing.as_deref())?;
    let mut created: Vec<CreatedInstallationFile> = Vec::new();
    let mut replaced: Vec<(&Path, Vec<u8>)> = Vec::new();
    let mut unchanged = 0;
    let writes = (|| {
        let mut entries = vec![(
            sidecar_action,
            plan.sidecar_path.as_path(),
            plan.sidecar_json.as_bytes(),
            sidecar_existing.as_deref(),
        )];
        if let Some(action) = manifest_action {
            entries.push((
                action,
                plan.manifest_path.as_path(),
                plan.manifest_json.as_bytes(),
                manifest_existing.as_deref(),
            ));
        }
        for (action, path, bytes, previous) in entries {
            match action {
                ExistingRegistration::Create => {
                    created.push(local_ipc::create_installation_file(path, bytes)?)
                }
                ExistingRegistration::Replace => {
                    local_ipc::replace_installation_file(path, bytes)?;
                    if let Some(previous) = previous {
                        replaced.push((path, previous.to_vec()));
                    }
                }
                ExistingRegistration::Unchanged => {
                    if !migrated || path != plan.sidecar_path.as_path() {
                        unchanged += 1;
                    }
                }
            }
        }
        #[cfg(windows)]
        match registry_action {
            Some(ExistingRegistration::Create) => {
                registry::create_exact(plan.registry.as_ref().expect("Windows plan checked above"))?
            }
            Some(ExistingRegistration::Replace) => registry::replace_exact(
                plan.registry.as_ref().expect("Windows plan checked above"),
                registry_existing
                    .as_deref()
                    .expect("Replace requires existing registry value"),
            )?,
            Some(ExistingRegistration::Unchanged) => unchanged += 1,
            None => {}
        }
        Ok::<(), InstallError>(())
    })();
    if let Err(error) = writes {
        let mut cleanup = Vec::new();
        for (path, previous) in replaced.into_iter().rev() {
            if let Err(err) = local_ipc::replace_installation_file(path, &previous) {
                cleanup.push(err.to_string());
            }
        }
        for file in created.into_iter().rev() {
            if let Err(error) = file.rollback() {
                cleanup.push(error.to_string());
            }
        }
        return if cleanup.is_empty() {
            Err(error)
        } else {
            Err(InstallError::Refused(format!(
                "{error}; own-entry rollback unconfirmed: {}",
                cleanup.join("; ")
            )))
        };
    }
    let count = created.len() + replaced.len() + usize::from(migrated);
    #[cfg(windows)]
    let count = count
        + usize::from(matches!(
            registry_action,
            Some(ExistingRegistration::Create | ExistingRegistration::Replace)
        ));
    Ok(InstallReport {
        created_entries: count,
        unchanged_entries: unchanged,
    })
}

#[derive(Debug)]
struct AlternateRegistration {
    location: String,
    present: bool,
}

fn refuse_alternate_presence(slots: &[AlternateRegistration]) -> Result<(), InstallError> {
    if let Some(slot) = slots.iter().find(|slot| slot.present) {
        return Err(InstallError::Refused(format!(
            "existing alternate extension-host registration at {}; refusing to shadow or bypass it",
            slot.location
        )));
    }
    Ok(())
}

#[cfg(any(unix, test))]
fn system_manifest(platform: Platform, namespace: &str) -> Option<PathBuf> {
    match platform {
        Platform::Linux => Some(
            PathBuf::from("/etc/opt/chrome/native-messaging-hosts")
                .join(format!("{namespace}.json")),
        ),
        Platform::Macos => Some(
            PathBuf::from("/Library/Google/Chrome/NativeMessagingHosts")
                .join(format!("{namespace}.json")),
        ),
        Platform::Windows => None,
    }
}

/// Google Chrome's exact selected namespace only; no profile or extension scan.
/// Alternate slots are presence-only refusals, including unreadable/reparse
/// entries. Setup never parses a root-owned system manifest as a private file.
fn ensure_no_alternate_registration(plan: &RegistrationPlan) -> Result<(), InstallError> {
    #[cfg(unix)]
    {
        let manifest: Value = serde_json::from_str(&plan.manifest_json)?;
        let namespace = manifest["name"]
            .as_str()
            .ok_or_else(|| InstallError::Refused("planned manifest lacks namespace".to_owned()))?;
        #[cfg(target_os = "linux")]
        let platform = Platform::Linux;
        #[cfg(target_os = "macos")]
        let platform = Platform::Macos;
        let path =
            system_manifest(platform, namespace).expect("supported POSIX Chrome has a system slot");
        let present = match std::fs::symlink_metadata(&path) {
            Ok(_) => true,
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => return Err(error.into()),
        };
        refuse_alternate_presence(&[AlternateRegistration {
            location: path.display().to_string(),
            present,
        }])?;
    }
    #[cfg(windows)]
    registry::refuse_alternate_slots(
        plan.registry
            .as_ref()
            .ok_or_else(|| InstallError::Refused("Windows registry plan is absent".to_owned()))?,
    )?;
    Ok(())
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct SyncReport {
    pub(crate) updated_entries: usize,
    pub(crate) unchanged_entries: usize,
}

fn read_existing_manifest(path: &Path) -> Result<Option<Vec<u8>>, InstallError> {
    use std::io::Read;
    let meta = match std::fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(InstallError::Refused(
            "refusing to read non-regular manifest entry".to_owned(),
        ));
    }
    if meta.len() > 64 * 1024 {
        return Err(InstallError::Refused(
            "manifest exceeds 64 KiB budget".to_owned(),
        ));
    }
    let mut file = std::fs::File::open(path)?;
    let mut buf = Vec::new();
    file.by_ref().take(64 * 1024 + 1).read_to_end(&mut buf)?;
    if buf.len() > 64 * 1024 {
        return Err(InstallError::Refused(
            "manifest exceeds 64 KiB budget".to_owned(),
        ));
    }
    Ok(Some(buf))
}

#[cfg(any(unix, test))]
fn write_manifest_atomic(path: &Path, bytes: &[u8]) -> Result<(), InstallError> {
    let parent = path
        .parent()
        .ok_or_else(|| InstallError::Refused("manifest path has no parent".to_owned()))?;
    if !parent.exists() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::symlink_metadata(parent)?.file_type().is_symlink() {
        return Err(InstallError::Refused(
            "refusing to write manifest inside symlinked directory".to_owned(),
        ));
    }
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.file_type().is_file() {
            return Err(InstallError::Refused(
                "refusing to overwrite non-regular manifest entry".to_owned(),
            ));
        }
    }
    let tmp = parent.join(format!(".{}.{}.tmp", MAKA_HOST_NAME, std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        use std::io::Write;
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
    }
    if let Err(err) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(err.into());
    }
    Ok(())
}

const MAKA_DEV_EXTENSIONS_FILE: &str = "maka-dev-extensions.json";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SyncMode {
    BestEffort,
    Strict,
}

fn maka_dev_ids_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join(MAKA_DEV_EXTENSIONS_FILE)
}

pub(crate) fn load_registered_dev_ids(runtime_dir: &Path) -> Result<Vec<String>, InstallError> {
    let path = maka_dev_ids_path(runtime_dir);
    let bytes = match local_ipc::load_private_installation_config(&path) {
        Ok(bytes) => bytes,
        Err(IpcError::MissingInstallationFile) => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let raw: Vec<String> = serde_json::from_slice(&bytes)?;
    let mut ids = Vec::new();
    for id in raw {
        ExtensionOrigin::from_id(&id)?;
        if id != OFFICIAL_MAKA_EXTENSION_ID && !ids.iter().any(|existing| existing == &id) {
            ids.push(id);
        }
    }
    Ok(ids)
}

fn save_registered_dev_ids(runtime_dir: &Path, ids: &[String]) -> Result<(), InstallError> {
    let path = maka_dev_ids_path(runtime_dir);
    if ids.is_empty() {
        return Ok(());
    }
    let body = serde_json::to_string_pretty(ids)? + "\n";
    local_ipc::replace_private_installation_file(&path, body.as_bytes())?;
    Ok(())
}

fn merge_dev_id_lists(base: &[String], extra: &[String]) -> Result<Vec<String>, InstallError> {
    let mut merged = Vec::new();
    for id in base.iter().chain(extra.iter()) {
        ExtensionOrigin::from_id(id)?;
        if id != OFFICIAL_MAKA_EXTENSION_ID && !merged.iter().any(|existing| existing == id) {
            merged.push(id.clone());
        }
    }
    Ok(merged)
}

fn remove_legacy_maka_sidecar_if_present(executable: &Path) -> Result<bool, InstallError> {
    let mut removed = false;
    for candidate in [
        extension_host::installed_adapter_path(executable, MAKA_HOST_NAME),
        extension_host::installed_sidecar_path(executable),
    ] {
        let Ok(path) = candidate else {
            continue;
        };
        let bytes = match local_ipc::load_private_installation_config(&path) {
            Ok(bytes) => bytes,
            Err(IpcError::MissingInstallationFile) => continue,
            Err(IpcError::Io(err)) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let value: Value = serde_json::from_slice(&bytes)?;
        if value.get("adapter").and_then(Value::as_str) == Some(MAKA_HOST_NAME) {
            local_ipc::remove_exact_installation_file(&path, &value)?;
            removed = true;
        }
    }
    Ok(removed)
}

fn manifest_matches_executable(recorded: &Path, expected_executable: &Path) -> bool {
    if recorded == expected_executable {
        return true;
    }
    if let (Some(a), Some(b)) = (recorded.to_str(), expected_executable.to_str()) {
        if super::strip_windows_verbatim_str(a) == super::strip_windows_verbatim_str(b) {
            return true;
        }
    }
    match (
        super::canonical_host_path(recorded),
        super::canonical_host_path(expected_executable),
    ) {
        (Ok(a), Ok(b)) => a == b,
        (Ok(a), Err(_)) => a == expected_executable,
        (Err(_), Ok(b)) => recorded == b,
        (Err(_), Err(_)) => false,
    }
}

#[cfg(any(windows, test))]
fn registry_value_matches_manifest(existing: &str, expected_manifest: &str) -> bool {
    super::strip_windows_verbatim_str(existing)
        == super::strip_windows_verbatim_str(expected_manifest)
}

#[cfg(any(unix, test))]
fn sync_maka_unix_home(
    platform: Platform,
    home: &Path,
    linux_env: &extension_host::LinuxConfigEnv,
    runtime_dir: &Path,
    executable: &Path,
    extra_dev_ids: &[String],
    mode: SyncMode,
) -> Result<SyncReport, InstallError> {
    local_ipc::ensure_private_state_directory(runtime_dir)?;
    let _lock = local_ipc::lock_installation_directory(runtime_dir)?;

    let stored_ids = load_registered_dev_ids(runtime_dir)?;
    let mut all_dev_ids = merge_dev_id_lists(&stored_ids, extra_dev_ids)?;

    let targets = extension_host::chromium_native_messaging_dirs(platform, home, linux_env);
    let installed_targets: Vec<_> = targets
        .into_iter()
        .filter(|target| target.profile_root.is_dir() || target.hosts_dir.is_dir())
        .collect();

    if installed_targets.is_empty() {
        return match mode {
            SyncMode::BestEffort => Ok(SyncReport::default()),
            SyncMode::Strict => Err(InstallError::Refused(
                "no supported Chromium browser profile found for the current user".to_owned(),
            )),
        };
    }

    let mut target_states: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    let mut errors: Vec<String> = Vec::new();

    for target in installed_targets {
        let manifest_path = target.hosts_dir.join(format!("{MAKA_HOST_NAME}.json"));
        let current = if !target.hosts_dir.exists() {
            None
        } else {
            match read_existing_manifest(&manifest_path) {
                Ok(bytes) => bytes,
                Err(err) => {
                    errors.push(format!("{}: {err}", manifest_path.display()));
                    continue;
                }
            }
        };
        if let Some(bytes) = current.as_deref() {
            match extension_host::parse_maka_manifest_dev_ids(bytes) {
                Ok(existing_dev_ids) => {
                    all_dev_ids = merge_dev_id_lists(&all_dev_ids, &existing_dev_ids)?;
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", manifest_path.display()));
                    continue;
                }
            }
        }
        target_states.push((manifest_path, current));
    }

    let mut report = SyncReport::default();
    for (manifest_path, current) in target_states {
        match extension_host::merge_maka_manifest(current.as_deref(), executable, &all_dev_ids) {
            Ok(None) => report.unchanged_entries += 1,
            Ok(Some(json)) => match write_manifest_atomic(&manifest_path, json.as_bytes()) {
                Ok(()) => report.updated_entries += 1,
                Err(err) => errors.push(format!("{}: {err}", manifest_path.display())),
            },
            Err(err) => errors.push(format!("{}: {err}", manifest_path.display())),
        }
    }

    if (report.updated_entries > 0 || report.unchanged_entries > 0) && all_dev_ids != stored_ids {
        save_registered_dev_ids(runtime_dir, &all_dev_ids)?;
    }

    if !errors.is_empty() {
        if mode == SyncMode::Strict || (report.updated_entries == 0 && report.unchanged_entries == 0)
        {
            return Err(InstallError::Refused(errors.join("; ")));
        }
    }
    Ok(report)
}

#[cfg(any(unix, test))]
fn uninstall_maka_unix_home(
    platform: Platform,
    home: &Path,
    linux_env: &extension_host::LinuxConfigEnv,
    runtime_dir: &Path,
    executable: &Path,
) -> Result<(), InstallError> {
    let _lock = if runtime_dir.exists() {
        Some(local_ipc::lock_installation_directory(runtime_dir)?)
    } else {
        None
    };

    let targets = extension_host::chromium_native_messaging_dirs(platform, home, linux_env);
    let mut to_remove = Vec::new();
    for target in targets {
        let manifest_path = target.hosts_dir.join(format!("{MAKA_HOST_NAME}.json"));
        if let Some(bytes) = read_existing_manifest(&manifest_path)? {
            let recorded_path = extension_host::parse_maka_manifest_path(&bytes)?;
            if !manifest_matches_executable(&recorded_path, executable) {
                return Err(InstallError::Refused(
                    "refusing to remove a changed manifest registration".to_owned(),
                ));
            }
            to_remove.push(manifest_path);
        }
    }
    let mut removed_any = false;
    for manifest_path in to_remove {
        std::fs::remove_file(&manifest_path)?;
        removed_any = true;
    }

    let dev_ids_path = maka_dev_ids_path(runtime_dir);
    if dev_ids_path.exists() {
        let bytes = local_ipc::load_private_installation_config(&dev_ids_path)?;
        let value: Value = serde_json::from_slice(&bytes)?;
        local_ipc::remove_exact_installation_file(&dev_ids_path, &value)?;
        removed_any = true;
    }

    if remove_legacy_maka_sidecar_if_present(executable)? {
        removed_any = true;
    }

    if !removed_any {
        return Err(InstallError::Refused(
            "Maka browser connector is not registered".to_owned(),
        ));
    }
    Ok(())
}

fn sync_maka_current_user(
    extra_dev_ids: &[String],
    mode: SyncMode,
) -> Result<SyncReport, InstallError> {
    let executable = super::canonical_host_path(&std::env::current_exe()?)?;
    let runtime_dir = local_ipc::current_user_runtime_directory()?;
    #[cfg(target_os = "macos")]
    {
        let home = current_home()?;
        sync_maka_unix_home(
            Platform::Macos,
            &home,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &executable,
            extra_dev_ids,
            mode,
        )
    }
    #[cfg(target_os = "linux")]
    {
        let home = current_home()?;
        let linux_env = extension_host::LinuxConfigEnv::current();
        sync_maka_unix_home(
            Platform::Linux,
            &home,
            &linux_env,
            &runtime_dir,
            &executable,
            extra_dev_ids,
            mode,
        )
    }
    #[cfg(windows)]
    {
        local_ipc::ensure_private_state_directory(&runtime_dir)?;
        let _lock = local_ipc::lock_installation_directory(&runtime_dir)?;

        let installed_prefixes: Vec<_> =
            extension_host::chromium_windows_registry_targets(MAKA_HOST_NAME)
                .into_iter()
                .filter(|(prefix, _)| registry::prefix_exists(prefix))
                .collect();
        if installed_prefixes.is_empty() {
            return match mode {
                SyncMode::BestEffort => Ok(SyncReport::default()),
                SyncMode::Strict => Err(InstallError::Refused(
                    "no supported Chromium browser registration found for the current user"
                        .to_owned(),
                )),
            };
        }

        let stored_ids = load_registered_dev_ids(&runtime_dir)?;
        let mut all_dev_ids = merge_dev_id_lists(&stored_ids, extra_dev_ids)?;
        let manifest_path = runtime_dir.join(format!("{MAKA_HOST_NAME}.json"));
        let current = read_existing_manifest(&manifest_path)?;
        if let Some(bytes) = current.as_deref() {
            let existing_dev_ids = extension_host::parse_maka_manifest_dev_ids(bytes)?;
            all_dev_ids = merge_dev_id_lists(&all_dev_ids, &existing_dev_ids)?;
        }
        let mut report = SyncReport::default();
        let manifest_written =
            match extension_host::merge_maka_manifest(current.as_deref(), &executable, &all_dev_ids)?
            {
                None => {
                    report.unchanged_entries += 1;
                    false
                }
                Some(json) => {
                    local_ipc::replace_private_installation_file(&manifest_path, json.as_bytes())?;
                    report.updated_entries += 1;
                    true
                }
            };
        let manifest_display_path = super::strip_windows_verbatim_path(&manifest_path);
        let manifest_str = manifest_display_path
            .to_str()
            .ok_or_else(|| InstallError::Refused("manifest path is not Unicode".to_owned()))?
            .to_owned();
        let mut errors = Vec::new();
        let mut reg_succeeded = 0usize;
        for (_, key) in installed_prefixes {
            let entry = extension_host::RegistryEntry {
                key: key.clone(),
                value: manifest_str.clone(),
            };
            match registry::upsert_exact(&entry) {
                Ok(true) => {
                    report.updated_entries += 1;
                    reg_succeeded += 1;
                }
                Ok(false) => {
                    report.unchanged_entries += 1;
                    reg_succeeded += 1;
                }
                Err(err) => errors.push(format!("{key}: {err}")),
            }
        }
        if reg_succeeded == 0 {
            if manifest_written {
                match current.as_deref() {
                    Some(previous) => {
                        let _ =
                            local_ipc::replace_private_installation_file(&manifest_path, previous);
                    }
                    None => {
                        let _ = std::fs::remove_file(&manifest_path);
                    }
                }
            }
            return Err(InstallError::Refused(errors.join("; ")));
        }
        if all_dev_ids != stored_ids {
            save_registered_dev_ids(&runtime_dir, &all_dev_ids)?;
        }
        if !errors.is_empty() && mode == SyncMode::Strict {
            return Err(InstallError::Refused(errors.join("; ")));
        }
        Ok(report)
    }
}

pub(crate) fn sync_official_current_user() -> Result<SyncReport, InstallError> {
    sync_maka_current_user(&[], SyncMode::BestEffort)
}

pub(crate) fn uninstall_current_user() -> Result<(), InstallError> {
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    let runtime_dir = local_ipc::current_user_runtime_directory()?;
    #[cfg(target_os = "macos")]
    {
        let home = current_home()?;
        uninstall_maka_unix_home(
            Platform::Macos,
            &home,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &executable,
        )
    }
    #[cfg(target_os = "linux")]
    {
        let home = current_home()?;
        let linux_env = extension_host::LinuxConfigEnv::current();
        uninstall_maka_unix_home(
            Platform::Linux,
            &home,
            &linux_env,
            &runtime_dir,
            &executable,
        )
    }
    #[cfg(windows)]
    {
        let _lock = if runtime_dir.exists() {
            Some(local_ipc::lock_installation_directory(&runtime_dir)?)
        } else {
            None
        };
        let manifest_path = runtime_dir.join(format!("{MAKA_HOST_NAME}.json"));
        let manifest_display_path = super::strip_windows_verbatim_path(&manifest_path);
        let manifest_str = manifest_display_path
            .to_str()
            .ok_or_else(|| InstallError::Refused("manifest path is not Unicode".to_owned()))?
            .to_owned();
        // Phase 1: verify manifest ownership and all registry keys before mutating anything.
        let remove_manifest = if let Some(bytes) = read_existing_manifest(&manifest_path)? {
            let recorded_path = extension_host::parse_maka_manifest_path(&bytes)?;
            if !manifest_matches_executable(&recorded_path, &executable) {
                return Err(InstallError::Refused(
                    "refusing to remove a changed manifest registration".to_owned(),
                ));
            }
            true
        } else {
            false
        };
        let mut keys_to_remove = Vec::new();
        for (_, key) in extension_host::chromium_windows_registry_targets(MAKA_HOST_NAME) {
            let probe = extension_host::RegistryEntry {
                key: key.clone(),
                value: manifest_str.clone(),
            };
            if let Some(existing) = registry::read(&probe)? {
                if !registry_value_matches_manifest(&existing, &manifest_str) {
                    return Err(InstallError::Refused(
                        "refusing to remove a changed registry registration".to_owned(),
                    ));
                }
                keys_to_remove.push(extension_host::RegistryEntry {
                    key,
                    value: existing,
                });
            }
        }
        // Phase 2: remove validated registry keys and manifest.
        let mut removed_any = false;
        for entry in keys_to_remove {
            registry::remove_exact(&entry)?;
            removed_any = true;
        }
        if remove_manifest {
            std::fs::remove_file(&manifest_path)?;
            removed_any = true;
        }
        let dev_ids_path = maka_dev_ids_path(&runtime_dir);
        if dev_ids_path.exists() {
            let bytes = local_ipc::load_private_installation_config(&dev_ids_path)?;
            let value: Value = serde_json::from_slice(&bytes)?;
            local_ipc::remove_exact_installation_file(&dev_ids_path, &value)?;
            removed_any = true;
        }
        if remove_legacy_maka_sidecar_if_present(&executable)? {
            removed_any = true;
        }
        if !removed_any {
            return Err(InstallError::Refused(
                "Maka browser connector is not registered".to_owned(),
            ));
        }
        Ok(())
    }
}

fn uninstall_selected_current_user(expected_adapter: &str) -> Result<(), InstallError> {
    let executable = std::fs::canonicalize(std::env::current_exe()?)?;
    let mutation = extension_catalog::Mutation::open(&executable)?;
    let catalog = mutation.load()?;
    let entry = catalog.entry(expected_adapter)?;
    let installed = &entry.config;
    let bytes = local_ipc::load_private_installation_config(&entry.path)?;
    let plan = if expected_adapter == MAKA_HOST_NAME {
        current_plan(&installed.expected_extension_id)?
    } else if expected_adapter == super::extension_process::CHATGPT_HOST_NAME {
        current_plan_for(chatgpt_registration(&installed.expected_extension_id)?)?
    } else {
        return Err(InstallError::Refused(
            "unsupported selected adapter".to_owned(),
        ));
    };
    uninstall_entries(&mutation, &plan, installed, &bytes)
}

fn selected_installation(
    executable: &Path,
    expected_adapter: &str,
) -> Result<(InstalledHostConfig, Vec<u8>), InstallError> {
    let expected_executable = std::fs::canonicalize(executable)?;
    let sidecar_path =
        extension_host::installed_adapter_path(&expected_executable, expected_adapter)?;
    let bytes = local_ipc::load_private_installation_config(&sidecar_path)?;
    let installed: InstalledHostConfig = serde_json::from_slice(&bytes)?;
    if installed.protocol != 1
        || installed.adapter != expected_adapter
        || std::fs::canonicalize(&installed.executable)? != expected_executable
    {
        return Err(InstallError::Refused(
            "sidecar is not the exact explicitly selected executable registration".to_owned(),
        ));
    }
    Ok((installed, bytes))
}

fn uninstall_entries(
    mutation: &extension_catalog::Mutation,
    plan: &RegistrationPlan,
    installed: &InstalledHostConfig,
    bytes: &[u8],
) -> Result<(), InstallError> {
    if installed.handoff.is_some() {
        super::host_handoff::ConfiguredHandoff::for_executable(&installed.executable)
            .map_err(|error| InstallError::Refused(error.to_string()))?
            .ok_or_else(|| InstallError::Refused("on-demand configuration disappeared".into()))?
            .restore()
            .map_err(|error| InstallError::Refused(error.to_string()))?;
        mutation.migrate_legacy_for(&installed.adapter)?;
        let path =
            extension_host::installed_adapter_path(&installed.executable, &installed.adapter)?;
        local_ipc::remove_exact_installation_file(&path, &serde_json::from_slice::<Value>(bytes)?)?;
        return Ok(());
    }
    plan.inspect_existing_sidecar(Some(bytes))?;
    let manifest = existing(&plan.manifest_path)?;
    plan.inspect_existing_manifest(manifest.as_deref())?;
    #[cfg(windows)]
    let registry_to_remove = {
        let entry = plan
            .registry
            .as_ref()
            .ok_or_else(|| InstallError::Refused("Windows registry plan is absent".to_owned()))?;
        let value = registry::read(entry)?;
        plan.inspect_existing_registry_value(value.as_deref())?;
        value.map(|actual| extension_host::RegistryEntry {
            key: entry.key.clone(),
            value: actual,
        })
    };
    // Refuse changed browser registrations before selected legacy migration
    // removes its source. The guard also spans the resulting exact-slot removal.
    mutation.migrate_legacy_for(&installed.adapter)?;
    let (_, selected_bytes) = selected_installation(&installed.executable, &installed.adapter)?;
    plan.inspect_existing_sidecar(Some(&selected_bytes))?;
    #[cfg(windows)]
    if let Some(entry) = registry_to_remove.as_ref() {
        registry::remove_exact(entry)?;
    }
    if let Some(manifest_bytes) = manifest.as_deref() {
        local_ipc::remove_exact_installation_file(
            &plan.manifest_path,
            &serde_json::from_slice::<Value>(manifest_bytes)?,
        )?;
    }
    local_ipc::remove_exact_installation_file(
        &plan.sidecar_path,
        &serde_json::from_slice::<Value>(&selected_bytes)?,
    )?;
    Ok(())
}

fn is_symlink_or_reparse(meta: &std::fs::Metadata) -> bool {
    if meta.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x400;
        if meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
            return true;
        }
    }
    false
}

fn export_extension(destination: &Path) -> Result<InstallReport, InstallError> {
    if !destination.is_absolute() {
        return Err(InstallError::Refused(
            "extension export directory must be absolute".to_owned(),
        ));
    }
    match std::fs::symlink_metadata(destination) {
        Ok(meta) => {
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(InstallError::Refused(
                    "extension export directory is not a regular directory".to_owned(),
                ));
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            std::fs::create_dir_all(destination)?;
            let meta = std::fs::symlink_metadata(destination)?;
            if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                return Err(InstallError::Refused(
                    "extension export directory is not a regular directory".to_owned(),
                ));
            }
        }
        Err(error) => return Err(error.into()),
    }
    for entry in std::fs::read_dir(destination)? {
        let name = entry?.file_name();
        if !assets::EXTENSION_ASSETS
            .iter()
            .any(|(expected, _)| Some(*expected) == name.to_str())
        {
            return Err(InstallError::Refused(
                "extension export directory contains an unrelated entry".to_owned(),
            ));
        }
    }
    let mut missing = Vec::new();
    let mut unchanged = 0;
    for (name, body) in assets::EXTENSION_ASSETS {
        let path = destination.join(name);
        match std::fs::symlink_metadata(&path) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push((path, *body));
            }
            Err(error) => return Err(error.into()),
            Ok(meta) => {
                if is_symlink_or_reparse(&meta) || !meta.file_type().is_file() {
                    return Err(InstallError::Refused(
                        "refusing to overwrite non-regular extension source".to_owned(),
                    ));
                }
                let bytes = std::fs::read(&path)?;
                if bytes.as_slice() == *body {
                    unchanged += 1;
                } else {
                    return Err(InstallError::Refused(
                        "refusing to overwrite changed extension source".to_owned(),
                    ));
                }
            }
        }
    }
    let mut created: Vec<local_ipc::CreatedExportFile> = Vec::new();
    for (path, body) in missing {
        match local_ipc::create_export_file(&path, body) {
            Ok(file) => created.push(file),
            Err(error) => {
                let mut cleanup = Vec::new();
                for file in created.into_iter().rev() {
                    if let Err(err) = file.rollback() {
                        cleanup.push(err.to_string());
                    }
                }
                return if cleanup.is_empty() {
                    Err(error.into())
                } else {
                    Err(InstallError::Refused(format!(
                        "{error}; own export rollback unconfirmed: {}",
                        cleanup.join("; ")
                    )))
                };
            }
        }
    }
    Ok(InstallReport {
        created_entries: created.len(),
        unchanged_entries: unchanged,
    })
}

enum SetupCommand {
    InstallOfficial,
    Install(String),
    InstallChatgpt {
        extension_id: String,
    },
    InstallChatgptOnDemand {
        extension_id: String,
        browser: BrowserFamily,
    },
    Uninstall,
    UninstallChatgpt,
    Export(PathBuf),
    Restore,
}
fn setup_command(arguments: &[OsString]) -> Option<Result<SetupCommand, InstallError>> {
    if arguments.first().and_then(|arg| arg.to_str()) != Some("browser") {
        return None;
    }
    match arguments.get(1).and_then(|arg| arg.to_str()) {
        Some("restore") => Some(match arguments {
            [_, _] => Ok(SetupCommand::Restore),
            _ => Err(InstallError::Refused("use browser restore".into())),
        }),
        Some("install") => Some(match arguments {
            [_, _] => Ok(SetupCommand::InstallOfficial),
            [_, _, provider_flag, provider] if provider_flag == "--provider" => {
                if provider == "maka" {
                    Ok(SetupCommand::InstallOfficial)
                } else if provider == "chatgpt" {
                    Err(InstallError::Refused("chatgpt provider requires --extension-id <actual-extension-id>".to_owned()))
                } else {
                    Err(InstallError::Refused("browser provider must be maka or chatgpt".to_owned()))
                }
            }
            [_, _, provider_flag, provider, id_flag, id, mode]
                if provider_flag == "--provider" && provider == "chatgpt"
                    && id_flag == "--extension-id" && mode == "--on-demand" => {
                id.to_str().ok_or_else(|| InstallError::Refused("extension ID is not Unicode".into()))
                    .and_then(|id| { chatgpt_registration(id)?; Ok(SetupCommand::InstallChatgptOnDemand { extension_id: id.into(), browser: BrowserFamily::Chrome }) })
            }
            [_, _, provider_flag, provider, id_flag, id, mode, browser_flag, browser]
                if provider_flag == "--provider" && provider == "chatgpt"
                    && id_flag == "--extension-id" && mode == "--on-demand" && browser_flag == "--browser" => {
                let parsed = match browser.to_str() {
                    Some("chrome") => Ok(BrowserFamily::Chrome),
                    Some("chromium") => Ok(BrowserFamily::Chromium),
                    _ => Err(InstallError::Refused("browser must be chrome or chromium".into())),
                };
                parsed.and_then(|browser| {
                    let id = id.to_str().ok_or_else(|| InstallError::Refused("extension ID is not Unicode".into()))?;
                    chatgpt_registration(id)?;
                    Ok(SetupCommand::InstallChatgptOnDemand { extension_id: id.into(), browser })
                })
            }
            [_, _, flag, id] if flag == "--extension-id" => id
                .to_str()
                .ok_or_else(|| InstallError::Refused("extension ID is not Unicode".to_owned()))
                .and_then(|id| {
                    ExtensionOrigin::from_id(id)?;
                    Ok(SetupCommand::Install(id.to_owned()))
                }),
            [_, _, provider_flag, provider, id_flag, id]
                if provider_flag == "--provider" && id_flag == "--extension-id" =>
            {
                id.to_str()
                    .ok_or_else(|| InstallError::Refused("extension ID is not Unicode".to_owned()))
                    .and_then(|id| {
                        if provider == "maka" {
                            ExtensionOrigin::from_id(id)?;
                            Ok(SetupCommand::Install(id.to_owned()))
                        } else if provider == "chatgpt" {
                            chatgpt_registration(id)?;
                            Ok(SetupCommand::InstallChatgpt { extension_id: id.to_owned() })
                        } else {
                            Err(InstallError::Refused("browser provider must be maka or chatgpt".to_owned()))
                        }
                    })
            }
            _ => Err(InstallError::Refused(
                "use browser install [--provider maka|chatgpt] --extension-id <actual-extension-id>".to_owned(),
            )),
        }),
        Some("uninstall") => Some(match arguments {
            [_, _] => Ok(SetupCommand::Uninstall),
            [_, _, provider_flag, provider] if provider_flag == "--provider" => {
                if provider == "maka" {
                    Ok(SetupCommand::Uninstall)
                } else if provider == "chatgpt" {
                    Ok(SetupCommand::UninstallChatgpt)
                } else {
                    Err(InstallError::Refused("browser provider must be maka or chatgpt".to_owned()))
                }
            }
            _ => Err(InstallError::Refused(
                "use browser uninstall [--provider maka|chatgpt]".to_owned(),
            )),
        }),
        Some("extension") => Some(match arguments {
            [_, _, flag, path] if flag == "--output" => {
                Ok(SetupCommand::Export(PathBuf::from(path)))
            }
            _ => Err(InstallError::Refused(
                "use browser extension --output <absolute-empty-directory>".to_owned(),
            )),
        }),
        _ => None,
    }
}

pub(crate) fn bootstrap_setup(arguments: &[OsString]) -> Option<ExitCode> {
    let command = setup_command(arguments)?;
    let outcome = match command {
        Ok(SetupCommand::Restore) => super::host_handoff::restore_current()
            .map(|()| "Restored the original browser host registration.".to_owned())
            .map_err(|error| InstallError::Refused(error.to_string())),
        Ok(SetupCommand::InstallOfficial) => {
            sync_maka_current_user(&[], SyncMode::Strict).map(|report| {
                format!(
                    "Registered official Maka browser connector ({OFFICIAL_MAKA_EXTENSION_ID}): {} updated, {} unchanged.",
                    report.updated_entries, report.unchanged_entries,
                )
            })
        }
        Ok(SetupCommand::Install(id)) => install_current_user(&id).map(|report| {
            format!(
                "Registered own browser connector: {} updated, {} unchanged; install or enable the matching own extension in Chrome.",
                report.updated_entries, report.unchanged_entries,
            )
        }),
        Ok(SetupCommand::InstallChatgpt { extension_id }) => {
            install_chatgpt(&extension_id).map(|report| {
                format!(
                    "Registered explicitly selected ChatGPT provider: {} created, {} unchanged.",
                    report.created_entries, report.unchanged_entries,
                )
            })
        }
        Ok(SetupCommand::InstallChatgptOnDemand { extension_id, browser }) => {
            chatgpt_registration(&extension_id).and_then(current_plan_for)
                .and_then(|plan| on_demand_plan(plan, browser))
                .and_then(install_entries)
                .map(|report| format!("Configured on-demand ChatGPT host handoff: {} created, {} unchanged; the original host registration is unchanged.", report.created_entries, report.unchanged_entries))
        }
        Ok(SetupCommand::Uninstall) => uninstall_current_user()
            .map(|()| "Removed exact own browser connector registration.".to_owned()),
        Ok(SetupCommand::UninstallChatgpt) => {
            uninstall_selected_current_user(super::extension_process::CHATGPT_HOST_NAME)
                .map(|()| "Removed exact selected ChatGPT provider registration.".to_owned())
        }
        Ok(SetupCommand::Export(path)) => export_extension(&path).map(|report| {
            format!(
                "Exported own extension source: {} created, {} unchanged. Install it with Chrome's extension UI, then register its actual ID with browser install --extension-id.",
                report.created_entries, report.unchanged_entries,
            )
        }),
        Err(error) => Err(error),
    };
    Some(match outcome {
        Ok(message) => {
            println!("{message}");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("Maka browser setup failed: {error}");
            ExitCode::FAILURE
        }
    })
}

#[cfg(windows)]
mod registry {
    use super::*;
    use crate::browser::extension_host::RegistryEntry;
    use std::ffi::c_void;
    type Key = *mut c_void;
    const CURRENT_USER: Key = (0x8000_0001_u32 as i32 as isize) as Key;
    const LOCAL_MACHINE: Key = (0x8000_0002_u32 as i32 as isize) as Key;
    const VIEW_32: u32 = 0x0200;
    const VIEW_64: u32 = 0x0100;
    // Pin both install and removal to the same view across process architecture.
    const SELECTED_VIEW: u32 = VIEW_64;
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn RegOpenKeyExW(
            key: Key,
            name: *const u16,
            options: u32,
            access: u32,
            result: *mut Key,
        ) -> i32;
        fn RegCreateKeyExW(
            key: Key,
            name: *const u16,
            reserved: u32,
            class: *mut u16,
            options: u32,
            access: u32,
            security: *const c_void,
            result: *mut Key,
            disposition: *mut u32,
        ) -> i32;
        fn RegQueryValueExW(
            key: Key,
            name: *const u16,
            reserved: *mut u32,
            kind: *mut u32,
            data: *mut u8,
            bytes: *mut u32,
        ) -> i32;
        fn RegSetValueExW(
            key: Key,
            name: *const u16,
            reserved: u32,
            kind: u32,
            data: *const u8,
            bytes: u32,
        ) -> i32;
        fn RegDeleteValueW(key: Key, name: *const u16) -> i32;
        fn RegCloseKey(key: Key) -> i32;
    }
    struct OwnedKey(Key);
    impl Drop for OwnedKey {
        fn drop(&mut self) {
            // SAFETY: this guard uniquely owns a successful registry open/create.
            unsafe {
                RegCloseKey(self.0);
            }
        }
    }
    fn subkey(entry: &RegistryEntry) -> Result<Vec<u16>, InstallError> {
        let text = entry.key.strip_prefix("HKCU\\").ok_or_else(|| {
            InstallError::Refused("registry plan is not current-user scoped".to_owned())
        })?;
        Ok(text.encode_utf16().chain(Some(0)).collect())
    }
    fn status(error: i32) -> Result<(), InstallError> {
        if error == 0 {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(error).into())
        }
    }
    fn value(key: Key) -> Result<Option<String>, InstallError> {
        let mut kind = 0;
        let mut bytes = 0;
        // SAFETY: querying an unnamed value size writes only these outputs.
        let error = unsafe {
            RegQueryValueExW(
                key,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut kind,
                std::ptr::null_mut(),
                &mut bytes,
            )
        };
        if error == 2 {
            return Ok(None);
        }
        status(error)?;
        if kind != 1 || !(2..=65536).contains(&bytes) || bytes % 2 != 0 {
            return Err(InstallError::Refused(
                "extension host registry value is not bounded REG_SZ".to_owned(),
            ));
        }
        let mut data = vec![0_u16; (bytes / 2) as usize];
        // SAFETY: the allocated UTF-16 buffer fits the probed byte count.
        status(unsafe {
            RegQueryValueExW(
                key,
                std::ptr::null(),
                std::ptr::null_mut(),
                &mut kind,
                data.as_mut_ptr().cast(),
                &mut bytes,
            )
        })?;
        if kind != 1 || bytes < 2 || bytes % 2 != 0 || bytes as usize > data.len() * 2 {
            return Err(InstallError::Refused(
                "extension host registry value changed during read".to_owned(),
            ));
        }
        data.truncate((bytes / 2) as usize);
        if data.last() != Some(&0) {
            return Err(InstallError::Refused(
                "extension host registry value lacks terminator".to_owned(),
            ));
        }
        data.pop();
        if data.contains(&0) {
            return Err(InstallError::Refused(
                "extension host registry value contains NUL".to_owned(),
            ));
        }
        Ok(Some(String::from_utf16(&data).map_err(|_| {
            InstallError::Refused("extension host registry value is not UTF-16".to_owned())
        })?))
    }
    pub(super) fn read(entry: &RegistryEntry) -> Result<Option<String>, InstallError> {
        let name = subkey(entry)?;
        let mut key = std::ptr::null_mut();
        // SAFETY: the fixed current-user key and terminated subkey are valid.
        let error =
            unsafe { RegOpenKeyExW(CURRENT_USER, name.as_ptr(), 0, 1 | SELECTED_VIEW, &mut key) };
        if error == 2 {
            return Ok(None);
        }
        status(error)?;
        let key = OwnedKey(key);
        value(key.0)
    }
    pub(super) fn prefix_exists(prefix: &str) -> bool {
        let wide: Vec<u16> = prefix.encode_utf16().chain(Some(0)).collect();
        let mut key = std::ptr::null_mut();
        let error =
            unsafe { RegOpenKeyExW(CURRENT_USER, wide.as_ptr(), 0, 1 | SELECTED_VIEW, &mut key) };
        if error == 0 {
            let _guard = OwnedKey(key);
            true
        } else {
            false
        }
    }
    pub(super) fn upsert_exact(entry: &RegistryEntry) -> Result<bool, InstallError> {
        let name = subkey(entry)?;
        let mut key = std::ptr::null_mut();
        status(unsafe {
            RegCreateKeyExW(
                CURRENT_USER,
                name.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                1 | 2 | SELECTED_VIEW,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        })?;
        let key = OwnedKey(key);
        if value(key.0)?.as_deref() == Some(entry.value.as_str()) {
            return Ok(false);
        }
        let wide: Vec<u16> = entry.value.encode_utf16().chain(Some(0)).collect();
        let bytes = u32::try_from(wide.len() * 2)
            .map_err(|_| InstallError::Refused("registry value is too large".to_owned()))?;
        status(unsafe {
            RegSetValueExW(key.0, std::ptr::null(), 0, 1, wide.as_ptr().cast(), bytes)
        })?;
        Ok(true)
    }
    pub(super) fn create_exact(entry: &RegistryEntry) -> Result<(), InstallError> {
        let name = subkey(entry)?;
        let mut key = std::ptr::null_mut();
        // SAFETY: only the explicit maka current-user registration is selected.
        status(unsafe {
            RegCreateKeyExW(
                CURRENT_USER,
                name.as_ptr(),
                0,
                std::ptr::null_mut(),
                0,
                1 | 2 | SELECTED_VIEW,
                std::ptr::null(),
                &mut key,
                std::ptr::null_mut(),
            )
        })?;
        let key = OwnedKey(key);
        if let Some(actual) = value(key.0)? {
            return if actual == entry.value {
                Ok(())
            } else {
                Err(InstallError::Refused(
                    "refusing to overwrite a changed extension-host registry value".to_owned(),
                ))
            };
        }
        let data = entry
            .value
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let bytes = u32::try_from(data.len() * 2)
            .map_err(|_| InstallError::Refused("registry path exceeds byte range".to_owned()))?;
        // SAFETY: data remains allocated for its complete UTF-16 byte count.
        status(unsafe {
            RegSetValueExW(key.0, std::ptr::null(), 0, 1, data.as_ptr().cast(), bytes)
        })
    }
    pub(super) fn replace_exact(
        entry: &RegistryEntry,
        expected_old: &str,
    ) -> Result<(), InstallError> {
        let name = subkey(entry)?;
        let mut key = std::ptr::null_mut();
        // SAFETY: open only the current-user registration value for this plan.
        status(unsafe {
            RegOpenKeyExW(
                CURRENT_USER,
                name.as_ptr(),
                0,
                1 | 2 | SELECTED_VIEW,
                &mut key,
            )
        })?;
        let key = OwnedKey(key);
        match value(key.0)?.as_deref() {
            Some(actual) if actual == entry.value.as_str() => return Ok(()),
            Some(actual) if actual == expected_old => {}
            _ => {
                return Err(InstallError::Refused(
                    "refusing to overwrite a changed extension-host registry value".to_owned(),
                ));
            }
        }
        let data = entry
            .value
            .encode_utf16()
            .chain(Some(0))
            .collect::<Vec<_>>();
        let bytes = u32::try_from(data.len() * 2)
            .map_err(|_| InstallError::Refused("registry path exceeds byte range".to_owned()))?;
        // SAFETY: data remains allocated for its complete UTF-16 byte count.
        status(unsafe {
            RegSetValueExW(key.0, std::ptr::null(), 0, 1, data.as_ptr().cast(), bytes)
        })
    }
    pub(super) fn remove_exact(entry: &RegistryEntry) -> Result<(), InstallError> {
        let name = subkey(entry)?;
        let mut key = std::ptr::null_mut();
        // SAFETY: open only the current-user registration value for this plan.
        status(unsafe {
            RegOpenKeyExW(
                CURRENT_USER,
                name.as_ptr(),
                0,
                1 | 2 | SELECTED_VIEW,
                &mut key,
            )
        })?;
        let key = OwnedKey(key);
        if value(key.0)?.as_deref() != Some(entry.value.as_str()) {
            return Err(InstallError::Refused(
                "refusing to remove a changed registry registration".to_owned(),
            ));
        }
        // SAFETY: delete only this exact unnamed value. Other named values and
        // subkeys are deliberately retained; no whole-key deletion occurs.
        status(unsafe { RegDeleteValueW(key.0, std::ptr::null()) })
    }

    pub(super) fn refuse_alternate_slots(entry: &RegistryEntry) -> Result<(), InstallError> {
        let name = subkey(entry)?;
        let mut slots = Vec::new();
        for (root, view, label) in [
            (LOCAL_MACHINE, VIEW_32, "HKLM32"),
            (LOCAL_MACHINE, VIEW_64, "HKLM64"),
        ] {
            let mut raw = std::ptr::null_mut();
            // SAFETY: fixed Chrome namespace, explicit hive/view and terminated
            // subkey only. This never writes or reads arbitrary named values.
            let result = unsafe { RegOpenKeyExW(root, name.as_ptr(), 0, 1 | view, &mut raw) };
            let present = if result == 2 {
                false
            } else {
                status(result)?;
                let _key = OwnedKey(raw);
                true
            };
            slots.push(AlternateRegistration {
                location: format!("{label} {}", entry.key.trim_start_matches("HKCU\\")),
                present,
            });
        }
        refuse_alternate_presence(&slots)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    struct InstallationFixture {
        _root: tempfile::TempDir,
        home: PathBuf,
        executable: PathBuf,
    }

    #[cfg(unix)]
    impl InstallationFixture {
        fn new() -> Self {
            use std::os::unix::fs::PermissionsExt;

            let root = tempfile::tempdir().unwrap();
            let root_path = std::fs::canonicalize(root.path()).unwrap();
            let home = root_path.join("home");
            local_ipc::ensure_installation_directory(&home).unwrap();
            let bin = home.join("bin");
            local_ipc::ensure_installation_directory(&bin).unwrap();
            let executable = bin.join("fixture-host");
            std::fs::write(&executable, b"installation fixture only").unwrap();
            std::fs::set_permissions(&executable, std::fs::Permissions::from_mode(0o700)).unwrap();
            local_ipc::ensure_private_state_directory(&home.join(".maka-browser")).unwrap();
            let mut directory = home.clone();
            for component in [".config", "google-chrome", "NativeMessagingHosts"] {
                directory.push(component);
                local_ipc::ensure_installation_directory(&directory).unwrap();
            }
            Self {
                _root: root,
                home,
                executable,
            }
        }

        fn plan(&self, adapter: &str, extension_id: &str) -> RegistrationPlan {
            let registration = AdapterRegistration::selected_adapter(
                adapter,
                ExtensionOrigin::from_id(extension_id).unwrap(),
            )
            .unwrap();
            extension_host::registration_plan(
                &registration,
                Platform::Linux,
                &self.home,
                &self.executable,
                None,
            )
            .unwrap()
        }

        fn legacy(&self, plan: &RegistrationPlan) -> Vec<u8> {
            let bytes = format!("{}\n", plan.sidecar_json).into_bytes();
            let path = extension_host::installed_sidecar_path(&self.executable).unwrap();
            local_ipc::create_installation_file(&path, &bytes).unwrap();
            bytes
        }

        fn uninstall(&self, plan: &RegistrationPlan) -> Result<(), InstallError> {
            let expected: InstalledHostConfig = serde_json::from_str(&plan.sidecar_json)?;
            let mutation = extension_catalog::Mutation::open(&self.executable)?;
            let catalog = mutation.load()?;
            let entry = catalog.entry(&expected.adapter)?;
            let bytes = local_ipc::load_private_installation_config(&entry.path)?;
            uninstall_entries(&mutation, plan, &entry.config, &bytes)
        }
    }

    #[cfg(unix)]
    #[test]
    fn on_demand_setup_handoff_and_removal_preserve_original_host() {
        for (browser, system_registration) in [
            (BrowserFamily::Chrome, false),
            (BrowserFamily::Chrome, true),
            (BrowserFamily::Chromium, false),
            (BrowserFamily::Chromium, true),
        ] {
            let fixture = InstallationFixture::new();
            let mut plan = on_demand_plan(
                fixture.plan(
                    super::super::extension_process::CHATGPT_HOST_NAME,
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                ),
                browser,
            )
            .unwrap();
            plan.manifest_path = browser.user_manifest(&fixture.home, None).unwrap();
            std::fs::create_dir_all(plan.manifest_path.parent().unwrap()).unwrap();
            let other_browser = match browser {
                BrowserFamily::Chrome => BrowserFamily::Chromium,
                BrowserFamily::Chromium => BrowserFamily::Chrome,
            };
            let other_path = other_browser.user_manifest(&fixture.home, None).unwrap();
            std::fs::create_dir_all(other_path.parent().unwrap()).unwrap();
            std::fs::write(&other_path, b"other browser registration stays unchanged").unwrap();
            let original_executable = fixture.home.join("original-host");
            std::fs::write(&original_executable, b"never executed").unwrap();
            let original = serde_json::to_vec(&serde_json::json!({
                "name": "com.openai.codexextension", "path": original_executable,
                "type": "stdio", "description": "original host", "allowed_origins": [
                    "chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
                    "chrome-extension://bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb/"
                ]
            }))
            .unwrap();
            let system = fixture.home.join("system-manifest.json");
            let original_path = if system_registration {
                &system
            } else {
                &plan.manifest_path
            };
            std::fs::write(original_path, &original).unwrap();
            let before = std::fs::metadata(original_path).unwrap().permissions();
            assert_eq!(install_entries(plan.clone()).unwrap().created_entries, 1);
            let configured =
                super::super::host_handoff::ConfiguredHandoff::for_executable(&fixture.executable)
                    .unwrap()
                    .unwrap();
            assert_eq!(configured.browser(), browser);
            assert_eq!(
                configured.extension_id(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
            );
            assert_eq!(std::fs::read(original_path).unwrap(), original);
            assert_eq!(
                std::fs::metadata(original_path).unwrap().permissions(),
                before
            );
            assert_eq!(install_entries(plan.clone()).unwrap().created_entries, 0);
            let prepared = configured.prepare_files(plan.clone(), &system).unwrap();
            assert_eq!(prepared.original.executable, original_executable);
            let mut transaction = super::super::host_handoff::RegistrationTransaction::open(
                &configured.recovery_directory(),
            )
            .unwrap();
            let original_host = prepared.publish(&mut transaction).unwrap();
            let published: Value =
                serde_json::from_slice(&std::fs::read(&plan.manifest_path).unwrap()).unwrap();
            assert_eq!(
                published["path"],
                serde_json::to_value(&fixture.executable).unwrap()
            );
            assert_eq!(
                published["allowed_origins"],
                serde_json::to_value(&original_host.allowed_origins).unwrap()
            );
            transaction.restore().unwrap();
            drop(transaction);
            if system_registration {
                assert!(!plan.manifest_path.exists());
            }
            assert_eq!(
                std::fs::read(&other_path).unwrap(),
                b"other browser registration stays unchanged"
            );
            fixture.uninstall(&plan).unwrap();
            assert!(!plan.sidecar_path.exists());
            assert_eq!(std::fs::read(original_path).unwrap(), original);
            assert_eq!(
                std::fs::metadata(original_path).unwrap().permissions(),
                before
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn adapter_installations_coexist_and_uninstall_removes_only_the_selected_slot() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let original = fixture.plan(
            super::super::extension_process::CHATGPT_HOST_NAME,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        for plan in [&maka, &original] {
            let report = install_entries(plan.clone()).unwrap();
            assert_eq!((report.created_entries, report.unchanged_entries), (2, 0));
        }
        let other_slot =
            local_ipc::load_private_installation_config(&original.sidecar_path).unwrap();
        let other_manifest =
            local_ipc::load_private_installation_config(&original.manifest_path).unwrap();
        let report = install_entries(maka.clone()).unwrap();
        assert_eq!((report.created_entries, report.unchanged_entries), (0, 2));

        fixture.uninstall(&maka).unwrap();
        assert!(!maka.sidecar_path.exists());
        assert!(!maka.manifest_path.exists());
        assert_eq!(
            local_ipc::load_private_installation_config(&original.sidecar_path).unwrap(),
            other_slot
        );
        assert_eq!(
            local_ipc::load_private_installation_config(&original.manifest_path).unwrap(),
            other_manifest
        );
        assert!(
            extension_host::installed_catalog_directory(&fixture.executable)
                .unwrap()
                .is_dir()
        );
    }

    #[cfg(unix)]
    #[test]
    fn selected_installation_never_defaults_to_another_installed_adapter() {
        let fixture = InstallationFixture::new();
        let original = fixture.plan(
            super::super::extension_process::CHATGPT_HOST_NAME,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        install_entries(original.clone()).unwrap();
        let other_bytes =
            local_ipc::load_private_installation_config(&original.sidecar_path).unwrap();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        assert!(matches!(
            fixture.uninstall(&maka),
            Err(InstallError::Catalog(extension_catalog::CatalogError::Refused(message)))
                if message == format!("selected adapter {MAKA_HOST_NAME} is not installed")
        ));
        assert_eq!(
            local_ipc::load_private_installation_config(&original.sidecar_path).unwrap(),
            other_bytes
        );
    }

    #[cfg(unix)]
    #[test]
    fn another_adapters_legacy_bytes_are_untouched_by_install_and_uninstall() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let original = fixture.plan(
            super::super::extension_process::CHATGPT_HOST_NAME,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        let legacy_bytes = fixture.legacy(&maka);
        let legacy_path = extension_host::installed_sidecar_path(&fixture.executable).unwrap();
        install_entries(original.clone()).unwrap();
        assert_eq!(
            local_ipc::load_private_installation_config(&legacy_path).unwrap(),
            legacy_bytes
        );
        assert!(!maka.sidecar_path.exists());
        fixture.uninstall(&original).unwrap();
        assert_eq!(
            local_ipc::load_private_installation_config(&legacy_path).unwrap(),
            legacy_bytes
        );
        assert!(!maka.sidecar_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn selected_legacy_migration_is_counted_once_and_is_idempotent() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let legacy_bytes = fixture.legacy(&maka);
        local_ipc::create_installation_file(&maka.manifest_path, maka.manifest_json.as_bytes())
            .unwrap();
        let report = install_entries(maka.clone()).unwrap();
        assert_eq!((report.created_entries, report.unchanged_entries), (1, 1));
        assert_eq!(
            local_ipc::load_private_installation_config(&maka.sidecar_path).unwrap(),
            legacy_bytes
        );
        assert!(!extension_host::installed_sidecar_path(&fixture.executable)
            .unwrap()
            .exists());
        let report = install_entries(maka.clone()).unwrap();
        assert_eq!((report.created_entries, report.unchanged_entries), (0, 2));
        fixture.uninstall(&maka).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn selected_uninstall_migrates_legacy_before_removing_only_that_registration() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        fixture.legacy(&maka);
        local_ipc::create_installation_file(&maka.manifest_path, maka.manifest_json.as_bytes())
            .unwrap();
        fixture.uninstall(&maka).unwrap();
        assert!(!maka.sidecar_path.exists());
        assert!(!maka.manifest_path.exists());
        assert!(!extension_host::installed_sidecar_path(&fixture.executable)
            .unwrap()
            .exists());
        assert!(
            extension_host::installed_catalog_directory(&fixture.executable)
                .unwrap()
                .is_dir()
        );
    }

    #[cfg(unix)]
    #[test]
    fn changed_manifest_refuses_before_committing_selected_migration() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let legacy_bytes = fixture.legacy(&maka);
        let mut changed: Value = serde_json::from_str(&maka.manifest_json).unwrap();
        changed["path"] = Value::String("/unrelated-host".to_owned());
        let changed_bytes = serde_json::to_vec(&changed).unwrap();
        local_ipc::create_installation_file(&maka.manifest_path, &changed_bytes).unwrap();
        assert!(matches!(
            install_entries(maka.clone()),
            Err(InstallError::Host(HostError::RegistrationConflict))
        ));
        assert_eq!(
            local_ipc::load_private_installation_config(
                &extension_host::installed_sidecar_path(&fixture.executable).unwrap()
            )
            .unwrap(),
            legacy_bytes
        );
        assert!(!maka.sidecar_path.exists());
        assert_eq!(
            local_ipc::load_private_installation_config(&maka.manifest_path).unwrap(),
            changed_bytes
        );
    }

    #[cfg(unix)]
    #[test]
    fn legacy_uninstall_refuses_changed_manifest_without_migrating_or_touching_other_entries() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let original = fixture.plan(
            super::super::extension_process::CHATGPT_HOST_NAME,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        let legacy_bytes = fixture.legacy(&maka);
        install_entries(original.clone()).unwrap();
        let other_slot =
            local_ipc::load_private_installation_config(&original.sidecar_path).unwrap();
        let other_manifest =
            local_ipc::load_private_installation_config(&original.manifest_path).unwrap();
        let mut changed: Value = serde_json::from_str(&maka.manifest_json).unwrap();
        changed["path"] = Value::String("/unrelated-host".to_owned());
        let changed_bytes = serde_json::to_vec(&changed).unwrap();
        local_ipc::create_installation_file(&maka.manifest_path, &changed_bytes).unwrap();

        assert!(matches!(
            fixture.uninstall(&maka),
            Err(InstallError::Host(HostError::RegistrationConflict))
        ));
        assert_eq!(
            local_ipc::load_private_installation_config(
                &extension_host::installed_sidecar_path(&fixture.executable).unwrap()
            )
            .unwrap(),
            legacy_bytes
        );
        assert!(!maka.sidecar_path.exists());
        for (path, expected) in [
            (&maka.manifest_path, changed_bytes),
            (&original.sidecar_path, other_slot),
            (&original.manifest_path, other_manifest),
        ] {
            assert_eq!(
                local_ipc::load_private_installation_config(path).unwrap(),
                expected,
                "uninstall refusal must preserve {}",
                path.display()
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn write_failure_rolls_back_new_slot_but_preserves_committed_migration() {
        for migrate in [false, true] {
            let fixture = InstallationFixture::new();
            let mut maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
            let legacy_bytes = migrate.then(|| fixture.legacy(&maka));
            // The second publication collides with the first selected-slot
            // publication, exercising the same post-write rollback as a race.
            maka.manifest_path = maka.sidecar_path.clone();
            assert!(matches!(
                install_entries(maka.clone()),
                Err(InstallError::Ipc(IpcError::Io(error)))
                    if error.kind() == io::ErrorKind::AlreadyExists
            ));
            if let Some(expected) = legacy_bytes {
                assert_eq!(
                    local_ipc::load_private_installation_config(&maka.sidecar_path).unwrap(),
                    expected,
                    "independently committed migration must survive later failure"
                );
                assert!(!extension_host::installed_sidecar_path(&fixture.executable)
                    .unwrap()
                    .exists());
            } else {
                assert!(
                    !maka.sidecar_path.exists(),
                    "new transaction slot must roll back"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsupported_adapter_registration_cannot_change_existing_adapters() {
        let fixture = InstallationFixture::new();
        let maka = fixture.plan(MAKA_HOST_NAME, "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        let original = fixture.plan(
            super::super::extension_process::CHATGPT_HOST_NAME,
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
        );
        for plan in [&maka, &original] {
            install_entries(plan.clone()).unwrap();
        }
        let retained = [
            &maka.sidecar_path,
            &maka.manifest_path,
            &original.sidecar_path,
            &original.manifest_path,
        ]
        .map(|path| (path.clone(), std::fs::read(path).unwrap()));
        let removed = fixture.plan(
            "org.apache.maka.unsupported_connector",
            "cccccccccccccccccccccccccccccccc",
        );
        assert!(matches!(
            install_entries(removed.clone()),
            Err(InstallError::Catalog(extension_catalog::CatalogError::Refused(message)))
                if message == "unsupported installation protocol or adapter"
        ));
        assert!(!removed.sidecar_path.exists());
        assert!(!removed.manifest_path.exists());
        for (path, bytes) in retained {
            assert_eq!(std::fs::read(path).unwrap(), bytes);
        }
    }

    #[test]
    fn explicit_install_requires_actual_extension_id_and_no_extra_authority() {
        assert!(matches!(
            setup_command(&["browser".into(), "install".into()]).unwrap(),
            Ok(SetupCommand::InstallOfficial)
        ));
        assert!(setup_command(&[
            "browser".into(),
            "install".into(),
            "--provider".into(),
            "chatgpt".into(),
        ])
        .unwrap()
        .is_err());
        assert!(setup_command(&[
            "browser".into(),
            "install".into(),
            "--extension-id".into(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()
        ])
        .unwrap()
        .is_ok());
        assert!(setup_command(&[
            "browser".into(),
            "install".into(),
            "--extension-id".into(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into(),
            "--host".into(),
            "foreign.host".into()
        ])
        .unwrap()
        .is_err());
    }
    #[test]
    fn other_cli_commands_never_enter_setup() {
        assert!(setup_command(&["--help".into()]).is_none());
        assert!(setup_command(&["browser".into(), "list".into()]).is_none());
        assert!(
            setup_command(&["chrome-extension://aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/".into()])
                .is_none()
        );
    }

    #[test]
    fn exported_package_contains_manifest_worker_and_static_module_imports() {
        let find = |name: &str| {
            assets::EXTENSION_ASSETS
                .iter()
                .find_map(|(path, body)| (*path == name).then_some(*body))
        };
        let manifest: Value = serde_json::from_slice(find("manifest.json").unwrap()).unwrap();
        assert!(
            manifest["description"]
                .as_str()
                .is_some_and(|text| !text.trim().is_empty()),
            "manifest must include a non-empty description for store submission"
        );
        assert!(
            manifest.get("key").is_none(),
            "manifest must not embed a fixed extension key for store submission"
        );
        for field in [&manifest["icons"], &manifest["action"]["default_icon"]] {
            let map = field.as_object().expect("manifest icon map must exist");
            for size in ["16", "32", "48", "128"] {
                let icon_name = map
                    .get(size)
                    .and_then(Value::as_str)
                    .expect("manifest must declare standard icon sizes");
                let bytes =
                    find(icon_name).unwrap_or_else(|| panic!("missing exported icon {icon_name}"));
                assert!(
                    bytes.starts_with(b"\x89PNG\r\n\x1a\n"),
                    "exported icon {icon_name} must be a PNG"
                );
            }
        }
        let worker = manifest["background"]["service_worker"].as_str().unwrap();
        assert!(find(worker).is_some(), "manifest worker must be exported");
        for (name, raw) in assets::EXTENSION_ASSETS {
            if !name.ends_with(".mjs") {
                continue;
            }
            let source = std::str::from_utf8(raw).expect("extension module must be utf-8");
            for line in source.lines() {
                for quote in ["'", "\""] {
                    let marker = format!("from {quote}./");
                    if let Some((_, rest)) = line.split_once(&marker) {
                        let dependency = rest.split(quote).next().unwrap();
                        assert!(
                            find(dependency).is_some(),
                            "missing exported module {dependency} imported by {name}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn explicit_export_has_no_registration_authority() {
        assert!(matches!(
            setup_command(&[
                "browser".into(),
                "extension".into(),
                "--output".into(),
                "/private-fixture".into()
            ])
            .unwrap()
            .unwrap(),
            SetupCommand::Export(_)
        ));
        assert!(setup_command(&[
            "browser".into(),
            "extension".into(),
            "--output".into(),
            "/private-fixture".into(),
            "--extension-id".into(),
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()
        ])
        .unwrap()
        .is_err());
    }

    #[test]
    fn provider_setup_defaults_to_maka_and_refuses_legacy_aliases() {
        let args = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
        let id = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        for values in [
            vec!["browser", "install", "--extension-id", id],
            vec![
                "browser",
                "install",
                "--provider",
                "maka",
                "--extension-id",
                id,
            ],
        ] {
            assert!(
                matches!(setup_command(&args(&values)).unwrap().unwrap(), SetupCommand::Install(actual) if actual == id)
            );
        }
        assert!(matches!(
            setup_command(&args(&["browser", "uninstall", "--provider", "maka"]))
                .unwrap()
                .unwrap(),
            SetupCommand::Uninstall
        ));
        for values in [
            vec![
                "browser",
                "install",
                "--adapter",
                "original",
                "--extension-id",
                id,
            ],
            vec![
                "browser",
                "install",
                "--provider",
                "original",
                "--extension-id",
                id,
            ],
            vec!["browser", "uninstall", "--provider", "original"],
        ] {
            assert!(setup_command(&args(&values)).unwrap().is_err());
        }
    }

    #[test]
    fn original_setup_uses_explicit_adapter_and_actual_extension_id() {
        let valid = [
            "browser",
            "install",
            "--provider",
            "chatgpt",
            "--extension-id",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
        ];
        let parsed = setup_command(&valid.map(OsString::from)).unwrap().unwrap();
        assert!(
            matches!(parsed, SetupCommand::InstallChatgpt { extension_id }
            if extension_id == "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        for invalid in [
            "",
            "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa/",
        ] {
            let mut arguments = valid.map(OsString::from);
            arguments[5] = invalid.into();
            assert!(
                setup_command(&arguments).unwrap().is_err(),
                "invalid ID {invalid:?}"
            );
        }
        assert!(setup_command(&[
            "browser".into(),
            "install".into(),
            "--provider".into(),
            "chatgpt".into(),
        ])
        .unwrap()
        .is_err());
        assert!(matches!(
            setup_command(&[
                "browser".into(),
                "uninstall".into(),
                "--provider".into(),
                "chatgpt".into(),
            ])
            .unwrap()
            .unwrap(),
            SetupCommand::UninstallChatgpt
        ));
        assert!(matches!(
            setup_command(&[
                "browser".into(),
                "install".into(),
                "--extension-id".into(),
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".into()
            ])
            .unwrap()
            .unwrap(),
            SetupCommand::Install(_)
        ));
    }

    #[test]
    fn selected_original_plan_refuses_foreign_host_and_changed_selection_identity() {
        let plan = extension_host::registration_plan(
            &chatgpt_registration("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa").unwrap(),
            Platform::Linux,
            Path::new("/fixture-user"),
            Path::new("/fixture-user/bin/maka"),
            None,
        )
        .unwrap();
        let mut manifest: Value = serde_json::from_str(&plan.manifest_json).unwrap();
        manifest["path"] = Value::String("/fixture-official-app/native-host".to_owned());
        assert!(matches!(
            plan.inspect_existing_manifest(Some(&serde_json::to_vec(&manifest).unwrap())),
            Err(HostError::RegistrationConflict)
        ));
        assert_eq!(
            plan.inspect_existing_sidecar(Some(plan.sidecar_json.as_bytes()))
                .unwrap(),
            ExistingRegistration::Unchanged
        );
        for (field, value) in [
            ("adapter", MAKA_HOST_NAME),
            ("expectedExtensionId", "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"),
            ("executable", "/fixture-other/bin/maka"),
            ("privateStateDirectory", "/fixture-other/state"),
        ] {
            let mut sidecar: Value = serde_json::from_str(&plan.sidecar_json).unwrap();
            sidecar[field] = Value::String(value.to_owned());
            assert!(
                matches!(
                    plan.inspect_existing_sidecar(Some(&serde_json::to_vec(&sidecar).unwrap())),
                    Err(HostError::RegistrationConflict)
                ),
                "changed {field} must not match the installed selection"
            );
        }
    }

    #[test]
    fn alternate_windows_view_or_system_manifest_prevents_shadow_install() {
        for location in ["HKLM32 selected namespace", "HKLM64 selected namespace"] {
            assert!(
                matches!(refuse_alternate_presence(&[AlternateRegistration{location:location.to_owned(),present:true}]),Err(InstallError::Refused(message)) if message.contains("refusing to shadow or bypass"))
            );
        }
        for platform in [Platform::Linux, Platform::Macos] {
            let path =
                system_manifest(platform, super::super::extension_process::CHATGPT_HOST_NAME)
                    .unwrap();
            assert!(matches!(
                refuse_alternate_presence(&[AlternateRegistration {
                    location: path.display().to_string(),
                    present: true
                }]),
                Err(InstallError::Refused(_))
            ));
        }
        assert!(refuse_alternate_presence(&[AlternateRegistration {
            location: "absent alternate slot".to_owned(),
            present: false
        }])
        .is_ok());
    }

    #[test]
    fn sync_maka_unix_home_unified_install_move_and_uninstall_lifecycle() {
        let dir = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(dir.path()).unwrap();
        let runtime_dir = home_path.join(".maka-browser");
        let chrome_root = home_path.join("Library/Application Support/Google/Chrome");
        let edge_root = home_path.join("Library/Application Support/Microsoft Edge");
        let arc_root = home_path.join("Library/Application Support/Arc/User Data");
        let brave_root = home_path.join("Library/Application Support/BraveSoftware/Brave-Browser");

        let exe1 = home_path.join("downloads").join("maka");
        let exe2 = home_path.join("applications").join("maka");

        // I1: No installed browser -> BestEffort creates nothing, Strict fails clearly.
        assert_eq!(
            sync_maka_unix_home(
                Platform::Macos,
                &home_path,
                &extension_host::LinuxConfigEnv::default(),
                &runtime_dir,
                &exe1,
                &[],
                SyncMode::BestEffort,
            )
            .unwrap(),
            SyncReport {
                updated_entries: 0,
                unchanged_entries: 0,
            }
        );
        assert!(!chrome_root.exists(), "must not create Chrome dir when absent");
        assert!(sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe1,
            &[],
            SyncMode::Strict,
        )
        .is_err());

        // Install Chrome, Edge, Arc profiles (Brave absent).
        std::fs::create_dir_all(&chrome_root).unwrap();
        std::fs::create_dir_all(&edge_root).unwrap();
        std::fs::create_dir_all(&arc_root).unwrap();

        // Pre-populate Chrome with a legacy unpacked dev extension ID.
        let chrome_hosts = chrome_root.join("NativeMessagingHosts");
        std::fs::create_dir_all(&chrome_hosts).unwrap();
        let chrome_manifest = chrome_hosts.join(format!("{MAKA_HOST_NAME}.json"));
        let dev1 = "fnfmlnagfkpoeadlbbojdeidoapkdihk";
        let dev2 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        std::fs::write(
            &chrome_manifest,
            serde_json::json!({
                "name": MAKA_HOST_NAME,
                "description": "Maka browser connector",
                "path": exe1.to_str().unwrap(),
                "type": "stdio",
                "allowed_origins": [format!("chrome-extension://{dev1}/")]
            })
            .to_string(),
        )
        .unwrap();

        // B2 + B3: Sync absorbs legacy dev1 into runtime_dir state and updates all 3 browsers.
        let r1 = sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe1,
            &[],
            SyncMode::BestEffort,
        )
        .unwrap();
        assert_eq!(
            r1,
            SyncReport {
                updated_entries: 3,
                unchanged_entries: 0
            }
        );
        assert!(!brave_root.exists());
        assert_eq!(load_registered_dev_ids(&runtime_dir).unwrap(), vec![dev1.to_owned()]);

        // Idempotent second run.
        let r2 = sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe1,
            &[],
            SyncMode::BestEffort,
        )
        .unwrap();
        assert_eq!(
            r2,
            SyncReport {
                updated_entries: 0,
                unchanged_entries: 3
            }
        );

        // B2: Explicit dev install after official sync does NOT conflict and appends dev2.
        let r_dev = sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe1,
            &[dev2.to_owned()],
            SyncMode::Strict,
        )
        .unwrap();
        assert_eq!(
            r_dev,
            SyncReport {
                updated_entries: 3,
                unchanged_entries: 0
            }
        );
        assert_eq!(
            load_registered_dev_ids(&runtime_dir).unwrap(),
            vec![dev1.to_owned(), dev2.to_owned()]
        );

        // B3: Moving executable from exe1 -> exe2 refreshes path across all browsers AND dev IDs remain usable by exe2!
        let r3 = sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe2,
            &[],
            SyncMode::BestEffort,
        )
        .unwrap();
        assert_eq!(
            r3,
            SyncReport {
                updated_entries: 3,
                unchanged_entries: 0
            }
        );
        for hosts in [
            &chrome_hosts,
            &edge_root.join("NativeMessagingHosts"),
            &arc_root.join("NativeMessagingHosts"),
        ] {
            let v: Value = serde_json::from_slice(
                &std::fs::read(hosts.join(format!("{MAKA_HOST_NAME}.json"))).unwrap(),
            )
            .unwrap();
            assert_eq!(v["path"], exe2.to_str().unwrap());
            assert_eq!(
                v["allowed_origins"],
                serde_json::json!([
                    format!("chrome-extension://{OFFICIAL_MAKA_EXTENSION_ID}/"),
                    format!("chrome-extension://{dev1}/"),
                    format!("chrome-extension://{dev2}/"),
                ])
            );
        }

        // Verify exe2 resolves both official and dev IDs without needing any sidecar next to exe2.
        let dev_cfg = super::super::extension_process::resolve_maka_invocation_config(
            &format!("chrome-extension://{dev2}/"),
            &runtime_dir,
            None,
        )
        .unwrap()
        .expect("dev2 must be accepted via user runtime state");
        assert_eq!(dev_cfg.expected_extension.id(), dev2);

        // B2: Uninstall cleanly removes manifests across all browsers and dev state.
        uninstall_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe2,
        )
        .unwrap();
        for hosts in [
            &chrome_hosts,
            &edge_root.join("NativeMessagingHosts"),
            &arc_root.join("NativeMessagingHosts"),
        ] {
            assert!(!hosts.join(format!("{MAKA_HOST_NAME}.json")).exists());
        }
        assert!(load_registered_dev_ids(&runtime_dir).unwrap().is_empty());
        // Uninstalling again fails cleanly.
        assert!(uninstall_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe2,
        )
        .is_err());
    }

    #[test]
    fn sync_maka_strict_reports_partial_failure_and_linux_respects_custom_config_home() {
        let dir = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(dir.path()).unwrap();
        let runtime_dir = home_path.join(".maka-browser");
        let custom_chrome = home_path.join("chrome-home");
        let custom_xdg = home_path.join("xdg-home");
        let chrome_profile = custom_chrome.join("google-chrome");
        let chromium_profile = custom_chrome.join("chromium");
        let edge_profile = custom_xdg.join("microsoft-edge");
        std::fs::create_dir_all(&chrome_profile).unwrap();
        std::fs::create_dir_all(&chromium_profile).unwrap();
        std::fs::create_dir_all(&edge_profile).unwrap();

        // Corrupt edge manifest with a foreign host to trigger partial failure.
        let chromium_hosts = edge_profile.join("NativeMessagingHosts");
        std::fs::create_dir_all(&chromium_hosts).unwrap();
        std::fs::write(
            chromium_hosts.join(format!("{MAKA_HOST_NAME}.json")),
            br#"{"name":"other.host","type":"stdio","path":"/bin/true"}"#,
        )
        .unwrap();

        let linux_env = extension_host::LinuxConfigEnv {
            chrome_config_home: Some(custom_chrome),
            xdg_config_home: Some(custom_xdg),
        };
        let exe = home_path.join("maka");

        // Strict mode must fail on partial error instead of returning false success.
        assert!(sync_maka_unix_home(
            Platform::Linux,
            &home_path,
            &linux_env,
            &runtime_dir,
            &exe,
            &[],
            SyncMode::Strict,
        )
        .is_err());

        // Chrome manifest was still updated cleanly at custom CHROME_CONFIG_HOME.
        let chrome_manifest = chrome_profile
            .join("NativeMessagingHosts")
            .join(format!("{MAKA_HOST_NAME}.json"));
        let val: Value =
            serde_json::from_slice(&std::fs::read(&chrome_manifest).unwrap()).unwrap();
        assert_eq!(val["path"], exe.to_str().unwrap());

        // BestEffort succeeds because Chrome succeeded.
        let best_effort = sync_maka_unix_home(
            Platform::Linux,
            &home_path,
            &linux_env,
            &runtime_dir,
            &exe,
            &[],
            SyncMode::BestEffort,
        )
        .unwrap();
        assert_eq!(
            best_effort,
            SyncReport {
                updated_entries: 0,
                unchanged_entries: 2,
            }
        );
    }

    #[test]
    fn uninstall_refuses_manifest_pointing_to_other_executable_and_failed_sync_does_not_persist_dev_id()
    {
        let dir = tempfile::tempdir().unwrap();
        let home_path = std::fs::canonicalize(dir.path()).unwrap();
        let runtime_dir = home_path.join(".maka-browser");
        let chrome_profile = home_path.join("Library/Application Support/Google/Chrome");
        let chrome_hosts = chrome_profile.join("NativeMessagingHosts");
        std::fs::create_dir_all(&chrome_hosts).unwrap();

        let exe_a = home_path.join("maka-a");
        let exe_b = home_path.join("maka-b");
        let dev = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

        // I5: When the only browser manifest conflicts, dev ID must NOT be persisted.
        let manifest_path = chrome_hosts.join(format!("{MAKA_HOST_NAME}.json"));
        std::fs::write(
            &manifest_path,
            br#"{"name":"other.host","type":"stdio","path":"/bin/true"}"#,
        )
        .unwrap();
        assert!(sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe_a,
            &[dev.to_owned()],
            SyncMode::Strict,
        )
        .is_err());
        assert!(
            load_registered_dev_ids(&runtime_dir).unwrap().is_empty(),
            "failed sync with zero successful targets must not persist dev ID"
        );

        // B5: Install with exe_a, then try to uninstall as exe_b -> must refuse and preserve manifest.
        std::fs::remove_file(&manifest_path).unwrap();
        sync_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe_a,
            &[dev.to_owned()],
            SyncMode::Strict,
        )
        .unwrap();
        assert!(uninstall_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe_b,
        )
        .is_err());
        assert!(
            manifest_path.exists(),
            "uninstall from a different executable must not delete another executable's manifest"
        );
        // Uninstalling as exe_a succeeds.
        uninstall_maka_unix_home(
            Platform::Macos,
            &home_path,
            &extension_host::LinuxConfigEnv::default(),
            &runtime_dir,
            &exe_a,
        )
        .unwrap();
        assert!(!manifest_path.exists());
    }

    #[test]
    fn export_extension_writes_custom_directory_without_private_ipc_dacl_and_stays_safe() {
        let root = tempfile::tempdir().unwrap();
        let nested = root.path().join("custom").join("maka-ext");
        let first = export_extension(&nested).unwrap();
        assert_eq!(first.created_entries, assets::EXTENSION_ASSETS.len());
        assert_eq!(first.unchanged_entries, 0);

        // Re-running into the same directory is idempotent.
        let second = export_extension(&nested).unwrap();
        assert_eq!(second.created_entries, 0);
        assert_eq!(second.unchanged_entries, assets::EXTENSION_ASSETS.len());

        // Existing standard-mode directory (e.g. user-created 0755) is accepted.
        let prebuilt = root.path().join("prebuilt");
        std::fs::create_dir(&prebuilt).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&prebuilt, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let report = export_extension(&prebuilt).unwrap();
        assert_eq!(report.created_entries, assets::EXTENSION_ASSETS.len());

        // Relative path is refused.
        assert!(export_extension(Path::new("relative-ext-dir")).is_err());

        // Unrelated file in destination is refused.
        std::fs::write(prebuilt.join("extra.txt"), b"nope").unwrap();
        assert!(export_extension(&prebuilt).is_err());
        std::fs::remove_file(prebuilt.join("extra.txt")).unwrap();

        // Modified extension file is refused.
        std::fs::write(prebuilt.join("manifest.json"), b"{}").unwrap();
        assert!(export_extension(&prebuilt).is_err());
    }

    #[test]
    fn windows_verbatim_registry_and_manifest_paths_match_normalized_paths() {
        let normalized_manifest =
            r"C:\Users\Alice\AppData\Local\MakaBrowserConnectors\org.apache.maka.browser_connector.json";
        let verbatim_manifest = format!(r"\\?\{normalized_manifest}");
        assert!(registry_value_matches_manifest(
            &verbatim_manifest,
            normalized_manifest
        ));
        assert!(registry_value_matches_manifest(
            normalized_manifest,
            normalized_manifest
        ));
        assert!(!registry_value_matches_manifest(
            r"C:\Other\org.apache.maka.browser_connector.json",
            normalized_manifest
        ));
        assert!(manifest_matches_executable(
            Path::new(r"\\?\C:\Users\Alice\maka.exe"),
            Path::new(r"C:\Users\Alice\maka.exe"),
        ));
    }
}
