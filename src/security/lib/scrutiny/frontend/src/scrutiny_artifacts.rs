// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::extract::package::PackageExtractController;
use crate::verify::capability_routing::{CapabilityRouteController, ResponseLevel};
use crate::verify::component_resolvers::{
    ComponentResolverRequest, ComponentResolverResponse, ComponentResolversController,
};
use crate::verify::pre_signing::{PreSigningController, PreSigningResponse};
use crate::verify::route_sources::RouteSourcesController;
use crate::verify::structured_config::{
    ExtractStructuredConfigController, ExtractStructuredConfigResponse,
    VerifyStructuredConfigController, VerifyStructuredConfigResponse,
};
use crate::verify::{CapabilityRouteResults, VerifyRouteSourcesResults};
use anyhow::Result;
use cm_rust::CapabilityTypeName;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use scrutiny_collection::core::{Component, Components, Package, Packages};
use scrutiny_collection::model::DataModel;
use scrutiny_collection::static_packages::StaticPkgsCollection;
use scrutiny_collection::zbi::Zbi;
use scrutiny_utils::package::PackageIndexContents;
use scrutiny_utils::url::from_pkg_url_parts;
use serde_json::Value;
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

pub struct ScrutinyArtifacts {
    pub model: Arc<DataModel>,
}

impl ScrutinyArtifacts {
    pub fn get_components(&self) -> Result<Vec<Component>> {
        let mut components = self.model.get::<Components>()?.entries.clone();
        components.sort_by(|a, b| a.url.partial_cmp(&b.url).unwrap());
        Ok(components)
    }

    pub fn get_package(&self, url: AbsolutePackageUrl) -> Result<Option<Package>> {
        let packages = &self.model.get::<Packages>()?.entries;
        for package in packages.iter() {
            if package.matches_url(&url) {
                return Ok(Some(package.clone()));
            }
        }
        return Ok(None);
    }

    pub fn get_package_urls(&self) -> Result<Vec<AbsolutePackageUrl>> {
        let packages = &self.model.get::<Packages>()?.entries;
        let mut urls = packages
            .iter()
            .map(|package| {
                from_pkg_url_parts(
                    package.name.clone(),
                    package.variant.clone(),
                    Some(package.merkle),
                )
            })
            .collect::<Result<Vec<AbsolutePackageUrl>>>()?;
        urls.sort();
        Ok(urls)
    }

    pub fn get_bootfs_files(&self) -> Result<Vec<String>> {
        let mut files = self
            .model
            .get::<Zbi>()
            .unwrap()
            .bootfs_files
            .bootfs_files
            .keys()
            .cloned()
            .collect::<Vec<String>>();
        files.sort();
        Ok(files)
    }

    // TODO: Why is this optional?
    pub fn get_bootfs_packages(&self) -> Result<Option<PackageIndexContents>> {
        Ok(self.model.get::<Zbi>().unwrap().bootfs_packages.bootfs_pkgs.clone())
    }

    pub fn get_static_packages(&self) -> Result<StaticPkgsCollection> {
        Ok((*self.model.get::<StaticPkgsCollection>().unwrap()).clone())
    }

    pub fn get_monikers_for_resolver(
        &self,
        scheme: String,
        moniker: String,
        resolver: String,
    ) -> Result<ComponentResolverResponse> {
        let request = ComponentResolverRequest { scheme, moniker, resolver };
        ComponentResolversController::get_monikers(self.model.clone(), request)
    }

    pub fn get_cmdline(&self) -> Result<Vec<String>> {
        Ok(self.model.get::<Zbi>().unwrap().cmdline.clone())
    }

    pub fn extract_package(
        &self,
        url: AbsolutePackageUrl,
        output: impl AsRef<Path>,
    ) -> Result<Value> {
        PackageExtractController::extract(self.model.clone(), url, output)
    }

    pub fn extract_structured_config(&self) -> Result<ExtractStructuredConfigResponse> {
        ExtractStructuredConfigController::extract(self.model.clone())
    }

    pub fn get_capability_route_results(
        &self,
        capability_types: HashSet<CapabilityTypeName>,
        response_level: &ResponseLevel,
    ) -> Result<CapabilityRouteResults> {
        CapabilityRouteController::get_results(self.model.clone(), capability_types, response_level)
    }

    pub fn get_route_sources(&self, input: String) -> Result<VerifyRouteSourcesResults> {
        RouteSourcesController::get_results(self.model.clone(), input)
    }

    pub fn collect_presigning_errors(
        &self,
        policy_path: String,
        golden_files_dir: String,
    ) -> Result<PreSigningResponse> {
        PreSigningController::collect_errors(self.model.clone(), policy_path, golden_files_dir)
    }

    pub fn verify_structured_config(
        &self,
        policy_path: impl AsRef<Path>,
    ) -> Result<VerifyStructuredConfigResponse> {
        VerifyStructuredConfigController::verify(self.model.clone(), policy_path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use scrutiny_testing::fake::fake_data_model;
    use std::collections::HashMap;

    #[fuchsia::test]
    fn get_package_urls_sorts_by_url_order() {
        let model = fake_data_model();
        model
            .set(Packages::new(vec![
                Package {
                    name: "foo".parse().unwrap(),
                    variant: None,
                    merkle: [0u8; 32].into(),
                    contents: HashMap::new(),
                    meta: HashMap::new(),
                    subpackages: HashMap::new(),
                },
                Package {
                    name: "foo-bar".parse().unwrap(),
                    variant: None,
                    merkle: [0u8; 32].into(),
                    contents: HashMap::new(),
                    meta: HashMap::new(),
                    subpackages: HashMap::new(),
                },
            ]))
            .unwrap();

        let artifacts = ScrutinyArtifacts { model };
        let urls = artifacts.get_package_urls().unwrap();
        assert!(urls.is_sorted());
        assert_eq!(
            urls,
            vec![
                "fuchsia-pkg://fuchsia.com/foo-bar?hash=0000000000000000000000000000000000000000000000000000000000000000"
                    .parse()
                    .unwrap(),
                "fuchsia-pkg://fuchsia.com/foo?hash=0000000000000000000000000000000000000000000000000000000000000000"
                    .parse()
                    .unwrap(),
            ]
        );
    }
}
