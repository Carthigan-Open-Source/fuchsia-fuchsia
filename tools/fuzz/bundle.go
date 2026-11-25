// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package fuzz

import (
	"archive/zip"
	"encoding/hex"
	"encoding/json"
	"encoding/xml"
	"fmt"
	"io"
	"io/fs"
	"os"
	"path"
	"path/filepath"
	"regexp"
	"runtime"
	"strings"
	"time"

	"go.fuchsia.dev/fuchsia/tools/debug/elflib"
)

var (
	buildIDPathRegex = regexp.MustCompile(`(?:^|/)\.build-id/([0-9a-f]{2})/([0-9a-f]+)\.debug$`)
	bundledHostTools = []struct {
		name        string
		archivePath string
	}{
		{name: "undercoat", archivePath: bundleUndercoatRelPath},
		{name: "ffx", archivePath: path.Join(bundleToolsDir, "ffx")},
		{name: "ffx-fuzz", archivePath: path.Join(bundleToolsDir, "ffx-fuzz")},
		{name: "fvm", archivePath: path.Join(bundleToolsDir, "fvm")},
		{name: "symbolizer", archivePath: path.Join(bundleToolsDir, "symbolizer")},
		{name: "zbi", archivePath: path.Join(bundleToolsDir, "zbi")},
	}
	nonX86QemuFirmwarePrefixes = []string{
		"edk2-aarch64-",
		"edk2-arm-",
		"edk2-riscv-",
		"edk2-loongarch64-",
	}
)

type zipBundleWriter struct {
	zw *zip.Writer
}

func (w *zipBundleWriter) addFile(archivePath, hostPath string, mode fs.FileMode) error {
	src, err := os.Open(hostPath)
	if err != nil {
		return fmt.Errorf("failed to open %q for %q: %w", hostPath, archivePath, err)
	}
	defer src.Close()

	info, err := src.Stat()
	if err != nil {
		return fmt.Errorf("failed to stat %q: %w", hostPath, err)
	}
	fh, err := zip.FileInfoHeader(info)
	if err != nil {
		return fmt.Errorf("failed to build zip header for %q: %w", hostPath, err)
	}
	fh.Name = path.Clean(filepath.ToSlash(archivePath))
	fh.Method = zip.Deflate
	fh.SetMode(mode)

	dst, err := w.zw.CreateHeader(fh)
	if err != nil {
		return fmt.Errorf("failed to create zip entry %q: %w", fh.Name, err)
	}
	if _, err := io.Copy(dst, src); err != nil {
		return fmt.Errorf("failed to copy %q into zip entry %q: %w", hostPath, fh.Name, err)
	}
	return nil
}

func (w *zipBundleWriter) addBytes(archivePath string, data []byte, mode fs.FileMode) error {
	fh := &zip.FileHeader{
		Name:     path.Clean(filepath.ToSlash(archivePath)),
		Method:   zip.Deflate,
		Modified: time.Date(2020, 1, 1, 0, 0, 0, 0, time.UTC),
	}
	fh.SetMode(mode)

	dst, err := w.zw.CreateHeader(fh)
	if err != nil {
		return fmt.Errorf("failed to create zip entry %q: %w", fh.Name, err)
	}
	if _, err := dst.Write(data); err != nil {
		return fmt.Errorf("failed writing zip entry %q: %w", fh.Name, err)
	}
	return nil
}

// WriteClusterFuzzBundleZip packages a standalone ClusterFuzz Fuchsia build
// archive from buildDir directly into zipPath.
func WriteClusterFuzzBundleZip(buildDir, zipPath string) (returnErr error) {
	if err := os.MkdirAll(filepath.Dir(zipPath), 0o755); err != nil {
		return fmt.Errorf("failed to create bundle output directory: %w", err)
	}
	outFile, err := os.OpenFile(zipPath, os.O_CREATE|os.O_TRUNC|os.O_WRONLY, 0o644)
	if err != nil {
		return fmt.Errorf("failed to create bundle archive %q: %w", zipPath, err)
	}
	defer func() {
		closeErr := outFile.Close()
		if returnErr == nil && closeErr != nil {
			returnErr = closeErr
		}
		if returnErr != nil {
			os.Remove(zipPath)
		}
	}()

	zw := zip.NewWriter(outFile)
	if err := populateClusterFuzzBundle(buildDir, &zipBundleWriter{zw: zw}); err != nil {
		zw.Close()
		return err
	}
	return zw.Close()
}

type bundleToolMetadata struct {
	Name string `json:"name"`
	Path string `json:"path"`
	OS   string `json:"os"`
	CPU  string `json:"cpu"`
}

func loadHostToolsMap(buildDir, hostOS, hostCPU string) (map[string]string, error) {
	jsonPath := filepath.Join(buildDir, "tool_paths.json")
	data, err := os.ReadFile(jsonPath)
	if err != nil {
		return nil, fmt.Errorf("failed to read %q: %w", jsonPath, err)
	}
	var list []bundleToolMetadata
	if err := json.Unmarshal(data, &list); err != nil {
		return nil, fmt.Errorf("failed to parse %q: %w", jsonPath, err)
	}
	tools := make(map[string]string)
	for _, entry := range list {
		if entry.OS != "" && entry.OS != hostOS {
			continue
		}
		if entry.CPU != "" && entry.CPU != hostCPU {
			continue
		}
		if _, exists := tools[entry.Name]; !exists {
			p := entry.Path
			if !filepath.IsAbs(p) {
				p = filepath.Join(buildDir, p)
			}
			tools[entry.Name] = p
		}
	}
	return tools, nil
}

func configuredProductAndBoard(buildDir string) (string, string) {
	argsPath := filepath.Join(buildDir, "args.json")
	data, err := os.ReadFile(argsPath)
	if err != nil {
		return "", ""
	}
	var raw map[string]json.RawMessage
	if err := json.Unmarshal(data, &raw); err != nil {
		return "", ""
	}
	var product, board string
	if v, ok := raw["build_info_product"]; ok {
		_ = json.Unmarshal(v, &product)
	}
	if v, ok := raw["build_info_board"]; ok {
		_ = json.Unmarshal(v, &board)
	}
	return product, board
}

func populateClusterFuzzBundle(buildDir string, w *zipBundleWriter) error {
	absBuildDir, err := filepath.Abs(buildDir)
	if err != nil {
		return fmt.Errorf("failed to resolve build directory %q: %w", buildDir, err)
	}
	buildDir = absBuildDir

	hostOS, ok := Platforms[runtime.GOOS]
	if !ok {
		return fmt.Errorf("unsupported host OS %q", runtime.GOOS)
	}
	hostCPU, ok := map[string]string{"amd64": "x64", "arm64": "arm64"}[runtime.GOARCH]
	if !ok {
		return fmt.Errorf("unsupported host architecture %q", runtime.GOARCH)
	}

	// 1. Resolve product bundle and stage product_bundle.json + system_a boot images.
	product, board := configuredProductAndBoard(buildDir)
	pbDir, err := findProductBundleDir(buildDir, product, board)
	if err != nil && (product != "" || board != "") {
		pbDir, err = findProductBundleDir(buildDir, "", "")
	}
	if err != nil {
		return err
	}
	zbiPath, blkPath, kernelPath, pb, err := resolveProductBundleDirImages(pbDir)
	if err != nil {
		return err
	}

	arch := pb.Partitions.HardwareRevision
	if arch == "" {
		arch = "x64"
	}
	archInfo, ok := Archs[arch]
	if !ok {
		return fmt.Errorf("unsupported product bundle hardware_revision %q", arch)
	}

	if err := w.addFile(path.Join(bundleProductBundleDir, "product_bundle.json"), filepath.Join(pbDir, "product_bundle.json"), 0o644); err != nil {
		return err
	}
	addedPBFiles := make(map[string]bool)
	for _, imgPath := range []string{zbiPath, blkPath, kernelPath} {
		relPath, err := filepath.Rel(pbDir, imgPath)
		if err != nil || strings.HasPrefix(relPath, "..") {
			return fmt.Errorf("product bundle image %q is outside %q", imgPath, pbDir)
		}
		archivePath := path.Join(bundleProductBundleDir, filepath.ToSlash(relPath))
		if addedPBFiles[archivePath] {
			continue
		}
		addedPBFiles[archivePath] = true
		if err := w.addFile(archivePath, imgPath, 0o644); err != nil {
			return err
		}
	}

	// 2. Stage host tools and QEMU.
	toolsMap, err := loadHostToolsMap(buildDir, hostOS, hostCPU)
	if err != nil {
		return err
	}
	for _, tool := range bundledHostTools {
		toolPath, found := toolsMap[tool.name]
		if !found {
			return fmt.Errorf("required host tool %q not found in tool_paths.json", tool.name)
		}
		if err := w.addFile(tool.archivePath, toolPath, 0o755); err != nil {
			return err
		}
	}

	qemuBinPath, found := toolsMap[archInfo.Binary]
	if !found || !fileExists(qemuBinPath) {
		candidate := filepath.Join(buildDir, "..", "..", "prebuilt", "third_party", "qemu", hostOS+"-"+hostCPU, "bin", archInfo.Binary)
		if fileExists(candidate) {
			qemuBinPath = candidate
		} else if !found {
			return fmt.Errorf("required QEMU binary %q not found in tool_paths.json", archInfo.Binary)
		}
	}
	if err := w.addFile(path.Join(bundleQemuDir, "bin", archInfo.Binary), qemuBinPath, 0o755); err != nil {
		return err
	}

	qemuRoot := filepath.Dir(filepath.Dir(qemuBinPath))
	qemuShareDir := filepath.Join(qemuRoot, "share", "qemu")
	if info, err := os.Stat(qemuShareDir); err == nil && info.IsDir() {
		err := filepath.WalkDir(qemuShareDir, func(p string, d fs.DirEntry, walkErr error) error {
			if walkErr != nil {
				return walkErr
			}
			if d.IsDir() {
				return nil
			}
			if arch == "x64" {
				base := d.Name()
				for _, prefix := range nonX86QemuFirmwarePrefixes {
					if strings.HasPrefix(base, prefix) {
						return nil
					}
				}
			}
			rel, err := filepath.Rel(qemuRoot, p)
			if err != nil {
				return err
			}
			return w.addFile(path.Join(bundleQemuDir, filepath.ToSlash(rel)), p, 0o644)
		})
		if err != nil {
			return fmt.Errorf("failed staging QEMU share files from %q: %w", qemuShareDir, err)
		}
	}

	// 3. Filter tests.json to fuchsia_fuzzer_package entries and collect ELF
	// build IDs from their package manifests so non-fuzzer system/test debug
	// symbols do not bloat the ClusterFuzz archive.
	filteredTestsJSON, fuzzerManifests, err := filterFuzzerTestsJSON(filepath.Join(buildDir, "tests.json"))
	if err != nil {
		return err
	}
	if err := w.addBytes(bundleTestsJSON, filteredTestsJSON, 0o644); err != nil {
		return err
	}

	allowedBuildIDs, err := collectFuzzerPackageBuildIDs(buildDir, fuzzerManifests)
	if err != nil {
		return err
	}

	// 4. Stage Fuchsia target debug symbols for fuzzer packages (+ Zircon vDSO).
	if err := stageBundleDebugSymbols(buildDir, allowedBuildIDs, w); err != nil {
		return err
	}

	return nil
}

func filterFuzzerTestsJSON(testsJSONPath string) ([]byte, []string, error) {
	data, err := os.ReadFile(testsJSONPath)
	if err != nil {
		return nil, nil, fmt.Errorf("failed to read %q: %w", testsJSONPath, err)
	}
	var rawEntries []json.RawMessage
	if err := json.Unmarshal(data, &rawEntries); err != nil {
		return nil, nil, fmt.Errorf("failed to parse %q: %w", testsJSONPath, err)
	}

	var filtered []json.RawMessage
	seenManifests := make(map[string]bool)
	var manifestPaths []string
	for _, raw := range rawEntries {
		var entry testEntry
		if err := json.Unmarshal(raw, &entry); err != nil {
			return nil, nil, fmt.Errorf("failed to parse test entry in %q: %w", testsJSONPath, err)
		}
		if entry.Test.BuildRule == "fuchsia_fuzzer_package" {
			filtered = append(filtered, raw)
			for _, pm := range entry.Test.PackageManifests {
				if pm != "" && !seenManifests[pm] {
					seenManifests[pm] = true
					manifestPaths = append(manifestPaths, pm)
				}
			}
		}
	}
	if len(filtered) == 0 {
		return nil, nil, fmt.Errorf("no fuchsia_fuzzer_package entries found in %q", testsJSONPath)
	}
	out, err := json.MarshalIndent(filtered, "", "  ")
	if err != nil {
		return nil, nil, err
	}
	return append(out, '\n'), manifestPaths, nil
}

type bundlePackageManifest struct {
	Blobs []struct {
		Path       string `json:"path"`
		SourcePath string `json:"source_path"`
	} `json:"blobs"`
	Subpackages []struct {
		ManifestPath string `json:"manifest_path"`
	} `json:"subpackages"`
	BlobSourcesRelative string `json:"blob_sources_relative"`
}

func collectFuzzerPackageBuildIDs(buildDir string, manifestPaths []string) (map[string]bool, error) {
	if len(manifestPaths) == 0 {
		return nil, nil
	}
	visitedManifests := make(map[string]bool)
	seenBlobs := make(map[string]bool)
	buildIDs := make(map[string]bool)

	var walkManifest func(string) error
	walkManifest = func(manifestPath string) error {
		if !filepath.IsAbs(manifestPath) {
			manifestPath = filepath.Join(buildDir, manifestPath)
		}
		manifestPath = filepath.Clean(manifestPath)
		if visitedManifests[manifestPath] {
			return nil
		}
		visitedManifests[manifestPath] = true

		data, err := os.ReadFile(manifestPath)
		if err != nil {
			if os.IsNotExist(err) {
				return nil
			}
			return fmt.Errorf("failed to read fuzzer package manifest %q: %w", manifestPath, err)
		}
		var pm bundlePackageManifest
		if err := json.Unmarshal(data, &pm); err != nil {
			return fmt.Errorf("failed to parse fuzzer package manifest %q: %w", manifestPath, err)
		}

		baseDir := buildDir
		if pm.BlobSourcesRelative == "file" {
			baseDir = filepath.Dir(manifestPath)
		}

		for _, blob := range pm.Blobs {
			if blob.SourcePath == "" || blob.Path == "meta/" {
				continue
			}
			srcPath := blob.SourcePath
			if !filepath.IsAbs(srcPath) {
				srcPath = filepath.Join(baseDir, srcPath)
			}
			srcPath = filepath.Clean(srcPath)
			if seenBlobs[srcPath] {
				continue
			}
			seenBlobs[srcPath] = true

			f, err := os.Open(srcPath)
			if err != nil {
				if os.IsNotExist(err) {
					continue
				}
				return fmt.Errorf("failed opening fuzzer package blob %q: %w", srcPath, err)
			}
			ids, err := elflib.GetBuildIDs(srcPath, f)
			f.Close()
			if err != nil {
				continue
			}
			for _, id := range ids {
				if len(id) >= 2 {
					buildIDs[strings.ToLower(hex.EncodeToString(id))] = true
				}
			}
		}

		for _, sub := range pm.Subpackages {
			if sub.ManifestPath == "" {
				continue
			}
			subPath := sub.ManifestPath
			if !filepath.IsAbs(subPath) {
				subPath = filepath.Join(baseDir, subPath)
			}
			if err := walkManifest(subPath); err != nil {
				return err
			}
		}
		return nil
	}

	for _, mp := range manifestPaths {
		if err := walkManifest(mp); err != nil {
			return nil, err
		}
	}
	if len(buildIDs) == 0 {
		return nil, fmt.Errorf("no fuzzer ELF binaries found across %d package manifests in %q", len(manifestPaths), buildDir)
	}
	return buildIDs, nil
}

type debugSymbolManifestEntry struct {
	Debug       string `json:"debug"`
	BuildID     string `json:"elf_build_id"`
	BuildIDFile string `json:"elf_build_id_file"`
	OS          string `json:"os"`
	Label       string `json:"label"`
	Manifest    string `json:"manifest"`
}

func stageBundleDebugSymbols(buildDir string, allowedBuildIDs map[string]bool, w *zipBundleWriter) error {
	exportedDir := filepath.Join(buildDir, "debug_symbols")
	exportedManifest := filepath.Join(exportedDir, "debug_symbols.json")

	var entries []debugSymbolManifestEntry
	baseDir := buildDir
	strict := false
	if fileExists(exportedManifest) {
		baseDir = exportedDir
		strict = true
		loaded, err := loadDebugSymbolManifest(exportedManifest, buildDir, strict, make(map[string]bool))
		if err != nil {
			return err
		}
		entries = loaded
	} else {
		rootManifest := filepath.Join(buildDir, "debug_symbols.json")
		loaded, err := loadDebugSymbolManifest(rootManifest, buildDir, false, make(map[string]bool))
		if err != nil {
			return err
		}
		entries = loaded
	}

	seenIDs := make(map[string]bool)
	stagedCount := 0
	for _, entry := range entries {
		if entry.OS != "" && entry.OS != "fuchsia" {
			continue
		}
		if entry.Debug == "" {
			continue
		}
		debugPath := entry.Debug
		if !filepath.IsAbs(debugPath) {
			debugPath = filepath.Join(baseDir, debugPath)
		}
		if !fileExists(debugPath) {
			if strict {
				return fmt.Errorf("exported debug symbol file %q does not exist", debugPath)
			}
			continue
		}

		id, err := resolveDebugEntryBuildID(entry, buildDir, debugPath)
		if err != nil {
			if strict {
				return err
			}
			continue
		}
		if allowedBuildIDs != nil && !allowedBuildIDs[id] && !strings.HasPrefix(entry.Label, "//zircon/kernel/lib/userabi/vdso:") {
			continue
		}
		if len(id) < 4 || seenIDs[id] {
			continue
		}
		seenIDs[id] = true

		archivePath := path.Join(bundleBuildIDDir, id[:2], id[2:]+".debug")
		if err := w.addFile(archivePath, debugPath, 0o644); err != nil {
			return err
		}
		stagedCount++
	}
	if stagedCount == 0 {
		return fmt.Errorf("no Fuchsia debug symbols found for build directory %q", buildDir)
	}
	return nil
}

func loadDebugSymbolManifest(manifestPath, buildDir string, strict bool, visited map[string]bool) ([]debugSymbolManifestEntry, error) {
	cleanPath := filepath.Clean(manifestPath)
	if visited[cleanPath] {
		return nil, nil
	}
	visited[cleanPath] = true

	data, err := os.ReadFile(cleanPath)
	if err != nil {
		if !strict && os.IsNotExist(err) {
			return nil, nil
		}
		return nil, fmt.Errorf("failed to read debug symbol manifest %q: %w", cleanPath, err)
	}
	var raw []debugSymbolManifestEntry
	if err := json.Unmarshal(data, &raw); err != nil {
		return nil, fmt.Errorf("failed to parse debug symbol manifest %q: %w", cleanPath, err)
	}

	var result []debugSymbolManifestEntry
	for _, entry := range raw {
		if entry.Manifest != "" {
			subPath := entry.Manifest
			if !filepath.IsAbs(subPath) {
				subPath = filepath.Join(buildDir, subPath)
			}
			subEntries, err := loadDebugSymbolManifest(subPath, buildDir, strict, visited)
			if err != nil {
				return nil, err
			}
			result = append(result, subEntries...)
			continue
		}
		result = append(result, entry)
	}
	return result, nil
}

func resolveDebugEntryBuildID(entry debugSymbolManifestEntry, buildDir, debugPath string) (string, error) {
	if id := strings.TrimSpace(entry.BuildID); id != "" {
		return strings.ToLower(id), nil
	}
	if entry.BuildIDFile != "" {
		stampPath := entry.BuildIDFile
		if !filepath.IsAbs(stampPath) {
			stampPath = filepath.Join(buildDir, stampPath)
		}
		data, err := os.ReadFile(stampPath)
		if err != nil {
			return "", fmt.Errorf("failed to read build-id file %q: %w", stampPath, err)
		}
		if id := strings.TrimSpace(string(data)); id != "" {
			return strings.ToLower(id), nil
		}
	}
	if m := buildIDPathRegex.FindStringSubmatch(filepath.ToSlash(debugPath)); m != nil {
		return m[1] + m[2], nil
	}

	f, err := os.Open(debugPath)
	if err != nil {
		return "", err
	}
	defer f.Close()
	ids, err := elflib.GetBuildIDs(debugPath, f)
	if err != nil || len(ids) == 0 || len(ids[0]) == 0 {
		return "", fmt.Errorf("unable to determine ELF build ID for %q", debugPath)
	}
	return hex.EncodeToString(ids[0]), nil
}

// SrcmapEntry describes a single git repository checkout in a ClusterFuzz
// .srcmap.json manifest.
type SrcmapEntry struct {
	Type string `json:"type"`
	URL  string `json:"url"`
	Rev  string `json:"rev"`
}

type jiriManifestXML struct {
	Projects []jiriProjectXML `xml:"projects>project"`
}

type jiriProjectXML struct {
	Path     string `xml:"path,attr"`
	Remote   string `xml:"remote,attr"`
	Revision string `xml:"revision,attr"`
}

// GenerateClusterFuzzSrcmap parses a Jiri snapshot XML file
// (//.jiri_root/update_history/latest) and emits a ClusterFuzz .srcmap.json
// payload mapping checkout paths to public HTTPS git remotes and revisions.
func GenerateClusterFuzzSrcmap(jiriSnapshotPath string) ([]byte, error) {
	data, err := os.ReadFile(jiriSnapshotPath)
	if err != nil {
		return nil, fmt.Errorf("failed to read jiri snapshot %q: %w", jiriSnapshotPath, err)
	}
	var manifest jiriManifestXML
	if err := xml.Unmarshal(data, &manifest); err != nil {
		return nil, fmt.Errorf("failed to parse jiri snapshot XML %q: %w", jiriSnapshotPath, err)
	}

	entries := make(map[string]SrcmapEntry)
	for _, proj := range manifest.Projects {
		if !strings.HasPrefix(proj.Remote, "https://") || proj.Revision == "" {
			continue
		}
		mountPath := "/"
		if proj.Path != "" && proj.Path != "." {
			mountPath = "/" + strings.TrimPrefix(filepath.ToSlash(proj.Path), "/")
		}
		entries[mountPath] = SrcmapEntry{
			Type: "git",
			URL:  proj.Remote,
			Rev:  proj.Revision,
		}
	}
	if _, ok := entries["/"]; !ok {
		return nil, fmt.Errorf("jiri snapshot %q did not contain a root https:// project", jiriSnapshotPath)
	}

	out, err := json.MarshalIndent(entries, "", "  ")
	if err != nil {
		return nil, err
	}
	return append(out, '\n'), nil
}

// WriteClusterFuzzSrcmap writes the ClusterFuzz .srcmap.json generated from
// jiriSnapshotPath to outPath.
func WriteClusterFuzzSrcmap(jiriSnapshotPath, outPath string) error {
	data, err := GenerateClusterFuzzSrcmap(jiriSnapshotPath)
	if err != nil {
		return err
	}
	if err := os.MkdirAll(filepath.Dir(outPath), 0o755); err != nil {
		return err
	}
	return os.WriteFile(outPath, data, 0o644)
}
