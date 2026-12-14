// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"syscall"

	flag "github.com/spf13/pflag"

	"go.fuchsia.dev/fuchsia/tools/integration/fint"
	fintpb "go.fuchsia.dev/fuchsia/tools/integration/fint/proto"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/osmisc"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
)

const (
	// Optional env var set by the user, pointing to the directory in which
	// ccache artifacts should be cached between builds.
	ccacheDirEnvVar = "CCACHE_DIR"

	// fx ensures that this env var is set.
	checkoutDirEnvVar = "FUCHSIA_DIR"

	// Populated when fx's top-level `--dir` flag is set.
	buildDirEnvVar = "_FX_BUILD_DIR"

	// Opt-in environment variable to enable pre-warmed build directories when
	// `--prewarm` is not explicitly specified on the command line.
	prewarmEnvVar = "FX_SET_PREWARM"

	// Workspace-sticky configuration file for pre-warmed build directories,
	// relative to FUCHSIA_DIR (KEY=VALUE format matching .fx/config/rbe_casfs).
	prewarmConfigRelPath = ".fx/config/prewarm"

	// Subcommand used to materialize pre-warmed build directories.
	prewarmSubcommand = "remote-build"

	// Exit code emitted by prewarm providers to indicate a clean snapshot miss.
	prewarmExitNoSnapshot = 3

	// out/default was the historical "default" build directory for Fuchsia.
	// Many manual tests have hard-coded it. We preserve it as a symlink to the
	// actual build directory, and now create directories by board to preserve
	// local build artifacts between arch changes.
	symlinkBuildDir = "out/default"

	// When unspecified, this is used for --rbe-mode.
	defaultRbeMode = "auto"

	// When unspecified, this is used for --compilation-mode.
	defaultCompilationMode = "balanced"

	productBundlesFile = "product_bundles.json"
)

type productBundle struct {
	Name  string `json:"name"`
	Label string `json:"label"`
}

type subprocessRunner interface {
	Run(ctx context.Context, cmd []string, options subprocess.RunOptions) error
}

// fxRunner is a utility for running fx commands as subprocesses.
type fxRunner struct {
	sr          subprocessRunner
	checkoutDir string
}

func (r *fxRunner) constructCommand(command string, args []string) []string {
	fxPath := filepath.Join(r.checkoutDir, "scripts", "fx-reentry")
	cmd := []string{fxPath, command}
	return append(cmd, args...)
}

// run runs the given fx command with optional args.
func (r *fxRunner) run(ctx context.Context, command string, args ...string) error {
	return r.sr.Run(ctx, r.constructCommand(command, args), subprocess.RunOptions{
		// Subcommands may run interactive logins, so give them access to stdin by default.
		Stdin: os.Stdin,
	})
}

// runWithNoStdio is the same as run, but discards any stdout and stderr and
// doesn't forward stdin to the subprocess.
func (r *fxRunner) runWithNoStdio(ctx context.Context, command string, args ...string) error {
	return r.sr.Run(ctx, r.constructCommand(command, args), subprocess.RunOptions{
		Stdout: io.Discard, Stderr: io.Discard,
	})
}

func main() {
	l := logger.NewLogger(logger.ErrorLevel, color.NewColor(color.ColorAuto), os.Stdout, os.Stderr, "")
	// Don't include timestamps or other metadata in logs, since this tool is
	// only intended to be run on developer workstations.
	l.SetFlags(0)
	ctx := logger.WithLogger(context.Background(), l)
	ctx, cancel := signal.NotifyContext(ctx, syscall.SIGTERM, syscall.SIGINT)
	defer cancel()

	if err := mainImpl(ctx); err != nil {
		if ctx.Err() == nil {
			logger.Errorf(ctx, err.Error())
		}
		os.Exit(1)
	}
}

func mainImpl(ctx context.Context) error {
	args, err := parseArgsAndEnv(os.Args[1:], allEnvVars())
	if err != nil {
		return err
	}

	if args.verbose {
		if l := logger.LoggerFromContext(ctx); l != nil {
			l.LoggerLevel = logger.DebugLevel
		}
	}

	fx := fxRunner{
		sr:          &subprocess.Runner{},
		checkoutDir: args.checkoutDir,
	}

	var staticSpec *fintpb.Static
	canUseRbe, err := canAccessRbe(ctx, args.checkoutDir)
	if err != nil {
		fmt.Println("Unable to determine RBE access, assuming False.")
		canUseRbe = false
	}

	var unresolvedMainPb string
	if isUnresolvedMainPb(args.mainPbLabel) {
		unresolvedMainPb = args.mainPbLabel
		// Clear MainPbLabel for the first run if it's a name, it will be resolved after gn gen.
		args.mainPbLabel = ""
	}

	if args.fintParamsPath == "" {
		staticSpec, err = constructStaticSpec(args.checkoutDir, args, canUseRbe)
		if err != nil {
			return err
		}
	} else {
		path := args.fintParamsPath
		if !filepath.IsAbs(path) {
			path = filepath.Join(args.checkoutDir, path)
		}
		staticSpec, err = fint.ReadStatic(path)
		if err != nil {
			return err
		}
		staticSpec.GnArgs = append(staticSpec.GnArgs, args.gnArgs...)
		staticSpec, err = applyRbeSettings(staticSpec, args, canUseRbe)
		if err != nil {
			return err
		}
	}

	if args.checkoutDir == "" {
		return fmt.Errorf("got unexpected empty checkoutDir")
	}
	if args.buildDir == "" {
		return fmt.Errorf("got unexpected empty buildDir")
	}

	contextSpec := &fintpb.Context{
		CheckoutDir: args.checkoutDir,
		BuildDir:    filepath.Join(args.checkoutDir, args.buildDir),
	}

	if args.noChangeEnv {
		// Set an environment variable so downstream tools like build/regenerator.py
		// know to avoid natively overwriting global symlinks across the workspace.
		if err := os.Setenv("FX_NO_ENV_SYMLINK", "1"); err != nil {
			return fmt.Errorf("failed to set FX_NO_ENV_SYMLINK: %w", err)
		}
	}

	return executeSet(
		ctx,
		args,
		staticSpec,
		contextSpec,
		unresolvedMainPb,
		&fx,
		fint.FormatArgs,
		fint.Set,
	)
}

type formatArgsFunc func(
	context.Context,
	*fintpb.Static,
	*fintpb.Context,
	bool,
	[]string,
) (string, error)

type fintSetFunc func(
	context.Context,
	*fintpb.Static,
	*fintpb.Context,
	bool,
	[]string,
) (*fintpb.SetArtifacts, error)

func parsePrewarmBool(raw string) (bool, bool) {
	switch strings.ToLower(strings.TrimSpace(raw)) {
	case "1", "true", "yes":
		return true, true
	case "0", "false", "no":
		return false, true
	default:
		return false, false
	}
}

func stripExportPrefix(key string) string {
	key = strings.TrimSpace(key)
	if strings.HasPrefix(key, "export") && len(key) > len("export") {
		if c := key[len("export")]; c == ' ' || c == '\t' {
			return strings.TrimSpace(key[len("export"):])
		}
	}
	return key
}

// parsePropertyValue extracts the first shell-like token from the RHS of a
// KEY=VALUE line (matching shlex.split(v.strip(), comments=True)[0] in
// //build/rbe/casfs.py).
func parsePropertyValue(raw string) (string, bool) {
	s := strings.TrimSpace(raw)
	if s == "" || s[0] == '#' {
		return "", false
	}
	if s[0] == '\'' {
		end := strings.IndexByte(s[1:], '\'')
		if end < 0 {
			return "", false
		}
		return s[1 : 1+end], true
	}
	if s[0] == '"' {
		var b strings.Builder
		escaped := false
		for i := 1; i < len(s); i++ {
			c := s[i]
			if escaped {
				b.WriteByte(c)
				escaped = false
				continue
			}
			if c == '\\' {
				escaped = true
				continue
			}
			if c == '"' {
				return b.String(), true
			}
			b.WriteByte(c)
		}
		return "", false
	}
	end := strings.IndexAny(s, " \t#")
	if end >= 0 {
		s = s[:end]
	}
	if s == "" {
		return "", false
	}
	return s, true
}

func parseProperties(content string) map[string]string {
	props := make(map[string]string)
	for _, rawLine := range strings.Split(content, "\n") {
		line := strings.TrimSpace(rawLine)
		if line == "" || strings.HasPrefix(line, "#") || strings.HasPrefix(line, "//") {
			continue
		}
		rawKey, rawVal, ok := strings.Cut(line, "=")
		if !ok {
			continue
		}
		key := stripExportPrefix(rawKey)
		if key == "" {
			continue
		}
		if val, ok := parsePropertyValue(rawVal); ok {
			props[key] = val
		}
	}
	return props
}

func readPrewarmConfig(checkoutDir string) bool {
	configPath := filepath.Join(checkoutDir, prewarmConfigRelPath)
	data, err := os.ReadFile(configPath)
	if err != nil {
		return false
	}
	props := parseProperties(string(data))
	raw, ok := props[prewarmEnvVar]
	if !ok {
		return false
	}
	val, valid := parsePrewarmBool(raw)
	if !valid {
		fmt.Fprintf(
			os.Stderr,
			"Warning: Invalid %s value %q in %s; expected 0, 1, true, false, yes, or no.\n",
			prewarmEnvVar, raw, configPath,
		)
		return false
	}
	return val
}

func resolvePrewarmMode(flagChanged, flagValue bool, checkoutDir string, env map[string]string) prewarmMode {
	if flagChanged {
		if flagValue {
			return prewarmExplicit
		}
		return prewarmOff
	}
	if rawEnv := strings.TrimSpace(env[prewarmEnvVar]); rawEnv != "" {
		if val, valid := parsePrewarmBool(rawEnv); valid {
			if val {
				return prewarmAuto
			}
			return prewarmOff
		}
		fmt.Fprintf(
			os.Stderr,
			"Warning: Invalid %s environment value %q; expected 0, 1, true, false, yes, or no.\n",
			prewarmEnvVar, env[prewarmEnvVar],
		)
	}
	if readPrewarmConfig(checkoutDir) {
		return prewarmAuto
	}
	return prewarmOff
}

func isUnresolvedMainPb(mainPb string) bool {
	return mainPb != "" && !strings.HasPrefix(mainPb, "//")
}

// prewarmFlagConflict returns an error message and auto-mode skip note if args
// contain flags incompatible with prewarming.
func prewarmFlagConflict(args *setArgs, unresolvedMainPb string) (errMsg, skipNote string) {
	switch {
	case args.fintParamsPath != "":
		return "--prewarm cannot be combined with --fint-params-path",
			"Note: skipping prewarm because --fint-params-path is set."
	case unresolvedMainPb != "":
		return "--prewarm cannot be combined with unresolved --main-pb names; pass a GN label (e.g. //...) instead",
			"Note: skipping prewarm because --main-pb uses a product bundle name; pass a GN label (e.g. //...) to enable prewarming."
	case len(args.ideFiles) > 0 || len(args.jsonIDEScripts) > 0:
		return "--prewarm cannot be combined with --ide or --json-ide-script",
			"Note: skipping prewarm because --ide or --json-ide-script is set."
	default:
		return "", ""
	}
}

// hasFxSubcommand reports whether `fx <cmdName>` is available in checkoutDir,
// matching the registry and legacy devshell discovery in
// //tools/devshell/fx_cli/locator.py.
func hasFxSubcommand(checkoutDir, cmdName string) bool {
	var devshellDirs []string
	if entries, err := os.ReadDir(filepath.Join(checkoutDir, "vendor")); err == nil {
		for _, entry := range entries {
			vendorDir := filepath.Join(checkoutDir, "vendor", entry.Name())
			if info, err := os.Stat(vendorDir); err == nil && info.IsDir() {
				devshellDirs = append(devshellDirs, filepath.Join(vendorDir, "scripts", "devshell"))
			}
		}
	}
	devshellDirs = append(devshellDirs, filepath.Join(checkoutDir, "tools", "devshell"))

	for _, dir := range devshellDirs {
		if registryHasCommand(filepath.Join(dir, "fx_host_tools.json"), cmdName) {
			return true
		}
		for _, subDir := range []string{dir, filepath.Join(dir, "contrib")} {
			if isExecutableFile(filepath.Join(subDir, cmdName)) || isRegularFile(filepath.Join(subDir, cmdName+".fx")) {
				return true
			}
		}
	}
	return false
}

func registryHasCommand(path, cmdName string) bool {
	data, err := os.ReadFile(path)
	if err != nil {
		return false
	}
	var entries map[string]json.RawMessage
	if err := json.Unmarshal(data, &entries); err != nil {
		return false
	}
	raw, ok := entries[cmdName]
	if !ok {
		return false
	}
	trimmed := strings.TrimSpace(string(raw))
	return trimmed != "" && trimmed != "null"
}

func isRegularFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular()
}

func isExecutableFile(path string) bool {
	info, err := os.Stat(path)
	return err == nil && info.Mode().IsRegular() && info.Mode()&0o111 != 0
}

func resolvePrewarmCommand(checkoutDir string) ([]string, bool) {
	if !hasFxSubcommand(checkoutDir, prewarmSubcommand) {
		return nil, false
	}
	return []string{
		filepath.Join(checkoutDir, "scripts", "fx-reentry"),
		prewarmSubcommand,
		"pull",
		"--lkgb",
	}, true
}

func buildDirPrewarmState(buildDir string) (hasBuildNinja bool, isNonEmpty bool, err error) {
	if exists, err := osmisc.FileExists(filepath.Join(buildDir, "build.ninja")); err != nil {
		return false, false, err
	} else if exists {
		return true, true, nil
	}
	empty, err := osmisc.DirIsEmpty(buildDir)
	if err != nil {
		return false, false, err
	}
	return false, !empty, nil
}

func tryPrewarmBuildDir(
	ctx context.Context,
	args *setArgs,
	staticSpec *fintpb.Static,
	contextSpec *fintpb.Context,
	unresolvedMainPb string,
	formatArgsFn formatArgsFunc,
	runner subprocessRunner,
) (bool, error) {
	failOrSkip := func(explicitErr error, fallbackMsg string) (bool, error) {
		if args.prewarm == prewarmExplicit {
			return false, explicitErr
		}
		if fallbackMsg != "" {
			fmt.Fprintln(os.Stderr, fallbackMsg)
		}
		return false, nil
	}

	if errMsg, skipNote := prewarmFlagConflict(args, unresolvedMainPb); errMsg != "" {
		return failOrSkip(errors.New(errMsg), skipNote)
	}

	hasBuildNinja, isNonEmpty, err := buildDirPrewarmState(contextSpec.BuildDir)
	if err != nil {
		return false, fmt.Errorf("failed to inspect build directory %s: %w", contextSpec.BuildDir, err)
	}
	if hasBuildNinja {
		if args.prewarm == prewarmExplicit {
			fmt.Fprintln(os.Stderr, "Note: skipping prewarm because build.ninja already exists.")
		}
		return false, nil
	}

	providerCmd, ok := resolvePrewarmCommand(args.checkoutDir)
	if !ok {
		return failOrSkip(
			errors.New("--prewarm requires a prewarm provider (fx remote-build is not available in this checkout)"),
			"",
		)
	}

	formattedArgs, err := formatArgsFn(ctx, staticSpec, contextSpec, args.skipLocalArgs, args.assemblyOverrideStrings)
	if err != nil {
		if ctx.Err() != nil {
			return false, ctx.Err()
		}
		return failOrSkip(
			fmt.Errorf("failed to format GN args for --prewarm: %w", err),
			fmt.Sprintf("Warning: failed to format GN args for prewarm (%v); falling back to gn gen.", err),
		)
	}

	tmpDir, err := os.MkdirTemp("", "fx-set-prewarm-*")
	if err != nil {
		return false, err
	}
	defer os.RemoveAll(tmpDir)

	argsFile := filepath.Join(tmpDir, "args.gn")
	if err := os.WriteFile(argsFile, []byte(formattedArgs), 0o644); err != nil {
		return false, err
	}

	cmd := append([]string{}, providerCmd...)
	cmd = append(cmd,
		"--args-gn-file", argsFile,
		"--no-use",
	)
	if isNonEmpty {
		cmd = append(cmd, "--force")
	}

	runErr := runner.Run(ctx, cmd, subprocess.RunOptions{
		Dir:    args.checkoutDir,
		Env:    []string{fmt.Sprintf("%s=%s", buildDirEnvVar, args.buildDir)},
		Stdout: os.Stdout,
		Stderr: os.Stderr,
	})
	if runErr != nil {
		if ctx.Err() != nil {
			return false, ctx.Err()
		}
		var exitErr interface{ ExitCode() int }
		if errors.As(runErr, &exitErr) && exitErr.ExitCode() == prewarmExitNoSnapshot {
			return false, nil
		}
		return failOrSkip(
			fmt.Errorf("prewarm failed (re-run without --prewarm to fall back to gn gen): %w", runErr),
			fmt.Sprintf("Warning: prewarm failed (%v); falling back to gn gen.", runErr),
		)
	}
	return true, nil
}

func executeSet(
	ctx context.Context,
	args *setArgs,
	staticSpec *fintpb.Static,
	contextSpec *fintpb.Context,
	unresolvedMainPb string,
	fx *fxRunner,
	formatArgsFn formatArgsFunc,
	fintSetFn fintSetFunc,
) error {
	runFintSet := true
	if args.prewarm != prewarmOff {
		hit, err := tryPrewarmBuildDir(
			ctx, args, staticSpec, contextSpec, unresolvedMainPb, formatArgsFn, fx.sr,
		)
		if err != nil {
			return err
		}
		if hit {
			runFintSet = false
		}
	}

	if runFintSet {
		if unresolvedMainPb == "" {
			// For the "normal" case where --main-pb is a label (or not set), we can run fint.Set once.
			if _, err := fintSetFn(ctx, staticSpec, contextSpec, args.skipLocalArgs, args.assemblyOverrideStrings); err != nil {
				return err
			}
		} else {
			// if the --main-pb is specified as a name, we need to run GN twice, with slightly different
			// arguments.

			// First, run without any overrides so that we can generate the list of product bundles.
			if _, err := fintSetFn(ctx, staticSpec, contextSpec, args.skipLocalArgs, []string{}); err != nil {
				return err
			}

			// Resolve the product bundle name now that we can do so.
			label, err := resolveProductBundleName(args.checkoutDir, args.buildDir, unresolvedMainPb)
			if err != nil {
				return err
			}
			staticSpec.MainPbLabel = label

			// Re-run fint.Set to update args.gn with the correct main_pb_label, and now pass the assembly
			// overrides if they were provided.
			if _, err := fintSetFn(ctx, staticSpec, contextSpec, args.skipLocalArgs, args.assemblyOverrideStrings); err != nil {
				return err
			}

			fmt.Printf("\n[Tip]: Pass the full label (e.g. `--main-pb %s`) to skip the extra gn gen pass, and speed up `fx set`.\n", label)
		}
	}

	// Set the build dir used by subsequent fx commands.
	buildDir := contextSpec.BuildDir
	if relBuildDir, err := filepath.Rel(contextSpec.CheckoutDir, contextSpec.BuildDir); err == nil {
		buildDir = relBuildDir
	}
	if !args.noChangeEnv {
		if err := fx.run(ctx, "use", buildDir); err != nil {
			return fmt.Errorf("failed to set build directory: %w", err)
		}
	}
	return nil
}

type prewarmMode int

const (
	prewarmOff prewarmMode = iota
	prewarmAuto
	prewarmExplicit
)

type setArgs struct {
	verbose        bool
	fintParamsPath string

	checkoutDir   string
	buildDir      string
	skipLocalArgs bool
	noChangeEnv   bool
	prewarm       prewarmMode

	// Flags passed to GN.
	board     string
	product   string
	useCcache bool
	noCcache  bool
	ccacheDir string

	// rbeMode selects a preset of RBE configurations.
	// see build/toolchain/rbe_modes.gni.
	rbeMode string

	enableRustRbe bool

	enableLinkRbe  bool
	enableBazelRbe bool

	enableCxxRbe  bool
	disableCxxRbe bool

	buildEventService string

	mainPbLabel string

	includeClippy bool

	compilationMode string
	netboot         bool
	cargoTOMLGen    bool
	jsonIDEScripts  []string
	targetLabels    []string
	hostLabels      []string
	testLabels      []string
	variants        []string
	fuzzSanitizers  []string
	ideFiles        []string
	gnArgs          []string

	assemblyOverrideStrings []string
}

func parseArgsAndEnv(args []string, env map[string]string) (*setArgs, error) {
	cmd := &setArgs{}

	cmd.checkoutDir = env[checkoutDirEnvVar]
	if cmd.checkoutDir == "" {
		return nil, fmt.Errorf("%s env var must be set", checkoutDirEnvVar)
	}
	cmd.ccacheDir = env[ccacheDirEnvVar] // Not required.

	cmd.buildDir = env[buildDirEnvVar] // Not required.

	flagSet := flag.NewFlagSet("fx set", flag.ExitOnError)
	// TODO(olivernewman): Decide whether to have this tool print usage or
	// to let //tools/devshell/set handle usage.
	flagSet.Usage = func() {}
	// We log a final error to stderr, so no need to have pflag print
	// intermediate errors.
	flagSet.SetOutput(io.Discard)

	flagSet.BoolVar(&cmd.skipLocalArgs, "skip-local-args", false, "")
	flagSet.BoolVar(&cmd.noChangeEnv, "no-change-env", false, "Do not configure global .fx-build-dir or symlink")
	var prewarmFlag bool
	flagSet.BoolVar(&prewarmFlag, "prewarm", false, "")
	flagSet.StringVar(&cmd.buildDir, "dir", cmd.buildDir, "")

	var autoDir = true // default to automatically creating a named build directory

	// Help strings don't matter because `fx set -h` uses the help text from
	// //tools/devshell/set, which should be kept up to date with these flags.
	flagSet.BoolVar(&cmd.verbose, "verbose", false, "")
	flagSet.StringVar(&cmd.fintParamsPath, "fint-params-path", "", "")
	flagSet.BoolVar(&cmd.useCcache, "ccache", false, "")
	flagSet.BoolVar(&cmd.noCcache, "no-ccache", false, "")
	flagSet.BoolVar(&cmd.includeClippy, "include-clippy", true, "")

	flagSet.StringVar(&cmd.rbeMode, "rbe-mode", defaultRbeMode, "")
	flagSet.BoolVar(&cmd.enableRustRbe, "rust-rbe", false, "")
	flagSet.BoolVar(&cmd.enableCxxRbe, "cxx-rbe", false, "")
	flagSet.BoolVar(&cmd.disableCxxRbe, "no-cxx-rbe", false, "")
	flagSet.BoolVar(&cmd.enableLinkRbe, "link-rbe", false, "")
	flagSet.BoolVar(&cmd.enableBazelRbe, "bazel-rbe", false, "")

	flagSet.StringVar(&cmd.buildEventService, "bes", "", "")

	flagSet.StringVar(&cmd.mainPbLabel, "main-pb", "", "")

	flagSet.StringVar(&cmd.compilationMode, "compilation-mode", defaultCompilationMode, "")

	flagSet.StringVar(&cmd.compilationMode, "release", defaultCompilationMode, "")
	flagSet.Lookup("release").NoOptDefVal = "release"

	flagSet.StringVar(&cmd.compilationMode, "debug", defaultCompilationMode, "")
	flagSet.Lookup("debug").NoOptDefVal = "debug"

	flagSet.StringVar(&cmd.compilationMode, "balanced", defaultCompilationMode, "")
	flagSet.Lookup("balanced").NoOptDefVal = "balanced"

	flagSet.StringVar(&cmd.compilationMode, "sanitizer", defaultCompilationMode, "")
	flagSet.Lookup("sanitizer").NoOptDefVal = "sanitizer"
	flagSet.BoolVar(&cmd.cargoTOMLGen, "cargo-toml-gen", false, "")
	flagSet.StringSliceVar(&cmd.jsonIDEScripts, "json-ide-script", []string{}, "")
	flagSet.StringSliceVar(&cmd.targetLabels, "with", []string{}, "")
	flagSet.StringSliceVar(&cmd.hostLabels, "with-host", []string{}, "")
	flagSet.StringSliceVar(&cmd.testLabels, "with-test", []string{}, "")
	flagSet.StringSliceVar(&cmd.variants, "variant", []string{}, "")
	flagSet.StringSliceVar(&cmd.fuzzSanitizers, "fuzz-with", []string{}, "")
	flagSet.StringSliceVar(&cmd.ideFiles, "ide", []string{}, "")
	// Unlike StringSliceVar, StringArrayVar doesn't split flag values at
	// commas. Commas are syntactically significant in GN, so they should be
	// preserved rather than interpreting them as value separators.
	flagSet.StringArrayVar(&cmd.gnArgs, "args", []string{}, "")

	flagSet.StringSliceVar(&cmd.assemblyOverrideStrings, "assembly-override", []string{}, "")

	if err := flagSet.Parse(args); err != nil {
		return nil, err
	}

	cmd.prewarm = resolvePrewarmMode(flagSet.Changed("prewarm"), prewarmFlag, cmd.checkoutDir, env)

	if env["FUCHSIA_BUILD_DIR_FROM_FX"] != "" && flagSet.Changed("dir") {
		return nil, fmt.Errorf("cannot specify --dir both as global flag and as subcommand flag")
	}

	// Check and rebase if buildDir is an absolute path.
	if filepath.IsAbs(cmd.buildDir) {
		if !strings.HasPrefix(cmd.buildDir, cmd.checkoutDir+"/") {
			return nil, fmt.Errorf("build dir %q is not under checkout dir %q", cmd.buildDir, cmd.checkoutDir)
		}
		var err error
		cmd.buildDir, err = filepath.Rel(cmd.checkoutDir, cmd.buildDir)
		if err != nil {
			return nil, fmt.Errorf("rebasing build dir to check out dir: %v", err)
		}
	}

	modesSet := 0
	for _, f := range []string{"release", "debug", "balanced", "sanitizer", "compilation-mode"} {
		if flagSet.Changed(f) {
			modesSet++
		}
	}
	if modesSet > 1 {
		return nil, fmt.Errorf("Only one of --release, --debug, --balanced, --sanitizer, or --compilation-mode can be specified.")
	}

	switch cmd.compilationMode {
	case "release", "debug", "balanced", "sanitizer":
	default:
		return nil, fmt.Errorf("Invalid --compilation-mode: %q. Valid values are 'release', 'balanced', 'debug', 'sanitizer'.", cmd.compilationMode)
	}

	if cmd.prewarm == prewarmExplicit {
		var unresolvedMainPb string
		if isUnresolvedMainPb(cmd.mainPbLabel) {
			unresolvedMainPb = cmd.mainPbLabel
		}
		if errMsg, _ := prewarmFlagConflict(cmd, unresolvedMainPb); errMsg != "" {
			return nil, errors.New(errMsg)
		}
	}

	if cmd.buildDir != "" {
		autoDir = false
	}

	if cmd.buildDir == symlinkBuildDir {
		// If the developer wants to use out/default as the out dir, and we had been using `symlinkBuildDir` as a symlink, unlink it.
		userSpecifiedPath := filepath.Join(cmd.checkoutDir, cmd.buildDir)
		symlink, err := isSymlink(userSpecifiedPath)
		if err != nil {
			return nil, err
		}
		if symlink {
			if err := os.Remove(userSpecifiedPath); err != nil {
				return nil, fmt.Errorf("failed to unlink: %+v", err)
			}
		}
	}

	// If a fint params file was specified then no other arguments are required,
	// so no need to validate them.
	if cmd.fintParamsPath != "" {
		if cmd.buildDir == "" {
			return nil, fmt.Errorf("build directory must be set (e.g. through --dir) when --fint-params-path is set")
		}
		return cmd, nil
	}

	if cmd.useCcache && cmd.noCcache {
		return nil, fmt.Errorf("--ccache and --no-ccache are mutually exclusive")
	}

	if cmd.enableCxxRbe && cmd.useCcache {
		return nil, fmt.Errorf("--cxx-rbe and --use-ccache are mutually exclusive")
	}
	if cmd.enableCxxRbe && cmd.disableCxxRbe {
		return nil, fmt.Errorf("--cxx-rbe and --no-cxx-rbe are mutually exclusive")
	}

	if flagSet.NArg() == 0 {
		return nil, fmt.Errorf("missing a PRODUCT.BOARD argument")
	} else if flagSet.NArg() > 1 {
		return nil, fmt.Errorf("only one positional PRODUCT.BOARD argument allowed")
	}

	productDotBoard := flagSet.Arg(0)
	productAndBoard := strings.Split(productDotBoard, ".")
	if len(productAndBoard) != 2 {
		return nil, fmt.Errorf("unable to parse PRODUCT.BOARD: %q", productDotBoard)
	}
	cmd.product, cmd.board = productAndBoard[0], productAndBoard[1]

	if autoDir {
		for _, variant := range cmd.variants {
			if strings.Contains(variant, "/") {
				return nil, fmt.Errorf("This variant builds cannot be automatically named. Please specify a directory name with fx --dir")
			}
		}
		nameComponents := []string{productDotBoard}
		nameComponents = append(nameComponents, cmd.variants...)
		nameComponents = append(nameComponents, cmd.compilationMode)
		cmd.buildDir = filepath.Join("out", strings.Join(nameComponents, "-"))
	}
	message := "The build directory for this build is " + cmd.buildDir + "\n"

	// TODO(https://fxbug.dev/396658029): Clippy actually does not play nicely
	// with variants at the moment; defaulting to true in that case results in
	// `gen` error.
	if !flagSet.Changed("include-clippy") && len(cmd.variants) > 0 {
		message += "Warning: auto-disabling Clippy due to variant selection (see https://fxbug.dev/396658029)\n"
		cmd.includeClippy = false
	}

	hostname, _ := os.Hostname()
	isVirtual := strings.HasSuffix(hostname, "c.googlers.com")
	isCorp := strings.HasSuffix(hostname, ".corp.google.com")
	if isVirtual || isCorp {
		cores := runtime.NumCPU()
		cpuNudge, _ := isNudgeOn(env, "cpu_cores")
		if cores < 96 && cpuNudge {
			if isVirtual {
				message += "[Nudge] For faster builds, resize your machine to at least 96 cores (go/launch-specialist)\n"
			} else {
				message += "[Nudge] For faster builds, upgrade your machine to at least 96 cores (go/launch-specialist)\n"
			}
			message += "(Silence nudge with `ffx config set ffx.ui.nudges.cpu_cores false`)\n"
		}
	}

	balancedNudge, _ := isNudgeOn(env, "balanced")
	if cmd.compilationMode == "release" && balancedNudge {
		message += "[Nudge] You have set --release, consider --balanced: https://fuchsia.dev/fuchsia-src/development/build/overview#quick_comparison\n"
		message += "(Silence nudge with `ffx config set ffx.ui.nudges.balanced false`)\n"
	}
	fmt.Printf(message)
	return cmd, nil
}

// rbeIsSupported returns true if the RBE is supported on the current platform.
func rbeIsSupported() bool {
	return (runtime.GOOS == "linux") && (runtime.GOARCH == "amd64")
}

// rbeHostType returns the type of host that this appears to be, defaulting to
// "workstation".
func rbeHostType() string {
	cmd := exec.Command("vendor/google/scripts/devshell/detect-build-host-class")
	out, err := cmd.Output()
	if err != nil {
		return "workstation"
	} else {
		return strings.Split(string(out), "\n")[0]
	}
}

func constructStaticSpec(checkoutDir string, args *setArgs, canUseRbe bool) (*fintpb.Static, error) {
	productPath, err := findGNIFile(checkoutDir, "products", args.product)
	if err != nil {
		productPath, err = findGNIFile(checkoutDir, filepath.Join("products", "tests"), args.product)
	}
	if err != nil {
		return nil, fmt.Errorf("no such product %q", args.product)
	}
	boardPath, err := findGNIFile(checkoutDir, "boards", args.board)
	if err != nil {
		return nil, fmt.Errorf("no such board: %q", args.board)
	}

	compilationMode := fintpb.Static_COMPILATION_MODE_BALANCED
	switch args.compilationMode {
	case "release":
		compilationMode = fintpb.Static_COMPILATION_MODE_RELEASE
	case "debug":
		compilationMode = fintpb.Static_COMPILATION_MODE_DEBUG
	case "sanitizer":
		compilationMode = fintpb.Static_COMPILATION_MODE_SANITIZER
	}

	variants := args.variants
	for _, sanitizer := range args.fuzzSanitizers {
		variants = append(variants, fuzzerVariants(sanitizer)...)
	}

	gnArgs := args.gnArgs

	// fint already translates the *_rbe_enable variables into GN args.

	if args.buildEventService != "" {
		gnArgs = append(gnArgs, fmt.Sprintf("bazel_upload_build_events = \"%s\"", args.buildEventService))
	}

	if args.includeClippy {
		gnArgs = append(gnArgs, "include_clippy=true")
	}

	hostLabels := args.hostLabels
	if args.cargoTOMLGen {
		hostLabels = append(hostLabels, "//build/rust:cargo_toml_gen")
	}

	targetLabels := append(append([]string{}, args.targetLabels...), args.testLabels...)

	static := &fintpb.Static{
		Board:             boardPath,
		Product:           productPath,
		MainPbLabel:       args.mainPbLabel,
		CompilationMode:   compilationMode,
		TargetLabels:      targetLabels,
		HostLabels:        hostLabels,
		Variants:          variants,
		GnArgs:            gnArgs,
		RustRbeEnable:     args.enableRustRbe,
		LinkRbeEnable:     args.enableLinkRbe,
		BazelRbeEnable:    args.enableBazelRbe,
		BuildEventService: args.buildEventService,
		IdeFiles:          args.ideFiles,
		JsonIdeScripts:    args.jsonIDEScripts,
		ExportRustProject: true,
	}
	return applyRbeSettings(static, args, canUseRbe)
}

// Used for mocking in tests.
var probeXattr = probeXattrSupport

func applyRbeSettings(static *fintpb.Static, args *setArgs, canUseRbe bool) (*fintpb.Static, error) {
	rbeSupported := rbeIsSupported()
	rbeMode := args.rbeMode
	if rbeMode == "auto" {
		if rbeSupported && canUseRbe {
			rbeMode = rbeHostType()
		} else {
			rbeMode = "off"
		}
	}

	// Check for RBE eligibility.
	requestedAnyRbe := rbeMode != "off" || args.enableCxxRbe || args.enableRustRbe || args.enableLinkRbe || args.enableBazelRbe
	if requestedAnyRbe {
		if !rbeSupported {
			return nil, fmt.Errorf("Sorry, RBE is only supported on linux-x64 at this time.")
		}
		if !canUseRbe {
			fmt.Println("Note: RBE is not publicly accessible at this time.")
		}
	}

	var (
		// These variables eventually represent our final decisions of whether
		// to use a compiler prefix, since the logic is somewhat convoluted.
		useCxxRbeFinal bool
		useCcacheFinal bool
	)

	// Check CCACHE_DIR if it is specified.
	if !(args.useCcache || args.noCcache) {
		if args.ccacheDir != "" {
			isDir, err := osmisc.IsDir(args.ccacheDir)
			if err != nil {
				return nil, fmt.Errorf("failed to check existence of $%s: %w", ccacheDirEnvVar, err)
			}
			if !isDir {
				return nil, fmt.Errorf("$%s=%s does not exist or is a regular file", ccacheDirEnvVar, args.ccacheDir)
			}
			useCcacheFinal = true
		}
	}

	if args.enableCxxRbe {
		useCxxRbeFinal = true
	}

	if args.useCcache {
		useCcacheFinal = true
	} else if args.noCcache {
		useCcacheFinal = false
	}

	gnArgs := static.GnArgs
	if useCcacheFinal {
		gnArgs = append(gnArgs, "use_ccache=true")
	}

	// Always write out rbe_mode, even if it is the default "off".
	// This makes it easier for users to `fx args` and edit.
	gnArgs = append(gnArgs, fmt.Sprintf("rbe_mode=\"%s\"", rbeMode))

	static.GnArgs = gnArgs
	static.CxxRbeEnable = useCxxRbeFinal

	buildDirAbs := filepath.Join(args.checkoutDir, args.buildDir)
	if supported, err := probeXattr(buildDirAbs); err == nil && !supported {
		static.DisableXattrForRbe = true
	}

	return static, nil
}

// fuzzerVariants produces the variants for enabling a sanitizer on fuzzers.
func fuzzerVariants(sanitizer string) []string {
	return []string{
		fmt.Sprintf(`{variant="%s-fuzzer" target_type=["fuzzer_engine"]}`, sanitizer),
		fmt.Sprintf(`{variant="%s-fuzzer" target_type=["executable"]}`, sanitizer),
		// TODO(https://fxbug.dev/42113953): Fuzzers need a version of libfdio.so that is sanitized,
		// but doesn't collect coverage data.
		fmt.Sprintf(`{variant="%s" label=["//sdk/lib/fdio"]}`, sanitizer),
	}
}

// findGNIFile returns the relative path to a board or product file in a
// checkout, given a basename. It checks the root of the checkout as well as
// each vendor/* directory for a file matching "<dirname>/<basename>.gni", e.g.
// "boards/core.gni".
func findGNIFile(checkoutDir, dirname, basename string) (string, error) {
	dirs, err := filepath.Glob(filepath.Join(checkoutDir, "vendor", "*", dirname))
	if err != nil {
		return "", err
	}
	// Prefer vendor products in alphabetical order.
	sort.Strings(dirs)
	dirs = append(dirs, filepath.Join(checkoutDir, dirname))

	for _, dir := range dirs {
		path := filepath.Join(dir, fmt.Sprintf("%s.gni", basename))
		exists, err := osmisc.FileExists(path)
		if err != nil {
			return "", err
		}
		if exists {
			return filepath.Rel(checkoutDir, path)
		}
	}

	return "", fmt.Errorf("no such file %s.gni", basename)
}

func allEnvVars() map[string]string {
	env := make(map[string]string)
	for _, keyAndValue := range os.Environ() {
		parts := strings.SplitN(keyAndValue, "=", 2)
		key, val := parts[0], parts[1]
		env[key] = val
	}
	return env
}

// canAccessRbe returns true if there is evidence from the user's environment
// and source checkout that suggests they have RBE access privileges.
// Note: This is not perfect because it does not actually check against ACL
// but it avoids the problem of external developers accidentally
// configuring use of RBE.
// TODO(b/356896318): distinguish between cache-reading and remote execution
// privileges.
func canAccessRbe(ctx context.Context, checkoutDir string) (bool, error) {
	cmd := exec.CommandContext(ctx, "git", "remote", "-v")
	cmd.Dir = filepath.Join(checkoutDir, "integration")
	out, err := cmd.Output()
	if err != nil {
		return false, err
	}
	lines := strings.Split(string(out), "\n")
	// Check all remotes.  If any have SSO or RPC access, then assume user
	// can access RBE.
	for _, line := range lines {
		fields := strings.Fields(line)
		// Expect lines like:
		//   "origin	sso://.../integration (fetch)"
		// or
		//   "origin	rpc://.../integration (fetch)"
		// or
		//   "origin	https://.../integration (fetch)"
		if len(fields) >= 2 && (strings.HasPrefix(fields[1], "sso://") || strings.HasPrefix(fields[1], "rpc://")) {
			return true, nil
		}
	}
	return false, nil
}

// isSymlink returns true if the path is a symlink,
// it returns false if the path doesn't exist.
func isSymlink(path string) (bool, error) {
	fileInfo, err := os.Lstat(path)
	if err != nil {
		if os.IsNotExist(err) {
			return false, nil
		}
		return false, fmt.Errorf("error checking path %s: %w", path, err)
	}
	isLink := fileInfo.Mode()&os.ModeSymlink != 0
	return isLink, nil
}

func resolveProductBundleName(checkoutDir, buildDir, name string) (string, error) {
	pbPath := filepath.Join(checkoutDir, buildDir, productBundlesFile)
	data, err := os.ReadFile(pbPath)
	if err != nil {
		return "", fmt.Errorf("failed to read %s: %w", pbPath, err)
	}

	var bundles []productBundle
	if err := json.Unmarshal(data, &bundles); err != nil {
		return "", fmt.Errorf("failed to parse %s: %w", pbPath, err)
	}

	for _, b := range bundles {
		if b.Name == name {
			label := strings.Split(b.Label, "(")[0]
			return label, nil
		}
	}

	var availableNames []string
	for _, b := range bundles {
		availableNames = append(availableNames, b.Name)
	}
	sort.Strings(availableNames)
	return "", fmt.Errorf("product bundle %q not found in %s\nAvailable product bundles:\n  %s", name, pbPath, strings.Join(availableNames, "\n  "))
}

func isNudgeOn(env map[string]string, nudge string) (bool, error) {
	nudge_string := "ffx.ui.nudges." + nudge
	fxPath := filepath.Join(env[checkoutDirEnvVar], "scripts", "fx")
	cmd := exec.Command(fxPath, "host-tool", "--no-build", "ffx", "config", "get", nudge_string)
	cmd.Dir = env[checkoutDirEnvVar]
	out, err := cmd.Output()
	if err == nil {
		return strconv.ParseBool(strings.TrimSpace(string(out)))
	} else {
		// When ffx is not yet built (--no-build exits with status 2), or when
		// the nudge config key is unset (ffx config get exits with status 2),
		// err != nil. We intentionally return true so nudges default to enabled
		// without building ffx.
		return true, err
	}
}
