// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::collection::DataCollection;
use cm_types::Url;
use core::slice::Iter;
use fuchsia_merkle::Hash;
use fuchsia_url::fuchsia_pkg::AbsolutePackageUrl;
use fuchsia_url::{PackageName, PackageVariant, RelativePackageUrl};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

/// Captures metadata about where a component was loaded from.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub enum ComponentSource {
    /// Component was loaded ZBI bootfs.
    ZbiBootfs,
    /// Component was loaded from a package with the given merkle hash.
    Package(Hash),
    /// Component was loaded from a package with the given merkle hash. The
    /// package is listed in the static packages index.
    StaticPackage(Hash),
}

/// Defines a component. Each component has a unique id which is used to link
/// it in the Route table. Each component also has a url and a version. This
/// structure is intended to be lightweight and general purpose if you need to
/// append additional information about a component make another table and
/// index it on the `component.id`.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Component {
    pub id: i32,
    pub url: Url,
    pub source: ComponentSource,
}

#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Components {
    pub entries: Vec<Component>,
}

impl Components {
    pub fn new(entries: Vec<Component>) -> Self {
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> Iter<'_, Component> {
        self.entries.iter()
    }

    pub fn push(&mut self, value: Component) {
        self.entries.push(value)
    }
}

impl DataCollection for Components {
    fn collection_name() -> String {
        "Components Collection".to_string()
    }
    fn collection_description() -> String {
        "Contains all the components found in all packages".to_string()
    }
}

/// Defines a fuchsia package. Each package has a unique url. This provides an
/// expanded meta/contents so you can see all of the files defined in this
/// package.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Package {
    /// The name of the package as would be designated as `[name]` in URLs such
    /// as `fuchsia-pkg://[host]/[name]`,
    /// `fuchsia-pkg://[host]/[name]/[variant]`, or
    /// `fuchsia-pkg://[host]/[name]/[variant]?hash=[hash]`.
    pub name: PackageName,
    /// The variant of the package as would be desiganted as `[variant]` in URLs
    /// such as `fuchsia-pkg://[host]/[name]/[variant]`, or
    /// `fuchsia-pkg://[host]/[name]/[variant]?hash=[hash]`.
    pub variant: Option<PackageVariant>,
    /// The merkle root hash of the package meta.far file as would be designated
    /// as `[hash]` in URLs such as
    /// `fuchsia-pkg://[host]/[name]/[variant]?hash=[hash]`.
    pub merkle: Hash,
    /// A mapping from internal package paths to merkle root hashes of content
    /// (that is non-meta) files designated in the package meta.far.
    pub contents: HashMap<PathBuf, Hash>,
    /// A mapping from internal package meta paths to meta file contents.
    pub meta: HashMap<PathBuf, Vec<u8>>,
    /// A mapping from package-local subpackage names to merkle root hashes.
    #[serde(default)]
    pub subpackages: HashMap<RelativePackageUrl, Hash>,
}

impl Package {
    pub fn matches_url(&self, url: &AbsolutePackageUrl) -> bool {
        url.name() == &self.name
            && (url.variant().is_none() || url.variant() == self.variant.as_ref())
            && (url.hash().is_none() || url.hash() == Some(self.merkle))
    }
}

#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Packages {
    pub entries: Vec<Package>,
}

impl Packages {
    pub fn new(entries: Vec<Package>) -> Self {
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> Iter<'_, Package> {
        self.entries.iter()
    }

    pub fn push(&mut self, value: Package) {
        self.entries.push(value)
    }
}

impl DataCollection for Packages {
    fn collection_name() -> String {
        "Packages Collection".to_string()
    }
    fn collection_description() -> String {
        "Contains all the packages found in the build".to_string()
    }
}

/// Defines a Fuchsia subpackage referenced (directly or transitively) by a
/// top-level package, indexed by its `meta.far` merkle root hash rather than
/// a global repository URL.
///
/// Entries store only content-addressed package data (no global
/// `ComponentSource`); trust provenance is evaluated per component instance
/// along its actual resolution chain so a shared subpackage hash cannot
/// inherit trust across unrelated superpackages.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Subpackage {
    /// The merkle root hash of the subpackage `meta.far` file.
    pub merkle: Hash,
    /// A mapping from internal package paths to merkle root hashes of content
    /// (non-meta) files designated in the subpackage `meta.far`.
    pub contents: HashMap<PathBuf, Hash>,
    /// A mapping from internal package meta paths to meta file contents.
    pub meta: HashMap<PathBuf, Vec<u8>>,
    /// A mapping from subpackage-local names to merkle root hashes declared in
    /// this subpackage's `meta/fuchsia.pkg/subpackages`.
    #[serde(default)]
    pub subpackages: HashMap<RelativePackageUrl, Hash>,
    /// Component manifests (`meta/*.cm`) extracted from this subpackage, keyed
    /// by package-relative resource path (e.g., `"meta/foo.cm"`).
    #[serde(default)]
    pub manifests: HashMap<String, ManifestData>,
}

/// Hash-indexed collection of all transitively reachable subpackages plus
/// direct subpackage tables for top-level bootfs packages.
#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Subpackages {
    pub entries: HashMap<Hash, Subpackage>,
    #[serde(default)]
    pub bootfs_package_subpackages: HashMap<Hash, HashMap<RelativePackageUrl, Hash>>,
}

impl Subpackages {
    pub fn new(
        entries: HashMap<Hash, Subpackage>,
        bootfs_package_subpackages: HashMap<Hash, HashMap<RelativePackageUrl, Hash>>,
    ) -> Self {
        Self { entries, bootfs_package_subpackages }
    }
}

impl DataCollection for Subpackages {
    fn collection_name() -> String {
        "Subpackages Collection".to_string()
    }
    fn collection_description() -> String {
        "Contains all subpackages found in the build, keyed by meta.far merkle hash".to_string()
    }
}

/// A component instance is a specific instantiation of a component. These
/// may run in a particular realm with certain restrictions.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ComponentInstance {
    pub id: i32,
    pub moniker: String,
    pub component_id: i32,
}

#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ComponentInstances {
    pub entries: Vec<ComponentInstance>,
}

impl ComponentInstances {
    pub fn new(entries: Vec<ComponentInstance>) -> Self {
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> Iter<'_, ComponentInstance> {
        self.entries.iter()
    }

    pub fn push(&mut self, value: ComponentInstance) {
        self.entries.push(value)
    }
}

impl DataCollection for ComponentInstances {
    fn collection_name() -> String {
        "Component Instance Collection".to_string()
    }
    fn collection_description() -> String {
        "Contains all the v1 instances of components found in the build".to_string()
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub enum Capability {
    Service(ServiceCapability),
    Protocol(ProtocolCapability),
    Directory(DirectoryCapability),
    Storage(StorageCapability),
    Runner(RunnerCapability),
    Resolver(ResolverCapability),
    Event(EventCapability),
    EventStream(EventStreamCapability),
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServiceCapability {
    pub source_name: String,
}

impl ServiceCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProtocolCapability {
    pub source_name: String,
}

impl ProtocolCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct DirectoryCapability {
    pub source_name: String,
}

impl DirectoryCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct StorageCapability {
    pub source_name: String,
}

impl StorageCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct RunnerCapability {
    pub source_name: String,
}

impl RunnerCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct ResolverCapability {
    pub source_name: String,
}

impl ResolverCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventCapability {
    pub source_name: String,
}

impl EventCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq, Hash)]
pub struct EventStreamCapability {
    pub source_name: String,
}

impl EventStreamCapability {
    pub fn new(source_name: String) -> Self {
        Self { source_name }
    }
}

/// Defines the manifest data in terms of the component framework version it
/// represents.
// TODO(https://fxbug.dev/42083956): Use cm_rust type or ComponentDecl type.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct ManifestData {
    pub cm_base64: String,
    pub cvf_bytes: Option<Vec<u8>>,
}

/// Defines a component manifest. The `component_id` maps 1:1 to
/// `component.id` indexes. This is stored in a different table as most queries
/// don't need the raw manifest.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    pub component_id: i32,
    pub manifest: ManifestData,
}

#[derive(Default, Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Manifests {
    pub entries: Vec<Manifest>,
}

impl Manifests {
    pub fn new(entries: Vec<Manifest>) -> Self {
        Self { entries }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn iter(&self) -> Iter<'_, Manifest> {
        self.entries.iter()
    }

    pub fn push(&mut self, value: Manifest) {
        self.entries.push(value)
    }
}

impl DataCollection for Manifests {
    fn collection_name() -> String {
        "Manifest Collection".to_string()
    }
    fn collection_description() -> String {
        "Contains all the manifests found in the build".to_string()
    }
}

/// Defines the set of files touched by core plugin data collection. This set
/// can be important when integrating with tooling that demands a complete set
/// of dependencies during tool execution.
#[derive(Debug, Deserialize, PartialEq, Serialize)]
pub struct CoreDataDeps {
    pub deps: HashSet<PathBuf>,
}

impl CoreDataDeps {
    pub fn new(deps: HashSet<PathBuf>) -> Self {
        Self { deps }
    }
}

impl DataCollection for CoreDataDeps {
    fn collection_name() -> String {
        "Core Data Dependencies".to_string()
    }
    fn collection_description() -> String {
        "Contains a set of paths core data collection read from".to_string()
    }
}
