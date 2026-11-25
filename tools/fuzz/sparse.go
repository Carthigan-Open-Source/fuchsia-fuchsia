// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package fuzz

import (
	"bufio"
	"encoding/binary"
	"fmt"
	"io"
	"os"
)

const (
	sparseHeaderMagic     uint32 = 0xed26ff3a
	sparseMajorVersion    uint16 = 1
	sparseMinFileHdrSize  uint16 = 28
	sparseMinChunkHdrSize uint16 = 12

	sparseChunkTypeRaw      uint16 = 0xCAC1
	sparseChunkTypeFill     uint16 = 0xCAC2
	sparseChunkTypeDontCare uint16 = 0xCAC3
	sparseChunkTypeCRC32    uint16 = 0xCAC4
)

type sparseFileHeader struct {
	Magic         uint32
	MajorVersion  uint16
	MinorVersion  uint16
	FileHdrSz     uint16
	ChunkHdrSz    uint16
	BlkSz         uint32
	TotalBlks     uint32
	TotalChunks   uint32
	ImageChecksum uint32
}

type sparseChunkHeader struct {
	ChunkType uint16
	Reserved1 uint16
	ChunkSz   uint32
	TotalSz   uint32
}

// unsparseFile unpacks an Android sparse image (libsparse format) at srcPath
// into a raw disk image at dstPath and extends it to at least minSize bytes.
func unsparseFile(srcPath, dstPath string, minSize int64) (returnErr error) {
	src, err := os.Open(srcPath)
	if err != nil {
		return fmt.Errorf("failed to open sparse image %q: %w", srcPath, err)
	}
	defer src.Close()

	dst, err := os.OpenFile(dstPath, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0o600)
	if err != nil {
		return fmt.Errorf("failed to create output image %q: %w", dstPath, err)
	}
	defer func() {
		closeErr := dst.Close()
		if returnErr == nil && closeErr != nil {
			returnErr = closeErr
		}
		if returnErr != nil {
			os.Remove(dstPath)
		}
	}()

	reader := bufio.NewReaderSize(src, 1<<20)

	var hdr sparseFileHeader
	if err := binary.Read(reader, binary.LittleEndian, &hdr); err != nil {
		return fmt.Errorf("failed to read sparse header from %q: %w", srcPath, err)
	}
	if hdr.Magic != sparseHeaderMagic {
		return fmt.Errorf("invalid sparse magic 0x%x in %q (expected 0x%x)", hdr.Magic, srcPath, sparseHeaderMagic)
	}
	if hdr.MajorVersion != sparseMajorVersion {
		return fmt.Errorf("unsupported sparse major version %d in %q", hdr.MajorVersion, srcPath)
	}
	if hdr.FileHdrSz < sparseMinFileHdrSize {
		return fmt.Errorf("invalid sparse file header size %d in %q", hdr.FileHdrSz, srcPath)
	}
	if hdr.ChunkHdrSz < sparseMinChunkHdrSize {
		return fmt.Errorf("invalid sparse chunk header size %d in %q", hdr.ChunkHdrSz, srcPath)
	}
	if hdr.BlkSz == 0 || hdr.BlkSz%4 != 0 {
		return fmt.Errorf("invalid sparse block size %d in %q", hdr.BlkSz, srcPath)
	}

	if extra := int64(hdr.FileHdrSz - sparseMinFileHdrSize); extra > 0 {
		if _, err := io.CopyN(io.Discard, reader, extra); err != nil {
			return fmt.Errorf("failed to skip extra sparse file header bytes: %w", err)
		}
	}

	fillBuf := make([]byte, 64<<10)
	var outBlocks uint64
	for i := uint32(0); i < hdr.TotalChunks; i++ {
		var chunk sparseChunkHeader
		if err := binary.Read(reader, binary.LittleEndian, &chunk); err != nil {
			return fmt.Errorf("failed to read chunk %d header in %q: %w", i, srcPath, err)
		}
		if chunk.TotalSz < uint32(hdr.ChunkHdrSz) {
			return fmt.Errorf("chunk %d total size %d smaller than header size %d", i, chunk.TotalSz, hdr.ChunkHdrSz)
		}
		if extra := int64(hdr.ChunkHdrSz - sparseMinChunkHdrSize); extra > 0 {
			if _, err := io.CopyN(io.Discard, reader, extra); err != nil {
				return fmt.Errorf("failed to skip extra chunk %d header bytes: %w", i, err)
			}
		}

		dataSz := int64(chunk.TotalSz) - int64(hdr.ChunkHdrSz)
		chunkBytes := int64(chunk.ChunkSz) * int64(hdr.BlkSz)

		switch chunk.ChunkType {
		case sparseChunkTypeRaw:
			if dataSz != chunkBytes {
				return fmt.Errorf("raw chunk %d data size %d does not match block size %d", i, dataSz, chunkBytes)
			}
			if _, err := io.CopyN(dst, reader, dataSz); err != nil {
				return fmt.Errorf("failed writing raw chunk %d: %w", i, err)
			}
			outBlocks += uint64(chunk.ChunkSz)

		case sparseChunkTypeFill:
			if dataSz != 4 {
				return fmt.Errorf("fill chunk %d data size %d != 4", i, dataSz)
			}
			var pattern [4]byte
			if _, err := io.ReadFull(reader, pattern[:]); err != nil {
				return fmt.Errorf("failed reading fill chunk %d pattern: %w", i, err)
			}
			for off := 0; off < len(fillBuf); off += 4 {
				copy(fillBuf[off:off+4], pattern[:])
			}
			remaining := chunkBytes
			for remaining > 0 {
				toWrite := min(remaining, int64(len(fillBuf)))
				if _, err := dst.Write(fillBuf[:toWrite]); err != nil {
					return fmt.Errorf("failed writing fill chunk %d: %w", i, err)
				}
				remaining -= toWrite
			}
			outBlocks += uint64(chunk.ChunkSz)

		case sparseChunkTypeDontCare:
			if dataSz != 0 {
				return fmt.Errorf("dont-care chunk %d has non-zero data size %d", i, dataSz)
			}
			if chunkBytes > 0 {
				if _, err := dst.Seek(chunkBytes, io.SeekCurrent); err != nil {
					return fmt.Errorf("failed seeking dont-care chunk %d: %w", i, err)
				}
			}
			outBlocks += uint64(chunk.ChunkSz)

		case sparseChunkTypeCRC32:
			if dataSz != 4 {
				return fmt.Errorf("crc32 chunk %d data size %d != 4", i, dataSz)
			}
			if _, err := io.CopyN(io.Discard, reader, 4); err != nil {
				return fmt.Errorf("failed reading crc32 chunk %d: %w", i, err)
			}

		default:
			return fmt.Errorf("unknown sparse chunk type 0x%x at chunk %d in %q", chunk.ChunkType, i, srcPath)
		}
	}

	if outBlocks != uint64(hdr.TotalBlks) {
		return fmt.Errorf("unpacked %d blocks from %q, header expected %d", outBlocks, srcPath, hdr.TotalBlks)
	}

	logicalSize := int64(hdr.TotalBlks) * int64(hdr.BlkSz)
	targetSize := max(logicalSize, minSize)
	if err := dst.Truncate(targetSize); err != nil {
		return fmt.Errorf("failed to extend image %q to %d bytes: %w", dstPath, targetSize, err)
	}
	return nil
}

// copyAndExtendFile copies a raw disk image from srcPath to dstPath and
// extends dstPath to at least minSize bytes.
func copyAndExtendFile(srcPath, dstPath string, minSize int64) (returnErr error) {
	src, err := os.Open(srcPath)
	if err != nil {
		return fmt.Errorf("failed to open image %q: %w", srcPath, err)
	}
	defer src.Close()

	dst, err := os.OpenFile(dstPath, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0o600)
	if err != nil {
		return fmt.Errorf("failed to create output image %q: %w", dstPath, err)
	}
	defer func() {
		closeErr := dst.Close()
		if returnErr == nil && closeErr != nil {
			returnErr = closeErr
		}
		if returnErr != nil {
			os.Remove(dstPath)
		}
	}()

	copied, err := io.Copy(dst, src)
	if err != nil {
		return fmt.Errorf("failed copying image %q to %q: %w", srcPath, dstPath, err)
	}
	if copied < minSize {
		if err := dst.Truncate(minSize); err != nil {
			return fmt.Errorf("failed extending image %q to %d bytes: %w", dstPath, minSize, err)
		}
	}
	return nil
}
