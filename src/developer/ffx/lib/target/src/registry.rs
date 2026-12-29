// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::TargetInfo;
use crate::info::TargetState;
use crate::resolve::{DEFAULT_NODENAME, non_default_serial};
use crate::store::{StoreError, load_json, save_json_atomically};
use addr::TargetAddr;
use ffx_config::EnvironmentContext;
use ffx_config::keys::REGISTERED_TARGETS_CONFIG;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

type Result<T> = std::result::Result<T, RegistryError>;

/// Errors returned when reading or writing the registered targets file.
#[derive(Debug, Error)]
pub enum RegistryError {
    #[error(transparent)]
    Store(#[from] StoreError),

    #[error("could not get shared_data path: {0}")]
    SharedData(String),
}

/// Minimal target device record stored in `$SHARED_DATA/targets.json`.
///
/// This record stores only the fields necessary for resolving symbolic target queries
/// (`nodename`, `id`, and `address`) using a plain string transport address so
/// external test orchestrators can read or author the file directly.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredTarget {
    /// Target nodename, if known.
    #[serde(default)]
    pub nodename: Option<String>,
    /// Target identifier (hardware or virtual serial number), if known.
    #[serde(default)]
    pub id: Option<String>,
    /// Primary transport address for the target, formatted as a standard string.
    #[serde(
        serialize_with = "serialize_target_addr",
        deserialize_with = "deserialize_target_addr"
    )]
    pub address: TargetAddr,
}

impl RegisteredTarget {
    /// Constructs a [`RegisteredTarget`] from a [`TargetInfo`] if it is in a connectable
    /// state and has at least one transport address, selecting the highest-priority address.
    pub fn from_target_info(info: &TargetInfo) -> Option<Self> {
        if !matches!(info.target_state, TargetState::Product | TargetState::Unknown) {
            return None;
        }
        let address = info.addresses.iter().cloned().min_by(TargetAddr::compare_by_priority)?;
        // Empty or default placeholder identities identify nothing, so they are left out.
        let nodename = info.nodename.clone().filter(|v| !v.is_empty() && v != DEFAULT_NODENAME);
        let id = non_default_serial(info.serial_number.as_deref()).map(str::to_owned);
        Some(Self { nodename, id, address })
    }
}

impl From<RegisteredTarget> for TargetInfo {
    fn from(registered: RegisteredTarget) -> Self {
        Self {
            nodename: registered.nodename,
            addresses: vec![registered.address],
            target_state: TargetState::Product,
            serial_number: registered.id,
            ..Default::default()
        }
    }
}

// An entry of the registered targets file with its address kept as written. `upsert` works
// on these so that the entries it doesn't change are never parsed: parsing a scoped
// link-local address checks the host's current network interfaces, which may no longer
// include that entry's interface. Comparing the written form also treats an SSH address's
// port 22 and an unspecified port as the same.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct RegistryRecord {
    #[serde(default)]
    nodename: Option<String>,
    #[serde(default)]
    id: Option<String>,
    address: String,
}

impl From<&RegisteredTarget> for RegistryRecord {
    fn from(target: &RegisteredTarget) -> Self {
        Self {
            nodename: target.nodename.clone(),
            id: target.id.clone(),
            address: target.address.optional_port_str(),
        }
    }
}

// Serializes a TargetAddr value as its standard string representation.
fn serialize_target_addr<S>(
    address: &TargetAddr,
    serializer: S,
) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    address.optional_port_str().serialize(serializer)
}

// Deserializes a target address string into a TargetAddr value.
fn deserialize_target_addr<'de, D>(deserializer: D) -> std::result::Result<TargetAddr, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer)?.parse().map_err(serde::de::Error::custom)
}

/// Returns the path to the registered targets file (`target.registered_targets`,
/// which defaults to `$SHARED_DATA/targets.json`) for the given environment context.
///
/// # Errors
///
/// Returns [`RegistryError::SharedData`] if the configuration path cannot be resolved
/// (such as in strict mode when neither `-c shared_data=<dir>` nor
/// `-c target.registered_targets=<path>` is specified).
pub fn targets_file_path(context: &EnvironmentContext) -> Result<PathBuf> {
    let path = context
        .get::<PathBuf, _>(REGISTERED_TARGETS_CONFIG)
        .map_err(|e| RegistryError::SharedData(e.to_string()))?;
    // An empty `shared_data` would put `$SHARED_DATA/targets.json` at the filesystem root.
    let shared_data_empty =
        context.get_shared_data_path().is_ok_and(|dir| dir.as_os_str().is_empty());
    if shared_data_empty || path.as_os_str().is_empty() {
        return Err(RegistryError::SharedData(format!(
            "`shared_data` and `{REGISTERED_TARGETS_CONFIG}` must not be empty"
        )));
    }
    Ok(path)
}

/// Atomically writes discovered connectable targets to `$SHARED_DATA/targets.json`
/// and returns the absolute path of the written file.
///
/// # Errors
///
/// Returns an error if the `shared_data` directory cannot be resolved or if writing and
/// persisting the file fails.
pub fn register_targets(
    context: &EnvironmentContext,
    infos: &[TargetInfo],
) -> std::result::Result<PathBuf, crate::FfxTargetCrateError> {
    let targets_file = prepare_targets_file(context)?;
    let registered: Vec<RegisteredTarget> =
        infos.iter().filter_map(RegisteredTarget::from_target_info).collect();
    save_json_atomically(&registered, &targets_file).map_err(RegistryError::from)?;
    Ok(targets_file)
}

/// Merges one target into `$SHARED_DATA/targets.json`, creating the file if needed.
/// Entries are never removed.
///
/// The target matches every entry with its serial number, and the only entry with its
/// nodename when one of the two has no serial number. A nodename does not match if an entry
/// with the target's serial number has a different nodename, since the target was renamed.
/// All matching entries are merged into one, which takes the target's address, keeps any
/// nodename or serial number the target lacks, and replaces the first match. A target that
/// matches nothing is added. This is the rule botanist's ffxutil uses.
///
/// Returns the entry if the file changed, or `None` if it already held this entry or the
/// target can't be registered (it isn't in Product mode, or it has no address).
///
/// # Errors
///
/// Returns an error if the `shared_data` directory cannot be resolved, or if the existing
/// file cannot be read or the new one cannot be written.
pub fn upsert_registered_target(
    context: &EnvironmentContext,
    info: &TargetInfo,
) -> std::result::Result<Option<RegisteredTarget>, crate::FfxTargetCrateError> {
    let Some(target) = RegisteredTarget::from_target_info(info) else {
        return Ok(None);
    };
    let targets_file = prepare_targets_file(context)?;
    let mut records: Vec<RegistryRecord> = match load_json(&targets_file) {
        Ok(records) => records,
        Err(err) if err.is_not_found() => Vec::new(),
        Err(err) => return Err(RegistryError::from(err).into()),
    };
    let Some(merged) = upsert(&mut records, RegistryRecord::from(&target)) else {
        return Ok(None);
    };
    save_json_atomically(&records, &targets_file).map_err(RegistryError::from)?;
    Ok(Some(RegisteredTarget { nodename: merged.nodename, id: merged.id, address: target.address }))
}

// Merges `target` into `registered` as described for `upsert_registered_target`. Returns the
// new or updated entry, or `None` if nothing changed.
fn upsert(registered: &mut Vec<RegistryRecord>, target: RegistryRecord) -> Option<RegistryRecord> {
    // Several targets (such as emulators) can share a nodename, so a nodename identifies an
    // entry only if exactly one entry has it.
    let name_unique = target.nodename.as_ref().is_some_and(|nodename| {
        let same_name =
            registered.iter().filter(|entry| entry.nodename.as_ref() == Some(nodename)).count();
        let renamed = target.id.is_some()
            && registered.iter().any(|entry| {
                entry.id == target.id
                    && entry.nodename.is_some()
                    && entry.nodename != target.nodename
            });
        same_name == 1 && !renamed
    });
    let matches = |entry: &RegistryRecord| {
        let id_match = target.id.is_some() && entry.id == target.id;
        let name_match = name_unique
            && entry.nodename == target.nodename
            && (target.id.is_none() || entry.id.is_none());
        id_match || name_match
    };
    let Some(index) = registered.iter().position(matches) else {
        registered.push(target.clone());
        return Some(target);
    };
    let (matched, rest): (Vec<_>, Vec<_>) =
        std::mem::take(registered).into_iter().partition(matches);
    let merged = matched.iter().fold(target, |merged, entry| RegistryRecord {
        nodename: merged.nodename.or_else(|| entry.nodename.clone()),
        id: merged.id.or_else(|| entry.id.clone()),
        address: merged.address,
    });
    let unchanged = matched == [merged.clone()];
    *registered = rest;
    registered.insert(index, merged.clone());
    (!unchanged).then_some(merged)
}

// Returns the absolute path of the registered targets file, creating its directory.
fn prepare_targets_file(context: &EnvironmentContext) -> Result<PathBuf> {
    let raw_path = targets_file_path(context)?;
    let targets_file = std::path::absolute(&raw_path)
        .map_err(|err| StoreError::CreateFile { path: raw_path, err })?;
    let Some(dir) = targets_file.parent() else {
        return Err(StoreError::BadLocation { path: targets_file }.into());
    };
    fs::create_dir_all(dir)
        .map_err(|err| StoreError::CreateFile { path: targets_file.clone(), err })?;
    Ok(targets_file)
}

// Loads registered targets from `$SHARED_DATA/targets.json` and converts them into TargetInfo records.
pub(crate) fn load_registered_targets(path: &Path) -> Result<Vec<TargetInfo>> {
    let registered: Vec<RegisteredTarget> = load_json(path)?;
    Ok(registered.into_iter().map(TargetInfo::from).collect())
}

/// Loads registered targets from the configured registered-targets file if configured and present,
/// returning `Ok(None)` when unconfigured or the file does not exist.
pub fn registered_targets(
    context: &EnvironmentContext,
) -> Result<Option<(PathBuf, Vec<TargetInfo>)>> {
    let path = match targets_file_path(context) {
        Ok(path) => path,
        Err(RegistryError::SharedData(_)) => return Ok(None),
        Err(err) => return Err(err),
    };
    match load_registered_targets(&path) {
        Ok(infos) => Ok(Some((path, infos))),
        Err(RegistryError::Store(err)) if err.is_not_found() => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffx_config::environment::ExecutableKind;
    use pretty_assertions::assert_eq;
    use tempfile::tempdir;

    #[fuchsia::test]
    async fn test_register_and_load_registered_targets() {
        let dir = tempdir().unwrap();
        let shared_dir = dir.path().join("shared");
        let test_env = ffx_config::test_env()
            .runtime_config("shared_data", shared_dir.to_str().unwrap())
            .build()
            .unwrap();

        let addr_v4: TargetAddr = "192.168.1.50:8022".parse().unwrap();
        let product_info = TargetInfo {
            nodename: Some("fuchsia-node".to_string()),
            serial_number: Some("04012C12D45E".to_string()),
            addresses: vec![addr_v4.clone(), TargetAddr::UsbCtx(3)],
            target_state: TargetState::Product,
            ..Default::default()
        };
        let fastboot_info = TargetInfo {
            nodename: Some("fastboot-node".to_string()),
            serial_number: Some("FB123".to_string()),
            addresses: vec![addr_v4],
            target_state: TargetState::Fastboot,
            ..Default::default()
        };

        register_targets(&test_env.context, &[product_info, fastboot_info]).unwrap();

        let targets_file = targets_file_path(&test_env.context).unwrap();
        assert_eq!(targets_file, shared_dir.join("targets.json"));
        let loaded = load_registered_targets(&targets_file).unwrap();
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].nodename.as_deref(), Some("fuchsia-node"));
        assert_eq!(loaded[0].serial_number.as_deref(), Some("04012C12D45E"));
        assert_eq!(loaded[0].addresses, vec![TargetAddr::UsbCtx(3)]);
        assert_eq!(loaded[0].target_state, TargetState::Product);
    }

    fn entry(nodename: Option<&str>, id: Option<&str>, address: &str) -> RegisteredTarget {
        RegisteredTarget {
            nodename: nodename.map(str::to_string),
            id: id.map(str::to_string),
            address: address.parse().unwrap(),
        }
    }

    fn record(nodename: Option<&str>, id: Option<&str>, address: &str) -> RegistryRecord {
        RegistryRecord {
            nodename: nodename.map(str::to_string),
            id: id.map(str::to_string),
            address: address.to_string(),
        }
    }

    #[fuchsia::test]
    fn test_upsert_matches_by_serial_and_keeps_known_fields() {
        let mut registered = vec![
            record(Some("a"), Some("SERIAL-A"), "127.0.0.1:8022"),
            record(Some("b"), Some("SERIAL-B"), "127.0.0.1:8023"),
        ];

        // A sighting without a nodename keeps the registered one.
        let changed = upsert(&mut registered, record(None, Some("SERIAL-B"), "usb:cid:3"));

        assert_eq!(changed, Some(record(Some("b"), Some("SERIAL-B"), "usb:cid:3")));
        assert_eq!(
            registered,
            vec![
                record(Some("a"), Some("SERIAL-A"), "127.0.0.1:8022"),
                record(Some("b"), Some("SERIAL-B"), "usb:cid:3"),
            ]
        );
    }

    #[fuchsia::test]
    fn test_upsert_same_entry_changes_nothing() {
        let mut registered = vec![record(Some("a"), Some("SERIAL-A"), "127.0.0.1:8022")];

        let changed =
            upsert(&mut registered, record(Some("a"), Some("SERIAL-A"), "127.0.0.1:8022"));

        assert_eq!(changed, None);
        assert_eq!(registered.len(), 1);
    }

    #[fuchsia::test]
    fn test_upsert_matches_unique_nodename_when_a_serial_is_missing() {
        let mut registered = vec![record(Some("a"), None, "127.0.0.1:8022")];

        let changed =
            upsert(&mut registered, record(Some("a"), Some("SERIAL-A"), "127.0.0.1:9000"));

        assert_eq!(changed, Some(record(Some("a"), Some("SERIAL-A"), "127.0.0.1:9000")));
        assert_eq!(registered.len(), 1);
    }

    #[fuchsia::test]
    fn test_upsert_adds_instead_of_merging_distinct_targets() {
        // Same nodename, different serial numbers: two emulators.
        let mut registered = vec![record(Some("emu"), Some("EM-1"), "127.0.0.1:8022")];
        upsert(&mut registered, record(Some("emu"), Some("EM-2"), "127.0.0.1:8023"));
        assert_eq!(registered.len(), 2);

        // A nodename shared by two entries identifies neither.
        upsert(&mut registered, record(Some("emu"), None, "127.0.0.1:8024"));
        assert_eq!(registered.len(), 3);
    }

    #[fuchsia::test]
    fn test_upsert_merges_every_matching_record() {
        let mut registered = vec![
            record(Some("other"), Some("SERIAL-X"), "127.0.0.1:8021"),
            record(None, Some("SERIAL-A"), "127.0.0.1:8022"),
            record(Some("a"), None, "127.0.0.1:8023"),
        ];

        let changed = upsert(&mut registered, record(Some("a"), Some("SERIAL-A"), "usb:cid:3"));

        assert_eq!(changed, Some(record(Some("a"), Some("SERIAL-A"), "usb:cid:3")));
        assert_eq!(
            registered,
            vec![
                record(Some("other"), Some("SERIAL-X"), "127.0.0.1:8021"),
                record(Some("a"), Some("SERIAL-A"), "usb:cid:3"),
            ]
        );
    }

    #[fuchsia::test]
    fn test_upsert_ignores_nodename_of_renamed_target() {
        let mut registered = vec![
            record(Some("old"), Some("SERIAL-A"), "127.0.0.1:8022"),
            record(Some("new"), None, "127.0.0.1:8023"),
        ];

        upsert(&mut registered, record(Some("new"), Some("SERIAL-A"), "127.0.0.1:9000"));

        assert_eq!(
            registered,
            vec![
                record(Some("new"), Some("SERIAL-A"), "127.0.0.1:9000"),
                record(Some("new"), None, "127.0.0.1:8023"),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_upsert_registered_target_writes_file_and_never_removes() {
        let dir = tempdir().unwrap();
        let test_env = ffx_config::test_env()
            .runtime_config("shared_data", dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let targets_file = targets_file_path(&test_env.context).unwrap();
        let product = |serial: &str, addr: &str| TargetInfo {
            nodename: Some("node".to_string()),
            serial_number: Some(serial.to_string()),
            addresses: vec![addr.parse().unwrap()],
            target_state: TargetState::Product,
            ..Default::default()
        };

        // The file doesn't exist yet.
        let first = upsert_registered_target(&test_env.context, &product("S1", "127.0.0.1:8022"));
        let second = upsert_registered_target(&test_env.context, &product("S2", "127.0.0.1:8023"));
        let moved = upsert_registered_target(&test_env.context, &product("S1", "127.0.0.1:9000"));
        let fastboot =
            TargetInfo { target_state: TargetState::Fastboot, ..product("S1", "127.0.0.1:1234") };
        let ignored = upsert_registered_target(&test_env.context, &fastboot);

        assert!(first.unwrap().is_some());
        assert!(second.unwrap().is_some());
        assert_eq!(moved.unwrap(), Some(entry(Some("node"), Some("S1"), "127.0.0.1:9000")));
        assert_eq!(ignored.unwrap(), None);
        let saved: Vec<RegisteredTarget> = load_json(&targets_file).unwrap();
        assert_eq!(
            saved,
            vec![
                entry(Some("node"), Some("S1"), "127.0.0.1:9000"),
                entry(Some("node"), Some("S2"), "127.0.0.1:8023"),
            ]
        );
    }

    #[fuchsia::test]
    async fn test_upsert_registered_target_keeps_written_addresses() {
        let dir = tempdir().unwrap();
        let test_env = ffx_config::test_env()
            .runtime_config("shared_data", dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let targets_file = targets_file_path(&test_env.context).unwrap();
        // The first entry's interface doesn't exist on this host, so its address can't be
        // parsed; the second is written without its SSH port.
        let written = vec![
            record(Some("gone"), Some("S0"), "fe80::1%no-such-interface0"),
            record(Some("node"), Some("S1"), "192.168.1.50"),
        ];
        save_json_atomically(&written, &targets_file).unwrap();
        let product = |serial: &str, addr: &str| TargetInfo {
            nodename: Some("node".to_string()),
            serial_number: Some(serial.to_string()),
            addresses: vec![addr.parse().unwrap()],
            target_state: TargetState::Product,
            ..Default::default()
        };

        let same = upsert_registered_target(&test_env.context, &product("S1", "192.168.1.50:22"));
        let added = upsert_registered_target(&test_env.context, &product("S2", "127.0.0.1:8022"));

        assert_eq!(same.unwrap(), None);
        assert!(added.unwrap().is_some());
        let saved: Vec<RegistryRecord> = load_json(&targets_file).unwrap();
        assert_eq!(saved[..2], written[..]);
        assert_eq!(saved.len(), 3);
    }

    #[fuchsia::test]
    fn test_load_registered_targets_minimal_infra_json() {
        let dir = tempdir().unwrap();
        let targets_file = dir.path().join("targets.json");
        let raw_json = r#"[
            {
                "id": "04012C12D45E",
                "address": "192.168.1.50:22"
            },
            {
                "nodename": "only-name",
                "address": "10.0.0.2"
            },
            {
                "id": "USB_DEV",
                "address": "usb:cid:4"
            }
        ]"#;
        fs::write(&targets_file, raw_json).unwrap();

        let loaded = load_registered_targets(&targets_file).unwrap();
        assert_eq!(loaded.len(), 3);
        assert_eq!(loaded[0].nodename, None);
        assert_eq!(loaded[0].serial_number.as_deref(), Some("04012C12D45E"));
        assert_eq!(loaded[0].addresses, vec!["192.168.1.50:22".parse::<TargetAddr>().unwrap()]);
        assert_eq!(loaded[1].nodename.as_deref(), Some("only-name"));
        assert_eq!(loaded[1].serial_number, None);
        assert_eq!(loaded[1].addresses, vec!["10.0.0.2:0".parse::<TargetAddr>().unwrap()]);
        assert_eq!(loaded[2].serial_number.as_deref(), Some("USB_DEV"));
        assert_eq!(loaded[2].addresses, vec![TargetAddr::UsbCtx(4)]);
    }

    #[fuchsia::test]
    async fn test_targets_file_path_strict_and_custom_config() {
        let strict_ctx =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        assert!(matches!(targets_file_path(&strict_ctx), Err(RegistryError::SharedData(_))));

        let config_map = [("shared_data".to_owned(), serde_json::json!("/tmp/strict_shared"))]
            .into_iter()
            .collect();
        let context_with_sd = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();
        assert_eq!(
            targets_file_path(&context_with_sd).unwrap(),
            PathBuf::from("/tmp/strict_shared/targets.json")
        );

        let custom_map = [(
            "target".to_owned(),
            serde_json::json!({"registered_targets": "/tmp/custom/my_targets.json"}),
        )]
        .into_iter()
        .collect();
        let context_with_custom =
            EnvironmentContext::strict(ExecutableKind::Test, custom_map).unwrap();
        assert_eq!(
            targets_file_path(&context_with_custom).unwrap(),
            PathBuf::from("/tmp/custom/my_targets.json")
        );
    }

    #[fuchsia::test]
    async fn test_targets_file_path_rejects_empty_paths() {
        for config in [
            serde_json::json!({"shared_data": ""}),
            serde_json::json!({"shared_data": "/tmp/s", "target": {"registered_targets": ""}}),
        ] {
            let config_map = config.as_object().unwrap().clone().into_iter().collect();
            let context = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();
            assert!(matches!(targets_file_path(&context), Err(RegistryError::SharedData(_))));
        }
    }

    #[fuchsia::test]
    fn test_from_target_info_drops_empty_and_default_identities() {
        for (nodename, serial) in [
            (Some(String::new()), Some(String::new())),
            (Some(DEFAULT_NODENAME.to_string()), Some("fuchsia-default-serial-number".to_string())),
        ] {
            let info = TargetInfo {
                nodename,
                serial_number: serial,
                addresses: vec!["127.0.0.1:8022".parse().unwrap()],
                target_state: TargetState::Product,
                ..Default::default()
            };

            let target = RegisteredTarget::from_target_info(&info).unwrap();

            assert_eq!((target.nodename, target.id), (None, None));
        }
    }

    #[fuchsia::test]
    async fn test_registered_targets_lookup() {
        let strict_unconfigured =
            EnvironmentContext::strict(ExecutableKind::Test, ffx_config::ConfigMap::new()).unwrap();
        assert_eq!(registered_targets(&strict_unconfigured).unwrap(), None);

        let dir = tempdir().unwrap();
        let shared_dir = dir.path().join("shared");
        std::fs::create_dir_all(&shared_dir).unwrap();
        let config_map = [("shared_data".to_owned(), serde_json::json!(shared_dir.clone()))]
            .into_iter()
            .collect();
        let strict_ctx = EnvironmentContext::strict(ExecutableKind::Test, config_map).unwrap();

        assert_eq!(registered_targets(&strict_ctx).unwrap(), None);

        let targets_path = shared_dir.join("targets.json");
        std::fs::write(&targets_path, r#"[{"id":"SER123","address":"usb:cid:7"}]"#).unwrap();
        let (path, infos) = registered_targets(&strict_ctx).unwrap().unwrap();
        assert_eq!(path, targets_path);
        assert_eq!(infos.len(), 1);
        assert_eq!(infos[0].serial_number.as_deref(), Some("SER123"));
        assert_eq!(infos[0].addresses, vec![TargetAddr::UsbCtx(7)]);

        std::fs::write(&targets_path, "not valid json").unwrap();
        assert!(registered_targets(&strict_ctx).is_err());
    }
}
