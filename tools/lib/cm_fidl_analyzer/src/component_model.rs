// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::component_instance::{
    ComponentInstanceForAnalyzer, PackageOrigin, TopInstanceForAnalyzer,
};
use crate::route::{TargetDecl, VerifyRouteResult};
use crate::{PkgUrlMatch, match_absolute_component_urls};
use anyhow::{Context, Result, anyhow};
use capability_source::{
    CapabilitySource, CapabilityToCapabilitySource, ComponentCapability, ComponentSource,
};
use cm_config::RuntimeConfig;
use cm_rust::{
    Availability, CapabilityTypeName, ComponentDecl, ExposeDecl, OfferDecl, OfferDeclCommon,
    OfferTarget, ProgramDecl, SourceName, UseDecl, UseDeclCommon, UseRunnerDecl, UseSource,
};
use cm_types::{IterablePath, Name, Url};
use config_encoder::ConfigFields;
use fidl_fuchsia_component_decl_common as fdecl;
use fuchsia_merkle::Hash;
use fuchsia_url::fuchsia_pkg::AbsoluteComponentUrl;
use fuchsia_url::{PackageName, RelativeComponentUrl, RelativePackageUrl};
use futures::FutureExt;
use moniker::{ChildName, ExtendedMoniker, Moniker};
use router_error::{Explain, RouterError};
use routing::component_instance::ComponentInstanceInterface;
use routing::error::{ComponentInstanceError, RoutingError};
use routing::policy::{GlobalPolicyChecker, PolicyError};
use routing::{
    SandboxPath, debug_route_sandbox_path, debug_route_sandbox_path_with_request,
    debug_route_storage_backing_directory,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use thiserror::Error;
use zx_status;

/// Errors that may occur when building a `ComponentModelForAnalyzer` from
/// a set of component manifests.
#[derive(Clone, Debug, Deserialize, Error, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildAnalyzerModelError {
    #[error("no component declaration found for url `{0}` requested by node `{1}`")]
    ComponentDeclNotFound(String, String),

    #[error("invalid child declaration containing url `{0}` at node `{1}`")]
    InvalidChildDecl(String, String),

    #[error("no node found with path `{0}`")]
    ComponentNodeNotFound(String),

    #[error("environment `{0}` requested by child `{1}` not found at node `{2}`")]
    EnvironmentNotFound(String, String, String),

    #[error("multiple resolvers found for scheme `{0}`")]
    DuplicateResolverScheme(String),

    #[error("malformed url {0} for component instance {1}")]
    MalformedUrl(String, String),

    #[error("dynamic component with url {0} an invalid moniker")]
    DynamicComponentInvalidMoniker(String),

    #[error("dynamic component at {0} with url {1} is not part of a collection")]
    DynamicComponentWithoutCollection(String, String),

    #[error("subpackage `{0}` requested by child `{1}` at node `{2}` not found in parent package")]
    SubpackageNotFound(String, String, String),

    #[error(
        "no component declaration found for resource `{0}` in subpackage `{1}` (hash `{2}`) requested by node `{3}`"
    )]
    SubpackageComponentDeclNotFound(String, String, String, String),
}

/// Errors that a `ComponentModelForAnalyzer` may detect in the component graph.
#[derive(Clone, Debug, Error, Deserialize, Serialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AnalyzerModelError {
    #[error("the source instance `{0}` is not executable")]
    SourceInstanceNotExecutable(Moniker),

    #[error("at component {0} the capability `{1}` is not a valid source for the capability `{2}`")]
    InvalidSourceCapability(ExtendedMoniker, String, String),

    #[error("no resolver found in environment of component `{0}` for scheme `{1}`")]
    MissingResolverForScheme(Moniker, String),

    #[error(transparent)]
    ComponentInstanceError(#[from] ComponentInstanceError),

    #[error(transparent)]
    RoutingError(#[from] RoutingError),
}

impl AnalyzerModelError {
    pub fn as_zx_status(&self) -> zx_status::Status {
        match self {
            Self::SourceInstanceNotExecutable(_) => zx_status::Status::NOT_FOUND,
            Self::InvalidSourceCapability(_, _, _) => zx_status::Status::NOT_FOUND,
            Self::MissingResolverForScheme(_, _) => zx_status::Status::NOT_FOUND,
            Self::ComponentInstanceError(err) => err.as_zx_status(),
            Self::RoutingError(err) => err.as_zx_status(),
        }
    }
}

impl From<AnalyzerModelError> for ExtendedMoniker {
    fn from(err: AnalyzerModelError) -> ExtendedMoniker {
        match err {
            AnalyzerModelError::InvalidSourceCapability(moniker, _, _) => moniker,
            AnalyzerModelError::MissingResolverForScheme(moniker, _)
            | AnalyzerModelError::SourceInstanceNotExecutable(moniker) => moniker.into(),
            AnalyzerModelError::ComponentInstanceError(err) => err.into(),
            AnalyzerModelError::RoutingError(err) => err.into(),
        }
    }
}

/// Content-addressed subpackage metadata used by `ModelBuilderForAnalyzer` to
/// resolve RFC-0154 relative subpackage URLs (`<subpkg>#<resource>`) within
/// the resolving parent package's scope rather than a global URL namespace.
#[derive(Clone, Debug, Default)]
pub struct SubpackageCatalog {
    /// Maps a package's `meta.far` merkle root hash to its declared
    /// `meta/fuchsia.pkg/subpackages` table (`subpackage-local name -> hash`).
    /// Includes both top-level packages and nested subpackages.
    pub subpackages_by_hash: HashMap<Hash, HashMap<RelativePackageUrl, Hash>>,
    /// Maps top-level `fuchsia-boot:///<name>` package names (from
    /// `bootfs_packages`) to their `meta.far` merkle root hashes.
    pub bootfs_package_hashes: HashMap<String, Hash>,
    /// Component declarations (and optional resolved structured configs)
    /// inside each subpackage, keyed by `(subpackage meta.far hash, resource path)`.
    pub subpackage_decls: HashMap<(Hash, String), (ComponentDecl, Option<ConfigFields>)>,
}

/// Resolution context carried down the component tree during model building so
/// relative URLs resolve strictly within the declaring component's package.
#[derive(Clone, Debug)]
struct PackageContext {
    origin: PackageOrigin,
    ancestor_absolute_url: Url,
}

struct ResolvedChild<'a> {
    url: Url,
    decl: &'a ComponentDecl,
    config: &'a Option<ConfigFields>,
    pkg_ctx: PackageContext,
}

/// Builds a `ComponentModelForAnalyzer` from a set of component manifests.
pub struct ModelBuilderForAnalyzer {
    default_root_url: Url,
    subpackages: SubpackageCatalog,
}

/// The type returned by `ModelBuilderForAnalyzer::build()`. May contain some
/// errors even if `model` is `Some`.
pub struct BuildModelResult {
    pub model: Option<Arc<ComponentModelForAnalyzer>>,
    pub errors: Vec<anyhow::Error>,
}

impl BuildModelResult {
    fn new() -> Self {
        Self { model: None, errors: Vec::new() }
    }
}

#[derive(Default)]
pub struct DynamicConfig {
    pub components: HashMap<Moniker, (AbsoluteComponentUrl, Option<Name>)>,
    pub dictionaries: DynamicDictionaryConfig,
}

pub type DynamicDictionaryConfig = HashMap<Moniker, HashMap<Name, Vec<(CapabilityTypeName, Name)>>>;

impl ModelBuilderForAnalyzer {
    pub fn new(default_root_url: Url) -> Self {
        Self { default_root_url, subpackages: SubpackageCatalog::default() }
    }

    pub fn with_subpackages(mut self, subpackages: SubpackageCatalog) -> Self {
        self.subpackages = subpackages;
        self
    }

    fn load_dynamic_components(
        input: HashMap<Moniker, (AbsoluteComponentUrl, Option<Name>)>,
    ) -> (HashMap<Moniker, Vec<Child>>, Vec<anyhow::Error>) {
        let mut errors: Vec<anyhow::Error> = vec![];
        let mut dynamic_components: HashMap<Moniker, Vec<Child>> = HashMap::new();
        for (moniker, (url, environment)) in input.into_iter() {
            let Some((parent_moniker, child_moniker)) = moniker.split_leaf() else {
                errors.push(
                    BuildAnalyzerModelError::DynamicComponentInvalidMoniker(url.to_string()).into(),
                );
                continue;
            };
            if child_moniker.collection().is_none() {
                errors.push(
                    BuildAnalyzerModelError::DynamicComponentWithoutCollection(
                        moniker.to_string(),
                        url.to_string(),
                    )
                    .into(),
                );
                continue;
            }

            let children = dynamic_components.entry(parent_moniker).or_insert_with(|| vec![]);
            match Url::new(&url.to_string()) {
                Ok(url) => {
                    children.push(Child { child_moniker: child_moniker.into(), url, environment });
                }
                Err(_) => {
                    errors.push(
                        BuildAnalyzerModelError::MalformedUrl(url.to_string(), moniker.to_string())
                            .into(),
                    );
                }
            }
        }
        (dynamic_components, errors)
    }

    pub fn build(
        self,
        decls_by_url: HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
        runtime_config: Arc<RuntimeConfig>,
        component_id_index: Arc<component_id_index::Index>,
    ) -> BuildModelResult {
        self.build_with_dynamic_config(
            DynamicConfig::default(),
            decls_by_url,
            runtime_config,
            component_id_index,
        )
    }

    pub fn build_with_dynamic_config(
        self,
        dynamic_config: DynamicConfig,
        decls_by_url: HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
        runtime_config: Arc<RuntimeConfig>,
        component_id_index: Arc<component_id_index::Index>,
    ) -> BuildModelResult {
        let mut result = BuildModelResult::new();

        let (dynamic_components, mut dynamic_component_errors) =
            Self::load_dynamic_components(dynamic_config.components);
        result.errors.append(&mut dynamic_component_errors);

        let dynamic_dictionaries = Arc::new(dynamic_config.dictionaries);

        // Initialize the model with an empty `instances` map.
        let mut model = ComponentModelForAnalyzer {
            top_instance: TopInstanceForAnalyzer::new(
                runtime_config.namespace_capabilities.clone(),
                runtime_config.builtin_capabilities.clone(),
            ),
            instances: HashMap::new(),
            policy_checker: GlobalPolicyChecker::new(runtime_config.security_policy.clone()),
            component_id_index,
        };

        let root_url = runtime_config.root_component_url.as_ref().unwrap_or(&self.default_root_url);

        // If `root_url` matches a `ComponentDecl` in `decls_by_url`, construct the root
        // instance and then recursively add child instances to the model.
        match Self::get_decl_with_url_by_url(&decls_by_url, root_url) {
            Err(err) => {
                result.errors.push(err.context("Failed to parse root URL as fuchsia package URL"));
            }
            Ok(None) => {
                result.errors.push(anyhow!("Failed to locate root component with URL: {root_url}"));
            }
            Ok(Some((matched_root_url, (root_decl, root_config)))) => {
                let root_origin =
                    PackageOrigin::TopLevel(self.extract_top_level_pkg_hash(matched_root_url));
                let root_pkg_ctx =
                    PackageContext { origin: root_origin, ancestor_absolute_url: root_url.clone() };
                let root_instance = ComponentInstanceForAnalyzer::new_root(
                    root_decl.clone(),
                    root_config.clone(),
                    root_url.clone(),
                    root_origin,
                    Arc::clone(&model.top_instance),
                    Arc::clone(&runtime_config),
                    model.policy_checker.clone(),
                    Arc::clone(&model.component_id_index),
                    Arc::clone(&dynamic_dictionaries),
                );

                self.add_descendants(
                    &root_instance,
                    &root_pkg_ctx,
                    &decls_by_url,
                    &dynamic_components,
                    &dynamic_dictionaries,
                    &mut model,
                    &mut result,
                );

                model.instances.insert(root_instance.moniker().clone(), root_instance);

                result.model = Some(Arc::new(model));
            }
        }

        result
    }

    // Adds all descendants of `instance` to `model`, also inserting each new instance
    // in the `children` map of its parent, including children denoted in
    // `dynamic_components`.
    fn add_descendants(
        &self,
        instance: &Arc<ComponentInstanceForAnalyzer>,
        instance_pkg_ctx: &PackageContext,
        decls_by_url: &HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
        dynamic_components: &HashMap<Moniker, Vec<Child>>,
        dynamic_dictionaries: &Arc<DynamicDictionaryConfig>,
        model: &mut ComponentModelForAnalyzer,
        result: &mut BuildModelResult,
    ) {
        let mut children = vec![];
        for child_decl in instance.decl.children.iter() {
            let child_moniker = ChildName::new(child_decl.name.clone(), None);
            children.push(Child {
                child_moniker,
                url: child_decl.url.clone(),
                environment: child_decl.environment.clone(),
            });
        }
        if let Some(dynamic_children) = dynamic_components.get(instance.moniker()) {
            children.extend(dynamic_children.iter().cloned());
        }

        for child in children.iter() {
            if child.child_moniker.name().is_empty() {
                result.errors.push(anyhow!(BuildAnalyzerModelError::InvalidChildDecl(
                    child.url.to_string(),
                    instance.moniker().to_string(),
                )));
                continue;
            }

            match self.resolve_child(child, instance, instance_pkg_ctx, decls_by_url) {
                Err(err) => {
                    result.errors.push(err);
                }
                Ok(resolved) => {
                    let resolved_child = Child {
                        child_moniker: child.child_moniker.clone(),
                        url: resolved.url,
                        environment: child.environment.clone(),
                    };
                    match ComponentInstanceForAnalyzer::new_for_child(
                        &resolved_child,
                        resolved.decl.clone(),
                        resolved.config.clone(),
                        resolved.pkg_ctx.origin,
                        Arc::clone(instance),
                        model.policy_checker.clone(),
                        Arc::clone(&model.component_id_index),
                        Arc::clone(dynamic_dictionaries),
                    ) {
                        Ok(child_instance) => {
                            self.add_descendants(
                                &child_instance,
                                &resolved.pkg_ctx,
                                decls_by_url,
                                dynamic_components,
                                dynamic_dictionaries,
                                model,
                                result,
                            );

                            instance.add_child(
                                child.child_moniker.clone(),
                                Arc::clone(&child_instance),
                            );

                            model
                                .instances
                                .insert(child_instance.moniker().clone(), child_instance);
                        }
                        Err(err) => {
                            result.errors.push(anyhow!(err));
                        }
                    }
                }
            }
        }
    }

    fn extract_top_level_pkg_hash(&self, matched_url: &Url) -> Option<Hash> {
        match matched_url.scheme().as_deref() {
            Some("fuchsia-pkg") => {
                AbsoluteComponentUrl::parse(matched_url.as_str()).ok().and_then(|u| u.hash())
            }
            Some("fuchsia-boot") => {
                fuchsia_url::boot::AbsoluteComponentUrl::parse(matched_url.as_str()).ok().and_then(
                    |u| {
                        u.path()
                            .as_ref()
                            .and_then(|p| self.subpackages.bootfs_package_hashes.get(p.as_ref()))
                            .copied()
                    },
                )
            }
            _ => None,
        }
    }

    fn replace_url_fragment(
        base_url: &Url,
        fragment_url: &str,
        parent: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Result<Url, BuildAnalyzerModelError> {
        let err = || {
            BuildAnalyzerModelError::MalformedUrl(
                parent.url().to_string(),
                parent.moniker().to_string(),
            )
        };
        let parsed_base = url::Url::parse(base_url.as_str()).map_err(|_| err())?;
        let joined = parsed_base.join(fragment_url).map_err(|_| err())?;
        Url::new(joined.as_str()).map_err(|_| err())
    }

    fn make_subpackage_display_url(
        ancestor_absolute_url: &Url,
        subpkg_name: &RelativePackageUrl,
        subpkg_hash: Hash,
        resource: &fuchsia_url::Resource,
        parent: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Result<Url, BuildAnalyzerModelError> {
        let err = || {
            BuildAnalyzerModelError::MalformedUrl(
                ancestor_absolute_url.to_string(),
                parent.moniker().to_string(),
            )
        };
        if let Ok(pkg_url) = AbsoluteComponentUrl::parse(ancestor_absolute_url.as_str()) {
            let subpkg_url = AbsoluteComponentUrl::new(
                pkg_url.repository().clone(),
                PackageName::from(subpkg_name.clone()),
                None,
                Some(subpkg_hash),
                resource.as_ref().to_string(),
            )
            .map_err(|_| err())?;
            return Url::new(subpkg_url.to_string()).map_err(|_| err());
        }
        let scheme = ancestor_absolute_url.scheme().ok_or_else(err)?;
        let formatted = format!(
            "{}:///{}?hash={}#{}",
            scheme,
            subpkg_name,
            subpkg_hash,
            resource.percent_encode(),
        );
        Url::new(formatted).map_err(|_| err())
    }

    fn resolve_child<'a>(
        &'a self,
        child: &Child,
        parent: &Arc<ComponentInstanceForAnalyzer>,
        parent_pkg_ctx: &PackageContext,
        decls_by_url: &'a HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
    ) -> Result<ResolvedChild<'a>> {
        let child_url_str = child.url.as_str();
        match url::Url::parse(child_url_str) {
            Ok(_) => match Self::get_decl_with_url_by_url(decls_by_url, &child.url)
                .context("Failed to parse absolute child URL")?
            {
                Some((matched_url, (decl, config))) => {
                    let pkg_hash = self.extract_top_level_pkg_hash(matched_url);
                    let pkg_ctx = PackageContext {
                        origin: PackageOrigin::TopLevel(pkg_hash),
                        ancestor_absolute_url: child.url.clone(),
                    };
                    Ok(ResolvedChild { url: child.url.clone(), decl, config, pkg_ctx })
                }
                None => Err(anyhow!(BuildAnalyzerModelError::ComponentDeclNotFound(
                    child.url.to_string(),
                    parent.moniker().to_string(),
                ))),
            },
            Err(url::ParseError::RelativeUrlWithoutBase) => {
                if child_url_str.starts_with('#') {
                    match parent_pkg_ctx.origin {
                        PackageOrigin::Subpackage(parent_subpkg_hash) => {
                            // Validate and percent-decode `#<fragment>` with the same
                            // `RelativeComponentUrl` rules used for `<subpackage>#<resource>`.
                            let resource =
                                RelativeComponentUrl::parse(&format!("subpackage{child_url_str}"))
                                    .map_err(|_| {
                                        BuildAnalyzerModelError::MalformedUrl(
                                            child.url.to_string(),
                                            parent.moniker().to_string(),
                                        )
                                    })?
                                    .resource()
                                    .clone();
                            let resolved_url = Self::replace_url_fragment(
                                &parent_pkg_ctx.ancestor_absolute_url,
                                &format!("#{}", resource.percent_encode()),
                                parent,
                            )?;
                            match self
                                .subpackages
                                .subpackage_decls
                                .get(&(parent_subpkg_hash, resource.as_ref().to_string()))
                            {
                                Some((decl, config)) => Ok(ResolvedChild {
                                    url: resolved_url.clone(),
                                    decl,
                                    config,
                                    pkg_ctx: PackageContext {
                                        origin: PackageOrigin::Subpackage(parent_subpkg_hash),
                                        ancestor_absolute_url: resolved_url,
                                    },
                                }),
                                None => Err(anyhow!(
                                    BuildAnalyzerModelError::SubpackageComponentDeclNotFound(
                                        resource.as_ref().to_string(),
                                        parent_pkg_ctx.ancestor_absolute_url.to_string(),
                                        parent_subpkg_hash.to_string(),
                                        parent.moniker().to_string(),
                                    )
                                )),
                            }
                        }
                        PackageOrigin::TopLevel(parent_pkg_hash) => {
                            let resolved_url = Self::replace_url_fragment(
                                &parent_pkg_ctx.ancestor_absolute_url,
                                child_url_str,
                                parent,
                            )?;
                            match Self::get_decl_with_url_by_url(decls_by_url, &resolved_url)
                                .context("Failed to parse absolute child URL")?
                            {
                                Some((matched_url, (decl, config))) => {
                                    let pkg_hash = self
                                        .extract_top_level_pkg_hash(matched_url)
                                        .or(parent_pkg_hash);
                                    Ok(ResolvedChild {
                                        url: resolved_url.clone(),
                                        decl,
                                        config,
                                        pkg_ctx: PackageContext {
                                            origin: PackageOrigin::TopLevel(pkg_hash),
                                            ancestor_absolute_url: resolved_url,
                                        },
                                    })
                                }
                                None => {
                                    Err(anyhow!(BuildAnalyzerModelError::ComponentDeclNotFound(
                                        resolved_url.to_string(),
                                        parent.moniker().to_string(),
                                    )))
                                }
                            }
                        }
                    }
                } else {
                    // RFC-0154 relative subpackage URL (`<subpackage>#<resource>`).
                    // Never fall back to `url::Url::join` or global `decls_by_url`.
                    let rel_url = RelativeComponentUrl::parse(child_url_str).map_err(|_| {
                        BuildAnalyzerModelError::MalformedUrl(
                            child.url.to_string(),
                            parent.moniker().to_string(),
                        )
                    })?;
                    let parent_hash = match parent_pkg_ctx.origin {
                        PackageOrigin::TopLevel(Some(h)) | PackageOrigin::Subpackage(h) => h,
                        PackageOrigin::TopLevel(None) => {
                            return Err(anyhow!(BuildAnalyzerModelError::SubpackageNotFound(
                                rel_url.package_url().to_string(),
                                child.child_moniker.to_string(),
                                parent.moniker().to_string(),
                            )));
                        }
                    };
                    let subpkg_hash = self
                        .subpackages
                        .subpackages_by_hash
                        .get(&parent_hash)
                        .and_then(|map| map.get(rel_url.package_url()))
                        .copied()
                        .ok_or_else(|| {
                            BuildAnalyzerModelError::SubpackageNotFound(
                                rel_url.package_url().to_string(),
                                child.child_moniker.to_string(),
                                parent.moniker().to_string(),
                            )
                        })?;
                    let (decl, config) = self
                        .subpackages
                        .subpackage_decls
                        .get(&(subpkg_hash, rel_url.resource().as_ref().to_string()))
                        .ok_or_else(|| {
                            BuildAnalyzerModelError::SubpackageComponentDeclNotFound(
                                rel_url.resource().to_string(),
                                rel_url.package_url().to_string(),
                                subpkg_hash.to_string(),
                                parent.moniker().to_string(),
                            )
                        })?;
                    let display_url = Self::make_subpackage_display_url(
                        &parent_pkg_ctx.ancestor_absolute_url,
                        rel_url.package_url(),
                        subpkg_hash,
                        rel_url.resource(),
                        parent,
                    )?;
                    Ok(ResolvedChild {
                        url: display_url.clone(),
                        decl,
                        config,
                        pkg_ctx: PackageContext {
                            origin: PackageOrigin::Subpackage(subpkg_hash),
                            ancestor_absolute_url: display_url,
                        },
                    })
                }
            }
            Err(_) => Err(anyhow!(BuildAnalyzerModelError::MalformedUrl(
                child.url.to_string(),
                parent.moniker().to_string(),
            ))),
        }
    }

    #[cfg(test)]
    fn get_decl_by_url<'a>(
        decls_by_url: &'a HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
        url: &Url,
    ) -> Result<Option<&'a (ComponentDecl, Option<ConfigFields>)>> {
        Ok(Self::get_decl_with_url_by_url(decls_by_url, url)?.map(|(_, decl)| decl))
    }

    fn get_decl_with_url_by_url<'a>(
        decls_by_url: &'a HashMap<Url, (ComponentDecl, Option<ConfigFields>)>,
        url: &Url,
    ) -> Result<Option<(&'a Url, &'a (ComponentDecl, Option<ConfigFields>))>> {
        // Non-`fuchsia-pkg` URLs are not matched with nuance: they must precisely match an entry
        // in `decls_by_url`.
        if url.scheme().expect("all urls are absolute") != "fuchsia-pkg" {
            return Ok(decls_by_url.get_key_value(url));
        }

        let fuchsia_component_url = AbsoluteComponentUrl::parse(url.as_str())
            .context("Failed to parse component fuchsia-pkg URL as absolute package URL")?;

        // Gather both strong and weak URL matches against `fuchsia_component_url`.
        let decl_url_matches = decls_by_url
            .keys()
            .filter_map(|decl_url| {
                if decl_url.scheme().expect("all urls are absolute") != "fuchsia-pkg" {
                    None
                } else if let Ok(decl_fuchsia_pkg_url) =
                    AbsoluteComponentUrl::parse(decl_url.as_str())
                {
                    match match_absolute_component_urls(
                        &decl_fuchsia_pkg_url,
                        &fuchsia_component_url,
                    ) {
                        PkgUrlMatch::NoMatch => None,
                        pkg_url_match => Some((decl_url, pkg_url_match)),
                    }
                } else {
                    None
                }
            })
            .collect::<Vec<(&Url, PkgUrlMatch)>>();

        // Return best match. Emit warning or error when multiple matches are found.
        if decl_url_matches.len() == 0 {
            return Ok(None);
        } else if decl_url_matches.len() == 1 {
            if decl_url_matches[0].1 == PkgUrlMatch::WeakMatch {
                log::warn!("Weak component URL match: {} matches {}", url, decl_url_matches[0].0);
            }
            return Ok(decls_by_url.get_key_value(decl_url_matches[0].0));
        } else {
            let strong_decl_url_matches = decl_url_matches
                .iter()
                .filter_map(|(url, url_match)| match url_match {
                    PkgUrlMatch::StrongMatch => Some(*url),
                    _ => None,
                })
                .collect::<Vec<&Url>>();

            if strong_decl_url_matches.len() == 0 {
                log::warn!(
                    "Multiple weak component URL matches for {}; matching to first: {}",
                    url,
                    decl_url_matches[0].0
                );
                return Ok(decls_by_url.get_key_value(decl_url_matches[0].0));
            } else {
                if strong_decl_url_matches.len() > 1 {
                    log::error!(
                        "Multiple strong package URL matches for {}; matching to first: {}",
                        url,
                        strong_decl_url_matches[0]
                    );
                }
                return Ok(decls_by_url.get_key_value(strong_decl_url_matches[0]));
            }
        }
    }
}

/// `ComponentModelForAnalyzer` owns a representation of the v2 component graph and
/// supports lookup of component instances by `Moniker`.
#[derive(Debug, Default, Clone)]
pub struct ComponentModelForAnalyzer {
    top_instance: Arc<TopInstanceForAnalyzer>,
    instances: HashMap<Moniker, Arc<ComponentInstanceForAnalyzer>>,
    policy_checker: GlobalPolicyChecker,
    component_id_index: Arc<component_id_index::Index>,
}

impl ComponentModelForAnalyzer {
    /// Returns the number of component instances in the model, not counting the top instance.
    pub fn len(&self) -> usize {
        self.instances.len()
    }

    pub fn get_root_instance(
        self: &Arc<Self>,
    ) -> Result<Arc<ComponentInstanceForAnalyzer>, ComponentInstanceError> {
        self.get_instance(&Moniker::root())
    }

    /// Returns the component instance corresponding to `id` if it is present in the model, or an
    /// `InstanceNotFound` error if not.
    pub fn get_instance(
        self: &Arc<Self>,
        moniker: &Moniker,
    ) -> Result<Arc<ComponentInstanceForAnalyzer>, ComponentInstanceError> {
        match self.instances.get(moniker) {
            Some(instance) => Ok(Arc::clone(instance)),
            None => Err(ComponentInstanceError::instance_not_found(moniker.clone())),
        }
    }

    /// Verifies that every root-reachable static `startup: "eager"` child declaration in the
    /// component model is permitted by `child_policy.eager_startup`.
    ///
    /// Walks static `eager` `ChildDecl` chains starting from the root instance, skipping `lazy`
    /// subtrees and dynamic collection instances (including `/core/session-manager/session:session`
    /// until per-product session allowlists are rolled out). If `child_policy.eager_startup` is
    /// `None` (unconfigured), all eager declarations are permitted and `Ok(())` is returned.
    ///
    /// # Errors
    ///
    /// Returns `Err` containing one [`PolicyError::ChildPolicyDisallowed`] per unlisted
    /// root-reachable static `eager` child declaration.
    pub fn check_eager_startup_policy(self: &Arc<Self>) -> Result<(), Vec<PolicyError>> {
        let Ok(root) = self.get_root_instance() else {
            return Ok(());
        };
        let mut disallowed = Vec::new();
        let mut queue = VecDeque::from([root]);
        while let Some(instance) = queue.pop_front() {
            for child_decl in &instance.decl.children {
                if child_decl.startup != fdecl::StartupMode::Eager {
                    continue;
                }
                let child_name = ChildName::new(child_decl.name.clone(), None);
                let child_moniker = instance.moniker().child(child_name);
                if let Err(err) = self.policy_checker.eager_startup_allowed(&child_moniker) {
                    disallowed.push(err);
                }
                if let Ok(child_instance) = self.get_instance(&child_moniker) {
                    queue.push_back(child_instance);
                }
            }
        }
        if disallowed.is_empty() { Ok(()) } else { Err(disallowed) }
    }

    fn does_child_reference_offer(self: &Arc<Self>, offer: &OfferDecl, child: Moniker) -> bool {
        let instance = if let Ok(i) = self.get_instance(&child.into()) {
            i
        } else {
            // We couldn't find the instance that references this offer.
            return false;
        };

        // Look for a use from parent
        for use_ in &instance.decl.uses {
            if use_.source_name() == offer.target_name() {
                match use_.source() {
                    cm_rust::UseSource::Parent => return true,
                    _ => {}
                }
            }
        }

        // Look for a next offer from parent
        for next_offer in &instance.decl.offers {
            if next_offer.source_name() == offer.target_name() {
                match next_offer.source() {
                    cm_rust::offer::OfferSource::Parent => return true,
                    _ => {}
                }
            }
        }

        return false;
    }

    /// For this offer decl, if the offer target does not reference the capability in its manifest,
    /// attempt to route it and report any errors.
    ///
    /// In other words, this will only verify offer decls that terminate the route chain.
    async fn try_check_offer_capability(
        self: &Arc<Self>,
        offer_decl: &OfferDecl,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Vec<VerifyRouteResult> {
        let target_moniker = target.moniker();

        let offer_target = offer_decl.target();
        let should_check_offer = match offer_target {
            OfferTarget::Child(c) => {
                let child = ChildName::parse(&c.name).unwrap();
                let offer_target_moniker = target_moniker.child(child);

                // This offer should be checked if there is no reference to it in the child.
                !self.does_child_reference_offer(offer_decl, offer_target_moniker)
            }
            OfferTarget::Collection(_) => {
                // Offering to a collection should always cause an offer check.
                true
            }
            OfferTarget::Capability(_) => {
                // Offering to a dictionary (aggregation) should always cause an offer check.
                true
            }
        };

        if should_check_offer {
            self.check_offer_capability(offer_decl, target).await
        } else {
            // This offer decl doesn't need to be checked.
            vec![]
        }
    }

    /// Performs a debug route on the router at `sandbox_path` in the component's sandbox. Policy
    /// checks will be disabled when `skip_policy_check` is true, which is necessary when routing
    /// things from non-terminal points in the route (for example, an offer). A `VerifyRouteResult`
    /// is constructed from the route results and `target_decl`.
    ///
    /// If the route results indicate that the routed capability is a storage capability, then a
    /// second route is performed to find the source of the storage capability's backing directory,
    /// and a second `VerifyRouteResult` is created and returned along with the first.
    ///
    /// It is safe to assume that only one `VerifyRouteResult` will be returned if `target_decl` is
    /// not for a storage capability.
    async fn route_sandbox_path(
        self: &Arc<Self>,
        target: &Arc<ComponentInstanceForAnalyzer>,
        sandbox_path: impl Into<SandboxPath>,
        target_decl: TargetDecl,
        skip_policy_check: bool,
    ) -> Vec<VerifyRouteResult> {
        let mut results = vec![];
        let process_route_result = |res: Result<CapabilitySource, RoutingError>| {
            let self_clone = self.clone();
            let target_decl = target_decl.clone();
            async move {
                let source_check = match res.clone() {
                    Ok(source) => self_clone.check_use_source(&source, target).await,
                    Err(e) => Err(e.into()),
                };
                VerifyRouteResult {
                    using_node: target.moniker().clone(),
                    capability: target_decl.source_name(),
                    target_decl,
                    error: source_check.err(),
                    source: res.clone().ok(),
                }
            }
        };
        let mut request = target_decl.to_route_request();
        request.skip_policy_checks = Some(skip_policy_check);
        let res = debug_route_sandbox_path_with_request(target, sandbox_path, request)
            .now_or_never()
            .expect("future was not ready immediately");
        results.push(process_route_result(res.clone()).await);

        if let Ok(source) = res {
            if let CapabilitySource::Component(ComponentSource {
                capability: ComponentCapability::Storage(storage_decl),
                moniker,
                ..
            }) = &source
            {
                if let Ok(storage_component) = target.find_absolute(moniker).await {
                    let res = debug_route_storage_backing_directory(
                        &storage_component,
                        storage_decl.clone(),
                    )
                    .now_or_never()
                    .expect("future was not ready immediately");
                    results.push(process_route_result(res).await);
                }
            }
        }
        results
    }

    pub async fn check_offer_capability(
        self: &Arc<Self>,
        offer_decl: &OfferDecl,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Vec<VerifyRouteResult> {
        let results = self
            .route_sandbox_path(target, offer_decl, TargetDecl::Offer(offer_decl.clone()), true)
            .await;
        // Ignore any valid routes to void.
        results
            .into_iter()
            .filter(|r| !matches!(r.source, Some(CapabilitySource::Void(_))))
            .collect()
    }

    /// Checks the routing for all capabilities of the specified types that are `used` by `target`.
    pub async fn check_routes_for_instance(
        self: &Arc<Self>,
        target: &Arc<ComponentInstanceForAnalyzer>,
        capability_types: &HashSet<CapabilityTypeName>,
    ) -> HashMap<CapabilityTypeName, Vec<VerifyRouteResult>> {
        let mut results = HashMap::new();
        for capability_type in capability_types.iter() {
            results.insert(capability_type.clone(), vec![]);
        }

        for use_decl in target.decl.uses.iter().filter(|&u| capability_types.contains(&u.into())) {
            let type_results = results
                .get_mut(&CapabilityTypeName::from(use_decl))
                .expect("expected results for capability type");
            for result in self.check_use_capability(use_decl, &target).await {
                type_results.push(result);
            }
        }

        for expose_decl in
            target.decl.exposes.iter().filter(|&e| capability_types.contains(&e.into()))
        {
            let type_results = results
                .get_mut(&CapabilityTypeName::from(expose_decl))
                .expect("expected results for capability type");
            if let Some(result) = self.check_use_exposed_capability(expose_decl, &target).await {
                type_results.push(result);
            }
        }

        for offer_decl in
            target.decl.offers.iter().filter(|&o| capability_types.contains(&o.into()))
        {
            let type_results = results
                .get_mut(&CapabilityTypeName::from(offer_decl))
                .expect("expected results for capability type");
            for result in self.try_check_offer_capability(offer_decl, &target).await {
                type_results.push(result);
            }
        }

        if capability_types.contains(&CapabilityTypeName::Runner) {
            if let Some(ref program) = target.decl.program {
                let type_results = results
                    .get_mut(&CapabilityTypeName::Runner)
                    .expect("expected results for capability type");
                if let Some(result) = self.check_program_runner(program, &target) {
                    type_results.push(result);
                }
            }
        }

        if capability_types.contains(&CapabilityTypeName::Resolver) {
            let type_results = results
                .get_mut(&CapabilityTypeName::Resolver)
                .expect("expected results for capability type");
            type_results.push(self.check_resolver(&target).await);
        }

        results
    }

    pub async fn check_used_path(
        path: &impl IterablePath,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Result<CapabilitySource, RouterError> {
        let sandbox_path = SandboxPath::used_path(path);
        let res = debug_route_sandbox_path(target, sandbox_path)
            .now_or_never()
            .expect("future was not ready immediately");
        res.map_err(Into::into)
    }

    /// Given a `UseDecl` for a capability at an instance `target`, first routes the capability
    /// to its source and then validates the source.
    ///
    /// This returns a vector of route results because some capabilities (storage) cause
    /// multiple route verifications (route storage + backing directory) and both results
    /// are relevant.
    pub async fn check_use_capability(
        self: &Arc<Self>,
        use_decl: &UseDecl,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Vec<VerifyRouteResult> {
        let results = self
            .route_sandbox_path(target, use_decl, TargetDecl::Use(use_decl.clone()), false)
            .await;
        // Ignore any valid routes to void.
        results
            .into_iter()
            .filter(|r| !matches!(r.source, Some(CapabilitySource::Void(_))))
            .collect()
    }

    /// Given a `ExposeDecl` for a capability at an instance `target`, checks whether the capability
    /// can be used from an expose declaration. If so, routes the capability to its source and then
    /// validates the source.
    pub async fn check_use_exposed_capability(
        self: &Arc<Self>,
        expose_decl: &ExposeDecl,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Option<VerifyRouteResult> {
        let mut res = self
            .route_sandbox_path(target, expose_decl, TargetDecl::Expose(expose_decl.clone()), false)
            .await;
        res.pop()
    }

    /// Given a `ProgramDecl` for a component instance, checks whether the specified runner has
    /// a valid capability route.
    pub fn check_program_runner(
        self: &Arc<Self>,
        program_decl: &ProgramDecl,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Option<VerifyRouteResult> {
        match program_decl.runner {
            Some(ref runner) => {
                let use_runner = UseRunnerDecl {
                    source: UseSource::Environment,
                    source_name: runner.clone(),
                    source_dictionary: Default::default(),
                };
                self.route_sandbox_path(
                    target,
                    &UseDecl::Runner(use_runner.clone()),
                    TargetDecl::Use(use_runner.into()),
                    false,
                )
                .now_or_never()
                .expect("future was not ready immediately")
                .pop()
            }
            None => None,
        }
    }

    /// Given a component instance, extracts the URL scheme for that instance and looks for a
    /// resolver for that scheme in the instance's environment, recording an error if none
    /// is found. If a resolver is found, checks that it has a valid capability route.
    pub async fn check_resolver(
        self: &Arc<Self>,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> VerifyRouteResult {
        let scheme = target.url().scheme().expect("all urls are absolute");
        let sandbox_path = SandboxPath::resolver(&scheme);
        let mut res = self
            .route_sandbox_path(
                target,
                sandbox_path,
                TargetDecl::ResolverFromEnvironment(scheme.clone()),
                false,
            )
            .await
            .pop()
            .expect("no route results when checking resolver");
        if let Some(AnalyzerModelError::RoutingError(RoutingError::BedrockNotPresentInDictionary {
            name,
            moniker,
        })) = &res.error
            && name.starts_with("component_input/environment/resolvers/")
            && moniker == &target.moniker().clone().into()
        {
            res.error = Some(AnalyzerModelError::MissingResolverForScheme(
                target.moniker().clone(),
                scheme,
            ));
        }
        res
    }

    // Checks properties of a capability source that are necessary to use the capability
    // and that are possible to verify statically.
    async fn check_use_source(
        &self,
        source: &CapabilitySource,
        target: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Result<(), AnalyzerModelError> {
        match &source {
            CapabilitySource::Component(ComponentSource { moniker, .. }) => {
                let source_component = target.find_absolute(&moniker).await?;
                self.check_executable(&source_component)
            }
            CapabilitySource::Namespace(_) => Ok(()),
            CapabilitySource::Capability(CapabilityToCapabilitySource {
                source_capability,
                moniker: _,
            }) => self.check_capability_source(&source_capability, source.source_moniker()),
            CapabilitySource::Builtin(_) => Ok(()),
            CapabilitySource::Framework(_) => Ok(()),
            CapabilitySource::Void(_) => Ok(()),
            _ => unimplemented![],
        }
    }

    // A helper function validating a source of type `Capability`.
    // The only capability which may have a source of another capability is the `StorageAdmin`
    // protocol. We confirm that the source is a storage capability.
    fn check_capability_source(
        &self,
        source_capability: &ComponentCapability,
        source_moniker: ExtendedMoniker,
    ) -> Result<(), AnalyzerModelError> {
        match source_capability {
            ComponentCapability::Storage(_) | ComponentCapability::Directory(_) => Ok(()),
            _ => Err(AnalyzerModelError::InvalidSourceCapability(
                source_moniker,
                format!("{:?}", source_capability.source_name()),
                "fuchsia.component.StorageAdmin".to_string(),
            )),
        }
    }

    // A helper function checking whether a component instance is executable.
    fn check_executable(
        &self,
        component: &Arc<ComponentInstanceForAnalyzer>,
    ) -> Result<(), AnalyzerModelError> {
        match component.decl.program {
            Some(_) => Ok(()),
            None => {
                Err(AnalyzerModelError::SourceInstanceNotExecutable(component.moniker().clone()))
            }
        }
    }

    /// Resolves the structured configuration of every component instance in the model, grouped
    /// by component URL and then by moniker.
    ///
    /// A component URL can be instantiated at more than one moniker, and the values routed to an
    /// instance by configuration capabilities depend on where it is in the topology, so instances
    /// of the same URL can have different configuration. Every instance is returned separately so
    /// that callers can check all of them.
    pub fn collect_config_by_url(
        &self,
    ) -> anyhow::Result<BTreeMap<String, BTreeMap<Moniker, ConfigFields>>> {
        // Visit instances in a stable order so that errors are reported deterministically.
        let mut instances: Vec<_> = self.instances.iter().collect();
        instances.sort_unstable_by(|(a, _), (b, _)| a.cmp(b));

        let mut configs: BTreeMap<String, BTreeMap<Moniker, ConfigFields>> = BTreeMap::new();
        for (moniker, instance) in instances {
            let mut fields = match instance.config_fields() {
                Some(f) => f.clone(),
                None => {
                    let Some(ref config_decl) = instance.decl.config else {
                        continue;
                    };
                    ConfigFields { fields: Vec::new(), checksum: config_decl.checksum.clone() }
                }
            };

            for use_ in instance.decl.uses.iter() {
                let cm_rust::UseDecl::Config(config) = use_ else {
                    continue;
                };
                let value = match debug_route_sandbox_path(&instance, use_)
                    .now_or_never()
                    .expect("future was not ready immediately")
                {
                    Ok(source) => self.source_to_value(&config.default, source)?,
                    Err(e)
                        if config.availability == Availability::Transitional
                            && e.as_zx_status() == zx_status::Status::NOT_FOUND =>
                    {
                        config.default.clone()
                    }
                    Err(e) => return Err(e.into()),
                };
                let Some(value) = value else {
                    continue;
                };

                let mut new_field = config_encoder::ConfigField {
                    key: config.target_name.clone().into(),
                    value,
                    mutability: Default::default(),
                };

                let mut needs_key = true;
                for field in &mut fields.fields {
                    if field.key != new_field.key {
                        continue;
                    }
                    field.value = new_field.value.clone();
                    needs_key = false;
                }
                if needs_key {
                    // Like component_manager, take the field's mutability from the component's
                    // config schema instead of assuming that it can't be overridden at runtime.
                    let decl_field = instance.decl.config.as_ref().and_then(|config_decl| {
                        config_decl.fields.iter().find(|f| f.key == new_field.key)
                    });
                    if let Some(decl_field) = decl_field {
                        new_field.mutability = decl_field.mutability;
                    }
                    fields.fields.push(new_field);
                }
            }

            configs.entry(instance.url().to_string()).or_default().insert(moniker.clone(), fields);
        }
        Ok(configs)
    }

    fn source_to_value(
        &self,
        default: &Option<cm_rust::ConfigValue>,
        source: CapabilitySource,
    ) -> Result<Option<cm_rust::ConfigValue>, RoutingError> {
        let moniker = source.source_moniker();
        let cap = match source {
            CapabilitySource::Void(_) => {
                return Ok(default.clone());
            }
            CapabilitySource::Capability(CapabilityToCapabilitySource {
                source_capability,
                ..
            }) => source_capability,
            CapabilitySource::Component(ComponentSource { capability, .. }) => capability,
            o => {
                let type_name =
                    o.type_name().map(|t| t.to_string()).unwrap_or_else(|| "<unknown>".to_string());
                return Err(RoutingError::unsupported_route_source(moniker, type_name));
            }
        };

        let name = match cap {
            ComponentCapability::Config(name) => name,
            c => {
                return Err(RoutingError::unsupported_capability_type(moniker, c.type_name()));
            }
        };
        let ExtendedMoniker::ComponentInstance(ref source_moniker) = moniker else {
            return Err(RoutingError::unsupported_route_source(moniker, "component manager"));
        };
        let instance = self.instances.get(source_moniker).ok_or_else(|| {
            RoutingError::from(ComponentInstanceError::instance_not_found(source_moniker.clone()))
        })?;
        for capability in instance.decl.capabilities.iter() {
            if let cm_rust::CapabilityDecl::Config(c) = capability {
                if c.name == name {
                    return Ok(Some(c.value.clone()));
                }
            }
        }
        Ok(Some(cm_rust::ConfigValue::Single(cm_rust::ConfigSingleValue::Bool(true))))
    }
}

#[derive(Clone, Debug)]
pub struct Child {
    pub child_moniker: ChildName,
    pub url: Url,
    pub environment: Option<Name>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use assert_matches::assert_matches;
    use cm_config::RuntimeConfig;
    use cm_rust::{ComponentDecl, RegistrationSource, ResolverRegistration, RunnerRegistration};
    use cm_rust_testing::{
        CapabilityBuilder, ChildBuilder, ComponentDeclBuilder, EnvironmentBuilder, UseBuilder,
    };
    use cm_types::{Name, RelativePath, Url};
    use config_encoder::ConfigFields;
    use fidl_fuchsia_component_decl_common as fdecl;
    use fidl_fuchsia_component_internal_common as component_internal;
    use maplit::hashmap;
    use moniker::{ChildName, ExtendedMoniker, Moniker};
    use routing::bedrock::request_metadata::{resolver_metadata, runner_metadata};
    use routing::component_instance::{ComponentInstanceInterface, ExtendedInstanceInterface};
    use routing::error::ComponentInstanceError;
    use runtime_capabilities::Capability;
    use std::collections::HashMap;
    use std::sync::Arc;

    const TEST_URL_PREFIX: &str = "test:///";
    const BOOT_SCHEME: &str = "fuchsia-boot";

    fn make_test_url(component_name: &str) -> Url {
        Url::new(&format!("{}{}", TEST_URL_PREFIX, component_name)).unwrap()
    }

    fn make_decl_map(
        components: Vec<(&'static str, ComponentDecl)>,
    ) -> HashMap<Url, (ComponentDecl, Option<ConfigFields>)> {
        HashMap::from_iter(
            components.into_iter().map(|(name, decl)| (make_test_url(name), (decl, None))),
        )
    }

    // Builds a model with structure `root -- child`, retrieves each of the 2 resulting component
    // instances, and tests their public methods.
    #[fuchsia::test]
    async fn build_model() -> Result<()> {
        let components = vec![
            ("root", ComponentDeclBuilder::new().child_default("child").build()),
            ("child", ComponentDeclBuilder::new().build()),
        ];

        let config = Arc::new(RuntimeConfig::default());
        let url = make_test_url("root");
        let build_model_result = ModelBuilderForAnalyzer::new(url).build(
            make_decl_map(components),
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 2);

        let root_instance = model.get_instance(&Moniker::root()).expect("root instance");
        let child_instance =
            model.get_instance(&Moniker::parse_str("child").unwrap()).expect("child instance");

        let other_moniker = Moniker::parse_str("other").unwrap();
        let get_other_result = model.get_instance(&other_moniker);
        assert_eq!(
            get_other_result.err().unwrap().to_string(),
            ComponentInstanceError::instance_not_found(
                Moniker::parse_str(&other_moniker.to_string()).unwrap()
            )
            .to_string()
        );

        assert_eq!(root_instance.moniker(), &Moniker::root());
        assert_eq!(child_instance.moniker(), &Moniker::parse_str("child").unwrap());

        match root_instance.try_get_parent()? {
            ExtendedInstanceInterface::AboveRoot(_) => {}
            _ => panic!("root instance's parent should be `AboveRoot`"),
        }
        match child_instance.try_get_parent()? {
            ExtendedInstanceInterface::Component(component) => {
                assert_eq!(component.moniker(), root_instance.moniker());
            }
            _ => panic!("child instance's parent should be root component"),
        }

        let get_child = root_instance
            .get_child_maybe_resolve(&ChildName::try_new("child", None).unwrap())
            .await?;
        assert!(get_child.is_some());
        assert_eq!(get_child.as_ref().unwrap().moniker(), child_instance.moniker());

        Ok(())
    }

    // Builds a model with structure `root -- child` where the child's URL is expressed in
    // the root manifest as a relative URL.
    #[fuchsia::test]
    fn build_model_with_relative_url() {
        let root_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("child").url("#child").build())
            .build();
        let child_decl = ComponentDeclBuilder::new().build();
        let root_url = make_test_url("root");
        let absolute_child_url = Url::new(&format!("{}#child", root_url)).unwrap();

        let mut decls_by_url = HashMap::new();
        decls_by_url.insert(root_url.clone(), (root_decl, None));
        decls_by_url.insert(absolute_child_url.clone(), (child_decl, None));

        let config = Arc::new(RuntimeConfig::default());
        let build_model_result = ModelBuilderForAnalyzer::new(root_url).build(
            decls_by_url,
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 2);

        let child_instance =
            model.get_instance(&Moniker::parse_str("child").unwrap()).expect("child instance");

        assert_eq!(child_instance.url(), &absolute_child_url);
    }

    // Spot-checks that `route_capability` returns immediately when routing a capability from a
    // `ComponentInstanceForAnalyzer`. In addition, updates to that method should
    // be reviewed to make sure that this property holds; otherwise, `ComponentModelForAnalyzer`'s
    // sync methods may panic.
    #[fuchsia::test]
    fn route_capability_is_sync() {
        let components = vec![("root", ComponentDeclBuilder::new().build())];

        let config = Arc::new(RuntimeConfig::default());
        let url = make_test_url("root");
        let build_model_result = ModelBuilderForAnalyzer::new(url).build(
            make_decl_map(components),
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 1);

        let root_instance = model.get_instance(&Moniker::root()).expect("root instance");

        // Panics if the future returned by `route_sandbox_path` was not ready immediately.
        // If no panic, discard the result.
        let _ = model
            .route_sandbox_path(
                &root_instance,
                SandboxPath::used_path(&RelativePath::new("svc/hippo").unwrap()),
                TargetDecl::Use(
                    UseBuilder::protocol()
                        .name("bar_svc")
                        .path("/svc/hippo")
                        .source(cm_rust::UseSource::Parent)
                        .build(),
                ),
                false,
            )
            .now_or_never()
            .expect("routing didn't finish immediately");
    }

    #[fuchsia::test]
    fn config_capability_overrides() {
        let package_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Uint8(1).into();
        let config_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Uint8(2).into();

        let config = Arc::new(RuntimeConfig::default());
        let cm_url = make_test_url("root");

        let decl = ComponentDeclBuilder::new()
            .capability(
                CapabilityBuilder::config().name("my_config").value(config_value.clone().into()),
            )
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Self_)
                    .config_type(cm_rust::ConfigValueType::Uint8),
            )
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(
            make_test_url("root"),
            (
                decl,
                Some(ConfigFields {
                    fields: vec![config_encoder::ConfigField {
                        key: "config".into(),
                        value: package_value,
                        mutability: Default::default(),
                    }],
                    checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                }),
            ),
        );

        let build_model_result = ModelBuilderForAnalyzer::new(cm_url.clone()).build(
            decl_map,
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 1);

        let config = model.collect_config_by_url().unwrap();
        let config = config.get(cm_url.as_str()).unwrap().get(&Moniker::root()).unwrap();
        assert_eq!(config.fields.len(), 1);
        assert_eq!(config.fields[0].key.as_str(), "config");
        assert_eq!(config.fields[0].value, config_value);
    }

    // This checks that a component works successfully with just config capabilities
    // and no Config Value File.
    #[fuchsia::test]
    fn config_capability_only() {
        let config_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Uint8(2).into();

        let config = Arc::new(RuntimeConfig::default());
        let cm_url = make_test_url("root");

        let decl = ComponentDeclBuilder::new()
            .capability(
                CapabilityBuilder::config().name("my_config").value(config_value.clone().into()),
            )
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Self_)
                    .config_type(cm_rust::ConfigValueType::Uint8),
            )
            .config(cm_rust::ConfigDecl {
                fields: Box::from([]),
                checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                value_source: cm_rust::ConfigValueSource::Capabilities(Default::default()),
            })
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(make_test_url("root"), (decl, None));

        let build_model_result = ModelBuilderForAnalyzer::new(cm_url.clone()).build(
            decl_map,
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 1);

        let config = model.collect_config_by_url().unwrap();
        let config = config.get(cm_url.as_str()).unwrap().get(&Moniker::root()).unwrap();
        assert_eq!(config.fields.len(), 1);
        assert_eq!(config.fields[0].key.as_str(), "config");
        assert_eq!(config.fields[0].value, config_value);
    }

    #[fuchsia::test]
    fn config_capability_optional_from_void() {
        let package_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Uint8(1).into();

        let config = Arc::new(RuntimeConfig::default());
        let cm_url = make_test_url("root");

        // Create and  add the root cml.
        let decl = ComponentDeclBuilder::new()
            .child(
                cm_rust_testing::ChildBuilder::new()
                    .name("child")
                    .url(&make_test_url("child").to_string()),
            )
            .offer(
                cm_rust_testing::OfferBuilder::config()
                    .source(cm_rust::offer::OfferSource::Void)
                    .name("my_config")
                    .target(cm_rust::offer::OfferTarget::Child(cm_rust::ChildRef {
                        name: "child".parse().unwrap(),
                        collection: None,
                    }))
                    .availability(cm_rust::Availability::Optional),
            )
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(make_test_url("root"), (decl, None));

        // Create and add the child CML.
        let child_url = Url::new(make_test_url("child").to_string())
            .expect("failed to parse root component url");
        let decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Parent)
                    .availability(cm_rust::Availability::Optional)
                    .config_type(cm_rust::ConfigValueType::Uint8),
            )
            .build();

        decl_map.insert(
            make_test_url("child"),
            (
                decl,
                Some(ConfigFields {
                    fields: vec![config_encoder::ConfigField {
                        key: "config".into(),
                        value: package_value.clone(),
                        mutability: Default::default(),
                    }],
                    checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                }),
            ),
        );

        let build_model_result = ModelBuilderForAnalyzer::new(cm_url).build(
            decl_map,
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 2);

        let config = model.collect_config_by_url().unwrap();
        let child_moniker = Moniker::parse_str("child").unwrap();
        let config = config.get(child_url.as_str()).unwrap().get(&child_moniker).unwrap();
        assert_eq!(config.fields.len(), 1);
        assert_eq!(config.fields[0].key.as_str(), "config");
        assert_eq!(config.fields[0].value, package_value);
    }

    #[fuchsia::test]
    fn config_capability_routing_error() {
        let config = Arc::new(RuntimeConfig::default());
        let cm_url = make_test_url("root");

        let decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Parent)
                    .config_type(cm_rust::ConfigValueType::Uint8),
            )
            .config(cm_rust::ConfigDecl {
                fields: Box::from([]),
                checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                value_source: cm_rust::ConfigValueSource::Capabilities(Default::default()),
            })
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(make_test_url("root"), (decl, None));

        let build_model_result = ModelBuilderForAnalyzer::new(cm_url).build(
            decl_map,
            config,
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 1);

        assert_matches!(model.collect_config_by_url(), Err(_));
    }

    // Builds a model with structure `root -- {first, second}` where both children have the same
    // URL and are offered different values for the same configuration capability. Checks that the
    // configuration of each instance is collected separately, rather than one instance's
    // configuration replacing the other's.
    #[fuchsia::test]
    fn config_capability_differs_per_instance() {
        let first_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Bool(false).into();
        let second_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Bool(true).into();
        let root_url = make_test_url("root");
        let child_url = make_test_url("child");

        let root_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("first").url(child_url.as_str()))
            .child(ChildBuilder::new().name("second").url(child_url.as_str()))
            .capability(CapabilityBuilder::config().name("first_value").value(first_value.clone()))
            .capability(
                CapabilityBuilder::config().name("second_value").value(second_value.clone()),
            )
            .offer(
                cm_rust_testing::OfferBuilder::config()
                    .name("first_value")
                    .target_name("my_config")
                    .source(cm_rust::offer::OfferSource::Self_)
                    .target_static_child("first"),
            )
            .offer(
                cm_rust_testing::OfferBuilder::config()
                    .name("second_value")
                    .target_name("my_config")
                    .source(cm_rust::offer::OfferSource::Self_)
                    .target_static_child("second"),
            )
            .build();
        let child_decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Parent)
                    .config_type(cm_rust::ConfigValueType::Bool),
            )
            .config(cm_rust::ConfigDecl {
                fields: Box::from([cm_rust::ConfigField {
                    key: "config".into(),
                    type_: cm_rust::ConfigValueType::Bool,
                    mutability: Default::default(),
                }]),
                checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                value_source: cm_rust::ConfigValueSource::Capabilities(Default::default()),
            })
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(root_url.clone(), (root_decl, None));
        decl_map.insert(child_url.clone(), (child_decl, None));

        let build_model_result = ModelBuilderForAnalyzer::new(root_url).build(
            decl_map,
            Arc::new(RuntimeConfig::default()),
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 3);

        let config = model.collect_config_by_url().unwrap();
        let instances = config.get(child_url.as_str()).unwrap();
        let values: Vec<_> = instances
            .iter()
            .map(|(moniker, config)| {
                assert_eq!(config.fields.len(), 1);
                assert_eq!(config.fields[0].key.as_str(), "config");
                (moniker.to_string(), config.fields[0].value.clone())
            })
            .collect();
        assert_eq!(
            values,
            vec![("first".to_string(), first_value), ("second".to_string(), second_value)]
        );
    }

    // Checks that a field provided by a configuration capability has the mutability declared for
    // it in the component's config schema.
    #[fuchsia::test]
    fn config_capability_uses_schema_mutability() {
        let config_value: cm_rust::ConfigValue = cm_rust::ConfigSingleValue::Uint8(2).into();
        let cm_url = make_test_url("root");

        let decl = ComponentDeclBuilder::new()
            .capability(CapabilityBuilder::config().name("my_config").value(config_value.clone()))
            .use_(
                UseBuilder::config()
                    .name("my_config")
                    .target_name("config")
                    .source(cm_rust::UseSource::Self_)
                    .config_type(cm_rust::ConfigValueType::Uint8),
            )
            .config(cm_rust::ConfigDecl {
                fields: Box::from([cm_rust::ConfigField {
                    key: "config".into(),
                    type_: cm_rust::ConfigValueType::Uint8,
                    mutability: cm_rust::ConfigMutability::PARENT,
                }]),
                checksum: cm_rust::ConfigChecksum::Sha256([0; 32]),
                value_source: cm_rust::ConfigValueSource::Capabilities(Default::default()),
            })
            .build();

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(cm_url.clone(), (decl, None));

        let build_model_result = ModelBuilderForAnalyzer::new(cm_url.clone()).build(
            decl_map,
            Arc::new(RuntimeConfig::default()),
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();

        let config = model.collect_config_by_url().unwrap();
        let config = config.get(cm_url.as_str()).unwrap().get(&Moniker::root()).unwrap();
        assert_eq!(config.fields.len(), 1);
        assert_eq!(config.fields[0].key.as_str(), "config");
        assert_eq!(config.fields[0].value, config_value);
        assert_eq!(config.fields[0].mutability, cm_rust::ConfigMutability::PARENT);
    }

    // Builds a model with structure `root -- child` in which the child environment extends the root's.
    // Checks that the child has access to the inherited runner and resolver registrations through its
    // environment.
    #[fuchsia::test]
    async fn environment_inherits() -> Result<()> {
        let child_env_name = "child_env";
        let child_runner_registration = RunnerRegistration {
            source_name: "child_env_runner".parse().unwrap(),
            source: RegistrationSource::Self_,
            target_name: "child_env_runner".parse().unwrap(),
        };
        let child_resolver_registration = ResolverRegistration {
            resolver: "child_env_resolver".parse().unwrap(),
            source: RegistrationSource::Self_,
            scheme: "child_resolver_scheme".into(),
        };

        let components = vec![
            (
                "root",
                ComponentDeclBuilder::new()
                    .child(ChildBuilder::new().name("child").environment(child_env_name))
                    .capability(
                        CapabilityBuilder::resolver()
                            .name("child_env_resolver")
                            .path("/svc/child_env_resolver"),
                    )
                    .capability(
                        CapabilityBuilder::runner()
                            .name("child_env_runner")
                            .path("/svc/child_env_runner"),
                    )
                    .environment(
                        EnvironmentBuilder::new()
                            .name(child_env_name)
                            .extends(fdecl::EnvironmentExtends::Realm)
                            .resolver(child_resolver_registration.clone())
                            .runner(child_runner_registration.clone()),
                    )
                    .build(),
            ),
            ("child", ComponentDeclBuilder::new().build()),
        ];

        // Set up the RuntimeConfig to register the `fuchsia-boot` resolver as a built-in,
        // in addition to `builtin_runner`.
        let mut config = RuntimeConfig::default();
        config.builtin_boot_resolver = component_internal::BuiltinBootResolver::Boot;

        let builtin_runner_name: Name = "builtin_elf_runner".parse().unwrap();
        let builtin_runner_decl = cm_rust::CapabilityDecl::Runner(cm_rust::RunnerDecl {
            name: builtin_runner_name.clone(),
            source_path: None,
        });
        let builtin_resolver_name: Name = BOOT_SCHEME.parse().unwrap();
        let builtin_resolver_decl = cm_rust::CapabilityDecl::Resolver(cm_rust::ResolverDecl {
            name: builtin_resolver_name.clone(),
            source_path: None,
        });
        config.builtin_capabilities = vec![builtin_runner_decl, builtin_resolver_decl];

        let cm_url = make_test_url("root");
        let build_model_result = ModelBuilderForAnalyzer::new(cm_url).build(
            make_decl_map(components),
            Arc::new(config),
            Arc::new(component_id_index::Index::default()),
        );
        assert_eq!(build_model_result.errors.len(), 0);
        assert!(build_model_result.model.is_some());
        let model = build_model_result.model.unwrap();
        assert_eq!(model.len(), 2);

        let child_instance =
            model.get_instance(&Moniker::parse_str("child").unwrap()).expect("child instance");

        let environment = child_instance
            .component_sandbox()
            .await
            .expect("failed to get sandbox")
            .component_input
            .environment();
        let runner_router_capability =
            environment.runners().get(&child_runner_registration.target_name).unwrap();
        let Capability::ConnectorRouter(runner_router) = runner_router_capability else {
            panic!("unexpected capability for runner");
        };
        let request = runner_metadata(cm_rust::Availability::Required);
        let source = runner_router
            .route_debug(request, child_instance.as_weak().into())
            .await
            .expect("unexpected response");
        assert_eq!(source.source_moniker(), Moniker::root().into());

        let resolver_router_capability = environment
            .resolvers()
            .get(&Name::new(&child_resolver_registration.scheme).unwrap())
            .unwrap();
        let Capability::ConnectorRouter(resolver_router) = resolver_router_capability else {
            panic!("unexpected capability for resolver");
        };
        let request = resolver_metadata(cm_rust::Availability::Required);
        let source = resolver_router
            .route_debug(request, child_instance.as_weak().into())
            .await
            .expect("unexpected response");
        assert_eq!(source.source_moniker(), Moniker::root().into());

        let runner_router_capability =
            environment.runners().get(&child_runner_registration.target_name).unwrap();
        let Capability::ConnectorRouter(runner_router) = runner_router_capability else {
            panic!("unexpected capability for runner");
        };
        let request = runner_metadata(cm_rust::Availability::Required);
        let source = runner_router
            .route_debug(request, child_instance.as_weak().into())
            .await
            .expect("unexpected response");
        assert_eq!(source.source_moniker(), Moniker::root().into());

        let runner_router_capability = environment.runners().get(&builtin_runner_name).unwrap();
        let Capability::ConnectorRouter(runner_router) = runner_router_capability else {
            panic!("unexpected capability for runner");
        };
        let request = runner_metadata(cm_rust::Availability::Required);
        let source = runner_router
            .route_debug(request, child_instance.as_weak().into())
            .await
            .expect("unexpected response");
        assert_eq!(source.source_moniker(), ExtendedMoniker::ComponentManager);

        let scheme_name = Name::new(&*BOOT_SCHEME).unwrap();
        let resolver_router_capability = environment.resolvers().get(&scheme_name).unwrap();
        let Capability::ConnectorRouter(resolver_router) = resolver_router_capability else {
            panic!("unexpected capability for resolver");
        };
        let request = resolver_metadata(cm_rust::Availability::Required);
        let source = resolver_router
            .route_debug(request, child_instance.as_weak().into())
            .await
            .expect("unexpected response");
        assert_eq!(source.source_moniker(), ExtendedMoniker::ComponentManager);

        Ok(())
    }

    fn decl(id: &str) -> ComponentDecl {
        // Identify decls by a single child named `id`.
        ComponentDeclBuilder::new().child_default(id).build()
    }

    #[fuchsia::test]
    fn get_decl_by_url_none() {
        let beta_beta_urls = vec![
            Url::new("fuchsia-pkg://test.fuchsia.com/beta#beta.cm").unwrap(),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#beta.cm").unwrap(),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap(),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap(),
        ];
        let decls_by_url_no_beta_beta = hashmap! {
            Url::new("fuchsia-pkg://test.fuchsia.com/alpha#beta.cm").unwrap() => (decl("alpha_beta"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#alpha.cm").unwrap() => (decl("beta_alpha"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/gamma?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap() => (decl("gamma_beta"), None),
        };

        for beta_beta_url in beta_beta_urls.iter() {
            let result =
                ModelBuilderForAnalyzer::get_decl_by_url(&decls_by_url_no_beta_beta, beta_beta_url);
            assert!(result.is_ok());
            assert_eq!(None, result.ok().unwrap());
        }
    }

    #[fuchsia::test]
    fn get_decl_by_url_fuchsia_boot() {
        let fuchsia_boot_url = Url::new("fuchsia-boot:///#meta/boot.cm").unwrap();
        let fuchsia_boot_component = decl("boot");
        let decls_by_url_with_fuchsia_boot = hashmap! {
            Url::new("fuchsia-pkg://test.fuchsia.com/alpha#beta.cm").unwrap() => (decl("alpha_beta"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#alpha.cm").unwrap() => (decl("beta_alpha"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/gamma?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap() => (decl("gamma_beta"), None),
            fuchsia_boot_url.clone() => (fuchsia_boot_component.clone(), None),
        };

        let result = ModelBuilderForAnalyzer::get_decl_by_url(
            &decls_by_url_with_fuchsia_boot,
            &fuchsia_boot_url,
        );

        assert!(result.is_ok());
        assert_eq!(Some(&(fuchsia_boot_component, None)), result.ok().unwrap());
    }

    #[fuchsia::test]
    fn get_decl_by_url_bad_url() {
        let bad_url =
            Url::new("fuchsia-pkg:///test.fuchsia.com/alpha?hash=notahexvalue#meta/alpha.cm")
                .unwrap();
        let empty_decls_by_url = hashmap! {};

        let result = ModelBuilderForAnalyzer::get_decl_by_url(&empty_decls_by_url, &bad_url);

        assert!(result.is_err());
    }

    #[fuchsia::test]
    fn get_decl_by_url_strong() {
        let beta_beta_url = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_decl = decl("beta_beta");
        let decls_by_url_with_beta_beta = hashmap! {
            Url::new("fuchsia-pkg://test.fuchsia.com/alpha#beta.cm").unwrap() => (decl("alpha_beta"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#alpha.cm").unwrap() => (decl("beta_alpha"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/gamma?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap() => (decl("gamma_beta"), None),
            beta_beta_url.clone() => (beta_beta_decl.clone(), None),
        };

        let result =
            ModelBuilderForAnalyzer::get_decl_by_url(&decls_by_url_with_beta_beta, &beta_beta_url);

        assert!(result.is_ok());
        assert_eq!(Some(&(beta_beta_decl, None)), result.ok().unwrap());
    }

    #[fuchsia::test]
    fn get_decl_by_url_strongest() {
        let beta_beta_strong_url = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_strong_decl = decl("beta_beta_strong");
        let beta_beta_weak_url_1 =
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#beta.cm").unwrap();
        let beta_beta_weak_decl_1 = decl("beta_beta_weak_1");
        let beta_beta_weak_url_2 = Url::new("fuchsia-pkg://test.fuchsia.com/beta?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_weak_decl_2 = decl("beta_beta_weak_2");
        let beta_beta_weak_url_3 = Url::new("fuchsia-pkg://test.fuchsia.com/beta#beta.cm").unwrap();
        let beta_beta_weak_decl_3 = decl("beta_beta_weak_3");
        let decls_by_url_with_4_beta_betas = hashmap! {
            beta_beta_weak_url_1 => (beta_beta_weak_decl_1, None),
            beta_beta_weak_url_2 => (beta_beta_weak_decl_2, None),
            beta_beta_weak_url_3 => (beta_beta_weak_decl_3, None),
            beta_beta_strong_url.clone() => (beta_beta_strong_decl.clone(), None),
        };

        let result = ModelBuilderForAnalyzer::get_decl_by_url(
            &decls_by_url_with_4_beta_betas,
            &beta_beta_strong_url,
        );

        assert!(result.is_ok());
        assert_eq!(Some(&(beta_beta_strong_decl, None)), result.ok().unwrap());
    }

    #[fuchsia::test]
    fn get_decl_by_url_weak() {
        let beta_beta_strong_url = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_weak_url = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_decl = decl("beta_beta");
        let decls_by_url_with_strong_beta_beta = hashmap! {
            Url::new("fuchsia-pkg://test.fuchsia.com/alpha#beta.cm").unwrap() => (decl("alpha_beta"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#alpha.cm").unwrap() => (decl("beta_alpha"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/gamma?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap() => (decl("gamma_beta"), None),
            beta_beta_strong_url.clone() => (beta_beta_decl.clone(), None),
        };

        let result = ModelBuilderForAnalyzer::get_decl_by_url(
            &decls_by_url_with_strong_beta_beta,
            &beta_beta_weak_url,
        );

        assert!(result.is_ok());
        assert_eq!(Some(&(beta_beta_decl, None)), result.ok().unwrap());
    }

    #[fuchsia::test]
    fn get_decl_by_url_weak_any() {
        let beta_beta_url_1 = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_decl_1 = decl("beta_beta_strong");
        let beta_beta_url_2 = Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#beta.cm").unwrap();
        let beta_beta_decl_2 = decl("beta_beta_weak_1");
        let beta_beta_url_3 = Url::new("fuchsia-pkg://test.fuchsia.com/beta?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap();
        let beta_beta_decl_3 = decl("beta_beta_weak_2");
        let beta_beta_weakest_url =
            Url::new("fuchsia-pkg://test.fuchsia.com/beta#beta.cm").unwrap();
        let decls_by_url_3_weak_matches = hashmap! {
            Url::new("fuchsia-pkg://test.fuchsia.com/alpha#beta.cm").unwrap() => (decl("alpha_beta"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/beta/0#alpha.cm").unwrap() => (decl("beta_alpha"), None),
            Url::new("fuchsia-pkg://test.fuchsia.com/gamma?hash=0000000000000000000000000000000000000000000000000000000000000000#beta.cm").unwrap() => (decl("gamma_beta"), None),
            beta_beta_url_1 => (beta_beta_decl_1.clone(), None),
            beta_beta_url_2 => (beta_beta_decl_2.clone(), None),
            beta_beta_url_3 => (beta_beta_decl_3.clone(), None),
        };

        let result = ModelBuilderForAnalyzer::get_decl_by_url(
            &decls_by_url_3_weak_matches,
            &beta_beta_weakest_url,
        );

        assert!(result.is_ok());
        let actual_decl = result.ok().unwrap().unwrap();
        assert!(
            beta_beta_decl_1 == actual_decl.0
                || beta_beta_decl_2 == actual_decl.0
                || beta_beta_decl_3 == actual_decl.0
        );
    }

    #[fuchsia::test]
    fn check_eager_startup_policy_enforces_root_reachable_static_eager_chains() {
        let root_url = make_test_url("root");
        let core_url = make_test_url("core");
        let allowed_url = make_test_url("allowed");
        let unlisted_url = make_test_url("unlisted");
        let lazy_parent_url = make_test_url("lazy_parent");
        let internal_helper_url = make_test_url("internal_helper");

        let mut decl_map = HashMap::<Url, (ComponentDecl, Option<ConfigFields>)>::new();
        decl_map.insert(
            root_url.clone(),
            (
                ComponentDeclBuilder::new()
                    .child(ChildBuilder::new().name("core").url(core_url.as_str()).eager())
                    .child(ChildBuilder::new().name("lazy_parent").url(lazy_parent_url.as_str()))
                    .build(),
                None,
            ),
        );
        decl_map.insert(
            core_url,
            (
                ComponentDeclBuilder::new()
                    .child(ChildBuilder::new().name("allowed").url(allowed_url.as_str()).eager())
                    .child(ChildBuilder::new().name("unlisted").url(unlisted_url.as_str()).eager())
                    .build(),
                None,
            ),
        );
        decl_map.insert(allowed_url, (ComponentDeclBuilder::new().build(), None));
        decl_map.insert(unlisted_url, (ComponentDeclBuilder::new().build(), None));
        decl_map.insert(
            lazy_parent_url,
            (
                ComponentDeclBuilder::new()
                    .child(
                        ChildBuilder::new()
                            .name("internal_helper")
                            .url(internal_helper_url.as_str())
                            .eager(),
                    )
                    .build(),
                None,
            ),
        );
        decl_map.insert(internal_helper_url, (ComponentDeclBuilder::new().build(), None));

        let runtime_config = RuntimeConfig {
            security_policy: Arc::new(cm_config::SecurityPolicy {
                child_policy: cm_config::ChildPolicyAllowlists {
                    reboot_on_terminate: vec![],
                    eager_startup: Some(vec![
                        cm_config::AllowlistEntryBuilder::new().exact("core").build(),
                        cm_config::AllowlistEntryBuilder::new()
                            .exact("core")
                            .exact("allowed")
                            .build(),
                    ]),
                },
                ..Default::default()
            }),
            ..Default::default()
        };

        let model = ModelBuilderForAnalyzer::new(root_url)
            .build(
                decl_map,
                Arc::new(runtime_config),
                Arc::new(component_id_index::Index::default()),
            )
            .model
            .unwrap();

        let errs = model.check_eager_startup_policy().unwrap_err();
        assert_eq!(errs.len(), 1);
        assert_eq!(
            errs[0],
            PolicyError::ChildPolicyDisallowed {
                policy: "eager_startup".to_owned(),
                moniker: Moniker::try_from(["core", "unlisted"]).unwrap(),
            }
        );
    }

    #[fuchsia::test]
    fn build_model_with_unpinned_parent_and_subpackage() {
        let root_url = Url::new("fuchsia-boot:///root#meta/root.cm").unwrap();
        let parent_unpinned_url =
            Url::new("fuchsia-pkg://fuchsia.com/parent#meta/parent.cm").unwrap();
        let parent_hash = Hash::from([0x11; 32]);
        let parent_pinned_url = Url::new(format!(
            "fuchsia-pkg://fuchsia.com/parent/0?hash={parent_hash}#meta/parent.cm"
        ))
        .unwrap();
        let helper_hash = Hash::from([0x22; 32]);

        let root_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("parent").url(parent_unpinned_url.as_str()))
            .build();
        let parent_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("helper").url("helper#meta/helper.cm"))
            .build();
        let helper_decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::protocol()
                    .name("fuchsia.example.Helper")
                    .path("/svc/fuchsia.example.Helper")
                    .source(cm_rust::UseSource::Parent),
            )
            .build();

        let decls_by_url = hashmap! {
            root_url.clone() => (root_decl, None),
            parent_pinned_url => (parent_decl, None),
        };
        let subpackages = SubpackageCatalog {
            subpackages_by_hash: hashmap! {
                parent_hash => hashmap! {
                    "helper".parse::<RelativePackageUrl>().unwrap() => helper_hash,
                },
            },
            bootfs_package_hashes: HashMap::new(),
            subpackage_decls: hashmap! {
                (helper_hash, "meta/helper.cm".to_string()) => (helper_decl.clone(), None),
            },
        };

        let build_result =
            ModelBuilderForAnalyzer::new(root_url).with_subpackages(subpackages).build(
                decls_by_url,
                Arc::new(RuntimeConfig::default()),
                Arc::new(component_id_index::Index::default()),
            );
        assert!(build_result.errors.is_empty(), "unexpected errors: {:?}", build_result.errors);
        let model = build_result.model.expect("model built");
        assert_eq!(model.len(), 3);

        let parent_instance =
            model.get_instance(&Moniker::parse_str("parent").unwrap()).expect("parent instance");
        assert_eq!(parent_instance.url(), &parent_unpinned_url);
        assert_eq!(parent_instance.package_origin(), PackageOrigin::TopLevel(Some(parent_hash)));

        let helper_instance = model
            .get_instance(&Moniker::parse_str("parent/helper").unwrap())
            .expect("helper instance");
        assert_eq!(helper_instance.package_origin(), PackageOrigin::Subpackage(helper_hash));
        assert_eq!(
            helper_instance.url().as_str(),
            format!("fuchsia-pkg://fuchsia.com/helper?hash={helper_hash}#meta/helper.cm")
        );
        assert_eq!(helper_instance.decl_for_testing(), &helper_decl);
    }

    #[fuchsia::test]
    fn build_model_subpackage_alias_collision_and_fail_closed() {
        let root_url = Url::new("fuchsia-boot:///root#meta/root.cm").unwrap();
        let pkg_a_hash = Hash::from([0x1a; 32]);
        let pkg_b_hash = Hash::from([0x1b; 32]);
        let pkg_c_hash = Hash::from([0x1c; 32]);
        let top_helper_hash = Hash::from([0x99; 32]);
        let sub_a_hash = Hash::from([0x2a; 32]);
        let sub_b_hash = Hash::from([0x2b; 32]);

        let root_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("a").url("fuchsia-pkg://fuchsia.com/pkg-a#meta/a.cm"))
            .child(ChildBuilder::new().name("b").url("fuchsia-pkg://fuchsia.com/pkg-b#meta/b.cm"))
            .child(ChildBuilder::new().name("c").url("fuchsia-pkg://fuchsia.com/pkg-c#meta/c.cm"))
            .build();
        let parent_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("child").url("helper#meta/helper.cm"))
            .build();
        let sub_a_decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::protocol()
                    .name("fuchsia.test.OnlyA")
                    .path("/svc/fuchsia.test.OnlyA")
                    .source(cm_rust::UseSource::Parent),
            )
            .build();
        let sub_b_decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::protocol()
                    .name("fuchsia.test.OnlyB")
                    .path("/svc/fuchsia.test.OnlyB")
                    .source(cm_rust::UseSource::Parent),
            )
            .build();
        let top_helper_decl = ComponentDeclBuilder::new()
            .use_(
                UseBuilder::protocol()
                    .name("fuchsia.test.TopLevel")
                    .path("/svc/fuchsia.test.TopLevel")
                    .source(cm_rust::UseSource::Parent),
            )
            .build();

        let decls_by_url = hashmap! {
            root_url.clone() => (root_decl, None),
            Url::new(format!("fuchsia-pkg://fuchsia.com/pkg-a/0?hash={pkg_a_hash}#meta/a.cm")).unwrap() => (parent_decl.clone(), None),
            Url::new(format!("fuchsia-pkg://fuchsia.com/pkg-b/0?hash={pkg_b_hash}#meta/b.cm")).unwrap() => (parent_decl.clone(), None),
            Url::new(format!("fuchsia-pkg://fuchsia.com/pkg-c/0?hash={pkg_c_hash}#meta/c.cm")).unwrap() => (parent_decl, None),
            // Top-level package sharing the alias name `helper` must never shadow or rescue a missing subpackage.
            Url::new(format!("fuchsia-pkg://fuchsia.com/helper/0?hash={top_helper_hash}#meta/helper.cm")).unwrap() => (top_helper_decl, None),
        };
        let subpackages = SubpackageCatalog {
            subpackages_by_hash: hashmap! {
                pkg_a_hash => hashmap! {
                    "helper".parse::<RelativePackageUrl>().unwrap() => sub_a_hash,
                },
                pkg_b_hash => hashmap! {
                    "helper".parse::<RelativePackageUrl>().unwrap() => sub_b_hash,
                },
                // pkg_c intentionally does NOT declare `helper` as a subpackage.
            },
            bootfs_package_hashes: HashMap::new(),
            subpackage_decls: hashmap! {
                (sub_a_hash, "meta/helper.cm".to_string()) => (sub_a_decl.clone(), None),
                (sub_b_hash, "meta/helper.cm".to_string()) => (sub_b_decl.clone(), None),
            },
        };

        let build_result =
            ModelBuilderForAnalyzer::new(root_url).with_subpackages(subpackages).build(
                decls_by_url,
                Arc::new(RuntimeConfig::default()),
                Arc::new(component_id_index::Index::default()),
            );

        // Exactly one error: `c/child` failed closed with `SubpackageNotFound` rather than
        // falling back to top-level `fuchsia-pkg://fuchsia.com/helper`.
        assert_eq!(build_result.errors.len(), 1, "errors: {:?}", build_result.errors);
        assert_matches!(
            build_result.errors[0].downcast_ref::<BuildAnalyzerModelError>(),
            Some(BuildAnalyzerModelError::SubpackageNotFound(subpkg, child, parent))
                if subpkg == "helper" && child == "child" && parent == "c"
        );

        let model = build_result.model.expect("model built");
        let a_child = model.get_instance(&Moniker::parse_str("a/child").unwrap()).unwrap();
        let b_child = model.get_instance(&Moniker::parse_str("b/child").unwrap()).unwrap();
        assert_eq!(a_child.package_origin(), PackageOrigin::Subpackage(sub_a_hash));
        assert_eq!(a_child.decl_for_testing(), &sub_a_decl);
        assert_eq!(b_child.package_origin(), PackageOrigin::Subpackage(sub_b_hash));
        assert_eq!(b_child.decl_for_testing(), &sub_b_decl);
        assert!(model.get_instance(&Moniker::parse_str("c/child").unwrap()).is_err());
    }

    #[fuchsia::test]
    fn build_model_nested_subpackage_and_fragment_sibling() {
        let root_url = Url::new("fuchsia-boot:///root#meta/root.cm").unwrap();
        let parent_hash = Hash::from([0x31; 32]);
        let outer_hash = Hash::from([0x32; 32]);
        let inner_hash = Hash::from([0x33; 32]);

        let root_decl = ComponentDeclBuilder::new()
            .child(
                ChildBuilder::new()
                    .name("parent")
                    .url("fuchsia-pkg://fuchsia.com/parent#meta/parent.cm"),
            )
            .build();
        let parent_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("outer").url("outer#meta/outer.cm"))
            .build();
        let outer_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("sibling").url("#meta/sibling.cm"))
            .child(ChildBuilder::new().name("inner").url("inner#meta/inner.cm"))
            .child(ChildBuilder::new().name("missing").url("#meta/missing.cm"))
            .build();
        let sibling_decl = ComponentDeclBuilder::new().build();
        let inner_decl = ComponentDeclBuilder::new().build();

        let decls_by_url = hashmap! {
            root_url.clone() => (root_decl, None),
            Url::new(format!("fuchsia-pkg://fuchsia.com/parent/0?hash={parent_hash}#meta/parent.cm")).unwrap() => (parent_decl, None),
        };
        let subpackages = SubpackageCatalog {
            subpackages_by_hash: hashmap! {
                parent_hash => hashmap! {
                    "outer".parse::<RelativePackageUrl>().unwrap() => outer_hash,
                },
                outer_hash => hashmap! {
                    "inner".parse::<RelativePackageUrl>().unwrap() => inner_hash,
                },
            },
            bootfs_package_hashes: HashMap::new(),
            subpackage_decls: hashmap! {
                (outer_hash, "meta/outer.cm".to_string()) => (outer_decl, None),
                (outer_hash, "meta/sibling.cm".to_string()) => (sibling_decl, None),
                (inner_hash, "meta/inner.cm".to_string()) => (inner_decl, None),
            },
        };

        let build_result =
            ModelBuilderForAnalyzer::new(root_url).with_subpackages(subpackages).build(
                decls_by_url,
                Arc::new(RuntimeConfig::default()),
                Arc::new(component_id_index::Index::default()),
            );
        assert_eq!(build_result.errors.len(), 1, "errors: {:?}", build_result.errors);
        assert_matches!(
            build_result.errors[0].downcast_ref::<BuildAnalyzerModelError>(),
            Some(BuildAnalyzerModelError::SubpackageComponentDeclNotFound(resource, _, hash, parent))
                if resource == "meta/missing.cm"
                    && hash == &outer_hash.to_string()
                    && parent == "parent/outer"
        );

        let model = build_result.model.expect("model built");
        let sibling =
            model.get_instance(&Moniker::parse_str("parent/outer/sibling").unwrap()).unwrap();
        assert_eq!(sibling.package_origin(), PackageOrigin::Subpackage(outer_hash));
        assert_eq!(
            sibling.url().as_str(),
            format!("fuchsia-pkg://fuchsia.com/outer?hash={outer_hash}#meta/sibling.cm")
        );

        let inner = model.get_instance(&Moniker::parse_str("parent/outer/inner").unwrap()).unwrap();
        assert_eq!(inner.package_origin(), PackageOrigin::Subpackage(inner_hash));
        assert_eq!(
            inner.url().as_str(),
            format!("fuchsia-pkg://fuchsia.com/inner?hash={inner_hash}#meta/inner.cm")
        );
    }

    #[fuchsia::test]
    async fn build_model_bootfs_subpackage_preserves_scheme_and_resolver() {
        let root_url = Url::new("fuchsia-boot:///boot-pkg#meta/root.cm").unwrap();
        let boot_pkg_hash = Hash::from([0x41; 32]);
        let sub_hash = Hash::from([0x42; 32]);

        let root_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("sub").url("sub#meta/sub.cm"))
            .build();
        let sub_decl = ComponentDeclBuilder::new().build();

        let decls_by_url = hashmap! {
            root_url.clone() => (root_decl, None),
        };
        let subpackages = SubpackageCatalog {
            subpackages_by_hash: hashmap! {
                boot_pkg_hash => hashmap! {
                    "sub".parse::<RelativePackageUrl>().unwrap() => sub_hash,
                },
            },
            bootfs_package_hashes: hashmap! {
                "boot-pkg".to_string() => boot_pkg_hash,
            },
            subpackage_decls: hashmap! {
                (sub_hash, "meta/sub.cm".to_string()) => (sub_decl, None),
            },
        };

        let mut config = RuntimeConfig::default();
        config.builtin_boot_resolver = component_internal::BuiltinBootResolver::Boot;
        config.builtin_capabilities =
            vec![cm_rust::CapabilityDecl::Resolver(cm_rust::ResolverDecl {
                name: BOOT_SCHEME.parse().unwrap(),
                source_path: None,
            })];

        let build_result = ModelBuilderForAnalyzer::new(root_url)
            .with_subpackages(subpackages)
            .build(decls_by_url, Arc::new(config), Arc::new(component_id_index::Index::default()));
        assert!(build_result.errors.is_empty(), "unexpected errors: {:?}", build_result.errors);
        let model = build_result.model.expect("model built");
        let sub = model.get_instance(&Moniker::parse_str("sub").unwrap()).unwrap();
        assert_eq!(sub.package_origin(), PackageOrigin::Subpackage(sub_hash));
        assert_eq!(sub.url().as_str(), format!("fuchsia-boot:///sub?hash={sub_hash}#meta/sub.cm"));

        let resolver_result = model.check_resolver(&sub).await;
        assert_eq!(resolver_result.error, None);
    }

    #[fuchsia::test]
    fn build_model_subpackage_fragment_percent_decoding_and_validation() {
        let root_url = Url::new("fuchsia-boot:///root#meta/root.cm").unwrap();
        let parent_hash = Hash::from([0x51; 32]);
        let outer_hash = Hash::from([0x52; 32]);

        let root_decl = ComponentDeclBuilder::new()
            .child(
                ChildBuilder::new()
                    .name("parent")
                    .url("fuchsia-pkg://fuchsia.com/parent#meta/parent.cm"),
            )
            .build();
        let parent_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("outer").url("outer#meta/outer.cm"))
            .build();
        let outer_decl = ComponentDeclBuilder::new()
            .child(ChildBuilder::new().name("encoded").url("#meta/sib%20ling.cm"))
            .child(ChildBuilder::new().name("bare_hash").url("#"))
            .child(ChildBuilder::new().name("dotdot").url("#meta/../escape.cm"))
            .child(ChildBuilder::new().name("bad_subpkg").url("bad subpkg#meta/c.cm"))
            .build();
        let sibling_decl = ComponentDeclBuilder::new().build();

        let decls_by_url = hashmap! {
            root_url.clone() => (root_decl, None),
            Url::new(format!("fuchsia-pkg://fuchsia.com/parent/0?hash={parent_hash}#meta/parent.cm")).unwrap() => (parent_decl, None),
        };
        let subpackages = SubpackageCatalog {
            subpackages_by_hash: hashmap! {
                parent_hash => hashmap! {
                    "outer".parse::<RelativePackageUrl>().unwrap() => outer_hash,
                },
            },
            bootfs_package_hashes: HashMap::new(),
            subpackage_decls: hashmap! {
                (outer_hash, "meta/outer.cm".to_string()) => (outer_decl, None),
                (outer_hash, "meta/sib ling.cm".to_string()) => (sibling_decl, None),
            },
        };

        let build_result =
            ModelBuilderForAnalyzer::new(root_url).with_subpackages(subpackages).build(
                decls_by_url,
                Arc::new(RuntimeConfig::default()),
                Arc::new(component_id_index::Index::default()),
            );

        // Percent-encoded `#meta/sib%20ling.cm` decodes to `"meta/sib ling.cm"`.
        let model = build_result.model.expect("model built");
        let encoded =
            model.get_instance(&Moniker::parse_str("parent/outer/encoded").unwrap()).unwrap();
        assert_eq!(encoded.package_origin(), PackageOrigin::Subpackage(outer_hash));
        assert_eq!(
            encoded.url().as_str(),
            format!("fuchsia-pkg://fuchsia.com/outer?hash={outer_hash}#meta/sib%20ling.cm")
        );

        // Bare `#`, `#meta/../escape.cm`, and `bad subpkg#meta/c.cm` all produce MalformedUrl.
        assert_eq!(build_result.errors.len(), 3, "errors: {:?}", build_result.errors);
        let malformed_urls: Vec<String> = build_result
            .errors
            .iter()
            .map(|err| match err.downcast_ref::<BuildAnalyzerModelError>() {
                Some(BuildAnalyzerModelError::MalformedUrl(url, parent)) => {
                    assert_eq!(parent, "parent/outer");
                    url.clone()
                }
                other => panic!("expected MalformedUrl, got {:?}", other),
            })
            .collect();
        assert!(malformed_urls.contains(&"#".to_string()), "got: {:?}", malformed_urls);
        assert!(
            malformed_urls.contains(&"#meta/../escape.cm".to_string()),
            "got: {:?}",
            malformed_urls
        );
        assert!(
            malformed_urls.contains(&"bad subpkg#meta/c.cm".to_string()),
            "got: {:?}",
            malformed_urls
        );
    }
}
