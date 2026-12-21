// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::{BufferSlice, MutableBufferSlice, RemoteBlockClientSync, VmoId};
use anyhow::{Error, ensure};

use linked_hash_map::LinkedHashMap;
use log::error;
use std::io::{SeekFrom, Write};

const VMO_SIZE: u64 = 262_144;
const BLOCK_SIZE: u64 = 8192;
const BLOCK_COUNT: usize = (VMO_SIZE / BLOCK_SIZE) as usize;

struct CacheEntry {
    vmo_offset: u64,
    dirty: bool,
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct Stats {
    read_count: u64,
    write_count: u64,
    cache_hits: u64,
}

/// Wraps RemoteBlockDeviceSync providing a simple LRU cache and trait implementations for
/// std::io::{Read, Seek, Write}. This is unlikely to be performant; the implementation is single
/// threaded. The cache works by dividing up a VMO into BLOCK_COUNT blocks of BLOCK_SIZE bytes, and
/// maintaining mappings from device offsets to offsets in the VMO.
pub struct Cache {
    device: RemoteBlockClientSync,
    vmo: zx::Vmo,
    vmo_id: VmoId,
    map: LinkedHashMap<u64, CacheEntry>,
    free_vmo_offsets: Vec<u64>,
    offset: u64, // For std::io::{Read, Seek, Write}
    stats: Stats,
}

impl Cache {
    /// Returns a new Cache wrapping the given RemoteBlockClientSync.
    pub fn new(device: RemoteBlockClientSync) -> Result<Self, Error> {
        ensure!(
            device.block_size() > 0 && BLOCK_SIZE % device.block_size() as u64 == 0,
            "underlying block size not supported"
        );
        let vmo = zx::Vmo::create(VMO_SIZE)?;
        // SAFETY: The VMO is newly created and only attached once here. We do not map the VMO in
        // this process (we only use vmo.read/write system calls), so no Rust references to the VMO
        // memory are ever held.
        let vmo_id = unsafe { device.attach_vmo(&vmo) }?;
        Ok(Self {
            device,
            vmo,
            vmo_id,
            map: Default::default(),
            free_vmo_offsets: (0..BLOCK_COUNT).rev().map(|i| i as u64 * BLOCK_SIZE).collect(),
            offset: 0,
            stats: Stats::default(),
        })
    }

    fn device_size(&self) -> u64 {
        self.device.block_count() * self.device.block_size() as u64
    }

    fn read_from_device(&mut self, offset: u64, vmo_offset: u64) -> Result<(), Error> {
        self.stats.read_count += 1;
        self.device.read_at(
            MutableBufferSlice::new_with_vmo_id(
                &self.vmo_id,
                vmo_offset,
                std::cmp::min(BLOCK_SIZE, self.device_size() - offset),
            ),
            offset,
        )?;
        Ok(())
    }

    // Allocates a free VMO slot (evicting the LRU block if necessary), runs `init` to populate it,
    // and inserts a cache entry for `offset` on success. On error from `init`, the VMO slot is
    // restored to `self.free_vmo_offsets`.
    fn insert_block<F>(&mut self, offset: u64, dirty: bool, init: F) -> Result<u64, Error>
    where
        F: FnOnce(&mut Self, u64) -> Result<(), Error>,
    {
        let vmo_offset = match self.free_vmo_offsets.pop() {
            Some(vmo_offset) => vmo_offset,
            None => {
                let (&block_offset, entry) = self.map.front().unwrap();
                let (vmo_offset, entry_dirty) = (entry.vmo_offset, entry.dirty);
                if entry_dirty {
                    self.stats.write_count += 1;
                    self.device.write_at(
                        BufferSlice::new_with_vmo_id(
                            &self.vmo_id,
                            vmo_offset,
                            std::cmp::min(BLOCK_SIZE, self.device_size() - block_offset),
                        ),
                        block_offset,
                    )?;
                }
                let _ = self.map.pop_front().unwrap();
                vmo_offset
            }
        };
        if let Err(e) = init(self, vmo_offset) {
            self.free_vmo_offsets.push(vmo_offset);
            return Err(e);
        }
        let prev = self.map.insert(offset, CacheEntry { vmo_offset, dirty });
        debug_assert!(prev.is_none());
        Ok(vmo_offset)
    }

    // Reads the block at the given offset if not already cached. Returns the offset in the VMO.
    fn read_block(&mut self, offset: u64) -> Result<u64, Error> {
        if let Some(entry) = self.map.get_refresh(&offset) {
            let vmo_offset = entry.vmo_offset;
            self.stats.cache_hits += 1;
            return Ok(vmo_offset);
        }
        self.insert_block(offset, false, |this, vmo_offset| {
            this.read_from_device(offset, vmo_offset)
        })
    }

    // Writes `data` at `in_block_offset` within the block at `aligned_offset`.
    fn write_block(
        &mut self,
        aligned_offset: u64,
        in_block_offset: u64,
        data: &[u8],
    ) -> Result<(), Error> {
        if let Some(entry) = self.map.get_refresh(&aligned_offset) {
            self.stats.cache_hits += 1;
            let (vmo_offset, was_dirty) = (entry.vmo_offset, entry.dirty);
            match self.vmo.write(data, vmo_offset + in_block_offset) {
                Ok(()) => {
                    entry.dirty = true;
                    return Ok(());
                }
                Err(e) => {
                    if !was_dirty {
                        let _ = self.map.remove(&aligned_offset);
                        self.free_vmo_offsets.push(vmo_offset);
                    }
                    return Err(e.into());
                }
            }
        }

        let is_full_block = in_block_offset == 0 && data.len() as u64 == BLOCK_SIZE;
        self.insert_block(aligned_offset, true, |this, vmo_offset| {
            if !is_full_block {
                this.read_from_device(aligned_offset, vmo_offset)?;
            }
            this.vmo.write(data, vmo_offset + in_block_offset)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Reads at |offset| into |buf|.
    pub fn read_at(&mut self, mut buf: &mut [u8], mut offset: u64) -> Result<(), Error> {
        ensure!(
            offset <= self.device_size() && buf.len() as u64 <= self.device_size() - offset,
            "read exceeds device size"
        );

        while !buf.is_empty() {
            let in_block_offset = offset % BLOCK_SIZE;
            let aligned_offset = offset - in_block_offset;
            let to_copy = std::cmp::min(BLOCK_SIZE - in_block_offset, buf.len() as u64) as usize;
            let vmo_offset = self.read_block(aligned_offset)?;
            self.vmo.read(&mut buf[..to_copy], vmo_offset + in_block_offset)?;
            offset += to_copy as u64;
            buf = &mut buf[to_copy..];
        }
        Ok(())
    }

    /// Writes from |buf| to |offset|.
    pub fn write_at(&mut self, mut buf: &[u8], mut offset: u64) -> Result<(), Error> {
        ensure!(
            offset <= self.device_size() && buf.len() as u64 <= self.device_size() - offset,
            "write exceeds device size"
        );

        while !buf.is_empty() {
            let in_block_offset = offset % BLOCK_SIZE;
            let aligned_offset = offset - in_block_offset;
            let to_copy = std::cmp::min(BLOCK_SIZE - in_block_offset, buf.len() as u64) as usize;
            self.write_block(aligned_offset, in_block_offset, &buf[..to_copy])?;
            offset += to_copy as u64;
            buf = &buf[to_copy..];
        }
        Ok(())
    }

    /// Returns statistics.
    pub fn stats(&self) -> &Stats {
        &self.stats
    }

    /// Returns a reference to the underlying device
    /// Can be used for additional control, like instructing the device to flush any written data
    pub fn device(&self) -> &RemoteBlockClientSync {
        &self.device
    }

    pub fn flush_device(&self) -> Result<(), Error> {
        Ok(self.device.flush()?)
    }
}

impl Drop for Cache {
    fn drop(&mut self) {
        if let Err(e) = self.flush() {
            error!("Flush failed: {}", e);
        }
        let _ = self.vmo_id.take().into_id(); // Ok to leak because fifo will be closed.
    }
}

fn into_io_error<E: Into<Box<dyn std::error::Error + Send + Sync>>>(error: E) -> std::io::Error {
    std::io::Error::other(error)
}

impl std::io::Read for Cache {
    fn read(&mut self, mut buf: &mut [u8]) -> std::io::Result<usize> {
        if self.offset > self.device_size() {
            return Ok(0);
        }
        let max_len = self.device_size() - self.offset;
        if buf.len() as u64 > max_len {
            buf = &mut buf[0..max_len as usize];
        }
        self.read_at(buf, self.offset).map_err(into_io_error)?;
        self.offset += buf.len() as u64;
        Ok(buf.len())
    }
}

impl Write for Cache {
    fn write(&mut self, mut buf: &[u8]) -> std::io::Result<usize> {
        if self.offset > self.device_size() {
            return Ok(0);
        }
        let max_len = self.device_size() - self.offset;
        if buf.len() as u64 > max_len {
            buf = &buf[0..max_len as usize];
        }
        self.write_at(&buf, self.offset).map_err(into_io_error)?;
        self.offset += buf.len() as u64;
        Ok(buf.len())
    }

    /// This does *not* issue a flush to the underlying block device; this will only send the
    /// writes.
    fn flush(&mut self) -> std::io::Result<()> {
        let max = self.device_size();
        let mut first_error = None;
        for mut entry in self.map.entries() {
            if entry.get().dirty {
                self.stats.write_count += 1;
                match self.device.write_at(
                    BufferSlice::new_with_vmo_id(
                        &self.vmo_id,
                        entry.get().vmo_offset,
                        std::cmp::min(BLOCK_SIZE, max - *entry.key()),
                    ),
                    *entry.key(),
                ) {
                    Ok(()) => entry.get_mut().dirty = false,
                    Err(e) => {
                        if first_error.is_none() {
                            first_error = Some(into_io_error(e));
                        }
                    }
                }
            }
        }
        match first_error {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }
}

impl std::io::Seek for Cache {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.offset = match pos {
            SeekFrom::Start(offset) => Some(offset),
            SeekFrom::End(delta) => self.device_size().checked_add_signed(delta),
            SeekFrom::Current(delta) => self.offset.checked_add_signed(delta),
        }
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::InvalidInput, "bad delta"))?;
        Ok(self.offset)
    }
}

#[cfg(test)]
mod tests {
    use super::{Cache, Stats};
    use crate::RemoteBlockClientSync;
    use block_protocol::{ReadOptions, WriteOptions};
    use block_server::{BlockServer, DeviceInfo, PartitionInfo};
    use fidl_fuchsia_storage_block as block;
    use fuchsia_async as fasync;
    use fuchsia_sync::Mutex;
    use ramdevice_client::RamdiskClient;
    use std::borrow::Cow;
    use std::collections::HashSet;
    use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
    use std::num::NonZero;
    use std::sync::Arc;

    const RAMDISK_BLOCK_SIZE: u64 = 1024;
    const RAMDISK_BLOCK_COUNT: u64 = 1023; // Deliberate for testing max offset.
    const RAMDISK_SIZE: u64 = RAMDISK_BLOCK_SIZE * RAMDISK_BLOCK_COUNT;

    pub async fn make_ramdisk() -> (RamdiskClient, RemoteBlockClientSync) {
        let ramdisk = RamdiskClient::create(RAMDISK_BLOCK_SIZE, RAMDISK_BLOCK_COUNT)
            .await
            .expect("RamdiskClient::create failed");
        let client_end = ramdisk.open().expect("ramdisk.open failed");
        let block_client =
            RemoteBlockClientSync::new(client_end).expect("RemoteBlockClientSync::new failed");
        (ramdisk, block_client)
    }

    #[fuchsia::test]
    async fn test_cache_read_at_and_write_at_with_no_hits() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let mut offset = 5;
        const TEST_COUNT: usize = super::BLOCK_COUNT * 2; // Chosen so there are no cache hits.
        const DATA: &[u8] = b"hello";
        for _ in 0..TEST_COUNT {
            cache.write_at(DATA, offset).expect("cache.write failed");
            // The delta here is deliberately chosen to catch mistakes such as returning data from
            // the wrong block.
            offset += super::BLOCK_SIZE + 1;
        }
        assert_eq!(
            cache.stats(),
            &Stats {
                read_count: TEST_COUNT as u64,
                write_count: super::BLOCK_COUNT as u64,
                cache_hits: 0
            }
        );
        offset = 5;
        for _ in 0..TEST_COUNT {
            let mut buf = [0; 5];
            cache.read_at(&mut buf, offset).expect("cache.read_at failed");
            assert_eq!(&buf, DATA);
            offset += super::BLOCK_SIZE + 1;
        }
        assert_eq!(
            cache.stats(),
            &Stats {
                read_count: 2 * TEST_COUNT as u64,
                write_count: TEST_COUNT as u64,
                cache_hits: 0
            }
        );
    }

    #[fuchsia::test]
    async fn test_cache_read_at_and_write_at_with_hit() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        const OFFSET: u64 = 11;
        const DATA: &[u8] = b"hello";
        cache.write_at(DATA, OFFSET).expect("cache.write failed");
        let mut buf = [0; 5];
        cache.read_at(&mut buf, OFFSET).expect("cache.read_at failed");
        assert_eq!(&buf, DATA);
        assert_eq!(cache.stats(), &Stats { read_count: 1, write_count: 0, cache_hits: 1 });
    }

    #[fuchsia::test]
    async fn test_cache_aligned_read_at_and_write_at() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        const OFFSET: u64 = 11;
        const BLOCKS: usize = 3;
        const DATA_LEN: usize = super::BLOCK_SIZE as usize * BLOCKS + 11;
        let data = [0xe2u8; DATA_LEN];
        // This should require alignment at the start, and at the end with some whole blocks.
        cache.write_at(&data, OFFSET).expect("cache.write failed");
        let mut buf = [0; DATA_LEN + 2]; // Read an extra byte at the start and at the end.
        cache.read_at(&mut buf, OFFSET - 1).expect("cache.read_at failed");
        assert_eq!(buf[0], 0);
        assert_eq!(buf[DATA_LEN + 1], 0);
        assert_eq!(&buf[1..DATA_LEN + 1], &data[0..DATA_LEN]);
        // We should have only read the first and last blocks. The writes to the whole blocks should
        // not have triggered reads.
        assert_eq!(
            cache.stats(),
            &Stats { read_count: 2, write_count: 0, cache_hits: BLOCKS as u64 + 1 }
        );
    }

    #[fuchsia::test]
    async fn test_cache_aligned_read_at_and_write_at_cold() {
        // The same as the previous test, but tear down the cache after the writes.
        let (ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        const OFFSET: u64 = 11;
        const BLOCKS: usize = 3;
        const DATA_LEN: usize = super::BLOCK_SIZE as usize * BLOCKS + 11;
        let data = [0xe2u8; DATA_LEN];
        // This should require alignment at the start, and at the end with some whole blocks.
        cache.write_at(&data, OFFSET).expect("cache.write failed");
        assert_eq!(cache.stats(), &Stats { read_count: 2, write_count: 0, cache_hits: 0 });

        drop(cache);
        let client_end = ramdisk.open().expect("ramdisk.open failed");
        let block_client =
            RemoteBlockClientSync::new(client_end).expect("RemoteBlockClientSync::new failed");
        let mut cache = Cache::new(block_client).expect("Cache::new failed");

        let mut buf = [0; DATA_LEN + 2]; // Read an extra byte at the start and at the end.
        cache.read_at(&mut buf, OFFSET - 1).expect("cache.read_at failed");
        assert_eq!(buf[0], 0);
        assert_eq!(buf[DATA_LEN + 1], 0);
        assert_eq!(&buf[1..DATA_LEN + 1], &data[0..DATA_LEN]);
        // We should have only read the first and last blocks. The writes to the whole blocks should
        // not have triggered reads.
        assert_eq!(
            cache.stats(),
            &Stats { read_count: BLOCKS as u64 + 1, write_count: 0, cache_hits: 0 }
        );
    }

    #[fuchsia::test]
    async fn test_io_read_write_and_seek() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        const OFFSET: u64 = 11;
        const DATA: &[u8] = b"hello";
        assert_eq!(cache.seek(SeekFrom::Start(OFFSET)).expect("seek failed"), OFFSET);
        cache.write_all(DATA).expect("cache.write failed");
        assert_eq!(
            cache.seek(SeekFrom::Current(-(DATA.len() as i64))).expect("seek failed"),
            OFFSET
        );
        let mut buf = [0u8; 5];
        assert_eq!(cache.read(&mut buf).expect("cache.read failed"), DATA.len());
        assert_eq!(&buf, DATA);
    }

    #[fuchsia::test]
    async fn test_io_read_write_and_seek_at_max_offset() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        const DATA: &[u8] = b"hello";
        assert_eq!(cache.seek(SeekFrom::End(-1)).expect("seek failed"), RAMDISK_SIZE - 1);
        assert_eq!(cache.write(DATA).expect("cache.write failed"), 1);
        assert_eq!(cache.seek(SeekFrom::End(-4)).expect("seek failed"), RAMDISK_SIZE - 4);
        let mut buf = [0x56u8; 5];
        assert_eq!(cache.read(&mut buf).expect("cache.read failed"), 4);
        assert_eq!(&buf, &[0, 0, 0, b'h', 0x56]);
    }

    #[fuchsia::test]
    async fn test_read_beyond_max_offset_returns_error() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let mut buf = [0u8; 2];
        cache.read_at(&mut buf, RAMDISK_SIZE).expect_err("read_at succeeded");
        cache.read_at(&mut buf, RAMDISK_SIZE - 1).expect_err("read_at succeeded");
    }

    #[fuchsia::test]
    async fn test_write_beyond_max_offset_returns_error() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let buf = [0u8; 2];
        cache.write_at(&buf, RAMDISK_SIZE).expect_err("write_at succeeded");
        cache.write_at(&buf, RAMDISK_SIZE - 1).expect_err("write_at succeeded");
    }

    #[fuchsia::test]
    async fn test_read_with_overflow_returns_error() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let mut buf = [0u8; 2];
        cache.read_at(&mut buf, u64::MAX - 1).expect_err("read_at succeeded");
    }

    #[fuchsia::test]
    async fn test_write_with_overflow_returns_error() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let buf = [0u8; 2];
        cache.write_at(&buf, u64::MAX - 1).expect_err("write_at succeeded");
    }

    #[fuchsia::test]
    async fn test_read_and_write_at_max_offset_suceeds() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        let buf = [0xd4u8; 2];
        cache.write_at(&buf, RAMDISK_SIZE - buf.len() as u64).expect("write_at failed");
        let mut read_buf = [0xf3u8; 2];
        cache.read_at(&mut read_buf, RAMDISK_SIZE - buf.len() as u64).expect("read_at failed");
        assert_eq!(&buf, &read_buf);
    }

    #[fuchsia::test]
    async fn test_seek_with_bad_delta_returns_error() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");
        cache.seek(SeekFrom::End(-(RAMDISK_SIZE as i64) - 1)).expect_err("seek suceeded");
        cache.seek(SeekFrom::Current(-1)).expect_err("seek succeeded");
        cache.seek(SeekFrom::End(i64::MIN)).expect_err("seek succeeded");
        cache.seek(SeekFrom::Current(i64::MIN)).expect_err("seek succeeded");
    }

    #[fuchsia::test]
    async fn test_ramdisk_with_large_block_size_returns_error() {
        let ramdisk = RamdiskClient::create(super::BLOCK_SIZE * 2, 10)
            .await
            .expect("RamdiskClient::create failed");
        let client_end = ramdisk.open().expect("ramdisk.open failed");
        let block_client =
            RemoteBlockClientSync::new(client_end).expect("RemoteBlockClientSync::new failed");
        Cache::new(block_client).err().expect("Cache::new succeeded");
    }

    struct FaultyBlockDevice {
        block_size: u32,
        block_count: u64,
        data: Mutex<Vec<u8>>,
        fail_reads: Mutex<HashSet<u64>>,
        fail_writes: Mutex<HashSet<u64>>,
    }

    impl FaultyBlockDevice {
        fn new(block_size: u32, block_count: u64) -> Self {
            Self {
                block_size,
                block_count,
                data: Mutex::new(vec![0u8; block_size as usize * block_count as usize]),
                fail_reads: Mutex::new(HashSet::new()),
                fail_writes: Mutex::new(HashSet::new()),
            }
        }

        fn set_fail_read(&self, byte_offset: u64, fail: bool) {
            let mut set = self.fail_reads.lock();
            if fail {
                set.insert(byte_offset);
            } else {
                set.remove(&byte_offset);
            }
        }

        fn set_fail_write(&self, byte_offset: u64, fail: bool) {
            let mut set = self.fail_writes.lock();
            if fail {
                set.insert(byte_offset);
            } else {
                set.remove(&byte_offset);
            }
        }
    }

    impl block_server::async_interface::Interface for FaultyBlockDevice {
        fn get_info(&self) -> Cow<'_, DeviceInfo> {
            Cow::Owned(DeviceInfo::Partition(PartitionInfo {
                device_flags: block::DeviceFlag::empty(),
                max_transfer_blocks: None,
                start_block_offset: None,
                block_count: self.block_count,
                type_guid: [0; 16],
                instance_guid: [0; 16],
                name: "faulty".to_string(),
                ..Default::default()
            }))
        }

        async fn read(
            &self,
            device_block_offset: u64,
            block_count: u32,
            vmo: &Arc<zx::Vmo>,
            vmo_offset: u64,
            _opts: ReadOptions,
            _trace_flow_id: Option<NonZero<u64>>,
        ) -> Result<(), zx::Status> {
            let byte_offset = device_block_offset * self.block_size as u64;
            let len = block_count as usize * self.block_size as usize;
            if self.fail_reads.lock().contains(&byte_offset) {
                return Err(zx::Status::IO);
            }
            let data = self.data.lock();
            let start = byte_offset as usize;
            let end = start + len;
            if end > data.len() {
                return Err(zx::Status::OUT_OF_RANGE);
            }
            vmo.write(&data[start..end], vmo_offset)
        }

        async fn write(
            &self,
            device_block_offset: u64,
            block_count: u32,
            vmo: &Arc<zx::Vmo>,
            vmo_offset: u64,
            _opts: WriteOptions,
            _trace_flow_id: Option<NonZero<u64>>,
        ) -> Result<(), zx::Status> {
            let byte_offset = device_block_offset * self.block_size as u64;
            let len = block_count as usize * self.block_size as usize;
            if self.fail_writes.lock().contains(&byte_offset) {
                return Err(zx::Status::IO);
            }
            let mut data = self.data.lock();
            let start = byte_offset as usize;
            let end = start + len;
            if end > data.len() {
                return Err(zx::Status::OUT_OF_RANGE);
            }
            vmo.read(&mut data[start..end], vmo_offset)
        }

        async fn flush(&self, _trace_flow_id: Option<NonZero<u64>>) -> Result<(), zx::Status> {
            Ok(())
        }

        async fn trim(
            &self,
            _device_block_offset: u64,
            _block_count: u32,
            _trace_flow_id: Option<NonZero<u64>>,
        ) -> Result<(), zx::Status> {
            Ok(())
        }
    }

    fn assert_vmo_slots_valid(cache: &Cache) {
        let mut seen = HashSet::new();
        for entry in cache.map.values() {
            assert_eq!(entry.vmo_offset % super::BLOCK_SIZE, 0);
            assert!(entry.vmo_offset < super::VMO_SIZE);
            assert!(seen.insert(entry.vmo_offset), "duplicate vmo_offset {}", entry.vmo_offset);
        }
        for &vmo_offset in &cache.free_vmo_offsets {
            assert_eq!(vmo_offset % super::BLOCK_SIZE, 0);
            assert!(vmo_offset < super::VMO_SIZE);
            assert!(seen.insert(vmo_offset), "vmo_offset {} both mapped and free", vmo_offset);
        }
        assert_eq!(seen.len(), super::BLOCK_COUNT);
    }

    async fn run_with_faulty_device<F>(
        block_size: u32,
        block_count: u64,
        test_fn: F,
    ) -> Arc<FaultyBlockDevice>
    where
        F: FnOnce(Cache, Arc<FaultyBlockDevice>) + Send + 'static,
    {
        let (client_end, server_end) = fidl::endpoints::create_endpoints::<block::BlockMarker>();
        let device = Arc::new(FaultyBlockDevice::new(block_size, block_count));
        let block_server = BlockServer::new(block_size, device.clone());

        let scope = fasync::Scope::new();
        scope.spawn(async move {
            let stream = server_end.into_stream();
            let _ = block_server.handle_requests(stream).await;
        });

        let device_clone = device.clone();
        fasync::unblock(move || {
            let block_client =
                RemoteBlockClientSync::new(client_end).expect("RemoteBlockClientSync::new failed");
            let cache = Cache::new(block_client).expect("Cache::new failed");
            test_fn(cache, device_clone);
        })
        .await;
        scope.await;
        device
    }

    #[fuchsia::test]
    async fn test_eviction_write_error_preserves_dirty_block_and_vmo_slots() {
        const DEVICE_BLOCKS: u64 = (super::BLOCK_COUNT as u64 + 4) * (super::BLOCK_SIZE / 1024);
        let device = run_with_faulty_device(1024, DEVICE_BLOCKS, |mut cache, device| {
            let block_size = super::BLOCK_SIZE as usize;
            // Fill the cache with BLOCK_COUNT dirty blocks.
            for i in 0..super::BLOCK_COUNT {
                let data = vec![(i as u8) + 1; block_size];
                cache.write_at(&data, i as u64 * super::BLOCK_SIZE).expect("write_at failed");
            }
            assert_vmo_slots_valid(&cache);

            // Fail writeback of the LRU entry (block 0) and trigger eviction.
            device.set_fail_write(0, true);
            let mut buf = vec![0u8; block_size];
            cache
                .read_at(&mut buf, super::BLOCK_COUNT as u64 * super::BLOCK_SIZE)
                .expect_err("eviction read should fail when writeback fails");

            // Block 0 must remain cached and dirty, and VMO slot invariants must hold.
            assert_vmo_slots_valid(&cache);
            assert!(cache.map.get(&0).expect("block 0 evicted on write error").dirty);

            // Clear the error and trigger evictions for several more blocks.
            device.set_fail_write(0, false);
            for i in super::BLOCK_COUNT..(super::BLOCK_COUNT + 4) {
                let data = vec![(i as u8) + 1; block_size];
                cache.write_at(&data, i as u64 * super::BLOCK_SIZE).expect("write_at failed");
                assert_vmo_slots_valid(&cache);
            }

            // Block 0 must have been flushed cleanly on retry rather than dropped.
            assert_eq!(&device.data.lock()[..block_size], &vec![1u8; block_size][..]);

            // All cached and flushed blocks must read back with their exact data (no VMO aliasing).
            cache.flush().expect("flush failed");
            for i in 0..(super::BLOCK_COUNT + 4) {
                cache.read_at(&mut buf, i as u64 * super::BLOCK_SIZE).expect("read_at failed");
                assert_eq!(buf, vec![(i as u8) + 1; block_size], "mismatch at block {i}");
            }
            assert_vmo_slots_valid(&cache);
        })
        .await;

        let block_size = super::BLOCK_SIZE as usize;
        let data = device.data.lock();
        for i in 0..(super::BLOCK_COUNT + 4) {
            let start = i * block_size;
            assert_eq!(
                &data[start..start + block_size],
                &vec![(i as u8) + 1; block_size][..],
                "backing store mismatch at block {i}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_miss_read_error_after_eviction_does_not_alias_vmo_slots() {
        const TOTAL_CACHE_BLOCKS: usize = super::BLOCK_COUNT + 4;
        const DEVICE_BLOCKS: u64 = TOTAL_CACHE_BLOCKS as u64 * (super::BLOCK_SIZE / 1024);
        run_with_faulty_device(1024, DEVICE_BLOCKS, |mut cache, device| {
            let block_size = super::BLOCK_SIZE as usize;
            {
                let mut data = device.data.lock();
                for i in 0..TOTAL_CACHE_BLOCKS {
                    let start = i * block_size;
                    data[start..start + block_size].fill((i as u8) + 1);
                }
            }

            // Fill cache to capacity with clean blocks 0..BLOCK_COUNT.
            let mut buf = vec![0u8; block_size];
            for i in 0..super::BLOCK_COUNT {
                cache
                    .read_at(&mut buf, i as u64 * super::BLOCK_SIZE)
                    .expect("initial read_at failed");
                assert_eq!(buf, vec![(i as u8) + 1; block_size]);
            }
            assert_vmo_slots_valid(&cache);

            // Fail a miss read after evicting clean block 0.
            let failing_offset = super::BLOCK_COUNT as u64 * super::BLOCK_SIZE;
            device.set_fail_read(failing_offset, true);
            cache.read_at(&mut buf, failing_offset).expect_err("read_at should fail");
            assert_vmo_slots_valid(&cache);

            // A partial write that triggers a failing read_block must also keep VMO slots valid.
            cache.write_at(b"abc", failing_offset + 1).expect_err("write_at should fail");
            assert_vmo_slots_valid(&cache);

            // Subsequent successful misses must reuse the freed slot rather than aliasing slot 31.
            let next_block = super::BLOCK_COUNT + 1;
            cache
                .read_at(&mut buf, next_block as u64 * super::BLOCK_SIZE)
                .expect("subsequent read_at failed");
            assert_eq!(buf, vec![(next_block as u8) + 1; block_size]);
            assert_vmo_slots_valid(&cache);

            // Verify every previously cached block still holds its own uncorrupted data.
            for i in 1..super::BLOCK_COUNT {
                cache
                    .read_at(&mut buf, i as u64 * super::BLOCK_SIZE)
                    .expect("verify read_at failed");
                assert_eq!(buf, vec![(i as u8) + 1; block_size], "corrupted block {i}");
            }
            assert_vmo_slots_valid(&cache);
            assert_eq!(cache.stats().cache_hits, (super::BLOCK_COUNT - 1) as u64);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_flush_continues_after_single_block_write_error() {
        const DEVICE_BLOCKS: u64 = 4 * (super::BLOCK_SIZE / 1024);
        run_with_faulty_device(1024, DEVICE_BLOCKS, |mut cache, device| {
            let block_size = super::BLOCK_SIZE as usize;
            for i in 0..3usize {
                let data = vec![(i as u8) + 0x10; block_size];
                cache.write_at(&data, i as u64 * super::BLOCK_SIZE).expect("write_at failed");
            }

            // Fail only block 0 during flush.
            device.set_fail_write(0, true);
            cache.flush().expect_err("flush should fail when block 0 write fails");

            // Blocks 1 and 2 should still have been flushed while block 0 stays dirty.
            {
                let data = device.data.lock();
                assert_eq!(&data[0..block_size], &vec![0u8; block_size][..]);
                assert_eq!(&data[block_size..2 * block_size], &vec![0x11u8; block_size][..]);
                assert_eq!(&data[2 * block_size..3 * block_size], &vec![0x12u8; block_size][..]);
            }
            assert!(cache.map.get(&0).unwrap().dirty);
            assert!(!cache.map.get(&super::BLOCK_SIZE).unwrap().dirty);
            assert!(!cache.map.get(&(2 * super::BLOCK_SIZE)).unwrap().dirty);

            // Clearing the fault lets retry flush succeed for block 0.
            device.set_fail_write(0, false);
            cache.flush().expect("retry flush failed");
            assert_eq!(&device.data.lock()[0..block_size], &vec![0x10u8; block_size][..]);
            assert!(!cache.map.get(&0).unwrap().dirty);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_empty_read_write_at_unaligned_offset_and_eof() {
        let (_ramdisk, block_client) = make_ramdisk().await;
        let mut cache = Cache::new(block_client).expect("Cache::new failed");

        cache.read_at(&mut [], 5).expect("empty read_at failed");
        cache.write_at(&[], 5).expect("empty write_at failed");
        assert_eq!(cache.stats(), &Stats::default());
        assert!(cache.map.is_empty());

        // RAMDISK_SIZE is intentionally not a multiple of BLOCK_SIZE.
        assert_eq!(cache.seek(SeekFrom::End(0)).expect("seek failed"), RAMDISK_SIZE);
        let mut buf = [0u8; 4];
        assert_eq!(cache.read(&mut buf).expect("read at EOF failed"), 0);
        assert_eq!(cache.write(b"data").expect("write at EOF failed"), 0);
        assert_eq!(cache.stats(), &Stats::default());
        assert!(cache.map.is_empty());
        cache.read_at(&mut [], RAMDISK_SIZE + 1).expect_err("empty read beyond EOF succeeded");
        cache.write_at(&[], RAMDISK_SIZE + 1).expect_err("empty write beyond EOF succeeded");
    }

    #[fuchsia::test]
    async fn test_zero_block_size_returns_error() {
        let (client_end, server_end) = fidl::endpoints::create_endpoints::<block::BlockMarker>();
        let device = Arc::new(FaultyBlockDevice::new(0, 10));
        let block_server = BlockServer::new(0, device);

        let scope = fasync::Scope::new();
        scope.spawn(async move {
            let stream = server_end.into_stream();
            let _ = block_server.handle_requests(stream).await;
        });

        fasync::unblock(move || {
            let block_client =
                RemoteBlockClientSync::new(client_end).expect("RemoteBlockClientSync::new failed");
            Cache::new(block_client).err().expect("Cache::new with block_size 0 succeeded");
        })
        .await;
        scope.await;
    }

    #[fuchsia::test]
    async fn test_full_block_overwrite_cache_hit() {
        const DEVICE_BLOCKS: u64 = 2 * (super::BLOCK_SIZE / 1024);
        run_with_faulty_device(1024, DEVICE_BLOCKS, |mut cache, device| {
            let block_size = super::BLOCK_SIZE as usize;
            device.data.lock()[..block_size].fill(0xaa);

            let mut buf = vec![0u8; block_size];
            cache.read_at(&mut buf, 0).expect("read_at failed");
            assert_eq!(buf, vec![0xaa; block_size]);
            assert!(!cache.map.get(&0).unwrap().dirty);

            let overwrite = vec![0x55u8; block_size];
            cache.write_at(&overwrite, 0).expect("full-block overwrite failed");
            assert_eq!(cache.stats(), &Stats { read_count: 1, write_count: 0, cache_hits: 1 });
            assert!(cache.map.get(&0).unwrap().dirty);
            assert_eq!(&device.data.lock()[..block_size], &vec![0xaa; block_size][..]);

            cache.read_at(&mut buf, 0).expect("read back failed");
            assert_eq!(buf, overwrite);
            assert_eq!(cache.stats(), &Stats { read_count: 1, write_count: 0, cache_hits: 2 });

            cache.flush().expect("flush failed");
            assert_eq!(cache.stats(), &Stats { read_count: 1, write_count: 1, cache_hits: 2 });
            assert!(!cache.map.get(&0).unwrap().dirty);
            assert_eq!(&device.data.lock()[..block_size], &overwrite[..]);
            assert_vmo_slots_valid(&cache);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_vmo_write_errors_preserve_cache_invariants() {
        const TOTAL_CACHE_BLOCKS: usize = super::BLOCK_COUNT + 4;
        const DEVICE_BLOCKS: u64 = TOTAL_CACHE_BLOCKS as u64 * (super::BLOCK_SIZE / 1024);
        run_with_faulty_device(1024, DEVICE_BLOCKS, |mut cache, device| {
            let block_size = super::BLOCK_SIZE as usize;
            {
                let mut data = device.data.lock();
                for i in 0..TOTAL_CACHE_BLOCKS {
                    let start = i * block_size;
                    data[start..start + block_size].fill((i as u8) + 1);
                }
            }

            // Fill cache to capacity: block 0 dirty, blocks 1..BLOCK_COUNT clean.
            cache.write_at(&vec![0xee; block_size], 0).expect("write block 0 failed");
            let mut buf = vec![0u8; block_size];
            for i in 1..super::BLOCK_COUNT {
                cache
                    .read_at(&mut buf, i as u64 * super::BLOCK_SIZE)
                    .expect("initial read_at failed");
            }
            assert_vmo_slots_valid(&cache);

            // Swap `cache.vmo` with a read-only duplicate to force `vmo.write` failures.
            let ro_vmo = cache
                .vmo
                .duplicate_handle(zx::Rights::READ | zx::Rights::BASIC)
                .expect("duplicate_handle failed");
            let rw_vmo = std::mem::replace(&mut cache.vmo, ro_vmo);

            // Whole-block miss after evicting dirty block 0: block 0 flushes cleanly, new block is
            // not inserted, and the freed VMO slot is restored.
            let miss_full_offset = super::BLOCK_COUNT as u64 * super::BLOCK_SIZE;
            cache
                .write_at(&vec![0xaa; block_size], miss_full_offset)
                .expect_err("whole-block miss write with read-only VMO succeeded");
            assert!(!cache.map.contains_key(&miss_full_offset));
            assert_eq!(cache.free_vmo_offsets.len(), 1);
            assert_eq!(&device.data.lock()[..block_size], &vec![0xee; block_size][..]);
            assert_vmo_slots_valid(&cache);

            // Partial-block miss: device read succeeds, `vmo.write` fails, slot is restored.
            let miss_partial_offset = (super::BLOCK_COUNT as u64 + 1) * super::BLOCK_SIZE;
            cache
                .write_at(b"xyz", miss_partial_offset + 5)
                .expect_err("partial-block miss write with read-only VMO succeeded");
            assert!(!cache.map.contains_key(&miss_partial_offset));
            assert_eq!(cache.free_vmo_offsets.len(), 1);
            assert_vmo_slots_valid(&cache);

            // Clean cache-hit writes (partial and full) invalidate the clean entry and free its
            // slot.
            cache
                .write_at(b"abc", super::BLOCK_SIZE + 3)
                .expect_err("partial clean hit write with read-only VMO succeeded");
            assert!(!cache.map.contains_key(&super::BLOCK_SIZE));
            assert_eq!(cache.free_vmo_offsets.len(), 2);
            assert_vmo_slots_valid(&cache);

            cache
                .write_at(&vec![0xbb; block_size], 2 * super::BLOCK_SIZE)
                .expect_err("full clean hit write with read-only VMO succeeded");
            assert!(!cache.map.contains_key(&(2 * super::BLOCK_SIZE)));
            assert_eq!(cache.free_vmo_offsets.len(), 3);
            assert_vmo_slots_valid(&cache);

            // Restore writable VMO to make block 3 dirty, then test dirty cache-hit `vmo.write`
            // errors (partial and full): the dirty entry must remain cached and dirty.
            let ro_vmo = std::mem::replace(&mut cache.vmo, rw_vmo);
            let dirty_offset = 3 * super::BLOCK_SIZE;
            let dirty_data = vec![0xddu8; block_size];
            cache.write_at(&dirty_data, dirty_offset).expect("write block 3 failed");
            let rw_vmo = std::mem::replace(&mut cache.vmo, ro_vmo);

            cache
                .write_at(b"fail", dirty_offset + 10)
                .expect_err("partial dirty hit write with read-only VMO succeeded");
            assert!(cache.map.get(&dirty_offset).expect("dirty block 3 dropped").dirty);
            assert_vmo_slots_valid(&cache);

            cache
                .write_at(&vec![0xcc; block_size], dirty_offset)
                .expect_err("full dirty hit write with read-only VMO succeeded");
            assert!(cache.map.get(&dirty_offset).expect("dirty block 3 dropped").dirty);
            assert_vmo_slots_valid(&cache);

            // Restore writable VMO and verify normal writes reuse freed slots without corruption.
            cache.vmo = rw_vmo;
            let new_data = vec![0x77u8; block_size];
            cache.write_at(&new_data, miss_full_offset).expect("retry write_at failed");
            cache.flush().expect("flush failed");
            assert_vmo_slots_valid(&cache);

            cache.read_at(&mut buf, dirty_offset).expect("read block 3 failed");
            assert_eq!(buf, dirty_data);
            cache.read_at(&mut buf, miss_full_offset).expect("read new block failed");
            assert_eq!(buf, new_data);
            for i in 4..super::BLOCK_COUNT {
                cache
                    .read_at(&mut buf, i as u64 * super::BLOCK_SIZE)
                    .expect("verify read_at failed");
                assert_eq!(buf, vec![(i as u8) + 1; block_size], "corrupted block {i}");
            }
        })
        .await;
    }
}
