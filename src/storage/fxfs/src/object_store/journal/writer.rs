// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::checksum::{Checksum, fletcher64};
use crate::log::*;
use crate::metrics;
use crate::object_store::journal::JournalCheckpoint;
use crate::serialized_types::{LATEST_VERSION, Versioned};
use anyhow::{Error, anyhow};
use byteorder::{LittleEndian, WriteBytesExt};
use fuchsia_inspect::{Property as _, UintProperty};
use std::cmp::min;
use storage_device::buffer::MutableBufferRef;
use storage_units::BlockSize;

/// JournalWriter is responsible for writing log records to a journal file.  Each block contains a
/// fletcher64 checksum at the end of the block.  This is used by both the main journal file and the
/// super-block.
pub struct JournalWriter {
    // The block size used for this journal file.
    block_size: BlockSize,

    // The checkpoint of the last write.
    checkpoint: JournalCheckpoint,

    // The last checksum we wrote to the buffer.
    last_checksum: Checksum,

    // The buffered data for the current block.
    buf: Vec<u8>,

    // Current journal offset based on the checkpoint of the last write
    journal_checkpoint_offset: UintProperty,
}

impl JournalWriter {
    pub fn new(block_size: BlockSize, last_checksum: u64) -> Self {
        // We must set the correct version here because the journal is written to when
        // formatting as part of creating the allocator and must be ready to go.
        let checkpoint =
            JournalCheckpoint { version: LATEST_VERSION, ..JournalCheckpoint::default() };
        JournalWriter {
            block_size,
            checkpoint,
            last_checksum,
            buf: Vec::new(),
            journal_checkpoint_offset: metrics::detail()
                .create_uint("journal_checkpoint_offset", 0),
        }
    }

    /// Serializes a new journal record to the journal stream.
    pub fn write_record<T: Versioned + std::fmt::Debug>(
        &mut self,
        record: &T,
    ) -> Result<(), Error> {
        let buf_len = self.buf.len();
        let last_checksum = self.last_checksum;
        // Our `Write` impl cannot fail, but `serialize_into` enforces `Versioned`'s
        // `max_serialized_size` limit; return the error instead of unwrapping and roll back any
        // partial bytes and checksum updates.
        if let Err(err) = record.serialize_into(&mut *self) {
            self.buf.truncate(buf_len);
            self.last_checksum = last_checksum;
            return Err(err);
        }

        // For now, our reader cannot handle records that are bigger than a block.
        let record_len = self.buf.len() - buf_len;
        if record_len <= self.block_size.get() as usize {
            Ok(())
        } else {
            self.buf.truncate(buf_len);
            self.last_checksum = last_checksum;
            Err(anyhow!("Serialized record too big ({record_len} bytes): {record:?}"))
        }
    }

    /// Pads from the current offset in the buffer to the end of the block.
    pub fn pad_to_block(&mut self) -> std::io::Result<()> {
        let bs = self.block_size.get() as usize;
        let align = self.buf.len() % bs;
        if align > 0 {
            let block_start = self.buf.len() - align;
            let end_of_data = block_start + bs - std::mem::size_of::<Checksum>();

            // Align to 8 bytes and update `last_checksum` for the payload so far.
            let aligned = (self.buf.len() + 7) & !7;
            self.buf.resize(aligned, 0);
            self.last_checksum = fletcher64(&self.buf[block_start..aligned], self.last_checksum);

            // Fill the remaining 8-byte words with `self.last_checksum` so that a torn write after
            // a journal reset has at most a 1 in 2^64 chance of matching an earlier torn write at
            // the same block offset.
            let fill = self.last_checksum;
            let word_count = (end_of_data - aligned) / 8;
            self.buf.reserve(end_of_data + std::mem::size_of::<Checksum>() - self.buf.len());
            for _ in 0..word_count {
                self.buf.write_u64::<LittleEndian>(fill)?;
            }

            self.last_checksum = fletcher64(&self.buf[aligned..end_of_data], self.last_checksum);
            self.buf.write_u64::<LittleEndian>(self.last_checksum)?;
        }
        Ok(())
    }

    /// Returns the checkpoint that corresponds to the current location in the journal stream
    /// assuming that it has been flushed.
    pub(super) fn journal_file_checkpoint(&self) -> JournalCheckpoint {
        JournalCheckpoint {
            file_offset: self.checkpoint.file_offset + self.buf.len() as u64,
            checksum: self.last_checksum,
            version: self.checkpoint.version,
        }
    }

    /// Returns the number of bytes that are ready to be flushed.
    pub fn flushable_bytes(&self) -> usize {
        self.block_size.align_down(self.buf.len() as u64) as usize
    }

    /// Fills `buf` with as many outstanding complete blocks from the journal object as possible, so
    /// they can be flushed.  Part blocks can be flushed by calling pad_to_block first.  Returns the
    /// checkpoint of the last flushed bit of data.  The caller must ensure there's data available
    /// to flush by first checking `Self::flushable_bytes`.
    /// If `buf` is smaller than the available blocks, more data will still be available.
    pub fn take_flushable<'a>(&mut self, mut buf: MutableBufferRef<'a>) -> u64 {
        // The buffer should always be completely filled.
        assert!(self.flushable_bytes() >= buf.len());
        let len = buf.len();
        debug_assert!(self.block_size.is_aligned(len as u64));
        buf.copy_from_slice(&self.buf[..len]);
        let offset = self.checkpoint.file_offset;
        self.journal_checkpoint_offset.set(offset);
        self.buf.drain(..len);
        self.checkpoint.file_offset += len as u64;
        self.checkpoint.checksum = self.last_checksum;
        offset
    }

    /// Seeks to the given offset in the journal file -- to be used once replay has finished.
    ///
    /// Note that the Journal expects a 4-byte record version to be the first thing after a
    /// "RESET" event, which is generally the only time we would use seek.
    ///
    /// The offset of |checkpoint| must be block-aligned.  This is because the writer should never
    /// be configured to start overwriting a partially written block -- doing so could leave
    /// previously journaled data in an inconsistent state.  The writer must always start at a fresh
    /// block, and a reset marker should be used to terminate the previous block.
    pub fn seek(&mut self, checkpoint: JournalCheckpoint) {
        assert!(self.buf.is_empty());
        assert!(self.block_size.is_aligned(checkpoint.file_offset));
        self.checkpoint = checkpoint;
        self.last_checksum = self.checkpoint.checksum;
        self.journal_checkpoint_offset.set(self.checkpoint.file_offset);
    }
}

impl std::io::Write for JournalWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut offset = 0;
        let bs = self.block_size.get() as usize;
        while offset < buf.len() {
            let space = bs
                - std::mem::size_of::<Checksum>()
                - (self.buf.len() as u64 % self.block_size) as usize;
            let to_copy = min(space, buf.len() - offset);
            self.buf.extend_from_slice(&buf[offset..offset + to_copy]);
            if to_copy == space {
                let end = self.buf.len();
                let start = end + std::mem::size_of::<Checksum>() - bs;
                self.last_checksum = fletcher64(&self.buf[start..end], self.last_checksum);
                self.buf.write_u64::<LittleEndian>(self.last_checksum)?;
            }
            offset += to_copy;
        }
        Ok(buf.len())
    }

    // This does nothing because it's sync.  Users must call the async flush_buffer function to
    // flush outstanding data.
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Drop for JournalWriter {
    fn drop(&mut self) {
        // If this message is logged it means we forgot to call flush_buffer(), which in turn might
        // mean Journal::sync() was not called.
        if self.buf.len() > 0 {
            warn!("journal data dropped!");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::JournalWriter;
    use crate::checksum::{Checksum, fletcher64};
    use crate::object_handle::{ObjectHandle, ReadObjectHandle, WriteObjectHandle};
    use crate::object_store::journal::{BLOCK_SIZE, JournalCheckpoint, RESET_XOR};
    use crate::serialized_types::*;
    use crate::testing::fake_object::{FakeObject, FakeObjectHandle};
    use byteorder::{ByteOrder, LittleEndian};
    use std::sync::Arc;
    use storage_units::BlockSize;

    const TEST_BLOCK_SIZE: BlockSize = BlockSize::SIZE_512B;

    #[fuchsia::test]
    async fn test_write_single_record_and_pad() {
        let object = Arc::new(FakeObject::new());
        let mut writer = JournalWriter::new(TEST_BLOCK_SIZE, 0);
        writer.write_record(&4u32).unwrap();
        writer.pad_to_block().expect("pad_to_block failed");
        let handle = FakeObjectHandle::new(object.clone());
        let mut buf = handle.allocate_buffer(writer.flushable_bytes()).await;
        let offset = writer.take_flushable(buf.as_mut());
        handle.write_or_append(Some(offset), buf.as_ref()).await.expect("overwrite failed");

        let handle = FakeObjectHandle::new(object.clone());
        let mut buf = handle.allocate_buffer(object.get_size() as usize).await;
        assert_eq!(buf.len(), TEST_BLOCK_SIZE.get() as usize);
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        let mut reader = buf.as_ptr_slice();
        let value: u32 =
            u32::deserialize_from(&mut reader, LATEST_VERSION).expect("deserialize_from failed");
        assert_eq!(value, 4u32);
        let data = buf.to_vec();
        let (payload, checksum_slice) = data.split_at(buf.len() - std::mem::size_of::<Checksum>());
        let checksum = LittleEndian::read_u64(checksum_slice);
        assert_eq!(checksum, fletcher64(payload, 0));
        assert_eq!(
            writer.journal_file_checkpoint(),
            JournalCheckpoint {
                file_offset: TEST_BLOCK_SIZE.get(),
                checksum,
                version: LATEST_VERSION,
            }
        );
    }

    #[fuchsia::test]
    async fn test_journal_file_checkpoint() {
        let object = Arc::new(FakeObject::new());
        let mut writer = JournalWriter::new(TEST_BLOCK_SIZE, 0);
        writer.write_record(&4u32).unwrap();
        let checkpoint = writer.journal_file_checkpoint();
        assert_eq!(checkpoint.checksum, 0);
        writer.write_record(&17u64).unwrap();
        writer.pad_to_block().expect("pad_to_block failed");
        let handle = FakeObjectHandle::new(object.clone());
        let mut buf = handle.allocate_buffer(writer.flushable_bytes()).await;
        let offset = writer.take_flushable(buf.as_mut());
        handle.write_or_append(Some(offset), buf.as_ref()).await.expect("overwrite failed");

        let handle = FakeObjectHandle::new(object.clone());
        let mut buf = handle.allocate_buffer(object.get_size() as usize).await;
        assert_eq!(buf.len(), TEST_BLOCK_SIZE.get() as usize);
        handle.read_aligned(0, buf.as_mut()).await.expect("read failed");
        let mut reader = buf.subslice(checkpoint.file_offset as usize..).as_ptr_slice();
        let value: u64 =
            u64::deserialize_from(&mut reader, LATEST_VERSION).expect("deserialize_from failed");
        assert_eq!(value, 17);
    }

    #[fuchsia::test]
    async fn test_pad_to_block_prevents_torn_block_splicing() {
        let bs = BLOCK_SIZE.get() as usize;
        let sector_size = 512usize;
        let block_offset = BLOCK_SIZE.get();
        let prev_checksum = 0x1234_5678_9abc_def0;
        let handle = FakeObjectHandle::new(Arc::new(FakeObject::new()));

        // Session 1 writes a padded journal block at `block_offset`.
        let mut writer1 = JournalWriter::new(BLOCK_SIZE, 0);
        writer1.seek(JournalCheckpoint {
            file_offset: block_offset,
            checksum: prev_checksum,
            version: LATEST_VERSION,
        });
        writer1.write_record(&0xdead_beef_cafe_babe_u64).unwrap();
        writer1.write_record(&0u8).unwrap();
        writer1.pad_to_block().expect("pad_to_block failed");
        let mut buf1 = handle.allocate_buffer(writer1.flushable_bytes()).await;
        writer1.take_flushable(buf1.as_mut());
        let block1 = buf1.to_vec();

        // Simulate power cut 1: leading payload sector (0) and trailing checksum sector (7) land
        // on disk, while middle padding sectors (1..7) hold stale non-zero data.
        let mut disk_block = vec![0xffu8; bs];
        disk_block[..sector_size].copy_from_slice(&block1[..sector_size]);
        disk_block[bs - sector_size..].copy_from_slice(&block1[bs - sector_size..]);

        // Recovery after power cut 1 sees a checksum mismatch at `block_offset`.
        let stored_checksum =
            LittleEndian::read_u64(&disk_block[bs - std::mem::size_of::<Checksum>()..]);
        assert_ne!(
            stored_checksum,
            fletcher64(&disk_block[..bs - std::mem::size_of::<Checksum>()], prev_checksum)
        );

        // Session 2 mounts, resets the journal at `block_offset`, writes a new padded block, and
        // suffers power cut 2 where only its middle padding sectors (1..7) land on disk.
        let mut writer2 = JournalWriter::new(BLOCK_SIZE, 0);
        writer2.seek(JournalCheckpoint {
            file_offset: block_offset,
            checksum: prev_checksum ^ RESET_XOR,
            version: LATEST_VERSION,
        });
        LATEST_VERSION.serialize_into(&mut writer2).unwrap();
        writer2.write_record(&0x1111_2222_3333_4444_u64).unwrap();
        writer2.write_record(&0u8).unwrap();
        writer2.pad_to_block().expect("pad_to_block failed");
        let mut buf2 = handle.allocate_buffer(writer2.flushable_bytes()).await;
        writer2.take_flushable(buf2.as_mut());
        let block2 = buf2.to_vec();

        disk_block[sector_size..bs - sector_size]
            .copy_from_slice(&block2[sector_size..bs - sector_size]);

        // The spliced disk block must not validate against either Session 1's pre-reset checksum
        // or Session 2's post-reset checksum.
        let spliced_checksum =
            LittleEndian::read_u64(&disk_block[bs - std::mem::size_of::<Checksum>()..]);
        assert_ne!(
            spliced_checksum,
            fletcher64(&disk_block[..bs - std::mem::size_of::<Checksum>()], prev_checksum)
        );
        assert_ne!(
            spliced_checksum,
            fletcher64(
                &disk_block[..bs - std::mem::size_of::<Checksum>()],
                prev_checksum ^ RESET_XOR
            )
        );

        // Two `Reset` blocks with different payloads at the same offset must also not splice to
        // form a valid post-reset block.
        let mut writer3 = JournalWriter::new(BLOCK_SIZE, 0);
        writer3.seek(JournalCheckpoint {
            file_offset: block_offset,
            checksum: prev_checksum ^ RESET_XOR,
            version: LATEST_VERSION,
        });
        LATEST_VERSION.serialize_into(&mut writer3).unwrap();
        writer3.write_record(&0x5555_6666_7777_8888_u64).unwrap();
        writer3.write_record(&0u8).unwrap();
        writer3.pad_to_block().expect("pad_to_block failed");
        let mut buf3 = handle.allocate_buffer(writer3.flushable_bytes()).await;
        writer3.take_flushable(buf3.as_mut());
        let block3 = buf3.to_vec();

        let mut reset_disk_block = vec![0xffu8; bs];
        reset_disk_block[..sector_size].copy_from_slice(&block2[..sector_size]);
        reset_disk_block[bs - sector_size..].copy_from_slice(&block2[bs - sector_size..]);
        reset_disk_block[sector_size..bs - sector_size]
            .copy_from_slice(&block3[sector_size..bs - sector_size]);

        let reset_spliced_checksum =
            LittleEndian::read_u64(&reset_disk_block[bs - std::mem::size_of::<Checksum>()..]);
        assert_ne!(
            reset_spliced_checksum,
            fletcher64(
                &reset_disk_block[..bs - std::mem::size_of::<Checksum>()],
                prev_checksum ^ RESET_XOR
            )
        );
    }

    #[fuchsia::test]
    async fn test_write_record_error_rolls_back_state() {
        #[derive(Debug, serde::Serialize, serde::Deserialize)]
        struct BigRecord(Vec<u32>);
        impl Versioned for BigRecord {}

        let mut writer = JournalWriter::new(TEST_BLOCK_SIZE, 0x1234);
        writer.write_record(&42u32).unwrap();
        let checkpoint_before = writer.journal_file_checkpoint();

        // Exceeds DEFAULT_MAX_SERIALIZED_RECORD_SIZE (and spans multiple 512B blocks).
        let over_limit = BigRecord(vec![0xdead_beef; DEFAULT_MAX_SERIALIZED_RECORD_SIZE as usize]);
        writer.write_record(&over_limit).expect_err("expected size limit error");
        assert_eq!(writer.journal_file_checkpoint(), checkpoint_before);

        // Fits in DEFAULT_MAX_SERIALIZED_RECORD_SIZE, but exceeds TEST_BLOCK_SIZE (512B).
        let over_block = BigRecord(vec![0xcafe_babe; 200]);
        writer.write_record(&over_block).expect_err("expected record-too-big error");
        assert_eq!(writer.journal_file_checkpoint(), checkpoint_before);

        // Writer remains usable with an intact running checksum.
        writer.write_record(&99u32).unwrap();
        writer.pad_to_block().unwrap();
        let object = Arc::new(FakeObject::new());
        let handle = FakeObjectHandle::new(object);
        let mut buf = handle.allocate_buffer(writer.flushable_bytes()).await;
        writer.take_flushable(buf.as_mut());
        let block = buf.to_vec();
        let bs = TEST_BLOCK_SIZE.get() as usize;
        let stored = LittleEndian::read_u64(&block[bs - std::mem::size_of::<Checksum>()..]);
        assert_eq!(stored, fletcher64(&block[..bs - std::mem::size_of::<Checksum>()], 0x1234));
    }
}
