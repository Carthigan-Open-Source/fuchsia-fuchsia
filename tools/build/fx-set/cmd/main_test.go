// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"testing"

	"github.com/google/go-cmp/cmp"
	"github.com/google/go-cmp/cmp/cmpopts"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/testing/protocmp"

	fintpb "go.fuchsia.dev/fuchsia/tools/integration/fint/proto"
	"go.fuchsia.dev/fuchsia/tools/lib/osmisc"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
)

func TestParseArgsAndEnv(t *testing.T) {
	testCases := []struct {
		name      string
		args      []string
		env       map[string]string
		expected  setArgs
		expectErr bool
	}{
		{
			name:      "missing PRODUCT.BOARD",
			args:      []string{},
			expectErr: true,
		},
		{
			name: "valid PRODUCT.BOARD",
			args: []string{"core.x64"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
			},
		},
		{
			name:      "invalid PRODUCT.BOARD",
			args:      []string{"corex64"},
			expectErr: true,
		},
		{
			name:      "multiple PRODUCT.BOARD args",
			args:      []string{"core.x64", "bringup.arm64"},
			expectErr: true,
		},
		{
			name: "verbose",
			args: []string{"--verbose", "core.x64"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				verbose:       true,
			},
		},
		{
			name: "universe packages",
			args: []string{"core.x64", "--with", "u1,u2", "--with", "u3,u4"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				targetLabels:  []string{"u1", "u2", "u3", "u4"},
			},
		},
		{
			name: "tests",
			args: []string{"core.x64", "--with-test", "b1,b2", "--with-test", "b3,b4"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				testLabels:    []string{"b1", "b2", "b3", "b4"},
			},
		},
		{
			name: "host labels",
			args: []string{"core.x64", "--with-host", "h1,h2", "--with-host", "h3,h4"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				hostLabels:    []string{"h1", "h2", "h3", "h4"},
			},
		},
		{
			name: "fuzz-with",
			args: []string{"core.x64", "--fuzz-with", "asan,ubsan", "--fuzz-with", "kasan"},
			expected: setArgs{
				product:        "core",
				board:          "x64",
				buildDir:       "out/core.x64-balanced",
				includeClippy:  true,
				fuzzSanitizers: []string{"asan", "ubsan", "kasan"},
			},
		},
		{
			name: "gn args",
			args: []string{"core.x64", "--args", `foo=["bar", "baz"]`, "--args", "x=5"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				// --args values shouldn't be split at commas, since commas can
				// be part of the args themselves.
				gnArgs: []string{`foo=["bar", "baz"]`, "x=5"},
			},
		},
		{
			name: "fint params path",
			env: map[string]string{
				// fx sets this env var if the top-level --dir flag is set.
				buildDirEnvVar: "out/repro42",
			},
			args: []string{
				"--fint-params-path", "foo.fint.textproto",
			},
			expected: setArgs{
				fintParamsPath: "foo.fint.textproto",
				includeClippy:  true,
				buildDir:       "out/repro42",
			},
		},
		{
			name: "absolute build dir env var",
			env: map[string]string{
				checkoutDirEnvVar: "/abs/path/to/fuchsia/dir",
				buildDirEnvVar:    "/abs/path/to/fuchsia/dir/out/ninja",
			},
			args: []string{
				"--fint-params-path", "bar.fint.textproto",
			},
			expected: setArgs{
				fintParamsPath: "bar.fint.textproto",
				includeClippy:  true,
				checkoutDir:    "/abs/path/to/fuchsia/dir",
				buildDir:       "out/ninja",
			},
		},
		{
			name: "build dir not under checkout dir",
			env: map[string]string{
				checkoutDirEnvVar: "/abs/path/to/fuchsia/dir",
				buildDirEnvVar:    "/somewhere/else/out/samurai",
			},
			args: []string{
				"--fint-params-path", "bar.fint.textproto",
			},
			expectErr: true,
		},
		{
			name:      "rejects --cxx-rbe and --no-cxx-rbe",
			args:      []string{"core.x64", "--cxx-rbe", "--no-cxx-rbe"},
			expectErr: true,
		},
		{
			name:      "rejects --ccache and --no-ccache",
			args:      []string{"core.x64", "--ccache", "--no-ccache"},
			expectErr: true,
		},
		{
			name: "rejects conflicting --dir flags",
			env: map[string]string{
				"FUCHSIA_BUILD_DIR_FROM_FX": "out/foo",
			},
			args:      []string{"core.x64", "--dir", "out/bar"},
			expectErr: true,
		},
		{
			name: "honors top-level fx --dir flag",
			args: []string{"core.x64"},
			env: map[string]string{
				checkoutDirEnvVar: "/usr/foo/fuchsia",
				// fx sets this env var if the top-level --dir flag is set.
				buildDirEnvVar: "/usr/foo/fuchsia/out/foo",
			},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				includeClippy: true,
				checkoutDir:   "/usr/foo/fuchsia",
				buildDir:      "out/foo",
			},
		},
		{
			name: "autodir",
			args: []string{"bringup.arm64"},
			expected: setArgs{
				product:       "bringup",
				board:         "arm64",
				includeClippy: true,
				buildDir:      "out/bringup.arm64-balanced",
			},
		},
		{
			name: "autodir with variants",
			args: []string{"core.x64", "--variant", "profile,kasan", "--variant", "ubsan"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				includeClippy: false,
				buildDir:      "out/core.x64-profile-kasan-ubsan-balanced",
				variants:      []string{"profile", "kasan", "ubsan"},
			},
		},
		{
			name: "autodir and release",
			args: []string{"core.x64", "--variant", "foo", "--release"},
			expected: setArgs{
				product:         "core",
				board:           "x64",
				includeClippy:   false,
				compilationMode: "release",
				buildDir:        "out/core.x64-foo-release",
				variants:        []string{"foo"},
			},
		},
		{
			name: "autodir and sanitizer",
			args: []string{"core.x64", "--variant", "hwasan", "--sanitizer"},
			expected: setArgs{
				product:         "core",
				board:           "x64",
				includeClippy:   false,
				compilationMode: "sanitizer",
				buildDir:        "out/core.x64-hwasan-sanitizer",
				variants:        []string{"hwasan"},
			},
		},
		{
			name: "variants with explicit include-clippy",
			args: []string{"core.x64", "--variant", "kasan", "--include-clippy=true"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				includeClippy: true,
				buildDir:      "out/core.x64-kasan-balanced",
				variants:      []string{"kasan"},
			},
		},
		{
			name:      "autodir with complex variants",
			args:      []string{"core.x64", "--variant", "asan-fuzzer/foo"},
			expectErr: true,
		},
		{
			name: "simple boolean flags",
			args: []string{"core.x64", "--include-clippy=false", "--cargo-toml-gen"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: false,
				cargoTOMLGen:  true,
			},
		},
		{
			name: "explicit directory via flag",
			args: []string{"core.x64", "--dir", "out/foo"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/foo",
				includeClippy: true,
			},
		},
		{
			name: "ide files",
			args: []string{"core.x64", "--ide", "json,vs"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				ideFiles:      []string{"json", "vs"},
			},
		},
		{
			name: "json ide scripts",
			args: []string{"core.x64", "--json-ide-script", "//foo.py", "--json-ide-script", "//bar.py"},
			expected: setArgs{
				product:        "core",
				board:          "x64",
				buildDir:       "out/core.x64-balanced",
				jsonIDEScripts: []string{"//foo.py", "//bar.py"},
				includeClippy:  true,
			},
		},
		{
			name: "RBE mode auto",
			args: []string{"core.x64", "--rbe-mode=auto"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				rbeMode:       "auto",
			},
		},
		{
			name: "RBE mode off",
			args: []string{"core.x64", "--rbe-mode=off"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				rbeMode:       "off",
			},
		},
		{
			name: "RBE mode cloudtop",
			args: []string{"core.x64", "--rbe-mode=cloudtop"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				rbeMode:       "cloudtop",
			},
		},
		{
			name: "Debug compilation mode",
			args: []string{"core.x64", "--debug"},
			expected: setArgs{
				product:         "core",
				board:           "x64",
				buildDir:        "out/core.x64-debug",
				includeClippy:   true,
				compilationMode: "debug",
			},
		},
		{
			name: "no-change-env flag is parsed alongside explicit directory via env",
			args: []string{"core.x64", "--no-change-env"},
			env: map[string]string{
				checkoutDirEnvVar: "dir",
				buildDirEnvVar:    "out/temp1",
			},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				checkoutDir:   "dir",
				buildDir:      "out/temp1",
				noChangeEnv:   true,
				includeClippy: true,
			},
		},
		{
			name: "explicit --prewarm flag",
			args: []string{"core.x64", "--prewarm"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				prewarm:       prewarmExplicit,
			},
		},
		{
			name: "FX_SET_PREWARM env enables prewarm",
			args: []string{"core.x64"},
			env: map[string]string{
				checkoutDirEnvVar: "dir",
				prewarmEnvVar:     "1",
			},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				checkoutDir:   "dir",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				prewarm:       prewarmAuto,
			},
		},
		{
			name: "--prewarm=false overrides FX_SET_PREWARM env",
			args: []string{"core.x64", "--prewarm=false"},
			env: map[string]string{
				checkoutDirEnvVar: "dir",
				prewarmEnvVar:     "true",
			},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				checkoutDir:   "dir",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				prewarm:       prewarmOff,
			},
		},
		{
			name: "explicit --prewarm allows --main-pb GN label",
			args: []string{"core.x64", "--prewarm", "--main-pb", "//products/core:core.x64"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				mainPbLabel:   "//products/core:core.x64",
				prewarm:       prewarmExplicit,
			},
		},
		{
			name: "explicit --prewarm rejects --fint-params-path",
			env: map[string]string{
				buildDirEnvVar: "out/repro42",
			},
			args:      []string{"--fint-params-path", "foo.fint.textproto", "--prewarm"},
			expectErr: true,
		},
		{
			name:      "explicit --prewarm rejects --ide",
			args:      []string{"core.x64", "--prewarm", "--ide", "json"},
			expectErr: true,
		},
		{
			name:      "explicit --prewarm rejects --json-ide-script",
			args:      []string{"core.x64", "--prewarm", "--json-ide-script", "//foo.py"},
			expectErr: true,
		},
		{
			name:      "explicit --prewarm rejects unresolved --main-pb name",
			args:      []string{"core.x64", "--prewarm", "--main-pb", "core.x64"},
			expectErr: true,
		},
		{
			name: "FX_SET_PREWARM allows incompatible flags for runtime fallback",
			env: map[string]string{
				prewarmEnvVar: "1",
			},
			args: []string{"core.x64", "--ide", "json"},
			expected: setArgs{
				product:       "core",
				board:         "x64",
				buildDir:      "out/core.x64-balanced",
				includeClippy: true,
				ideFiles:      []string{"json"},
				prewarm:       prewarmAuto,
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			if _, ok := tc.env[checkoutDirEnvVar]; !ok {
				checkoutDir := t.TempDir()
				tc.expected.checkoutDir = checkoutDir
				if tc.env == nil {
					tc.env = make(map[string]string)
				}
				tc.env[checkoutDirEnvVar] = checkoutDir
			}
			if tc.expected.rbeMode == "" {
				tc.expected.rbeMode = defaultRbeMode
			}
			if tc.expected.compilationMode == "" {
				tc.expected.compilationMode = "balanced"
			}
			cmd, err := parseArgsAndEnv(tc.args, tc.env)
			if err != nil {
				if !tc.expectErr {
					t.Fatalf("Parse args error: %s", err)
				}
				return
			} else if tc.expectErr {
				t.Fatalf("Expected parse args error but parsing succeeded")
			}

			opts := []cmp.Option{cmpopts.EquateEmpty(), cmp.AllowUnexported(setArgs{})}
			if diff := cmp.Diff(&tc.expected, cmd, opts...); diff != "" {
				t.Fatalf("Unexpected arg parse result (-want +got):\n%s", diff)
			}
		})
	}
}

func TestParseArgsAndEnvPrewarmConfig(t *testing.T) {
	testCases := []struct {
		name          string
		configContent *string
		envVal        string
		args          []string
		want          prewarmMode
	}{
		{
			name: "no config file defaults to off",
			args: []string{"core.x64"},
			want: prewarmOff,
		},
		{
			name:          "config file enables prewarm",
			configContent: strPtr("FX_SET_PREWARM=1\n"),
			args:          []string{"core.x64"},
			want:          prewarmAuto,
		},
		{
			name:          "config file supports export, comments, quotes, and last-wins",
			configContent: strPtr("# header comment\n// slash comment\nFX_SET_PREWARM=0\nexport FX_SET_PREWARM=\"yes\" # inline comment\n"),
			args:          []string{"core.x64"},
			want:          prewarmAuto,
		},
		{
			name:          "config file single-quoted value",
			configContent: strPtr("FX_SET_PREWARM='true'\n"),
			args:          []string{"core.x64"},
			want:          prewarmAuto,
		},
		{
			name:          "config file explicit zero disables prewarm",
			configContent: strPtr("FX_SET_PREWARM=1\nFX_SET_PREWARM=0\n"),
			args:          []string{"core.x64"},
			want:          prewarmOff,
		},
		{
			name:          "config file invalid value evaluates to off",
			configContent: strPtr("FX_SET_PREWARM=maybe\n"),
			args:          []string{"core.x64"},
			want:          prewarmOff,
		},
		{
			name:          "config file unclosed quote is ignored",
			configContent: strPtr("FX_SET_PREWARM=\"1\n"),
			args:          []string{"core.x64"},
			want:          prewarmOff,
		},
		{
			name:          "FX_SET_PREWARM=0 env overrides enabled config file",
			configContent: strPtr("FX_SET_PREWARM=1\n"),
			envVal:        "0",
			args:          []string{"core.x64"},
			want:          prewarmOff,
		},
		{
			name:          "FX_SET_PREWARM=1 env overrides disabled config file",
			configContent: strPtr("FX_SET_PREWARM=0\n"),
			envVal:        "1",
			args:          []string{"core.x64"},
			want:          prewarmAuto,
		},
		{
			name:          "invalid FX_SET_PREWARM env falls back to config file",
			configContent: strPtr("FX_SET_PREWARM=1\n"),
			envVal:        "invalid",
			args:          []string{"core.x64"},
			want:          prewarmAuto,
		},
		{
			name:          "--prewarm=false overrides enabled config file",
			configContent: strPtr("FX_SET_PREWARM=1\n"),
			args:          []string{"core.x64", "--prewarm=false"},
			want:          prewarmOff,
		},
		{
			name:          "explicit --prewarm overrides disabled config file and env",
			configContent: strPtr("FX_SET_PREWARM=0\n"),
			envVal:        "0",
			args:          []string{"core.x64", "--prewarm"},
			want:          prewarmExplicit,
		},
		{
			name:          "config-enabled prewarm allows incompatible flags for runtime fallback",
			configContent: strPtr("FX_SET_PREWARM=1\n"),
			args:          []string{"core.x64", "--ide", "json"},
			want:          prewarmAuto,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			if tc.configContent != nil {
				writeFileWithMode(t, *tc.configContent, 0o644, checkoutDir, ".fx", "config", "prewarm")
			}
			env := map[string]string{
				checkoutDirEnvVar: checkoutDir,
			}
			if tc.envVal != "" {
				env[prewarmEnvVar] = tc.envVal
			}
			cmd, err := parseArgsAndEnv(tc.args, env)
			if err != nil {
				t.Fatalf("parseArgsAndEnv() unexpected error: %v", err)
			}
			if cmd.prewarm != tc.want {
				t.Errorf("cmd.prewarm = %v, want %v", cmd.prewarm, tc.want)
			}
		})
	}
}

func strPtr(s string) *string { return &s }

type fakeSubprocessRunner struct {
	fail bool
}

func (r fakeSubprocessRunner) Run(context.Context, []string, subprocess.RunOptions) error {
	if r.fail {
		return &exec.ExitError{}
	}
	return nil
}

func TestConstructStaticSpec(t *testing.T) {
	origProbeXattr := probeXattr
	probeXattr = func(dir string) (bool, error) { return true, nil }
	t.Cleanup(func() { probeXattr = origProbeXattr })

	rbeSupported := rbeIsSupported()
	const (
		rbe_mode_off = `rbe_mode="off"`
	)
	testCases := []struct {
		name         string
		args         *setArgs
		runner       fakeSubprocessRunner
		expected     *fintpb.Static
		expectErr    bool
		cannotUseRbe bool
	}{
		{
			name: "basic",
			args: &setArgs{
				board:           "arm64",
				product:         "bringup",
				compilationMode: "release",
				targetLabels:    []string{"fuchsia_target"},
				hostLabels:      []string{"host"},
				variants:        []string{"variant"},
				ideFiles:        []string{"json"},
				jsonIDEScripts:  []string{"foo.py"},
				gnArgs:          []string{"args"},
				disableCxxRbe:   true,
			},
			expected: &fintpb.Static{
				Board:           "boards/arm64.gni",
				Product:         "products/bringup.gni",
				CompilationMode: fintpb.Static_COMPILATION_MODE_RELEASE,
				TargetLabels:    []string{"fuchsia_target"},
				HostLabels:      []string{"host"},
				Variants:        []string{"variant"},
				IdeFiles:        []string{"json"},
				JsonIdeScripts:  []string{"foo.py"},
				GnArgs:          []string{"args", rbe_mode_off},
			},
		},
		{
			name: "sanitizer compilation mode",
			args: &setArgs{
				board:           "arm64",
				product:         "bringup",
				compilationMode: "sanitizer",
			},
			expected: &fintpb.Static{
				Board:           "boards/arm64.gni",
				Product:         "products/bringup.gni",
				CompilationMode: fintpb.Static_COMPILATION_MODE_SANITIZER,
			},
		},
		{
			name: "ccache enabled",
			args: &setArgs{
				useCcache: true,
			},
			expected: &fintpb.Static{
				GnArgs: []string{"use_ccache=true", rbe_mode_off},
			},
		},
		{
			name:     "cxx-rbe default with access",
			args:     &setArgs{},
			expected: &fintpb.Static{
				// C++ is configured by the RBE mode
			},
		},
		{
			name: "cxx-rbe default without access",
			args: &setArgs{},
			expected: &fintpb.Static{
				CxxRbeEnable: false,
			},
			cannotUseRbe: true,
		},
		{
			name: "cxx-rbe disabled by RBE mode off",
			args: &setArgs{rbeMode: "off"},
			expected: &fintpb.Static{
				GnArgs: []string{rbe_mode_off},
			},
		},
		{
			name: "cxx-rbe enabled",
			args: &setArgs{enableCxxRbe: true},
			expected: &fintpb.Static{
				CxxRbeEnable: true,
			},
			expectErr: !rbeSupported,
		},
		{
			// allow the setting, but gives a notice about access
			name: "cxx-rbe enabled without access",
			args: &setArgs{enableCxxRbe: true},
			expected: &fintpb.Static{
				CxxRbeEnable: true,
			},
			expectErr:    !rbeSupported,
			cannotUseRbe: true,
		},
		{
			name: "cxx-rbe disabled",
			args: &setArgs{disableCxxRbe: true},
			expected: &fintpb.Static{
				CxxRbeEnable: false,
			},
		},
		{
			name: "link-rbe default",
			args: &setArgs{disableCxxRbe: true},
			expected: &fintpb.Static{
				LinkRbeEnable: false,
			},
		},
		{
			name: "link-rbe enabled",
			args: &setArgs{disableCxxRbe: true, enableLinkRbe: true},
			expected: &fintpb.Static{
				LinkRbeEnable: true,
			},
			expectErr: !rbeSupported,
		},
		{
			name: "rust-rbe default",
			args: &setArgs{disableCxxRbe: true},
			expected: &fintpb.Static{
				RustRbeEnable: false,
			},
		},
		{
			name: "rust-rbe enabled",
			args: &setArgs{disableCxxRbe: true, enableRustRbe: true},
			expected: &fintpb.Static{
				RustRbeEnable: true,
			},
			expectErr: !rbeSupported,
		},
		{
			name: "bazel-rbe default",
			args: &setArgs{disableCxxRbe: true},
			expected: &fintpb.Static{
				BazelRbeEnable: false,
			},
		},
		{
			name: "bazel-rbe enabled",
			args: &setArgs{disableCxxRbe: true, enableBazelRbe: true},
			expected: &fintpb.Static{
				BazelRbeEnable: true,
			},
			expectErr: !rbeSupported,
		},
		{
			name: "build_event_service enabled",
			args: &setArgs{disableCxxRbe: true, buildEventService: "sponge"},
			expected: &fintpb.Static{
				BuildEventService: "sponge",
				GnArgs:            []string{`bazel_upload_build_events = "sponge"`, rbe_mode_off},
			},
		},
		{
			name: "fuzzer variants",
			args: &setArgs{
				fuzzSanitizers: []string{"asan", "ubsan"},
				disableCxxRbe:  true,
			},
			expected: &fintpb.Static{
				Variants: append(fuzzerVariants("asan"), fuzzerVariants("ubsan")...),
			},
		},
		{
			name: "cargo toml gen",
			args: &setArgs{
				cargoTOMLGen:  true,
				disableCxxRbe: true,
			},
			expected: &fintpb.Static{
				HostLabels: []string{"//build/rust:cargo_toml_gen"},
			},
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			if tc.args.board == "" {
				tc.args.board = "x64"
			}
			if tc.args.product == "" {
				tc.args.product = "core"
			}
			if tc.args.rbeMode == "" {
				tc.args.rbeMode = "off"
			}

			expected := &fintpb.Static{
				Board:             "boards/x64.gni",
				Product:           "products/core.gni",
				CompilationMode:   fintpb.Static_COMPILATION_MODE_BALANCED,
				ExportRustProject: true,
			}
			proto.Merge(expected, tc.expected)

			if len(expected.GnArgs) == 0 {
				expected.GnArgs = []string{rbe_mode_off}
			}

			checkoutDir := t.TempDir()
			createFile(t, checkoutDir, expected.Board)
			createFile(t, checkoutDir, expected.Product)

			got, err := constructStaticSpec(checkoutDir, tc.args, !tc.cannotUseRbe)
			if err != nil {
				if tc.expectErr {
					return
				} else {
					t.Fatal(err)
				}
			} else if tc.expectErr {
				t.Errorf("Expected an error, but got nil.")
			}

			if diff := cmp.Diff(expected, got, protocmp.Transform()); diff != "" {
				t.Fatalf("Static spec from args is wrong (-want +got):\n%s", diff)
			}
		})
	}
}

func TestFindGNIFile(t *testing.T) {
	t.Run("finds file in root boards directory", func(t *testing.T) {
		checkoutDir := t.TempDir()
		path := filepath.Join("boards", "core.gni")
		createFile(t, checkoutDir, path)

		wantPath := "boards/core.gni"
		gotPath, err := findGNIFile(checkoutDir, "boards", "core")
		if err != nil {
			t.Fatal(err)
		}
		if wantPath != gotPath {
			t.Errorf("findGNIFile returned wrong path: want %s, got %s", wantPath, gotPath)
		}
	})

	t.Run("finds file in root products/tests directory", func(t *testing.T) {
		checkoutDir := t.TempDir()
		path := filepath.Join("products", "tests", "core.gni")
		createFile(t, checkoutDir, path)

		wantPath := "products/tests/core.gni"
		gotPath, err := findGNIFile(checkoutDir, filepath.Join("products", "tests"), "core")
		if err != nil {
			t.Fatal(err)
		}
		if wantPath != gotPath {
			t.Errorf("findGNIFile returned wrong path: want %s, got %s", wantPath, gotPath)
		}
	})

	t.Run("file in root products directory shadows root product/tests directory", func(t *testing.T) {
		checkoutDir := t.TempDir()
		path := filepath.Join("products", "core.gni")
		createFile(t, checkoutDir, path)
		shadowedPath := filepath.Join("products", "tests", "core.gni")
		createFile(t, checkoutDir, shadowedPath)

		wantPath := "products/core.gni"
		gotPath, err := findGNIFile(checkoutDir, "products", "core")
		if err != nil {
			t.Fatal(err)
		}
		if wantPath != gotPath {
			t.Errorf("findGNIFile returned wrong path: want %s, got %s", wantPath, gotPath)
		}
	})

	t.Run("checks vendor directories first", func(t *testing.T) {
		checkoutDir := t.TempDir()
		path := filepath.Join("vendor", "foo", "boards", "core.gni")
		createFile(t, checkoutDir, path)
		// Even if a matching file exists in the root "//boards" directory, we
		// should prefer the file from the vendor directory.
		createFile(t, checkoutDir, "boards", "core.gni")

		gotPath, err := findGNIFile(checkoutDir, "boards", "core")
		if err != nil {
			t.Fatal(err)
		}
		if path != gotPath {
			t.Errorf("findGNIFile returned wrong path: want %s, got %s", path, gotPath)
		}
	})

	t.Run("checks vendor product directories first", func(t *testing.T) {
		checkoutDir := t.TempDir()
		path := filepath.Join("vendor", "foo", "products", "tests", "core.gni")
		createFile(t, checkoutDir, path)
		// Even if a matching file exists in the root "//products/tests" directory, we
		// should prefer the file from the vendor directory.
		createFile(t, checkoutDir, "products", "tests", "core.gni")

		gotPath, err := findGNIFile(checkoutDir, filepath.Join("products", "tests"), "core")
		if err != nil {
			t.Fatal(err)
		}
		if path != gotPath {
			t.Errorf("findGNIFile returned wrong path: want %s, got %s", path, gotPath)
		}
	})

	t.Run("returns an error if file doesn't exist", func(t *testing.T) {
		checkoutDir := t.TempDir()
		createFile(t, checkoutDir, "boards", "core.gni")

		if path, err := findGNIFile(checkoutDir, "boards", "doesnotexist"); err == nil {
			t.Fatalf("Expected findGNIFile to fail given a nonexistent board but got path: %s", path)
		}
	})
}

func TestResolveProductBundleName(t *testing.T) {
	t.Run("resolves product bundle name", func(t *testing.T) {
		checkoutDir := t.TempDir()
		buildDir := "out/default"
		err := os.MkdirAll(filepath.Join(checkoutDir, buildDir), 0o755)
		if err != nil {
			t.Fatal(err)
		}
		pbPath := filepath.Join(checkoutDir, buildDir, productBundlesFile)
		err = os.WriteFile(pbPath, []byte(`[
			{"name": "core.x64-release", "label": "//products/core:core.x64-release"},
			{"name": "workstation.qemu-x64-release", "label": "//products/workstation:workstation.qemu-x64-release"}
		]`), 0o644)
		if err != nil {
			t.Fatal(err)
		}

		label, err := resolveProductBundleName(checkoutDir, buildDir, "core.x64-release")
		if err != nil {
			t.Fatal(err)
		}
		if label != "//products/core:core.x64-release" {
			t.Errorf("got %q, want %q", label, "//products/core:core.x64-release")
		}
	})

	t.Run("returns an error if product bundle name not found", func(t *testing.T) {
		checkoutDir := t.TempDir()
		buildDir := "out/default"
		err := os.MkdirAll(filepath.Join(checkoutDir, buildDir), 0o755)
		if err != nil {
			t.Fatal(err)
		}
		pbPath := filepath.Join(checkoutDir, buildDir, productBundlesFile)
		err = os.WriteFile(pbPath, []byte(`[
			{"name": "core.x64-release", "label": "//products/core:core.x64-release"}
		]`), 0o644)
		if err != nil {
			t.Fatal(err)
		}

		_, err = resolveProductBundleName(checkoutDir, buildDir, "workstation.qemu-x64-release")
		if err == nil {
			t.Fatal("expected an error, but got nil")
		}
	})
}

func createFile(t *testing.T, pathParts ...string) {
	t.Helper()

	path := filepath.Join(pathParts...)
	f, err := osmisc.CreateFile(path)
	if err != nil {
		t.Fatal(err)
	}
	f.Close()

	t.Cleanup(func() { os.Remove(path) })
}

func TestProbeXattrDisabled(t *testing.T) {
	origProbeXattr := probeXattr
	probeXattr = func(dir string) (bool, error) { return false, nil }
	t.Cleanup(func() { probeXattr = origProbeXattr })

	checkoutDir := t.TempDir()
	createFile(t, checkoutDir, "boards/x64.gni")
	createFile(t, checkoutDir, "products/core.gni")

	args := &setArgs{
		board:    "x64",
		product:  "core",
		buildDir: "out/core.x64-balanced",
		rbeMode:  "off",
	}

	got, err := constructStaticSpec(checkoutDir, args, false)
	if err != nil {
		t.Fatalf("constructStaticSpec failed: %v", err)
	}

	if !got.DisableXattrForRbe {
		t.Errorf("expected DisableXattrForRbe to be true when xattr probe fails, but got false")
	}
}

func TestProbeXattrError(t *testing.T) {
	err := errors.New("probe failed")
	origProbeXattr := probeXattr
	probeXattr = func(dir string) (bool, error) { return false, err }
	t.Cleanup(func() { probeXattr = origProbeXattr })

	checkoutDir := t.TempDir()
	createFile(t, checkoutDir, "boards/x64.gni")
	createFile(t, checkoutDir, "products/core.gni")

	args := &setArgs{
		board:    "x64",
		product:  "core",
		buildDir: "out/core.x64-balanced",
		rbeMode:  "off",
	}

	got, err := constructStaticSpec(checkoutDir, args, false)
	if err != nil {
		t.Fatalf("constructStaticSpec failed: %v", err)
	}

	if got.DisableXattrForRbe {
		t.Errorf("expected DisableXattrForRbe to be false when xattr probe errored, but got true")
	}
}

func TestCanAccessRbe(t *testing.T) {
	if _, err := exec.LookPath("git"); err != nil {
		t.Skip("git binary not found in PATH")
	}

	testCases := []struct {
		name       string
		remoteURLs []string
		want       bool
		expectErr  bool
		noRepo     bool
	}{
		{
			name:       "sso remote returns true",
			remoteURLs: []string{"sso://fuchsia/integration"},
			want:       true,
		},
		{
			name:       "rpc remote returns true",
			remoteURLs: []string{"rpc://internal-host/integration"},
			want:       true,
		},
		{
			name:       "https remote returns false",
			remoteURLs: []string{"https://fuchsia.googlesource.com/integration"},
			want:       false,
		},
		{
			name: "multiple remotes with rpc returns true",
			remoteURLs: []string{
				"https://fuchsia.googlesource.com/integration",
				"rpc://internal-host/integration",
			},
			want: true,
		},
		{
			name: "multiple remotes with sso returns true",
			remoteURLs: []string{
				"https://fuchsia.googlesource.com/integration",
				"sso://internal-host/integration",
			},
			want: true,
		},
		{
			name: "multiple remotes without sso or rpc returns false",
			remoteURLs: []string{
				"https://fuchsia.googlesource.com/integration",
				"https://backup.example.com/integration",
			},
			want: false,
		},
		{
			name:       "empty repository with zero remotes returns false",
			remoteURLs: []string{},
			want:       false,
		},
		{
			name:       "url with rpc scheme not at prefix returns false",
			remoteURLs: []string{"https://example.com/rpc://repo"},
			want:       false,
		},
		{
			name:      "missing integration directory errors",
			noRepo:    true,
			expectErr: true,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("GIT_CONFIG_GLOBAL", "/dev/null")
			t.Setenv("GIT_CONFIG_SYSTEM", "/dev/null")
			t.Setenv("GIT_CONFIG_NOSYSTEM", "1")

			ctx := context.Background()
			checkoutDir := t.TempDir()
			if !tc.noRepo {
				integrationDir := filepath.Join(checkoutDir, "integration")
				if err := os.MkdirAll(integrationDir, 0o755); err != nil {
					t.Fatal(err)
				}
				// Initialize a test git repo and add remotes.
				cmd := exec.Command("git", "init")
				cmd.Dir = integrationDir
				if out, err := cmd.CombinedOutput(); err != nil {
					t.Fatalf("git init failed: %v, output: %s", err, string(out))
				}

				for i, url := range tc.remoteURLs {
					name := fmt.Sprintf("remote_%d", i)
					cmd := exec.Command("git", "remote", "add", name, url)
					cmd.Dir = integrationDir
					if out, err := cmd.CombinedOutput(); err != nil {
						t.Fatalf("git remote add failed: %v, output: %s", err, string(out))
					}
				}
			}

			got, err := canAccessRbe(ctx, checkoutDir)
			if (err != nil) != tc.expectErr {
				t.Fatalf("canAccessRbe() error = %v, expectErr = %v", err, tc.expectErr)
			}
			if got != tc.want {
				t.Errorf("canAccessRbe() = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestIsNudgeOn(t *testing.T) {
	checkoutDir := t.TempDir()
	scriptsDir := filepath.Join(checkoutDir, "scripts")
	if err := os.Mkdir(scriptsDir, 0o755); err != nil {
		t.Fatal(err)
	}
	fxPath := filepath.Join(scriptsDir, "fx")

	testCases := []struct {
		name          string
		nudge         string
		scriptContent string
		want          bool
		expectErr     bool
	}{
		{
			name:          "nudge is true",
			nudge:         "cpu_cores",
			scriptContent: "#!/bin/bash\nif [[ \"$*\" == \"host-tool --no-build ffx config get ffx.ui.nudges.cpu_cores\" ]]; then echo true; else exit 1; fi\n",
			want:          true,
		},
		{
			name:          "nudge is false",
			nudge:         "balanced",
			scriptContent: "#!/bin/bash\nif [[ \"$*\" == \"host-tool --no-build ffx config get ffx.ui.nudges.balanced\" ]]; then echo false; else exit 1; fi\n",
			want:          false,
		},
		{
			name:          "fx fails",
			nudge:         "cpu_cores",
			scriptContent: "#!/bin/bash\nexit 1\n",
			want:          true,
			expectErr:     true,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			if err := os.WriteFile(fxPath, []byte(tc.scriptContent), 0o755); err != nil {
				t.Fatal(err)
			}
			env := map[string]string{checkoutDirEnvVar: checkoutDir}
			got, err := isNudgeOn(env, tc.nudge)
			if (err != nil) != tc.expectErr {
				t.Fatalf("isNudgeOn() error = %v, expectErr = %v", err, tc.expectErr)
			}
			if got != tc.want {
				t.Errorf("isNudgeOn() = %v, want %v", got, tc.want)
			}
		})
	}
}

type fakeExitError struct {
	code int
}

func (e fakeExitError) Error() string { return fmt.Sprintf("exit status %d", e.code) }
func (e fakeExitError) ExitCode() int { return e.code }

type recordedCall struct {
	cmd  []string
	opts subprocess.RunOptions
}

type recordingRunner struct {
	calls     []recordedCall
	onPrewarm func(cmd []string, opts subprocess.RunOptions) error
}

func (r *recordingRunner) Run(_ context.Context, cmd []string, opts subprocess.RunOptions) error {
	cp := append([]string{}, cmd...)
	r.calls = append(r.calls, recordedCall{cmd: cp, opts: opts})
	if r.onPrewarm != nil && slices.Contains(cmd, "--args-gn-file") {
		return r.onPrewarm(cp, opts)
	}
	return nil
}

func flagValue(cmd []string, flagName string) string {
	for i := 0; i+1 < len(cmd); i++ {
		if cmd[i] == flagName {
			return cmd[i+1]
		}
	}
	return ""
}

func writeFileWithMode(t *testing.T, content string, mode os.FileMode, pathParts ...string) {
	t.Helper()
	path := filepath.Join(pathParts...)
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(content), mode); err != nil {
		t.Fatal(err)
	}
}

func writeVendorRemoteBuildRegistry(t *testing.T, checkoutDir string) {
	t.Helper()
	writeFileWithMode(
		t,
		`{"remote-build": {"script": "//vendor/example/scripts/devshell/remote_build/remote_build.sh"}}`,
		0o644,
		checkoutDir, "vendor", "example", "scripts", "devshell", "fx_host_tools.json",
	)
}

func TestResolvePrewarmCommand(t *testing.T) {
	testCases := []struct {
		name      string
		setup     func(t *testing.T, checkoutDir string)
		wantFound bool
	}{
		{
			name: "vendor fx_host_tools.json object entry",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(
					t,
					`{"remote-build": {"category": "Build", "script": "//vendor/google/scripts/devshell/remote_build/remote_build.sh"}}`,
					0o644,
					checkoutDir, "vendor", "google", "scripts", "devshell", "fx_host_tools.json",
				)
			},
			wantFound: true,
		},
		{
			name: "vendor fx_host_tools.json shorthand target",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(
					t,
					`{"remote-build": "//vendor/example/tools:remote_build"}`,
					0o644,
					checkoutDir, "vendor", "example", "scripts", "devshell", "fx_host_tools.json",
				)
			},
			wantFound: true,
		},
		{
			name: "core fx_host_tools.json entry",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(
					t,
					`{"remote-build": {"target": "//tools/remote_build:fx_remote_build"}}`,
					0o644,
					checkoutDir, "tools", "devshell", "fx_host_tools.json",
				)
			},
			wantFound: true,
		},
		{
			name: "vendor legacy executable script",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#!/bin/bash\n", 0o755, checkoutDir, "vendor", "example", "scripts", "devshell", "remote-build")
			},
			wantFound: true,
		},
		{
			name: "vendor legacy contrib executable script",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#!/bin/bash\n", 0o755, checkoutDir, "vendor", "example", "scripts", "devshell", "contrib", "remote-build")
			},
			wantFound: true,
		},
		{
			name: "vendor legacy .fx metadata",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#### CATEGORY=Build\n", 0o644, checkoutDir, "vendor", "example", "scripts", "devshell", "remote-build.fx")
			},
			wantFound: true,
		},
		{
			name: "core legacy executable script",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#!/bin/bash\n", 0o755, checkoutDir, "tools", "devshell", "remote-build")
			},
			wantFound: true,
		},
		{
			name: "core legacy contrib .fx metadata",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#### CATEGORY=Build\n", 0o644, checkoutDir, "tools", "devshell", "contrib", "remote-build.fx")
			},
			wantFound: true,
		},
		{
			name: "ignores non-executable legacy script",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#!/bin/bash\n", 0o644, checkoutDir, "vendor", "example", "scripts", "devshell", "remote-build")
			},
			wantFound: false,
		},
		{
			name: "ignores directory named remote-build",
			setup: func(t *testing.T, checkoutDir string) {
				if err := os.MkdirAll(filepath.Join(checkoutDir, "tools", "devshell", "remote-build"), 0o755); err != nil {
					t.Fatal(err)
				}
			},
			wantFound: false,
		},
		{
			name: "ignores malformed fx_host_tools.json",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "{invalid json", 0o644, checkoutDir, "vendor", "google", "scripts", "devshell", "fx_host_tools.json")
			},
			wantFound: false,
		},
		{
			name: "falls through malformed vendor registry to valid core registry",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "{invalid json", 0o644, checkoutDir, "vendor", "google", "scripts", "devshell", "fx_host_tools.json")
				writeFileWithMode(t, `{"remote-build": {"target": "//tools/remote_build:fx_remote_build"}}`, 0o644, checkoutDir, "tools", "devshell", "fx_host_tools.json")
			},
			wantFound: true,
		},
		{
			name: "ignores unregistered remote_build.sh script",
			setup: func(t *testing.T, checkoutDir string) {
				writeFileWithMode(t, "#!/bin/bash\n", 0o755, checkoutDir, "vendor", "google", "scripts", "devshell", "remote_build", "remote_build.sh")
			},
			wantFound: false,
		},
		{
			name:      "absent provider",
			wantFound: false,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			checkoutDir := t.TempDir()
			if tc.setup != nil {
				tc.setup(t, checkoutDir)
			}
			gotCmd, ok := resolvePrewarmCommand(checkoutDir)
			if ok != tc.wantFound {
				t.Fatalf("resolvePrewarmCommand() ok = %v, want %v (cmd = %v)", ok, tc.wantFound, gotCmd)
			}
			if tc.wantFound {
				wantCmd := []string{
					filepath.Join(checkoutDir, "scripts", "fx-reentry"),
					"remote-build",
					"pull",
					"--lkgb",
				}
				if diff := cmp.Diff(wantCmd, gotCmd); diff != "" {
					t.Errorf("unexpected prewarm command (-want +got):\n%s", diff)
				}
			}
		})
	}
}

type prewarmTestFixture struct {
	checkoutDir     string
	args            *setArgs
	staticSpec      *fintpb.Static
	contextSpec     *fintpb.Context
	sr              *recordingRunner
	fx              *fxRunner
	formatArgsCalls int
	fintSetCalls    int
	formattedGn     string
	formatErr       error
}

func newPrewarmTestFixture(t *testing.T, mode prewarmMode, withProvider bool) *prewarmTestFixture {
	t.Helper()
	checkoutDir := t.TempDir()
	if withProvider {
		writeVendorRemoteBuildRegistry(t, checkoutDir)
	}
	buildDir := "out/core.x64-balanced"
	sr := &recordingRunner{}
	return &prewarmTestFixture{
		checkoutDir: checkoutDir,
		args: &setArgs{
			checkoutDir: checkoutDir,
			buildDir:    buildDir,
			prewarm:     mode,
		},
		staticSpec: &fintpb.Static{},
		contextSpec: &fintpb.Context{
			CheckoutDir: checkoutDir,
			BuildDir:    filepath.Join(checkoutDir, buildDir),
		},
		sr: sr,
		fx: &fxRunner{sr: sr, checkoutDir: checkoutDir},
	}
}

func (f *prewarmTestFixture) run(ctx context.Context, unresolvedMainPb string) error {
	formatArgsFn := func(context.Context, *fintpb.Static, *fintpb.Context, bool, []string) (string, error) {
		f.formatArgsCalls++
		return f.formattedGn, f.formatErr
	}
	fintSetFn := func(context.Context, *fintpb.Static, *fintpb.Context, bool, []string) (*fintpb.SetArtifacts, error) {
		f.fintSetCalls++
		return &fintpb.SetArtifacts{}, nil
	}
	return executeSet(ctx, f.args, f.staticSpec, f.contextSpec, unresolvedMainPb, f.fx, formatArgsFn, fintSetFn)
}

func TestExecuteSetPrewarm(t *testing.T) {
	ctx := context.Background()

	t.Run("hit skips fint.Set and invokes fx use", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		f.formattedGn = "rbe_mode = \"cloudtop\"\n"
		var seenArgsGn string
		var seenEnv []string
		f.sr.onPrewarm = func(cmd []string, opts subprocess.RunOptions) error {
			raw, err := os.ReadFile(flagValue(cmd, "--args-gn-file"))
			if err != nil {
				return err
			}
			seenArgsGn = string(raw)
			seenEnv = opts.Env
			return nil
		}

		if err := f.run(ctx, ""); err != nil {
			t.Fatalf("executeSet returned error: %v", err)
		}
		if f.fintSetCalls != 0 {
			t.Fatalf("expected fint.Set to be skipped on prewarm hit, got %d calls", f.fintSetCalls)
		}
		if seenArgsGn != f.formattedGn {
			t.Fatalf("unexpected formatted args.gn: %q", seenArgsGn)
		}
		if !slices.Contains(seenEnv, buildDirEnvVar+"="+f.args.buildDir) {
			t.Fatalf("expected %s=%s in prewarm env, got %v", buildDirEnvVar, f.args.buildDir, seenEnv)
		}
		if len(f.sr.calls) != 2 {
			t.Fatalf("expected 2 subprocess calls (prewarm + fx use), got %d: %v", len(f.sr.calls), f.sr.calls)
		}
		if f.sr.calls[0].cmd[1] != "remote-build" || f.sr.calls[0].cmd[2] != "pull" || f.sr.calls[0].cmd[3] != "--lkgb" {
			t.Fatalf("unexpected prewarm command: %v", f.sr.calls[0].cmd)
		}
		if slices.Contains(f.sr.calls[0].cmd, "--force") {
			t.Fatalf("did not expect --force on empty build dir: %v", f.sr.calls[0].cmd)
		}
		if f.sr.calls[1].cmd[1] != "use" || f.sr.calls[1].cmd[2] != f.args.buildDir {
			t.Fatalf("unexpected fx use call: %v", f.sr.calls[1].cmd)
		}
	})

	t.Run("hit with --no-change-env skips fx use", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		f.args.noChangeEnv = true

		if err := f.run(ctx, ""); err != nil {
			t.Fatalf("executeSet returned error: %v", err)
		}
		if f.fintSetCalls != 0 {
			t.Fatalf("fint.Set should not run on hit, got %d calls", f.fintSetCalls)
		}
		if len(f.sr.calls) != 1 {
			t.Fatalf("expected only prewarm call with --no-change-env, got %v", f.sr.calls)
		}
	})

	t.Run("exit code 3 miss falls back to fint.Set", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		f.sr.onPrewarm = func([]string, subprocess.RunOptions) error {
			return fakeExitError{code: prewarmExitNoSnapshot}
		}

		if err := f.run(ctx, ""); err != nil {
			t.Fatalf("executeSet returned error: %v", err)
		}
		if f.fintSetCalls != 1 {
			t.Fatalf("expected 1 fallback fint.Set call on exit 3 miss, got %d", f.fintSetCalls)
		}
	})

	t.Run("skips prewarm when build.ninja already exists", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		createFile(t, f.checkoutDir, f.args.buildDir, "build.ninja")

		if err := f.run(ctx, ""); err != nil {
			t.Fatalf("executeSet returned error: %v", err)
		}
		if f.formatArgsCalls != 0 {
			t.Fatalf("formatArgsFn should not run when build.ninja already exists, got %d calls", f.formatArgsCalls)
		}
		if f.fintSetCalls != 1 {
			t.Fatalf("expected 1 fint.Set call, got %d", f.fintSetCalls)
		}
		if len(f.sr.calls) != 1 || f.sr.calls[0].cmd[1] != "use" {
			t.Fatalf("expected only fx use call, got %v", f.sr.calls)
		}
	})

	t.Run("passes --force when build dir has files but no build.ninja", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		createFile(t, f.checkoutDir, f.args.buildDir, "args.gn")
		var gotForce bool
		f.sr.onPrewarm = func(cmd []string, _ subprocess.RunOptions) error {
			gotForce = slices.Contains(cmd, "--force")
			return nil
		}

		if err := f.run(ctx, ""); err != nil {
			t.Fatalf("executeSet returned error: %v", err)
		}
		if f.fintSetCalls != 0 {
			t.Fatalf("fint.Set should not run on hit, got %d calls", f.fintSetCalls)
		}
		if !gotForce {
			t.Fatalf("expected --force when build dir is non-empty without build.ninja")
		}
	})

	t.Run("explicit --prewarm fails fast on unexpected error", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmExplicit, true)
		f.sr.onPrewarm = func([]string, subprocess.RunOptions) error {
			return fakeExitError{code: 1}
		}

		if err := f.run(ctx, ""); err == nil {
			t.Fatalf("expected error on explicit --prewarm failure")
		}
		if f.fintSetCalls != 0 {
			t.Fatalf("expected fint.Set NOT to run on explicit --prewarm failure, got %d", f.fintSetCalls)
		}
	})

	t.Run("cancelled context aborts instead of falling back under env-enabled prewarm", func(t *testing.T) {
		f := newPrewarmTestFixture(t, prewarmAuto, true)
		cancelCtx, cancel := context.WithCancel(ctx)
		f.sr.onPrewarm = func([]string, subprocess.RunOptions) error {
			cancel()
			return context.Canceled
		}

		err := f.run(cancelCtx, "")
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("expected context.Canceled, got %v", err)
		}
		if f.fintSetCalls != 0 {
			t.Fatalf("fint.Set must not run after context cancellation, got %d calls", f.fintSetCalls)
		}
	})

	t.Run("env-enabled prewarm falls back on error, format failure, incompatible flags, or missing provider", func(t *testing.T) {
		testCases := []struct {
			name             string
			hasProvider      bool
			formatErr        error
			mutate           func(*setArgs)
			unresolvedMainPb string
			wantPrewarmCall  bool
			wantFormatCalls  int
			wantFintSetCalls int
		}{
			{name: "unexpected error", hasProvider: true, wantPrewarmCall: true, wantFormatCalls: 1, wantFintSetCalls: 1},
			{name: "formatArgs failure", hasProvider: true, formatErr: errors.New("bad syntax"), wantFormatCalls: 1, wantFintSetCalls: 1},
			{name: "fint-params-path", hasProvider: true, mutate: func(a *setArgs) { a.fintParamsPath = "foo.textproto" }, wantFintSetCalls: 1},
			{name: "unresolved main-pb name", hasProvider: true, unresolvedMainPb: "core.x64", wantFintSetCalls: 2},
			{name: "ide flags", hasProvider: true, mutate: func(a *setArgs) { a.ideFiles = []string{"json"} }, wantFintSetCalls: 1},
			{name: "json-ide-script", hasProvider: true, mutate: func(a *setArgs) { a.jsonIDEScripts = []string{"//foo.py"} }, wantFintSetCalls: 1},
			{name: "missing provider", hasProvider: false, wantFintSetCalls: 1},
		}
		for _, tc := range testCases {
			t.Run(tc.name, func(t *testing.T) {
				f := newPrewarmTestFixture(t, prewarmAuto, tc.hasProvider)
				f.formatErr = tc.formatErr
				if tc.mutate != nil {
					tc.mutate(f.args)
				}
				if tc.unresolvedMainPb != "" {
					writeFileWithMode(
						t,
						`[{"name": "core.x64", "label": "//products/core:core.x64(//build/toolchain:default)"}]`,
						0o644,
						f.checkoutDir, f.args.buildDir, productBundlesFile,
					)
				}
				var prewarmCalled bool
				f.sr.onPrewarm = func([]string, subprocess.RunOptions) error {
					prewarmCalled = true
					return fakeExitError{code: 1}
				}

				if err := f.run(ctx, tc.unresolvedMainPb); err != nil {
					t.Fatalf("expected graceful fallback, got error: %v", err)
				}
				if prewarmCalled != tc.wantPrewarmCall {
					t.Errorf("prewarm invoked = %v, want %v (calls: %v)", prewarmCalled, tc.wantPrewarmCall, f.sr.calls)
				}
				if f.formatArgsCalls != tc.wantFormatCalls {
					t.Errorf("formatArgsCalls = %d, want %d", f.formatArgsCalls, tc.wantFormatCalls)
				}
				if f.fintSetCalls != tc.wantFintSetCalls {
					t.Fatalf("expected %d fallback fint.Set call(s), got %d", tc.wantFintSetCalls, f.fintSetCalls)
				}
				if tc.unresolvedMainPb != "" && f.staticSpec.MainPbLabel != "//products/core:core.x64" {
					t.Errorf("expected resolved MainPbLabel //products/core:core.x64, got %q", f.staticSpec.MainPbLabel)
				}
			})
		}
	})

	t.Run("explicit --prewarm rejects incompatible configurations", func(t *testing.T) {
		testCases := []struct {
			name             string
			withProvider     bool
			mutate           func(*setArgs)
			unresolvedMainPb string
		}{
			{
				name:         "missing provider",
				withProvider: false,
			},
			{
				name:         "fint-params-path",
				withProvider: true,
				mutate:       func(a *setArgs) { a.fintParamsPath = "foo.textproto" },
			},
			{
				name:             "unresolved main-pb name",
				withProvider:     true,
				unresolvedMainPb: "core.x64",
			},
			{
				name:         "ide flags",
				withProvider: true,
				mutate:       func(a *setArgs) { a.ideFiles = []string{"json"} },
			},
			{
				name:         "json-ide-script",
				withProvider: true,
				mutate:       func(a *setArgs) { a.jsonIDEScripts = []string{"//foo.py"} },
			},
		}
		for _, tc := range testCases {
			t.Run(tc.name, func(t *testing.T) {
				f := newPrewarmTestFixture(t, prewarmExplicit, tc.withProvider)
				if tc.mutate != nil {
					tc.mutate(f.args)
				}
				if err := f.run(ctx, tc.unresolvedMainPb); err == nil {
					t.Fatalf("expected error for %s", tc.name)
				}
				if f.fintSetCalls != 0 {
					t.Errorf("expected fint.Set not to run, got %d calls", f.fintSetCalls)
				}
				if len(f.sr.calls) != 0 {
					t.Errorf("expected no subprocess calls, got %v", f.sr.calls)
				}
			})
		}
	})
}
