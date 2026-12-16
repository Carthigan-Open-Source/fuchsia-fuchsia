// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package fuzz

import (
	"bytes"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"testing"
)

// TODO(https://fxbug.dev/42121948): somehow validate build layouts?

func newBaseBuild() *BaseBuild {
	return &BaseBuild{
		Fuzzers: make(map[string]*Fuzzer),
		Paths:   make(map[string]string),
	}
}

func TestLoadFuzzersFromMissingFile(t *testing.T) {
	build := newBaseBuild()

	filename := invalidPath
	build.Paths["tests.json"] = filename
	if err := build.LoadFuzzers(); err == nil {
		t.Fatalf("expected failure for %q", filename)
	}
}

func TestLoadFuzzersFromInvalidFile(t *testing.T) {
	build := newBaseBuild()

	filename := createTempfileWithContents(t, "not valid json", "json")
	defer os.Remove(filename)

	build.Paths["tests.json"] = filename
	if err := build.LoadFuzzers(); err == nil {
		t.Fatal("expected failure for invalid json")
	}
}

func TestLoadFuzzersFromEmptyFile(t *testing.T) {
	build := newBaseBuild()

	filename := createTempfileWithContents(t, "[]", "json")
	defer os.Remove(filename)

	build.Paths["tests.json"] = filename

	if err := build.LoadFuzzers(); err != nil {
		t.Fatalf("error loading empty fuzzers: %s", err)
	}

	if len(build.Fuzzers) != 0 {
		t.Errorf("expected 0, got %d", len(build.Fuzzers))
	}
}

func TestLoadFuzzersWithIncompleteMetadata(t *testing.T) {
	build := newBaseBuild()

	// Missing package_url
	data := `[{"test": {"build_rule": "fuchsia_fuzzer_package"}}]`
	filename := createTempfileWithContents(t, data, "json")
	defer os.Remove(filename)

	build.Paths["tests.json"] = filename

	if err := build.LoadFuzzers(); err == nil {
		t.Fatal("expected failure for missing package_url in metadata")
	}

	// Malformed package_url
	data = `[{"test": {"build_rule": "fuchsia_fuzzer_package", "package_url": "fuchsia-pkg://fuchsia.com/foo"}}]`
	filename = createTempfileWithContents(t, data, "json")
	defer os.Remove(filename)

	build.Paths["tests.json"] = filename

	if err := build.LoadFuzzers(); err == nil {
		t.Fatal("expected failure for malformed package_url in metadata")
	}
}

func TestFindToolPath(t *testing.T) {
	data := []byte(`[
  {
    "cpu": "x64",
    "label": "//build/tools/json_merge:json_merge(//build/toolchain:host_x64-novariant)",
    "name": "json_merge",
    "os": "linux",
    "path": "host_x64-novariant/json_merge"
  }
]`)

	buildDir := t.TempDir()
	if err := os.WriteFile(filepath.Join(buildDir, "tool_paths.json"), data, 0o600); err != nil {
		t.Fatalf("error writing tool paths file: %s", err)
	}

	toolPath, err := findToolPath(buildDir, "json_merge")
	expected := filepath.Join(buildDir, "host_x64-novariant/json_merge")
	if err != nil || toolPath != expected {
		t.Fatalf("error loading fuzzers: %s", err)
	}
}

func TestLoadFuzzers(t *testing.T) {
	build := newBaseBuild()

	testData := `[{
    "environments": [
      {
        "dimensions": {
          "device_type": "AEMU"
        },
        "is_emu": true
      }
    ],
    "test": {
      "build_rule": "fuchsia_fuzzer_package",
      "cpu": "x64",
      "label": "//examples/fuzzers:example-fuzzer_package(//build/toolchain/fuchsia:x64)",
      "log_settings": {
        "max_severity": "WARN"
      },
      "name": "fuchsia-pkg://fuchsia.com/example-fuzzers#meta/crash_fuzzer.cm",
      "os": "fuchsia",
      "package_label": "//examples/fuzzers:example-fuzzers_fuzzed(//build/toolchain/fuchsia:x64)",
      "package_manifests": [
        "obj/examples/fuzzers/example-fuzzer_package/package_manifest.json"
      ],
      "package_url": "fuchsia-pkg://fuchsia.com/example-fuzzers#meta/crash_fuzzer.cm",
      "runtime_deps": "gen/examples/fuzzers/crash_fuzzer_component_test.deps.json"
    }
  },
  {
    "environments": [
      {
        "dimensions": {
          "device_type": "AEMU"
        },
        "is_emu": true
      }
    ],
    "test": {
      "build_rule": "fuchsia_fuzzer_package",
      "cpu": "x64",
      "label": "//foo/fuzzers:foo-fuzzer_package(//build/toolchain/fuchsia:x64)",
      "log_settings": {
        "max_severity": "WARN"
      },
      "name": "fuchsia-pkg://fuchsia.com/foo-fuzzers#meta/crash_fuzzer.cm",
      "os": "fuchsia",
      "package_label": "//foo/fuzzers:foo-fuzzers_fuzzed(//build/toolchain/fuchsia:x64)",
      "package_manifests": [
        "obj/foo/fuzzers/foo-fuzzer_package/package_manifest.json"
      ],
      "package_url": "fuchsia-pkg://fuchsia.com/foo-fuzzers#meta/crash_fuzzer.cm",
      "runtime_deps": "gen/foo/fuzzers/crash_fuzzer_component_test.deps.json"
    }
  }]`

	testFilename := createTempfileWithContents(t, testData, "json")
	defer os.Remove(testFilename)

	build.Paths["tests.json"] = testFilename

	if err := build.LoadFuzzers(); err != nil {
		t.Fatalf("error loading fuzzers: %s", err)
	}

	if _, err := build.Fuzzer("example-fuzzers/crash_fuzzer"); err != nil {
		t.Fatalf("missing expected fuzzer")
	}

	fuzzers := build.ListFuzzers()
	if !reflect.DeepEqual(fuzzers, []string{"foo-fuzzers/crash_fuzzer"}) {
		t.Fatalf("incorrect fuzzer list: %v", fuzzers)
	}
}

func TestPath(t *testing.T) {
	build := newBaseBuild()

	if _, err := build.Path(""); err == nil {
		t.Fatalf("expected failure for empty build")
	}
	if _, err := build.Path("foo"); err == nil {
		t.Fatalf("expected failure for empty build")
	}

	build.Paths["foo"] = "foo-value"
	val, err := build.Path("foo")
	if err != nil {
		t.Fatalf("expected success but got: %s", err)
	}
	if len(val) < 1 || val[0] != "foo-value" {
		t.Fatalf("expected foo-value, got %q", val)
	}

	build.Paths["bar"] = "bar-value"
	build.Paths["baz"] = "baz-value"
	build.Paths["foo"] = "foo-value"
	val, err = build.Path("foo")
	if err != nil {
		t.Fatalf("expected success but got: %s", err)
	}
	if len(val) < 1 || val[0] != "foo-value" {
		t.Fatalf("expected foo-value, got %q", val)
	}

	val, err = build.Path("bar", "baz")
	if err != nil {
		t.Fatalf("expected success but got: %s", err)
	}
	if len(val) < 2 || val[0] != "bar-value" || val[1] != "baz-value" {
		t.Fatalf("unexpected value, got %q", val)
	}
}

func TestSymbolize(t *testing.T) {
	// Enable subprocess mocking
	ExecCommand = mockCommand
	defer func() { ExecCommand = exec.Command }()

	build := newBaseBuild()
	build.Paths["symbolizer"] = "symbolizer"

	// TODO(https://fxbug.dev/42121948): more realistic test data
	inputData := "[1234.5][klog] INFO: {{{0x41}}}"
	expectedOutput := "wow.c:1\n"
	src := io.NopCloser(bytes.NewBufferString(inputData))
	var dst bytes.Buffer
	if err := build.Symbolize(src, &dst); err != nil {
		t.Fatalf("error during symbolization: %s", err)
	}

	if dst.String() != expectedOutput {
		t.Fatalf("unexpected symbolizer output: %q", dst.String())
	}
}

func TestStripLogPrefix(t *testing.T) {
	testCases := []string{
		"something",
		"[klog] INFO: something",
		"[1234][5678][9][klog] INFO: something",
		"[1234][klog] INFO: something",
		"[1234.5][klog] INFO: something",
	}

	want := "something"

	for _, input := range testCases {
		if got := stripLogPrefix(input); got != want {
			t.Fatalf("unexpected log prefix stripping result for %q: got %q, want %q",
				input, got, want)
		}
	}
}

func TestResolveProductBundleImages(t *testing.T) {
	buildDir := t.TempDir()
	pbRelDir := filepath.Join("obj", "products", "minimal", "product_bundle")
	pbDir := filepath.Join(buildDir, pbRelDir)
	if err := os.MkdirAll(pbDir, 0o755); err != nil {
		t.Fatalf("error creating product bundle dir: %s", err)
	}

	pbManifest := `[
  {
    "name": "minimal.x64",
    "path": "obj/products/minimal/product_bundle"
  }
]`
	if err := os.WriteFile(filepath.Join(buildDir, "product_bundles.json"), []byte(pbManifest), 0o600); err != nil {
		t.Fatalf("error writing product_bundles.json: %s", err)
	}

	pbJSON := `{
  "version": "2",
  "product_name": "minimal.x64",
  "product_version": "unversioned",
  "partitions": {
    "hardware_revision": "x64"
  },
  "sdk_version": "1.0",
  "system_a": [
    {
      "type": "blk",
      "name": "fxfs.fastboot",
      "path": "system_a/fxfs.sparse.blk"
    },
    {
      "type": "zbi",
      "name": "zircon-a",
      "path": "system_a/fuchsia.zbi"
    },
    {
      "type": "kernel",
      "name": "qemu-kernel",
      "path": "system_a/linux-x86-boot-shim.bin"
    }
  ]
}`
	if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), []byte(pbJSON), 0o600); err != nil {
		t.Fatalf("error writing product_bundle.json: %s", err)
	}

	zbi, blk, kernel, err := resolveProductBundleImages(buildDir, "minimal", "x64")
	if err != nil {
		t.Fatalf("resolveProductBundleImages failed: %s", err)
	}
	if want := filepath.Join(pbDir, "system_a", "fuchsia.zbi"); zbi != want {
		t.Errorf("got zbi %q, want %q", zbi, want)
	}
	if want := filepath.Join(pbDir, "system_a", "fxfs.sparse.blk"); blk != want {
		t.Errorf("got blk %q, want %q", blk, want)
	}
	if want := filepath.Join(pbDir, "system_a", "linux-x86-boot-shim.bin"); kernel != want {
		t.Errorf("got kernel %q, want %q", kernel, want)
	}

	if _, _, _, err := resolveProductBundleImages(buildDir, "nonexistent", "x64"); err == nil {
		t.Errorf("expected error for nonexistent product bundle name, got nil")
	}
}

func TestNewClusterFuzzBuild(t *testing.T) {
	bundleDir := t.TempDir()
	pbDir := filepath.Join(bundleDir, "product_bundle")
	if err := os.MkdirAll(pbDir, 0o755); err != nil {
		t.Fatalf("error creating product_bundle dir: %s", err)
	}

	pbJSON := `{
  "version": "2",
  "product_name": "core.x64",
  "product_version": "unversioned",
  "partitions": {
    "hardware_revision": "x64"
  },
  "sdk_version": "1.0",
  "system_a": [
    {
      "type": "blk",
      "name": "fxfs.fastboot",
      "path": "system_a/fxfs.sparse.blk"
    },
    {
      "type": "zbi",
      "name": "zircon-a",
      "path": "system_a/fuchsia.zbi"
    },
    {
      "type": "kernel",
      "name": "qemu-kernel",
      "path": "system_a/linux-x86-boot-shim.bin"
    }
  ]
}`
	if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), []byte(pbJSON), 0o600); err != nil {
		t.Fatalf("error writing product_bundle.json: %s", err)
	}

	testsJSON := `[{
    "test": {
      "build_rule": "fuchsia_fuzzer_package",
      "package_url": "fuchsia-pkg://fuchsia.com/foo-fuzzers#meta/bar_fuzzer.cm"
    }
  }]`
	if err := os.WriteFile(filepath.Join(bundleDir, "tests.json"), []byte(testsJSON), 0o600); err != nil {
		t.Fatalf("error writing tests.json: %s", err)
	}

	t.Setenv(clusterFuzzBundleDirEnvVar, bundleDir)
	b, err := NewBuildFromEnvironment()
	if err != nil {
		t.Fatalf("NewBuildFromEnvironment failed: %s", err)
	}

	wantPaths := map[string]string{
		"zbi":        filepath.Join(pbDir, "system_a", "fuchsia.zbi"),
		"blk":        filepath.Join(pbDir, "system_a", "fxfs.sparse.blk"),
		"kernel":     filepath.Join(pbDir, "system_a", "linux-x86-boot-shim.bin"),
		"fvm":        filepath.Join(bundleDir, "tools", "fvm"),
		"zbitool":    filepath.Join(bundleDir, "tools", "zbi"),
		"symbolizer": filepath.Join(bundleDir, "tools", "symbolizer"),
		"ffx":        filepath.Join(bundleDir, "tools", "ffx"),
		"qemu":       filepath.Join(bundleDir, "qemu", "bin", "qemu-system-x86_64"),
		"tests.json": filepath.Join(bundleDir, "tests.json"),
	}
	for k, want := range wantPaths {
		got, err := b.Path(k)
		if err != nil {
			t.Fatalf("b.Path(%q) failed: %s", k, err)
		}
		if got[0] != want {
			t.Errorf("b.Path(%q) = %q, want %q", k, got[0], want)
		}
	}

	if got := b.ListFuzzers(); !reflect.DeepEqual(got, []string{"foo-fuzzers/bar_fuzzer"}) {
		t.Errorf("ListFuzzers() = %v, want [foo-fuzzers/bar_fuzzer]", got)
	}
}
