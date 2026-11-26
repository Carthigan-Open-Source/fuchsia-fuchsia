// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use fidl::endpoints::create_endpoints;
use fidl_fuchsia_component_runner as frunner;
use fidl_fuchsia_unknown as funknown;
use fxfs_unicode::CasefoldStr;
use starnix_sync::{LockDepMutex, NsMountRegistryLock};
use starnix_uapi::errno;
use starnix_uapi::errors::Errno;
use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Returns whether canonical `path` refers to `/pkg` or a descendant under `/pkg/`.
fn is_pkg_ns_path(path: &str) -> bool {
    path == "/pkg" || path.starts_with("/pkg/")
}

/// Casefold-normalizes each segment of canonical `path` using Fxfs's Unicode casefolding rules.
///
/// Because Fxfs resolves subdirectories beneath any `+F` (casefolded) directory
/// case-insensitively, normalizing all non-`/pkg` lease paths ensures differently-cased aliases
/// under a casefolded directory collide without walking the remote hierarchy to query `+F` per
/// ancestor. This intentionally over-constrains non-casefolded directories: two distinct
/// case-sensitive sibling directories whose names differ only in case cannot be mounted
/// concurrently.
fn casefold_ns_path(path: &str) -> String {
    let mut normalized = String::with_capacity(path.len());
    for segment in path.strip_prefix('/').unwrap_or(path).split('/') {
        normalized.push('/');
        normalized.extend(CasefoldStr::new(segment).casefold_normalized_chars());
    }
    normalized
}

/// Returns whether two canonical namespace paths are equal or stand in a component-wise
/// ancestor/descendant relationship.
fn paths_overlap(a: &str, b: &str) -> bool {
    let (shorter, longer) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    longer.starts_with(shorter)
        && longer.as_bytes().get(shorter.len()).copied().unwrap_or(b'/') == b'/'
}

/// Tracks active non-`/pkg` container namespace paths held by mounted remote filesystems.
#[derive(Debug, Default)]
struct NsMountRegistry {
    leases: LockDepMutex<BTreeSet<String>, NsMountRegistryLock>,
}

/// RAII lease releasing a container namespace path from `NsMountRegistry` when dropped.
#[derive(Debug)]
#[must_use = "dropping NsMountLease immediately releases the exclusive namespace mount lease"]
pub struct NsMountLease {
    registry: Arc<NsMountRegistry>,
    path: String,
}

impl Drop for NsMountLease {
    fn drop(&mut self) {
        let removed = self.registry.leases.lock().remove(&self.path);
        debug_assert!(removed, "NsMountLease path {} missing from registry", self.path);
    }
}

impl NsMountRegistry {
    /// Acquires an exclusive lease for canonical namespace `path`.
    ///
    /// Non-canonical `path` inputs fail with `ENOENT`. Paths under `/pkg` are exempt and return
    /// `Ok(None)`. Any non-`/pkg` path whose casefold-normalized form overlaps an active lease
    /// fails with `EBUSY`.
    fn acquire(self: &Arc<Self>, path: &str) -> Result<Option<NsMountLease>, Errno> {
        if !is_canonical_ns_path(path) {
            return Err(errno!(ENOENT));
        }
        if is_pkg_ns_path(path) {
            return Ok(None);
        }

        let normalized_path = casefold_ns_path(path);
        let mut leases = self.leases.lock();
        if leases.iter().any(|existing| paths_overlap(existing, &normalized_path)) {
            return Err(errno!(EBUSY));
        }

        let inserted = leases.insert(normalized_path.clone());
        debug_assert!(inserted, "NsMountRegistry inserted duplicate lease for {normalized_path}");
        Ok(Some(NsMountLease { registry: Arc::clone(self), path: normalized_path }))
    }
}

/// Purpose for which a container namespace directory is being opened.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NamespaceNodePurpose {
    /// Backing directory for a `remotefs` or `remote_bundle` filesystem mount.
    DirectoryMount { read_only: bool },
    /// Encryption key directory (`keylocation=`) for a `remotevol` volume mount.
    VolumeKeys,
}

/// Returns whether `path` is a canonical absolute path suitable for addressing a container
/// namespace entry or subdirectory.
///
/// Canonical namespace paths start with `/`, contain at least one path segment, do not end with
/// `/`, and contain no empty (`//`), `.`, or `..` segments.
fn is_canonical_ns_path(path: &str) -> bool {
    path.starts_with('/')
        && path.len() > 1
        && !path.ends_with('/')
        && path[1..]
            .split('/')
            .all(|segment| !segment.is_empty() && segment != "." && segment != "..")
}

/// Returns whether `path` refers to a namespace capability that must never be mounted or opened as
/// a directory tree in the container VFS.
fn is_disallowed_ns_dir_path(path: &str) -> bool {
    matches!(path, "/svc" | "/tmp_lifecycle")
        || path.starts_with("/svc/")
        || path.starts_with("/tmp_lifecycle/")
}

/// Returns whether canonical `path` contains an `"fbe_keys"` segment.
fn has_fbe_keys_segment(path: &str) -> bool {
    path.strip_prefix('/').is_some_and(|rest| rest.split('/').any(|segment| segment == "fbe_keys"))
}

/// Validates that opening `remaining_subdir` relative to namespace capability root `ns_root`
/// is allowed for `purpose`.
pub fn check_ns_dir_path(
    ns_root: &str,
    remaining_subdir: &str,
    purpose: NamespaceNodePurpose,
) -> Result<(), Errno> {
    if !is_canonical_ns_path(ns_root) {
        return Err(errno!(ENOENT));
    }
    let full_path;
    let resolved_path = if remaining_subdir.is_empty() {
        ns_root
    } else {
        full_path = format!("{ns_root}/{remaining_subdir}");
        if !is_canonical_ns_path(&full_path) {
            return Err(errno!(ENOENT));
        }
        &full_path
    };
    if is_disallowed_ns_dir_path(resolved_path) {
        return Err(errno!(ENOENT));
    }

    match purpose {
        NamespaceNodePurpose::DirectoryMount { read_only } => {
            if is_pkg_ns_path(ns_root) {
                if !read_only || !resolved_path.starts_with("/pkg/data/") {
                    return Err(errno!(EACCES));
                }
            } else if (remaining_subdir.is_empty() && matches!(ns_root, "/data" | "/userdata"))
                || has_fbe_keys_segment(resolved_path)
            {
                return Err(errno!(EACCES));
            }
        }
        NamespaceNodePurpose::VolumeKeys => {
            if !matches!(resolved_path, "/data/fbe_keys" | "/userdata/fbe_keys" | "/fbe_keys") {
                return Err(errno!(EACCES));
            }
        }
    }

    Ok(())
}

#[derive(Debug)]
pub struct ContainerNamespace {
    /// Internal collection of path to namespace entry.
    namespace_entries: HashMap<PathBuf, funknown::CloneableSynchronousProxy>,
    /// Tracks active exclusive non-`/pkg` mount leases in this container namespace.
    mount_registry: Arc<NsMountRegistry>,
}

impl ContainerNamespace {
    pub fn new() -> Self {
        Self {
            namespace_entries: Default::default(),
            mount_registry: Arc::new(NsMountRegistry::default()),
        }
    }

    /// Acquires an exclusive mount lease for canonical namespace `path`.
    ///
    /// Non-canonical `path` inputs fail with `ENOENT`. Paths under `/pkg` are exempt and return
    /// `Ok(None)`. Any non-`/pkg` path whose casefold-normalized form overlaps an active lease
    /// fails with `EBUSY`.
    pub(crate) fn acquire_mount_lease(&self, path: &str) -> Result<Option<NsMountLease>, Errno> {
        self.mount_registry.acquire(path)
    }

    /// Returns a bool indicating whether this ContainerNamespace contains a
    /// channel entry corresponding to the given path.
    pub fn has_channel_entry(&self, channel_path: impl AsRef<Path>) -> bool {
        return self.namespace_entries.contains_key(channel_path.as_ref());
    }

    /// Removes and returns a channel at the given namespace path.
    pub fn remove_namespace_channel(
        &mut self,
        channel_path: impl AsRef<Path>,
    ) -> Result<zx::Channel, anyhow::Error> {
        let path = channel_path.as_ref();
        if !path.is_absolute() {
            anyhow::bail!(
                "Invalid parameter provided to remove_namespace_channel: {}",
                path.display()
            );
        }

        match self.namespace_entries.remove(path) {
            Some(cloneable_proxy) => Ok(cloneable_proxy.into_channel()),
            None => anyhow::bail!("Could not find an entry for {}", path.display()),
        }
    }

    /// Attempts to find a channel at the given namespace path.
    pub fn get_namespace_channel(
        &self,
        channel_path: impl AsRef<Path>,
    ) -> Result<zx::Channel, anyhow::Error> {
        let path = channel_path.as_ref();
        if !path.is_absolute() {
            anyhow::bail!(
                "Invalid parameter provided to get_namespace_channel: {}",
                path.display()
            );
        }

        match self.namespace_entries.get(path) {
            Some(cloneable_proxy) => {
                let (cloned_client, cloned_server) =
                    create_endpoints::<funknown::CloneableMarker>();
                let clone_result = cloneable_proxy.clone(cloned_server);
                if clone_result.is_err() {
                    anyhow::bail!("Unable to clone the proxy channel for {}!", path.display())
                }
                Ok(cloned_client.into_channel())
            }
            None => anyhow::bail!("Could not find an entry for {}", path.display()),
        }
    }

    /// Resolves the closest matching namespace root entry for canonical `search_path` without cloning
    /// its channel, returning `(matched_root, remaining_subdir)`.
    pub fn find_closest_entry<'a>(
        &self,
        search_path: &'a str,
    ) -> Result<(&'a str, &'a str), anyhow::Error> {
        if !is_canonical_ns_path(search_path) {
            anyhow::bail!("Non-canonical path provided to find_closest_entry: {}", search_path);
        }
        if is_disallowed_ns_dir_path(search_path) {
            anyhow::bail!(
                "Disallowed namespace path provided to find_closest_entry: {}",
                search_path
            );
        }

        let mut prefix = search_path;
        loop {
            if self.has_channel_entry(prefix) {
                let remaining_subdir = search_path.get(prefix.len() + 1..).unwrap_or("");
                return Ok((prefix, remaining_subdir));
            }
            let Some((parent, _)) = prefix.rsplit_once('/') else {
                break;
            };
            if parent.is_empty() {
                break;
            }
            prefix = parent;
        }

        anyhow::bail!("Unable to find a namespace corresponding to {}", search_path);
    }

    /// Attempts to clone this ContainerNamespace, returning an error if the
    /// proxy cloning process failed.
    pub fn try_clone(&self) -> Result<ContainerNamespace, anyhow::Error> {
        let mut cloned_entries = HashMap::new();
        for (path, _) in &self.namespace_entries {
            match self.get_namespace_channel(path) {
                Ok(cloned_channel) => {
                    cloned_entries.insert(
                        path.clone(),
                        funknown::CloneableSynchronousProxy::new(cloned_channel),
                    );
                }
                Err(err) => {
                    anyhow::bail!(
                        "The ContainerNamespace clone operation for {} has failed: {}",
                        path.display(),
                        err,
                    )
                }
            }
        }
        Ok(ContainerNamespace {
            namespace_entries: cloned_entries,
            mount_registry: Arc::new(NsMountRegistry::default()),
        })
    }
}

impl From<Vec<frunner::ComponentNamespaceEntry>> for ContainerNamespace {
    fn from(namespace: Vec<frunner::ComponentNamespaceEntry>) -> Self {
        let mut namespace_entries = HashMap::new();
        for mut entry in namespace {
            if let (Some(entry_name), Some(entry_dir)) =
                (entry.path.clone(), entry.directory.take())
            {
                let entry_channel = entry_dir.into_channel();
                namespace_entries.insert(
                    PathBuf::from(entry_name),
                    funknown::CloneableSynchronousProxy::new(entry_channel),
                );
            }
        }
        ContainerNamespace {
            namespace_entries,
            mount_registry: Arc::new(NsMountRegistry::default()),
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use fidl::endpoints::{ClientEnd, Proxy};
    use fidl_fuchsia_io as fio;
    use fuchsia_fs::directory;

    #[::fuchsia::test]
    fn correctly_reports_entries() {
        // Initialize with only the /pkg channel.
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        let data_handle = ClientEnd::new(pkg_channel);
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/pkg".to_string()),
            directory: Some(data_handle),
            ..Default::default()
        });

        // Assert that /pkg is reported, and /data is not.
        let cn_under_test = ContainerNamespace::from(ns);
        assert!(cn_under_test.has_channel_entry("/pkg"));
        assert_eq!(cn_under_test.has_channel_entry("/data"), false);
    }

    #[::fuchsia::test]
    fn correctly_provides_and_retains_channel_entries() {
        // Initialize with only the /pkg channel.
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        let data_handle = ClientEnd::new(pkg_channel);
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/pkg".to_string()),
            directory: Some(data_handle),
            ..Default::default()
        });

        // Assert that we can get a channel for /pkg, that the channel is valid,
        // and that the ContainerNamespace still retains its own /pkg reference.
        let cn_under_test = ContainerNamespace::from(ns);
        let returned_channel = cn_under_test
            .get_namespace_channel("/pkg")
            .expect("get_namespace_channel should return a valid /pkg channel.");
        assert!(returned_channel.write(b"hello", &mut vec![]).is_ok());
        assert!(cn_under_test.has_channel_entry("/pkg"));
    }

    #[::fuchsia::test]
    fn returns_err_on_invalid_request() {
        let _stub_exec = fuchsia_async::TestExecutor::new();

        // Initialize with no channels, and validate request fails.
        let cn_under_test = ContainerNamespace::new();
        assert!(cn_under_test.get_namespace_channel("/pkg").is_err());
    }

    #[::fuchsia::test]
    fn correctly_returns_closest_channel_partial_match() {
        // Initialize with only the /pkg channel.
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        let data_handle = ClientEnd::new(pkg_channel);
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/pkg".to_string()),
            directory: Some(data_handle),
            ..Default::default()
        });

        // Assert that a request for a namespace extension path
        // (e.g. /pkg/foo/bar) resolves to `/pkg` and yields a valid channel for it.
        let cn_under_test = ContainerNamespace::from(ns);
        let (ns_root, subdir) = cn_under_test
            .find_closest_entry("/pkg/foo/bar")
            .expect("find_closest_entry should resolve /pkg.");
        assert_eq!(ns_root, "/pkg");
        let returned_channel = cn_under_test
            .get_namespace_channel(ns_root)
            .expect("get_namespace_channel should return a valid /pkg channel.");

        // Assert that the channel is valid, and the ContainerNamespace retains
        // a reference to the root channel as well.
        assert!(returned_channel.write(b"hello", &mut vec![]).is_ok());
        assert!(cn_under_test.has_channel_entry("/pkg"));

        // Assert that the remaining subdir returned is correct.
        assert_eq!(subdir, "foo/bar");
    }

    #[::fuchsia::test]
    fn correctly_returns_closest_channel_exact_match() {
        // Initialize with only the /pkg channel.
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        let data_handle = ClientEnd::new(pkg_channel);
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/pkg".to_string()),
            directory: Some(data_handle),
            ..Default::default()
        });

        // Assert that a request for an exact namespace (e.g. /pkg)
        // resolves to `/pkg` and yields a valid channel for it.
        let cn_under_test = ContainerNamespace::from(ns);
        let (ns_root, subdir) = cn_under_test
            .find_closest_entry("/pkg")
            .expect("find_closest_entry should resolve /pkg.");
        assert_eq!(ns_root, "/pkg");
        let returned_channel = cn_under_test
            .get_namespace_channel(ns_root)
            .expect("get_namespace_channel should return a valid /pkg channel.");

        // Assert that the channel is valid, and the ContainerNamespace retains
        // a reference to the root channel as well.
        assert!(returned_channel.write(b"hello", &mut vec![]).is_ok());
        assert!(cn_under_test.has_channel_entry("/pkg"));

        // Assert that the remaining subdir returned is correct.
        assert_eq!(subdir, "");
    }

    #[::fuchsia::test]
    fn correctly_clones() {
        // Initialize with only the /pkg channel.
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        let data_handle = ClientEnd::new(pkg_channel);
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/pkg".to_string()),
            directory: Some(data_handle),
            ..Default::default()
        });

        let cn_under_test = ContainerNamespace::from(ns);
        let clone_under_test = cn_under_test.try_clone().expect("Clone should succeed.");

        // Assert both original and clone contain /pkg channel references,
        // and that those channels are both valid.
        let original_channel = cn_under_test
            .get_namespace_channel("/pkg")
            .expect("get_namespace_channel should return a valid /pkg channel.");
        let cloned_channel = clone_under_test
            .get_namespace_channel("/pkg")
            .expect("get_namespace_channel should return a valid /pkg channel.");
        assert!(original_channel.write(b"hello", &mut vec![]).is_ok());
        assert!(cloned_channel.write(b"hello", &mut vec![]).is_ok());

        // Assert both original and clone retain their own references.
        assert!(cn_under_test.has_channel_entry("/pkg"));
        assert!(clone_under_test.has_channel_entry("/pkg"));
    }

    #[::fuchsia::test]
    fn removes_namespace_channel() {
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        let pkg_channel: zx::Channel =
            directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                .expect("failed to open /pkg")
                .into_channel()
                .expect("into_channel")
                .into();
        ns.push(frunner::ComponentNamespaceEntry {
            path: Some("/tmp_lifecycle".to_string()),
            directory: Some(ClientEnd::new(pkg_channel)),
            ..Default::default()
        });

        let mut cn_under_test = ContainerNamespace::from(ns);
        assert!(cn_under_test.remove_namespace_channel("tmp_lifecycle").is_err());
        assert!(cn_under_test.has_channel_entry("/tmp_lifecycle"));
        let removed_channel = cn_under_test
            .remove_namespace_channel("/tmp_lifecycle")
            .expect("remove_namespace_channel should succeed");
        assert!(removed_channel.write(b"hello", &mut vec![]).is_ok());
        assert!(!cn_under_test.has_channel_entry("/tmp_lifecycle"));
        assert!(cn_under_test.remove_namespace_channel("/tmp_lifecycle").is_err());
    }

    #[::fuchsia::test]
    fn rejects_non_canonical_and_disallowed_paths() {
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let mut ns = Vec::<frunner::ComponentNamespaceEntry>::new();
        for path in ["/pkg", "/svc", "/tmp_lifecycle"] {
            let pkg_channel: zx::Channel =
                directory::open_in_namespace("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE)
                    .expect("failed to open /pkg")
                    .into_channel()
                    .expect("into_channel")
                    .into();
            ns.push(frunner::ComponentNamespaceEntry {
                path: Some(path.to_string()),
                directory: Some(ClientEnd::new(pkg_channel)),
                ..Default::default()
            });
        }
        let cn_under_test = ContainerNamespace::from(ns);

        for invalid in [
            "",
            "/",
            ".",
            "..",
            "pkg",
            "/pkg/",
            "//pkg",
            "/pkg//data",
            "/pkg/.",
            "/pkg/..",
            "/pkg/data/../meta",
            "/svc",
            "/svc/fuchsia.logger.LogSink",
            "/tmp_lifecycle",
            "/tmp_lifecycle/bootreason",
        ] {
            assert!(
                cn_under_test.find_closest_entry(invalid).is_err(),
                "expected find_closest_entry({invalid:?}) to fail"
            );
            for purpose in [
                NamespaceNodePurpose::DirectoryMount { read_only: true },
                NamespaceNodePurpose::DirectoryMount { read_only: false },
                NamespaceNodePurpose::VolumeKeys,
            ] {
                assert_eq!(
                    check_ns_dir_path(invalid, "", purpose),
                    Err(errno!(ENOENT)),
                    "expected check_ns_dir_path({invalid:?}, \"\", {purpose:?}) to fail with ENOENT"
                );
            }
        }

        for invalid_subdir in ["/sub", "a//b", "a/./b", "a/../b", "a/"] {
            assert_eq!(
                check_ns_dir_path(
                    "/data",
                    invalid_subdir,
                    NamespaceNodePurpose::DirectoryMount { read_only: true },
                ),
                Err(errno!(ENOENT)),
                "expected invalid subdir {invalid_subdir:?} to fail with ENOENT"
            );
        }
    }

    #[::fuchsia::test]
    fn find_closest_entry_resolves_without_cloning() {
        let _stub_exec = fuchsia_async::TestExecutor::new();
        let (data_client, data_server) = zx::Channel::create();
        let (fbe_keys_client, fbe_keys_server) = zx::Channel::create();
        let (foo_bar_client, foo_bar_server) = zx::Channel::create();
        let cn_under_test = ContainerNamespace::from(vec![
            frunner::ComponentNamespaceEntry {
                path: Some("/data".to_string()),
                directory: Some(ClientEnd::new(data_client)),
                ..Default::default()
            },
            frunner::ComponentNamespaceEntry {
                path: Some("/data/fbe_keys".to_string()),
                directory: Some(ClientEnd::new(fbe_keys_client)),
                ..Default::default()
            },
            frunner::ComponentNamespaceEntry {
                path: Some("/foo/bar".to_string()),
                directory: Some(ClientEnd::new(foo_bar_client)),
                ..Default::default()
            },
        ]);

        assert_eq!(cn_under_test.find_closest_entry("/data").unwrap(), ("/data", ""));
        assert_eq!(cn_under_test.find_closest_entry("/data/sub").unwrap(), ("/data", "sub"));
        assert_eq!(
            cn_under_test.find_closest_entry("/data/fbe_keys").unwrap(),
            ("/data/fbe_keys", "")
        );
        assert_eq!(
            cn_under_test.find_closest_entry("/data/fbe_keys/sub").unwrap(),
            ("/data/fbe_keys", "sub")
        );
        assert_eq!(
            cn_under_test.find_closest_entry("/data/fbe_keys_extra").unwrap(),
            ("/data", "fbe_keys_extra")
        );
        assert_eq!(cn_under_test.find_closest_entry("/foo/bar").unwrap(), ("/foo/bar", ""));
        assert_eq!(
            cn_under_test.find_closest_entry("/foo/bar/sub/leaf").unwrap(),
            ("/foo/bar", "sub/leaf")
        );
        assert!(cn_under_test.find_closest_entry("/foo").is_err());

        // Resolving namespace entries must not send any `Clone` messages on the channels.
        let mut buf = zx::MessageBuf::new();
        assert_eq!(data_server.read(&mut buf), Err(zx::Status::SHOULD_WAIT));
        assert_eq!(fbe_keys_server.read(&mut buf), Err(zx::Status::SHOULD_WAIT));
        assert_eq!(foo_bar_server.read(&mut buf), Err(zx::Status::SHOULD_WAIT));
    }

    #[::fuchsia::test]
    fn check_ns_dir_path_pkg_rules() {
        for (ns_root, subdir) in [
            ("/pkg", ""),
            ("/pkg", "data"),
            ("/pkg", "meta"),
            ("/pkg", "bin/starnix_kernel"),
            ("/pkg/data", ""),
            ("/pkg/meta", "sub"),
        ] {
            for purpose in [
                NamespaceNodePurpose::DirectoryMount { read_only: true },
                NamespaceNodePurpose::DirectoryMount { read_only: false },
                NamespaceNodePurpose::VolumeKeys,
            ] {
                assert_eq!(
                    check_ns_dir_path(ns_root, subdir, purpose),
                    Err(errno!(EACCES)),
                    "expected check_ns_dir_path({ns_root:?}, {subdir:?}, {purpose:?}) to fail with EACCES"
                );
            }
        }

        for (ns_root, subdir) in [
            ("/pkg", "data/system"),
            ("/pkg", "data/system/subdir"),
            ("/pkg/data", "system"),
            ("/pkg/data/system", ""),
        ] {
            assert_eq!(
                check_ns_dir_path(
                    ns_root,
                    subdir,
                    NamespaceNodePurpose::DirectoryMount { read_only: true },
                ),
                Ok(())
            );
            assert_eq!(
                check_ns_dir_path(
                    ns_root,
                    subdir,
                    NamespaceNodePurpose::DirectoryMount { read_only: false },
                ),
                Err(errno!(EACCES))
            );
            assert_eq!(
                check_ns_dir_path(ns_root, subdir, NamespaceNodePurpose::VolumeKeys),
                Err(errno!(EACCES))
            );
        }
    }

    #[::fuchsia::test]
    fn check_ns_dir_path_storage_and_bare_root_rules() {
        // Bare storage roots that may contain volume keys cannot be mounted directly or used as
        // volume key directories.
        for bare_root in ["/data", "/userdata"] {
            for purpose in [
                NamespaceNodePurpose::DirectoryMount { read_only: true },
                NamespaceNodePurpose::DirectoryMount { read_only: false },
                NamespaceNodePurpose::VolumeKeys,
            ] {
                assert_eq!(
                    check_ns_dir_path(bare_root, "", purpose),
                    Err(errno!(EACCES)),
                    "expected check_ns_dir_path({bare_root:?}, \"\", {purpose:?}) to fail with EACCES"
                );
            }
        }

        // Non-fbe_keys bare roots (such as `/persist`) and subdirectories under storage roots are
        // allowed for directory mounts (both read-only and read-write), but rejected for volume
        // keys.
        for (ns_root, subdir) in [
            ("/persist", ""),
            ("/erofs_blobs", ""),
            ("/custom_root", ""),
            ("/foo/bar", ""),
            ("/data", "subdir"),
            ("/userdata", "metadata"),
            ("/userdata", "data"),
            ("/persist", "sensors"),
            ("/erofs_blobs", "bundle"),
            ("/foo/bar", "subdir"),
        ] {
            for read_only in [true, false] {
                assert_eq!(
                    check_ns_dir_path(
                        ns_root,
                        subdir,
                        NamespaceNodePurpose::DirectoryMount { read_only },
                    ),
                    Ok(()),
                    "expected check_ns_dir_path({ns_root:?}, {subdir:?}, DirectoryMount) to succeed"
                );
            }
            assert_eq!(
                check_ns_dir_path(ns_root, subdir, NamespaceNodePurpose::VolumeKeys),
                Err(errno!(EACCES)),
                "expected check_ns_dir_path({ns_root:?}, {subdir:?}, VolumeKeys) to fail with EACCES"
            );
        }
    }

    #[::fuchsia::test]
    fn check_ns_dir_path_fbe_keys_rules() {
        // Dedicated fbe_keys paths are allowed only for VolumeKeys (whether nested inside a shared
        // storage root or supplied as their own capability), and rejected for directory mounts.
        for (ns_root, subdir) in [
            ("/data", "fbe_keys"),
            ("/userdata", "fbe_keys"),
            ("/data/fbe_keys", ""),
            ("/userdata/fbe_keys", ""),
            ("/fbe_keys", ""),
        ] {
            assert_eq!(
                check_ns_dir_path(ns_root, subdir, NamespaceNodePurpose::VolumeKeys),
                Ok(()),
                "expected check_ns_dir_path({ns_root:?}, {subdir:?}, VolumeKeys) to succeed"
            );
            for read_only in [true, false] {
                assert_eq!(
                    check_ns_dir_path(
                        ns_root,
                        subdir,
                        NamespaceNodePurpose::DirectoryMount { read_only },
                    ),
                    Err(errno!(EACCES)),
                    "expected check_ns_dir_path({ns_root:?}, {subdir:?}, DirectoryMount) to fail with EACCES"
                );
            }
        }

        // Subpaths containing an `fbe_keys` segment or `fbe_keys` under non-key roots (including
        // multi-segment roots) are rejected for both DirectoryMount and VolumeKeys.
        for (ns_root, subdir) in [
            ("/data", "subdir/fbe_keys"),
            ("/data", "fbe_keys/key_file"),
            ("/userdata", "fbe_keys/key_file"),
            ("/data/fbe_keys", "key_file"),
            ("/fbe_keys", "key_file"),
            ("/persist", "fbe_keys"),
            ("/foo/bar", "fbe_keys"),
            ("/foo/bar", "subdir/fbe_keys"),
            ("/foo/bar", "fbe_keys/sub"),
        ] {
            for purpose in [
                NamespaceNodePurpose::DirectoryMount { read_only: true },
                NamespaceNodePurpose::DirectoryMount { read_only: false },
                NamespaceNodePurpose::VolumeKeys,
            ] {
                assert_eq!(
                    check_ns_dir_path(ns_root, subdir, purpose),
                    Err(errno!(EACCES)),
                    "expected check_ns_dir_path({ns_root:?}, {subdir:?}, {purpose:?}) to fail with EACCES"
                );
            }
        }
    }

    #[::fuchsia::test]
    fn ns_mount_registry_rejects_non_canonical_and_exempts_pkg() {
        let registry = Arc::new(NsMountRegistry::default());

        // Non-canonical paths are rejected.
        for invalid in ["", "/", "data/a", "/data/a/"] {
            assert_eq!(registry.acquire(invalid).unwrap_err(), errno!(ENOENT));
        }

        // `/pkg` and `/pkg/...` are exempt and never return a lease.
        assert!(registry.acquire("/pkg").unwrap().is_none());
        assert!(registry.acquire("/pkg/data/dir").unwrap().is_none());
        assert!(registry.acquire("/pkg/data/dir").unwrap().is_none());
        assert!(registry.acquire("/pkg/data").unwrap().is_none());

        // Sibling `/pkg_other` and non-lowercase `/PKG` are not `/pkg/...` and are exclusively
        // leased.
        let pkg_other_lease = registry.acquire("/pkg_other/dir").unwrap().expect("non-pkg lease");
        assert_eq!(registry.acquire("/pkg_other/dir").unwrap_err(), errno!(EBUSY));
        drop(pkg_other_lease);
        let upper_pkg_lease = registry.acquire("/PKG/data/dir").unwrap().expect("non-pkg lease");
        assert_eq!(registry.acquire("/PKG/data/dir").unwrap_err(), errno!(EBUSY));
        drop(upper_pkg_lease);
    }

    #[::fuchsia::test]
    fn ns_mount_registry_tracks_exclusive_leases() {
        let registry = Arc::new(NsMountRegistry::default());
        let lease_a = registry.acquire("/data/a").unwrap().expect("lease for /data/a");

        // Exact, descendant, and ancestor overlaps fail with EBUSY.
        assert_eq!(registry.acquire("/data/a").unwrap_err(), errno!(EBUSY));
        assert_eq!(registry.acquire("/data/a/b").unwrap_err(), errno!(EBUSY));
        assert_eq!(registry.acquire("/data").unwrap_err(), errno!(EBUSY));

        // Casefold-normalized aliases (ASCII case, default-ignorable code points, and Unicode
        // NFC/NFD equivalents) collide under Fxfs casefolding rules.
        assert_eq!(registry.acquire("/data/A").unwrap_err(), errno!(EBUSY));
        assert_eq!(registry.acquire("/data/A/b").unwrap_err(), errno!(EBUSY));
        assert_eq!(registry.acquire("/data/a\u{200b}").unwrap_err(), errno!(EBUSY));
        let lease_cafe =
            registry.acquire("/data/caf\u{00e9}").unwrap().expect("lease for /data/café");
        assert_eq!(registry.acquire("/data/CAFE\u{0301}").unwrap_err(), errno!(EBUSY));
        assert_eq!(registry.acquire("/data/CAFE\u{0301}/sub").unwrap_err(), errno!(EBUSY));
        drop(lease_cafe);

        // Component-boundary check: `/data/ab` does not overlap `/data/a`.
        let lease_ab = registry.acquire("/data/ab").unwrap().expect("sibling /data/ab allowed");

        // Dropping `/data/a` releases it and allows descendant/ancestor acquisitions.
        drop(lease_a);
        let lease_a_sub = registry.acquire("/data/a/b").unwrap().expect("released /data/a");
        assert_eq!(registry.acquire("/data/a").unwrap_err(), errno!(EBUSY));

        drop(lease_a_sub);
        drop(lease_ab);
        let _reacquired = registry.acquire("/data").unwrap().expect("all children released");
    }
}
