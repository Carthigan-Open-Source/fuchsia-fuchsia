// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package artifacts

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strconv"
	"sync/atomic"
	"testing"

	pmBuild "go.fuchsia.dev/fuchsia/src/testing/host-target-testing/build"
	"go.fuchsia.dev/fuchsia/src/testing/host-target-testing/ffx"
	"go.fuchsia.dev/fuchsia/src/testing/host-target-testing/packages"
)

func TestParseBlobFetchMode(t *testing.T) {
	for _, tc := range []struct {
		input       string
		expected    BlobFetchMode
		expectError bool
	}{
		{input: "unspecified", expected: Unspecified},
		{input: "UNSPECIFIED", expected: Unspecified},
		{input: "prefetch", expected: PrefetchBlobs},
		{input: "PREFETCH", expected: PrefetchBlobs},
		{input: "lazy", expected: LazilyFetchBlobs},
		{input: "LAZY", expected: LazilyFetchBlobs},
		{input: "invalid", expectError: true},
		{input: "", expectError: true},
	} {
		t.Run(tc.input, func(t *testing.T) {
			mode, err := ParseBlobFetchMode(tc.input)
			if tc.expectError {
				if err == nil {
					t.Fatalf("expected error for %q, got nil", tc.input)
				}
			} else {
				if err != nil {
					t.Fatalf("unexpected error for %q: %v", tc.input, err)
				}
				if mode != tc.expected {
					t.Fatalf("expected mode %v, got %v", tc.expected, mode)
				}
			}
		})
	}
}

func TestBlobFetchModeFlag(t *testing.T) {
	var mode BlobFetchMode
	if mode != Unspecified {
		t.Fatalf("expected default mode Unspecified, got %v", mode)
	}
	if mode.String() != "unspecified" {
		t.Fatalf("expected 'unspecified', got %q", mode.String())
	}

	if err := mode.Set("lazy"); err != nil {
		t.Fatalf("failed to set mode: %v", err)
	}
	if mode != LazilyFetchBlobs {
		t.Fatalf("expected LazilyFetchBlobs, got %v", mode)
	}
	if mode.String() != "lazy" {
		t.Fatalf("expected 'lazy', got %q", mode.String())
	}

	if err := mode.Set("prefetch"); err != nil {
		t.Fatalf("failed to set mode: %v", err)
	}
	if mode != PrefetchBlobs {
		t.Fatalf("expected PrefetchBlobs, got %v", mode)
	}
	if mode.String() != "prefetch" {
		t.Fatalf("expected 'prefetch', got %q", mode.String())
	}

	if err := mode.Set("unspecified"); err != nil {
		t.Fatalf("failed to set mode: %v", err)
	}
	if mode != Unspecified {
		t.Fatalf("expected Unspecified, got %v", mode)
	}
	if mode.String() != "unspecified" {
		t.Fatalf("expected 'unspecified', got %q", mode.String())
	}

	if err := mode.Set("unknown"); err == nil {
		t.Fatalf("expected error setting invalid mode, got nil")
	}
}

// createFakePackageBlobFfx creates a bash script implementing `ffx package blob`
// (--help, compress, and decompress) using simple "type<N>:<payload>" framing.
func createFakePackageBlobFfx(t *testing.T) *ffx.FFXTool {
	t.Helper()
	scriptPath := filepath.Join(t.TempDir(), "ffx")
	script := `#!/bin/bash
set -euo pipefail

if [[ "$*" != *"package blob"* ]]; then
  exit 0
fi

cmd=""
blob_type=""
out_dir=""
inputs=()

while [[ $# -gt 0 ]]; do
  case "$1" in
    --help)
      exit 0
      ;;
    --isolate-dir|--config|-c|--log-level|--machine|-o)
      shift 2
      ;;
    --strict|package|blob)
      shift
      ;;
    compress|decompress)
      cmd="$1"
      shift
      ;;
    --type)
      blob_type="$2"
      shift 2
      ;;
    --output)
      out_dir="$2"
      shift 2
      ;;
    *)
      inputs+=("$1")
      shift
      ;;
  esac
done

for src in "${inputs[@]}"; do
  name="$(basename -- "$src")"
  content="$(cat "$src")"
  if [[ "$cmd" == "decompress" ]]; then
    raw="${content#type*:}"
    if [[ "$raw" == "$content" ]]; then
      echo "invalid delivery blob: $src" >&2
      exit 1
    fi
    printf '%s' "$raw" > "$out_dir/$name"
  elif [[ "$cmd" == "compress" ]]; then
    printf 'type%s:%s' "$blob_type" "$content" > "$out_dir/$name"
  else
    echo "unexpected command: $cmd" >&2
    exit 1
  fi
done
`
	if err := os.WriteFile(scriptPath, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	runDir := ffx.NewRunDir(filepath.Join(t.TempDir(), "ffx-run"))
	tool, err := ffx.NewFFXTool(scriptPath, runDir)
	if err != nil {
		t.Fatalf("NewFFXTool failed: %v", err)
	}
	return tool
}

func newFakePrefetch(
	blobsDir string,
	expectedBlobType *int,
	payload string,
	counter *atomic.Int32,
) packages.PrefetchFunc {
	return func(_ context.Context, dt *int, merkles []pmBuild.MerkleRoot) error {
		if counter != nil {
			counter.Add(1)
		}
		if expectedBlobType == nil {
			if dt != nil {
				return fmt.Errorf("expected nil prefetch blob type, got %v", *dt)
			}
		} else if dt == nil || *dt != *expectedBlobType {
			return fmt.Errorf("unexpected prefetch blob type: got %v, want %d", dt, *expectedBlobType)
		}
		for _, m := range merkles {
			var dst string
			if dt == nil {
				dst = filepath.Join(blobsDir, m.String())
			} else {
				dst = filepath.Join(blobsDir, strconv.Itoa(*dt), m.String())
			}
			if err := os.MkdirAll(filepath.Dir(dst), 0o755); err != nil {
				return err
			}
			if err := os.WriteFile(dst, []byte(payload), 0o644); err != nil {
				return err
			}
		}
		return nil
	}
}

func TestDirBlobStorePrefetchOnDemandConversion(t *testing.T) {
	ctx := context.Background()
	merkle := pmBuild.MerkleRoot{0xab, 0xcd}
	type1 := 1
	type2 := 2

	t.Run("type2_to_type1_and_cached", func(t *testing.T) {
		blobsDir := filepath.Join(t.TempDir(), "blobs")
		ffxTool := createFakePackageBlobFfx(t)
		var prefetches atomic.Int32

		store := packages.NewDirBlobStoreWithPrefetch(
			blobsDir,
			&type2,
			ffxTool,
			newFakePrefetch(blobsDir, &type2, "type2:hello-ota", &prefetches),
		)

		gotPath, err := store.BlobPath(ctx, &type1, merkle)
		if err != nil {
			t.Fatalf("BlobPath(type 1) failed: %v", err)
		}
		wantPath := filepath.Join(blobsDir, "1", merkle.String())
		if gotPath != wantPath {
			t.Fatalf("got path %q, want %q", gotPath, wantPath)
		}
		gotBytes, err := os.ReadFile(gotPath)
		if err != nil {
			t.Fatalf("ReadFile(%q) failed: %v", gotPath, err)
		}
		if string(gotBytes) != "type1:hello-ota" {
			t.Fatalf("got %q, want %q", string(gotBytes), "type1:hello-ota")
		}
		if prefetches.Load() != 1 {
			t.Fatalf("expected 1 prefetch, got %d", prefetches.Load())
		}
		// Uncompressed intermediate blob should not remain in blobsDir.
		if _, err := os.Stat(filepath.Join(blobsDir, merkle.String())); !os.IsNotExist(err) {
			t.Fatalf("expected no lingering uncompressed blob, stat err: %v", err)
		}

		// A second request hits the converted file on disk without prefetching.
		gotPath2, err := store.BlobPath(ctx, &type1, merkle)
		if err != nil {
			t.Fatalf("second BlobPath(type 1) failed: %v", err)
		}
		if gotPath2 != wantPath {
			t.Fatalf("got path %q, want %q", gotPath2, wantPath)
		}
		if prefetches.Load() != 1 {
			t.Fatalf("expected cached hit with 1 total prefetch, got %d", prefetches.Load())
		}
	})

	t.Run("type1_to_type2_and_decompress_to_raw", func(t *testing.T) {
		blobsDir := filepath.Join(t.TempDir(), "blobs")
		ffxTool := createFakePackageBlobFfx(t)

		store := packages.NewDirBlobStoreWithPrefetch(
			blobsDir,
			&type1,
			ffxTool,
			newFakePrefetch(blobsDir, &type1, "type1:downgrade-payload", nil),
		)

		type2Path, err := store.BlobPath(ctx, &type2, merkle)
		if err != nil {
			t.Fatalf("BlobPath(type 2) failed: %v", err)
		}
		gotType2, err := os.ReadFile(type2Path)
		if err != nil {
			t.Fatal(err)
		}
		if string(gotType2) != "type2:downgrade-payload" {
			t.Fatalf("got %q, want %q", string(gotType2), "type2:downgrade-payload")
		}

		rawPath, err := store.BlobPath(ctx, nil, merkle)
		if err != nil {
			t.Fatalf("BlobPath(nil) failed: %v", err)
		}
		gotRaw, err := os.ReadFile(rawPath)
		if err != nil {
			t.Fatal(err)
		}
		if string(gotRaw) != "downgrade-payload" {
			t.Fatalf("got %q, want %q", string(gotRaw), "downgrade-payload")
		}
	})

	t.Run("uncompressed_to_type2", func(t *testing.T) {
		blobsDir := filepath.Join(t.TempDir(), "blobs")
		ffxTool := createFakePackageBlobFfx(t)

		store := packages.NewDirBlobStoreWithPrefetch(
			blobsDir,
			nil,
			ffxTool,
			newFakePrefetch(blobsDir, nil, "legacy-uncompressed", nil),
		)

		type2Path, err := store.BlobPath(ctx, &type2, merkle)
		if err != nil {
			t.Fatalf("BlobPath(type 2) failed: %v", err)
		}
		gotType2, err := os.ReadFile(type2Path)
		if err != nil {
			t.Fatal(err)
		}
		if string(gotType2) != "type2:legacy-uncompressed" {
			t.Fatalf("got %q, want %q", string(gotType2), "type2:legacy-uncompressed")
		}
	})

	t.Run("conversion_or_decompression_error_does_not_fallback_prefetch", func(t *testing.T) {
		blobsDir := filepath.Join(t.TempDir(), "blobs")
		ffxTool := createFakePackageBlobFfx(t)
		var prefetches atomic.Int32

		// Write corrupt payload without "type2:" prefix so DecompressBlobs fails.
		store := packages.NewDirBlobStoreWithPrefetch(
			blobsDir,
			&type2,
			ffxTool,
			newFakePrefetch(blobsDir, &type2, "corrupt-blob", &prefetches),
		)

		if _, err := store.BlobPath(ctx, &type1, merkle); err == nil {
			t.Fatalf("expected conversion error for corrupt native blob, got nil")
		}
		if prefetches.Load() != 1 {
			t.Fatalf("expected exactly 1 native prefetch without non-native fallback, got %d", prefetches.Load())
		}

		if _, err := store.BlobPath(ctx, nil, merkle); err == nil {
			t.Fatalf("expected decompression error for corrupt native blob, got nil")
		}
		// Corrupt type 2 blob is already on disk, so decompressBlobLocked should fail
		// without triggering any fallback PrefetchBlobs(nil).
		if prefetches.Load() != 1 {
			t.Fatalf("expected no fallback uncompressed prefetch on decompression failure, got %d", prefetches.Load())
		}
	})
}
