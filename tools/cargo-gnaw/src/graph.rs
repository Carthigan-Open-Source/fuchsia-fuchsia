// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::cfg::target_to_cfg;
use crate::target::GnTarget;
use crate::types::*;
use anyhow::{Context as _, Result, anyhow};
use cargo_metadata::{DependencyKind, Metadata, Node, Package, PackageId};
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::convert::TryFrom;

/// Separate `cargo metadata` resolutions of the root manifest for each build environment.
///
/// Cargo unifies features across every platform in a single resolution, so a feature that only
/// host code needs would otherwise also be enabled on Fuchsia (and vice versa). Resolving each
/// environment separately mirrors how Bazel's `crate_universe` assigns features per platform.
#[derive(Debug)]
pub struct SplitMetadata {
    /// Resolution of `[target.'cfg(kernel)'.dependencies]`, if the manifest has any.
    pub kernel: Option<Metadata>,
    /// Resolution of the userspace manifest without host-only dependencies.
    pub fuchsia: Metadata,
    /// Resolution of the userspace manifest without Fuchsia-only dependencies.
    pub host: Metadata,
}

/// A build environment that `cargo-gnaw` resolves separately.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Env {
    /// Kernel toolchains (`is_kernel`).
    Kernel,
    /// Fuchsia userspace toolchains (`!is_kernel && current_os == "fuchsia"`).
    Fuchsia,
    /// Host toolchains (`!is_kernel && current_os != "fuchsia"`), including proc-macros.
    Host,
}

/// A set of [`Env`]s.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct EnvSet(u8);

impl EnvSet {
    fn bit(env: Env) -> u8 {
        match env {
            Env::Kernel => 1,
            Env::Fuchsia => 2,
            Env::Host => 4,
        }
    }

    fn insert(&mut self, env: Env) {
        self.0 |= Self::bit(env);
    }

    fn contains(&self, env: Env) -> bool {
        self.0 & Self::bit(env) != 0
    }
}

impl FromIterator<Env> for EnvSet {
    fn from_iter<I: IntoIterator<Item = Env>>(iter: I) -> Self {
        let mut set = EnvSet::default();
        for env in iter {
            set.insert(env);
        }
        set
    }
}

/// Returns the cfg that holds in exactly the environments of `subset` among those in `reachable`.
///
/// `subset` must be a non-empty proper subset of `reachable`. The cfg is only as specific as
/// `reachable` requires: e.g. a crate that is never built for the kernel gets
/// `cfg(target_os = "fuchsia")` rather than `cfg(all(not(kernel), target_os = "fuchsia"))`.
/// Kernel toolchains also set `current_os = "fuchsia"`, so `kernel` must be excluded explicitly
/// whenever the crate is reachable in the kernel.
fn env_subset_cfg(subset: EnvSet, reachable: EnvSet) -> Platform {
    debug_assert!(subset.0 != 0 && subset != reachable && subset.0 & !reachable.0 == 0);
    let userspace_bits = EnvSet::bit(Env::Fuchsia) | EnvSet::bit(Env::Host);
    let selected_userspace = subset.0 & userspace_bits;
    let reachable_userspace = reachable.0 & userspace_bits;
    // `None` means "all reachable userspace environments".
    let userspace_cfg = if selected_userspace == reachable_userspace {
        None
    } else if subset.contains(Env::Fuchsia) {
        Some("target_os = \"fuchsia\"")
    } else {
        Some("not(target_os = \"fuchsia\")")
    };

    let expr = if !reachable.contains(Env::Kernel) {
        userspace_cfg.expect("a proper subset of userspace environments").to_string()
    } else {
        match (subset.contains(Env::Kernel), selected_userspace != 0, userspace_cfg) {
            (true, false, _) => "kernel".to_string(),
            (false, _, None) => "not(kernel)".to_string(),
            (false, _, Some(cfg)) => format!("all(not(kernel), {})", cfg),
            (true, true, Some(cfg)) => format!("any(kernel, {})", cfg),
            (true, true, None) => unreachable!("subset must be a proper subset of reachable"),
        }
    };
    format!("cfg({})", expr)
}

/// Represents a resolved normal dependency edge `(platform, package, extern_crate_name)`.
#[derive(Clone, Debug)]
struct DepEdge<'a> {
    platform: Option<Platform>,
    pkg: &'a Package,
    extern_name: String,
}

impl PartialEq for DepEdge<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.platform == other.platform
            && self.pkg.id == other.pkg.id
            && self.extern_name == other.extern_name
    }
}

impl Eq for DepEdge<'_> {}

impl PartialOrd for DepEdge<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for DepEdge<'_> {
    fn cmp(&self, other: &Self) -> Ordering {
        self.platform
            .cmp(&other.platform)
            .then_with(|| self.pkg.id.cmp(&other.pkg.id))
            .then_with(|| self.extern_name.cmp(&other.extern_name))
    }
}

/// Returns the normal dependency edges of `node`, resolving packages through `pkg_by_id`.
fn normal_edges<'a>(node: &Node, pkg_by_id: &HashMap<&PackageId, &'a Package>) -> Vec<DepEdge<'a>> {
    let mut edges = Vec::new();
    for node_dep in &node.deps {
        for dep_kind in &node_dep.dep_kinds {
            if dep_kind.kind == DependencyKind::Normal
                && let Some(&dep_pkg) = pkg_by_id.get(&node_dep.pkg)
            {
                edges.push(DepEdge {
                    platform: dep_kind.target.as_ref().map(|t| format!("{}", t)),
                    pkg: dep_pkg,
                    extern_name: node_dep.name.clone(),
                });
            }
        }
    }
    edges
}

/// Holds Cargo's resolved feature sets and normal dependency edges for a single environment.
#[derive(Default)]
struct EnvResolve<'a> {
    reachable: HashSet<PackageId>,
    features: HashMap<PackageId, BTreeSet<Feature>>,
    deps: HashMap<PackageId, BTreeSet<DepEdge<'a>>>,
}

impl<'a> EnvResolve<'a> {
    /// Resolves a target (kernel or Fuchsia) environment by walking normal dependency edges from
    /// the root, stopping before recursing inside proc-macros (which always compile on
    /// `$host_toolchain`). Also returns the proc-macros reached, whose subtrees belong to the host.
    fn from_target_metadata(
        env_metadata: &Metadata,
        pkg_by_id: &HashMap<&PackageId, &'a Package>,
    ) -> (Self, HashSet<PackageId>) {
        Self::walk_normal_edges(env_metadata, pkg_by_id, false)
    }

    /// Resolves the host environment by walking normal dependency edges (including proc-macros)
    /// from the root of `host_metadata`.
    fn from_host_metadata(
        host_metadata: &Metadata,
        pkg_by_id: &HashMap<&PackageId, &'a Package>,
    ) -> Self {
        Self::walk_normal_edges(host_metadata, pkg_by_id, true).0
    }

    /// Walks normal dependency edges from `resolve.root`. When `recurse_proc_macros` is false,
    /// proc-macro dependencies are collected and returned without recursing into them.
    fn walk_normal_edges(
        env_metadata: &Metadata,
        pkg_by_id: &HashMap<&PackageId, &'a Package>,
        recurse_proc_macros: bool,
    ) -> (Self, HashSet<PackageId>) {
        let mut env = Self::default();
        let mut proc_macros = HashSet::new();

        let Some(resolve) = env_metadata.resolve.as_ref() else {
            return (env, proc_macros);
        };
        let Some(root_id) = resolve.root.as_ref() else {
            return (env, proc_macros);
        };
        let node_map: HashMap<&PackageId, &Node> =
            resolve.nodes.iter().map(|n| (&n.id, n)).collect();

        let mut queue = vec![root_id];
        while let Some(curr_id) = queue.pop() {
            let Some(node) = node_map.get(curr_id) else {
                continue;
            };
            if curr_id != root_id {
                let _ =
                    env.features.insert(curr_id.clone(), node.features.iter().cloned().collect());
            }
            for edge in normal_edges(node, pkg_by_id) {
                let dep_pkg: &'a Package = edge.pkg;
                let dep_id = &dep_pkg.id;
                if dep_pkg.is_proc_macro() && !recurse_proc_macros {
                    let _ = proc_macros.insert(dep_id.clone());
                } else if env.reachable.insert(dep_id.clone()) {
                    queue.push(dep_id);
                }
                if curr_id != root_id {
                    let _ = env.deps.entry(curr_id.clone()).or_default().insert(edge);
                }
            }
        }

        (env, proc_macros)
    }

    /// Adds the proc-macros in `roots` and their transitive normal dependencies, as resolved in
    /// `env_metadata`, to this (host) environment. Target-side crates pull in proc-macros that
    /// compile on `$host_toolchain`, so their features and deps must be enabled on the host.
    fn add_host_subtrees(
        &mut self,
        env_metadata: &Metadata,
        pkg_by_id: &HashMap<&PackageId, &'a Package>,
        roots: &HashSet<PackageId>,
    ) {
        if roots.is_empty() {
            return;
        }
        let Some(resolve) = env_metadata.resolve.as_ref() else {
            return;
        };
        let node_map: HashMap<&PackageId, &Node> =
            resolve.nodes.iter().map(|n| (&n.id, n)).collect();

        let mut visited = HashSet::new();
        let mut queue: Vec<&PackageId> = roots.iter().collect();
        while let Some(curr_id) = queue.pop() {
            if !visited.insert(curr_id) {
                continue;
            }
            let Some(node) = node_map.get(curr_id) else {
                continue;
            };
            let _ = self.reachable.insert(curr_id.clone());
            self.features.entry(curr_id.clone()).or_default().extend(node.features.iter().cloned());
            for edge in normal_edges(node, pkg_by_id) {
                let dep_pkg: &'a Package = edge.pkg;
                queue.push(&dep_pkg.id);
                let _ = self.deps.entry(curr_id.clone()).or_default().insert(edge);
            }
        }
    }
}

fn combine_platform_cfg(env_cfg: &str, dep_platform: Option<&str>) -> Result<Platform> {
    match dep_platform {
        None => Ok(env_cfg.to_string()),
        Some(plat) => {
            let env_inner =
                env_cfg.strip_prefix("cfg(").and_then(|s| s.strip_suffix(')')).unwrap_or(env_cfg);
            let plat_cfg = target_to_cfg(plat)?;
            let dep_inner = plat_cfg
                .strip_prefix("cfg(")
                .and_then(|s| s.strip_suffix(')'))
                .unwrap_or(plat_cfg.as_ref());
            Ok(format!("cfg(all({}, {}))", env_inner, dep_inner))
        }
    }
}

pub struct GnBuildGraph<'a> {
    metadata: &'a Metadata,
    // hashset because the same target can get added multiple times
    targets: HashSet<GnTarget<'a>>,
    visited: HashSet<PackageId>,
    /// Per-environment resolutions; empty when the manifest needs no split.
    envs: Vec<(Env, EnvResolve<'a>)>,
    /// Workspace members of the main resolution, which keep Cargo's unified resolution.
    workspace_members: HashSet<&'a PackageId>,
}

impl<'a> GnBuildGraph<'a> {
    pub fn new(metadata: &'a Metadata, split_metadata: Option<&SplitMetadata>) -> Self {
        let mut envs = Vec::new();
        if let Some(split) = split_metadata {
            let pkg_by_id: HashMap<&PackageId, &'a Package> =
                metadata.packages.iter().map(|p| (&p.id, p)).collect();
            let mut host = EnvResolve::from_host_metadata(&split.host, &pkg_by_id);
            if let Some(kernel_metadata) = &split.kernel {
                let (kernel, proc_macros) =
                    EnvResolve::from_target_metadata(kernel_metadata, &pkg_by_id);
                host.add_host_subtrees(kernel_metadata, &pkg_by_id, &proc_macros);
                envs.push((Env::Kernel, kernel));
            }
            let (fuchsia, proc_macros) =
                EnvResolve::from_target_metadata(&split.fuchsia, &pkg_by_id);
            host.add_host_subtrees(&split.fuchsia, &pkg_by_id, &proc_macros);
            envs.push((Env::Fuchsia, fuchsia));
            envs.push((Env::Host, host));
        }
        GnBuildGraph {
            metadata,
            targets: HashSet::new(),
            visited: HashSet::new(),
            envs,
            workspace_members: metadata.workspace_members.iter().collect(),
        }
    }

    pub fn targets(&'a self) -> impl Iterator<Item = &'a GnTarget<'a>> {
        self.targets.iter()
    }

    pub fn find_library_target(&self, package: &str, version: &str) -> Option<&GnTarget<'_>> {
        self.targets().find(|t| match t.target_type {
            GnRustType::Library
            | GnRustType::Rlib
            | GnRustType::Staticlib
            | GnRustType::Dylib
            | GnRustType::Cdylib
            | GnRustType::ProcMacro => t.pkg_name == package && t.version() == version,
            _ => false,
        })
    }

    pub fn find_binary_target(
        &self,
        package: &str,
        version: &str,
        target: &str,
    ) -> Option<&GnTarget<'_>> {
        self.targets().find(|t| match t.target_type {
            GnRustType::Binary => {
                t.pkg_name == package && t.version() == version && t.target_name == target
            }
            _ => false,
        })
    }

    /// Partitions the per-environment resolutions of `pkg_id` into unconditional features and
    /// deps (enabled in every environment the package is reachable in) and features and deps
    /// conditioned on the environments that need them.
    fn resolve_target_features_and_deps(
        &self,
        pkg_id: &PackageId,
        default_features: &[Feature],
        default_deps: HashMap<Option<Platform>, Vec<(&'a Package, String)>>,
    ) -> Result<(
        Vec<Feature>,
        BTreeMap<Platform, Vec<Feature>>,
        HashMap<Option<Platform>, Vec<(&'a Package, String)>>,
    )> {
        let reachable: Vec<&(Env, EnvResolve<'a>)> =
            self.envs.iter().filter(|(_, env)| env.reachable.contains(pkg_id)).collect();
        // Not split, or only reachable through edges cargo-gnaw does not split (e.g.
        // dev-dependencies): fall back to Cargo's unified resolution. Userspace workspace members
        // (e.g. in-tree path dependencies) also fall back, because the split resolutions run in a
        // temporary workspace where they are no longer members, which changes their features.
        let is_userspace_member = self.workspace_members.contains(pkg_id)
            && !reachable.iter().any(|(env, _)| *env == Env::Kernel);
        if reachable.is_empty() || is_userspace_member {
            return Ok((default_features.to_vec(), BTreeMap::new(), default_deps));
        }
        let reachable_set: EnvSet = reachable.iter().map(|(env, _)| *env).collect();

        let mut feature_envs = BTreeMap::<&Feature, EnvSet>::new();
        let mut edge_envs = BTreeMap::<&DepEdge<'a>, EnvSet>::new();
        for (env, resolve) in &reachable {
            for feature in resolve.features.get(pkg_id).into_iter().flatten() {
                feature_envs.entry(feature).or_default().insert(*env);
            }
            for edge in resolve.deps.get(pkg_id).into_iter().flatten() {
                edge_envs.entry(edge).or_default().insert(*env);
            }
        }

        let mut common_features = Vec::new();
        let mut platform_features = BTreeMap::<Platform, Vec<Feature>>::new();
        for (feature, envs) in feature_envs {
            if envs == reachable_set {
                common_features.push(feature.clone());
            } else {
                platform_features
                    .entry(env_subset_cfg(envs, reachable_set))
                    .or_default()
                    .push(feature.clone());
            }
        }

        let mut deps = HashMap::<Option<Platform>, Vec<(&'a Package, String)>>::new();
        for (edge, envs) in edge_envs {
            let platform = if envs == reachable_set {
                edge.platform.clone()
            } else {
                Some(combine_platform_cfg(
                    &env_subset_cfg(envs, reachable_set),
                    edge.platform.as_deref(),
                )?)
            };
            deps.entry(platform).or_default().push((edge.pkg, edge.extern_name.clone()));
        }

        Ok((common_features, platform_features, deps))
    }

    /// Add a cargo package to the target list. If the dependencies
    /// are not already in the target graph, add them as well
    pub fn add_cargo_package(&mut self, cargo_pkg_id: PackageId) -> Result<()> {
        if !self.visited.insert(cargo_pkg_id.clone()) {
            return Ok(());
        }

        let package = &self.metadata[&cargo_pkg_id];
        for node in self
            .metadata
            .resolve
            .as_ref()
            .unwrap()
            .nodes
            .iter()
            .filter(|node| node.id == cargo_pkg_id)
        {
            let mut dependencies = HashMap::<Option<Platform>, Vec<(&'a Package, String)>>::new();
            let mut dev_dependencies =
                HashMap::<Option<Platform>, Vec<(&'a Package, String)>>::new();

            // collect the dependency edges for this node
            for node_dep in node.deps.iter() {
                let id = &node_dep.pkg;
                if node_dep.dep_kinds.is_empty() {
                    return Err(anyhow!(
                        "Must use rustc 1.41+ to use cargo-gnaw. Needs dependency kind information."
                    ));
                }
                for kinds in &node_dep.dep_kinds {
                    let kind = &kinds.kind;
                    let target = &kinds.target;
                    match kind {
                        DependencyKind::Normal => {
                            self.add_cargo_package(id.clone())?;
                            let platform = target.as_ref().map(|x| format!("{}", x));
                            let platform_deps = dependencies.entry(platform).or_default();

                            // Somehow we get duplicates of the same dependency
                            // from cargo on some targets. Filter those out
                            // here. This is technically quadratic, but that's
                            // unlikely to matter for the number of deps on a
                            // single crate.
                            if !platform_deps.iter().any(|dep| dep.1 == node_dep.name.clone()) {
                                platform_deps.push((&self.metadata[id], node_dep.name.clone()));
                            }
                        }
                        DependencyKind::Build => {}
                        DependencyKind::Development => {
                            self.add_cargo_package(id.clone())?;
                            let platform = target.as_ref().map(|x| format!("{}", x));
                            let platform_deps = dev_dependencies.entry(platform).or_default();

                            if !platform_deps.iter().any(|dep| dep.1 == node_dep.name.clone()) {
                                platform_deps.push((&self.metadata[id], node_dep.name.clone()));
                            }
                        }
                        err => {
                            return Err(anyhow!(
                                "Don't know how to handle this kind of dependency edge: {:?}",
                                err
                            ));
                        }
                    }
                }
            }

            // Also collect dev-dependencies declared on package.dependencies that may not be in node.deps
            // (Cargo resolve node graph omits dev-dependencies for non-workspace members)
            for dep in &package.dependencies {
                if dep.kind == DependencyKind::Development {
                    let dep_crate_name =
                        dep.rename.clone().unwrap_or_else(|| dep.name.replace("-", "_"));
                    let platform = dep.target.as_ref().map(|x| format!("{}", x));
                    let platform_deps = dev_dependencies.entry(platform).or_default();

                    if !platform_deps.iter().any(|d| d.1 == dep_crate_name)
                        && let Some(target_pkg) = self
                            .metadata
                            .packages
                            .iter()
                            .find(|p| p.name == dep.name && dep.req.matches(&p.version))
                    {
                        self.add_cargo_package(target_pkg.id.clone())?;
                        platform_deps.push((target_pkg, dep_crate_name));
                    }
                }
            }

            let has_build_script = package.targets.iter().any(|target| {
                for kind in &target.kind {
                    let gn_rust_type = GnRustType::try_from(kind)
                        .with_context(|| {
                            format!("Failed to resolve GN target type for: {:?}", target)
                        })
                        .unwrap();

                    if gn_rust_type == GnRustType::BuildScript {
                        return true;
                    }
                }

                false
            });

            let (resolved_features, resolved_platform_features, resolved_dependencies) = self
                .resolve_target_features_and_deps(
                    &node.id,
                    node.features.as_slice(),
                    dependencies,
                )?;

            for rust_target in package.targets.iter() {
                for kind in &rust_target.kind {
                    let target_type = GnRustType::try_from(kind)?;
                    match target_type {
                        GnRustType::Library | GnRustType::Rlib | GnRustType::ProcMacro => {
                            let gn_target = GnTarget::with_platform_features(
                                &node.id,
                                &rust_target.name,
                                &package.name,
                                package.edition,
                                &rust_target.src_path,
                                &package.version,
                                target_type,
                                resolved_features.clone(),
                                resolved_platform_features.clone(),
                                has_build_script,
                                resolved_dependencies.clone(),
                                dev_dependencies.clone(),
                            );
                            let _ = self.targets.insert(gn_target);
                        }
                        GnRustType::Binary => {
                            // If a crate contains both a library and binary targets,
                            // cargo implicitly adds a dependency from each binary to the library.
                            //
                            // This logic imitates that behaviour.
                            let mut deps = resolved_dependencies.clone();
                            let maybe_library = package.targets.iter().find(|v| {
                                v.kind.iter().any(|kind| {
                                    matches!(GnRustType::try_from(kind), Ok(GnRustType::Library))
                                })
                            });
                            if let Some(lib) = maybe_library {
                                deps.entry(None).or_default().push((
                                    &self.metadata[&node.id],
                                    lib.name.clone().replace('-', "_"),
                                ));
                            }

                            let gn_target = GnTarget::with_platform_features(
                                &node.id,
                                &rust_target.name,
                                &package.name,
                                package.edition,
                                &rust_target.src_path,
                                &package.version,
                                target_type,
                                resolved_features.clone(),
                                resolved_platform_features.clone(),
                                has_build_script,
                                deps,
                                dev_dependencies.clone(),
                            );
                            let _ = self.targets.insert(gn_target);
                        }

                        // FIXME(https://fxbug.dev/42173393): support staticlib, dylib, and
                        // cdylib crate types.
                        GnRustType::Staticlib | GnRustType::Dylib | GnRustType::Cdylib => (),

                        // BuildScripts are handled as part of the targets
                        GnRustType::BuildScript => (),

                        // TODO support building tests. Should integrate with whatever GN
                        // metadata collection system used by the main build.
                        GnRustType::Example | GnRustType::Bench | GnRustType::Test => (),
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_combine_platform_cfg() {
        assert_eq!(combine_platform_cfg("cfg(kernel)", None).unwrap(), "cfg(kernel)");
        assert_eq!(combine_platform_cfg("cfg(not(kernel))", None).unwrap(), "cfg(not(kernel))");
        assert_eq!(
            combine_platform_cfg("cfg(not(kernel))", Some("cfg(target_os = \"fuchsia\")")).unwrap(),
            "cfg(all(not(kernel), target_os = \"fuchsia\"))"
        );
        assert_eq!(
            combine_platform_cfg("cfg(kernel)", Some("cfg(target_arch = \"aarch64\")")).unwrap(),
            "cfg(all(kernel, target_arch = \"aarch64\"))"
        );
        let triple_combined = combine_platform_cfg(
            "cfg(not(target_os = \"fuchsia\"))",
            Some("x86_64-unknown-linux-gnu"),
        )
        .unwrap();
        assert_eq!(
            crate::cfg::target_to_gn_conditional(&triple_combined).unwrap(),
            "(!(current_os == \"fuchsia\") && (current_cpu == \"x64\" && current_os == \"linux\"))"
        );
    }

    fn envs(envs: &[Env]) -> EnvSet {
        envs.iter().copied().collect()
    }

    #[test]
    fn test_env_subset_cfg_userspace_only() {
        let reachable = envs(&[Env::Fuchsia, Env::Host]);
        assert_eq!(
            env_subset_cfg(envs(&[Env::Fuchsia]), reachable),
            "cfg(target_os = \"fuchsia\")"
        );
        assert_eq!(
            env_subset_cfg(envs(&[Env::Host]), reachable),
            "cfg(not(target_os = \"fuchsia\"))"
        );
    }

    #[test]
    fn test_env_subset_cfg_with_kernel() {
        let reachable = envs(&[Env::Kernel, Env::Fuchsia, Env::Host]);
        assert_eq!(env_subset_cfg(envs(&[Env::Kernel]), reachable), "cfg(kernel)");
        assert_eq!(env_subset_cfg(envs(&[Env::Fuchsia, Env::Host]), reachable), "cfg(not(kernel))");
        // Kernel toolchains also set `current_os = "fuchsia"`, so `kernel` must be excluded.
        assert_eq!(
            env_subset_cfg(envs(&[Env::Fuchsia]), reachable),
            "cfg(all(not(kernel), target_os = \"fuchsia\"))"
        );
        assert_eq!(
            env_subset_cfg(envs(&[Env::Host]), reachable),
            "cfg(all(not(kernel), not(target_os = \"fuchsia\")))"
        );
        assert_eq!(
            env_subset_cfg(envs(&[Env::Kernel, Env::Fuchsia]), reachable),
            "cfg(any(kernel, target_os = \"fuchsia\"))"
        );
        assert_eq!(
            env_subset_cfg(envs(&[Env::Kernel, Env::Host]), reachable),
            "cfg(any(kernel, not(target_os = \"fuchsia\")))"
        );
    }

    #[test]
    fn test_env_subset_cfg_kernel_and_one_userspace_env() {
        let reachable = envs(&[Env::Kernel, Env::Fuchsia]);
        assert_eq!(env_subset_cfg(envs(&[Env::Kernel]), reachable), "cfg(kernel)");
        assert_eq!(env_subset_cfg(envs(&[Env::Fuchsia]), reachable), "cfg(not(kernel))");
    }

    #[test]
    fn test_from_host_metadata_walks_only_normal_edges() {
        let meta: Metadata = serde_json::from_str(
            r#"{
                "packages": [
                    {
                        "name": "root",
                        "version": "0.1.0",
                        "id": "root",
                        "dependencies": [],
                        "targets": [{"kind": ["lib"], "crate_types": ["lib"], "name": "root", "src_path": "/root/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/root/Cargo.toml"
                    },
                    {
                        "name": "host_lib",
                        "version": "1.0.0",
                        "id": "host_lib",
                        "dependencies": [],
                        "targets": [{"kind": ["lib"], "crate_types": ["lib"], "name": "host_lib", "src_path": "/host_lib/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/host_lib/Cargo.toml"
                    },
                    {
                        "name": "host_macro",
                        "version": "1.0.0",
                        "id": "host_macro",
                        "dependencies": [],
                        "targets": [{"kind": ["proc-macro"], "crate_types": ["proc-macro"], "name": "host_macro", "src_path": "/host_macro/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/host_macro/Cargo.toml"
                    },
                    {
                        "name": "macro_dep",
                        "version": "1.0.0",
                        "id": "macro_dep",
                        "dependencies": [],
                        "targets": [{"kind": ["lib"], "crate_types": ["lib"], "name": "macro_dep", "src_path": "/macro_dep/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/macro_dep/Cargo.toml"
                    },
                    {
                        "name": "build_dep",
                        "version": "1.0.0",
                        "id": "build_dep",
                        "dependencies": [],
                        "targets": [{"kind": ["lib"], "crate_types": ["lib"], "name": "build_dep", "src_path": "/build_dep/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/build_dep/Cargo.toml"
                    },
                    {
                        "name": "dev_dep",
                        "version": "1.0.0",
                        "id": "dev_dep",
                        "dependencies": [],
                        "targets": [{"kind": ["lib"], "crate_types": ["lib"], "name": "dev_dep", "src_path": "/dev_dep/src/lib.rs"}],
                        "features": {},
                        "manifest_path": "/dev_dep/Cargo.toml"
                    }
                ],
                "workspace_members": ["root"],
                "resolve": {
                    "root": "root",
                    "nodes": [
                        {
                            "id": "root",
                            "dependencies": ["host_lib", "dev_dep"],
                            "deps": [
                                {"name": "host_lib", "pkg": "host_lib", "dep_kinds": [{"kind": null}]},
                                {"name": "dev_dep", "pkg": "dev_dep", "dep_kinds": [{"kind": "dev"}]}
                            ]
                        },
                        {
                            "id": "host_lib",
                            "dependencies": ["host_macro", "build_dep"],
                            "deps": [
                                {"name": "host_macro", "pkg": "host_macro", "dep_kinds": [{"kind": null}]},
                                {"name": "build_dep", "pkg": "build_dep", "dep_kinds": [{"kind": "build"}]}
                            ]
                        },
                        {
                            "id": "host_macro",
                            "dependencies": ["macro_dep"],
                            "deps": [
                                {"name": "macro_dep", "pkg": "macro_dep", "dep_kinds": [{"kind": null}]}
                            ]
                        },
                        {"id": "macro_dep", "dependencies": [], "deps": [], "features": ["macro_feat"]},
                        {"id": "build_dep", "dependencies": [], "deps": [], "features": ["default"]},
                        {"id": "dev_dep", "dependencies": [], "deps": [], "features": ["default"]}
                    ]
                },
                "workspace_root": "/root",
                "target_directory": "/root/target",
                "build_directory": "/root/target",
                "version": 1
            }"#,
        )
        .unwrap();

        let pkg_by_id: HashMap<&PackageId, &Package> =
            meta.packages.iter().map(|p| (&p.id, p)).collect();
        let host_env = EnvResolve::from_host_metadata(&meta, &pkg_by_id);
        let reachable: BTreeSet<&str> =
            host_env.reachable.iter().map(|id| id.repr.as_str()).collect();
        assert_eq!(reachable, BTreeSet::from(["host_lib", "host_macro", "macro_dep"]));
        assert_eq!(
            host_env.features.get(&PackageId { repr: "macro_dep".to_string() }),
            Some(&BTreeSet::from([Feature::new("macro_feat".to_string())]))
        );

        let (target_env, target_macros) = EnvResolve::from_target_metadata(&meta, &pkg_by_id);
        let target_reachable: BTreeSet<&str> =
            target_env.reachable.iter().map(|id| id.repr.as_str()).collect();
        assert_eq!(target_reachable, BTreeSet::from(["host_lib"]));
        assert_eq!(target_macros, HashSet::from([PackageId { repr: "host_macro".to_string() }]));
    }
}
