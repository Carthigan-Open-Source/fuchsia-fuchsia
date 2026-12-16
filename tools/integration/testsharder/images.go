// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package testsharder

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"

	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/productbundle"
)

const (
	productBundlesManifest = "product_bundles.json"
)

// for testability
type FFXInterface interface {
	Run(context.Context, ...string) error
	GetPBArtifacts(context.Context, string, string) ([]string, error)
	Stop() error
}

var GetFFX = func(ctx context.Context, ffxPath, outputsDir string) (FFXInterface, error) {
	return ffxutil.NewFFXInstance(ctx, ffxPath, "", []string{}, "", nil, outputsDir, ffxutil.UseFFXLegacy)
}

// AddImageDeps selects and adds the subset of images needed by a shard to
// that shard's list of dependencies.
func AddImageDeps(ctx context.Context, s *Shard, buildDir string, pbPath, ffxPath string, useStaticBootloader bool) error {
	// Host-test only shards do not require any image deps because they are not running
	// against a Fuchsia target.
	if s.Env.Dimensions.DeviceType() == "" {
		return nil
	}
	// Legacy GCE test shards do not require image deps as the build creates a
	// compute image with all the deps baked in. Opt-in static bootloader GCE
	// shards netboot from product bundle boot and storage artifacts instead.
	if s.Env.Dimensions.DeviceType() == "GCE" {
		if !useStaticBootloader {
			return nil
		}
		return addGCEStaticBootloaderImageDeps(s, buildDir, pbPath)
	}

	// Add product bundle related artifacts.
	imageDeps := []string{productBundlesManifest}

	tmp, err := os.MkdirTemp("", "wt")
	if err != nil {
		return err
	}
	defer os.RemoveAll(tmp)

	ffxOutputsDir := filepath.Join(tmp, "ffx_outputs")
	ffx, err := GetFFX(ctx, ffxPath, ffxOutputsDir)
	if err != nil {
		return err
	}
	if ffx == nil {
		return fmt.Errorf("failed to initialize an ffx instance")
	}
	defer func() {
		if err := ffx.Stop(); err != nil {
			logger.Debugf(ctx, "failed to stop ffx: %s", err)
		}
	}()

	artifactsGroup := "flash"
	if s.Env.TargetsEmulator() {
		artifactsGroup = "emu"
	}
	artifacts, err := ffx.GetPBArtifacts(ctx, filepath.Join(buildDir, pbPath), artifactsGroup)
	if err != nil {
		return err
	}
	for _, a := range artifacts {
		imageDeps = append(imageDeps, filepath.Join(pbPath, a))
	}
	bootloaderArtifacts, err := ffx.GetPBArtifacts(ctx, filepath.Join(buildDir, pbPath), "bootloader")
	if err != nil {
		return err
	}
	for _, a := range bootloaderArtifacts {
		parts := strings.SplitN(a, ":", 2)
		if parts[0] == "firmware_efi-shell" {
			imageDeps = append(imageDeps, filepath.Join(pbPath, parts[1]))
		}
	}

	s.AddDeps(imageDeps)
	return nil
}

// addGCEStaticBootloaderImageDeps stages the Stage-2 boot and storage artifacts
// needed by a static-bootloader GCE shard, which boots a pre-created Stage-1
// loader VM and streams target artifacts over VPC HTTP from shard CAS inputs.
// Unused product bundle artifacts (bootloader_partitions, system_r, system_b,
// fvm.fastboot, and qemu-kernel) are excluded to keep CAS inputs minimal.
func addGCEStaticBootloaderImageDeps(s *Shard, buildDir, pbPath string) error {
	pb, err := productbundle.Load(filepath.Join(buildDir, pbPath))
	if err != nil {
		return err
	}

	// Include product_bundles.json (used by botanist to resolve pbPath from the
	// product bundle name) and <pbPath>/product_bundle.json (parsed to locate
	// the Stage-2 system_a artifacts).
	imageDeps := []string{
		productBundlesManifest,
		filepath.Join(pbPath, "product_bundle.json"),
	}

	// Prefer fxfs.sparse.blk (fxfs.fastboot) when present so we don't also pull
	// a redundant raw fxfs.blk image from legacy product bundles.
	var hasFxfsSparse bool
	for _, img := range pb.SystemA {
		if img.Type == "blk" && img.Name == "fxfs.fastboot" && img.Path != "" {
			hasFxfsSparse = true
			break
		}
	}

	var hasZBI bool
	for _, img := range pb.SystemA {
		if img.Path == "" {
			continue
		}
		switch {
		case img.Type == "zbi":
			// Required Stage-2 kernel and bootfs image streamed to the static
			// loader VM.
			hasZBI = true
		case img.Type == "vbmeta":
			// Optional verified-boot metadata provisioned alongside the ZBI.
		case img.Type == "blk" && img.Name == "fxfs.fastboot":
			// Preferred sparse Fxfs image streamed/unsparsed to target disk.
		case !hasFxfsSparse && img.Type == "fxfs-blk":
			// Fallback full Fxfs disk image for legacy product bundles lacking
			// fxfs.fastboot.
		default:
			continue
		}
		imageDeps = append(imageDeps, filepath.Join(pbPath, img.Path))
	}

	if !hasZBI {
		return fmt.Errorf("product bundle at %q does not contain a system_a ZBI image", filepath.Join(buildDir, pbPath))
	}

	s.AddDeps(imageDeps)
	return nil
}
