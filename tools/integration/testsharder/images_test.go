// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package testsharder

import (
	"context"
	"encoding/json"
	"os"
	"path/filepath"
	"sort"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/productbundle"
)

type mockFFX struct {
	ffxutil.MockFFXInstance
}

func (m *mockFFX) GetPBArtifacts(ctx context.Context, pbPath, group string) ([]string, error) {
	var artifacts []string
	if group == "bootloader" {
		if strings.Contains(pbPath, "efi") {
			artifacts = append(artifacts, "firmware_efi-shell:efi")
		}
	} else {
		artifacts = append(artifacts, "zbi")
		if group == "emu" {
			artifacts = append(artifacts, "qemu-kernel")
		}
	}
	return artifacts, nil
}

func defaultProductBundleJSON(t *testing.T, overrides productbundle.ProductBundle) string {
	t.Helper()
	if overrides.Version == "" {
		overrides.Version = "2"
	}
	if overrides.ProductName == "" {
		overrides.ProductName = "core"
	}
	if overrides.ProductVersion == "" {
		overrides.ProductVersion = "1.0.0"
	}
	if overrides.SdkVersion == "" {
		overrides.SdkVersion = "1.0.0"
	}
	if overrides.Partitions.HardwareRevision == "" {
		overrides.Partitions = productbundle.PartitionsConfig{
			HardwareRevision: "x64",
			BootstrapPartitions: []productbundle.BootstrapPartition{
				{Name: "bootstrap", Image: "partitions/bootstrap.bin"},
			},
			BootloaderPartitions: []productbundle.BootloaderPartition{
				{Type: "esp", Name: "fuchsia-esp", Image: "partitions/fuchsia.esp.blk"},
			},
			UnlockCredentials: []string{"partitions/unlock.cred"},
		}
	}
	if overrides.SystemB == nil {
		overrides.SystemB = []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-b", Path: "system_b/fuchsia.zbi"},
		}
	}
	if overrides.SystemR == nil {
		overrides.SystemR = []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-r", Path: "system_r/zedboot.zbi"},
			{Type: "vbmeta", Name: "zircon-r", Path: "system_r/zedboot.vbmeta"},
		}
	}
	raw, err := json.Marshal(overrides)
	if err != nil {
		t.Fatalf("failed to marshal product bundle: %v", err)
	}
	return string(raw)
}

func TestAddImageDeps(t *testing.T) {
	defaultDeps := func(pbPath string, emu bool) []string {
		deps := []string{"product_bundles.json"}
		if pbPath == "" {
			pbPath = "obj/build/images/fuchsia/product_bundle"
		}
		deps = append(deps, filepath.Join(pbPath, "zbi"))
		if emu {
			deps = append(deps, filepath.Join(pbPath, "qemu-kernel"))
		}
		return deps
	}
	corePB := defaultProductBundleJSON(t, productbundle.ProductBundle{
		SystemA: []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "system_a/fuchsia.zbi"},
			{Type: "vbmeta", Name: "zircon-a", Path: "system_a/fuchsia.vbmeta"},
			{Type: "blk", Name: "fxfs.fastboot", Path: "system_a/fxfs.sparse.blk"},
			{Type: "fxfs-blk", Name: "storage-full", Path: "system_a/fxfs.blk"},
			{Type: "blk", Name: "fvm.fastboot", Path: "system_a/fvm.fastboot.blk"},
			{Type: "kernel", Name: "qemu-kernel", Path: "system_a/qemu-kernel.bin"},
			{Type: "dtbo", Name: "dtbo", Path: "system_a/board.dtbo"},
		},
	})
	testCases := []struct {
		name                string
		deviceType          string
		pbPath              string
		pbJSON              string
		useStaticBootloader bool
		want                []string
		wantErr             bool
	}{
		{
			name:       "emulator image deps",
			deviceType: "AEMU",
			want:       defaultDeps("", true),
		},
		{
			name:       "device image deps",
			deviceType: "NUC",
			want:       defaultDeps("", false),
		},
		{
			name:       "emulator env with efi",
			deviceType: "AEMU",
			pbPath:     "efi-boot-test/product_bundle",
			want:       append(defaultDeps("efi-boot-test/product_bundle", true), "efi-boot-test/product_bundle/efi"),
		},
		{
			name:       "GCE image deps",
			deviceType: "GCE",
			pbJSON:     corePB,
		},
		{
			name:       "GCE static bootloader bringup (ZBI only)",
			deviceType: "GCE",
			pbPath:     "obj/build/images/bringup/product_bundle",
			pbJSON: defaultProductBundleJSON(t, productbundle.ProductBundle{
				ProductName: "bringup",
				SystemA: []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "system_a/bringup.zbi"},
					{Type: "kernel", Name: "qemu-kernel", Path: "system_a/qemu-kernel.bin"},
					{Type: "blk", Name: "fvm.fastboot", Path: "system_a/fvm.fastboot.blk"},
				},
			}),
			useStaticBootloader: true,
			want: []string{
				"product_bundles.json",
				"obj/build/images/bringup/product_bundle/product_bundle.json",
				"obj/build/images/bringup/product_bundle/system_a/bringup.zbi",
			},
		},
		{
			name:       "GCE static bootloader bringup (ZBI and VBMeta)",
			deviceType: "GCE",
			pbPath:     "obj/build/images/bringup/product_bundle",
			pbJSON: defaultProductBundleJSON(t, productbundle.ProductBundle{
				ProductName: "bringup",
				SystemA: []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "system_a/bringup.zbi"},
					{Type: "vbmeta", Name: "zircon-a", Path: "system_a/bringup.vbmeta"},
				},
			}),
			useStaticBootloader: true,
			want: []string{
				"product_bundles.json",
				"obj/build/images/bringup/product_bundle/product_bundle.json",
				"obj/build/images/bringup/product_bundle/system_a/bringup.zbi",
				"obj/build/images/bringup/product_bundle/system_a/bringup.vbmeta",
			},
		},
		{
			name:                "GCE static bootloader core (ZBI, VBMeta, FxfsSparse)",
			deviceType:          "GCE",
			pbJSON:              corePB,
			useStaticBootloader: true,
			want: []string{
				"product_bundles.json",
				"obj/build/images/fuchsia/product_bundle/product_bundle.json",
				"obj/build/images/fuchsia/product_bundle/system_a/fuchsia.zbi",
				"obj/build/images/fuchsia/product_bundle/system_a/fuchsia.vbmeta",
				"obj/build/images/fuchsia/product_bundle/system_a/fxfs.sparse.blk",
			},
		},
		{
			name:       "GCE static bootloader fxfs-blk fallback",
			deviceType: "GCE",
			pbJSON: defaultProductBundleJSON(t, productbundle.ProductBundle{
				SystemA: []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "system_a/fuchsia.zbi"},
					{Type: "fxfs-blk", Name: "storage-full", Path: "system_a/fxfs.blk"},
				},
			}),
			useStaticBootloader: true,
			want: []string{
				"product_bundles.json",
				"obj/build/images/fuchsia/product_bundle/product_bundle.json",
				"obj/build/images/fuchsia/product_bundle/system_a/fuchsia.zbi",
				"obj/build/images/fuchsia/product_bundle/system_a/fxfs.blk",
			},
		},
		{
			name:                "GCE static bootloader missing product_bundle.json",
			deviceType:          "GCE",
			useStaticBootloader: true,
			wantErr:             true,
		},
		{
			name:       "GCE static bootloader missing system_a ZBI",
			deviceType: "GCE",
			pbJSON: defaultProductBundleJSON(t, productbundle.ProductBundle{
				ProductName: "efi_disk",
				SystemA: []productbundle.SystemImage{
					{Type: "blk", Name: "efi-disk", Path: "system_a/efi.blk"},
					{Type: "vbmeta", Name: "zircon-a", Path: "system_a/fuchsia.vbmeta"},
				},
			}),
			useStaticBootloader: true,
			wantErr:             true,
		},
		{
			name:       "GCE static bootloader empty system_a ZBI path",
			deviceType: "GCE",
			pbJSON: defaultProductBundleJSON(t, productbundle.ProductBundle{
				ProductName: "bringup",
				SystemA: []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: ""},
				},
			}),
			useStaticBootloader: true,
			wantErr:             true,
		},
		{
			name:                "host-test only shard image deps",
			useStaticBootloader: true,
		},
	}
	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			imgDir := t.TempDir()
			s := &Shard{
				Env: build.Environment{
					Dimensions: build.DimensionSet{
						"device_type": tc.deviceType,
					},
				},
			}
			origGetFFX := GetFFX
			defer func() {
				GetFFX = origGetFFX
			}()
			GetFFX = func(ctx context.Context, ffxPath, outputsDir string) (FFXInterface, error) {
				if tc.deviceType == "GCE" {
					t.Fatal("GetFFX unexpectedly called for GCE shard")
				}
				return &mockFFX{}, nil
			}
			pbPath := "obj/build/images/fuchsia/product_bundle"
			if tc.pbPath != "" {
				pbPath = tc.pbPath
			}
			if tc.pbJSON != "" {
				pbFile := filepath.Join(imgDir, pbPath, "product_bundle.json")
				if err := os.MkdirAll(filepath.Dir(pbFile), 0o755); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(pbFile, []byte(tc.pbJSON), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			err := AddImageDeps(context.Background(), s, imgDir, pbPath, "path/to/ffx", tc.useStaticBootloader)
			if tc.wantErr {
				if err == nil {
					t.Fatal("AddImageDeps() succeeded, want error")
				}
				if len(s.Deps) != 0 {
					t.Errorf("AddImageDeps() on error mutated s.Deps: got %v, want empty", s.Deps)
				}
				return
			}
			if err != nil {
				t.Fatalf("AddImageDeps() failed: %v", err)
			}
			sort.Strings(tc.want)
			sort.Strings(s.Deps)
			if diff := cmp.Diff(tc.want, s.Deps); diff != "" {
				t.Errorf("AddImageDeps(%v) failed: (-want +got): \n%s", s, diff)
			}
		})
	}
}
