// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package packages

import (
	"bytes"
	"context"
	"encoding/binary"
	"errors"
	"fmt"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"go.fuchsia.dev/fuchsia/src/testing/host-target-testing/build"
	"go.fuchsia.dev/fuchsia/src/testing/host-target-testing/ffx"
)

func TestCreateAndEditPackage(t *testing.T) {
	ctx := context.Background()

	parentDir := t.TempDir()
	pkgRepo, expandDir := createAndExpandPackage(t, parentDir)
	pkgBuilder, err := NewPackageBuilderFromDir(expandDir, "testpackage", "0", "testrepository.com")
	if err != nil {
		t.Fatalf("Failed to parse package from %s. %s", expandDir, err)
	}
	defer pkgBuilder.Close()

	fullPkgName := pkgBuilder.Name + "/" + pkgBuilder.Version
	newResource := "blah/z"

	srcPkg, err := pkgRepo.OpenPackage(ctx, fullPkgName)
	if err != nil {
		t.Fatalf("Repo does not contain '%s'. %s", fullPkgName, err)
	}
	if _, err := srcPkg.ReadFile(ctx, newResource); err == nil {
		t.Fatalf("%s should not be found in package", newResource)
	}

	pkg, err := pkgRepo.EditPackage(ctx, srcPkg, "testpackage_prime/0", func(tempDir string) error {
		contents := bytes.NewReader([]byte(newResource))
		data, err := io.ReadAll(contents)
		if err != nil {
			return fmt.Errorf("failed to read file: %w", err)
		}

		tempPath := filepath.Join(tempDir, newResource)
		if err := os.MkdirAll(filepath.Dir(tempPath), os.ModePerm); err != nil {
			return fmt.Errorf("failed to create parent directories for %q: %w", tempPath, err)
		}

		if err := os.WriteFile(tempPath, data, 0644); err != nil {
			return fmt.Errorf("failed to write data to %q: %w", tempDir, err)
		}

		return nil
	})

	if err != nil {
		t.Fatalf("Failed to edit the package '%s'. %s", fullPkgName, err)
	}
	if data, err := pkg.ReadFile(ctx, newResource); err != nil {
		t.Fatalf("%s should be in package.", newResource)
	} else {
		if string(data) != newResource {
			t.Fatalf("%s should have value %s but is %s", newResource, newResource, data)
		}
	}
}

func fetchOK(t *testing.T, url string) []byte {
	t.Helper()
	resp, err := http.Get(url)
	if err != nil {
		t.Fatalf("GET %s failed: %v", url, err)
	}
	defer resp.Body.Close()
	if resp.StatusCode != http.StatusOK {
		t.Fatalf("GET %s returned status %d, want 200", url, resp.StatusCode)
	}
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		t.Fatal(err)
	}
	return body
}

func TestDirBlobStoreLockBlob(t *testing.T) {
	store := &DirBlobStore{}
	merkleA := build.MerkleRoot{1}
	merkleB := build.MerkleRoot{2}

	// Different merkles can be locked concurrently without blocking each other.
	unlockA := store.lockBlob(merkleA)
	unlockB := store.lockBlob(merkleB)

	store.mu.Lock()
	if len(store.locks) != 2 {
		t.Fatalf("expected 2 active locks, got %d", len(store.locks))
	}
	store.mu.Unlock()

	// Locking the same merkle (merkleA) should block until unlockA is called.
	var enteredSecondA atomic.Bool
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		unlockA2 := store.lockBlob(merkleA)
		enteredSecondA.Store(true)
		unlockA2()
	}()

	// Wait until the goroutine registers its waiter on merkleA.
	for {
		store.mu.Lock()
		refs := store.locks[merkleA].refs
		store.mu.Unlock()
		if refs == 2 {
			break
		}
	}

	if enteredSecondA.Load() {
		t.Fatalf("second lockBlob(merkleA) should not acquire lock while first is held")
	}

	unlockB()
	unlockA()
	wg.Wait()

	if !enteredSecondA.Load() {
		t.Fatalf("second lockBlob(merkleA) did not complete")
	}

	store.mu.Lock()
	if len(store.locks) != 0 {
		t.Fatalf("expected all locks to be cleaned up, got %d", len(store.locks))
	}
	store.mu.Unlock()
}

func TestServeConvertsDeliveryBlobTypesOnDemand(t *testing.T) {
	ctx := context.Background()

	type1 := 1
	type2 := 2

	for _, tc := range []struct {
		name              string
		publishedBlobType *int
		requestedBlobType int
	}{
		{name: "type2_repo_serves_type1_and_raw", publishedBlobType: &type2, requestedBlobType: 1},
		{name: "type1_repo_serves_type2_and_raw", publishedBlobType: &type1, requestedBlobType: 2},
		{name: "uncompressed_repo_serves_type2", publishedBlobType: nil, requestedBlobType: 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			repoDir := filepath.Join(t.TempDir(), "repo")
			repo, metaMerkle, wantRawBytes, ffxTool := createTestPackageWithBlobType(t, repoDir, tc.publishedBlobType)
			blobsDir := filepath.Join(repoDir, "blobs")

			if tc.publishedBlobType == nil {
				// Simulate a legacy repository containing only uncompressed blobs.
				if err := os.RemoveAll(filepath.Join(blobsDir, "1")); err != nil {
					t.Fatal(err)
				}
				if err := os.RemoveAll(filepath.Join(blobsDir, "2")); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(blobsDir, metaMerkle.String()), wantRawBytes, 0o644); err != nil {
					t.Fatal(err)
				}
			} else {
				if _, err := os.Stat(filepath.Join(blobsDir, metaMerkle.String())); !os.IsNotExist(err) {
					t.Fatalf("expected uncompressed blob not to exist before request, stat err: %v", err)
				}
			}

			// Verify the requested delivery blob type does not exist before serving.
			requestedOnDisk := filepath.Join(blobsDir, strconv.Itoa(tc.requestedBlobType), metaMerkle.String())
			if _, err := os.Stat(requestedOnDisk); !os.IsNotExist(err) {
				t.Fatalf("expected %s not to exist before request, stat err: %v", requestedOnDisk, err)
			}

			server, err := repo.Serve(ctx, "127.0.0.1", "test-repo", 0)
			if err != nil {
				t.Fatalf("Serve failed: %v", err)
			}
			defer server.Shutdown(ctx)

			baseURL := strings.TrimSuffix(server.URL, "/test-repo/config.json")
			blobURL := fmt.Sprintf("%s/blobs/%d/%s", baseURL, tc.requestedBlobType, metaMerkle)
			servedDeliveryBlob := fetchOK(t, blobURL)

			// Verify RFC-0207 header magic and delivery blob type before decompressing.
			wantMagic := []byte{0xfc, 0x1a, 0xb1, 0x0b}
			if len(servedDeliveryBlob) < 8 || !bytes.Equal(servedDeliveryBlob[:4], wantMagic) {
				t.Fatalf("served blob missing RFC-0207 delivery blob magic: len=%d", len(servedDeliveryBlob))
			}
			if gotType := binary.LittleEndian.Uint32(servedDeliveryBlob[4:8]); gotType != uint32(tc.requestedBlobType) {
				t.Fatalf("served delivery blob header type = %d, want %d", gotType, tc.requestedBlobType)
			}

			// Decompress the served delivery blob using real ffx to verify its contents.
			verifyDir := t.TempDir()
			servedPath := filepath.Join(verifyDir, metaMerkle.String())
			if err := os.WriteFile(servedPath, servedDeliveryBlob, 0o644); err != nil {
				t.Fatal(err)
			}
			decompressedDir := filepath.Join(verifyDir, "decompressed")
			if err := os.MkdirAll(decompressedDir, 0o755); err != nil {
				t.Fatal(err)
			}
			if err := ffxTool.DecompressBlobs(ctx, []string{servedPath}, decompressedDir); err != nil {
				t.Fatalf("DecompressBlobs on served type %d blob failed: %v", tc.requestedBlobType, err)
			}
			gotRawBytes, err := os.ReadFile(filepath.Join(decompressedDir, metaMerkle.String()))
			if err != nil {
				t.Fatal(err)
			}
			if !bytes.Equal(gotRawBytes, wantRawBytes) {
				t.Fatalf("decompressed blob mismatch: got %d bytes, want %d bytes", len(gotRawBytes), len(wantRawBytes))
			}

			// Also verify uncompressed `/blobs/<merkle>` requests succeed (decompressing on demand when needed).
			rawURL := fmt.Sprintf("%s/blobs/%s", baseURL, metaMerkle)
			servedRawBytes := fetchOK(t, rawURL)
			if !bytes.Equal(servedRawBytes, wantRawBytes) {
				t.Fatalf("served uncompressed blob mismatch: got %d bytes, want %d bytes", len(servedRawBytes), len(wantRawBytes))
			}
		})
	}
}

func TestDirBlobStorePropagatesConversionErrors(t *testing.T) {
	ctx := context.Background()

	keyPath := filepath.Join(t.TempDir(), "placeholder_ssh_key")
	generatePlaceholderSshKey(t, keyPath)
	t.Setenv("FUCHSIA_SSH_KEY", keyPath)

	runDir := ffx.NewRunDir(filepath.Join(t.TempDir(), "ffx-run-dir"))
	ffxTool, err := ffx.NewFFXTool("host-tools/ffx", runDir)
	if err != nil {
		t.Fatalf("NewFFXTool failed: %v", err)
	}

	blobsDir := t.TempDir()
	type2 := 2
	type1 := 1
	store := NewDirBlobStoreWithFfx(blobsDir, &type2, ffxTool)

	missingMerkle := build.MerkleRoot{0x11, 0x22}
	if _, err := store.OpenBlob(ctx, &type1, missingMerkle); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected os.ErrNotExist for missing merkle, got: %v", err)
	}
	if _, err := store.OpenBlob(ctx, nil, missingMerkle); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected os.ErrNotExist for missing uncompressed merkle, got: %v", err)
	}

	corruptMerkle := build.MerkleRoot{0xaa, 0xbb}
	corruptSrc := filepath.Join(blobsDir, "2", corruptMerkle.String())
	if err := os.MkdirAll(filepath.Dir(corruptSrc), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(corruptSrc, []byte("not-a-valid-delivery-blob"), 0o644); err != nil {
		t.Fatal(err)
	}

	if _, err := store.OpenBlob(ctx, &type1, corruptMerkle); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected real conversion error (not ErrNotExist) for corrupt blob, got: %v", err)
	}
	if _, err := store.OpenBlob(ctx, nil, corruptMerkle); err == nil || errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected real decompression error (not ErrNotExist) for corrupt blob, got: %v", err)
	}
}
