// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package fuzz

import (
	"bytes"
	"encoding/binary"
	"os"
	"path/filepath"
	"testing"
)

type testSparseChunk struct {
	chunkType uint16
	blocks    uint32
	payload   []byte
}

func buildTestSparseImage(t *testing.T, blkSz, totalBlks uint32, chunks []testSparseChunk) []byte {
	t.Helper()
	var buf bytes.Buffer
	hdr := sparseFileHeader{
		Magic:        sparseHeaderMagic,
		MajorVersion: sparseMajorVersion,
		MinorVersion: 0,
		FileHdrSz:    sparseMinFileHdrSize,
		ChunkHdrSz:   sparseMinChunkHdrSize,
		BlkSz:        blkSz,
		TotalBlks:    totalBlks,
		TotalChunks:  uint32(len(chunks)),
	}
	if err := binary.Write(&buf, binary.LittleEndian, &hdr); err != nil {
		t.Fatalf("failed writing test sparse header: %v", err)
	}
	for _, c := range chunks {
		ch := sparseChunkHeader{
			ChunkType: c.chunkType,
			ChunkSz:   c.blocks,
			TotalSz:   uint32(sparseMinChunkHdrSize) + uint32(len(c.payload)),
		}
		if err := binary.Write(&buf, binary.LittleEndian, &ch); err != nil {
			t.Fatalf("failed writing test chunk header: %v", err)
		}
		if _, err := buf.Write(c.payload); err != nil {
			t.Fatalf("failed writing test chunk payload: %v", err)
		}
	}
	return buf.Bytes()
}

func TestUnsparseFileAllChunkTypes(t *testing.T) {
	dir := t.TempDir()
	srcPath := filepath.Join(dir, "fxfs.sparse.blk")
	dstPath := filepath.Join(dir, "extended.blk")

	const blkSz = 4096
	rawBlock := bytes.Repeat([]byte("FXFS"), blkSz/4)
	fillPattern := []byte{0xde, 0xad, 0xbe, 0xef}
	crcBytes := []byte{0x01, 0x02, 0x03, 0x04}

	// 1 raw block + 1 dont-care hole + 2 fill blocks + 1 CRC32 + 1 trailing dont-care = 5 blocks.
	img := buildTestSparseImage(t, blkSz, 5, []testSparseChunk{
		{chunkType: sparseChunkTypeRaw, blocks: 1, payload: rawBlock},
		{chunkType: sparseChunkTypeDontCare, blocks: 1},
		{chunkType: sparseChunkTypeFill, blocks: 2, payload: fillPattern},
		{chunkType: sparseChunkTypeCRC32, blocks: 0, payload: crcBytes},
		{chunkType: sparseChunkTypeDontCare, blocks: 1},
	})
	if err := os.WriteFile(srcPath, img, 0o600); err != nil {
		t.Fatalf("failed writing sparse image: %v", err)
	}

	const minSize = 8 * blkSz
	if err := unsparseFile(srcPath, dstPath, minSize); err != nil {
		t.Fatalf("unsparseFile failed: %v", err)
	}

	got, err := os.ReadFile(dstPath)
	if err != nil {
		t.Fatalf("failed reading unpacked image: %v", err)
	}
	if int64(len(got)) != minSize {
		t.Fatalf("got unpacked size %d, want %d", len(got), minSize)
	}

	var want bytes.Buffer
	want.Write(rawBlock)
	want.Write(make([]byte, blkSz))
	want.Write(bytes.Repeat(fillPattern, (2*blkSz)/4))
	want.Write(make([]byte, 4*blkSz)) // 1 trailing dont-care block + 3 extended blocks
	if !bytes.Equal(got, want.Bytes()) {
		t.Fatalf("unpacked image bytes did not match expected layout")
	}
}

func TestUnsparseFileRejectsMalformedInputAndCleansUp(t *testing.T) {
	dir := t.TempDir()
	badPath := filepath.Join(dir, "bad.sparse.blk")
	dstPath := filepath.Join(dir, "out.blk")

	if err := os.WriteFile(badPath, []byte("not a sparse image"), 0o600); err != nil {
		t.Fatalf("failed writing bad image: %v", err)
	}
	if err := unsparseFile(badPath, dstPath, 4096); err == nil {
		t.Fatalf("expected error for invalid sparse image, got nil")
	}
	expectPathAbsent(t, dstPath)

	// Block count mismatch in header vs chunks.
	mismatchImg := buildTestSparseImage(t, 4096, 3, []testSparseChunk{
		{chunkType: sparseChunkTypeDontCare, blocks: 1},
	})
	if err := os.WriteFile(badPath, mismatchImg, 0o600); err != nil {
		t.Fatalf("failed writing mismatch image: %v", err)
	}
	if err := unsparseFile(badPath, dstPath, 4096); err == nil {
		t.Fatalf("expected error for mismatched total blocks, got nil")
	}
	expectPathAbsent(t, dstPath)
}

func TestCopyAndExtendFile(t *testing.T) {
	dir := t.TempDir()
	srcPath := filepath.Join(dir, "fxfs.blk")
	dstPath := filepath.Join(dir, "extended.blk")

	payload := []byte("hello fxfs")
	if err := os.WriteFile(srcPath, payload, 0o600); err != nil {
		t.Fatalf("failed writing src: %v", err)
	}

	const minSize = 16384
	if err := copyAndExtendFile(srcPath, dstPath, minSize); err != nil {
		t.Fatalf("copyAndExtendFile failed: %v", err)
	}

	got, err := os.ReadFile(dstPath)
	if err != nil {
		t.Fatalf("failed reading dst: %v", err)
	}
	if len(got) != minSize {
		t.Fatalf("got size %d, want %d", len(got), minSize)
	}
	if !bytes.Equal(got[:len(payload)], payload) {
		t.Fatalf("copied prefix mismatch: got %q, want %q", got[:len(payload)], payload)
	}
}
