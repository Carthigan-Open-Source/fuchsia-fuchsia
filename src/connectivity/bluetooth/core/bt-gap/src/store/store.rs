// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use fidl::endpoints::create_proxy;
use fidl_fuchsia_stash::{
    GetIteratorMarker, KeyValue, SecureStoreMarker, StoreAccessorMarker, StoreAccessorProxy, Value,
};
use fuchsia_bluetooth::inspect::Inspectable;
use fuchsia_bluetooth::types::{Address, BondingData, HostData, PeerId};
use fuchsia_sync::Mutex;
use log::{error, info, warn};
use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::store::keys::{BONDING_DATA_PREFIX, HOST_DATA_PREFIX, host_id_from_key};
use crate::store::serde::{BondingDataDeserializer, HostDataDeserializer, PersistentStorageData};

/// Default path in isolated persistent storage where bt-gap persists host and bonding data.
const DEFAULT_STORAGE_PATH: &str = "/data/bt-gap-storage.json";

/// Persistent store for Bluetooth host identity and peer bonding data, backed by
/// `/data/bt-gap-storage.json`. Updates are serialized via an internal mutex and written
/// atomically to disk.
#[derive(Clone, Debug)]
pub struct Store(Arc<Mutex<StoreState>>);

#[derive(Debug)]
struct StoreState {
    /// Path to the persistent JSON file on disk, or `None` for an in-memory mock store.
    path: Option<PathBuf>,

    /// In-memory state of the bonding data store. Each entry is hierarchically indexed by a
    /// local Bluetooth host identity and the peer ID.
    bonding_data: HashMap<Address, HashMap<PeerId, Inspectable<BondingData>>>,

    /// Persisted data for a particular local Bluetooth host, indexed by local Bluetooth host
    /// identity.
    host_data: HashMap<Address, HostData>,

    /// Handle to inspect data
    inspect: fuchsia_inspect::Node,
}

impl Store {
    fn from_parts(
        path: Option<PathBuf>,
        host_data: HashMap<Address, HostData>,
        bonds: Vec<BondingData>,
        inspect: fuchsia_inspect::Node,
    ) -> Store {
        let mut bonding_data = HashMap::new();
        insert_inspectable_bonds(&mut bonding_data, &inspect, bonds);
        Store(Arc::new(Mutex::new(StoreState { path, bonding_data, host_data, inspect })))
    }

    fn from_path(path: PathBuf, inspect: fuchsia_inspect::Node) -> Result<Store, Error> {
        let bytes = std::fs::read(&path)?;
        let data = PersistentStorageData::from_json_bytes(&bytes)?;
        let (bonds, had_duplicates) = deduplicate_bonds(data.bonds)?;
        if had_duplicates {
            write_to_disk(&path, &data.host_data, &bonds)?;
        }
        Ok(Store::from_parts(Some(path), data.host_data, bonds, inspect))
    }

    async fn from_stash(
        path: PathBuf,
        stash: Stash,
        inspect: fuchsia_inspect::Node,
    ) -> Result<Store, Error> {
        let raw_bonds = stash.load_bonds().await?;
        let (bonds, _had_duplicates) = deduplicate_bonds(raw_bonds)?;
        let host_data = stash.load_host_data().await?;
        write_to_disk(&path, &host_data, &bonds)?;
        Ok(Store::from_parts(Some(path), host_data, bonds, inspect))
    }

    pub fn store_bond(&self, bond: BondingData) -> Result<(), Error> {
        self.store_bonds(vec![bond])
    }

    /// Updates the bonding data for the given devices. Creates a new entry if one matching a
    /// device does not exist.
    pub fn store_bonds(&self, bonds: Vec<BondingData>) -> Result<(), Error> {
        let mut state = self.0.lock();
        let mut staged_bonds: HashMap<(Address, PeerId), BondingData> = state
            .bonding_data
            .iter()
            .flat_map(|(local_addr, peers)| {
                peers.iter().map(move |(peer_id, bond)| ((*local_addr, *peer_id), (**bond).clone()))
            })
            .collect();
        for bond in &bonds {
            info!("storing bond (id: {})", bond.identifier);
            let _ = staged_bonds.insert((bond.local_address, bond.identifier), bond.clone());
        }
        if let Some(path) = &state.path {
            write_to_disk(path, &state.host_data, staged_bonds.values())?;
        }

        let state = &mut *state;
        insert_inspectable_bonds(&mut state.bonding_data, &state.inspect, bonds);
        Ok(())
    }

    /// Returns the bonding data entries for the local adapter with the given `local_address`.
    /// Returns `None` if no such data exists.
    pub fn list_bonds(&self, local_address: &Address) -> Option<Vec<BondingData>> {
        let state = self.0.lock();
        Some(
            state
                .bonding_data
                .get(local_address)?
                .values()
                .map(|bd| -> BondingData { (*bd).clone() })
                .collect(),
        )
    }

    /// Removes persisted bond for a peer and removes its information from any adapters that have
    /// it. Returns an error for failures but not if the peer isn't found.
    pub fn rm_peer(&self, peer_id: PeerId) -> Result<(), Error> {
        info!("rm_peer (id: {})", peer_id);

        let mut state = self.0.lock();
        if let Some(path) = &state.path {
            let remaining_bonds = state
                .bonding_data
                .values()
                .flat_map(|peers| peers.values())
                .filter(|bond| bond.identifier != peer_id)
                .map(|bond| &**bond);
            write_to_disk(path, &state.host_data, remaining_bonds)?;
        }

        // Delete peer from memory cache of all adapters and prune empty adapter maps.
        state.bonding_data.retain(|_, m| {
            let _ = m.remove(&peer_id);
            !m.is_empty()
        });
        Ok(())
    }

    /// Returns the local host data for the given `local_address`.
    pub fn get_host_data(&self, local_address: &Address) -> Option<HostData> {
        self.0.lock().host_data.get(local_address).cloned()
    }

    /// Updates the host data for the host with the given identity address.
    pub fn store_host_data(&self, local_addr: &Address, data: HostData) -> Result<(), Error> {
        info!("store_host_data (local address: {})", local_addr);

        let mut state = self.0.lock();
        if let Some(path) = &state.path {
            let mut staged_hosts = state.host_data.clone();
            let _ = staged_hosts.insert(*local_addr, data.clone());
            let current_bonds =
                state.bonding_data.values().flat_map(|peers| peers.values()).map(|bond| &**bond);
            write_to_disk(path, &staged_hosts, current_bonds)?;
        }

        // Update the in memory cache.
        let _ = state.host_data.insert(*local_addr, data);
        Ok(())
    }

    #[cfg(test)]
    pub fn in_memory_mock() -> Store {
        Store::from_parts(None, HashMap::new(), Vec::new(), fuchsia_inspect::Node::default())
    }
}

/// Atomically writes `host_data` and `bonds` to `path` via a temporary file and rename.
fn write_to_disk<'a>(
    path: &Path,
    host_data: &'a HashMap<Address, HostData>,
    bonds: impl IntoIterator<Item = &'a BondingData>,
) -> Result<(), Error> {
    let bytes = PersistentStorageData::to_json_bytes(host_data, bonds)?;
    let tmp_path = path.with_extension("json.tmp");
    let mut file = File::create(&tmp_path)?;
    file.write_all(&bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp_path, path)?;
    Ok(())
}

fn bond_inspect_identifier(peer_id: PeerId) -> String {
    format!("bond {}", peer_id)
}

/// Returns the PeerId of an existing bond in `host_bonds` that has the same peer address as `bond`
/// but a different PeerId, if one exists.
fn find_bond_with_same_address(
    host_bonds: &HashMap<PeerId, Inspectable<BondingData>>,
    bond: &BondingData,
) -> Option<PeerId> {
    host_bonds
        .values()
        .find(|existing| existing.identifier != bond.identifier && existing.address == bond.address)
        .map(|existing| existing.identifier)
}

fn insert_inspectable_bonds(
    data: &mut HashMap<Address, HashMap<PeerId, Inspectable<BondingData>>>,
    inspect: &fuchsia_inspect::Node,
    bonds: Vec<BondingData>,
) {
    for bond in bonds {
        let (local_address, identifier) = (bond.local_address, bond.identifier);
        // Update the in memory cache.
        let host_bonds = data.entry(local_address).or_insert(HashMap::new());
        if let Some(existing_id) = find_bond_with_same_address(host_bonds, &bond) {
            warn!(
                "Bond for peer {} has the same address ({}) as existing bond for peer {} \
                 (local adapter {})",
                identifier, bond.address, existing_id, local_address
            );
        }
        let node = inspect.create_child(bond_inspect_identifier(identifier));
        let bond = Inspectable::new(bond, node);
        if host_bonds.insert(identifier, bond).is_some() {
            info!("Updated bond for peer {} (local adapter {})", identifier, local_address);
        }
    }
}

/// Returns true if the underlying data in `lhs` is equivalent to `rhs`, aside from the
/// PeerId field, which is a Fuchsia-specific concept.
fn is_duplicate_bond(lhs: &BondingData, rhs: &BondingData) -> bool {
    let rhs_with_lhs_id = BondingData { identifier: lhs.identifier.clone(), ..rhs.clone() };
    *lhs == rhs_with_lhs_id
}

/// Deduplicates bonds that share the same `(local_address, address)` and identical security
/// data under different `PeerId`s, or returns an error if distinct bonds exist for the same
/// address pair.
fn deduplicate_bonds(raw_bonds: Vec<BondingData>) -> Result<(Vec<BondingData>, bool), Error> {
    let mut seen_addresses: HashMap<(Address, Address), Vec<BondingData>> = HashMap::new();
    for bond in raw_bonds {
        seen_addresses.entry((bond.local_address, bond.address)).or_default().push(bond);
    }
    let mut bonds_to_store = Vec::new();
    let mut had_duplicates = false;
    for mut bonds in seen_addresses.into_values() {
        let last = bonds.pop().ok_or_else(|| format_err!("unexpected empty bond list"))?;
        // Generally, Fuchsia disallows restoration of multiple BondingDatas from the same local
        // address to the same peer address. However, some system bootstrap flows cause the same
        // underlying bond (i.e. security keys + local-peer address tuple) to be restored more
        // than once under different Peer IDs. To be resilient to this flow, we deduplicate
        // bonds which differ only in their PeerId from the Store as a special case.
        if !bonds.iter().fold(true, |accum, b| accum && is_duplicate_bond(b, &last)) {
            return Err(format_err!(
                "multiple distinct bonds found for peer address {:?}, failing to load",
                last.address
            ));
        }
        for bond in bonds {
            info!("removing duplicate bond for peer id {:?} from store", bond.identifier);
            had_duplicates = true;
        }
        bonds_to_store.push(last);
    }
    Ok((bonds_to_store, had_duplicates))
}

/// Read-only handle to legacy `fuchsia.stash.SecureStore` data used for one-time migration.
struct Stash(StoreAccessorProxy);

impl Stash {
    fn connect(component_id: &str) -> Result<Self, Error> {
        let stash_svc = fuchsia_component::client::connect_to_protocol::<SecureStoreMarker>()?;
        stash_svc.identify(component_id)?;

        let (proxy, server_end) = create_proxy::<StoreAccessorMarker>();
        stash_svc.create_accessor(true, server_end)?;
        Ok(Self(proxy))
    }

    async fn iter_prefix(&self, prefix: &str) -> Result<Vec<KeyValue>, Error> {
        let (iter, server_end) = create_proxy::<GetIteratorMarker>();
        self.0.get_prefix(prefix, server_end)?;

        let mut entries = Vec::new();
        loop {
            let next = iter.get_next().await?;
            if next.is_empty() {
                break;
            }
            entries.extend(next);
        }
        Ok(entries)
    }

    async fn load_bonds(&self) -> Result<Vec<BondingData>, Error> {
        let mut raw_bonds = Vec::new();
        for key_value in self.iter_prefix(BONDING_DATA_PREFIX).await? {
            let bond = if let Value::Stringval(json) = key_value.val {
                BondingDataDeserializer::from_json(&json)
            } else {
                error!("stash malformed: bonding data should be a string");
                Err(format_err!("failed to initialize stash"))
            }?;
            raw_bonds.push(bond);
        }
        Ok(raw_bonds)
    }

    async fn load_host_data(&self) -> Result<HashMap<Address, HostData>, Error> {
        let mut host_data_map = HashMap::new();
        for key_value in self.iter_prefix(HOST_DATA_PREFIX).await? {
            let host_address = host_id_from_key(&key_value.key)?;
            let host_address = Address::public_from_str(&host_address)?;
            if let Value::Stringval(json) = key_value.val {
                let host_data = HostDataDeserializer::from_json(&json)?;
                if host_data_map.insert(host_address, host_data.into()).is_some() {
                    warn!("Replaced host data for {} while loading", host_address);
                }
            } else {
                error!("stash malformed: host data should be a string");
                return Err(format_err!("failed to initialize stash"));
            }
        }
        Ok(host_data_map)
    }
}

/// Initializes a `Store` backed by `/data/bt-gap-storage.json`, migrating from
/// `fuchsia.stash.SecureStore` (identified by `component_id`) if `/data/bt-gap-storage.json`
/// does not exist yet. `SecureStore` is opened read-only and left untouched.
pub async fn init_store(
    component_id: &str,
    inspect: fuchsia_inspect::Node,
) -> Result<Store, Error> {
    init_store_at(PathBuf::from(DEFAULT_STORAGE_PATH), || Stash::connect(component_id), inspect)
        .await
}

/// Initializes a `Store` backed by the file at `path`. If the file exists, it is the only source
/// of data and `connect_stash` is not called. Otherwise the data from the `Stash` returned by
/// `connect_stash` is migrated into a new file at `path`.
///
/// The legacy `SecureStore` entries are deliberately kept after migration as a rollback safety:
/// a build that predates the migration can still load them. As a result, updates made after the
/// migration (including removed bonds) are not reflected in `SecureStore`, and its entries stay
/// in place until the `SecureStore` dependency is removed.
async fn init_store_at(
    path: PathBuf,
    connect_stash: impl FnOnce() -> Result<Stash, Error>,
    inspect: fuchsia_inspect::Node,
) -> Result<Store, Error> {
    if path.try_exists()? {
        Store::from_path(path, inspect)
    } else {
        info!("Persistent storage file not found at {:?}; migrating from Stash", path);
        let stash = connect_stash()?;
        Store::from_stash(path, stash, inspect).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::hash::Hash;
    use fidl_fuchsia_bluetooth_sys::Key;
    use fuchsia_bluetooth::types::{BredrBondData, LeBondData, OneOrBoth};
    use fuchsia_component::client::connect_to_protocol;
    use fuchsia_inspect::DiagnosticsHierarchyGetter;
    use std::collections::HashSet;

    const TEST_INSPECT_ROOT: &str = "test";

    fn bonding_data_key(device_id: PeerId) -> String {
        format!("{}{}", BONDING_DATA_PREFIX, device_id)
    }

    fn test_storage_path(test_name: &str) -> PathBuf {
        let path = PathBuf::from(format!("/data/bt-gap-storage-{}.json", test_name));
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(path.with_extension("json.tmp"));
        path
    }

    // create_stash_accessor will create a new accessor to stash scoped under the given test name.
    // All preexisting data in stash under this identity is deleted before the accessor is
    // returned.
    async fn create_stash_accessor(test_name: &str) -> Result<StoreAccessorProxy, Error> {
        let stashserver = connect_to_protocol::<SecureStoreMarker>()?;

        // Identify
        stashserver.identify(&(BONDING_DATA_PREFIX.to_owned() + test_name))?;

        // Create an accessor
        let (acc, server_end) = create_proxy();
        stashserver.create_accessor(false, server_end)?;

        // Clear all data in stash under our identity
        acc.delete_prefix("")?;
        acc.flush().await?.map_err(|e| format_err!("Failed to flush to stash: {:?}", e))?;

        Ok(acc)
    }

    #[fuchsia::test]
    async fn new_store_succeeds_with_empty_values() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_succeeds_with_empty_values");

        let accessor = create_stash_accessor("new_store_succeeds_with_empty_values")
            .await
            .expect("failed to create StashAccessor");
        let store = Store::from_stash(path.clone(), Stash(accessor), inspect)
            .await
            .expect("expected Store to initialize");

        // The store should be initialized with no data and persist the initial empty file.
        {
            let state = store.0.lock();
            assert!(state.bonding_data.is_empty());
            assert!(state.host_data.is_empty());
        }
        assert!(path.exists());
    }

    #[fuchsia::test]
    async fn new_stash_fails_with_malformed_key_value_entry() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_stash_fails_with_malformed_key_value_entry");

        let accessor = create_stash_accessor("new_stash_fails_with_malformed_key_value_entry")
            .await
            .expect("failed to create StashAccessor");

        // Set a key/value that contains a non-string value.
        accessor
            .set_value("bonding-data:test1234", Value::Intval(5))
            .expect("failed to set a bonding data value");
        accessor
            .flush()
            .await
            .expect("failed to flush a bonding data value")
            .expect("failed to flush a bonding data value");

        // The store should fail to initialize and not write the backing file.
        assert!(Store::from_stash(path.clone(), Stash(accessor), inspect).await.is_err());
        assert!(!path.exists());
    }

    #[fuchsia::test]
    fn from_path_fails_when_missing() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("from_path_fails_when_missing");

        assert!(Store::from_path(path, inspect).is_err());
    }

    #[fuchsia::test]
    fn new_store_fails_with_malformed_json() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_fails_with_malformed_json");
        std::fs::write(&path, b"{0}").expect("failed to write malformed JSON file");

        assert!(Store::from_path(path, inspect).is_err());
    }

    #[fuchsia::test]
    async fn migration_from_stash_fails_with_malformed_json() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("migration_from_stash_fails_with_malformed_json");

        let accessor = create_stash_accessor("migration_from_stash_fails_with_malformed_json")
            .await
            .expect("failed to create StashAccessor");

        accessor
            .set_value("bonding-data:test1234", Value::Stringval("{0}".to_string()))
            .expect("failed to set a bonding data value");
        accessor
            .flush()
            .await
            .expect("failed to flush a bonding data value")
            .expect("failed to flush a bonding data value");

        assert!(Store::from_stash(path.clone(), Stash(accessor), inspect).await.is_err());
        assert!(!path.exists());
    }

    fn host_data_1() -> HostData {
        HostData {
            irk: Some(Key { value: [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16] }),
        }
    }

    fn host_data_2() -> HostData {
        HostData {
            irk: Some(Key { value: [16, 15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1] }),
        }
    }

    fn host_text_1() -> Value {
        Value::Stringval(
            "{\"irk\":{\"value\":[1,2,3,4,5,6,7,8,9,10,11,12,13,14,15,16]}}".to_string(),
        )
    }

    fn host_text_2() -> Value {
        Value::Stringval(
            "{\"irk\":{\"value\":[16,15,14,13,12,11,10,9,8,7,6,5,4,3,2,1]}}".to_string(),
        )
    }

    fn default_le_data() -> LeBondData {
        LeBondData {
            connection_parameters: None,
            services: vec![],
            peer_ltk: None,
            local_ltk: None,
            irk: None,
            csrk: None,
        }
    }

    fn bond_data_1() -> BondingData {
        BondingData {
            identifier: PeerId(1),
            address: Address::Random([3, 0, 0, 0, 0, 0]),
            local_address: Address::Public([1, 0, 0, 0, 0, 0]),
            name: Some("Test Device 1".to_string()),
            device_class: Some(fidl_fuchsia_bluetooth::DeviceClass { value: 42 }),
            data: OneOrBoth::Left(default_le_data()),
        }
    }
    fn bond_data_2() -> BondingData {
        BondingData {
            identifier: PeerId(2),
            address: Address::Random([4, 0, 0, 0, 0, 0]),
            local_address: Address::Public([1, 0, 0, 0, 0, 0]),
            name: Some("Test Device 2".to_string()),
            device_class: None,
            data: OneOrBoth::Left(default_le_data()),
        }
    }

    fn bond_data_3() -> BondingData {
        BondingData {
            identifier: PeerId(3),
            address: Address::Random([3, 0, 0, 0, 0, 0]),
            local_address: Address::Public([2, 0, 0, 0, 0, 0]),
            name: None,
            device_class: None,
            data: OneOrBoth::Left(default_le_data()),
        }
    }

    fn bond_data_4_dupes_3() -> BondingData {
        BondingData {
            identifier: PeerId(4),
            address: Address::Random([3, 0, 0, 0, 0, 0]),
            local_address: Address::Public([2, 0, 0, 0, 0, 0]),
            name: None,
            device_class: None,
            data: OneOrBoth::Left(default_le_data()),
        }
    }

    fn bond_data_5_same_addrs_3() -> BondingData {
        BondingData {
            identifier: PeerId(5),
            address: Address::Random([3, 0, 0, 0, 0, 0]),
            local_address: Address::Public([2, 0, 0, 0, 0, 0]),
            name: None,
            device_class: None,
            data: OneOrBoth::Right(BredrBondData {
                role_preference: None,
                link_key: None,
                services: vec![],
            }),
        }
    }

    #[rustfmt::skip]
    fn bond_entry_1() -> Value {
        Value::Stringval(
            "{\
                \"identifier\":1,\
                \"address\":{\
                    \"type\":\"random\",\
                    \"value\":[3,0,0,0,0,0]\
                },\
                \"hostAddress\":{\
                    \"type\":\"public\",\
                    \"value\":[1,0,0,0,0,0]\
                },\
                \"name\":\"Test Device 1\",\
                \"deviceClass\":{\
                    \"value\":42\
                },\
                \"le\":{\
                    \"connectionParameters\":null,\
                    \"peerLtk\":null,\
                    \"localLtk\":null,\
                    \"irk\":null,\
                    \"csrk\":null\
                },\
                \"bredr\":null\
            }"
            .to_string(),
        )
    }

    fn bond_entry_2() -> Value {
        Value::Stringval(
            r#"
            {
                "identifier": 2,
                "hostAddress": {
                    "type": "public",
                    "value": [1,0,0,0,0,0]
                },
                "address": {
                    "type": "random",
                    "value": [4,0,0,0,0,0]
                },
                "name": "Test Device 2",
                "le": {
                    "connectionParameters": null,
                    "peerLtk": null,
                    "localLtk": null,
                    "irk": null,
                    "csrk": null
                },
                "bredr": null
            }"#
            .to_string(),
        )
    }

    fn bond_entry_3() -> Value {
        Value::Stringval(
            r#"
            {
                "identifier": 3,
                "hostAddress": {
                    "type": "public",
                    "value": [2,0,0,0,0,0]
                },
                "address": {
                    "type": "random",
                    "value": [3,0,0,0,0,0]
                },
                "name": null,
                "le": {
                    "connectionParameters": null,
                    "peerLtk": null,
                    "localLtk": null,
                    "irk": null,
                    "csrk": null
                },
                "bredr": null
            }"#
            .to_string(),
        )
    }

    fn bond_entry_4_dupes_3() -> Value {
        Value::Stringval(
            r#"
            {
                "identifier": 4,
                "hostAddress": {
                    "type": "public",
                    "value": [2,0,0,0,0,0]
                },
                "address": {
                    "type": "random",
                    "value": [3,0,0,0,0,0]
                },
                "name": null,
                "le": {
                    "connectionParameters": null,
                    "peerLtk": null,
                    "localLtk": null,
                    "irk": null,
                    "csrk": null
                },
                "bredr": null
            }"#
            .to_string(),
        )
    }

    // This entry has the same hostAddress and address fields as entry 3, but populates the BR/EDR
    // bond data field instead of the LE bond data field.
    fn bond_entry_5_same_addrs_3() -> Value {
        Value::Stringval(
            r#"
            {
                "identifier": 5,
                "hostAddress": {
                    "type": "public",
                    "value": [2,0,0,0,0,0]
                },
                "address": {
                    "type": "random",
                    "value": [3,0,0,0,0,0]
                },
                "name": null,
                "le": null,
                "bredr": {
                    "rolePreference": null,
                    "services": [],
                    "linkKey": null
                }
            }"#
            .to_string(),
        )
    }

    fn read_disk_data(path: &Path) -> PersistentStorageData {
        let bytes = std::fs::read(path).expect("failed to read persistent storage file");
        PersistentStorageData::from_json_bytes(&bytes).expect("failed to parse storage JSON")
    }

    #[fuchsia::test]
    async fn migration_from_stash_succeeds_and_preserves_stash() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("migration_from_stash_succeeds_and_preserves_stash");

        let accessor = create_stash_accessor("migration_from_stash_succeeds_and_preserves_stash")
            .await
            .expect("failed to create StashAccessor");

        // Insert values into stash that contain bonding data and host data.
        accessor.set_value("bonding-data:1", bond_entry_1()).expect("failed to set value");
        accessor.set_value("bonding-data:2", bond_entry_2()).expect("failed to set value");
        accessor.set_value("bonding-data:3", bond_entry_3()).expect("failed to set value");
        accessor
            .set_value("host-data:00:00:00:00:00:01", host_text_1())
            .expect("failed to set value");
        accessor
            .set_value("host-data:00:00:00:00:00:02", host_text_2())
            .expect("failed to set value");
        accessor
            .flush()
            .await
            .expect("failed to flush a bonding data value")
            .expect("failed to flush a bonding data value");

        // Initializing when `path` does not exist migrates from Stash and writes `path`.
        let store = Store::from_stash(path.clone(), Stash(accessor.clone()), inspect)
            .await
            .expect("store failed to initialize");

        // Verify in-memory state.
        {
            let state = store.0.lock();
            assert_eq!(2, state.bonding_data.len());
            let local = state
                .bonding_data
                .get(&Address::Public([1, 0, 0, 0, 0, 0]))
                .expect("could not find local address entries");
            assert_eq!(2, local.len());
            assert_eq!(&bond_data_1(), &**local.get(&PeerId(1)).expect("could not find device"));
            assert_eq!(&bond_data_2(), &**local.get(&PeerId(2)).expect("could not find device"));

            let local = state
                .bonding_data
                .get(&Address::Public([2, 0, 0, 0, 0, 0]))
                .expect("could not find local address entries");
            assert_eq!(1, local.len());
            assert_eq!(&bond_data_3(), &**local.get(&PeerId(3)).expect("could not find device"));
            assert_eq!(
                Some(&host_data_1()),
                state.host_data.get(&Address::Public([1, 0, 0, 0, 0, 0]))
            );
            assert_eq!(
                Some(&host_data_2()),
                state.host_data.get(&Address::Public([2, 0, 0, 0, 0, 0]))
            );
        }

        // Verify Stash entries remain untouched after migration.
        let (iter, server_end) = create_proxy::<GetIteratorMarker>();
        accessor.get_prefix("", server_end).expect("failed to get prefix");
        assert_eq!(5, iter.get_next().await.unwrap().len());

        // Verify re-initializing at `path` loads directly from the file even if Stash has malformed
        // data.
        accessor
            .set_value("bonding-data:corrupt", Value::Intval(5))
            .expect("failed to set corrupt value");
        accessor.flush().await.unwrap().unwrap();
        let inspect_2 =
            fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let reloaded = Store::from_path(path, inspect_2)
            .expect("reloading from persistent file should succeed without reading Stash");
        let reloaded_state = reloaded.0.lock();
        assert_eq!(2, reloaded_state.bonding_data.len());
        assert_eq!(
            Some(&host_data_1()),
            reloaded_state.host_data.get(&Address::Public([1, 0, 0, 0, 0, 0]))
        );
    }

    #[fuchsia::test]
    async fn init_store_migrates_when_file_missing_then_loads_file() {
        let test_name = "init_store_migrates_when_file_missing_then_loads_file";
        let host_address = Address::Public([1, 0, 0, 0, 0, 0]);
        let path = test_storage_path(test_name);

        let accessor =
            create_stash_accessor(test_name).await.expect("failed to create StashAccessor");
        accessor.set_value("bonding-data:1", bond_entry_1()).expect("failed to set value");
        accessor
            .set_value("host-data:00:00:00:00:00:01", host_text_1())
            .expect("failed to set value");
        accessor.flush().await.expect("failed to flush").expect("failed to flush");

        // The file does not exist, so the store is migrated from Stash.
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let store = init_store_at(path.clone(), || Ok(Stash(accessor.clone())), inspect)
            .await
            .expect("store failed to initialize from Stash");
        assert!(path.exists());
        assert_eq!(Some(host_data_1()), store.get_host_data(&host_address));
        assert_eq!(Some(vec![bond_data_1()]), store.list_bonds(&host_address));

        // Diverge the file from Stash, which still holds the migrated entries.
        store.store_host_data(&host_address, host_data_2()).expect("failed to store host data");
        store.rm_peer(PeerId(1)).expect("failed to remove peer");
        drop(store);

        // The file exists, so it is loaded and Stash is not connected.
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let store = init_store_at(
            path,
            || Err(format_err!("Stash should not be used when the file exists")),
            inspect,
        )
        .await
        .expect("store failed to initialize from file");
        assert_eq!(Some(host_data_2()), store.get_host_data(&host_address));
        // The removed bond is not restored from Stash.
        assert_eq!(None, store.list_bonds(&host_address));
    }

    #[fuchsia::test]
    async fn init_store_fails_when_file_missing_and_stash_unavailable() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("init_store_fails_when_file_missing_and_stash_unavailable");

        let result =
            init_store_at(path.clone(), || Err(format_err!("Stash unavailable")), inspect).await;
        assert!(result.is_err());
        assert!(!path.exists());
    }

    #[fuchsia::test]
    fn failed_write_leaves_memory_unchanged() {
        let host_address = Address::Public([1, 0, 0, 0, 0, 0]);
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        // Writes fail because the parent directory does not exist.
        let path = PathBuf::from("/data/missing-directory/bt-gap-storage.json");
        let store = Store::from_parts(
            Some(path),
            HashMap::from([(host_address, host_data_1())]),
            vec![bond_data_1()],
            inspect,
        );

        assert!(store.store_bond(bond_data_2()).is_err());
        assert!(store.rm_peer(PeerId(1)).is_err());
        assert!(store.store_host_data(&host_address, host_data_2()).is_err());

        assert_eq!(Some(vec![bond_data_1()]), store.list_bonds(&host_address));
        assert_eq!(Some(host_data_1()), store.get_host_data(&host_address));
    }

    #[fuchsia::test]
    async fn new_store_filters_duplicate_bonds() {
        let inspector = fuchsia_inspect::Inspector::default();
        let inspect = inspector.root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_filters_duplicate_bonds");
        let accessor = create_stash_accessor("new_store_filters_duplicate_bonds")
            .await
            .expect("failed to create StashAccessor");

        let (id_3_key, id_4_key) = (
            bonding_data_key(bond_data_3().identifier),
            bonding_data_key(bond_data_4_dupes_3().identifier),
        );
        accessor.set_value(&id_3_key, bond_entry_3()).expect("failed to set value");
        accessor.set_value(&id_4_key, bond_entry_4_dupes_3()).expect("failed to set value");
        accessor
            .flush()
            .await
            .expect("failed to flush a bonding data value")
            .expect("failed to flush a bonding data value");

        let store = Store::from_stash(path.clone(), Stash(accessor), inspect)
            .await
            .expect("store failed to initialize");

        // Although we added two bond entries for local host address [2, 0, ...] with distinct peer
        // IDs, they use the same address, so they should be deduplicated in the store.
        {
            let state = store.0.lock();
            let local = state
                .bonding_data
                .get(&Address::Public([2, 0, 0, 0, 0, 0]))
                .expect("could not find local address entries");
            assert_eq!(1, local.len());
        }

        // The persistent file on disk should also contain only the deduplicated entry.
        let on_disk = read_disk_data(&path);
        assert_eq!(1, on_disk.bonds.len());

        // The inspect hierarchy should contain exactly one bond node, deduplicated from the two
        // in the original store.
        let inspect_hierarchy = inspector.get_diagnostics_hierarchy().await;
        let test_hierarchy =
            inspect_hierarchy.get_child(TEST_INSPECT_ROOT).expect("missing test hierarchy node");
        let bond_3_record =
            test_hierarchy.get_child(&bond_inspect_identifier(bond_data_3().identifier));
        let bond_4_record =
            test_hierarchy.get_child(&bond_inspect_identifier(bond_data_4_dupes_3().identifier));
        if bond_3_record.is_some() {
            assert!(
                !bond_4_record.is_some(),
                "expected one deduplicated bond in Inspect, found both"
            );
        } else {
            assert!(bond_4_record.is_some(), "expected one bond record in Inspect, found none");
        }
    }

    #[fuchsia::test]
    async fn new_store_fails_loading_same_addrs_different_bond() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_fails_loading_same_addrs_different_bond");

        let accessor = create_stash_accessor("new_store_fails_loading_same_addrs_different_bond")
            .await
            .expect("failed to create StashAccessor");

        accessor.set_value("bonding-data:3", bond_entry_3()).expect("failed to set value");
        accessor
            .set_value("bonding-data:5", bond_entry_5_same_addrs_3())
            .expect("failed to set value");
        accessor
            .flush()
            .await
            .expect("failed to flush a bonding data value")
            .expect("failed to flush a bonding data value");

        // Bond entry 5 uses the same local and peer addresses as bond entry 3, but the security
        // data itself differs between the entries. This indicates that the store is in an invalid
        // state, so we expect to fail initialization of the Store.
        assert!(Store::from_stash(path, Stash(accessor), inspect).await.is_err());
    }

    #[fuchsia::test]
    fn new_store_from_disk_filters_duplicate_bonds() {
        let inspector = fuchsia_inspect::Inspector::default();
        let inspect = inspector.root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_from_disk_filters_duplicate_bonds");

        let host_map = HashMap::new();
        let duplicate_bonds = vec![bond_data_3(), bond_data_4_dupes_3()];
        write_to_disk(&path, &host_map, &duplicate_bonds)
            .expect("failed to write initial store file");

        let store = Store::from_path(path.clone(), inspect).expect("store failed to initialize");

        {
            let state = store.0.lock();
            let local = state
                .bonding_data
                .get(&Address::Public([2, 0, 0, 0, 0, 0]))
                .expect("could not find local address entries");
            assert_eq!(1, local.len());
        }

        // The persistent file on disk should be rewritten with only the deduplicated entry.
        let on_disk = read_disk_data(&path);
        assert_eq!(1, on_disk.bonds.len());
    }

    #[fuchsia::test]
    fn new_store_from_disk_fails_loading_same_addrs_different_bond() {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path("new_store_from_disk_fails_loading_same_addrs_different_bond");

        let host_map = HashMap::new();
        let conflicting_bonds = vec![bond_data_3(), bond_data_5_same_addrs_3()];
        write_to_disk(&path, &host_map, &conflicting_bonds)
            .expect("failed to write initial store file");

        assert!(Store::from_path(path, inspect).is_err());
    }

    #[fuchsia::test]
    fn store_bond_commits_entry() {
        let store = setup_store("store_bond_commits_entry", vec![], vec![]);
        let path = store.0.lock().path.clone().unwrap();

        assert!(store.store_bond(bond_data_1()).is_ok());

        // Make sure that the in-memory cache has been updated.
        {
            let state = store.0.lock();
            assert_eq!(1, state.bonding_data.len());
            let bond: &BondingData = &*state
                .bonding_data
                .get(&Address::Public([1, 0, 0, 0, 0, 0]))
                .unwrap()
                .get(&PeerId(1))
                .unwrap();
            assert_eq!(&bond_data_1(), bond);
        }

        // The new data should be persisted to the JSON file on disk.
        let on_disk = read_disk_data(&path);
        assert_eq!(on_disk.bonds, vec![bond_data_1()]);
    }

    #[fuchsia::test]
    fn store_bonds_updates_and_preserves_existing_state() {
        let addr_1 = Address::Public([1, 0, 0, 0, 0, 0]);
        let addr_2 = Address::Public([2, 0, 0, 0, 0, 0]);
        let store = setup_store(
            "store_bonds_updates_and_preserves_existing_state",
            vec![(addr_1, host_data_1()), (addr_2, host_data_2())],
            vec![bond_data_1(), bond_data_3()],
        );
        let path = store.0.lock().path.clone().unwrap();

        let updated_bond_1 =
            BondingData { name: Some("Updated Device 1".to_string()), ..bond_data_1() };
        assert!(store.store_bonds(vec![updated_bond_1.clone(), bond_data_2()]).is_ok());

        let expected_addr_1: HashMap<PeerId, BondingData> =
            [(PeerId(1), updated_bond_1.clone()), (PeerId(2), bond_data_2())].into_iter().collect();
        let actual_addr_1: HashMap<PeerId, BondingData> = store
            .list_bonds(&addr_1)
            .expect("expected bonds for adapter 1")
            .into_iter()
            .map(|b| (b.identifier, b))
            .collect();
        assert_eq!(expected_addr_1, actual_addr_1);
        assert_eq!(store.list_bonds(&addr_2), Some(vec![bond_data_3()]));
        assert_eq!(store.get_host_data(&addr_1), Some(host_data_1()));
        assert_eq!(store.get_host_data(&addr_2), Some(host_data_2()));

        // Reload from disk via Store::from_path and verify persisted state matches.
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let reloaded = Store::from_path(path, inspect).expect("store failed to reload");
        let reloaded_addr_1: HashMap<PeerId, BondingData> = reloaded
            .list_bonds(&addr_1)
            .expect("expected reloaded bonds for adapter 1")
            .into_iter()
            .map(|b| (b.identifier, b))
            .collect();
        assert_eq!(expected_addr_1, reloaded_addr_1);
        assert_eq!(reloaded.list_bonds(&addr_2), Some(vec![bond_data_3()]));
        assert_eq!(reloaded.get_host_data(&addr_1), Some(host_data_1()));
        assert_eq!(reloaded.get_host_data(&addr_2), Some(host_data_2()));
    }

    #[fuchsia::test]
    fn find_bond_with_same_address_detects_different_peer_id() {
        let mut data = HashMap::new();
        let inspect = fuchsia_inspect::Node::default();
        insert_inspectable_bonds(&mut data, &inspect, vec![bond_data_2(), bond_data_3()]);
        let host_bonds = data.get(&Address::Public([2, 0, 0, 0, 0, 0])).unwrap();

        // A bond with the same address but a different PeerId is detected.
        assert_eq!(
            find_bond_with_same_address(host_bonds, &bond_data_4_dupes_3()),
            Some(PeerId(3))
        );

        // Updating the bond for the same PeerId is not a duplicate.
        assert_eq!(find_bond_with_same_address(host_bonds, &bond_data_3()), None);

        // Bonds for other addresses or other local adapters are not duplicates.
        let host_bonds = data.get(&Address::Public([1, 0, 0, 0, 0, 0])).unwrap();
        assert_eq!(find_bond_with_same_address(host_bonds, &bond_data_1()), None);
        assert_eq!(find_bond_with_same_address(host_bonds, &bond_data_4_dupes_3()), None);
    }

    #[fuchsia::test]
    fn list_bonds() {
        let store = setup_store("list_bonds", vec![], vec![bond_data_1(), bond_data_2()]);

        // Should return None for unknown address.
        assert_eq!(store.list_bonds(&Address::Public([0, 0, 0, 0, 0, 0])), None);

        let bonds = store
            .list_bonds(&Address::Public([1, 0, 0, 0, 0, 0]))
            .expect("expected to find address");
        let ids: HashSet<PeerId> = bonds.iter().map(|bond| bond.identifier).collect();
        assert_eq!(ids, set_of(vec![PeerId(1), PeerId(2)]));
    }

    #[fuchsia::test]
    fn get_host_data() {
        let initial_hosts = vec![
            (Address::Public([1, 0, 0, 0, 0, 0]), host_data_1()),
            (Address::Public([2, 0, 0, 0, 0, 0]), host_data_2()),
        ];
        let store = setup_store("get_host_data", initial_hosts, vec![]);

        // Should return None for unknown identity address.
        assert!(store.get_host_data(&Address::Public([0, 0, 0, 0, 0, 0])).is_none());

        let host_data = store
            .get_host_data(&Address::Public([1, 0, 0, 0, 0, 0]))
            .expect("expected to find HostData");
        assert_eq!(host_data_1(), host_data);

        let host_data = store
            .get_host_data(&Address::Public([2, 0, 0, 0, 0, 0]))
            .expect("expected to find HostData");
        assert_eq!(host_data_2(), host_data);
    }

    #[fuchsia::test]
    fn rm_peer() {
        let store = setup_store("rm_peer", vec![], vec![bond_data_1(), bond_data_2()]);
        let path = store.0.lock().path.clone().unwrap();

        // OK to remove some unknown peer...
        assert!(store.rm_peer(PeerId(0)).is_ok());

        // ...or known peer.
        assert!(store.rm_peer(PeerId(1)).is_ok());

        {
            let state = store.0.lock();
            let local = state
                .bonding_data
                .get(&Address::Public([1, 0, 0, 0, 0, 0]))
                .expect("could not find local address entries");
            assert_eq!(1, local.len());
            assert!(local.get(&PeerId(1)).is_none());
            let bond: &BondingData = &*(local.get(&PeerId(2)).expect("could not find device"));
            assert_eq!(&bond_data_2(), bond);
        }

        let on_disk = read_disk_data(&path);
        assert_eq!(on_disk.bonds, vec![bond_data_2()]);

        // Removing the last peer for an adapter prunes its inner map so list_bonds returns None.
        assert!(store.rm_peer(PeerId(2)).is_ok());
        assert_eq!(store.list_bonds(&Address::Public([1, 0, 0, 0, 0, 0])), None);
        assert!(store.0.lock().bonding_data.is_empty());
    }

    #[fuchsia::test]
    fn store_host_data() {
        let host_address = Address::Public([1, 0, 0, 0, 0, 0]);
        let store = setup_store("store_host_data", vec![], vec![]);
        let path = store.0.lock().path.clone().unwrap();

        assert!(store.store_host_data(&host_address, host_data_1()).is_ok());

        // Make sure the in-memory cache has been updated.
        assert_eq!(Some(host_data_1()), store.get_host_data(&host_address));
        assert_eq!(1, store.0.lock().host_data.len());

        // The new data should be persisted on disk.
        let on_disk = read_disk_data(&path);
        assert_eq!(on_disk.host_data.get(&host_address), Some(&host_data_1()));

        // It should be possible to overwrite the IRK.
        assert!(store.store_host_data(&host_address, host_data_2()).is_ok());

        // Make sure the in-memory cache has been updated.
        assert_eq!(Some(host_data_2()), store.get_host_data(&host_address));
        assert_eq!(1, store.0.lock().host_data.len());

        let on_disk = read_disk_data(&path);
        assert_eq!(on_disk.host_data.get(&host_address), Some(&host_data_2()));
    }

    fn setup_store(
        name: &'static str,
        hosts: Vec<(Address, HostData)>,
        bonds: Vec<BondingData>,
    ) -> Store {
        let inspect = fuchsia_inspect::Inspector::default().root().create_child(TEST_INSPECT_ROOT);
        let path = test_storage_path(name);
        let host_map: HashMap<Address, HostData> = hosts.into_iter().collect();
        write_to_disk(&path, &host_map, &bonds).expect("failed to write initial store file");
        Store::from_path(path, inspect).expect("store failed to initialize")
    }

    fn set_of<I>(elems: I) -> HashSet<I::Item>
    where
        I: IntoIterator,
        I::Item: Eq + Hash,
    {
        elems.into_iter().collect()
    }
}
