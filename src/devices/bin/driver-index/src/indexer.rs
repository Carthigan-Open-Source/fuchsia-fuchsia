// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::composite_node_spec_manager::CompositeNodeSpecManager;
use crate::driver_loading_fuzzer::Session;
use crate::match_common::{node_to_device_property, node_to_device_property_no_autobind};
use crate::resolved_driver::{DriverPackageType, ResolvedDriver};
use bind::interpreter::decode_bind_rules::DecodedRules;
use fidl::endpoints::Proxy;
use fidl_fuchsia_component_resolution as fresolution;
use fidl_fuchsia_driver_framework as fdf;
use fidl_fuchsia_driver_index as fdi;
use fidl_fuchsia_pkg_ext::BlobId;
use fuchsia_async as fasync;
use futures::StreamExt;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::rc::Rc;
use std::str::FromStr;
use zx::Status;

#[derive(Default)]
pub enum BaseRepo {
    // We know that Base won't update so we can store these as resolved.
    Resolved(Vec<ResolvedDriver>),
    // If it's not resolved we store the clients waiting for it.
    #[default]
    NotResolved,
}

pub struct Indexer {
    pub boot_repo: RefCell<Vec<ResolvedDriver>>,

    // |base_repo| needs to be in a RefCell because it starts out NotResolved,
    // but will eventually resolve when base packages are available.
    pub base_repo: RefCell<BaseRepo>,

    // Contains the ephemeral drivers. This is wrapped in a RefCell since the
    // ephemeral drivers are added after the driver index server has started
    // through the FIDL API, fuchsia.driver.registrar.Register.
    pub ephemeral_drivers: RefCell<HashMap<cm_types::Url, ResolvedDriver>>,

    // Manages the specs. This is wrapped in a RefCell since the
    // specs are added after the driver index server has started.
    pub composite_node_spec_manager: RefCell<CompositeNodeSpecManager>,

    // Sends a notify message out through this when new drivers are available.
    driver_notifier: RefCell<Option<fdi::DriverNotifierProxy>>,

    // Used to determine if the indexer should return fallback drivers that match or
    // wait until based packaged drivers are indexed.
    delay_fallback_until_base_drivers_indexed: bool,
}

fn parse_package_hash(package_hash: Option<&str>, operation: &str) -> Option<BlobId> {
    package_hash.and_then(|hash| match fuchsia_hash::Hash::from_str(hash) {
        Ok(parsed_hash) => Some(BlobId::from(parsed_hash)),
        Err(error) => {
            log::warn!("Failed to parse package_hash in {}: {:?}.", operation, error);
            log::warn!("Skipping hash comparisons.");
            None
        }
    })
}

impl Indexer {
    pub fn new(
        boot_repo: Vec<ResolvedDriver>,
        base_repo: BaseRepo,
        delay_fallback_until_base_drivers_indexed: bool,
    ) -> Indexer {
        Indexer {
            boot_repo: RefCell::new(boot_repo),
            base_repo: RefCell::new(base_repo),
            ephemeral_drivers: RefCell::new(HashMap::new()),
            composite_node_spec_manager: RefCell::new(CompositeNodeSpecManager::new()),
            driver_notifier: RefCell::new(None),
            delay_fallback_until_base_drivers_indexed,
        }
    }

    pub fn start_driver_load(
        self: Rc<Self>,
        receiver: futures::channel::mpsc::UnboundedReceiver<Vec<ResolvedDriver>>,
        session: Session,
    ) {
        fasync::Task::local(async move {
            self.handle_add_boot_driver(receiver).await;
        })
        .detach();

        fasync::Task::local(session.run()).detach();
    }

    fn include_fallback_drivers(&self) -> bool {
        !self.delay_fallback_until_base_drivers_indexed
            || match *self.base_repo.borrow() {
                BaseRepo::Resolved(_) => true,
                _ => false,
            }
    }

    fn change_disabled_state_to(
        &self,
        driver_url: &str,
        requested_hash: Option<BlobId>,
        disabled_value: bool,
    ) -> u32 {
        let op = match disabled_value {
            true => "Disable".to_string(),
            false => "Enable".to_string(),
        };
        let mut count = 0;

        for driver in self.boot_repo.borrow_mut().iter_mut() {
            if driver.component_url.as_str() == driver_url {
                if requested_hash.is_some() && requested_hash != driver.package_hash {
                    log::warn!(
                        "{} found matching driver url, but skipping due to hash mismatch.",
                        op
                    );
                    continue;
                }

                if driver.disabled != disabled_value {
                    driver.disabled = disabled_value;
                    count += 1;
                }

                break;
            }
        }

        match self.base_repo.borrow_mut().deref_mut() {
            BaseRepo::Resolved(base_repo) => {
                for driver in base_repo.iter_mut() {
                    if driver.component_url.as_str() == driver_url {
                        if requested_hash.is_some() && requested_hash != driver.package_hash {
                            log::warn!(
                                "{} found matching driver url, but skipping due to hash mismatch.",
                                op
                            );
                            continue;
                        }

                        if driver.disabled != disabled_value {
                            driver.disabled = disabled_value;
                            count += 1;
                        }

                        break;
                    }
                }
            }
            BaseRepo::NotResolved => {}
        }

        for (_url, driver) in self.ephemeral_drivers.borrow_mut().iter_mut() {
            if driver.component_url.as_str() == driver_url {
                if requested_hash.is_some() && requested_hash != driver.package_hash {
                    log::warn!(
                        "{} found matching driver url, but skipping due to hash mismatch.",
                        op
                    );
                    continue;
                }

                if driver.disabled != disabled_value {
                    driver.disabled = disabled_value;
                    count += 1;
                }

                break;
            }
        }

        count
    }

    pub fn set_notifier(&self, notifier: fidl::endpoints::ClientEnd<fdi::DriverNotifierMarker>) {
        *self.driver_notifier.borrow_mut() = Some(notifier.into_proxy());
    }

    pub fn take_notifier(&self) -> Option<fidl::endpoints::ClientEnd<fdi::DriverNotifierMarker>> {
        let notifier = self.driver_notifier.borrow_mut().take();
        match notifier {
            Some(notifier) => match notifier.into_client_end() {
                Ok(client_end) => Some(client_end),
                Err(_) => None,
            },
            None => None,
        }
    }

    pub async fn handle_add_boot_driver(
        self: Rc<Self>,
        mut receiver: futures::channel::mpsc::UnboundedReceiver<Vec<ResolvedDriver>>,
    ) {
        while let Some(mut drivers) = receiver.next().await {
            log::info!("Loaded drivers into the driver index:");
            for driver in &drivers {
                log::info!("     {}", driver.component_url);
                let mut composite_node_spec_manager = self.composite_node_spec_manager.borrow_mut();
                composite_node_spec_manager.new_driver_available(driver);
            }
            self.boot_repo.borrow_mut().append(&mut drivers);
            self.report_driver_load();
        }
    }

    fn report_driver_load(&self) {
        match *self.driver_notifier.borrow() {
            Some(ref notifier) => {
                let result = notifier.new_driver_available();
                if let Err(e) = result {
                    log::warn!("Failed to send new_driver_available: {:?}", e);
                }
            }
            None => {}
        };
    }

    // Iterate over all drivers (except for disabled drivers) in the following priority:
    // 1. Non-fallback boot drivers
    // 2. Non-fallback base drivers
    // 3. Non-fallback ephemeral drivers
    // 4. Fallback ephemeral drivers
    // 5. Fallback boot drivers
    // 6. Fallback base drivers
    //
    // The iterator is passed to `f` rather than collected or cloned so that callers do not
    // allocate a Vec or clone every driver on each call. This is called for every node that is
    // matched, so avoiding per-call allocations saves significant work during boot.
    fn with_drivers<R>(&self, f: impl FnOnce(&mut dyn Iterator<Item = &ResolvedDriver>) -> R) -> R {
        let base_repo = self.base_repo.borrow();
        let base_repo_iter = match base_repo.deref() {
            BaseRepo::Resolved(drivers) => drivers.iter(),
            BaseRepo::NotResolved => [].iter(),
        };

        let boot_repo = self.boot_repo.borrow();
        let (boot_drivers, base_drivers) = if self.include_fallback_drivers() {
            (boot_repo.iter(), base_repo_iter.clone())
        } else {
            ([].iter(), [].iter())
        };
        let fallback_boot_drivers = boot_drivers.filter(|&driver| driver.fallback);
        let fallback_base_drivers = base_drivers.filter(|&driver| driver.fallback);

        let ephemeral = self.ephemeral_drivers.borrow();

        let mut drivers = boot_repo
            .iter()
            .filter(|&driver| !driver.fallback)
            .chain(base_repo_iter.filter(|&driver| !driver.fallback))
            .chain(ephemeral.values().filter(|&driver| !driver.fallback))
            .chain(ephemeral.values().filter(|&driver| driver.fallback))
            .chain(fallback_boot_drivers)
            .chain(fallback_base_drivers)
            .filter(|&driver| !driver.disabled);
        f(&mut drivers)
    }

    pub fn load_base_repo(&self, base_drivers: Vec<ResolvedDriver>) {
        {
            // Offer newly available drivers to unmatched composite specs in the same priority
            // order as `with_drivers` (base non-fallback, boot fallback, base fallback). Boot
            // fallbacks are only offered here when `delay_fallback_until_base_drivers_indexed` is
            // set, because the delay withheld them from specs added before base resolved.
            let mut composite_node_spec_manager = self.composite_node_spec_manager.borrow_mut();
            for driver in base_drivers.iter().filter(|d| !d.fallback && !d.disabled) {
                composite_node_spec_manager.new_driver_available(driver);
            }
            if self.delay_fallback_until_base_drivers_indexed {
                for driver in self.boot_repo.borrow().iter().filter(|d| d.fallback && !d.disabled) {
                    composite_node_spec_manager.new_driver_available(driver);
                }
            }
            for driver in base_drivers.iter().filter(|d| d.fallback && !d.disabled) {
                composite_node_spec_manager.new_driver_available(driver);
            }
        }
        let was_not_resolved = matches!(*self.base_repo.borrow(), BaseRepo::NotResolved);
        self.base_repo.replace(BaseRepo::Resolved(base_drivers));
        if was_not_resolved {
            self.report_driver_load();
        }
    }

    pub fn match_driver(&self, args: fdi::MatchDriverArgs) -> fdi::DriverIndexMatchDriverResult {
        if args.properties.is_none() {
            log::error!("Failed to match driver: empty properties");
            return Err(Status::INVALID_ARGS.into_raw());
        }
        let properties = args.properties.unwrap();
        let properties = match args.driver_url_suffix {
            Some(_) => node_to_device_property_no_autobind(&properties)?,
            None => node_to_device_property(&properties)?,
        };

        // Prioritize specs to avoid match conflicts with composite drivers.
        let spec_match = self.composite_node_spec_manager.borrow().match_parent_specs(&properties);
        if let Some(spec) = spec_match {
            return Ok(spec);
        }

        self.with_drivers(|driver_list| {
            let mut fallback = vec![];
            let mut non_fallback = vec![];

            for driver in driver_list {
                if driver.fallback && !non_fallback.is_empty() {
                    break;
                }
                if let Some(url_suffix) = &args.driver_url_suffix
                    && !driver.component_url.as_str().ends_with(url_suffix.as_str())
                {
                    continue;
                }
                if let Ok(true) = driver.matches(&properties) {
                    if driver.fallback {
                        fallback.push(driver);
                    } else {
                        non_fallback.push(driver);
                    }
                }
            }

            match (non_fallback.len(), fallback.len()) {
                (1, _) => Ok(fdi::MatchDriverResult::Driver(
                    non_fallback.pop().unwrap().create_driver_info(false),
                )),
                (0, 1) => Ok(fdi::MatchDriverResult::Driver(
                    fallback.pop().unwrap().create_driver_info(false),
                )),
                (0, 0) => Err(Status::NOT_FOUND.into_raw()),
                (0, _) => {
                    let fallback = fallback
                        .into_iter()
                        .map(|driver| {
                            (
                                driver.fallback,
                                fdi::MatchDriverResult::Driver(driver.create_driver_info(false)),
                            )
                        })
                        .collect::<Vec<_>>();
                    log::error!(
                        "Failed to match driver: Encountered unsupported behavior: Zero non-fallback drivers and more than one fallback drivers were matched"
                    );
                    log::error!("Fallback drivers {:#?}", fallback);
                    Err(Status::NOT_SUPPORTED.into_raw())
                }
                _ => {
                    let non_fallback = non_fallback
                        .into_iter()
                        .map(|driver| {
                            (
                                driver.fallback,
                                fdi::MatchDriverResult::Driver(driver.create_driver_info(false)),
                            )
                        })
                        .collect::<Vec<_>>();
                    log::error!(
                        "Failed to match driver: Encountered unsupported behavior: Multiple non-fallback drivers were matched"
                    );
                    log::error!("Drivers {:#?}", non_fallback);
                    Err(Status::NOT_SUPPORTED.into_raw())
                }
            }
        })
    }

    fn match_composite_properties_from_drivers<'a>(
        driver_list: impl Iterator<Item = &'a ResolvedDriver>,
        parent_properties: &[bind::interpreter::match_bind::DeviceProperties],
        driver_url_suffix: Option<&str>,
        context: &str,
    ) -> Result<fdf::CompositeDriverMatch, i32> {
        let mut fallback = vec![];
        let mut non_fallback = vec![];

        for driver in driver_list {
            if driver.fallback && !non_fallback.is_empty() {
                break;
            }
            if let Some(url_suffix) = driver_url_suffix
                && !driver.component_url.as_str().ends_with(url_suffix)
            {
                continue;
            }
            if !matches!(driver.bind_rules, DecodedRules::Composite(_)) {
                continue;
            }
            let matched_composite_result =
                crate::composite_helper::match_composite_device_properties(
                    driver,
                    parent_properties,
                );
            if let Ok(Some(matched_composite)) = matched_composite_result {
                if driver.fallback {
                    fallback.push(matched_composite);
                } else {
                    non_fallback.push(matched_composite);
                }
            }
        }

        match (non_fallback.len(), fallback.len()) {
            (1, _) => Ok(non_fallback.pop().unwrap()),
            (0, 1) => Ok(fallback.pop().unwrap()),
            (0, 0) => Err(Status::NOT_FOUND.into_raw()),
            (0, _) => {
                log::error!(
                    "Failed to match {}: Encountered unsupported behavior: Zero non-fallback drivers and more than one fallback drivers were matched",
                    context
                );
                log::error!("Fallback drivers {:#?}", fallback);
                Err(Status::NOT_SUPPORTED.into_raw())
            }
            _ => {
                log::error!(
                    "Failed to match {}: Encountered unsupported behavior: Multiple non-fallback drivers were matched",
                    context
                );
                log::error!("Drivers {:#?}", non_fallback);
                Err(Status::NOT_SUPPORTED.into_raw())
            }
        }
    }

    pub fn match_pending_node(
        &self,
        dependencies: Vec<fdf::ParentSpec2>,
    ) -> Result<fdi::MatchPendingNodeResult, i32> {
        let Some(parent_properties) =
            crate::composite_helper::convert_parents_to_device_properties(&dependencies)
        else {
            return Err(Status::NOT_FOUND.into_raw());
        };

        let matched = self.with_drivers(|driver_list| {
            Self::match_composite_properties_from_drivers(
                driver_list,
                &parent_properties,
                None,
                "pending node",
            )
        })?;
        Ok(fdi::MatchPendingNodeResult { driver: Some(matched), ..Default::default() })
    }

    fn match_composite_node_spec_from_drivers<'a>(
        driver_list: impl Iterator<Item = &'a ResolvedDriver>,
        args: fdi::MatchCompositeNodeSpecArgs,
    ) -> Result<fdi::MatchCompositeNodeSpecResult, i32> {
        let spec_label = args.name.as_deref().unwrap_or("<unnamed>");
        let Some(parent_properties) = args.parent_properties.as_ref().filter(|p| !p.is_empty())
        else {
            log::error!(
                "Failed to match composite node spec '{}': parent_properties cannot be empty",
                spec_label
            );
            return Err(Status::INVALID_ARGS.into_raw());
        };
        let device_properties =
            crate::composite_helper::convert_parent_properties_to_device_properties(
                parent_properties,
            )
            .inspect_err(|status| {
                log::error!(
                    "Failed to convert properties for composite node spec '{}': {}",
                    spec_label,
                    Status::err_from_raw(*status)
                );
            })?;
        let context = format!("composite node spec '{}'", spec_label);
        let matched = Self::match_composite_properties_from_drivers(
            driver_list,
            &device_properties,
            args.driver_url_suffix.as_deref(),
            &context,
        )?;
        if let Some(name) = args.name.as_deref() {
            log::info!(
                "Matched '{}' to composite node spec '{}'",
                crate::composite_helper::get_driver_url(&matched),
                name
            );
        }
        Ok(fdi::MatchCompositeNodeSpecResult { driver: Some(matched), ..Default::default() })
    }

    pub fn match_composite_node_spec(
        &self,
        args: fdi::MatchCompositeNodeSpecArgs,
    ) -> Result<fdi::MatchCompositeNodeSpecResult, i32> {
        self.with_drivers(|driver_list| {
            Self::match_composite_node_spec_from_drivers(driver_list, args)
        })
    }

    fn ensure_batch_response_fits_channel(
        results: &[fdi::MatchCompositeNodeSpecBatchResult],
    ) -> Result<(), i32> {
        // FIDL transaction header (16B) + Result union (16B) + response vector header (16B).
        const FIDL_RESPONSE_OVERHEAD_BYTES: usize = 48;
        const WIRE_METADATA_BYTES: usize = 8;
        let max_bytes = zx::sys::ZX_CHANNEL_MAX_MSG_BYTES as usize;
        let mut total_bytes = FIDL_RESPONSE_OVERHEAD_BYTES;
        for entry in results {
            let entry_bytes = fidl::persist(entry)
                .map_err(|err| {
                    log::error!("Failed to measure MatchCompositeNodeSpecs entry size: {:?}", err);
                    Status::INTERNAL.into_raw()
                })?
                .len()
                .saturating_sub(WIRE_METADATA_BYTES);
            total_bytes = total_bytes.saturating_add(entry_bytes);
            if total_bytes > max_bytes {
                log::error!(
                    "MatchCompositeNodeSpecs response ({} bytes) exceeds channel limit ({} bytes) for {} specs",
                    total_bytes,
                    max_bytes,
                    results.len()
                );
                return Err(Status::OUT_OF_RANGE.into_raw());
            }
        }
        Ok(())
    }

    pub fn match_composite_node_specs(
        &self,
        specs: Vec<fdi::MatchCompositeNodeSpecArgs>,
    ) -> Result<Vec<fdi::MatchCompositeNodeSpecBatchResult>, i32> {
        if specs.len() > fdi::MAX_MATCH_COMPOSITE_NODE_SPECS as usize {
            log::error!(
                "Failed to match composite node specs: batch size {} exceeds max {}",
                specs.len(),
                fdi::MAX_MATCH_COMPOSITE_NODE_SPECS
            );
            return Err(Status::INVALID_ARGS.into_raw());
        }
        if specs.is_empty() {
            return Ok(Vec::new());
        }
        self.with_drivers(|driver_list| {
            let composite_drivers: Vec<&ResolvedDriver> = driver_list
                .filter(|driver| matches!(driver.bind_rules, DecodedRules::Composite(_)))
                .collect();
            let mut results = Vec::with_capacity(specs.len());
            for args in specs {
                let result = match Self::match_composite_node_spec_from_drivers(
                    composite_drivers.iter().copied(),
                    args,
                ) {
                    Ok(matched) => match matched.driver {
                        Some(driver) => fdi::MatchCompositeNodeSpecBatchResult::Driver(driver),
                        None => fdi::MatchCompositeNodeSpecBatchResult::Status(
                            Status::NOT_FOUND.into_raw(),
                        ),
                    },
                    Err(status) => fdi::MatchCompositeNodeSpecBatchResult::Status(status),
                };
                results.push(result);
            }
            Self::ensure_batch_response_fits_channel(&results)?;
            Ok(results)
        })
    }

    pub fn add_composite_node_spec(&self, spec: fdf::CompositeNodeSpec) -> Result<(), i32> {
        self.with_drivers(|driver_list| {
            let composite_drivers = driver_list
                .filter(|&driver| matches!(driver.bind_rules, DecodedRules::Composite(_)))
                .collect::<Vec<_>>();

            let mut composite_node_spec_manager = self.composite_node_spec_manager.borrow_mut();
            composite_node_spec_manager.add_composite_node_spec(spec, composite_drivers)
        })
    }

    pub fn rebind_composite(
        &self,
        spec_name: String,
        driver_url_suffix: Option<String>,
    ) -> Result<(), i32> {
        self.with_drivers(|driver_list| {
            let composite_drivers = driver_list
                .filter(|&driver| {
                    if let Some(url_suffix) = &driver_url_suffix {
                        if !driver.component_url.as_str().ends_with(url_suffix.as_str()) {
                            return false;
                        }
                    }
                    matches!(driver.bind_rules, DecodedRules::Composite(_))
                })
                .collect::<Vec<_>>();
            self.composite_node_spec_manager.borrow_mut().rebind(spec_name, composite_drivers)
        })
    }

    pub fn rebind_composites_with_driver(&self, driver: String) -> Result<(), i32> {
        self.with_drivers(|driver_list| {
            let composite_drivers = driver_list
                .filter(|&driver| matches!(driver.bind_rules, DecodedRules::Composite(_)))
                .collect::<Vec<_>>();
            self.composite_node_spec_manager
                .borrow_mut()
                .rebind_composites_with_driver(driver, composite_drivers)
        })
    }

    pub fn get_driver_info(&self, driver_filter: Vec<String>) -> Vec<fdf::DriverInfo> {
        let mut driver_info = Vec::new();

        for driver in self.boot_repo.borrow().iter() {
            if driver_filter.len() == 0
                || driver_filter.iter().any(|f| f == driver.component_url.as_str())
            {
                driver_info.push(driver.create_driver_info(true));
            }
        }

        let base_repo = self.base_repo.borrow();
        if let BaseRepo::Resolved(drivers) = &base_repo.deref() {
            for driver in drivers {
                if driver_filter.len() == 0
                    || driver_filter.iter().any(|f| f == driver.component_url.as_str())
                {
                    driver_info.push(driver.create_driver_info(true));
                }
            }
        }

        let ephemeral = self.ephemeral_drivers.borrow();
        for driver in ephemeral.values() {
            if driver_filter.len() == 0
                || driver_filter.iter().any(|f| f == driver.component_url.as_str())
            {
                driver_info.push(driver.create_driver_info(true));
            }
        }

        driver_info
    }

    pub async fn register_driver(
        &self,
        driver_url: String,
        resolver: &fresolution::ResolverProxy,
    ) -> Result<(), i32> {
        let component_url = cm_types::Url::new(&driver_url).map_err(|e| {
            log::error!("Couldn't parse driver url: {}: error: {}", driver_url, e);
            Status::ADDRESS_UNREACHABLE.into_raw()
        })?;
        for boot_driver in self.boot_repo.borrow().iter() {
            if boot_driver.component_url == component_url {
                log::warn!("Driver being registered already exists in boot list.");
                return Err(Status::ALREADY_EXISTS.into_raw());
            }
        }

        match self.base_repo.borrow().deref() {
            BaseRepo::Resolved(resolved_base_drivers) => {
                for base_driver in resolved_base_drivers {
                    if base_driver.component_url == component_url {
                        log::warn!("Driver being registered already exists in base list.");
                        return Err(Status::ALREADY_EXISTS.into_raw());
                    }
                }
            }
            _ => (),
        };

        let resolve =
            ResolvedDriver::resolve(component_url.clone(), &resolver, DriverPackageType::Universe)
                .await;

        if resolve.is_err() {
            return Err(resolve.err().unwrap().into_raw());
        }

        let resolved_driver = resolve.unwrap();

        let mut composite_node_spec_manager = self.composite_node_spec_manager.borrow_mut();
        composite_node_spec_manager.new_driver_available(&resolved_driver);

        let mut ephemeral_drivers = self.ephemeral_drivers.borrow_mut();
        let existing = ephemeral_drivers.insert(component_url.clone(), resolved_driver);

        if let Some(existing_driver) = existing {
            log::info!("Updating existing ephemeral driver {}.", existing_driver);
        } else {
            log::info!("Registered driver successfully: {}.", component_url);
        }

        Ok(())
    }

    pub fn disable_driver(
        &self,
        driver_url: String,
        package_hash: Option<String>,
    ) -> Result<(), i32> {
        let requested_hash = parse_package_hash(package_hash.as_deref(), "disable_driver");
        let count = self.change_disabled_state_to(driver_url.as_str(), requested_hash, true);

        if count == 0 {
            return Err(Status::NOT_FOUND.into_raw());
        }

        log::info!("Disabled {} driver(s).", count);

        Ok(())
    }

    pub fn enable_driver(
        &self,
        driver_url: String,
        package_hash: Option<String>,
    ) -> Result<(), i32> {
        let requested_hash = parse_package_hash(package_hash.as_deref(), "enable_driver");
        let count = self.change_disabled_state_to(driver_url.as_str(), requested_hash, false);

        if count == 0 {
            return Err(Status::NOT_FOUND.into_raw());
        }

        log::info!("Enabled {} driver(s).", count);

        // Offer newly enabled composite drivers to unmatched composite node specs, respecting
        // driver priority and fallback delay rules via `with_drivers`.
        self.with_drivers(|driver_list| {
            let mut composite_node_spec_manager = self.composite_node_spec_manager.borrow_mut();
            for driver in driver_list.filter(|driver| {
                driver.component_url.as_str() == driver_url.as_str()
                    && (requested_hash.is_none() || driver.package_hash == requested_hash)
            }) {
                composite_node_spec_manager.new_driver_available(driver);
            }
        });

        Ok(())
    }
}
