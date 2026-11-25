// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package artifactory

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/tools/build"
)

type mockClusterFuzzModules struct {
	buildDir          string
	args              build.Args
	checkoutArtifacts []build.CheckoutArtifact
}

func (m mockClusterFuzzModules) BuildDir() string {
	return m.buildDir
}

func (m mockClusterFuzzModules) Args() build.Args {
	return m.args
}

func (m mockClusterFuzzModules) CheckoutArtifacts() []build.CheckoutArtifact {
	return m.checkoutArtifacts
}

func setupMockBuildDirForClusterFuzz(t *testing.T) (string, string) {
	t.Helper()
	buildDir := t.TempDir()

	pbDir := filepath.Join(buildDir, "obj", "products", "core", "product_bundle")
	if err := os.MkdirAll(filepath.Join(pbDir, "system_a"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, f := range []string{"fuchsia.zbi", "fxfs.sparse.blk", "linux-x86-boot-shim.bin"} {
		if err := os.WriteFile(filepath.Join(pbDir, "system_a", f), []byte(f), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	pbJSON := `{
  "version": "2",
  "product_name": "core.x64",
  "product_version": "1",
  "partitions": {"hardware_revision": "x64"},
  "sdk_version": "1",
  "system_a": [
    {"type": "blk", "name": "fxfs.fastboot", "path": "system_a/fxfs.sparse.blk"},
    {"type": "zbi", "name": "zircon-a", "path": "system_a/fuchsia.zbi"},
    {"type": "kernel", "name": "qemu-kernel", "path": "system_a/linux-x86-boot-shim.bin"}
  ]
}`
	if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), []byte(pbJSON), 0o644); err != nil {
		t.Fatal(err)
	}
	pbManifest := `[{"name": "core.x64", "path": "obj/products/core/product_bundle"}]`
	if err := os.WriteFile(filepath.Join(buildDir, "product_bundles.json"), []byte(pbManifest), 0o644); err != nil {
		t.Fatal(err)
	}

	hostToolsDir := filepath.Join(buildDir, "host_x64")
	qemuBinDir := filepath.Join(buildDir, "qemu", "bin")
	if err := os.MkdirAll(hostToolsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(qemuBinDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(qemuBinDir, "qemu-system-x86_64"), []byte("qemu"), 0o755); err != nil {
		t.Fatal(err)
	}

	var toolEntries []map[string]string
	for _, name := range []string{"undercoat", "ffx", "ffx-fuzz", "fvm", "symbolizer", "zbi"} {
		rel := filepath.Join("host_x64", name)
		if err := os.WriteFile(filepath.Join(buildDir, rel), []byte(name), 0o755); err != nil {
			t.Fatal(err)
		}
		toolEntries = append(toolEntries, map[string]string{"name": name, "path": rel})
	}
	toolEntries = append(toolEntries, map[string]string{
		"name": "qemu-system-x86_64",
		"path": filepath.Join("qemu", "bin", "qemu-system-x86_64"),
	})
	toolsData, err := json.Marshal(toolEntries)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(buildDir, "tool_paths.json"), toolsData, 0o644); err != nil {
		t.Fatal(err)
	}

	testsJSON := `[{"test": {"build_rule": "fuchsia_fuzzer_package", "package_url": "fuchsia-pkg://fuchsia.com/pkg#meta/fuzz.cm"}}]`
	if err := os.WriteFile(filepath.Join(buildDir, "tests.json"), []byte(testsJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	debugDir := filepath.Join(buildDir, "debug_symbols")
	if err := os.MkdirAll(debugDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(debugDir, "fuzz.debug"), []byte("dbg"), 0o644); err != nil {
		t.Fatal(err)
	}
	debugJSON := `[{"debug": "fuzz.debug", "elf_build_id": "deadbeef12345678", "os": "fuchsia", "cpu": "x64"}]`
	if err := os.WriteFile(filepath.Join(debugDir, "debug_symbols.json"), []byte(debugJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	snapshotPath := filepath.Join(buildDir, "jiri.snapshot")
	snapshotXML := `<manifest version="1.1"><projects><project name="fuchsia" path="." remote="https://fuchsia.googlesource.com/fuchsia" revision="abcdef0123456789abcdef0123456789abcdef01"/></projects></manifest>`
	if err := os.WriteFile(snapshotPath, []byte(snapshotXML), 0o644); err != nil {
		t.Fatal(err)
	}
	return buildDir, "jiri.snapshot"
}

func TestClusterFuzzUploadsDisabledWhenArgUnsetOrFalse(t *testing.T) {
	fixedTime := time.Date(2026, 11, 16, 12, 34, 56, 0, time.UTC)

	modsUnset := mockClusterFuzzModules{buildDir: t.TempDir(), args: build.Args{}}
	uploads, err := clusterFuzzUploads(modsUnset, "clusterfuzz/libfuzzer", fixedTime)
	if err != nil {
		t.Fatalf("unexpected error when arg unset: %v", err)
	}
	if len(uploads) != 0 {
		t.Fatalf("expected 0 uploads when arg unset, got %d", len(uploads))
	}

	modsFalse := mockClusterFuzzModules{
		buildDir: t.TempDir(),
		args:     build.Args{"build_clusterfuzz_bundle": json.RawMessage("false")},
	}
	uploads, err = clusterFuzzUploads(modsFalse, "clusterfuzz/libfuzzer", fixedTime)
	if err != nil {
		t.Fatalf("unexpected error when arg false: %v", err)
	}
	if len(uploads) != 0 {
		t.Fatalf("expected 0 uploads when arg false, got %d", len(uploads))
	}
}

func TestClusterFuzzUploadsEnabled(t *testing.T) {
	buildDir, snapshotRel := setupMockBuildDirForClusterFuzz(t)
	fixedTime := time.Date(2026, 11, 16, 12, 34, 56, 0, time.UTC)

	// Plant a stale file in buildDir/clusterfuzz to verify it gets cleaned up.
	stalePath := filepath.Join(buildDir, "clusterfuzz", "stale.zip")
	if err := os.MkdirAll(filepath.Dir(stalePath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(stalePath, []byte("old"), 0o644); err != nil {
		t.Fatal(err)
	}

	mods := mockClusterFuzzModules{
		buildDir: buildDir,
		args:     build.Args{"build_clusterfuzz_bundle": json.RawMessage("true")},
		checkoutArtifacts: []build.CheckoutArtifact{
			{Name: "jiri_snapshot", Path: snapshotRel, Type: "xml"},
		},
	}

	uploads, err := clusterFuzzUploads(mods, "clusterfuzz/libfuzzer", fixedTime)
	if err != nil {
		t.Fatalf("clusterFuzzUploads failed: %v", err)
	}

	wantZipPath := filepath.Join(buildDir, "clusterfuzz", "fuchsia-20261116123456.zip")
	wantSrcmapPath := filepath.Join(buildDir, "clusterfuzz", "fuchsia-20261116123456.srcmap.json")
	want := []Upload{
		{
			Source:      wantZipPath,
			Destination: "clusterfuzz/libfuzzer/fuchsia-20261116123456.zip",
			Deduplicate: true,
		},
		{
			Source:      wantSrcmapPath,
			Destination: "clusterfuzz/libfuzzer/fuchsia-20261116123456.srcmap.json",
			Deduplicate: true,
		},
	}
	if diff := cmp.Diff(want, uploads); diff != "" {
		t.Fatalf("unexpected uploads (-want +got):\n%s", diff)
	}

	if _, err := os.Stat(stalePath); !os.IsNotExist(err) {
		t.Errorf("expected stale file %q to be removed", stalePath)
	}
	for _, p := range []string{wantZipPath, wantSrcmapPath} {
		if info, err := os.Stat(p); err != nil || info.Size() == 0 {
			t.Errorf("expected non-empty output file %q (err=%v)", p, err)
		}
	}
}
