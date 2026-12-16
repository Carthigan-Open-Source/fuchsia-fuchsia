// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Package ffxutil provides support for running ffx commands.
package ffxutil

import (
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"maps"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"time"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil/constants"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/subprocess"
)

const (
	// The name of the snapshot zip file that gets outputted by `ffx target snapshot`.
	// Keep in sync with //src/developer/ffx/plugins/target/snapshot/src/lib.rs.
	snapshotZipName = "snapshot.zip"

	// The environment variable that ffx uses to create an isolated instance.
	FFXIsolateDirEnvKey = "FFX_ISOLATE_DIR"

	// The name of the ffx env config file.
	ffxEnvFilename = ".ffx_env"

	// The name of the strict-mode target registry file inside $SHARED_DATA.
	// Keep in sync with //src/developer/ffx/data/config.json.
	registeredTargetsFilename = "targets.json"
)

type FFXInvokeMode int

const (
	UseFFXLegacy FFXInvokeMode = iota
	UseFFXStrict
)

type LogLevel string

const (
	Off   LogLevel = "Off"
	Error LogLevel = "Error"
	Warn  LogLevel = "Warn"
	Info  LogLevel = "Info"
	Debug LogLevel = "Debug"
	Trace LogLevel = "Trace"
)

type ffxCmdBuilder interface {
	// Build an ffx command with appropriate additional arguments
	command(ffxPath string, args []string) []string
	// Build an ffx command with appropriate additional arguments and specific config values
	commandWithConfigs(ffxPath string, args []string, configs map[string]any) []string
	// Store the configuration for future ffx invocations
	setConfigMap(user, global map[string]any) error
	// Get the config map
	getConfigMap() map[string]any
	// Add an individual mapping to the configuration
	setConfig(key, val string)
	// Return additional environment variables required by this runner
	env() []string
	// Return whether this builder is strict
	isStrict() bool
	// Return a copy of this builder with its own copy of the configuration map
	clone() ffxCmdBuilder
}

// legacyFfxCmdBuilder is a builder for ffx commands using the "legacy" approach:
// with isolate dirs, invoking `ffx config set` to specify configurations,
// etc. See strictFfxCmdBuilder for the alternate mechanism.
type legacyFfxCmdBuilder struct {
	isolateDir string
	configDir  string
}

func newLegacyFfxCmdBuilder(
	isolateDir string,
	configDir string,
) *legacyFfxCmdBuilder {
	return &legacyFfxCmdBuilder{
		isolateDir,
		configDir,
	}
}

func (b *legacyFfxCmdBuilder) command(ffxPath string, args []string) []string {
	return b.commandWithConfigs(ffxPath, args, map[string]any{})
}

func (b *legacyFfxCmdBuilder) commandWithConfigs(ffxPath string, args []string, configs map[string]any) []string {
	keys := make([]string, 0, len(configs))
	for key := range configs {
		keys = append(keys, key)
	}
	slices.Sort(keys)
	configArgs := []string{}
	for _, key := range keys {
		configArgs = append(configArgs, "-c", fmt.Sprintf("%s=%v", key, configs[key]))
	}
	args = append(configArgs, args...)
	return append([]string{ffxPath, "--isolate-dir", b.isolateDir}, args...)
}

func (b *legacyFfxCmdBuilder) setConfigMap(user, global map[string]any) error {
	ffxEnvFilepath := filepath.Join(b.configDir, ffxEnvFilename)
	globalConfigFilepath := filepath.Join(b.configDir, "global_config.json")
	userConfigFilepath := filepath.Join(b.configDir, "user_config.json")
	ffxEnvSettings := map[string]any{
		"user":   userConfigFilepath,
		"global": globalConfigFilepath,
	}
	if err := writeConfigFile(globalConfigFilepath, global); err != nil {
		return fmt.Errorf("failed to write ffx global config at %s: %w", globalConfigFilepath, err)
	}
	if err := writeConfigFile(userConfigFilepath, user); err != nil {
		return fmt.Errorf("failed to write ffx user config at %s: %w", userConfigFilepath, err)
	}
	if err := writeConfigFile(ffxEnvFilepath, ffxEnvSettings); err != nil {
		return fmt.Errorf("failed to write ffx env file at %s: %w", ffxEnvFilepath, err)
	}
	return nil
}

// This should not be called. (Having this code run "ffx config get") would
// require invoking an external program, which is not the responsibility of
// an ffxCmdBuilder)
func (b *legacyFfxCmdBuilder) getConfigMap() map[string]any {
	panic("getConfigMap shouldn't be called with legacy ffx")
}

// This should not be called. (Having this code run "ffx config set") would
// require invoking an external program, which is not the responsibility of
// an ffxCmdBuilder)
func (b *legacyFfxCmdBuilder) setConfig(key, val string) {
	panic("setConfig shouldn't be called with legacy ffx")
}

func (b *legacyFfxCmdBuilder) env() []string {
	return []string{fmt.Sprintf("%s=%s", FFXIsolateDirEnvKey, b.isolateDir)}
}

func (f *legacyFfxCmdBuilder) isStrict() bool {
	return false
}

func (b *legacyFfxCmdBuilder) clone() ffxCmdBuilder {
	return newLegacyFfxCmdBuilder(b.isolateDir, b.configDir)
}

// strictFfxCmdBuilder is a builder for ffx commands using the 'strict"
// approach: no isolate dir, all required configs passed to the command,
// etc.
type strictFfxCmdBuilder struct {
	outputFile string
	configs    sync.Map
}

func newStrictFfxCmdBuilder(outputFile string) *strictFfxCmdBuilder {
	return &strictFfxCmdBuilder{outputFile: outputFile}
}

// Build the required command for a strict invocation. Note that the command
// may require the target, but the caller should have set that if so.
func (b *strictFfxCmdBuilder) command(ffxPath string, args []string) []string {
	return b.commandWithConfigs(ffxPath, args, map[string]any{})
}

// Build the required command for a strict invocation, including any invocation-specific config options.
// Note that the command may require the target, but the caller should have set that if so.
func (b *strictFfxCmdBuilder) commandWithConfigs(ffxPath string, args []string, configs map[string]any) []string {
	cmd := []string{ffxPath, "-o", b.outputFile, "--strict"}
	// Commands that support strict always need a machine argument. If none is supplied,
	// default to "json".
	// TODO(https://fxbug.dev/478137751): ffx usb-driver currently doesn't support using --machine
	// but botanist requires ffx to be run in strict mode. Remove this exception once usb-driver
	// support --machine.
	if !slices.Contains(args, "--machine") && !slices.Contains(args, "usb-driver") {
		cmd = append(cmd, "--machine", "json")
	}

	// TODO(slgrady): Eventually use the specific configs required for
	// particular commands. Unfortunately that information is not
	// available from ffx yet.
	mergedConfigs := make(map[string]any)
	b.configs.Range(func(k, v any) bool {
		mergedConfigs[k.(string)] = v
		return true
	})
	maps.Copy(mergedConfigs, configs)

	keys := make([]string, 0, len(mergedConfigs))
	for k := range mergedConfigs {
		keys = append(keys, k)
	}
	slices.Sort(keys)
	for _, k := range keys {
		cmd = append(cmd, "-c", fmt.Sprintf("%s=%v", k, mergedConfigs[k]))
	}
	return append(cmd, args...)
}

// Store the configuration for future invocations
// TODO(slgrady): change this function to take a single map of
// configuration options once we remove non-strict ffx invocations,
func (b *strictFfxCmdBuilder) setConfigMap(user, global map[string]any) error {
	// In strict mode, both user and global configurations are passed on the
	// command line, so there is no need to differentiate them, so we just merge
	// them here before saving them.
	// Overwrite global with user, in case there are duplicates. This
	// matches the priority of ffx config.
	for k, v := range user {
		global[k] = v
	}
	// Strip out certain configs that don't apply to strict invocations
	// TODO(slgrady): remove this code once we remove non-strict ffx invocations.
	delete(global, "ffx.isolated")

	for k, v := range global {
		b.configs.Store(k, v)
	}
	return nil
}

func (b *strictFfxCmdBuilder) getConfigMap() map[string]any {
	m := make(map[string]any)
	b.configs.Range(func(k, v any) bool {
		m[k.(string)] = v
		return true
	})
	return m
}

func (b *strictFfxCmdBuilder) setConfig(key, val string) {
	b.configs.Store(key, val)
}

func (b *strictFfxCmdBuilder) env() []string {
	return []string{}
}

func (f *strictFfxCmdBuilder) isStrict() bool {
	return true
}

func (b *strictFfxCmdBuilder) clone() ffxCmdBuilder {
	cloned := newStrictFfxCmdBuilder(b.outputFile)
	b.configs.Range(func(k, v any) bool {
		cloned.configs.Store(k, cloneConfigValue(v))
		return true
	})
	return cloned
}

// cloneConfigValue returns a deep copy of common slice and map config values.
// Other config value types (typically strings, bools, and numbers) are expected
// to be immutable.
func cloneConfigValue(v any) any {
	switch val := v.(type) {
	case []string:
		return slices.Clone(val)
	case []any:
		cloned := slices.Clone(val)
		for i, elem := range cloned {
			cloned[i] = cloneConfigValue(elem)
		}
		return cloned
	case map[string]string:
		return maps.Clone(val)
	case map[string]any:
		cloned := maps.Clone(val)
		for k, elem := range cloned {
			cloned[k] = cloneConfigValue(elem)
		}
		return cloned
	default:
		return v
	}
}

// FFXInstance takes in a path to the ffx tool and runs ffx commands with the provided config.
type FFXInstance struct {
	ctx     context.Context
	ffxPath string

	runner         *subprocess.Runner
	cmdBuilder     ffxCmdBuilder
	stdout         io.Writer
	stderr         io.Writer
	target         string
	env            []string
	sshInfo        SSHInfo
	sshKeysChecked bool
	sharedData     string
}

// RegisteredTarget represents a minimal target device record stored in
// $SHARED_DATA/targets.json for strict-mode target resolution.
// Keep in sync with RegisteredTarget in //src/developer/ffx/lib/target/src/registry.rs.
type RegisteredTarget struct {
	Nodename string `json:"nodename,omitempty"`
	ID       string `json:"id,omitempty"`
	Address  string `json:"address"`
}

// TargetListEntry represents a single target entry in the JSON array emitted
// by `ffx --machine json target list`.
// Keep in sync with JsonTarget in //src/developer/ffx/plugins/target/list/target_formatter/src/lib.rs.
type TargetListEntry struct {
	Nodename  string              `json:"nodename"`
	RCSState  string              `json:"rcs_state"`
	Serial    string              `json:"serial"`
	Addresses []TargetListAddress `json:"addresses"`
}

// TargetListAddress represents a single transport address of a target entry
// emitted by `ffx --machine json target list`. Only the fields needed to
// identify USB addresses are decoded.
// Keep in sync with JsonTargetAddress in //src/developer/ffx/plugins/target/list/target_formatter/src/lib.rs.
type TargetListAddress struct {
	Type string `json:"type"`
	CID  uint32 `json:"cid"`
}

// USBAddress returns the entry's first USB transport address formatted as a
// target address (`usb:cid:<cid>`), or an empty string if it has none.
func (e TargetListEntry) USBAddress() string {
	for _, a := range e.Addresses {
		if a.Type == "Usb" {
			return fmt.Sprintf("usb:cid:%d", a.CID)
		}
	}
	return ""
}

// NormalizedNodename returns the entry's nodename, or an empty string if ffx
// reported an unknown-target placeholder.
func (e TargetListEntry) NormalizedNodename() string { return normalizeUnknown(e.Nodename) }

// NormalizedSerial returns the entry's serial number, or an empty string if
// ffx reported an unknown-target placeholder.
func (e TargetListEntry) NormalizedSerial() string { return normalizeUnknown(e.Serial) }

// normalizeUnknown returns s, or an empty string if ffx reported an
// unknown-field placeholder ("<unknown>" or "<unknown-N>").
// Keep in sync with UNKNOWN in //src/developer/ffx/plugins/target/list/target_formatter/src/lib.rs.
func normalizeUnknown(s string) string {
	if strings.HasPrefix(s, "<unknown") {
		return ""
	}
	return s
}

// ConfigSettings contains settings to apply to the ffx configs at the specified config level.
type ConfigSettings struct {
	Level    string
	Settings map[string]any
}

// Output for get-artifacts
type ProductArtifacts struct {
	Ok struct {
		Paths []string `json:"paths"`
	} `json:"ok"`
	UserError struct {
		Message string `json:"message"`
	} `json:"user_error"`
	UnexpectedError struct {
		Message string `json:"message"`
	} `json:"unexpected_error"`
}

// If ffx outputs machine errors then this is the schema it is output in
type FfxMachineError struct {
	Type    string `json:"type"`
	Code    int    `json:"code"`
	Message string `json:"message"`
}

func (e *FfxMachineError) Error() string {
	return fmt.Sprintf("Error type \"%s\" with code %v, and message  \"\"%s",
		e.Type, e.Code, e.Message)
}

// Output for get-image-path
type ProductImagePath struct {
	Ok struct {
		Path string `json:"path"`
	} `json:"ok"`
	UserError struct {
		Message string `json:"message"`
	} `json:"user_error"`
	UnexpectedError struct {
		Message string `json:"message"`
	} `json:"unexpected_error"`
}

// FFXWithTarget returns a copy of the provided ffx instance associated with
// the provided target. This copy will run commands with the new target.
func FFXWithTarget(ffx *FFXInstance, target string) *FFXInstance {
	var cmdBuilder ffxCmdBuilder
	if ffx.cmdBuilder != nil {
		cmdBuilder = ffx.cmdBuilder.clone()
	}
	return &FFXInstance{
		ctx:            ffx.ctx,
		ffxPath:        ffx.ffxPath,
		runner:         ffx.runner,
		cmdBuilder:     cmdBuilder,
		stdout:         ffx.stdout,
		stderr:         ffx.stderr,
		target:         target,
		env:            ffx.env,
		sshInfo:        ffx.sshInfo,
		sshKeysChecked: ffx.sshKeysChecked,
		sharedData:     ffx.sharedData,
	}
}

// SSHInfo contains the pathnames of private and public keys. The requirements
// on the fields depened depend on the invoke-mode. When in strict, SshPriv
// must be specified, but SshPub can be empty. When in legacy mode, if either
// field is empty, the corresponding path will be inferred from ffx config.
type SSHInfo struct {
	SshPriv string
	SshPub  string
}

// NewFFXInstance creates an isolated FFXInstance.
func NewFFXInstance(
	ctx context.Context,
	ffxPath string,
	processDir string,
	env []string,
	target string,
	sshInfo *SSHInfo,
	outputDir string,
	invokeMode FFXInvokeMode,
	extraConfigSettings ...ConfigSettings,
) (*FFXInstance, error) {
	logger.Infof(ctx, "NewFFXInstance: ffx=%s dir=%s target=%s sshInfo=%v oDir=%s", ffxPath, processDir, target, sshInfo, outputDir)
	if ffxPath == "" {
		return nil, nil
	}
	absOutputDir, err := filepath.Abs(outputDir)
	if err != nil {
		return nil, err
	}
	if err := os.MkdirAll(absOutputDir, os.ModePerm); err != nil {
		return nil, err
	}

	absFFXPath, err := filepath.Abs(ffxPath)
	if err != nil {
		return nil, err
	}
	var cmdBuilder ffxCmdBuilder
	if invokeMode == UseFFXStrict {
		outputFile := filepath.Join(absOutputDir, "ffx.log")
		cmdBuilder = newStrictFfxCmdBuilder(outputFile)
	} else {
		cmdBuilder = newLegacyFfxCmdBuilder(
			absOutputDir,
			absOutputDir,
		)
	}
	env = append(os.Environ(), env...)
	env = append(env, cmdBuilder.env()...)
	ffx := &FFXInstance{
		ctx:        ctx,
		ffxPath:    absFFXPath,
		runner:     &subprocess.Runner{Dir: processDir, Env: env},
		cmdBuilder: cmdBuilder,
		stdout:     os.Stdout,
		stderr:     os.Stderr,
		target:     target,
		env:        env,
	}
	// Always make sure we have the ssh keys
	sshInfo, err = getOrBuildSshKeys(ctx, invokeMode, sshInfo, ffx)
	if err != nil {
		return nil, err
	}
	sshPriv, err := filepath.Abs(sshInfo.SshPriv)
	if err != nil {
		return nil, err
	}
	sshPub, err := filepath.Abs(sshInfo.SshPub)
	if err != nil {
		return nil, err
	}
	// Cache the ssh keys
	ffx.sshInfo = SSHInfo{SshPriv: sshPriv, SshPub: sshPub}
	userConfig, globalConfig := buildConfigs(absOutputDir, absFFXPath, ffx.sshInfo, extraConfigSettings)
	sharedData, ok := userConfig["shared_data"].(string)
	if !ok {
		return nil, fmt.Errorf("shared_data in userConfig is not a string")
	}
	ffx.sharedData = sharedData
	if err := cmdBuilder.setConfigMap(userConfig, globalConfig); err != nil {
		return nil, err
	}
	return ffx, nil
}

// Make sure we have valid ssh keys. The specific logic depends on whether the
// client has the keys to us or not, as well as whether we were invoked in
// "strict" mode.
func getOrBuildSshKeys(ctx context.Context, invokeMode FFXInvokeMode, sshInfo *SSHInfo, ffx *FFXInstance) (*SSHInfo, error) {
	if invokeMode != UseFFXStrict {
		// In legacy mode, we can build the keys ourselves, or the caller can provide
		// the private key, or both keys
		if sshInfo == nil {
			envInfo, err := ffx.getSshKeysFromEnvironment(ctx)
			if err != nil {
				return nil, err
			}
			sshInfo = &envInfo
		} else {
			if sshInfo.SshPriv == "" {
				privPath, err := ffx.getSshKeyFromEnvironment(ctx, "ssh.priv")
				if err != nil {
					return nil, fmt.Errorf("Couldn't get ssh private key from config: %w", err)
				}
				sshInfo.SshPriv = privPath
			}
			if sshInfo.SshPub == "" {
				pubPath, err := ffx.getSshKeyFromEnvironment(ctx, "ssh.pub")
				if pubPath == "" {
					pubPath = sshInfo.SshPriv + ".pub"
					logger.Debugf(ctx, "No ssh public key (%s), using %s", err, pubPath)
				}
				sshInfo.SshPub = pubPath
			}
		}
	} else {
		// In strict mode, the caller must provide the private key, and if they don't provide the public
		// key we'll assume it's <private> + ".pub"
		if sshInfo == nil {
			return nil, fmt.Errorf("SSH Key information must be provided when in strict mode")
		}
		if sshInfo.SshPriv == "" {
			return nil, fmt.Errorf("SSH Private Key information must be provided when in strict mode")
		}
		if sshInfo.SshPub == "" {
			sshInfo.SshPub = sshInfo.SshPriv + ".pub"
		}
	}
	// Make sure the keys exist and match
	if err := ffx.checkSpecificSshKeys(ctx, sshInfo.SshPriv, sshInfo.SshPub); err != nil {
		return nil, err
	}
	return sshInfo, nil
}

func buildConfigs(absOutputDir string, absFFXPath string, sshInfo SSHInfo, extraConfigSettings []ConfigSettings) (user, global map[string]any) {
	// Set these fields in the global config for tests that don't use this library
	// and don't set their own isolated env config.
	globalConfigSettings := map[string]any{
		// Aliases `ffx.analytics.disabled` to disable metrics in tests.
		"ffx.isolated": true,
	}
	userConfigSettings := map[string]any{
		"log.dir":                      filepath.Join(absOutputDir, "ffx_logs"),
		"ffx.subtool-search-paths":     filepath.Dir(absFFXPath),
		"test.experimental_json_input": true,
		"ssh.priv":                     sshInfo.SshPriv,
		"ssh.pub":                      sshInfo.SshPub,
		// Keep ffx's shared state, including emulator instances under
		// $SHARED_DATA/emu/instances, isolated inside absOutputDir. Callers can
		// still override emu.instance_dir via extraConfigSettings.
		"shared_data": filepath.Join(absOutputDir, "shared"),
	}
	for _, settings := range extraConfigSettings {
		if settings.Level == "global" {
			for key, val := range settings.Settings {
				globalConfigSettings[key] = val
			}
		} else {
			for key, val := range settings.Settings {
				userConfigSettings[key] = val
			}
		}
	}
	return userConfigSettings, globalConfigSettings
}

func writeConfigFile(configPath string, configSettings map[string]any) error {
	data := make(map[string]any)
	for key, val := range configSettings {
		parts := strings.Split(key, ".")
		datakey := data
		for i, subkey := range parts {
			if i == len(parts)-1 {
				datakey[subkey] = val
			} else {
				if _, ok := datakey[subkey]; !ok {
					datakey[subkey] = make(map[string]any)
				}
				datakey = datakey[subkey].(map[string]any)
			}
		}
	}
	j, err := json.MarshalIndent(data, "", "  ")
	if err != nil {
		return fmt.Errorf("marshal ffx config: %w", err)
	}
	if err := os.WriteFile(configPath, j, 0o600); err != nil {
		return fmt.Errorf("writing ffx config to file: %w", err)
	}
	return nil
}

func (f *FFXInstance) Env() []string {
	return f.env
}

func (f *FFXInstance) SharedData() string {
	return f.sharedData
}

// registeredTargetsPath returns the path to $SHARED_DATA/targets.json, or an
// error if shared_data is not configured.
func (f *FFXInstance) registeredTargetsPath() (string, error) {
	if f.sharedData == "" {
		return "", fmt.Errorf("shared_data directory is not configured")
	}
	return filepath.Join(f.sharedData, registeredTargetsFilename), nil
}

// RegisterTargets atomically writes the given target records to
// $SHARED_DATA/targets.json. Every record must have an address and at least one
// of a nodename or ID, since ffx fails to load the whole registry if any entry
// has an unparsable address.
func (f *FFXInstance) RegisterTargets(targets []RegisteredTarget) error {
	path, err := f.registeredTargetsPath()
	if err != nil {
		return err
	}
	if targets == nil {
		targets = []RegisteredTarget{}
	}
	for _, t := range targets {
		if t.Address == "" {
			return fmt.Errorf("registered target %+v has no address", t)
		}
		if t.Nodename == "" && t.ID == "" {
			return fmt.Errorf("registered target %+v has neither a nodename nor an ID", t)
		}
	}
	if err := os.MkdirAll(f.sharedData, os.ModePerm); err != nil {
		return fmt.Errorf("creating shared_data dir: %w", err)
	}
	data, err := json.MarshalIndent(targets, "", "  ")
	if err != nil {
		return fmt.Errorf("marshaling registered targets: %w", err)
	}
	tmpFile, err := os.CreateTemp(f.sharedData, ".targets.json.*")
	if err != nil {
		return fmt.Errorf("creating temp targets.json: %w", err)
	}
	tmpPath := tmpFile.Name()
	tmpFile.Close()
	// Removing the temp file after a successful rename fails harmlessly.
	defer os.Remove(tmpPath)
	if err := os.WriteFile(tmpPath, data, 0o644); err != nil {
		return fmt.Errorf("writing temp targets.json: %w", err)
	}
	if err := os.Rename(tmpPath, path); err != nil {
		return fmt.Errorf("renaming temp targets.json: %w", err)
	}
	return nil
}

// LoadRegisteredTargets reads target records from $SHARED_DATA/targets.json.
// If the registry file does not exist, the returned error wraps os.ErrNotExist.
func (f *FFXInstance) LoadRegisteredTargets() ([]RegisteredTarget, error) {
	path, err := f.registeredTargetsPath()
	if err != nil {
		return nil, err
	}
	data, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	var targets []RegisteredTarget
	if err := json.Unmarshal(data, &targets); err != nil {
		return nil, fmt.Errorf("unmarshaling %s: %w", path, err)
	}
	return targets, nil
}

// upsertRegisteredTargets merges target into existing and returns the updated
// slice. An entry matches if it has the same non-empty ID, or if it has the
// same non-empty Nodename, no conflicting ID, and is the only entry with that
// Nodename (several targets, such as emulators, may share a nodename). Multiple
// matching entries are coalesced into one, and ID or Nodename fields left empty
// on target are filled in from the matched entries.
func upsertRegisteredTargets(existing []RegisteredTarget, target RegisteredTarget) []RegisteredTarget {
	nameUnique := false
	if target.Nodename != "" {
		count, renamed := 0, false
		for _, entry := range existing {
			if entry.Nodename == target.Nodename {
				count++
			}
			// An entry with the same ID but a different nodename means the target
			// was renamed, so a nodename-only match could merge distinct targets.
			if target.ID != "" && entry.ID == target.ID && entry.Nodename != "" && entry.Nodename != target.Nodename {
				renamed = true
			}
		}
		nameUnique = count == 1 && !renamed
	}

	merged, matchedIdx := target, -1
	updated := make([]RegisteredTarget, 0, len(existing)+1)
	for _, entry := range existing {
		idMatch := target.ID != "" && entry.ID == target.ID
		nameMatch := nameUnique && entry.Nodename == target.Nodename && (target.ID == "" || entry.ID == "")
		if !idMatch && !nameMatch {
			updated = append(updated, entry)
			continue
		}
		merged.Nodename = cmp.Or(merged.Nodename, entry.Nodename)
		merged.ID = cmp.Or(merged.ID, entry.ID)
		if matchedIdx == -1 {
			matchedIdx = len(updated)
		}
	}
	if matchedIdx == -1 {
		matchedIdx = len(updated)
	}
	return slices.Insert(updated, matchedIdx, merged)
}

// UpsertRegisteredTarget loads $SHARED_DATA/targets.json (if present), inserts
// or updates target, and atomically writes the updated registry back to disk.
func (f *FFXInstance) UpsertRegisteredTarget(target RegisteredTarget) error {
	existing, err := f.LoadRegisteredTargets()
	if err != nil && !errors.Is(err, os.ErrNotExist) {
		return err
	}
	return f.RegisterTargets(upsertRegisteredTargets(existing, target))
}

// TargetList runs `ffx --machine json target list` with optional per-invocation
// config overrides and extra arguments, returning the parsed target entries.
func (f *FFXInstance) TargetList(ctx context.Context, configs map[string]any, args ...string) ([]TargetListEntry, error) {
	i := f.invoker(append([]string{"target", "list"}, args...)).
		setMachineFormat(MachineJson).
		setCaptureOutput().
		setConfigs(configs)
	if err := i.run(ctx); err != nil {
		return nil, err
	}
	var entries []TargetListEntry
	if err := json.Unmarshal(i.output.Bytes(), &entries); err != nil {
		return nil, fmt.Errorf("unmarshaling ffx target list output %q: %w", i.output.String(), err)
	}
	return entries, nil
}

// SetTarget sets the target that later ffx commands run against. It is not
// synchronized, so it must not be called while another goroutine runs commands
// through f.
func (f *FFXInstance) SetTarget(target string) {
	f.target = target
}

func (f *FFXInstance) GetTarget() string {
	return f.target
}

func (f *FFXInstance) Stdout() io.Writer {
	return f.stdout
}

func (f *FFXInstance) Stderr() io.Writer {
	return f.stderr
}

func (f *FFXInstance) isStrict() bool {
	return f.cmdBuilder.isStrict()
}

// SetStdoutStderr sets the stdout and stderr for the ffx commands to write to.
func (f *FFXInstance) SetStdoutStderr(stdout, stderr io.Writer) {
	f.stdout = stdout
	f.stderr = stderr
}

// SetLogLevel sets the log-level in the ffx instance's associated config.
func (f *FFXInstance) SetLogLevel(ctx context.Context, level LogLevel) error {
	return f.ConfigSet(ctx, "log.level", string(level))
}

func (f *FFXInstance) ConfigEnv(ctx context.Context) error {
	// Irrelevant in strict mode
	if f.isStrict() {
		fmt.Fprintln(f.stdout, "ffx config env unnecessary with ffx-strict")
		return nil
	}
	return f.Run(ctx, "config", "env")
}

// ConfigSet sets a field in the ffx instance's associated config.
func (f *FFXInstance) ConfigSet(ctx context.Context, key, value string) error {
	// This code is ugly, but we can't delegate the setting to the ffxCmdBuilder
	// since we may need to invoke an external program, and adding that responsibility
	// to the ffxCmdBuilder would be ugly. This code will all go away once we switch
	// fully over to ffx-strict
	if !f.isStrict() {
		return f.Run(ctx, "config", "set", key, value)
	}
	f.cmdBuilder.setConfig(key, value)
	return nil
}

type MachineFormat int

const (
	MachineJson MachineFormat = iota + 1
	MachineJsonPretty
	MachineRaw
	MachineNone
)

func (mf MachineFormat) str() string {
	if mf == MachineJson {
		return "json"
	} else if mf == MachineJsonPretty {
		return "json-pretty"
	} else if mf == MachineRaw {
		return "raw"
	} else {
		return "none"
	}
}

func (f *FFXInstance) invoker(args []string) *ffxInvoker {
	// By default, use the FFXInstance's stdout/stderr
	return &ffxInvoker{ffx: f, args: args, stdout: f.stdout, stderr: f.stderr, machineFormat: MachineNone}
}

type ffxInvoker struct {
	ffx           *FFXInstance
	args          []string
	target        string
	timeout       *time.Duration
	captureOutput bool
	output        *bytes.Buffer
	stdout        io.Writer
	stderr        io.Writer
	machineFormat MachineFormat
	configs       map[string]any
}

func (f *ffxInvoker) cmd() *exec.Cmd {
	args := f.args
	if f.target != "" {
		args = append([]string{"--target", f.target}, args...)
	}
	// Priority logic for setting machine format:
	// 1: if command includes "--machine", use it
	// 2: instead, if invoker sets the machine format, use that
	// 3: otherwise, cmdBuilder may add --machine json (only if in strict mode).
	if !slices.Contains(args, "--machine") {
		if f.machineFormat != MachineNone {
			args = append([]string{"--machine", f.machineFormat.str()}, args...)
		}
	}
	ffx_cmd := f.ffx.cmdBuilder.commandWithConfigs(f.ffx.ffxPath, args, f.configs)
	return f.ffx.runner.Command(ffx_cmd, subprocess.RunOptions{
		Stdout:  f.stdout,
		Stderr:  f.stderr,
		Setpgid: true,
	})
}

var targetSpecPattern = regexp.MustCompile(`Target specification "[^"]+"`)

// extractFFXMachineError parses the last JSON machine error emitted by ffx on
// stdout and normalizes dynamic target identifiers or NUL bytes so callers and
// LUCI Analysis get a deterministic, actionable failure reason.
func extractFFXMachineError(rawOutput string, target string) string {
	lines := strings.Split(strings.TrimSpace(rawOutput), "\n")
	var msg string
	for i := len(lines) - 1; i >= 0; i-- {
		line := strings.TrimSpace(lines[i])
		if !strings.HasPrefix(line, "{") {
			continue
		}
		var payload struct {
			Type      string `json:"type"`
			Message   string `json:"message"`
			UserError struct {
				Message string `json:"message"`
			} `json:"user_error"`
			UnexpectedError struct {
				Message string `json:"message"`
			} `json:"unexpected_error"`
			Finished struct {
				Success      *bool  `json:"success"`
				ErrorMessage string `json:"error_message"`
			} `json:"finished"`
		}
		if err := json.Unmarshal([]byte(line), &payload); err != nil {
			continue
		}
		switch {
		case payload.Message != "" && (payload.Type == "unexpected" || payload.Type == "user" || payload.Type == "config" || payload.Type == "error" || strings.HasSuffix(payload.Type, "_error")):
			msg = payload.Message
		case payload.UnexpectedError.Message != "":
			msg = payload.UnexpectedError.Message
		case payload.UserError.Message != "":
			msg = payload.UserError.Message
		case payload.Finished.Success != nil && !*payload.Finished.Success && payload.Finished.ErrorMessage != "":
			msg = payload.Finished.ErrorMessage
		}
		if msg != "" {
			break
		}
	}
	if msg == "" {
		return ""
	}
	// Strip trailing or embedded NUL bytes emitted by fastboot device firmware.
	msg = strings.ReplaceAll(msg, "\x00", "")
	// Keep the concise first-line summary (or first "Error: ..." line for BUG envelopes)
	// rather than the multi-line "Caused by:" chain.
	for _, line := range strings.Split(msg, "\n") {
		trimmed := strings.TrimSpace(line)
		if trimmed == "" || strings.HasPrefix(trimmed, "BUG: An internal command error occurred") {
			continue
		}
		msg = strings.TrimPrefix(trimmed, "Error: ")
		break
	}
	if target != "" {
		msg = strings.ReplaceAll(msg, target, "<target>")
		for _, prefix := range []string{"id:", "serial:"} {
			if rawTarget, ok := strings.CutPrefix(target, prefix); ok && rawTarget != "" {
				msg = strings.ReplaceAll(msg, rawTarget, "<target>")
			}
		}
	}
	msg = targetSpecPattern.ReplaceAllString(msg, `Target specification "<target>"`)
	return strings.TrimSpace(msg)
}

type syncWriter struct {
	mu sync.Mutex
	w  io.Writer
}

func (s *syncWriter) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.w.Write(p)
}

// This function should only be invoked once in an ffxInvoker.
// The proper idiom is to construct the ffxInvoker, then immediately
// run (or use the `cmd()` method) without storing it
func (f *ffxInvoker) run(ctx context.Context) error {
	// By default, runs ffx commands with a 5 minute timeout.
	var timeout time.Duration = 5 * time.Minute
	if f.timeout != nil {
		timeout = *f.timeout
	}
	if timeout > 0 {
		var cancel context.CancelFunc
		ctx, cancel = context.WithTimeout(ctx, timeout)
		defer cancel()
	}
	if f.captureOutput {
		// Store the output in our buffer
		var output bytes.Buffer
		f.output = &output
		if f.stdout != nil && f.stdout == f.stderr {
			sw := &syncWriter{w: f.stdout}
			f.stdout = io.MultiWriter(f.output, sw)
			f.stderr = sw
		} else {
			f.stdout = io.MultiWriter(f.output, f.stdout)
		}
	}
	cmd := f.cmd()
	if err := f.ffx.runner.RunCommand(ctx, cmd); err != nil {
		if f.output != nil {
			if msg := extractFFXMachineError(f.output.String(), f.target); msg != "" {
				return fmt.Errorf("%s (ffx %s): %s: %w", constants.CommandFailedMsg, strings.Join(f.args, " "), msg, err)
			}
		}
		return fmt.Errorf("%s (ffx %s): %w", constants.CommandFailedMsg, strings.Join(f.args, " "), err)
	}
	return nil
}

func (i *ffxInvoker) setTarget(target string) *ffxInvoker {
	i.target = target
	return i
}

func (i *ffxInvoker) setTimeout(timeout time.Duration) *ffxInvoker {
	i.timeout = &timeout
	return i
}

func (i *ffxInvoker) setCaptureOutput() *ffxInvoker {
	i.captureOutput = true
	return i
}

func (i *ffxInvoker) setStdout(stdout io.Writer) *ffxInvoker {
	i.stdout = stdout
	return i
}

func (i *ffxInvoker) setStderr(stderr io.Writer) *ffxInvoker {
	i.stderr = stderr
	return i
}

func (i *ffxInvoker) setConfigs(configs map[string]any) *ffxInvoker {
	i.configs = configs
	return i
}

// Command to set the format. It defaults to MachineNone (no machine format).
// Strict commands always require a format, but the format can be
// MachineRaw, which means the caller is accepting the output in
// whatever format the ffx subtool provides. The strict cmdBuilder
// will add "--machine json" if no format has been specified.
func (i *ffxInvoker) setMachineFormat(format MachineFormat) *ffxInvoker {
	i.machineFormat = format
	return i
}

// Convenience API

// Command returns an *exec.Cmd to run ffx with the provided args.
func (f *FFXInstance) Command(args ...string) *exec.Cmd {
	return f.invoker(args).cmd()
}

// CommandWithTarget returns a Command to run with the associated target.
func (f *FFXInstance) CommandWithTarget(args ...string) (*exec.Cmd, error) {
	if f.target == "" {
		return nil, fmt.Errorf("no target is set")
	}
	return f.invoker(args).setTarget(f.target).cmd(), nil
}

// RunWithTimeout runs ffx with the associated config and provided args.
func (f *FFXInstance) RunWithTimeout(ctx context.Context, timeout time.Duration, args ...string) error {
	logger.Infof(ctx, "running ffx command with timeout=%v: args=%v", timeout, args)
	return f.invoker(args).setTimeout(timeout).run(ctx)
}

// Run runs ffx with the associated config and provided args.
func (f *FFXInstance) Run(ctx context.Context, args ...string) error {
	logger.Infof(ctx, "running ffx command: args=%v", args)
	return f.invoker(args).run(ctx)
}

// RunCommand runs the given cmd with the FFXInstance's subprocess runner.
func (f *FFXInstance) RunCommand(ctx context.Context, cmd *exec.Cmd) error {
	logger.Infof(ctx, "running command: cmd=%v", cmd)
	return f.runner.RunCommand(ctx, cmd)
}

// RunWithTarget runs ffx with the associated target.
func (f *FFXInstance) RunWithTarget(ctx context.Context, args ...string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker(args).setTarget(f.target).run(ctx)
}

// RunWithTargetAndTimeout runs ffx with the associated target and timeout.
func (f *FFXInstance) RunWithTargetAndTimeout(ctx context.Context, timeout time.Duration, args ...string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker(args).setTarget(f.target).setTimeout(timeout).run(ctx)
}

// RunAndGetOutput runs ffx with the provided args and returns the stdout.
func (f *FFXInstance) RunAndGetOutput(ctx context.Context, args ...string) (string, error) {
	i := f.invoker(args).setCaptureOutput()
	err := i.run(ctx)
	s := i.output.String()
	return strings.TrimSpace(s), err
}

// RunAndGetOutputWithTimeout runs ffx with the provided timeout and args and returns the stdout.
// A timeout of 0 disables the default 5-minute invoker timeout and defers to ctx.
func (f *FFXInstance) RunAndGetOutputWithTimeout(ctx context.Context, timeout time.Duration, args ...string) (string, error) {
	i := f.invoker(args).setCaptureOutput().setTimeout(timeout)
	err := i.run(ctx)
	s := i.output.String()
	return strings.TrimSpace(s), err
}

// RunAndGetOutputRaw runs ffx with the provided args and returns the stdout,
// using the raw machine format.
func (f *FFXInstance) RunAndGetOutputRaw(ctx context.Context, args ...string) (string, error) {
	i := f.invoker(args).setCaptureOutput().setMachineFormat(MachineRaw)
	err := i.run(ctx)
	s := i.output.String()
	return strings.TrimSpace(s), err
}

// GetLastRebootReason returns the last reboot reason of the associated target.
func (f *FFXInstance) GetLastRebootReason(ctx context.Context) (string, error) {
	if f.target == "" {
		return "", fmt.Errorf("no target is set")
	}

	if strings.Contains(f.target, "%qemu") {
		return "", fmt.Errorf("getting reboot reason is not supported on emulator targets (b/496577711)")
	}

	i := f.invoker([]string{"--machine", "json", "target", "show"}).setTarget(f.target).setCaptureOutput()
	if err := i.run(ctx); err != nil {
		return "", fmt.Errorf("ffx target show failed: %w", err)
	}
	stdout := strings.TrimSpace(i.output.String())

	var showInfo struct {
		Target struct {
			LastRebootReason *string `json:"last_reboot_reason"`
		} `json:"target"`
	}

	if err := json.Unmarshal([]byte(stdout), &showInfo); err != nil {
		return "", fmt.Errorf("failed to unmarshal ffx target show output: %w", err)
	}

	if showInfo.Target.LastRebootReason != nil {
		return *showInfo.Target.LastRebootReason, nil
	}

	return "", fmt.Errorf("no last reboot reason found in ffx target show output")
}

// RunWithTargetOutputAndTimeout runs ffx with the associated target, stdout redirected to the
// provided writer, and the specified timeout.
func (f *FFXInstance) RunWithTargetOutputAndTimeout(ctx context.Context, output io.Writer, timeout time.Duration, args ...string) error {
	return f.invoker(args).setTarget(f.target).setStdout(output).setTimeout(timeout).run(ctx)
}

// Deprecated: No-op as the daemon has been removed.
func (f *FFXInstance) WaitForDaemon(ctx context.Context) error {
	return nil
}

// Deprecated: No-op as the daemon has been removed.
func (f *FFXInstance) Stop() error {
	return nil
}

// Doctor runs ffx doctor to diagnose issues with ffx.
func (f *FFXInstance) Doctor(ctx context.Context) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker([]string{"doctor", "--verbose", "--record", "--no-config"}).setTarget(f.target).setMachineFormat(MachineRaw).run(ctx)
}

// BootloaderBoot RAM boots the target.
func (f *FFXInstance) BootloaderBoot(ctx context.Context, target, productBundle string, tcpFlash bool) error {
	logger.Infof(ctx, "running bootloader boot with tcp flash: %t ", tcpFlash)
	configs := map[string]any{
		"discovery.timeout": 30000,
	}

	return f.invoker([]string{"target", "bootloader", "--product-bundle", productBundle, "boot"}).setTarget(target).setMachineFormat(MachineJson).setCaptureOutput().setTimeout(0).setConfigs(configs).run(ctx)
}

// TestEarlyBootProfile puts a target's early boot profile in the specified directory
func (f *FFXInstance) TestEarlyBootProfile(ctx context.Context, outputDirectory string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker([]string{"test", "early-boot-profile", "--output-directory", outputDirectory}).setTarget(f.target).setCaptureOutput().setTimeout(0).run(ctx)
}

// List lists all available targets.
func (f *FFXInstance) List(ctx context.Context, args ...string) error {
	return f.Run(ctx, append([]string{"target", "list"}, args...)...)
}

// TargetWait waits until the target becomes available.
func (f *FFXInstance) TargetWait(ctx context.Context, args ...string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker(append([]string{"--config", "log.level=debug", "target", "wait"}, args...)).setTarget(f.target).setCaptureOutput().run(ctx)
}

// EmuStart returns an invoker to start the emulator with the specified
// commands.
func (f *FFXInstance) EmuStart(args ...string) *ffxInvoker {
	return f.invoker(append([]string{"emu", "start"}, args...)).setCaptureOutput()
}

func (f *FFXInstance) EmuStop(ctx context.Context, args ...string) error {
	return f.invoker(append([]string{"emu", "stop"}, args...)).setCaptureOutput().run(ctx)
}

// USBDriver starts up a USB driver to talk to the device associated with the provided serialNum.
func (f *FFXInstance) USBDriver(ctx context.Context, serialNum, logDir string) error {
	return f.invoker([]string{"usb-driver", "--log-dir", logDir, "--serial", serialNum}).setMachineFormat(MachineNone).setTimeout(0).run(ctx)
}

// PackageResolve resolves the package on the target.
func (f *FFXInstance) PackageResolve(ctx context.Context, packageURL string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	return f.invoker([]string{"target", "package", "resolve", packageURL}).setTarget(f.target).setCaptureOutput().setTimeout(0).run(ctx)
}

// TestRun runs a test suite.
func (f *FFXInstance) TestRun(
	ctx context.Context,
	testList build.TestList,
	outDir string,
	args ...string,
) (*TestRunResult, error) {
	// Write the test def to a file and store in the outDir to upload with the test outputs.
	if err := os.MkdirAll(outDir, os.ModePerm); err != nil {
		return nil, err
	}
	testFile := filepath.Join(outDir, "test-list.json")
	if err := jsonutil.WriteToFile(testFile, testList); err != nil {
		return nil, err
	}
	// Create a new subdirectory within outDir to pass to --output-directory which is expected to be
	// empty.
	testOutputDir := filepath.Join(outDir, "test-outputs")
	args = append(
		[]string{
			"test",
			"run",
			"--continue-on-timeout",
			"--test-file",
			testFile,
			"--output-directory",
			testOutputDir,
			"--show-full-moniker-in-logs",
		},
		args...)
	err := f.invoker(args).setTarget(f.target).setTimeout(0).setMachineFormat(MachineRaw).run(ctx)

	// ffx test run returns a non-zero exit code if the test fails, so try to get the runResult anyway
	// and return it along with the error.
	runResult, runResultErr := GetRunResult(testOutputDir)
	if err == nil {
		err = runResultErr
	}
	return runResult, err
}

// Snapshot takes a snapshot of the target's state and saves it to outDir/snapshotFilename.
func (f *FFXInstance) Snapshot(ctx context.Context, outDir string, snapshotFilename string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	err := f.invoker([]string{"target", "snapshot", "--dir", outDir}).setTarget(f.target).setCaptureOutput().run(ctx)
	if err != nil {
		return err
	}
	if snapshotFilename != "" && snapshotFilename != snapshotZipName {
		return os.Rename(
			filepath.Join(outDir, snapshotZipName),
			filepath.Join(outDir, snapshotFilename),
		)
	}
	return nil
}

// StartFFXMonitor start an ffx monitor instance.
func (f *FFXInstance) StartFFXMonitor(ctx context.Context, port, logFile, aggregationsFile string) error {
	args := []string{"monitor", "start", "--nodename", f.target, "--port", port, "--no-usb"}
	if logFile != "" {
		args = append(args, "--log-file", logFile)
	}
	if aggregationsFile != "" {
		args = append(args, "--aggregations-file", aggregationsFile)
	}
	return f.invoker(args).setTimeout(0).run(ctx)
}

// StopFFXMonitor stops the ffx monitor.
func (f *FFXInstance) StopFFXMonitor(ctx context.Context) error {
	return f.invoker([]string{"monitor", "stop"}).run(ctx)
}

// RegistryWatch runs `ffx target registry watch` for the given queries until
// ctx is canceled or the command exits. It keeps the strict-mode registry
// ($SHARED_DATA/targets.json) current for the matching targets and writes one
// JSON line to stdout when it starts watching and one each time it changes
// the registry.
func (f *FFXInstance) RegistryWatch(ctx context.Context, stdout io.Writer, queries ...string) error {
	args := append([]string{"target", "registry", "watch"}, queries...)
	return f.invoker(args).setMachineFormat(MachineJson).setTimeout(0).setStdout(stdout).run(ctx)
}

// GetConfig shows the ffx config.
func (f *FFXInstance) GetConfig(ctx context.Context) error {
	if f.isStrict() {
		for k, v := range f.cmdBuilder.getConfigMap() {
			fmt.Fprintf(f.stdout, "ffx config: {%s}={%v}\n", k, v)
		}
		return nil
	} else {
		return f.Run(ctx, "config", "get")
	}
}

func (f *FFXInstance) checkSpecificSshKeys(ctx context.Context, privPath, pubPath string) error {
	// Check that the keys exist and are valid (create if needed).
	// Because F32 includes multiple versions of ffx (some of which support
	// "--create" while earlier ones created keys by default without supporting
	// the flag), we cannot simply distinguish by API level and must dynamically
	// fall back to running without "--create".
	cfgs := fmt.Sprintf("ssh.priv=%s,ssh.pub=%s", privPath, pubPath)
	args := []string{"-c", cfgs, "config", "check-ssh-keys", "--create"}
	if err := f.invoker(args).run(ctx); err != nil {
		legacyArgs := []string{"-c", cfgs, "config", "check-ssh-keys"}
		if legacyErr := f.invoker(legacyArgs).run(ctx); legacyErr != nil {
			return err
		}
	}
	return nil
}

// GetSshPrivateKey returns the file path for the ssh private key.
func (f *FFXInstance) GetSshPrivateKey() string {
	return f.sshInfo.SshPriv
}

// GetSshAuthorizedKeys returns the file path for the ssh auth keys.
func (f *FFXInstance) GetSshAuthorizedKeys() string {
	return f.sshInfo.SshPub
}

func (f *FFXInstance) getSshKeyFromEnvironment(ctx context.Context, key string) (string, error) {
	args := []string{"config", "get", key}
	// TODO(slgrady): when `ffx --machine json config get` works, change to MachineJson, and parse
	// the output
	i := f.invoker(args).setCaptureOutput().setMachineFormat(MachineRaw)
	err := i.run(ctx)
	if err != nil {
		return "", err
	}
	val := i.output.String()

	// strip quotes if present.
	val = strings.Replace(strings.TrimSpace(val), "\"", "", -1)
	return val, nil
}

func (f *FFXInstance) getSshKeysFromEnvironment(ctx context.Context) (SSHInfo, error) {
	sshPriv, err := f.getSshKeyFromEnvironment(ctx, "ssh.priv")
	if err != nil {
		return SSHInfo{}, err
	}
	sshPub, err := f.getSshKeyFromEnvironment(ctx, "ssh.pub")
	if err != nil {
		return SSHInfo{}, err
	}
	return SSHInfo{SshPriv: sshPriv, SshPub: sshPub}, nil
}

// GetPBArtifacts returns a list of the artifacts required for the specified artifactsGroup (flash or emu).
// The returned list are relative paths to the pbPath.
func (f *FFXInstance) GetPBArtifacts(ctx context.Context, pbPath string, artifactsGroup string) ([]string, error) {
	raw, err := f.RunAndGetOutput(ctx, "--machine", "json", "product", "get-artifacts", pbPath, "-r", "-g", artifactsGroup)

	return processPBArtifactsResult(raw, err)
}

func processPBArtifactsResult(raw string, err error) ([]string, error) {
	if raw == "" {
		if err != nil {
			return nil, err
		}
		return nil, fmt.Errorf("No output received from command")

	}

	// If there was an error, parse the output first since it will be a stable interface, otherwise fall back.
	var result ProductArtifacts
	err = json.Unmarshal([]byte(raw), &result)
	if err != nil {
		return nil, fmt.Errorf("Error parsing output %s: %v", raw, err)
	}
	if result.UnexpectedError.Message != "" {
		return nil, fmt.Errorf("unexpected error: %s", result.UnexpectedError.Message)
	}
	if result.UserError.Message != "" {
		return nil, fmt.Errorf("user error: %s", result.UserError.Message)
	}
	return result.Ok.Paths, nil
}

// Log runs "ffx log <args>", optionally sending the output to "output"
func (f *FFXInstance) Log(ctx context.Context, output *io.Writer, args ...string) error {
	if f.target == "" {
		return fmt.Errorf("no target is set")
	}
	args = append([]string{"log"}, args...)
	i := f.invoker(args).setTarget(f.target).setTimeout(0).setMachineFormat(MachineRaw)
	if output != nil {
		i.setStdout(*output)
	}
	return i.run(ctx)
}
