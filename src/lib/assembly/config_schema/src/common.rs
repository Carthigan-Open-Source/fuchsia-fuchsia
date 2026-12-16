// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use assembly_container::{FileType, WalkPaths};
use camino::Utf8PathBuf;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

pub fn path_schema(r#gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <String>::json_schema(r#gen);
    schema.insert("format".to_owned(), "Utf8PathBuf".into());
    schema
}

pub fn vec_path_schema(r#gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <Vec<String>>::json_schema(r#gen);
    schema.insert("format".to_owned(), "Vec<Utf8PathBuf>".into());
    schema
}

pub fn option_path_schema(r#gen: &mut schemars::SchemaGenerator) -> schemars::Schema {
    let mut schema = <Option<String>>::json_schema(r#gen);
    schema.insert("format".to_owned(), "Option<Utf8PathBuf>".into());
    schema
}

pub fn is_default<T: Default + PartialEq>(t: &T) -> bool {
    t == &T::default()
}

/// Predicate for `#[serde(skip_serializing_if = "crate::common::is_true")]` on
/// `bool` fields whose struct default is `true`.
pub fn is_true(b: &bool) -> bool {
    *b
}

/// These are the package sets that a package can belong to.
///
/// See RFC-0212 "Package Sets" for more information on these:
/// https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0212_package_sets
///
/// NOTE: Not all of the sets defined in the RFC are currently supported by this
/// enum.  They are being added as they are needed by assembly.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PackageSet {
    /// The packages in this set are stored in the pkg-cache, and are not
    /// garbage collected.  They are always available, and are pinned by merkle
    /// when the system is assembled.
    ///
    /// They cannot be updated without performing an OTA of the system.
    Base,

    /// The contents of the cache package set are present on the device in
    /// nearly all circumstances but the version may be updated in some
    /// circumstances during local development. This package set is not used
    /// in production.
    Cache,

    /// The packages in this set are placed in one of the other package sets by
    /// assembly based on the assembly context.
    Flexible,

    /// The packages in this set are merged into the "base" package
    /// (system image) to make them available to the software delivery
    /// subsystem while the system is booting up.
    System,

    /// The packages in this set are stored in the BootFS in the zbi.  They are
    /// always available (via `fuchsia-boot:///<name>` pkg urls), and are pinned
    /// by merkle when the ZBI is created.
    ///
    /// They cannot be updated without performing an OTA of the system.
    Bootfs,

    /// The on-demand packages are packages that are known to assembly, but are
    /// not part of the assembled image itself.  These will not be included in
    /// the product images unless developer overrides push them into the base
    /// package set.
    ///
    /// Note: This was previously the "universe" package set, and RFC-0212
    /// refined this as the "on-demand;[anchored|updateable]" package set. No
    /// anchoring (Merkle-pinning) is done at this time.
    /// see: https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0212_package_sets?hl=en#change-7
    OnDemand,

    /// The automatic anchored packages are packages that are known at the time of software
    /// assembly, but are not part of the assembled image itself. They are downloaded when the
    /// system boots up and a check reveals that the package is not available on local storage.
    /// This is described in the RFCs 0212 and 0271:
    /// https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0212_package_sets?hl=en#change-7
    /// https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0271_anchored_packages?hl=en
    AnchoredAutomatic,

    /// The on-demand anchored packages are packages that are known at the time of software
    /// assembly, but are not part of the assembled image itself. They are downloaded when first
    /// requested. Unlike the above "OnDemand" type, this type does anchoring (Merkle-pinning).
    /// This is described in the RFCs 0212 and 0271:
    /// https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0212_package_sets?hl=en#change-7
    /// https://fuchsia.dev/fuchsia-src/contribute/governance/rfcs/0271_anchored_packages?hl=en
    AnchoredOnDemand,

    /// The packages in this set are placed into the `Base` package set by default unless the
    /// product they are included into doesn't include support for base packages, in which case
    /// they are placed into the `Bootfs` package set instead. Largely relevant only to drivers as
    /// other packages would have trouble dealing with a URL that is not fixed.
    BootfsOrBase,
}

impl PackageSet {
    /// Returns true if the package set is stored in blobs (as opposed to BootFS).
    ///
    /// Note: `BootfsOrBase` is treated as in blobs, because it is in blobs for
    /// everything but bootstrap methods. This function assumes the standard
    /// feature set level (or at least non-bootstrap).
    pub fn is_in_blobs_assuming_standard_mode(&self) -> bool {
        match self {
            PackageSet::Base
            | PackageSet::Cache
            | PackageSet::Flexible
            | PackageSet::BootfsOrBase => true,
            PackageSet::System
            | PackageSet::Bootfs
            | PackageSet::OnDemand
            | PackageSet::AnchoredAutomatic
            | PackageSet::AnchoredOnDemand => false,
        }
    }
}

impl std::fmt::Display for PackageSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            PackageSet::Base => "base",
            PackageSet::Cache => "cache",
            PackageSet::Flexible => "flexible",
            PackageSet::System => "system",
            PackageSet::Bootfs => "bootfs",
            PackageSet::OnDemand => "on_demand",
            PackageSet::AnchoredAutomatic => "anchored_automatic",
            PackageSet::AnchoredOnDemand => "anchored_on_demand",
            PackageSet::BootfsOrBase => "bootfs_or_base",
        })
    }
}

/// Details about a package that contains drivers.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DriverDetails {
    /// The package containing the driver.
    #[schemars(schema_with = "path_schema")]
    pub package: Utf8PathBuf,

    /// The driver components within the package, e.g. meta/foo.cm.
    #[schemars(schema_with = "vec_path_schema")]
    pub components: Vec<Utf8PathBuf>,
}

impl WalkPaths for DriverDetails {
    fn walk_paths_with_dest<F: assembly_container::WalkPathsFn>(
        &mut self,
        found: &mut F,
        dest: Utf8PathBuf,
    ) -> anyhow::Result<()> {
        found(&mut self.package, dest.join("package"), FileType::PackageManifest)
    }
}

/// This defines one or more drivers in a package, and which package set they
/// belong to.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackagedDriverDetails {
    /// The package containing the driver.
    #[schemars(schema_with = "path_schema")]
    pub package: Utf8PathBuf,

    /// Which set this package belongs to.
    pub set: PackageSet,

    /// The driver components within the package, e.g. meta/foo.cm.
    #[schemars(schema_with = "vec_path_schema")]
    pub components: Vec<Utf8PathBuf>,
}

impl WalkPaths for PackagedDriverDetails {
    fn walk_paths_with_dest<F: assembly_container::WalkPathsFn>(
        &mut self,
        found: &mut F,
        dest: Utf8PathBuf,
    ) -> anyhow::Result<()> {
        found(&mut self.package, dest.join("package"), FileType::PackageManifest)
    }
}

/// This defines a package, and which package set it belongs to.
#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PackageDetails {
    /// A package to add.
    #[schemars(schema_with = "path_schema")]
    pub package: Utf8PathBuf,

    /// Which set this package belongs to.
    pub set: PackageSet,
}

impl WalkPaths for PackageDetails {
    fn walk_paths_with_dest<F: assembly_container::WalkPathsFn>(
        &mut self,
        found: &mut F,
        dest: Utf8PathBuf,
    ) -> anyhow::Result<()> {
        found(&mut self.package, dest.join("package"), FileType::PackageManifest)
    }
}

/// A typename to clarify intent around what Strings are package names.
pub(crate) type PackageName = String;

/// Options for features that may either be forced on, forced off, or allowed
/// to be either on or off. Features default to disabled.
#[derive(Debug, Deserialize, Serialize, PartialEq, JsonSchema)]
#[serde(rename_all = "snake_case")]
#[serde(deny_unknown_fields)]
#[derive(Default)]
pub enum FeatureControl {
    #[default]
    Disabled,

    Allowed,

    Required,
}

impl PartialEq<FeatureControl> for &FeatureControl {
    fn eq(&self, other: &FeatureControl) -> bool {
        self.eq(&other)
    }
}

#[cfg(test)]
pub mod tests {
    use serde::{Deserialize, Serialize};

    /// Validate that the default value for a type serializes to `{}` and then
    /// deserializes back to the default value.
    pub fn assert_default_serializes_to_from_empty<T>()
    where
        for<'de> T: Default + std::fmt::Debug + Deserialize<'de> + Serialize + PartialEq,
    {
        assert_default_fields_omitted_from_serialization(T::default(), serde_json::json!({}));
    }

    /// Validate that a value with defaulted optional fields serializes to
    /// `expected` (omitting all defaulted fields and retaining only required
    /// fields or enum tags) and then deserializes back into the same value.
    pub fn assert_default_fields_omitted_from_serialization<T>(
        value: T,
        expected: serde_json::Value,
    ) where
        for<'de> T: std::fmt::Debug + Deserialize<'de> + Serialize + PartialEq,
    {
        let serialized = serde_json::to_string(&value).unwrap();
        let serialized_value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(
            serialized_value,
            expected,
            "Defaulted fields of {} must be omitted when serializing",
            std::any::type_name::<T>(),
        );
        let deserialized: T = serde_json::from_str(&serialized).unwrap();
        assert_eq!(value, deserialized);
    }

    /// Validate that a given value for a type serializes and then
    /// deserializes back into the same value.
    pub fn assert_serialization_round_trips<T>(value: T)
    where
        for<'de> T: std::fmt::Debug + Deserialize<'de> + Serialize + PartialEq,
    {
        let serialized = serde_json::to_string(&value).unwrap();
        let deserialized: T = serde_json::from_str(&serialized).unwrap();
        assert_eq!(value, deserialized);
    }
}
