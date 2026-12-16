// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::{Chunk, SparseDataType, SparseError, SparseHeader, deserialize_from};

use byteorder::{ByteOrder as _, LE};
use std::io::{Read, Seek, SeekFrom};

/// SparseReader is an implementation of std::io::Read which transparently unpacks the underlying
/// sparse image as it is read.
/// If random access reads are not required, it is more performant to use `unsparse` to completely
/// unpack a sparse image.
pub struct SparseReader<R> {
    reader: R,
    // Offset into the logical (unsparsed) image.
    offset: u64,
    // Size of the logical (unsparsed) image.
    size: u64,
    // The second field is the offset into `reader` at which the payload of the chunk appears, for
    // Raw chunks.
    chunks: Vec<(Chunk, Option<u64>)>,
    // The block size of each chunk.
    block_size: u32,
}

/// Helper utility class that rewinds a seekable reader on drop.
///
/// This is useful if, for example, a factory function reads a file that may or may not
/// have a particular header and corresponding file structure. It is convenient for
/// fallback code paths if the factory rewinds the file to the start.
struct Rewinder<'a, R: Read + Seek> {
    pub reader: &'a mut R,
}

impl<'a, R: Read + Seek> Drop for Rewinder<'a, R> {
    fn drop(&mut self) {
        if let Err(e) = self.reader.seek(SeekFrom::Start(0)) {
            log::error!("File seek error: {e}");
        }
    }
}

impl<R: Read + Seek> SparseReader<R> {
    /// Attempts to create a SparseReader from the given image.  Returns failure if the image is
    /// malformed.
    pub fn new(mut reader: R) -> std::result::Result<Self, SparseError> {
        let rewinder = Rewinder { reader: &mut reader };
        let header: SparseHeader = deserialize_from(rewinder.reader)
            .map_err(|e| SparseError::Deserialize { ty: SparseDataType::Header, source: e })?;
        if !header.valid() {
            return Err(SparseError::InvalidHeader);
        }

        let mut chunks = vec![];
        let mut offset = 0u64;
        for _ in 0..header.total_chunks {
            let chunk = Chunk::read_metadata(rewinder.reader, offset, header.blk_sz)?;
            let output_size = chunk.output_size();
            let data_offset = if chunk.chunk_type() == crate::format::CHUNK_TYPE_RAW {
                let data_offset = rewinder.reader.stream_position()?;
                data_offset.checked_add(output_size).ok_or(SparseError::OffsetOverflow)?;
                // Skip past the data payload
                let skip_len = i64::try_from(output_size)
                    .map_err(|_| SparseError::InvalidChunkSize(output_size))?;
                rewinder.reader.seek(SeekFrom::Current(skip_len))?;
                Some(data_offset)
            } else {
                None
            };
            offset = offset.checked_add(output_size).ok_or(SparseError::OffsetOverflow)?;
            chunks.push((chunk, data_offset));
        }

        drop(rewinder);
        Ok(Self { reader, offset: 0, size: offset, chunks, block_size: header.blk_sz })
    }

    /// Returns the index of the current chunk in `self.chunks`.
    fn current_chunk(&self) -> Option<usize> {
        let mut off = 0u64;
        for (i, (chunk, _)) in self.chunks.iter().enumerate() {
            let size = chunk.output_size();
            let end = off.checked_add(size)?;
            if self.offset >= off && self.offset < end {
                return Some(i);
            }
            off = end;
        }
        None
    }

    pub fn is_sparse_file(reader: &mut R) -> std::result::Result<bool, SparseError> {
        let header: SparseHeader = deserialize_from(reader)
            .map_err(|e| SparseError::Deserialize { ty: SparseDataType::Header, source: e })?;
        let res = header.valid();
        reader.seek(SeekFrom::Start(0)).map_err(|e| SparseError::Io(e))?;
        Ok(res)
    }

    pub fn chunks(&self) -> &Vec<(Chunk, Option<u64>)> {
        &self.chunks
    }

    pub fn unsparsed_size(&self) -> u64 {
        self.size
    }

    pub fn block_size(&self) -> u32 {
        self.block_size
    }

    /// Destroy the sparse reader and return all its fields.
    pub fn destruct(self) -> (R, u64, u64, Vec<(Chunk, Option<u64>)>, u32) {
        let Self { reader, offset, size, chunks, block_size } = self;
        (reader, offset, size, chunks, block_size)
    }
}

// It's assumed that `reader` already points at the right offset to read from the chunk, and `buf`
// won't read past the end of the chunk.
// `output_offset` is the logical position in the output stream.
fn read_from_chunk<R: Read + Seek>(
    reader: &mut R,
    chunk: &Chunk,
    output_offset: u64,
    buf: &mut [u8],
) -> std::io::Result<usize> {
    match chunk {
        Chunk::Raw { .. } => reader.read(buf),
        Chunk::Fill { value, .. } => {
            let mut value_bytes = value.to_le_bytes();
            value_bytes.rotate_left(output_offset as usize % std::mem::size_of::<u32>());
            let value_rotated = LE::read_u32(&value_bytes);
            // Safety: `std::slice::align_to_mut` requires that everything in the dst slice is a
            // valid type, which is true when going from [u8; 4] to [u32; 1].
            let (prefix, wholes, suffix) = unsafe { buf.align_to_mut::<u32>() };
            prefix.copy_from_slice(&value_bytes[value_bytes.len() - prefix.len()..]);
            wholes.fill(value_rotated);
            suffix.copy_from_slice(&value_bytes[..suffix.len()]);
            Ok(buf.len())
        }
        Chunk::DontCare { .. } => {
            buf.fill(0);
            Ok(buf.len())
        }
        _ => unreachable!(),
    }
}

impl<R: Read + Seek> Read for SparseReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut bytes_read = 0;
        while bytes_read < buf.len() {
            let current_chunk_idx = match self.current_chunk() {
                Some(i) => i,
                None => return Ok(bytes_read),
            };
            let (current_chunk, chunk_start_offset) = &self.chunks[current_chunk_idx];
            let offset_in_chunk = self.offset - current_chunk.output_offset().unwrap();
            let remaining_in_chunk = current_chunk.output_size() - offset_in_chunk;
            debug_assert!(offset_in_chunk < current_chunk.output_size());
            let to_read =
                std::cmp::min((buf.len() - bytes_read) as u64, remaining_in_chunk) as usize;
            if let Some(offset) = chunk_start_offset {
                let seek_offset = offset
                    .checked_add(offset_in_chunk)
                    .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
                self.reader.seek(SeekFrom::Start(seek_offset))?;
            }
            let bytes_read_from_chunk = read_from_chunk(
                &mut self.reader,
                current_chunk,
                self.offset,
                &mut buf[bytes_read..bytes_read + to_read],
            )?;
            bytes_read += bytes_read_from_chunk;
            self.offset += bytes_read_from_chunk as u64;
        }
        Ok(bytes_read)
    }
}

impl<R: Read + Seek> Seek for SparseReader<R> {
    fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
        self.offset = match pos {
            SeekFrom::Start(pos) => pos,
            SeekFrom::Current(delta) => self
                .offset
                .checked_add_signed(delta)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?,
            SeekFrom::End(delta) => self
                .size
                .checked_add_signed(delta)
                .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::InvalidInput))?,
        };
        Ok(self.offset)
    }
}

#[cfg(test)]
mod test {
    use crate::SparseError;
    use crate::builder::{DataSource, SparseImageBuilder};
    use crate::format::{
        CHUNK_HEADER_SIZE, CHUNK_TYPE_DONT_CARE, CHUNK_TYPE_RAW, ChunkHeader, SparseHeader,
    };
    use crate::reader::SparseReader;
    use rand::Rng as _;
    use rand::rngs::SmallRng;
    use std::io::{self, Cursor, Error, ErrorKind, Read, Seek, SeekFrom, Write as _};
    use tempfile::{NamedTempFile, TempDir};

    #[test]
    fn empty_reader() {
        let tmpdir = TempDir::new().unwrap();

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new().build(&mut sparse_file).expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();

        let mut reader =
            SparseReader::new(Box::new(sparse_file)).expect("Failed to create SparseReader");

        let mut unsparsed_bytes = vec![];
        reader.read_to_end(&mut unsparsed_bytes).expect("Failed to read unsparsed image");
        assert_eq!(unsparsed_bytes.len(), 0);
    }

    #[test]
    fn is_sparse_file() {
        let tmpdir = TempDir::new().unwrap();

        let data = {
            let mut data = Box::new([0u8; 8192]);
            let mut i: u8 = 0;
            for d in data.as_mut() {
                *d = i;
                i = i.wrapping_add(1);
            }
            data
        };

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new()
            .add_source(DataSource::Buffer(data))
            .build(&mut sparse_file)
            .expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();

        assert!(SparseReader::is_sparse_file(&mut sparse_file).expect("Should be a sparse file"));

        let mut garbage_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        let garbage_data = vec![1; 4096];
        garbage_file.write_all(&garbage_data).expect("Writing garbage file");
        garbage_file.seek(SeekFrom::Start(0)).unwrap();

        assert!(!SparseReader::is_sparse_file(&mut garbage_file).unwrap());
    }

    #[test]
    fn seek() {
        let tmpdir = TempDir::new().unwrap();

        let data = {
            let mut data = Box::new([0u8; 8192]);
            let mut i: u8 = 0;
            for d in data.as_mut() {
                *d = i;
                i = i.wrapping_add(1);
            }
            data
        };

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new()
            .add_source(DataSource::Buffer(data))
            .build(&mut sparse_file)
            .expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();
        let mut reader =
            SparseReader::new(Box::new(sparse_file)).expect("Failed to create SparseReader");

        let mut buf = [0u8; 1];
        assert_eq!(0, reader.seek(SeekFrom::Start(0)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 0u8);

        assert_eq!(100, reader.seek(SeekFrom::Start(100)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 100u8);

        assert_eq!(99, reader.seek(SeekFrom::Current(-2)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 99u8);

        assert_eq!(100, reader.seek(SeekFrom::Current(0)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 100u8);

        assert_eq!(102, reader.seek(SeekFrom::Current(1)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 102u8);

        assert_eq!(8191, reader.seek(SeekFrom::End(-1)).unwrap());
        assert_eq!(1, reader.read(&mut buf).unwrap());
        assert_eq!(buf[0], 255u8);

        assert_eq!(8192, reader.seek(SeekFrom::End(0)).unwrap());
        assert_eq!(0, reader.read(&mut buf).unwrap());

        assert_eq!(8193, reader.seek(SeekFrom::End(1)).unwrap());
        assert_eq!(0, reader.read(&mut buf).unwrap());
    }

    #[test]
    fn read_past_eof() {
        let tmpdir = TempDir::new().unwrap();

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new()
            .add_source(DataSource::Buffer(Box::new([0xffu8; 8192])))
            .build(&mut sparse_file)
            .expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();

        let mut reader =
            SparseReader::new(Box::new(sparse_file)).expect("Failed to create SparseReader");

        let mut buf = [0u8; 2];

        reader.seek(SeekFrom::Start(8191)).expect("Seek failed");
        assert_eq!(reader.read(&mut buf).expect("Failed to read"), 1);

        reader.seek(SeekFrom::Start(8192)).expect("Seek failed");
        assert_eq!(reader.read(&mut buf).expect("Failed to read"), 0);
    }

    #[test]
    fn full_read() {
        let tmpdir = TempDir::new().unwrap();

        // Generate a large temporary file
        let (mut file, _temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut data = Vec::<u8>::new();
        data.resize(100 * 4096, 0);
        rng.fill_bytes(&mut data);
        file.write_all(&data).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let content_size = data.len();

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new()
            .add_source(DataSource::Buffer(Box::new([0xffu8; 8192])))
            .add_source(DataSource::Reader { reader: Box::new(file), size: content_size as u64 })
            .add_source(DataSource::Skip(16384))
            .add_source(DataSource::Fill(0xaaaa_aaaau32, 1024))
            .add_source(DataSource::Skip(4096))
            .build(&mut sparse_file)
            .expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();

        let mut reader =
            SparseReader::new(Box::new(sparse_file)).expect("Failed to create SparseReader");

        let mut unsparsed_bytes = vec![];
        reader.read_to_end(&mut unsparsed_bytes).expect("Failed to read unsparsed image");
        assert_eq!(unsparsed_bytes.len(), 8192 + content_size + 16384 + 4096 + 4096);
        assert_eq!(&unsparsed_bytes[..8192], &[0xffu8; 8192]);
        assert_eq!(&unsparsed_bytes[8192..8192 + content_size], &data[..]);
        assert_eq!(
            &unsparsed_bytes[8192 + content_size..8192 + content_size + 16384],
            &[0u8; 16384]
        );
        assert_eq!(
            &unsparsed_bytes[8192 + content_size + 16384..8192 + content_size + 16384 + 4096],
            &[0xaau8; 4096]
        );
        assert_eq!(&unsparsed_bytes[8192 + content_size + 16384 + 4096..], &[0u8; 4096]);
    }

    #[test]
    fn unaligned_reads() {
        let tmpdir = TempDir::new().unwrap();

        // Generate a large temporary file
        let (mut file, _temp_path) = NamedTempFile::new_in(&tmpdir).unwrap().into_parts();
        let mut rng: SmallRng = rand::make_rng();
        let mut data = Vec::<u8>::new();
        data.resize(100 * 4096, 0);
        rng.fill_bytes(&mut data);
        file.write_all(&data).unwrap();
        file.flush().unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        let content_size = data.len();

        let mut sparse_file = NamedTempFile::new_in(&tmpdir).unwrap().into_file();
        SparseImageBuilder::new()
            .add_source(DataSource::Buffer(Box::new([0xffu8; 8192])))
            .add_source(DataSource::Reader { reader: Box::new(file), size: content_size as u64 })
            .add_source(DataSource::Skip(16384))
            .add_source(DataSource::Fill(0x0102_0304u32, 1024))
            .add_source(DataSource::Skip(4096))
            .build(&mut sparse_file)
            .expect("Build sparse image failed");
        sparse_file.seek(SeekFrom::Start(0)).unwrap();

        let mut reader =
            SparseReader::new(Box::new(sparse_file)).expect("Failed to create SparseReader");

        let mut buffer = [0u8; 4096];

        // Do an unaligned read from each section

        // DataSource::Buffer
        reader.seek(SeekFrom::Start(10)).expect("Failed to seek");
        let _ = reader.read(&mut buffer[..20]).expect("Failed to read");
        assert_eq!(&buffer[..20], &[0xffu8; 20]);

        // DataSource::File
        reader.seek(SeekFrom::Start(8192 + 4095)).expect("Failed to seek");
        let _ = reader.read(&mut buffer[..2]).expect("Failed to read");
        assert_eq!(&buffer[..2], &data[4095..4097]);

        // DataSource::Skip
        reader.seek(SeekFrom::Start(8192 + content_size as u64 + 4090)).expect("Failed to seek");
        let _ = reader.read(&mut buffer[..6]).expect("Failed to read");
        assert_eq!(&buffer[..6], &[0u8; 6]);

        // DataSource::Fill
        reader
            .seek(SeekFrom::Start(8192 + content_size as u64 + 16384 + 3))
            .expect("Failed to seek");
        let _ = reader.read(&mut buffer[..9]).expect("Failed to read");
        // Bear in mind the byte ordering is LE, so 0x01020304 == [0x04, 0x03, 0x02, 0x01]
        assert_eq!(&buffer[..9], &[0x01, 0x04, 0x03, 0x02, 0x01, 0x04, 0x03, 0x02, 0x01]);

        // DataSource::Skip
        reader
            .seek(SeekFrom::Start(8192 + content_size as u64 + 16384 + 4096 + 1))
            .expect("Failed to seek");
        let _ = reader.read(&mut buffer[..4095]).expect("Failed to read");
        assert_eq!(&buffer[..4095], &[0u8; 4095]);

        // Do an unaligned read spanning two sections (the last Fill and Skip)
        reader
            .seek(SeekFrom::Start(8192 + content_size as u64 + 16384 + 4090))
            .expect("Failed to seek");
        let _ = reader.read(&mut buffer[..9]).expect("Failed to read");
        assert_eq!(&buffer[..9], &[0x02, 0x01, 0x04, 0x03, 0x02, 0x01, 0x00, 0x00, 0x00]);
    }

    struct OffsetWindowReader {
        inner: Cursor<Vec<u8>>,
        base_offset: u64,
        pos: u64,
    }

    impl OffsetWindowReader {
        fn new(bytes: Vec<u8>, base_offset: u64) -> Self {
            Self { inner: Cursor::new(bytes), base_offset, pos: base_offset }
        }
    }

    impl Read for OffsetWindowReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let rel = self
                .pos
                .checked_sub(self.base_offset)
                .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
            self.inner.set_position(rel);
            let n = self.inner.read(buf)?;
            self.pos = self
                .pos
                .checked_add(n as u64)
                .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?;
            Ok(n)
        }
    }

    impl Seek for OffsetWindowReader {
        fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
            self.pos = match pos {
                SeekFrom::Start(p) => p,
                SeekFrom::Current(delta) => {
                    assert!(delta >= 0, "unexpected negative SeekFrom::Current({delta})");
                    self.pos
                        .checked_add_signed(delta)
                        .ok_or_else(|| Error::from(ErrorKind::InvalidInput))?
                }
                SeekFrom::End(_) => {
                    return Err(Error::from(ErrorKind::Unsupported));
                }
            };
            Ok(self.pos)
        }
    }

    #[test]
    fn new_rejects_offset_overflow() {
        let mut bytes = Vec::new();
        let header = SparseHeader::new(u32::MAX, 0, 2);
        bincode::serialize_into(&mut bytes, &header).unwrap();
        let chunk = ChunkHeader::new(CHUNK_TYPE_DONT_CARE, 0, u32::MAX, CHUNK_HEADER_SIZE);
        bincode::serialize_into(&mut bytes, &chunk).unwrap();
        bincode::serialize_into(&mut bytes, &chunk).unwrap();

        let mut cursor = Cursor::new(bytes);
        let err = SparseReader::new(&mut cursor).err().expect("expected offset overflow");
        assert!(matches!(err, SparseError::OffsetOverflow), "unexpected error: {err:?}");
        assert_eq!(cursor.position(), 0, "Rewinder should rewind on error");
    }

    #[test]
    fn new_rejects_raw_chunk_exceeding_i64_max() {
        let chunk_sz = 0x8000_0002u32;
        let blk_sz = u32::MAX;
        let expected_size = u64::from(chunk_sz) * u64::from(blk_sz);
        assert!(i64::try_from(expected_size).is_err());

        let mut bytes = Vec::new();
        let header = SparseHeader::new(blk_sz, 0, 1);
        bincode::serialize_into(&mut bytes, &header).unwrap();
        let chunk = ChunkHeader::new(CHUNK_TYPE_RAW, 0, chunk_sz, CHUNK_HEADER_SIZE);
        bincode::serialize_into(&mut bytes, &chunk).unwrap();

        // Starting at offset 0 gives data_offset = 40, so data_offset + expected_size < 2^64
        // passes checked_add and i64::try_from rejects expected_size > i64::MAX before seek.
        let reader = OffsetWindowReader::new(bytes, 0);
        let err = SparseReader::new(reader).err().expect("expected InvalidChunkSize");
        assert!(
            matches!(err, SparseError::InvalidChunkSize(sz) if sz == expected_size),
            "unexpected error: {err:?}"
        );
    }

    #[test]
    fn new_rejects_raw_chunk_stream_offset_overflow() {
        let mut bytes = Vec::new();
        let header = SparseHeader::new(4096, 1, 1);
        bincode::serialize_into(&mut bytes, &header).unwrap();
        let chunk = ChunkHeader::new(CHUNK_TYPE_RAW, 0, 1, CHUNK_HEADER_SIZE + 4096);
        bincode::serialize_into(&mut bytes, &chunk).unwrap();

        // After reading 28B header + 12B chunk header, data_offset is u64::MAX - 2008,
        // so data_offset + 4096 overflows u64.
        let base_offset = u64::MAX - 2048;
        let mut reader = OffsetWindowReader::new(bytes, base_offset);
        let err = SparseReader::new(&mut reader).err().expect("expected OffsetOverflow");
        assert!(matches!(err, SparseError::OffsetOverflow), "unexpected error: {err:?}");
        // Rewinder::drop rewinds to 0; reading below base_offset must fail cleanly.
        assert_eq!(reader.stream_position().unwrap(), 0);
        let read_err = reader.read(&mut [0u8; 1]).unwrap_err();
        assert_eq!(read_err.kind(), ErrorKind::InvalidInput);
        // Absolute seeks preserve SeekFrom::Start semantics without double-counting base_offset.
        assert_eq!(reader.seek(SeekFrom::Start(base_offset)).unwrap(), base_offset);
    }

    #[test]
    fn new_rejects_zero_block_size() {
        let mut bytes = Vec::new();
        let header = SparseHeader::new(0, 0, 0);
        bincode::serialize_into(&mut bytes, &header).unwrap();

        assert!(!SparseReader::is_sparse_file(&mut Cursor::new(&bytes)).unwrap());
        let err = SparseReader::new(Cursor::new(bytes))
            .err()
            .expect("expected InvalidHeader for zero block size");
        assert!(matches!(err, SparseError::InvalidHeader), "unexpected error: {err:?}");
    }
}
