// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package fuzz

import (
	"archive/zip"
	"bytes"
	"debug/elf"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func makeFakeELFWithBuildID(t *testing.T, buildIDHex string) []byte {
	t.Helper()
	idBytes, err := hex.DecodeString(buildIDHex)
	if err != nil {
		t.Fatal(err)
	}

	var noteBuf bytes.Buffer
	_ = binary.Write(&noteBuf, binary.LittleEndian, uint32(4))            // namesz ("GNU\x00")
	_ = binary.Write(&noteBuf, binary.LittleEndian, uint32(len(idBytes))) // descsz
	_ = binary.Write(&noteBuf, binary.LittleEndian, uint32(3))            // NT_GNU_BUILD_ID
	noteBuf.WriteString("GNU\x00")
	noteBuf.Write(idBytes)
	noteBytes := noteBuf.Bytes()

	hdr := elf.Header64{
		Type:      uint16(elf.ET_DYN),
		Machine:   uint16(elf.EM_X86_64),
		Version:   uint32(elf.EV_CURRENT),
		Phoff:     64,
		Ehsize:    64,
		Phentsize: 56,
		Phnum:     1,
	}
	copy(hdr.Ident[:], []byte{
		0x7f, 'E', 'L', 'F',
		byte(elf.ELFCLASS64),
		byte(elf.ELFDATA2LSB),
		byte(elf.EV_CURRENT),
	})
	phdr := elf.Prog64{
		Type:   uint32(elf.PT_NOTE),
		Off:    64 + 56,
		Filesz: uint64(len(noteBytes)),
		Memsz:  uint64(len(noteBytes)),
		Align:  4,
	}

	var out bytes.Buffer
	if err := binary.Write(&out, binary.LittleEndian, &hdr); err != nil {
		t.Fatal(err)
	}
	if err := binary.Write(&out, binary.LittleEndian, &phdr); err != nil {
		t.Fatal(err)
	}
	out.Write(noteBytes)
	return out.Bytes()
}

func createFakeBuildDirForBundle(t *testing.T) string {
	t.Helper()
	buildDir := t.TempDir()

	// Product bundle with sparse fxfs image + unwanted blobs/ dir that should NOT be bundled.
	pbRel := filepath.Join("obj", "products", "core", "product_bundle")
	pbDir := filepath.Join(buildDir, pbRel)
	if err := os.MkdirAll(filepath.Join(pbDir, "system_a"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(pbDir, "blobs"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(pbDir, "blobs", "unwanted_blob"), []byte("ignore"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, f := range []string{"fuchsia.zbi", "fxfs.sparse.blk", "linux-x86-boot-shim.bin"} {
		if err := os.WriteFile(filepath.Join(pbDir, "system_a", f), []byte(f+"-data"), 0o644); err != nil {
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

	// Host tools + QEMU (including a non-x86 firmware file that should be filtered out).
	hostToolsDir := filepath.Join(buildDir, "host_x64")
	if err := os.MkdirAll(hostToolsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	qemuShareDir := filepath.Join(buildDir, "fake_qemu", "share", "qemu")
	qemuBinDir := filepath.Join(buildDir, "fake_qemu", "bin")
	if err := os.MkdirAll(qemuShareDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(qemuBinDir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(qemuBinDir, "qemu-system-x86_64"), []byte("qemu-bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(qemuShareDir, "bios-256k.bin"), []byte("bios"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(qemuShareDir, "edk2-aarch64-code.fd"), []byte("skip-me"), 0o644); err != nil {
		t.Fatal(err)
	}

	var toolEntries []bundleToolMetadata
	for _, name := range []string{"undercoat", "ffx", "ffx-fuzz", "fvm", "symbolizer", "zbi"} {
		rel := filepath.Join("host_x64", name)
		if err := os.WriteFile(filepath.Join(buildDir, rel), []byte(name), 0o755); err != nil {
			t.Fatal(err)
		}
		toolEntries = append(toolEntries, bundleToolMetadata{Name: name, Path: rel})
	}
	toolEntries = append(toolEntries, bundleToolMetadata{
		Name: "qemu-system-x86_64",
		Path: filepath.Join("fake_qemu", "bin", "qemu-system-x86_64"),
	})
	toolBytes, err := json.Marshal(toolEntries)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(buildDir, "tool_paths.json"), toolBytes, 0o644); err != nil {
		t.Fatal(err)
	}

	// tests.json with one fuzzer (referencing a package_manifest.json) and one non-fuzzer unit test.
	fuzzerPkgDir := filepath.Join(buildDir, "obj", "my-fuzzers")
	if err := os.MkdirAll(fuzzerPkgDir, 0o755); err != nil {
		t.Fatal(err)
	}
	fuzzerBinPath := filepath.Join(buildDir, "x64-asan-fuzzer", "target_fuzzer")
	if err := os.MkdirAll(filepath.Dir(fuzzerBinPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(fuzzerBinPath, makeFakeELFWithBuildID(t, "abcdef0123456789"), 0o755); err != nil {
		t.Fatal(err)
	}
	pkgManifestJSON := `{
  "version": "1",
  "package": {"name": "my-fuzzers", "version": "0"},
  "blobs": [
    {"path": "meta/", "source_path": "obj/my-fuzzers/meta.far"},
    {"path": "test/target_fuzzer", "source_path": "x64-asan-fuzzer/target_fuzzer"}
  ]
}`
	if err := os.WriteFile(filepath.Join(fuzzerPkgDir, "package_manifest.json"), []byte(pkgManifestJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	testsJSON := `[
  {
    "test": {
      "build_rule": "fuchsia_fuzzer_package",
      "package_url": "fuchsia-pkg://fuchsia.com/my-fuzzers#meta/target_fuzzer.cm",
      "package_manifests": ["obj/my-fuzzers/package_manifest.json"]
    }
  },
  {
    "test": {
      "build_rule": "fuchsia_unittest_package",
      "package_url": "fuchsia-pkg://fuchsia.com/other-tests#meta/unit_test.cm",
      "package_manifests": ["obj/other-tests/package_manifest.json"]
    }
  }
]`
	if err := os.WriteFile(filepath.Join(buildDir, "tests.json"), []byte(testsJSON), 0o644); err != nil {
		t.Fatal(err)
	}

	// Exported debug_symbols/debug_symbols.json with:
	// - fuzzer.debug (matching fuzzer package ELF build ID -> included)
	// - vdso.debug (Zircon vDSO -> included)
	// - unrelated.debug (non-fuzzer Fuchsia binary -> excluded)
	// - host.debug (Linux host binary -> excluded)
	debugDir := filepath.Join(buildDir, "debug_symbols")
	if err := os.MkdirAll(debugDir, 0o755); err != nil {
		t.Fatal(err)
	}
	for name, content := range map[string]string{
		"fuzzer.debug":    "dwarf",
		"vdso.debug":      "vdso-dwarf",
		"unrelated.debug": "non-fuzzer-dwarf",
		"host.debug":      "host-dwarf",
	} {
		if err := os.WriteFile(filepath.Join(debugDir, name), []byte(content), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	debugManifest := `[
  {"debug": "fuzzer.debug", "elf_build_id": "abcdef0123456789", "os": "fuchsia", "cpu": "x64"},
  {"debug": "vdso.debug", "elf_build_id": "fedcba9876543210", "os": "fuchsia", "cpu": "x64", "label": "//zircon/kernel/lib/userabi/vdso:libzircon(//build/toolchain/zircon:user.basic_x64-novariant-shared)"},
  {"debug": "unrelated.debug", "elf_build_id": "9999888877776666", "os": "fuchsia", "cpu": "x64", "label": "//src/starnix/kernel:starnix_kernel_bin"},
  {"debug": "host.debug", "elf_build_id": "1122334455667788", "os": "linux", "cpu": "x64"}
]`
	if err := os.WriteFile(filepath.Join(debugDir, "debug_symbols.json"), []byte(debugManifest), 0o644); err != nil {
		t.Fatal(err)
	}

	return buildDir
}

func unzipToDir(t *testing.T, zipPath, dstDir string) map[string]zip.FileHeader {
	t.Helper()
	zr, err := zip.OpenReader(zipPath)
	if err != nil {
		t.Fatalf("failed opening zip %q: %v", zipPath, err)
	}
	defer zr.Close()

	headers := make(map[string]zip.FileHeader)
	for _, f := range zr.File {
		headers[f.Name] = f.FileHeader
		outPath := filepath.Join(dstDir, filepath.FromSlash(f.Name))
		if err := os.MkdirAll(filepath.Dir(outPath), 0o755); err != nil {
			t.Fatal(err)
		}
		rc, err := f.Open()
		if err != nil {
			t.Fatal(err)
		}
		dst, err := os.OpenFile(outPath, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, f.Mode())
		if err != nil {
			rc.Close()
			t.Fatal(err)
		}
		if _, err := io.Copy(dst, rc); err != nil {
			dst.Close()
			rc.Close()
			t.Fatal(err)
		}
		dst.Close()
		rc.Close()
	}
	return headers
}

func TestWriteClusterFuzzBundleZipRoundTrip(t *testing.T) {
	buildDir := createFakeBuildDirForBundle(t)
	zipPath := filepath.Join(t.TempDir(), "fuchsia-20261116000000.zip")

	if err := WriteClusterFuzzBundleZip(buildDir, zipPath); err != nil {
		t.Fatalf("WriteClusterFuzzBundleZip failed: %v", err)
	}

	extractedDir := t.TempDir()
	headers := unzipToDir(t, zipPath, extractedDir)

	// Executable permissions must be preserved for undercoat, host tools, and qemu.
	for _, execEntry := range []string{
		"undercoat/undercoat",
		"tools/ffx",
		"tools/ffx-fuzz",
		"tools/fvm",
		"tools/symbolizer",
		"tools/zbi",
		"qemu/bin/qemu-system-x86_64",
	} {
		fh, ok := headers[execEntry]
		if !ok {
			t.Fatalf("missing expected archive entry %q", execEntry)
		}
		if fh.Mode()&0o111 == 0 {
			t.Errorf("expected executable mode on %q, got %v", execEntry, fh.Mode())
		}
	}

	// Verify filtered artifacts: blobs, non-x86 firmware, non-fuzzer Fuchsia
	// symbols, and Linux host symbols must be excluded.
	for _, unwanted := range []string{
		"product_bundle/blobs/unwanted_blob",
		"qemu/share/qemu/edk2-aarch64-code.fd",
		".build-id/99/99888877776666.debug",
		".build-id/11/22334455667788.debug",
	} {
		if _, exists := headers[unwanted]; exists {
			t.Errorf("unexpected entry %q present in bundle zip", unwanted)
		}
	}
	for _, wanted := range []string{
		"qemu/share/qemu/bios-256k.bin",
		".build-id/ab/cdef0123456789.debug",
		".build-id/fe/dcba9876543210.debug",
		"product_bundle/product_bundle.json",
		"product_bundle/system_a/fxfs.sparse.blk",
	} {
		if _, exists := headers[wanted]; !exists {
			t.Errorf("missing expected entry %q in bundle zip", wanted)
		}
	}

	// Verify NewClusterFuzzBuild loads the extracted archive seamlessly.
	t.Setenv(clusterFuzzBundleDirEnvVar, extractedDir)
	b, err := NewClusterFuzzBuild()
	if err != nil {
		t.Fatalf("NewClusterFuzzBuild on extracted zip failed: %v", err)
	}
	if got := b.ListFuzzers(); !reflect.DeepEqual(got, []string{"my-fuzzers/target_fuzzer"}) {
		t.Errorf("ListFuzzers() = %v, want [my-fuzzers/target_fuzzer]", got)
	}
}

func TestGenerateClusterFuzzSrcmap(t *testing.T) {
	snapshotPath := filepath.Join(t.TempDir(), "jiri.snapshot")
	xmlData := `<manifest version="1.1">
  <projects>
    <project name="fuchsia" path="." remote="https://fuchsia.googlesource.com/fuchsia" revision="1111111111111111111111111111111111111111"/>
    <project name="boringssl" path="third_party/boringssl/src" remote="https://fuchsia.googlesource.com/third_party/boringssl" revision="2222222222222222222222222222222222222222"/>
    <project name="integration" path="integration" remote="sso://turquoise-internal/integration" revision="3333333333333333333333333333333333333333"/>
  </projects>
</manifest>`
	if err := os.WriteFile(snapshotPath, []byte(xmlData), 0o600); err != nil {
		t.Fatal(err)
	}

	raw, err := GenerateClusterFuzzSrcmap(snapshotPath)
	if err != nil {
		t.Fatalf("GenerateClusterFuzzSrcmap failed: %v", err)
	}

	var got map[string]SrcmapEntry
	if err := json.Unmarshal(raw, &got); err != nil {
		t.Fatalf("failed unmarshaling srcmap: %v", err)
	}
	want := map[string]SrcmapEntry{
		"/": {
			Type: "git",
			URL:  "https://fuchsia.googlesource.com/fuchsia",
			Rev:  "1111111111111111111111111111111111111111",
		},
		"/third_party/boringssl/src": {
			Type: "git",
			URL:  "https://fuchsia.googlesource.com/third_party/boringssl",
			Rev:  "2222222222222222222222222222222222222222",
		},
	}
	if !reflect.DeepEqual(got, want) {
		t.Errorf("srcmap = %+v, want %+v", got, want)
	}
}
