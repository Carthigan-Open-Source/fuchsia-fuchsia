// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Load generator for mutable filesystems which runs random operations.

use anyhow::{Context, Result, bail, ensure};
use fidl_fuchsia_io as fio;
use rand::rngs::StdRng;
use rand::seq::IndexedMutRandom as _;
use rand::{Rng, RngExt as _, SeedableRng as _};

const DEFAULT_MAX_FILE_SIZE: usize = 1 << 16;
const DEFAULT_MAX_WRITE_SIZE: usize = fio::MAX_TRANSFER_SIZE as usize;
const DEFAULT_NUM_FILES: usize = 16;
const DEFAULT_SCAN_INTERVAL: usize = 20;

/// Configuration parameters for [`LoadGenerator`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct LoadConfig {
    /// Number of files to maintain in the target directory. Must be at least 1.
    pub num_files: usize,
    /// Maximum size of each file in bytes. Must be at least 1.
    pub max_file_size: usize,
    /// Maximum number of bytes written in a single [`Op::Write`]. Must be at least 1.
    pub max_write_size: usize,
    /// Number of operations performed between full directory and content scans. Set to 0 to
    /// disable periodic scans during [`LoadGenerator::step`].
    pub scan_interval: usize,
}

impl Default for LoadConfig {
    fn default() -> Self {
        Self {
            num_files: DEFAULT_NUM_FILES,
            max_file_size: DEFAULT_MAX_FILE_SIZE,
            max_write_size: DEFAULT_MAX_WRITE_SIZE,
            scan_interval: DEFAULT_SCAN_INTERVAL,
        }
    }
}

/// Operations that can be performed.
#[derive(Clone, Copy, Debug)]
pub enum Op {
    /// Extend the file with fallocate.
    Allocate,
    /// Write to the file.
    Write,
    /// Read and verify a range of the file.
    Read,
    /// Truncate the file.
    Truncate,
    /// Close the connection to this file and reopen it. This effectively forces the handle to
    /// flush.
    Reopen,
    /// Delete this file and make a new random one.
    Replace,
}

/// A trait to allow clients to specify their own sample rates (or disable certain operations).
pub trait OpSampler {
    /// Picks a random Op.
    fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> Op;
}

struct File {
    name: String,
    contents: Vec<u8>,
    oid: Option<u64>,
    proxy: Option<fio::FileProxy>,
}

impl std::fmt::Display for File {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "file '{}' (current len: {}) ", self.name, self.contents.len())?;
        if let Some(oid) = self.oid {
            write!(f, "oid: {}", oid)?;
        }
        Ok(())
    }
}

impl File {
    fn new_random<R: Rng + ?Sized>(rng: &mut R, name: u64, max_file_size: usize) -> Self {
        let size = rng.random_range(1..=max_file_size);
        let mut contents = vec![0; size];
        rng.fill(contents.as_mut_slice());
        Self { name: name.to_string(), contents, oid: None, proxy: None }
    }

    // Create this file on disk in the given directory.
    async fn create(&mut self, dir: &fio::DirectoryProxy) -> Result<()> {
        let file = fuchsia_fs::directory::open_file(
            dir,
            &self.name,
            fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MUST_CREATE,
        )
        .await?;
        fuchsia_fs::file::write(&file, &self.contents).await?;
        let (_, attrs) = file
            .get_attributes(fio::NodeAttributesQuery::ID)
            .await?
            .map_err(zx::Status::err_from_raw)?;
        self.oid = attrs.id;
        self.proxy = Some(file);
        Ok(())
    }

    async fn reopen(&mut self, dir: &fio::DirectoryProxy) -> Result<()> {
        let proxy = self.proxy.take().unwrap();
        proxy
            .close()
            .await
            .context("reopen close fidl error")?
            .map_err(zx::Status::err_from_raw)
            .context("reopen close returned error")?;
        self.proxy = Some(
            fuchsia_fs::directory::open_file(
                dir,
                &self.name,
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .await?,
        );
        Ok(())
    }

    fn proxy(&self) -> &fio::FileProxy {
        self.proxy.as_ref().unwrap()
    }
}

async fn write_at_all(file: &fio::FileProxy, mut data: &[u8], mut offset: u64) -> Result<()> {
    while !data.is_empty() {
        let chunk = &data[..std::cmp::min(fio::MAX_TRANSFER_SIZE as usize, data.len())];
        let written = file
            .write_at(chunk, offset)
            .await
            .context("write fidl error")?
            .map_err(zx::Status::err_from_raw)
            .context("write returned error")?;
        let written = usize::try_from(written).context("written byte count overflow")?;
        ensure!(written > 0 && written <= chunk.len(), "unexpected write_at length {written}");
        data = &data[written..];
        offset = offset.checked_add(written as u64).context("write offset overflow")?;
    }
    Ok(())
}

async fn read_at_exact(file: &fio::FileProxy, len: usize, mut offset: u64) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let remaining = len - out.len();
        let to_read = std::cmp::min(fio::MAX_TRANSFER_SIZE as usize, remaining) as u64;
        let bytes = file
            .read_at(to_read, offset)
            .await
            .context("read fidl error")?
            .map_err(zx::Status::err_from_raw)
            .context("read returned error")?;
        ensure!(!bytes.is_empty(), "unexpected EOF reading at offset {offset}");
        ensure!(
            bytes.len() <= remaining,
            "read_at returned more bytes ({}) than requested ({remaining})",
            bytes.len()
        );
        offset = offset.checked_add(bytes.len() as u64).context("read offset overflow")?;
        out.extend_from_slice(&bytes);
    }
    Ok(out)
}

fn verify_bytes(actual: &[u8], expected: &[u8], file: &File, base_offset: usize) -> Result<()> {
    ensure!(
        actual.len() == expected.len(),
        "{file}: length mismatch at offset {base_offset} (actual {}, expected {})",
        actual.len(),
        expected.len()
    );
    if let Some(idx) = actual.iter().zip(expected.iter()).position(|(a, b)| a != b) {
        bail!(
            "{file}: content mismatch at byte {} (actual {:#04x}, expected {:#04x})",
            base_offset + idx,
            actual[idx],
            expected[idx]
        );
    }
    Ok(())
}

/// Stateful random-operation load generator operating on a single directory.
pub struct LoadGenerator<'a, S> {
    rng: StdRng,
    op_distribution: &'a S,
    root: &'a fio::DirectoryProxy,
    config: LoadConfig,
    files: Vec<File>,
    next_file_id: u64,
    scan_tick: usize,
}

impl<S> std::fmt::Debug for LoadGenerator<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LoadGenerator")
            .field("config", &self.config)
            .field("num_files", &self.files.len())
            .field("next_file_id", &self.next_file_id)
            .field("scan_tick", &self.scan_tick)
            .finish_non_exhaustive()
    }
}

impl<'a, S: OpSampler> LoadGenerator<'a, S> {
    /// Creates a new [`LoadGenerator`] and populates `root` with the initial set of random files.
    pub async fn new(
        seed: u64,
        op_distribution: &'a S,
        root: &'a fio::DirectoryProxy,
        config: LoadConfig,
    ) -> Result<Self> {
        ensure!(config.num_files > 0, "num_files must be at least 1");
        ensure!(config.max_file_size > 0, "max_file_size must be at least 1");
        ensure!(config.max_write_size > 0, "max_write_size must be at least 1");

        let mut rng = StdRng::seed_from_u64(seed);
        let mut files = Vec::with_capacity(config.num_files);
        let mut next_file_id = 0;

        log::debug!("xx: creating initial files");
        for _ in 0..config.num_files {
            let mut file = File::new_random(&mut rng, next_file_id, config.max_file_size);
            next_file_id += 1;
            log::debug!("    creating {}", file);
            file.create(root)
                .await
                .with_context(|| format!("creating file {} during setup", file.name))?;
            files.push(file);
        }

        Ok(Self { rng, op_distribution, root, config, files, next_file_id, scan_tick: 0 })
    }

    /// Scans `root`, verifying that directory entries and all file contents match expected state.
    pub async fn scan(&self) -> Result<()> {
        log::debug!("xx: full scan");
        let mut entries = fuchsia_fs::directory::readdir(self.root)
            .await?
            .into_iter()
            .map(|entry| entry.name)
            .collect::<Vec<_>>();
        entries.sort();
        let mut expected_entries =
            self.files.iter().map(|file| file.name.to_string()).collect::<Vec<_>>();
        expected_entries.sort();
        ensure!(
            entries == expected_entries,
            "directory entries mismatch (actual: {entries:?}, expected: {expected_entries:?})"
        );
        for file in &self.files {
            log::debug!("    scanning {}", file);
            // Make sure we reset seek, since read and write both move the seek pointer.
            let offset = file
                .proxy()
                .seek(fio::SeekOrigin::Start, 0)
                .await
                .context("scan seek fidl error")?
                .map_err(zx::Status::err_from_raw)
                .context("scan seek returned error")?;
            ensure!(offset == 0, "{file}: scan seek to start returned non-zero offset {offset}");
            let data = fuchsia_fs::file::read(file.proxy()).await.context("scan read error")?;
            verify_bytes(&data, &file.contents, file, 0).context("scan content mismatch")?;
        }
        Ok(())
    }

    /// Runs a single sampled operation (and a periodic [`Self::scan`] when `scan_interval` is hit).
    pub async fn step(&mut self) -> Result<()> {
        if self.config.scan_interval > 0 {
            if self.scan_tick >= self.config.scan_interval {
                self.scan().await?;
                self.scan_tick = 0;
            } else {
                self.scan_tick += 1;
            }
        }

        // unwrap: vec is always non-empty because `num_files > 0` is enforced in `new`.
        let file = self.files.choose_mut(&mut self.rng).unwrap();
        match self.op_distribution.sample(&mut self.rng) {
            Op::Allocate => {
                // len has to be bigger than zero so make sure there is at least one byte to
                // request.
                let offset = self.rng.random_range(0..self.config.max_file_size);
                let len = self.rng.random_range(1..=self.config.max_file_size - offset);
                log::debug!(
                    "op: {}, allocate range: {}..{}, len: {}",
                    file,
                    offset,
                    offset + len,
                    len
                );
                file.proxy()
                    .allocate(offset as u64, len as u64, fio::AllocateMode::empty())
                    .await
                    .context("allocate fidl error")?
                    .map_err(zx::Status::err_from_raw)
                    .context("allocate returned error")?;
                if file.contents.len() < offset + len {
                    file.contents.resize(offset + len, 0);
                }
            }
            Op::Write => {
                // Make sure we are always writing at least one byte.
                let offset = self.rng.random_range(0..self.config.max_file_size);
                let max_len =
                    std::cmp::min(self.config.max_write_size, self.config.max_file_size - offset);
                let len = self.rng.random_range(1..=max_len);
                log::debug!(
                    "op: {}, write range: {}..{}, len: {}",
                    file,
                    offset,
                    offset + len,
                    len
                );
                let mut data = vec![0u8; len];
                self.rng.fill(data.as_mut_slice());
                write_at_all(file.proxy(), &data, offset as u64).await?;
                // It's possible we are extending the file with this call, so deal with that
                // here by filling it with zeros and then replacing that with the new content,
                // because any space between the new offset and the old end could be sparse
                // zeros.
                if file.contents.len() < offset + len {
                    file.contents.resize(offset + len, 0);
                }
                file.contents[offset..offset + len].copy_from_slice(&data);
            }
            Op::Read => {
                if file.contents.is_empty() {
                    log::debug!("op: {}, read empty file", file);
                    let data = file
                        .proxy()
                        .read_at(1, 0)
                        .await
                        .context("read fidl error")?
                        .map_err(zx::Status::err_from_raw)
                        .context("read returned error")?;
                    verify_bytes(&data, &[], file, 0).context("read content mismatch")?;
                } else {
                    let offset = self.rng.random_range(0..file.contents.len());
                    let len = self.rng.random_range(1..=file.contents.len() - offset);
                    log::debug!(
                        "op: {}, read range: {}..{}, len: {}",
                        file,
                        offset,
                        offset + len,
                        len
                    );
                    let data = read_at_exact(file.proxy(), len, offset as u64).await?;
                    verify_bytes(&data, &file.contents[offset..offset + len], file, offset)
                        .context("read content mismatch")?;
                }
            }
            Op::Truncate => {
                let offset = self.rng.random_range(0..=self.config.max_file_size);
                log::debug!("op: {}, truncate offset: {}", file, offset);
                file.proxy()
                    .resize(offset as u64)
                    .await
                    .context("truncate fidl error")?
                    .map_err(zx::Status::err_from_raw)
                    .context("truncate returned error")?;
                file.contents.resize(offset, 0);
            }
            Op::Reopen => {
                log::debug!("op: {}, sync and reopen", file);
                file.reopen(self.root).await?;
            }
            Op::Replace => {
                log::debug!("op: {}, replace", file);
                let proxy = file.proxy.take().unwrap();
                proxy
                    .close()
                    .await
                    .context("replace close fidl error")?
                    .map_err(zx::Status::err_from_raw)
                    .context("replace close returned error")?;
                self.root
                    .unlink(&file.name, &fio::UnlinkOptions::default())
                    .await
                    .context("replace unlink fidl error")?
                    .map_err(zx::Status::err_from_raw)
                    .context("replace unlink returned error")?;
                let name = self.next_file_id;
                self.next_file_id += 1;
                *file = File::new_random(&mut self.rng, name, self.config.max_file_size);
                log::debug!("    {} is replacement", file);
                file.create(self.root)
                    .await
                    .with_context(|| format!("creating file {} as a replacement", file.name))?;
            }
        }
        Ok(())
    }

    /// Continuously runs operations on `root`. Does not return unless an error occurs.
    pub async fn run(&mut self) -> Result<()> {
        log::info!("generating load");
        loop {
            self.step().await?;
        }
    }
}

/// Continuously generates load on `root` using [`LoadConfig::default()`]. Does not return.
pub async fn generate_load<S: OpSampler>(
    seed: u64,
    op_distribution: &S,
    root: &fio::DirectoryProxy,
) -> Result<()> {
    generate_load_with_config(seed, op_distribution, root, LoadConfig::default()).await
}

/// Continuously generates load on `root` using the provided `config`. Does not return.
pub async fn generate_load_with_config<S: OpSampler>(
    seed: u64,
    op_distribution: &S,
    root: &fio::DirectoryProxy,
    config: LoadConfig,
) -> Result<()> {
    LoadGenerator::new(seed, op_distribution, root, config).await?.run().await
}

#[cfg(test)]
mod tests {
    use super::*;
    use fs_management::Minfs;
    use fs_management::filesystem::Filesystem;
    use ramdevice_client::RamdiskClient;

    struct TestOpSampler;

    impl OpSampler for TestOpSampler {
        fn sample<R: Rng + ?Sized>(&self, rng: &mut R) -> Op {
            match rng.random_range(0..100) {
                0..35 => Op::Write,
                35..55 => Op::Read,
                55..75 => Op::Truncate,
                75..90 => Op::Reopen,
                90..100 => Op::Replace,
                _ => unreachable!(),
            }
        }
    }

    #[fuchsia::test]
    async fn large_file_random_ops_on_minfs() {
        // 32 MiB ramdisk matching the vim3 factory partition size.
        const BLOCK_SIZE: u64 = 512;
        const BLOCK_COUNT: u64 = (32 * 1024 * 1024) / BLOCK_SIZE;
        let ramdisk = RamdiskClient::create(BLOCK_SIZE, BLOCK_COUNT).await.expect("create ramdisk");
        let mut minfs = Filesystem::from_boxed_config(
            ramdisk.connector().expect("ramdisk connector"),
            Box::new(Minfs::default()),
        );
        minfs.format().await.expect("format minfs");
        let minfs = minfs.serve().await.expect("serve minfs");

        const MAX_FILE_SIZE: usize = 2 * 1024 * 1024;
        let config = LoadConfig {
            num_files: 3,
            max_file_size: MAX_FILE_SIZE,
            max_write_size: MAX_FILE_SIZE,
            scan_interval: 10,
        };
        let mut generator = LoadGenerator::new(42, &TestOpSampler, minfs.root(), config)
            .await
            .expect("create load generator");
        for _ in 0..30 {
            generator.step().await.expect("step failed");
        }
        generator.scan().await.expect("final scan failed");

        minfs.shutdown().await.expect("shutdown minfs");
    }

    #[fuchsia::test]
    async fn invalid_config_rejected() {
        let (root, _server) = fidl::endpoints::create_proxy::<fio::DirectoryMarker>();
        let invalid_configs = [
            LoadConfig { num_files: 0, ..LoadConfig::default() },
            LoadConfig { max_file_size: 0, ..LoadConfig::default() },
            LoadConfig { max_write_size: 0, ..LoadConfig::default() },
        ];
        for config in invalid_configs {
            let _err = LoadGenerator::new(1, &TestOpSampler, &root, config)
                .await
                .expect_err(&format!("expected config {config:?} to be rejected"));
        }
    }
}
