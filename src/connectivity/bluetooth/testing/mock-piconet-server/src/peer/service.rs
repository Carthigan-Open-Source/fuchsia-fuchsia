// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, format_err};
use bt_rfcomm::profile::is_rfcomm_protocol;
use fidl_fuchsia_bluetooth_bredr as bredr;
use fidl_fuchsia_bluetooth_bredr::ServiceClassProfileIdentifier;
use fuchsia_bluetooth::profile::{
    DataElement, GOEP_L2CAP_PSM_ATTRIBUTE, ProtocolDescriptor, Psm, ServiceDefinition,
    psm_from_protocol,
};
use fuchsia_bluetooth::types::PeerId;
use log::warn;
use slab::Slab;
use std::collections::{HashMap, HashSet};

use crate::profile::is_obex_service;
use crate::types::{RegisteredServiceId, ServiceRecord};

/// Minimum dynamic BR/EDR L2CAP PSM (Core Spec v6.2, Vol 3, Part A, Sec 4.2).
const MIN_DYNAMIC_PSM: u16 = 0x1001;
/// Maximum valid 16-bit BR/EDR L2CAP PSM.
const MAX_DYNAMIC_PSM: u16 = 0xFEFF;

/// Returns true if `psm` is a valid 16-bit BR/EDR L2CAP PSM.
fn is_valid_bredr_psm(psm: u16) -> bool {
    // Per Core Spec v6.2, Vol 3, Part A, Sec 4.2, the LSB of the upper octet must be 0 and the
    // LSB of the lower octet must be 1.
    (psm & 0x0001) == 0x0001 && (psm & 0x0100) == 0x0000
}

fn allocate_dynamic_psm(reserved: &mut HashSet<Psm>) -> Result<Psm, Error> {
    let allocated = (MIN_DYNAMIC_PSM..=MAX_DYNAMIC_PSM)
        .step_by(2)
        .filter(|&psm| is_valid_bredr_psm(psm))
        .map(Psm::new)
        .find(|psm| !reserved.contains(psm))
        .ok_or_else(|| format_err!("No dynamic L2CAP PSMs available"))?;
    let _ = reserved.insert(allocated);
    Ok(allocated)
}

/// Replaces the `PSM_DYNAMIC` L2CAP entry in `protocol` with a newly allocated dynamic PSM.
/// Returns an error if no dynamic L2CAP PSM entry is found or no dynamic PSMs are available.
fn replace_dynamic_psm_in_protocol(
    protocol: &mut [ProtocolDescriptor],
    reserved: &mut HashSet<Psm>,
) -> Result<(), Error> {
    for desc in protocol.iter_mut() {
        if desc.protocol == bredr::ProtocolIdentifier::L2Cap
            && let [DataElement::Uint16(psm)] = desc.params.as_slice()
            && *psm == bredr::PSM_DYNAMIC
        {
            let allocated = allocate_dynamic_psm(reserved)?;
            desc.params[0] = DataElement::Uint16(allocated.into());
            return Ok(());
        }
    }
    Err(format_err!("No dynamic L2CAP PSM entry found in protocol"))
}

/// The unique handle assigned to a group of registered services.
/// Multiple services that are registered together will be assigned
/// the same RegistrationHandle.
pub type RegistrationHandle = usize;

/// The unique handle assigned to each registered service.
pub type ServiceHandle = usize;

/// Handles the registration and unregistration of services. Stores the registered
/// services as `ServiceRecords` and provides convenience methods to access
/// services indexed by their ServiceClassProfileIdentifier.
/// Despite similarities, `ServiceSet` does not conform to the SDP protocol,
/// and provides no guarantees in that regard.
pub struct ServiceSet {
    /// The Peer Id that this `ServiceSet` represents.
    peer_id: PeerId,

    /// There is one RegistrationHandle assigned to a set of services that are
    /// registered together.
    reg_to_service: HashMap<RegistrationHandle, HashSet<ServiceHandle>>,

    /// Each service, stored as a ServiceRecord, is assigned a unique ServiceHandle.
    records: Slab<ServiceRecord>,

    /// A single PSM can be specified by multiple services. However, these services
    /// must be registered together. Therefore, each PSM is uniquely mapped to a
    /// RegistrationHandle.
    psm_to_handle: HashMap<Psm, RegistrationHandle>,

    /// The ServiceClassIds supported by each registration. This is used to speed
    /// up the matching to a service search.
    reg_to_svc_ids: HashMap<RegistrationHandle, HashSet<ServiceClassProfileIdentifier>>,
}

impl ServiceSet {
    pub fn new(peer_id: PeerId) -> Self {
        Self {
            peer_id,
            reg_to_service: HashMap::new(),
            records: Slab::new(),
            psm_to_handle: HashMap::new(),
            reg_to_svc_ids: HashMap::new(),
        }
    }

    /// Returns a HashSet of ServiceClassProfileIds that are registered to a particular
    /// RegistrationHandle.
    pub fn get_service_ids_for_registration_handle(
        &self,
        handle: &RegistrationHandle,
    ) -> Option<&HashSet<ServiceClassProfileIdentifier>> {
        self.reg_to_svc_ids.get(handle)
    }

    /// Returns the RegistrationHandle of the service specifying the PSM, or
    /// None if not registered.
    pub fn psm_registered(&self, psm: Psm) -> Option<RegistrationHandle> {
        self.psm_to_handle.get(&psm).cloned()
    }

    /// Returns a map of ServiceRecords (if any), that conform to the provided Service Class `ids`.
    /// Convenience function for speeding up the matching process.
    pub fn get_service_records(
        &self,
        ids: &HashSet<ServiceClassProfileIdentifier>,
    ) -> HashMap<ServiceClassProfileIdentifier, Vec<ServiceRecord>> {
        let mut records_map = HashMap::new();
        for (_, record) in &self.records {
            for id in ids {
                if record.contains_service_class_identifier(id) {
                    records_map.entry(id.clone()).or_insert(Vec::new()).push(record.clone());
                }
            }
        }
        records_map
    }

    /// Assigns concrete valid dynamic BR/EDR PSMs to any `Psm::DYNAMIC` entries in
    /// `definitions` without colliding with already-registered PSMs or concrete PSMs in the same
    /// batch. Does not mutate `self`.
    pub fn assign_dynamic_psms(&self, definitions: &mut [ServiceDefinition]) -> Result<(), Error> {
        let mut reserved: HashSet<Psm> = self.psm_to_handle.keys().copied().collect();

        for def in definitions.iter() {
            let primary = (!is_rfcomm_protocol(&def.protocol_descriptor_list))
                .then(|| def.primary_psm())
                .flatten();
            let goep = is_obex_service(def).then(|| def.goep_l2cap_psm()).flatten();
            reserved.extend(
                primary
                    .into_iter()
                    .chain(def.additional_psms())
                    .chain(goep)
                    .filter(|&psm| psm != Psm::DYNAMIC),
            );
        }

        for def in definitions.iter_mut() {
            if !is_rfcomm_protocol(&def.protocol_descriptor_list)
                && psm_from_protocol(&def.protocol_descriptor_list) == Some(Psm::DYNAMIC)
            {
                replace_dynamic_psm_in_protocol(&mut def.protocol_descriptor_list, &mut reserved)?;
            }
            for list in &mut def.additional_protocol_descriptor_lists {
                if !is_rfcomm_protocol(list) && psm_from_protocol(list) == Some(Psm::DYNAMIC) {
                    replace_dynamic_psm_in_protocol(list, &mut reserved)?;
                }
            }
            if is_obex_service(def)
                && let Some(attr) = def
                    .additional_attributes
                    .iter_mut()
                    .find(|attr| attr.id == GOEP_L2CAP_PSM_ATTRIBUTE)
                && attr.element == DataElement::Uint16(bredr::PSM_DYNAMIC)
            {
                let allocated = allocate_dynamic_psm(&mut reserved)?;
                attr.element = DataElement::Uint16(allocated.into());
            }
        }

        Ok(())
    }

    /// Attempts to register the group of services specified by `records`.
    ///
    /// Returns None if:
    ///   1) No service records are provided.
    ///   2) A ServiceRecord contains an already registered or unresolved dynamic PSM.
    ///
    /// Assigns a unique ServiceHandle to each registered ServiceRecord.
    ///
    /// Returns a RegistrationHandle, uniquely identifying the services that were registered
    /// together. The returned handle should be used to unregister the group of services using
    /// Self::unregister_service().
    pub fn register_service(&mut self, records: Vec<ServiceRecord>) -> Option<RegistrationHandle> {
        if records.is_empty() {
            return None;
        }

        // Any new service must not request an already allocated or unresolved dynamic L2CAP PSM.
        let existing_psms: HashSet<Psm> = self.psm_to_handle.keys().cloned().collect();
        let new_psms: HashSet<Psm> = records.iter().flat_map(|record| record.psms()).collect();
        if new_psms.contains(&Psm::DYNAMIC) {
            warn!("Unresolved dynamic PSM cannot be registered");
            return None;
        }
        if !existing_psms.is_disjoint(&new_psms) {
            warn!("PSM already registered");
            return None;
        }

        let mut assigned_handles = HashSet::new();
        let mut service_class_ids: HashSet<ServiceClassProfileIdentifier> = HashSet::new();

        // Each service is valid now. Register each record and store the relevant metadata.
        for mut record in records {
            let entry = self.records.vacant_entry();
            let next: ServiceHandle = entry.key();

            // Register the ServiceRecord with the unique PeerId,ServiceHandle combination.
            record.register_service_record(RegisteredServiceId::new(self.peer_id, next));

            // Update the set of ServiceClassIds, save the assigned handle, and store the
            // ServiceRecord.
            service_class_ids = service_class_ids.union(record.service_ids()).cloned().collect();
            let _ = assigned_handles.insert(next);
            let _ = entry.insert(record);
        }

        // The RegistrationHandle is the smallest handle in the (nonempty) `assigned_handles`.
        let registration_handle = assigned_handles.iter().min().cloned().expect("is nonempty");
        // Save metadata to speed up the matching process.
        let _ = self.reg_to_svc_ids.insert(registration_handle, service_class_ids);
        let _ = self.reg_to_service.insert(registration_handle, assigned_handles);
        new_psms.iter().for_each(|psm| {
            let _ = self.psm_to_handle.insert(*psm, registration_handle);
        });

        Some(registration_handle)
    }

    /// Unregisters the service(s) associated with the registered `handle`.
    ///
    /// Returns the set of removed services.
    pub fn unregister_service(&mut self, handle: &RegistrationHandle) -> Vec<ServiceRecord> {
        let mut removed_services = Vec::new();
        // Remove the registered handle.
        let removed = self.reg_to_service.remove(handle);
        if removed.is_none() {
            return removed_services;
        }

        // Update the ServiceClassProfileId cache.
        let _ = self.reg_to_svc_ids.remove(handle);

        for svc_handle in removed.expect("just checked") {
            if self.records.contains(svc_handle) {
                // Remove the entry for the service record.
                let removed = self.records.remove(svc_handle);
                // Update the PSM caches.
                removed.psms().iter().for_each(|psm| {
                    let _ = self.psm_to_handle.remove(psm);
                });
                removed_services.push(removed);
            }
        }
        removed_services
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::profile::build_l2cap_descriptor;
    use crate::profile::tests::{a2dp_service_definition, obex_rfcomm_service_definition};
    use bt_rfcomm::ServerChannel;
    use fuchsia_bluetooth::profile::{Attribute, ProtocolDescriptor};
    use fuchsia_bluetooth::types::Uuid;

    fn avrcp_service_record(psm: Psm) -> ServiceRecord {
        let service_ids = vec![
            ServiceClassProfileIdentifier::AvRemoteControl,
            ServiceClassProfileIdentifier::AvRemoteControlController,
        ]
        .into_iter()
        .collect();

        let protocol = build_l2cap_descriptor(psm)
            .iter()
            .map(|p| ProtocolDescriptor::try_from(p).unwrap())
            .collect();

        ServiceRecord::new(service_ids, protocol, HashSet::new(), vec![], vec![])
    }

    #[test]
    fn test_register_service_success() {
        let id = PeerId(123);
        let mut manager = ServiceSet::new(id);

        // Single, valid record, is successful.
        let psm0 = Psm::new(19);
        let (_, single_record) = a2dp_service_definition(psm0);
        let reg_handle = manager.register_service(vec![single_record]);
        assert!(reg_handle.is_some());
        assert_eq!(reg_handle, manager.psm_registered(psm0));

        // The relevant ServiceClassProfileIds should be registered for this handle.
        let mut expected_ids: HashSet<_> =
            vec![ServiceClassProfileIdentifier::AudioSink].into_iter().collect();
        let service_ids =
            manager.get_service_ids_for_registration_handle(&reg_handle.unwrap()).unwrap();
        assert_eq!(expected_ids, service_ids.clone());

        // Multiple, valid records, is successful.
        let psm1 = Psm::new(20);
        let psm2 = Psm::new(21);
        let (_, record1) = a2dp_service_definition(psm1);
        let (_, record2) = a2dp_service_definition(psm2);
        let reg_handle2 = manager.register_service(vec![record1, record2]);
        assert!(reg_handle2.is_some());
        assert_eq!(reg_handle2, manager.psm_registered(psm1));
        assert_eq!(reg_handle2, manager.psm_registered(psm2));

        // Multiple records with overlapping PSMs is successful since they are registered together.
        let (psm3, psm4) = (Psm::new(22), Psm::new(23));
        let (_, record4) = a2dp_service_definition(psm4);
        let overlapping = vec![avrcp_service_record(psm3), avrcp_service_record(psm3), record4];
        let reg_handle3 = manager.register_service(overlapping);
        assert!(reg_handle3.is_some());
        assert_eq!(reg_handle3, manager.psm_registered(psm3));
        assert_eq!(reg_handle3, manager.psm_registered(psm4));

        let _ = expected_ids.insert(ServiceClassProfileIdentifier::AvRemoteControl);
        let _ = expected_ids.insert(ServiceClassProfileIdentifier::AvRemoteControlController);
        let service_ids = manager.get_service_ids_for_registration_handle(&reg_handle3.unwrap());
        assert!(service_ids.is_some());
        let service_ids = service_ids.unwrap();
        assert_eq!(&expected_ids, service_ids);

        // Unregistering a service should succeed. Only the relevant services should be removed.
        assert_eq!(3, manager.unregister_service(&reg_handle3.unwrap()).len());
        assert_eq!(reg_handle, manager.psm_registered(psm0));
        assert_eq!(reg_handle2, manager.psm_registered(psm1));
        assert_eq!(reg_handle2, manager.psm_registered(psm2));
        assert_eq!(None, manager.psm_registered(psm3));
        assert_eq!(None, manager.psm_registered(psm4));

        // Unregistering the same service shouldn't do anything.
        assert_eq!(0, manager.unregister_service(&reg_handle3.unwrap()).len());
    }

    #[test]
    fn register_empty_service_is_error() {
        let mut manager = ServiceSet::new(PeerId(16));
        let empty_records = vec![];
        assert_eq!(manager.register_service(empty_records), None);
    }

    #[test]
    fn register_duplicate_services_is_error() {
        let id = PeerId(123);
        let mut manager = ServiceSet::new(id);

        let psm = Psm::new(19);
        let (_, single_record) = a2dp_service_definition(psm);
        assert!(manager.register_service(vec![single_record.clone()]).is_some());
        // Attempting to register the same PSM fails the second time.
        assert_eq!(manager.register_service(vec![single_record]), None);
    }

    #[test]
    fn register_service_rejects_unresolved_dynamic_psm() {
        let mut manager = ServiceSet::new(PeerId(123));
        let (_, dynamic_record) = a2dp_service_definition(Psm::DYNAMIC);
        assert_eq!(manager.register_service(vec![dynamic_record]), None);
    }

    #[test]
    fn assign_dynamic_psms_assigns_valid_distinct_psms_for_all_slots() {
        let manager = ServiceSet::new(PeerId(123));

        // Primary L2CAP + additional protocol descriptor list both requesting Psm::DYNAMIC.
        let mut l2cap_def = ServiceDefinition {
            service_class_uuids: vec![Uuid::new16(
                ServiceClassProfileIdentifier::AvRemoteControl.into_primitive(),
            )],
            protocol_descriptor_list: vec![ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::L2Cap,
                params: vec![DataElement::Uint16(bredr::PSM_DYNAMIC)],
            }],
            additional_protocol_descriptor_lists: vec![vec![ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::L2Cap,
                params: vec![DataElement::Uint16(bredr::PSM_DYNAMIC)],
            }]],
            ..ServiceDefinition::default()
        };

        // OBEX service with GoepL2capPsm requesting Psm::DYNAMIC.
        let obex_fidl = obex_rfcomm_service_definition(
            ServerChannel::try_from(4).expect("valid"),
            Psm::DYNAMIC,
        );
        let mut obex_def = ServiceDefinition::try_from(&obex_fidl).expect("valid");

        let mut defs = vec![l2cap_def.clone(), obex_def.clone()];
        manager.assign_dynamic_psms(&mut defs).expect("dynamic PSM assignment succeeds");

        l2cap_def = defs.remove(0);
        obex_def = defs.remove(0);

        let primary_psm = l2cap_def.primary_psm().expect("primary PSM assigned");
        let additional_psm =
            *l2cap_def.additional_psms().iter().next().expect("additional PSM assigned");
        let goep_psm = obex_def.goep_l2cap_psm().expect("GOEP PSM assigned");

        let assigned = [primary_psm, additional_psm, goep_psm];
        for psm in assigned {
            let raw: u16 = psm.into();
            assert_ne!(psm, Psm::DYNAMIC);
            assert!((MIN_DYNAMIC_PSM..=MAX_DYNAMIC_PSM).contains(&raw));
            assert!(is_valid_bredr_psm(raw));
        }
        assert_eq!(HashSet::from(assigned).len(), 3);
        assert!(obex_def.additional_attributes.iter().any(|attr| {
            attr == &Attribute {
                id: GOEP_L2CAP_PSM_ATTRIBUTE,
                element: DataElement::Uint16(goep_psm.into()),
            }
        }));
    }

    #[test]
    fn assign_dynamic_psms_avoids_registered_and_batch_static_psms() {
        let mut manager = ServiceSet::new(PeerId(123));

        // Register MIN_DYNAMIC_PSM (0x1001) ahead of time.
        let first_dynamic = Psm::new(MIN_DYNAMIC_PSM);
        let (_, existing_record) = a2dp_service_definition(first_dynamic);
        assert!(manager.register_service(vec![existing_record]).is_some());

        // Batch requests a dynamic PSM and also statically requests the next valid PSM (0x1003).
        let second_dynamic = Psm::new(MIN_DYNAMIC_PSM + 2);
        let (static_fidl, _) = a2dp_service_definition(second_dynamic);
        let static_def = ServiceDefinition::try_from(&static_fidl).expect("valid");
        let dynamic_def = ServiceDefinition {
            service_class_uuids: vec![Uuid::new16(
                ServiceClassProfileIdentifier::AudioSink.into_primitive(),
            )],
            protocol_descriptor_list: vec![ProtocolDescriptor {
                protocol: bredr::ProtocolIdentifier::L2Cap,
                params: vec![DataElement::Uint16(bredr::PSM_DYNAMIC)],
            }],
            ..ServiceDefinition::default()
        };

        let mut defs = vec![dynamic_def, static_def];
        manager.assign_dynamic_psms(&mut defs).expect("dynamic PSM assignment succeeds");

        let assigned = defs[0].primary_psm().expect("assigned");
        assert_ne!(assigned, Psm::DYNAMIC);
        assert_ne!(assigned, first_dynamic);
        assert_ne!(assigned, second_dynamic);
        assert!(is_valid_bredr_psm(assigned.into()));
        assert_eq!(defs[1].primary_psm(), Some(second_dynamic));
    }

    #[test]
    fn assign_dynamic_psms_ignores_non_obex_goep_psm_attribute() {
        let manager = ServiceSet::new(PeerId(123));
        let attr_0200 = Attribute {
            id: GOEP_L2CAP_PSM_ATTRIBUTE,
            element: DataElement::Uint16(bredr::PSM_DYNAMIC),
        };
        let mut defs = vec![ServiceDefinition {
            service_class_uuids: vec![Uuid::new16(
                ServiceClassProfileIdentifier::PnpInformation.into_primitive(),
            )],
            additional_attributes: vec![attr_0200.clone()],
            ..ServiceDefinition::default()
        }];

        manager.assign_dynamic_psms(&mut defs).expect("succeeds");
        assert_eq!(defs[0].additional_attributes, vec![attr_0200]);
    }

    #[test]
    fn replace_dynamic_psm_in_protocol_missing_dynamic_psm_is_error() {
        let mut reserved = HashSet::new();

        let mut empty: Vec<ProtocolDescriptor> = vec![];
        assert!(replace_dynamic_psm_in_protocol(&mut empty, &mut reserved).is_err());
        assert!(reserved.is_empty());

        let mut static_l2cap = vec![ProtocolDescriptor {
            protocol: bredr::ProtocolIdentifier::L2Cap,
            params: vec![DataElement::Uint16(25)],
        }];
        assert!(replace_dynamic_psm_in_protocol(&mut static_l2cap, &mut reserved).is_err());
        assert!(reserved.is_empty());
    }
}
