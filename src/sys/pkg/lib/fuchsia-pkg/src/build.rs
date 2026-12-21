// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::errors::BuildError;
use crate::{MetaContents, MetaPackage, MetaPackageError, PackageBuildManifest, PackageManifest};
use anyhow::Result;
use delivery_blob::MAX_BLOB_SIZE;
use fuchsia_merkle::Hash;
use fuchsia_url::RelativePackageUrl;
use std::collections::{BTreeMap, btree_map};
use std::io::{Read as _, Seek, SeekFrom};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{fs, io};
use tempfile::NamedTempFile;
use version_history::AbiRevision;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct BlobEntry {
    pub(crate) source_path: PathBuf,
    pub(crate) hash: Hash,
    pub(crate) size: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SubpackageEntry {
    pub name: RelativePackageUrl,
    pub merkle: Hash,
    pub package_manifest_path: PathBuf,
}

pub(crate) fn build(
    creation_manifest: &PackageBuildManifest,
    meta_far_path: impl Into<PathBuf>,
    published_name: impl AsRef<str>,
    subpackages: Vec<SubpackageEntry>,
    repository: Option<String>,
    abi_revision: AbiRevision,
    precomputed_blobs: &BTreeMap<String, (Hash, u64)>,
) -> Result<PackageManifest, BuildError> {
    build_with_file_system(
        creation_manifest,
        meta_far_path,
        published_name,
        subpackages,
        repository,
        abi_revision,
        precomputed_blobs,
        &ActualFileSystem {},
    )
}

// Used to mock out native filesystem for testing
pub(crate) trait FileSystem<'a>: Sync {
    type File: io::Read;
    fn open(&'a self, path: &str) -> Result<Self::File, io::Error>;
    fn len(&self, path: &str) -> Result<u64, io::Error>;
    fn read(&self, path: &str) -> Result<Vec<u8>, io::Error>;
}

struct ActualFileSystem;

impl FileSystem<'_> for ActualFileSystem {
    type File = std::fs::File;
    fn open(&self, path: &str) -> Result<Self::File, io::Error> {
        fs::File::open(path)
    }
    fn len(&self, path: &str) -> Result<u64, io::Error> {
        Ok(fs::metadata(path)?.len())
    }
    fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
        fs::read(path)
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn build_with_file_system<'a>(
    creation_manifest: &PackageBuildManifest,
    meta_far_path: impl Into<PathBuf>,
    published_name: impl AsRef<str>,
    subpackages: Vec<SubpackageEntry>,
    repository: Option<String>,
    abi_revision: AbiRevision,
    precomputed_blobs: &BTreeMap<String, (Hash, u64)>,
    file_system: &'a impl FileSystem<'a>,
) -> Result<PackageManifest, BuildError> {
    let meta_far_path = meta_far_path.into();
    let published_name = published_name.as_ref();

    if creation_manifest.far_contents().get("meta/package").is_none() {
        return Err(BuildError::MetaPackage(MetaPackageError::MetaPackageMissing));
    };

    let meta_package = MetaPackage::from_name_and_variant_zero(
        published_name.parse().map_err(BuildError::PackageName)?,
    );
    let mut blobs: BTreeMap<String, BlobEntry> = BTreeMap::new();

    let external_content_infos = get_external_content_infos(
        creation_manifest.external_contents(),
        precomputed_blobs,
        file_system,
    )?;

    for (path, info) in external_content_infos.iter() {
        blobs.insert(
            path.to_string(),
            BlobEntry {
                source_path: PathBuf::from(info.source_path),
                size: info.size,
                hash: info.hash,
            },
        );
    }

    let meta_contents = MetaContents::from_map(
        external_content_infos.iter().map(|(path, info)| (path.clone(), info.hash)).collect(),
    )?;

    let mut meta_contents_bytes = Vec::new();
    meta_contents.serialize(&mut meta_contents_bytes)?;

    let mut far_contents: BTreeMap<&str, Vec<u8>> = BTreeMap::new();
    for (resource_path, source_path) in creation_manifest.far_contents() {
        far_contents.insert(
            resource_path,
            file_system.read(source_path).map_err(|e| (e, source_path.into()))?,
        );
    }

    let insert_generated_file =
        |resource_path: &'static str, content, far_contents: &mut BTreeMap<_, _>| match far_contents
            .entry(resource_path)
        {
            btree_map::Entry::Vacant(entry) => {
                entry.insert(content);
                Ok(())
            }
            btree_map::Entry::Occupied(_) => Err(BuildError::ConflictingResource {
                conflicting_resource_path: resource_path.to_string(),
            }),
        };
    insert_generated_file("meta/contents", meta_contents_bytes, &mut far_contents)?;
    let mut meta_entries: BTreeMap<&str, (u64, Box<dyn io::Read>)> = BTreeMap::new();
    for (resource_path, content) in &far_contents {
        meta_entries.insert(resource_path, (content.len() as u64, Box::new(content.as_slice())));
    }

    // Write the meta-far to a temporary file.
    let mut meta_far_file = if let Some(parent) = meta_far_path.parent() {
        NamedTempFile::new_in(parent)?
    } else {
        NamedTempFile::new()?
    };
    fuchsia_archive::write(&meta_far_file, meta_entries)?;

    // Calculate the merkle of the meta-far.
    meta_far_file.seek(SeekFrom::Start(0))?;
    let meta_far_merkle = fuchsia_merkle::root_from_reader(&meta_far_file)?;

    // Calculate the size of the meta-far.
    let meta_far_size = meta_far_file.as_file().metadata()?.len();
    check_blob_size("meta/", &meta_far_path, meta_far_size)?;

    // Replace the existing meta-far with the new file.
    if let Err(err) = meta_far_file.persist(&meta_far_path) {
        return Err(BuildError::IoErrorWithPath { cause: err.error, path: meta_far_path });
    }

    // Add the meta-far as an entry to the package.
    blobs.insert(
        "meta/".to_string(),
        BlobEntry { source_path: meta_far_path, size: meta_far_size, hash: meta_far_merkle },
    );

    let package_manifest =
        PackageManifest::from_parts(meta_package, repository, blobs, subpackages, abi_revision)?;
    Ok(package_manifest)
}

struct ExternalContentInfo<'a> {
    source_path: &'a str,
    size: u64,
    hash: Hash,
}

// Cap parallel Merkle hashing workers so high-core-count hosts (e.g., 64-128+ vCPU
// builders/workstations) avoid excessive thread-spawning overhead and concurrent open
// file descriptors, while keeping enough concurrency to saturate both CPU-bound hashing
// and on-demand blob fetches on virtualized filesystems such as casfs.
const MAX_HASHING_THREADS: usize = 32;

fn check_blob_size(
    resource_path: &str,
    source_path: impl Into<PathBuf>,
    size: u64,
) -> Result<(), BuildError> {
    if size > MAX_BLOB_SIZE {
        return Err(BuildError::BlobTooBig {
            path: resource_path.to_string(),
            source_path: source_path.into(),
            size,
            max_size: MAX_BLOB_SIZE,
        });
    }
    Ok(())
}

fn hash_external_content<'a, 'b>(
    resource_path: &'a str,
    source_path: &'a str,
    file_system: &'b impl FileSystem<'b>,
) -> Result<(String, ExternalContentInfo<'a>), BuildError> {
    let file = file_system.open(source_path).map_err(|e| (e, source_path.into()))?;
    let mut builder = fuchsia_merkle::BufferedMerkleRootBuilder::default();
    let size = io::copy(&mut file.take(MAX_BLOB_SIZE + 1), &mut builder)
        .map_err(|e| (e, source_path.into()))?;
    if size > MAX_BLOB_SIZE {
        let reported_size = file_system.len(source_path).unwrap_or(size).max(size);
        return Err(BuildError::BlobTooBig {
            path: resource_path.to_string(),
            source_path: source_path.into(),
            size: reported_size,
            max_size: MAX_BLOB_SIZE,
        });
    }
    let hash = builder.complete();
    Ok((resource_path.to_string(), ExternalContentInfo { source_path, size, hash }))
}

fn hash_external_contents<'a, 'b>(
    to_hash: &[(&'a str, &'a str)],
    file_system: &'b impl FileSystem<'b>,
) -> Result<Vec<(String, ExternalContentInfo<'a>)>, BuildError> {
    let num_threads = if to_hash.len() <= 1 {
        to_hash.len()
    } else {
        std::thread::available_parallelism()
            .map(std::num::NonZeroUsize::get)
            .unwrap_or(1)
            .min(MAX_HASHING_THREADS)
            .min(to_hash.len())
    };

    if num_threads <= 1 {
        return to_hash
            .iter()
            .map(|&(resource_path, source_path)| {
                hash_external_content(resource_path, source_path, file_system)
            })
            .collect();
    }

    let next_idx = AtomicUsize::new(0);
    let first_err_idx = AtomicUsize::new(usize::MAX);
    let mut indexed_results = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..num_threads)
            .map(|_| {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    loop {
                        let idx = next_idx.fetch_add(1, Ordering::Relaxed);
                        if idx >= first_err_idx.load(Ordering::Relaxed) {
                            break;
                        }
                        let Some(&(resource_path, source_path)) = to_hash.get(idx) else {
                            break;
                        };
                        let res = hash_external_content(resource_path, source_path, file_system);
                        if res.is_err() {
                            first_err_idx.fetch_min(idx, Ordering::Relaxed);
                        }
                        local.push((idx, res));
                    }
                    local
                })
            })
            .collect();

        let mut all = Vec::with_capacity(to_hash.len());
        for handle in handles {
            all.extend(handle.join().unwrap_or_else(|p| std::panic::resume_unwind(p)));
        }
        all
    });

    indexed_results.sort_by_key(|(idx, _)| *idx);
    indexed_results.into_iter().map(|(_, res)| res).collect()
}

fn get_external_content_infos<'a, 'b>(
    external_contents: &'a BTreeMap<String, String>,
    precomputed_blobs: &BTreeMap<String, (Hash, u64)>,
    file_system: &'b impl FileSystem<'b>,
) -> Result<BTreeMap<String, ExternalContentInfo<'a>>, BuildError> {
    let mut results = BTreeMap::new();
    let mut to_hash: Vec<(&'a str, &'a str)> = Vec::new();
    let mut precomputed_err: Option<BuildError> = None;

    for (resource_path, source_path) in external_contents {
        if let Some(&(hash, expected_size)) = precomputed_blobs.get(resource_path) {
            match file_system.len(source_path) {
                Ok(actual_size) => {
                    if let Err(err) = check_blob_size(resource_path, source_path, actual_size) {
                        if to_hash.is_empty() {
                            return Err(err);
                        }

                        // Defer until earlier entries in `to_hash` are processed so errors remain
                        // in strict `external_contents` key order.
                        precomputed_err = Some(err);
                        break;
                    }
                    if actual_size == expected_size {
                        results.insert(
                            resource_path.clone(),
                            ExternalContentInfo { source_path, size: expected_size, hash },
                        );
                        continue;
                    }
                }
                Err(e) => {
                    let err = BuildError::from((e, source_path.into()));
                    if to_hash.is_empty() {
                        return Err(err);
                    }
                    // Defer until earlier entries in `to_hash` are processed so errors remain in
                    // strict `external_contents` key order.
                    precomputed_err = Some(err);
                    break;
                }
            }
        }
        to_hash.push((resource_path.as_str(), source_path.as_str()));
    }

    for (path, info) in hash_external_contents(&to_hash, file_system)? {
        results.insert(path, info);
    }
    if let Some(err) = precomputed_err {
        return Err(err);
    }
    Ok(results)
}

#[cfg(test)]
mod test_build_with_file_system {
    use super::*;
    use crate::MetaPackage;
    use crate::test::*;
    use proptest::prelude::*;
    use rand::SeedableRng as _;
    use std::assert_matches;
    use std::collections::{HashMap, HashSet};
    use std::fs::File;
    use tempfile::TempDir;
    use version_history::AbiRevision;

    const GENERATED_FAR_CONTENTS: [&str; 2] = ["meta/contents", "meta/package"];

    const FAKE_ABI_REVISION: AbiRevision = AbiRevision::from_u64(0xabcdef);

    struct FakeFileSystem {
        content_map: HashMap<String, Vec<u8>>,
    }

    impl FakeFileSystem {
        fn from_creation_manifest_with_random_contents(
            creation_manifest: &PackageBuildManifest,
            rng: &mut impl rand::Rng,
        ) -> FakeFileSystem {
            let mut content_map = HashMap::new();
            for (resource_path, host_path) in
                creation_manifest.far_contents().iter().chain(creation_manifest.external_contents())
            {
                if *resource_path == *"meta/package" {
                    let mut v = vec![];
                    let meta_package =
                        MetaPackage::from_name_and_variant_zero("my-package-name".parse().unwrap());
                    meta_package.serialize(&mut v).unwrap();
                    content_map.insert(host_path.to_string(), v);
                } else {
                    let file_size = rng.random_range(0..6000);
                    content_map.insert(
                        host_path.to_string(),
                        rng.sample_iter(&rand::distr::StandardUniform).take(file_size).collect(),
                    );
                }
            }
            Self { content_map }
        }
    }

    impl<'a> FileSystem<'a> for FakeFileSystem {
        type File = &'a [u8];
        fn open(&'a self, path: &str) -> Result<Self::File, io::Error> {
            Ok(self.content_map.get(path).unwrap().as_slice())
        }
        fn len(&self, path: &str) -> Result<u64, io::Error> {
            Ok(self.content_map.get(path).unwrap().len() as u64)
        }
        fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
            Ok(self.content_map.get(path).unwrap().clone())
        }
    }

    #[test]
    fn test_verify_far_contents_with_fixed_inputs() {
        let outdir = TempDir::new().unwrap();
        let meta_far_path = outdir.path().join("meta.far");

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([("lib/mylib.so".to_string(), "host/mylib.so".to_string())]),
            BTreeMap::from([
                ("meta/my_component.cml".to_string(), "host/my_component.cml".to_string()),
                ("meta/package".to_string(), "host/meta/package".to_string()),
            ]),
        )
        .unwrap();
        let component_manifest_contents = "my_component.cml contents";
        let mut v = vec![];
        let meta_package =
            MetaPackage::from_name_and_variant_zero("my-package-name".parse().unwrap());
        meta_package.serialize(&mut v).unwrap();
        let file_system = FakeFileSystem {
            content_map: HashMap::from([
                ("host/mylib.so".to_string(), "mylib.so contents".as_bytes().to_vec()),
                (
                    "host/my_component.cml".to_string(),
                    component_manifest_contents.as_bytes().to_vec(),
                ),
                ("host/meta/package".to_string(), v.clone()),
            ]),
        };
        build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &BTreeMap::new(),
            &file_system,
        )
        .unwrap();
        let mut reader =
            fuchsia_archive::Utf8Reader::new(File::open(&meta_far_path).unwrap()).unwrap();
        let actual_meta_package_bytes = reader.read_file("meta/package").unwrap();
        let expected_meta_package_bytes = v.as_slice();
        assert_eq!(actual_meta_package_bytes.as_slice(), expected_meta_package_bytes);
        let actual_meta_contents_bytes = reader.read_file("meta/contents").unwrap();
        let expected_meta_contents_bytes =
            b"lib/mylib.so=4a886105646222c10428e5793868b13f536752d4b87e6497cdf9caed37e67410\n";
        assert_eq!(actual_meta_contents_bytes.as_slice(), &expected_meta_contents_bytes[..]);
        let actual_meta_component_bytes = reader.read_file("meta/my_component.cml").unwrap();
        assert_eq!(actual_meta_component_bytes.as_slice(), component_manifest_contents.as_bytes());
    }

    #[test]
    fn test_reject_conflict_with_generated_file() {
        let outdir = TempDir::new().unwrap();
        let meta_far_path = outdir.path().join("meta.far");

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::new(),
            BTreeMap::from([
                ("meta/contents".to_string(), "some-host-path".to_string()),
                ("meta/package".to_string(), "host/meta/package".to_string()),
            ]),
        )
        .unwrap();
        let mut v = vec![];
        let meta_package =
            MetaPackage::from_name_and_variant_zero("my-package-name".parse().unwrap());
        meta_package.serialize(&mut v).unwrap();
        let file_system = FakeFileSystem {
            content_map: HashMap::from([
                ("some-host-path".to_string(), Vec::new()),
                ("host/meta/package".to_string(), v),
            ]),
        };
        let result = build_with_file_system(
            &creation_manifest,
            meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &BTreeMap::new(),
            &file_system,
        );
        assert_matches!(
            result,
            Err(BuildError::ConflictingResource {
                conflicting_resource_path: path
            }) if path == *"meta/contents"
        );
    }

    struct TrackingFileSystem {
        content_map: HashMap<String, Vec<u8>>,
        open_counts: std::sync::Mutex<HashMap<String, usize>>,
        len_counts: std::sync::Mutex<HashMap<String, usize>>,
    }

    impl TrackingFileSystem {
        fn new(content_map: HashMap<String, Vec<u8>>) -> Self {
            Self {
                content_map,
                open_counts: std::sync::Mutex::new(HashMap::new()),
                len_counts: std::sync::Mutex::new(HashMap::new()),
            }
        }

        fn open_count(&self, path: &str) -> usize {
            self.open_counts
                .lock()
                .expect("open_counts mutex poisoned")
                .get(path)
                .copied()
                .unwrap_or(0)
        }

        fn len_count(&self, path: &str) -> usize {
            self.len_counts
                .lock()
                .expect("len_counts mutex poisoned")
                .get(path)
                .copied()
                .unwrap_or(0)
        }
    }

    impl<'a> FileSystem<'a> for TrackingFileSystem {
        type File = &'a [u8];
        fn open(&'a self, path: &str) -> Result<Self::File, io::Error> {
            let mut open_counts = self
                .open_counts
                .lock()
                .map_err(|e| io::Error::other(format!("open_counts mutex poisoned: {e}")))?;
            *open_counts.entry(path.to_string()).or_insert(0) += 1;
            self.content_map
                .get(path)
                .map(|v| v.as_slice())
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
        }
        fn len(&self, path: &str) -> Result<u64, io::Error> {
            let mut len_counts = self
                .len_counts
                .lock()
                .map_err(|e| io::Error::other(format!("len_counts mutex poisoned: {e}")))?;
            *len_counts.entry(path.to_string()).or_insert(0) += 1;
            self.content_map
                .get(path)
                .map(|v| v.len() as u64)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
        }
        fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
            self.content_map
                .get(path)
                .cloned()
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, path))
        }
    }

    fn serialized_meta_package() -> Result<Vec<u8>> {
        let mut bytes = vec![];
        let meta_package = MetaPackage::from_name_and_variant_zero("my-package-name".parse()?);
        meta_package.serialize(&mut bytes)?;
        Ok(bytes)
    }

    fn read_meta_contents(meta_far_path: &std::path::Path) -> Result<MetaContents> {
        let mut reader = fuchsia_archive::Utf8Reader::new(File::open(meta_far_path)?)?;
        let raw = reader.read_file("meta/contents")?;
        Ok(MetaContents::deserialize(raw.as_slice())?)
    }

    #[test]
    fn test_precomputed_blobs_skip_file_open_and_fallback_on_size_mismatch() -> Result<()> {
        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");

        let keep_bytes = b"unchanged blob contents".to_vec();
        let keep_hash = fuchsia_merkle::root_from_slice(&keep_bytes);
        let resized_bytes = b"modified blob contents with new length".to_vec();
        let resized_hash = fuchsia_merkle::root_from_slice(&resized_bytes);
        let fresh_bytes = b"newly added blob contents".to_vec();
        let fresh_hash = fuchsia_merkle::root_from_slice(&fresh_bytes);

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([
                ("data/keep".to_string(), "host/keep".to_string()),
                ("data/resized".to_string(), "host/resized".to_string()),
                ("data/fresh".to_string(), "host/fresh".to_string()),
            ]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;

        let precomputed = BTreeMap::from([
            ("data/keep".to_string(), (keep_hash, keep_bytes.len() as u64)),
            // Stale size forces fallback to open() + re-hash.
            ("data/resized".to_string(), (Hash::from([0xaa; 32]), 5)),
        ]);

        let file_system = TrackingFileSystem::new(HashMap::from([
            ("host/keep".to_string(), keep_bytes.clone()),
            ("host/resized".to_string(), resized_bytes.clone()),
            ("host/fresh".to_string(), fresh_bytes.clone()),
            ("host/meta/package".to_string(), serialized_meta_package()?),
        ]));

        let manifest = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &precomputed,
            &file_system,
        )?;

        // Precomputed unmodified blob must never be opened or read.
        assert_eq!(file_system.open_count("host/keep"), 0);
        assert_eq!(file_system.len_count("host/keep"), 1);
        // Size-mismatched and newly added blobs must be opened and hashed without redundant stat.
        assert_eq!(file_system.open_count("host/resized"), 1);
        assert_eq!(file_system.len_count("host/resized"), 1);
        assert_eq!(file_system.open_count("host/fresh"), 1);
        assert_eq!(file_system.len_count("host/fresh"), 0);

        let by_path: HashMap<&str, (Hash, u64)> =
            manifest.blobs().iter().map(|b| (b.path.as_str(), (b.merkle, b.size))).collect();
        assert_eq!(by_path["data/keep"], (keep_hash, keep_bytes.len() as u64));
        assert_eq!(by_path["data/resized"], (resized_hash, resized_bytes.len() as u64));
        assert_eq!(by_path["data/fresh"], (fresh_hash, fresh_bytes.len() as u64));

        let meta_contents = read_meta_contents(&meta_far_path)?;
        assert_eq!(
            meta_contents,
            MetaContents::from([
                ("data/keep", keep_hash),
                ("data/resized", resized_hash),
                ("data/fresh", fresh_hash),
            ])
        );
        Ok(())
    }

    #[test]
    fn test_all_precomputed_blobs_fast_path() -> Result<()> {
        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");

        let blob_a = b"first precomputed blob".to_vec();
        let hash_a = fuchsia_merkle::root_from_slice(&blob_a);
        let blob_b = b"second precomputed blob with different size".to_vec();
        let hash_b = fuchsia_merkle::root_from_slice(&blob_b);

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([
                ("data/a".to_string(), "host/a".to_string()),
                ("data/b".to_string(), "host/b".to_string()),
            ]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let precomputed = BTreeMap::from([
            ("data/a".to_string(), (hash_a, blob_a.len() as u64)),
            ("data/b".to_string(), (hash_b, blob_b.len() as u64)),
        ]);
        let file_system = TrackingFileSystem::new(HashMap::from([
            ("host/a".to_string(), blob_a.clone()),
            ("host/b".to_string(), blob_b.clone()),
            ("host/meta/package".to_string(), serialized_meta_package()?),
        ]));

        let manifest = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &precomputed,
            &file_system,
        )?;

        assert_eq!(file_system.open_count("host/a"), 0);
        assert_eq!(file_system.open_count("host/b"), 0);
        assert_eq!(file_system.len_count("host/a"), 1);
        assert_eq!(file_system.len_count("host/b"), 1);

        let by_path: HashMap<&str, (Hash, u64)> =
            manifest.blobs().iter().map(|b| (b.path.as_str(), (b.merkle, b.size))).collect();
        assert_eq!(by_path["data/a"], (hash_a, blob_a.len() as u64));
        assert_eq!(by_path["data/b"], (hash_b, blob_b.len() as u64));

        let meta_contents = read_meta_contents(&meta_far_path)?;
        assert_eq!(meta_contents, MetaContents::from([("data/a", hash_a), ("data/b", hash_b)]));
        Ok(())
    }

    #[test]
    fn test_precomputed_blob_missing_file_returns_error() -> Result<()> {
        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([("data/missing".to_string(), "host/missing".to_string())]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let precomputed =
            BTreeMap::from([("data/missing".to_string(), (Hash::from([0x11; 32]), 42))]);
        let file_system = TrackingFileSystem::new(HashMap::from([(
            "host/meta/package".to_string(),
            serialized_meta_package()?,
        )]));

        let result = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &precomputed,
            &file_system,
        );
        assert_matches!(
            result,
            Err(BuildError::IoErrorWithPath { path, .. }) if path == PathBuf::from("host/missing")
        );
        Ok(())
    }

    #[test]
    fn test_precomputed_and_fresh_missing_preserves_key_order() -> Result<()> {
        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([
                ("a/fresh".to_string(), "host/a_fresh".to_string()),
                ("z/precomputed".to_string(), "host/z_precomputed".to_string()),
            ]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let precomputed =
            BTreeMap::from([("z/precomputed".to_string(), (Hash::from([0x22; 32]), 10))]);
        let file_system = TrackingFileSystem::new(HashMap::from([(
            "host/meta/package".to_string(),
            serialized_meta_package()?,
        )]));

        let result = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &precomputed,
            &file_system,
        );
        assert_matches!(
            result,
            Err(BuildError::IoErrorWithPath { path, .. }) if path == PathBuf::from("host/a_fresh")
        );
        Ok(())
    }

    #[test]
    fn test_read_error_preserves_source_path() -> Result<()> {
        struct FailingRead;
        impl io::Read for FailingRead {
            fn read(&mut self, _buf: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "simulated casfs read failure"))
            }
        }

        struct FailingReadFileSystem {
            meta_pkg_bytes: Vec<u8>,
        }

        impl<'a> FileSystem<'a> for FailingReadFileSystem {
            type File = FailingRead;
            fn open(&'a self, _path: &str) -> Result<Self::File, io::Error> {
                Ok(FailingRead)
            }
            fn len(&self, _path: &str) -> Result<u64, io::Error> {
                Ok(0)
            }
            fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
                if path == "host/meta/package" {
                    Ok(self.meta_pkg_bytes.clone())
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, path))
                }
            }
        }

        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");
        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([("data/unreadable".to_string(), "host/unreadable".to_string())]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let file_system = FailingReadFileSystem { meta_pkg_bytes: serialized_meta_package()? };

        let result = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &BTreeMap::new(),
            &file_system,
        );
        assert_matches!(
            result,
            Err(BuildError::IoErrorWithPath { cause, path })
                if path == PathBuf::from("host/unreadable")
                    && cause.kind() == io::ErrorKind::BrokenPipe
        );
        Ok(())
    }

    #[test]
    fn test_parallel_hashing_returns_lowest_index_error() -> Result<()> {
        struct DelayedErrorFileSystem {
            meta_pkg_bytes: Vec<u8>,
            higher_failed: (std::sync::Mutex<bool>, std::sync::Condvar),
            wait_for_higher: bool,
        }

        impl<'a> FileSystem<'a> for DelayedErrorFileSystem {
            type File = &'a [u8];
            fn open(&'a self, path: &str) -> Result<Self::File, io::Error> {
                if path == "host/blob_0" && self.wait_for_higher {
                    let (lock, cvar) = &self.higher_failed;
                    if let Ok(guard) = lock.lock() {
                        let _ = cvar.wait_timeout_while(
                            guard,
                            std::time::Duration::from_millis(200),
                            |failed| !*failed,
                        );
                    }
                } else if path == "host/blob_1" {
                    let (lock, cvar) = &self.higher_failed;
                    if let Ok(mut failed) = lock.lock() {
                        *failed = true;
                        cvar.notify_all();
                    }
                }
                Err(io::Error::new(io::ErrorKind::NotFound, path))
            }
            fn len(&self, path: &str) -> Result<u64, io::Error> {
                Err(io::Error::new(io::ErrorKind::NotFound, path))
            }
            fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
                if path == "host/meta/package" {
                    Ok(self.meta_pkg_bytes.clone())
                } else {
                    Err(io::Error::new(io::ErrorKind::NotFound, path))
                }
            }
        }

        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");
        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([
                ("data/blob_0".to_string(), "host/blob_0".to_string()),
                ("data/blob_1".to_string(), "host/blob_1".to_string()),
                ("data/blob_2".to_string(), "host/blob_2".to_string()),
                ("data/blob_3".to_string(), "host/blob_3".to_string()),
            ]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let wait_for_higher =
            std::thread::available_parallelism().map(std::num::NonZeroUsize::get).unwrap_or(1) >= 2;
        let file_system = DelayedErrorFileSystem {
            meta_pkg_bytes: serialized_meta_package()?,
            higher_failed: (std::sync::Mutex::new(false), std::sync::Condvar::new()),
            wait_for_higher,
        };

        let result = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &BTreeMap::new(),
            &file_system,
        );
        assert_matches!(
            result,
            Err(BuildError::IoErrorWithPath { path, .. }) if path == PathBuf::from("host/blob_0")
        );
        Ok(())
    }

    #[test]
    fn test_parallel_external_content_hashing_many_blobs() -> Result<()> {
        let outdir = TempDir::new()?;
        let meta_far_path = outdir.path().join("meta.far");

        let mut external_contents = BTreeMap::new();
        let mut content_map =
            HashMap::from([("host/meta/package".to_string(), serialized_meta_package()?)]);
        let mut expected = HashMap::new();

        for i in 0..64usize {
            let pkg_path = format!("data/blob_{i:03}");
            let host_path = format!("host/blob_{i:03}");
            let bytes = format!("blob payload number {i} with distinct length {}", "x".repeat(i))
                .into_bytes();
            let hash = fuchsia_merkle::root_from_slice(&bytes);
            expected.insert(pkg_path.clone(), (hash, bytes.len() as u64));
            external_contents.insert(pkg_path, host_path.clone());
            content_map.insert(host_path, bytes);
        }

        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            external_contents,
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )?;
        let file_system = TrackingFileSystem::new(content_map);

        let manifest = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "published-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &BTreeMap::new(),
            &file_system,
        )?;

        for (pkg_path, (expected_hash, expected_size)) in &expected {
            let entry = manifest
                .blobs()
                .iter()
                .find(|b| &b.path == pkg_path)
                .unwrap_or_else(|| panic!("missing blob {pkg_path}"));
            assert_eq!(entry.merkle, *expected_hash);
            assert_eq!(entry.size, *expected_size);
        }
        Ok(())
    }
    proptest! {
        #![proptest_config(ProptestConfig{
            failure_persistence: None,
            ..Default::default()
        })]

        #[test]
        fn test_meta_far_directory_names_are_exactly_generated_files_and_creation_manifest_far_contents(
            creation_manifest in random_creation_manifest(),
            seed: u64)
        {
            let outdir = TempDir::new().unwrap();
            let meta_far_path = outdir.path().join("meta.far");

            let mut private_key_bytes = [0u8; 32];
            let mut prng = rand::rngs::StdRng::seed_from_u64(seed);
            prng.fill(&mut private_key_bytes);
            let file_system = FakeFileSystem::from_creation_manifest_with_random_contents(
                &creation_manifest, &mut prng);
            build_with_file_system(
                &creation_manifest,
                &meta_far_path,
                "published-name",
                vec![],
                None,
                FAKE_ABI_REVISION,
                &BTreeMap::new(),
                &file_system,
            )
                .unwrap();
            let reader =
                fuchsia_archive::Utf8Reader::new(File::open(&meta_far_path).unwrap()).unwrap();
            let expected_far_directory_names = {
                let mut map: HashSet<&str> = HashSet::new();
                for path in GENERATED_FAR_CONTENTS.iter() {
                    map.insert(*path);
                }
                for (path, _) in creation_manifest.far_contents().iter() {
                    map.insert(path);
                }
                map
            };
            let actual_far_directory_names = reader.list().map(|e| e.path()).collect();
            prop_assert_eq!(expected_far_directory_names, actual_far_directory_names);
        }

        #[test]
        fn test_meta_far_contains_creation_manifest_far_contents(
            creation_manifest in random_creation_manifest(),
            seed: u64)
        {
            let outdir = TempDir::new().unwrap();
            let meta_far_path = outdir.path().join("meta.far");

            let mut private_key_bytes = [0u8; 32];
            let mut prng = rand::rngs::StdRng::seed_from_u64(seed);
            prng.fill(&mut private_key_bytes);
            let file_system = FakeFileSystem::from_creation_manifest_with_random_contents(
                &creation_manifest, &mut prng);
            build_with_file_system(
                &creation_manifest,
                &meta_far_path,
                "published-name",
                vec![],
                None,
                FAKE_ABI_REVISION,
                &BTreeMap::new(),
                &file_system,
            )
                .unwrap();
            let mut reader =
                fuchsia_archive::Utf8Reader::new(File::open(&meta_far_path).unwrap()).unwrap();
            for (resource_path, host_path) in creation_manifest.far_contents().iter() {
                let expected_contents = file_system.content_map.get(host_path).unwrap();
                let actual_contents = reader.read_file(resource_path).unwrap();
                prop_assert_eq!(expected_contents, &actual_contents);
            }
        }

        #[test]
        fn test_meta_far_meta_contents_lists_creation_manifest_external_contents(
            creation_manifest in random_creation_manifest(),
            seed: u64)
        {
            let outdir = TempDir::new().unwrap();
            let meta_far_path = outdir.path().join("meta.far");

            let mut private_key_bytes = [0u8; 32];
            let mut prng = rand::rngs::StdRng::seed_from_u64(seed);
            prng.fill(&mut private_key_bytes);
            let file_system = FakeFileSystem::from_creation_manifest_with_random_contents(
                &creation_manifest, &mut prng);
            build_with_file_system(
                &creation_manifest,
                &meta_far_path,
                "published-name",
                vec![],
                None,
                FAKE_ABI_REVISION,
                &BTreeMap::new(),
                &file_system,
            )
                .unwrap();
            let mut reader =
                fuchsia_archive::Utf8Reader::new(File::open(&meta_far_path).unwrap()).unwrap();
            let meta_contents =
                MetaContents::deserialize(
                    reader.read_file("meta/contents").unwrap().as_slice())
                .unwrap();
            let actual_external_contents: HashSet<&str> = meta_contents
                .contents()
                .keys()
                .collect();
            let expected_external_contents: HashSet<&str> =
                HashSet::from_iter(
                    creation_manifest
                        .external_contents()
                        .keys()
                        .map(|s| s.as_str()));
            prop_assert_eq!(expected_external_contents, actual_external_contents);
        }
    }
}

#[cfg(test)]
mod test_build {
    use super::*;
    use crate::MetaPackage;
    use crate::test::*;
    use proptest::prelude::*;
    use rand::SeedableRng as _;
    use std::assert_matches;
    use std::io::Write;
    use tempfile::TempDir;

    const FAKE_ABI_REVISION: AbiRevision = AbiRevision::from_u64(0xabcdef);

    // Creates a temporary directory, then for each host path in the `PackageBuildManifest`'s
    // external contents and far contents maps creates a file in the temporary directory with path
    // "${TEMP_DIR}/${HOST_PATH}" and random size and contents. Returns a new `PackageBuildManifest`
    // with updated host paths and the `TempDir`.
    fn populate_filesystem_from_creation_manifest(
        creation_manifest: PackageBuildManifest,
        rng: &mut impl rand::Rng,
    ) -> (PackageBuildManifest, TempDir) {
        let temp_dir = TempDir::new().unwrap();
        let temp_dir_path = temp_dir.path();
        fn populate_filesystem_and_make_new_map(
            path_prefix: &std::path::Path,
            resource_to_host_path: &BTreeMap<String, String>,
            rng: &mut impl rand::Rng,
        ) -> BTreeMap<String, String> {
            let mut new_map = BTreeMap::new();
            for (resource_path, host_path) in resource_to_host_path {
                let new_host_path = PathBuf::from(path_prefix.join(host_path).to_str().unwrap());
                fs::create_dir_all(new_host_path.parent().unwrap()).unwrap();
                let mut f = fs::File::create(&new_host_path).unwrap();
                if *resource_path == *"meta/package" {
                    let meta_package =
                        MetaPackage::from_name_and_variant_zero("my-package-name".parse().unwrap());
                    meta_package.serialize(f).unwrap();
                } else {
                    let file_size = rng.random_range(0..6000);
                    f.write_all(
                        rng.sample_iter(&rand::distr::StandardUniform)
                            .take(file_size)
                            .collect::<Vec<u8>>()
                            .as_slice(),
                    )
                    .unwrap();
                }
                new_map.insert(
                    resource_path.to_string(),
                    new_host_path.into_os_string().into_string().unwrap(),
                );
            }
            new_map
        }
        let new_far_contents = populate_filesystem_and_make_new_map(
            temp_dir_path,
            creation_manifest.far_contents(),
            rng,
        );
        let new_external_contents = populate_filesystem_and_make_new_map(
            temp_dir_path,
            creation_manifest.external_contents(),
            rng,
        );
        let new_creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            new_external_contents,
            new_far_contents,
        )
        .unwrap();
        (new_creation_manifest, temp_dir)
    }

    proptest! {
        #![proptest_config(ProptestConfig{
            failure_persistence: None,
            ..Default::default()
        })]

        #[test]
        fn test_meta_far_contains_creation_manifest_far_contents(
            creation_manifest in random_creation_manifest(),
            seed: u64)
        {
            let outdir = TempDir::new().unwrap();
            let meta_far_path = outdir.path().join("meta.far");

            let mut prng = rand::rngs::StdRng::seed_from_u64(seed);
            let (creation_manifest, _temp_dir) = populate_filesystem_from_creation_manifest(creation_manifest, &mut prng);
            let mut private_key_bytes = [0u8; 32];
            prng.fill(&mut private_key_bytes);
            build(
                &creation_manifest,
                &meta_far_path,
                "published-name",
                vec![],
                None,
                FAKE_ABI_REVISION,
                &BTreeMap::new(),
            )
                .unwrap();
            let mut reader =
                fuchsia_archive::Utf8Reader::new(fs::File::open(&meta_far_path).unwrap()).unwrap();
            for (resource_path, host_path) in creation_manifest.far_contents().iter() {
                let expected_contents = std::fs::read(host_path).unwrap();
                let actual_contents = reader.read_file(resource_path).unwrap();
                prop_assert_eq!(expected_contents, actual_contents);
            }
        }
    }

    #[test]
    fn test_reject_oversized_blob() {
        assert!(check_blob_size("bin/ok", "host/ok", MAX_BLOB_SIZE).is_ok());

        struct OversizedFileSystem {
            meta_pkg_bytes: Vec<u8>,
        }

        impl<'a> FileSystem<'a> for OversizedFileSystem {
            type File = &'a [u8];
            fn open(&'a self, path: &str) -> Result<Self::File, io::Error> {
                panic!("unexpected open of {path}");
            }
            fn len(&self, _path: &str) -> Result<u64, io::Error> {
                Ok(MAX_BLOB_SIZE + 1)
            }
            fn read(&self, path: &str) -> Result<Vec<u8>, io::Error> {
                if path == "host/meta/package" {
                    Ok(self.meta_pkg_bytes.clone())
                } else {
                    panic!("unexpected read of {path}");
                }
            }
        }

        let mut meta_pkg_bytes = vec![];
        MetaPackage::from_name_and_variant_zero("my-package-name".parse().unwrap())
            .serialize(&mut meta_pkg_bytes)
            .unwrap();
        let fs = OversizedFileSystem { meta_pkg_bytes };
        let creation_manifest = PackageBuildManifest::from_external_and_far_contents(
            BTreeMap::from([("data/huge".to_string(), "host/huge".to_string())]),
            BTreeMap::from([("meta/package".to_string(), "host/meta/package".to_string())]),
        )
        .unwrap();
        let outdir = TempDir::new().unwrap();
        let meta_far_path = outdir.path().join("meta.far");
        let precomputed =
            BTreeMap::from([("data/huge".to_string(), (Hash::from([0u8; 32]), MAX_BLOB_SIZE + 1))]);

        let err = build_with_file_system(
            &creation_manifest,
            &meta_far_path,
            "my-package-name",
            vec![],
            None,
            FAKE_ABI_REVISION,
            &precomputed,
            &fs,
        )
        .unwrap_err();
        assert_matches!(
            err,
            BuildError::BlobTooBig { path, source_path, size, max_size }
                if path == "data/huge"
                    && source_path == PathBuf::from("host/huge")
                    && size == MAX_BLOB_SIZE + 1
                    && max_size == MAX_BLOB_SIZE
        );
    }
}
