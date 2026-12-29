// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"bytes"
	"cmp"
	"context"
	"crypto/ed25519"
	"crypto/rand"
	"crypto/x509"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/botanist"
	"go.fuchsia.dev/fuchsia/tools/botanist/constants"
	"go.fuchsia.dev/fuchsia/tools/botanist/targets"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/net/sshutil"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
	testrunnerconstants "go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"
)

type MockTarget struct {
	mu         sync.Mutex
	ffx        *targets.FFXInstance
	serialNum  string
	sharedData string
	// emptyNodename makes Nodename() return only a nodename recorded via
	// SetNodename, emulating targets without a statically configured nodename.
	emptyNodename         bool
	nodename              string
	serialSocketPath      string
	useProductBundles     bool
	sshClientFunc         func(attempt int) (*sshutil.Client, error)
	sshClientCalls        int
	startFunc             func(ctx context.Context, args []string, pbPath string, isBootTest bool) error
	testConfigFunc        func(expectsSSH bool) (any, error)
	addPkgRepoErr         error
	addFFXPkgRepoErr      error
	captureSerialLogFunc  func(filename string) error
	startSerialServerFunc func() error
	waitFunc              func(ctx context.Context) error
}

func (m *MockTarget) TestConfig(expectsSSH bool) (any, error) {
	if m.testConfigFunc != nil {
		return m.testConfigFunc(expectsSSH)
	}
	return nil, nil
}
func (m *MockTarget) AddFFXPackageRepository(ctx context.Context, pkgRepoName string, pkgSrvPort int, useForward bool) (func(), error) {
	if m.addFFXPkgRepoErr != nil {
		return nil, m.addFFXPkgRepoErr
	}
	return func() {}, nil
}
func (m *MockTarget) AddPackageRepository(client *sshutil.Client, repoURL, blobURL string) error {
	return m.addPkgRepoErr
}
func (m *MockTarget) CaptureSerialLog(filename string) error {
	m.mu.Lock()
	fn := m.captureSerialLogFunc
	m.mu.Unlock()
	if fn != nil {
		return fn(filename)
	}
	return nil
}
func (m *MockTarget) CaptureSyslog(client *sshutil.Client, filename string, pkgSrv *botanist.PackageServer) error {
	return nil
}
func (m *MockTarget) StopSyslog() {}
func (m *MockTarget) IPv6() (*net.IPAddr, error) {
	// Sleep to allow StartFFXMonitor to run before runAgainstTarget fails/returns
	time.Sleep(500 * time.Millisecond)
	addr, _ := net.ResolveIPAddr("ip6", "::1")
	return addr, nil
}
func (m *MockTarget) IPv4() (net.IP, error) {
	return net.ParseIP("127.0.0.1"), nil
}
func (m *MockTarget) Nodename() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	if m.emptyNodename {
		return m.nodename
	}
	return cmp.Or(m.nodename, "mock-target")
}
func (m *MockTarget) SetNodename(nodename string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.nodename = nodename
}
func (m *MockTarget) SerialNumber() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.serialNum
}
func (m *MockTarget) SetSerialNumber(serial string) {
	m.mu.Lock()
	defer m.mu.Unlock()
	m.serialNum = serial
}
func (m *MockTarget) Serial() io.ReadWriteCloser { return nil }
func (m *MockTarget) SerialSocketPath() string {
	m.mu.Lock()
	defer m.mu.Unlock()
	return m.serialSocketPath
}
func (m *MockTarget) SetConnectionTimeout(time.Duration) {}
func (m *MockTarget) ResolveIP() error                   { return nil }
func (m *MockTarget) SSHClient() (*sshutil.Client, error) {
	m.mu.Lock()
	m.sshClientCalls++
	attempt := m.sshClientCalls
	fn := m.sshClientFunc
	m.mu.Unlock()
	if fn != nil {
		return fn(attempt)
	}
	return nil, nil
}
func (m *MockTarget) SSHControlMasterPath() string { return "" }
func (m *MockTarget) SetupSSHControlMaster(ctx context.Context, sshKey, addr string) (func(), error) {
	return func() {}, nil
}
func (m *MockTarget) SSHControlMasterRunning() bool { return false }
func (m *MockTarget) SSHKey() string                { return "ssh-key" }
func (m *MockTarget) Start(ctx context.Context, args []string, pbPath string, isBootTest bool) error {
	if m.startFunc != nil {
		return m.startFunc(ctx, args, pbPath, isBootTest)
	}
	return nil
}
func (m *MockTarget) StartSerialServer() error {
	m.mu.Lock()
	fn := m.startSerialServerFunc
	m.mu.Unlock()
	if fn != nil {
		return fn()
	}
	return nil
}
func (m *MockTarget) Stop() error { return nil }
func (m *MockTarget) Wait(ctx context.Context) error {
	m.mu.Lock()
	fn := m.waitFunc
	m.mu.Unlock()
	if fn != nil {
		return fn(ctx)
	}
	return nil
}
func (m *MockTarget) SetFFX(ffx *targets.FFXInstance, env []string) {
	m.ffx = ffx
}
func (m *MockTarget) GetFFX() *targets.FFXInstance { return m.ffx }
func (m *MockTarget) UseFFXExperiment(exp botanist.Experiment) bool {
	return m.ffx.Experiments.Contains(exp)
}
func (m *MockTarget) UseProductBundles() bool { return m.useProductBundles }
func (m *MockTarget) FFXEnv() []string        { return nil }
func (m *MockTarget) GetSharedData() string   { return m.sharedData }

type syncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (s *syncBuffer) Write(p []byte) (n int, err error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.buf.Write(p)
}

func (s *syncBuffer) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.buf.String()
}

func runTestStages(
	ctx context.Context,
	cancel context.CancelFunc,
	r *RunCommand,
	baseTargets []targets.Base,
	fuchsiaTargets []targets.FuchsiaTarget,
	primaryTarget targets.FuchsiaTarget,
	pkgSrv *botanist.PackageServer,
	testsPath string,
	experiments botanist.Experiments,
) error {
	rs := &runSession{
		session:         botanist.NewSession(),
		baseTargets:     baseTargets,
		fuchsiaTargets:  fuchsiaTargets,
		primaryTarget:   primaryTarget,
		primaryNodename: primaryTarget.Nodename(),
		pkgSrv:          pkgSrv,
		cancel:          cancel,
		experiments:     experiments,
	}
	return r.runStages(ctx, rs, r.testStages(rs, testsPath))
}

func TestStartFFXMonitor(t *testing.T) {
	tmpDir := t.TempDir()
	ffxPath := filepath.Join(tmpDir, "ffx")
	// Create a mock ffx script that echoes arguments
	if err := os.WriteFile(ffxPath, []byte("#!/bin/bash\necho $@"), 0o755); err != nil {
		t.Fatal("failed to write mock ffx tool")
	}

	// Create test SSH keys
	sshPriv := filepath.Join(tmpDir, "ssh_priv")
	sshPub := filepath.Join(tmpDir, "ssh_pub")
	if err := os.WriteFile(sshPriv, []byte("PRIVATE KEY"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sshPub, []byte("PUBLIC KEY"), 0o600); err != nil {
		t.Fatal(err)
	}

	ctx := context.Background()
	ffxInstance, err := ffxutil.NewFFXInstance(ctx, ffxPath, tmpDir, nil, "target", &ffxutil.SSHInfo{SshPriv: sshPriv, SshPub: sshPub}, tmpDir, ffxutil.UseFFXLegacy)
	if err != nil {
		t.Fatalf("failed to create ffx instance: %s", err)
	}

	// Capture stdout
	rOut, wOut, _ := os.Pipe()
	ffxInstance.SetStdoutStderr(wOut, wOut)

	targetFFX := &targets.FFXInstance{FFXInstance: ffxInstance}
	target := &MockTarget{ffx: targetFFX}

	cmd := &RunCommand{
		expectsSSH:        true,
		productBundles:    "test-bundles",
		productBundleName: "test-bundle-name",
	}
	cancel := func() {}

	// Set test out dir env var because StartFFXMonitor uses it
	os.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
	defer os.Unsetenv(testrunnerconstants.TestOutDirEnvKey)

	experiments := make(botanist.Experiments)

	const (
		monitorName         = "ffx_monitor"
		aggregationFilename = "aggregation.json"
	)

	// Create an initial summary.json
	summaryPath := filepath.Join(tmpDir, cmd.testrunnerOptions.OutDir, runtests.TestSummaryFilename)
	initialSummary := runtests.TestSummary{Tests: []runtests.TestDetails{}}
	summaryBytes, _ := json.Marshal(initialSummary)
	if err := os.WriteFile(summaryPath, summaryBytes, 0o600); err != nil {
		t.Fatalf("failed to write initial summary.json: %v", err)
	}

	_ = runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "invalid-tests-path", experiments)

	wOut.Close()
	outBytes, _ := io.ReadAll(rOut)
	outStr := string(outBytes)

	// Check if monitor start command was issued with correct args
	if !strings.Contains(outStr, "monitor start") {
		t.Errorf("expected monitor start command, got: %s", outStr)
	}
	if !strings.Contains(outStr, "--log-file") {
		t.Errorf("expected --log-file arg, got: %s", outStr)
	}
	expectedLogFile := filepath.Join(tmpDir, cmd.testrunnerOptions.OutDir, monitorName, "device.status.json")
	if !strings.Contains(outStr, expectedLogFile) {
		t.Errorf("expected log file %s, got output: %s", expectedLogFile, outStr)
	}
	if !strings.Contains(outStr, "--aggregations-file") {
		t.Errorf("expected --aggregations-file arg, got: %s", outStr)
	}
	expectedAggregationsFile := filepath.Join(tmpDir, cmd.testrunnerOptions.OutDir, monitorName, aggregationFilename)
	if !strings.Contains(outStr, expectedAggregationsFile) {
		t.Errorf("expected aggregations file %s, got output: %s", expectedAggregationsFile, outStr)
	}

	// Verify summary.json was updated
	data, err := os.ReadFile(summaryPath)
	if err != nil {
		t.Fatalf("failed to read summary.json: %v", err)
	}
	var summary runtests.TestSummary
	if err := json.Unmarshal(data, &summary); err != nil {
		t.Fatalf("failed to unmarshal summary.json: %v", err)
	}
	found := false
	for _, test := range summary.Tests {
		if test.Name == monitorName {
			found = true
			if test.OutputDir != monitorName {
				t.Errorf("expected OutputDir %s, got %s", monitorName, test.OutputDir)
			}
			if len(test.OutputFiles) != 1 || test.OutputFiles[0] != aggregationFilename {
				t.Errorf("expected OutputFiles [%s], got %v", aggregationFilename, test.OutputFiles)
			}
			break
		}
	}
	if !found {
		t.Error("ffx_monitor entry not found in summary.json")
	}
}

func newFFXTarget(t *testing.T, tmpDir, script string, mode ffxutil.FFXInvokeMode) *MockTarget {
	t.Helper()
	ffxPath := filepath.Join(tmpDir, "ffx")
	if err := os.WriteFile(ffxPath, []byte(script), 0o755); err != nil {
		t.Fatalf("failed to write mock ffx tool: %v", err)
	}
	sshPriv := filepath.Join(tmpDir, "ssh_priv")
	sshPub := filepath.Join(tmpDir, "ssh_pub")
	if err := os.WriteFile(sshPriv, []byte("PRIVATE KEY"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sshPub, []byte("PUBLIC KEY"), 0o600); err != nil {
		t.Fatal(err)
	}
	ffxInstance, err := ffxutil.NewFFXInstance(context.Background(), ffxPath, tmpDir, nil, "target", &ffxutil.SSHInfo{SshPriv: sshPriv, SshPub: sshPub}, tmpDir, mode)
	if err != nil {
		t.Fatalf("failed to create ffx instance: %s", err)
	}
	ffxInstance.SetStdoutStderr(io.Discard, io.Discard)
	return &MockTarget{ffx: &targets.FFXInstance{FFXInstance: ffxInstance}, sharedData: ffxInstance.SharedData()}
}

func TestStartFFXMonitorShutdownWait(t *testing.T) {
	tests := []struct {
		name               string
		timeout            time.Duration
		script             string
		markerFile         string
		wantTimeoutWarning bool
		cleanup            func(t *testing.T, tmpDir string)
	}{
		{
			name:       "waits for monitor exit before returning",
			markerFile: "flushed.txt",
			script: `#!/bin/bash
if [[ "$*" == *"monitor start"* ]]; then
  trap 'sleep 0.2; printf flushed > flushed.txt; exit 0' TERM
  while true; do sleep 5 & wait $!; done
fi
`,
		},
		{
			name:               "timeout does not hang when monitor ignores cancellation",
			timeout:            300 * time.Millisecond,
			wantTimeoutWarning: true,
			script: `#!/bin/bash
if [[ "$*" == *"monitor stop"* ]]; then
  exit 0
fi
if [[ "$*" == *"monitor start"* ]]; then
  echo $$ > monitor.pid
  trap '' TERM
  while true; do sleep 5 & wait $!; done
fi
`,
			cleanup: func(t *testing.T, tmpDir string) {
				t.Helper()
				pidBytes, err := os.ReadFile(filepath.Join(tmpDir, "monitor.pid"))
				if err != nil {
					return
				}
				if pid, err := strconv.Atoi(strings.TrimSpace(string(pidBytes))); err == nil && pid > 1 {
					// Kill the process group to ensure the sleep and script terminate immediately.
					_ = syscall.Kill(-pid, syscall.SIGKILL)
				}
			},
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)

			target := newFFXTarget(t, tmpDir, tc.script, ffxutil.UseFFXLegacy)

			if tc.cleanup != nil {
				t.Cleanup(func() {
					tc.cleanup(t, tmpDir)
				})
			}

			var logBuf syncBuffer
			logCtx := logger.WithLogger(context.Background(), logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))

			cmd := &RunCommand{
				expectsSSH:            true,
				productBundles:        "test-bundles",
				productBundleName:     "test-bundle-name",
				ffxMonitorExitTimeout: tc.timeout,
			}
			_ = runTestStages(logCtx, func() {}, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "invalid-tests-path", make(botanist.Experiments))

			if tc.markerFile != "" {
				got, err := os.ReadFile(filepath.Join(tmpDir, tc.markerFile))
				if err != nil || string(got) != "flushed" {
					t.Fatalf("expected monitor flush marker before runTestStages returned, got %q (err=%v)", string(got), err)
				}
			}

			hasTimeout := strings.Contains(logBuf.String(), "timed out waiting for ffx monitor to exit")
			if tc.wantTimeoutWarning != hasTimeout {
				t.Errorf("got timeout warning = %v, want %v (logs: %s)", hasTimeout, tc.wantTimeoutWarning, logBuf.String())
			}
		})
	}
}

func TestGetBootTimeout(t *testing.T) {
	tests := []struct {
		name                   string
		bootTimeout            time.Duration
		testTimeoutScaleFactor int
		want                   time.Duration
	}{
		{
			name:                   "default unscaled",
			bootTimeout:            0,
			testTimeoutScaleFactor: 1,
			want:                   0,
		},
		{
			name:                   "default scaled by 2",
			bootTimeout:            0,
			testTimeoutScaleFactor: 2,
			want:                   2 * targets.DefaultConnectionTimeout,
		},
		{
			name:                   "custom unscaled",
			bootTimeout:            60 * time.Second,
			testTimeoutScaleFactor: 1,
			want:                   60 * time.Second,
		},
		{
			name:                   "custom scaled by 3",
			bootTimeout:            60 * time.Second,
			testTimeoutScaleFactor: 3,
			want:                   180 * time.Second,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			cmd := &RunCommand{
				bootupTimeout:          tc.bootTimeout,
				testTimeoutScaleFactor: tc.testTimeoutScaleFactor,
			}
			if got := cmd.getBootTimeout(); got != tc.want {
				t.Errorf("getBootTimeout() = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestConnectToSSHRetryOnTimeout(t *testing.T) {
	timeoutErr := sshutil.ConnectionError{
		Err: fmt.Errorf("timed out trying to connect to ssh after 2m0s: %w", context.DeadlineExceeded),
	}
	writeMockDMC := func(t *testing.T, script string) {
		t.Helper()
		dmcPath := filepath.Join(t.TempDir(), "dmc")
		if err := os.WriteFile(dmcPath, []byte(script), 0o755); err != nil {
			t.Fatalf("failed to write mock dmc script: %v", err)
		}
		t.Setenv(testrunnerconstants.DMCPathEnvKey, dmcPath)
	}

	t.Run("recovers via serial reboot on timeout", func(t *testing.T) {
		t.Setenv(testrunnerconstants.DMCPathEnvKey, "")

		socketPath := targets.CreateSocketPath("serial")
		t.Cleanup(func() {
			os.Remove(socketPath)
		})
		listener, err := net.Listen("unix", socketPath)
		if err != nil {
			t.Fatalf("net.Listen(unix, %q) failed: %v", socketPath, err)
		}
		t.Cleanup(func() {
			listener.Close()
		})

		serialCmdCh := make(chan string, 1)
		go func() {
			for {
				conn, err := listener.Accept()
				if err != nil {
					return
				}
				_, _ = conn.Write([]byte("$ "))
				var received strings.Builder
				buf := make([]byte, 256)
				for {
					n, readErr := conn.Read(buf)
					if n > 0 {
						received.Write(buf[:n])
						if strings.Contains(received.String(), "dm reboot") {
							serialCmdCh <- received.String()
							break
						}
					}
					if readErr != nil {
						serialCmdCh <- received.String()
						break
					}
				}
				conn.Close()
			}
		}()

		target := &MockTarget{
			serialSocketPath: socketPath,
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				if attempt == 1 {
					return nil, timeoutErr
				}
				return nil, nil
			},
		}

		cmd := &RunCommand{}
		if _, err := cmd.connectToSSH(context.Background(), target); err != nil {
			t.Fatalf("expected connectToSSH to succeed after serial reboot, got: %v", err)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 2 {
			t.Fatalf("expected 2 SSHClient attempts, got %d", sshCalls)
		}

		select {
		case gotRebootCmd := <-serialCmdCh:
			if !strings.Contains(gotRebootCmd, "dm reboot") {
				t.Errorf("expected serial reboot command 'dm reboot', got %q", gotRebootCmd)
			}
		case <-time.After(5 * time.Second):
			t.Fatal("timed out waiting for serial reboot command")
		}
	})

	t.Run("falls back to dmc power cycle when serial reboot fails", func(t *testing.T) {
		dmcArgsFile := filepath.Join(t.TempDir(), "dmc_args.txt")
		writeMockDMC(t, fmt.Sprintf("#!/bin/sh\necho \"$@\" > %q\n", dmcArgsFile))

		target := &MockTarget{
			serialSocketPath: "/tmp/nonexistent-%s.sock",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				if attempt == 1 {
					return nil, timeoutErr
				}
				return nil, nil
			},
		}

		var logBuf bytes.Buffer
		logCtx := logger.WithLogger(context.Background(), logger.NewLogger(logger.WarningLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))

		cmd := &RunCommand{}
		if _, err := cmd.connectToSSH(logCtx, target); err != nil {
			t.Fatalf("expected connectToSSH to succeed after dmc recovery, got: %v", err)
		}
		if strings.Contains(logBuf.String(), "failed to open serial socket connection") || strings.Contains(logBuf.String(), "failed to find cursor") {
			t.Errorf("expected serial socket failure not to be logged when dmc recovery succeeds, got: %s", logBuf.String())
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 2 {
			t.Fatalf("expected 2 SSHClient attempts, got %d", sshCalls)
		}

		dmcArgsBytes, err := os.ReadFile(dmcArgsFile)
		if err != nil {
			t.Fatalf("expected dmc to be invoked, failed to read %s: %v", dmcArgsFile, err)
		}
		wantDMCArgs := "set-power-state --nodename mock-target --state cycle"
		if got := strings.TrimSpace(string(dmcArgsBytes)); got != wantDMCArgs {
			t.Errorf("dmc args = %q, want %q", got, wantDMCArgs)
		}
	})

	t.Run("aborts when all recovery mechanisms fail", func(t *testing.T) {
		writeMockDMC(t, "#!/bin/sh\nexit 1\n")

		target := &MockTarget{
			serialSocketPath: "/tmp/nonexistent-%s.sock",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, timeoutErr
			},
		}

		var logBuf bytes.Buffer
		logCtx := logger.WithLogger(context.Background(), logger.NewLogger(logger.WarningLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))

		cmd := &RunCommand{}
		_, err := cmd.connectToSSH(logCtx, target)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected context.DeadlineExceeded when recovery fails, got: %v", err)
		}
		if strings.Contains(logBuf.String(), "%!s(MISSING)") {
			t.Errorf("expected warning log to format %% safely without %%!s(MISSING), got: %s", logBuf.String())
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 1 {
			t.Fatalf("expected 1 SSHClient attempt when recovery fails, got %d", sshCalls)
		}
	})

	t.Run("aborts when no recovery mechanism is available", func(t *testing.T) {
		t.Setenv(testrunnerconstants.DMCPathEnvKey, "")

		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, timeoutErr
			},
		}

		cmd := &RunCommand{}
		_, err := cmd.connectToSSH(context.Background(), target)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("expected context.DeadlineExceeded when no recovery mechanism is available, got: %v", err)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 1 {
			t.Fatalf("expected 1 SSHClient attempt when no recovery mechanism is available, got %d", sshCalls)
		}
	})

	t.Run("aborts after second timeout without further retries", func(t *testing.T) {
		writeMockDMC(t, "#!/bin/sh\nexit 0\n")

		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, timeoutErr
			},
		}

		cmd := &RunCommand{}
		_, err := cmd.connectToSSH(context.Background(), target)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Errorf("expected context.DeadlineExceeded error after retry failure, got %v", err)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 2 {
			t.Fatalf("expected exactly 2 SSHClient attempts, got %d", sshCalls)
		}
	})

	t.Run("preserves initial timeout error when post-reboot retry fails with auth error", func(t *testing.T) {
		writeMockDMC(t, "#!/bin/sh\nexit 0\n")

		authErr := errors.New(`cannot connect to address "[fe80::1%eth0]:22": ssh: handshake failed: ssh: unable to authenticate, attempted methods [none publickey], no supported methods remain`)
		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				if attempt == 1 {
					return nil, timeoutErr
				}
				return nil, authErr
			},
		}

		cmd := &RunCommand{}
		_, err := cmd.connectToSSH(context.Background(), target)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Errorf("expected initial timeout error to be preserved via errors.Is, got %v", err)
		}
		if errors.Is(err, authErr) {
			t.Errorf("expected post-reboot auth error not to unwrap via errors.Is, got %v", err)
		}
		wantErr := fmt.Sprintf("%s (post-reboot retry failed: %s)", timeoutErr, authErr)
		if err == nil || err.Error() != wantErr {
			t.Errorf("got error %q, want %q", err, wantErr)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 2 {
			t.Fatalf("expected 2 SSHClient attempts, got %d", sshCalls)
		}
	})

	t.Run("does not reboot or retry when netboot is enabled", func(t *testing.T) {
		dmcMarker := filepath.Join(t.TempDir(), "dmc_called")
		writeMockDMC(t, fmt.Sprintf("#!/bin/sh\ntouch %q\n", dmcMarker))

		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, timeoutErr
			},
		}

		cmd := &RunCommand{netboot: true}
		_, err := cmd.connectToSSH(context.Background(), target)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Errorf("expected context.DeadlineExceeded error, got %v", err)
		}
		if _, statErr := os.Stat(dmcMarker); !errors.Is(statErr, os.ErrNotExist) {
			t.Errorf("expected dmc not to be invoked when netboot is enabled, stat err = %v", statErr)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 1 {
			t.Fatalf("expected 1 SSHClient attempt when netboot is enabled, got %d", sshCalls)
		}
	})

	t.Run("does not retry on non-timeout error", func(t *testing.T) {
		t.Setenv(testrunnerconstants.DMCPathEnvKey, "")

		nonTimeoutErr := errors.New("SSHClient() failed; no ssh keys provided")
		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, nonTimeoutErr
			},
		}

		cmd := &RunCommand{}
		_, err := cmd.connectToSSH(context.Background(), target)
		if !errors.Is(err, nonTimeoutErr) {
			t.Errorf("expected error %v, got %v", nonTimeoutErr, err)
		}

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 1 {
			t.Errorf("expected 1 SSHClient attempt for non-timeout error, got %d", sshCalls)
		}
	})

	t.Run("does not retry when parent context is canceled", func(t *testing.T) {
		t.Setenv(testrunnerconstants.DMCPathEnvKey, "")

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		target := &MockTarget{
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				cancel()
				return nil, timeoutErr
			},
		}

		cmd := &RunCommand{}
		_, _ = cmd.connectToSSH(ctx, target)

		target.mu.Lock()
		sshCalls := target.sshClientCalls
		target.mu.Unlock()
		if sshCalls != 1 {
			t.Errorf("expected 1 SSHClient attempt when parent context is canceled, got %d", sshCalls)
		}
	})
}

func TestDispatchTestsSerialDiagnosticsOnSSHFailure(t *testing.T) {
	timeoutErr := sshutil.ConnectionError{
		Err: fmt.Errorf("timed out trying to connect to ssh after 2m0s: %w", context.DeadlineExceeded),
	}
	authErr := errors.New(`cannot connect to address "[fe80::1%eth0]:22": ssh: handshake failed: ssh: unable to authenticate, attempted methods [none publickey], no supported methods remain`)
	connRefusedErr := errors.New(`cannot connect to address "[fe80::1%eth0]:22": dial tcp [fe80::1%eth0]:22: connect: connection refused`)

	tests := []struct {
		name            string
		sshClientFunc   func(attempt int) (*sshutil.Client, error)
		acceptReboot    bool
		wantSerialConns int32
		wantSkipLog     bool
		wantErrSubstr   string
	}{
		{
			name: "skips diagnostics on direct SSH auth error",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, authErr
			},
			wantSerialConns: 0,
			wantSkipLog:     true,
			wantErrSubstr:   "unable to authenticate",
		},
		{
			name: "skips diagnostics on post-reboot SSH auth error",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				if attempt == 1 {
					return nil, timeoutErr
				}
				return nil, authErr
			},
			acceptReboot:    true,
			wantSerialConns: 1,
			wantSkipLog:     true,
			wantErrSubstr:   "post-reboot retry failed:",
		},
		{
			name: "runs diagnostics on SSH timeout after reboot",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, timeoutErr
			},
			acceptReboot:    true,
			wantSerialConns: 2,
			wantSkipLog:     false,
			wantErrSubstr:   "post-reboot retry failed:",
		},
		{
			name: "runs diagnostics on non-auth SSH error",
			sshClientFunc: func(attempt int) (*sshutil.Client, error) {
				return nil, connRefusedErr
			},
			wantSerialConns: 1,
			wantSkipLog:     false,
			wantErrSubstr:   "connection refused",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv(testrunnerconstants.DMCPathEnvKey, "")

			socketPath := targets.CreateSocketPath("serial")
			listener, err := net.Listen("unix", socketPath)
			if err != nil {
				t.Fatalf("net.Listen(unix, %q) failed: %v", socketPath, err)
			}
			done := make(chan struct{})
			var serialConns atomic.Int32
			go func() {
				defer close(done)
				for {
					conn, acceptErr := listener.Accept()
					if acceptErr != nil {
						return
					}
					n := serialConns.Add(1)
					if tc.acceptReboot && n == 1 {
						// Respond to rebootOverSerial's cursor probe so dm reboot succeeds.
						_, _ = conn.Write([]byte("$ "))
						_, _ = io.Copy(io.Discard, conn)
					}
					_ = conn.Close()
				}
			}()
			t.Cleanup(func() {
				_ = listener.Close()
				<-done
				_ = os.Remove(socketPath)
			})

			target := &MockTarget{
				serialSocketPath: socketPath,
				sshClientFunc:    tc.sshClientFunc,
			}
			cmd := &RunCommand{
				expectsSSH:        true,
				productBundles:    "test-bundles",
				productBundleName: "test-bundle-name",
			}

			var logBuf bytes.Buffer
			logCtx := logger.WithLogger(t.Context(), logger.NewLogger(logger.InfoLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))
			ctx, cancel := context.WithCancel(logCtx)
			defer cancel()

			err = runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "tests.json", make(botanist.Experiments))
			if err == nil {
				t.Fatal("expected runTestStages to return an error")
			}
			if !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Errorf("error = %q, want substring %q", err.Error(), tc.wantErrSubstr)
			}
			if got := serialConns.Load(); got != tc.wantSerialConns {
				t.Errorf("serial socket connections = %d, want %d", got, tc.wantSerialConns)
			}
			gotSkipLog := strings.Contains(logBuf.String(), "skipping serial hang diagnostics")
			if gotSkipLog != tc.wantSkipLog {
				t.Errorf("skip log present = %t, want %t (logs: %s)", gotSkipLog, tc.wantSkipLog, logBuf.String())
			}
		})
	}
}

func TestExecuteSkipSetupPropagatesTestrunnerError(t *testing.T) {
	var logBuf bytes.Buffer
	logCtx := logger.WithLogger(context.Background(), logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))

	cmd := &RunCommand{
		skipSetup: true,
		timeout:   10 * time.Minute,
	}
	err := cmd.execute(logCtx, []string{filepath.Join(t.TempDir(), "nonexistent-tests.json")})
	if err == nil {
		t.Fatal("expected execute to fail for nonexistent tests.json")
	}
	if strings.Contains(err.Error(), "testrunner with flags:") {
		t.Errorf("expected error not to contain raw testrunnerOptions dump, got: %v", err)
	}
	if !strings.Contains(logBuf.String(), "testrunner with flags:") {
		t.Errorf("expected debug log to contain testrunner flags, got: %s", logBuf.String())
	}
}

func TestDispatchTestsWrapsPackageRepoSetupError(t *testing.T) {
	t.Run("legacy AddPackageRepository failure", func(t *testing.T) {
		repoErr := errors.New("connection reset by peer")
		target := newFFXTarget(t, t.TempDir(), "#!/bin/sh\nexit 0\n", ffxutil.UseFFXLegacy)
		target.addPkgRepoErr = repoErr
		cmd := &RunCommand{
			expectsSSH:        true,
			productBundles:    "test-bundles",
			productBundleName: "test-bundle-name",
		}
		pkgSrv := &botanist.PackageServer{
			RepoURL: "http://localhost:8083/repository",
			BlobURL: "http://localhost:8083/repository/blobs",
		}

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, pkgSrv, "tests.json", make(botanist.Experiments))
		if err == nil {
			t.Fatal("expected runTestStages to fail when AddPackageRepository returns an error")
		}
		wantPrefix := constants.PackageRepoSetupErrorMsg + ": "
		if !strings.HasPrefix(err.Error(), wantPrefix) {
			t.Errorf("runTestStages error = %q, want prefix %q", err.Error(), wantPrefix)
		}
		if !errors.Is(err, repoErr) {
			t.Errorf("expected error to wrap %v, got %v", repoErr, err)
		}
	})

	t.Run("ffx setupFFXPackageServer failure", func(t *testing.T) {
		t.Setenv(constants.PkgSrvPortKey, "invalid-port")
		target := newFFXTarget(t, t.TempDir(), "#!/bin/sh\nexit 0\n", ffxutil.UseFFXLegacy)
		cmd := &RunCommand{
			expectsSSH:        true,
			localRepo:         t.TempDir(),
			productBundles:    "test-bundles",
			productBundleName: "test-bundle-name",
		}
		experiments := botanist.GetExperiments([]string{string(botanist.UseFFXRepository)})

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "tests.json", experiments)
		if err == nil {
			t.Fatal("expected runTestStages to fail when setupFFXPackageServer returns an error")
		}
		wantPrefix := constants.PackageRepoSetupErrorMsg + ": "
		if !strings.HasPrefix(err.Error(), wantPrefix) {
			t.Errorf("runTestStages error = %q, want prefix %q", err.Error(), wantPrefix)
		}
	})

	t.Run("ffx AddFFXPackageRepository failure", func(t *testing.T) {
		ffxScript := `#!/bin/sh
case "$*" in
  *"repository server list"*)
    echo '{"ok":{"data":[{"name":"fuchsia-package-server"}]}}'
    ;;
esac
`
		repoErr := errors.New("failed to register ffx repository")
		target := newFFXTarget(t, t.TempDir(), ffxScript, ffxutil.UseFFXLegacy)
		target.addFFXPkgRepoErr = repoErr
		cmd := &RunCommand{
			expectsSSH:        true,
			localRepo:         t.TempDir(),
			productBundles:    "test-bundles",
			productBundleName: "test-bundle-name",
		}
		experiments := botanist.GetExperiments([]string{string(botanist.UseFFXRepository)})

		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "tests.json", experiments)
		if err == nil {
			t.Fatal("expected runTestStages to fail when AddFFXPackageRepository returns an error")
		}
		wantPrefix := constants.PackageRepoSetupErrorMsg + ": "
		if !strings.HasPrefix(err.Error(), wantPrefix) {
			t.Errorf("runTestStages error = %q, want prefix %q", err.Error(), wantPrefix)
		}
		if !errors.Is(err, repoErr) {
			t.Errorf("expected error to wrap %v, got %v", repoErr, err)
		}
	})
}
func TestLogBotanistFailure(t *testing.T) {
	tests := []struct {
		name       string
		executeErr error
		wantLog    string
		wantNoLog  string
		wantEmpty  bool
	}{
		{
			name:       "nil error produces no log output",
			executeErr: nil,
			wantEmpty:  true,
		},
		{
			name:       "wrapped PhaseError logs phase tag at prefix",
			executeErr: fmt.Errorf("start target error: %w", botanist.NewPhaseError(botanist.PhaseTargetProvisioning, errors.New("flash failed"))),
			wantLog:    "botanist ERROR: botanist failed: [phase=target_provisioning] start target error: flash failed",
		},
		{
			name:       "unclassified generic error omits phase tag",
			executeErr: errors.New("unexpected internal error"),
			wantLog:    "botanist ERROR: botanist failed: unexpected internal error",
			wantNoLog:  "[phase=",
		},
		{
			name:       "zero-value PhaseError with invalid phase omits phase tag",
			executeErr: fmt.Errorf("wrapped: %w", &botanist.PhaseError{}),
			wantLog:    "botanist ERROR: botanist failed: wrapped: <nil>",
			wantNoLog:  "[phase=",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			logCtx, logBuf := newBotanistLoggerCtx(t)

			logBotanistFailure(logCtx, tc.executeErr)

			logOutput := logBuf.String()
			if tc.wantEmpty {
				if logOutput != "" {
					t.Errorf("expected no log output for nil error, got:\n%s", logOutput)
				}
				return
			}
			if tc.wantLog != "" && !strings.Contains(logOutput, tc.wantLog) {
				t.Errorf("log output missing %q; got:\n%s", tc.wantLog, logOutput)
			}
			if tc.wantNoLog != "" && strings.Contains(logOutput, tc.wantNoLog) {
				t.Errorf("log output unexpectedly contained %q; got:\n%s", tc.wantNoLog, logOutput)
			}
		})
	}
}

func newBotanistLoggerCtx(t *testing.T) (context.Context, *syncBuffer) {
	t.Helper()
	logBuf := &syncBuffer{}
	logCtx := logger.WithLogger(
		t.Context(),
		logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), logBuf, logBuf, "botanist "),
	)
	return logCtx, logBuf
}

func TestExecuteSkipSetupLogsSkippedPhases(t *testing.T) {
	logCtx, logBuf := newBotanistLoggerCtx(t)

	cmd := &RunCommand{
		skipSetup: true,
	}

	// When skipSetup is true, it executes testrunner directly in the test_execution phase.
	// We expect skip markers for the earlier phases and a PhaseTestExecution failure.
	testsPath := filepath.Join(t.TempDir(), "nonexistent-tests.json")
	err := cmd.execute(logCtx, []string{testsPath})
	if !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("cmd.execute(logCtx, %q) = %v, want os.ErrNotExist from testrunner", testsPath, err)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTestExecution {
		t.Errorf("cmd.execute(...) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTestExecution)
	}
	logOutput := logBuf.String()
	if strings.Contains(logOutput, "phase completed: test_execution") {
		t.Errorf("cmd.execute(...) logs contain unexpected %q:\n%s", "phase completed: test_execution", logOutput)
	}

	expectedSkips := []string{
		"botanist INFO: phase skipped: environment_and_tools (reason: skip-setup flag enabled)",
		"botanist INFO: phase skipped: target_boot (reason: skip-setup flag enabled)",
		"botanist INFO: phase skipped: target_connectivity (reason: skip-setup flag enabled)",
	}

	for _, want := range expectedSkips {
		if !strings.Contains(logOutput, want) {
			t.Errorf("logs missing expected skip marker %q; got:\n%s", want, logOutput)
		}
	}
}

func TestTestStagesBootTestLogsSkippedConnectivity(t *testing.T) {
	logCtx, logBuf := newBotanistLoggerCtx(t)

	target := newFFXTarget(t, t.TempDir(), "#!/bin/sh\nexit 0\n", ffxutil.UseFFXStrict)
	cmd := &RunCommand{
		isBootTest:        true,
		expectsSSH:        false,
		productBundles:    "test-bundles",
		productBundleName: "test-bundle-name",
	}

	ctx, cancel := context.WithCancel(logCtx)
	defer cancel()

	testsPath := filepath.Join(t.TempDir(), "nonexistent-tests.json")
	err := runTestStages(ctx, cancel, cmd, []targets.Base{target}, []targets.FuchsiaTarget{target}, target, nil, testsPath, make(botanist.Experiments))
	if !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("runTestStages(...) = %v, want os.ErrNotExist from testrunner", err)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTestExecution {
		t.Errorf("runTestStages(...) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTestExecution)
	}

	logOutput := logBuf.String()
	if !strings.Contains(logOutput, "botanist INFO: phase completed: target_boot") {
		t.Errorf("logs missing target_boot completion marker; got:\n%s", logOutput)
	}
	if !strings.Contains(logOutput, "botanist INFO: phase skipped: target_connectivity (reason: target does not expect SSH)") {
		t.Errorf("logs missing target_connectivity skip marker; got:\n%s", logOutput)
	}
	if strings.Contains(logOutput, "phase skipped: test_execution") {
		t.Errorf("test_execution should not be skipped for boot-test; got:\n%s", logOutput)
	}
}

func TestRunCommandPropagatesTargetWaitCrash(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	waitErr := errors.New("simulated target crash")
	triggerCrash := make(chan struct{})
	target1Started := make(chan struct{})
	target2Started := make(chan struct{})

	var watcherCtx context.Context
	target1 := &MockTarget{
		nodename: "target-1",
		waitFunc: func(waitCtx context.Context) error {
			close(target1Started)
			<-triggerCrash
			return waitErr
		},
	}
	target2 := &MockTarget{
		nodename: "target-2",
		waitFunc: func(waitCtx context.Context) error {
			watcherCtx = waitCtx
			close(target2Started)
			<-waitCtx.Done()
			return waitCtx.Err()
		},
	}

	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		fuchsiaTargets: []targets.FuchsiaTarget{target1, target2},
	}

	cmd := &RunCommand{}

	stages := []botanist.Stage{
		{
			Phase: botanist.PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				return cmd.startTargetWatchers(stageCtx, rs)
			},
		},
		{
			Phase: botanist.PhaseTestExecution,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				<-target1Started
				<-target2Started
				close(triggerCrash)
				<-stageCtx.Done()
				if watcherCtx.Err() == nil {
					t.Errorf("expected egCtx to be canceled before parent ctx")
				}
				return stageCtx.Err()
			},
		},
	}

	err := cmd.runStages(ctx, rs, stages)
	if !errors.Is(err, waitErr) {
		t.Fatalf("expected target Wait() crash %v to be propagated, got: %v", waitErr, err)
	}
	if !strings.Contains(err.Error(), "target target-1 failed") {
		t.Fatalf("expected error to mention target-1, got: %v", err)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTestExecution {
		t.Errorf("expected PhaseTestExecution wrapper on target Wait() crash, got: %v", err)
	}
}

func TestRunCommandPropagatesTargetWaitCrashOverSymptomError(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	waitErr := errors.New("qemu terminated unexpectedly")
	symptomErr := errors.New("signal: killed")
	triggerCrash := make(chan struct{})
	target := &MockTarget{
		waitFunc: func(ctx context.Context) error {
			<-triggerCrash
			return waitErr
		},
	}

	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		fuchsiaTargets: []targets.FuchsiaTarget{target},
	}

	cmd := &RunCommand{}

	stages := []botanist.Stage{
		{
			Phase: botanist.PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				return cmd.startTargetWatchers(stageCtx, rs)
			},
		},
		{
			Phase: botanist.PhaseTargetConnectivity,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				close(triggerCrash)
				<-stageCtx.Done()
				return symptomErr
			},
		},
	}

	err := cmd.runStages(ctx, rs, stages)
	if !errors.Is(err, waitErr) {
		t.Fatalf("cmd.runStages(ctx, rs, stages) = %v, want %v", err, waitErr)
	}
	if errors.Is(err, symptomErr) {
		t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want symptom error %v superseded", err, symptomErr)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTargetConnectivity {
		t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTargetConnectivity)
	}
}

func TestStartTargetWatchersCancelsOnSerialLogFailure(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	serialErr := errors.New("serial collection failed")
	triggerCrash := make(chan struct{})
	target := &MockTarget{
		captureSerialLogFunc: func(filename string) error {
			<-triggerCrash
			return serialErr
		},
		waitFunc: func(waitCtx context.Context) error {
			<-waitCtx.Done()
			return nil
		},
	}

	t.Setenv(constants.SerialLogEnvKey, "")
	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		fuchsiaTargets: []targets.FuchsiaTarget{target},
	}

	cmd := &RunCommand{serialLogDir: t.TempDir()}

	stageCanceled := false
	stages := []botanist.Stage{
		{
			Phase: botanist.PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				return cmd.startTargetWatchers(stageCtx, rs)
			},
		},
		{
			Phase: botanist.PhaseTestExecution,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				close(triggerCrash)
				<-stageCtx.Done()
				stageCanceled = true
				return stageCtx.Err()
			},
		},
	}

	err := cmd.runStages(ctx, rs, stages)
	if !stageCanceled {
		t.Error("active stage canceled = false, want true on serial collection error")
	}
	if !errors.Is(err, serialErr) {
		t.Fatalf("cmd.runStages(ctx, rs, stages) = %v, want %v", err, serialErr)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTestExecution {
		t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTestExecution)
	}
}

func TestStartTargetWatchersStopsOnCancel(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	targetCtx, cancelTargets := context.WithCancel(context.Background())
	defer cancelTargets()

	serialStarted := make(chan struct{})
	waitStarted := make(chan struct{})
	serialExited := false
	waitExited := false

	target := &MockTarget{
		captureSerialLogFunc: func(filename string) error {
			close(serialStarted)
			<-targetCtx.Done()
			time.Sleep(10 * time.Millisecond)
			serialExited = true
			return errors.New("serial closed after cancellation")
		},
		waitFunc: func(waitCtx context.Context) error {
			close(waitStarted)
			<-waitCtx.Done()
			time.Sleep(10 * time.Millisecond)
			waitExited = true
			return errors.New("target stopped after cancellation")
		},
	}

	t.Setenv(constants.SerialLogEnvKey, "")
	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		cancelTargets:  cancelTargets,
		fuchsiaTargets: []targets.FuchsiaTarget{target},
	}

	stageCtx, stageCancel := context.WithCancel(ctx)
	defer stageCancel()

	cmd := &RunCommand{serialLogDir: t.TempDir()}
	if err := cmd.startTargetWatchers(stageCtx, rs); err != nil {
		t.Fatalf("startTargetWatchers failed: %v", err)
	}

	<-serialStarted
	<-waitStarted

	stageCancel()
	rs.session.Teardown()

	if rs.egErr != nil {
		t.Errorf("rs.egErr = %v, want nil on normal teardown", rs.egErr)
	}
	if ctx.Err() == nil {
		t.Error("ctx.Err() = nil, want canceled after teardown")
	}
	if !serialExited || !waitExited {
		t.Errorf("watchers exited = (serial:%t, wait:%t), want (true, true)", serialExited, waitExited)
	}
}

func TestConnectTargetsPrioritizesForegroundFailureOverTeardownWait(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	connectErr := errors.New("ssh connection refused")
	teardownWaitErr := errors.New("target stopped after cancellation")
	target := &MockTarget{
		sshClientFunc: func(attempt int) (*sshutil.Client, error) {
			return nil, connectErr
		},
		waitFunc: func(waitCtx context.Context) error {
			<-waitCtx.Done()
			return teardownWaitErr
		},
	}

	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		fuchsiaTargets: []targets.FuchsiaTarget{target},
		primaryTarget:  target,
	}

	cmd := &RunCommand{
		expectsSSH:        true,
		productBundles:    "test-bundles",
		productBundleName: "test-bundle-name",
	}

	stages := append([]botanist.Stage{
		{
			Phase: botanist.PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *botanist.Session) error {
				return cmd.startTargetWatchers(stageCtx, rs)
			},
		},
	}, cmd.testStages(rs, "tests.json")...)

	err := cmd.runStages(ctx, rs, stages)
	if !errors.Is(err, connectErr) {
		t.Fatalf("cmd.runStages(ctx, rs, stages) = %v, want %v", err, connectErr)
	}
	if errors.Is(err, teardownWaitErr) {
		t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want teardown error %v excluded", err, teardownWaitErr)
	}
	if rs.egErr != nil {
		t.Errorf("rs.egErr = %v, want nil when t.Wait fails after cancellation", rs.egErr)
	}
	var pErr *botanist.PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTargetConnectivity {
		t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTargetConnectivity)
	}
}

func TestRunStagesEgErrFallsBackToTestExecution(t *testing.T) {
	cases := []struct {
		name     string
		stageErr error
	}{
		{name: "nil_stage_error", stageErr: nil},
		{name: "untagged_stage_error", stageErr: errors.New("untagged failure")},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			ctx, _ := newBotanistLoggerCtx(t)
			egErr := errors.New("background eg failure")
			rs := &runSession{
				session: botanist.NewSession(),
				egErr:   egErr,
			}
			cmd := &RunCommand{}
			stages := []botanist.Stage{
				{
					Phase: botanist.PhaseUnknown,
					Run: func(_ context.Context, _ *botanist.Session) error {
						return tc.stageErr
					},
				},
			}
			err := cmd.runStages(ctx, rs, stages)
			if !errors.Is(err, egErr) {
				t.Fatalf("cmd.runStages(ctx, rs, stages) = %v, want %v", err, egErr)
			}
			var pErr *botanist.PhaseError
			if !errors.As(err, &pErr) || pErr.Phase() != botanist.PhaseTestExecution {
				t.Errorf("cmd.runStages(ctx, rs, stages) = %v, want *botanist.PhaseError(%v)", err, botanist.PhaseTestExecution)
			}
		})
	}
}

func TestStartTargetWatchersSetupError(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	blockingFile := filepath.Join(t.TempDir(), "not-a-dir")
	if err := os.WriteFile(blockingFile, []byte("x"), 0o644); err != nil {
		t.Fatalf("failed to create blocking file: %v", err)
	}

	rs := &runSession{
		session:        botanist.NewSession(),
		cancel:         cancel,
		fuchsiaTargets: []targets.FuchsiaTarget{&MockTarget{}},
	}

	cmd := &RunCommand{serialLogDir: blockingFile}
	if err := cmd.startTargetWatchers(ctx, rs); err == nil {
		t.Fatal("expected error when serialLogDir is an existing regular file")
	}
	if ctx.Err() != nil {
		t.Errorf("expected parent ctx to remain active on setup failure, got %v", ctx.Err())
	}
}

func newTestSerialRunCommand(t *testing.T, serialLogDir string) (*RunCommand, *context.Context) {
	t.Helper()
	tempDir := t.TempDir()
	t.Setenv("HOME", tempDir)
	ffxPath := filepath.Join(tempDir, "ffx")
	if err := os.WriteFile(ffxPath, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatalf("failed to write mock ffx: %v", err)
	}

	configFile := filepath.Join(tempDir, "testbed.json")
	if err := os.WriteFile(configFile, []byte(`[{}]`), 0o644); err != nil {
		t.Fatalf("failed to write testbed config: %v", err)
	}

	t.Setenv(testrunnerconstants.TestOutDirEnvKey, t.TempDir())
	t.Setenv(constants.SerialLogEnvKey, "")

	var capturedTargetCtx context.Context
	cmd := &RunCommand{
		ffxPath:      ffxPath,
		configFile:   configFile,
		serialLogDir: serialLogDir,
		fromJSON: func(targetCtx context.Context, _ json.RawMessage, _ targets.Options) (targets.Base, error) {
			capturedTargetCtx = targetCtx
			var target *MockTarget
			target = &MockTarget{
				nodename: "test-serial-target",
				startSerialServerFunc: func() error {
					socketPath := targets.CreateSocketPath("serial")
					l, err := net.Listen("unix", socketPath)
					if err != nil {
						return err
					}
					target.mu.Lock()
					target.serialSocketPath = socketPath
					target.mu.Unlock()
					stop := context.AfterFunc(targetCtx, func() {
						_ = l.Close()
						_ = os.Remove(socketPath)
					})
					t.Cleanup(func() {
						stop()
						_ = l.Close()
						_ = os.Remove(socketPath)
					})
					return nil
				},
				captureSerialLogFunc: func(filename string) error {
					f, err := os.Create(filename)
					if err != nil {
						return err
					}
					defer f.Close()
					<-targetCtx.Done()
					return nil
				},
			}
			return target, nil
		},
	}
	return cmd, &capturedTargetCtx
}

func TestExecutePropagatesWatcherErrorDuringPreflight(t *testing.T) {
	serialLogDir := t.TempDir()
	// Pre-creating a directory at serial_log.txt causes os.MkdirAll(serialLogDir)
	// to succeed while CaptureSerialLog fails asynchronously with EISDIR.
	if err := os.Mkdir(filepath.Join(serialLogDir, "serial_log.txt"), 0o755); err != nil {
		t.Fatalf("failed to create colliding directory: %v", err)
	}

	botfile := filepath.Join(t.TempDir(), "botfile.json")
	if err := os.WriteFile(botfile, []byte(`{"commands": [["/bin/sleep", "60"]]}`), 0o644); err != nil {
		t.Fatalf("failed to write botfile: %v", err)
	}
	t.Setenv("SWARMING_BOT_FILE", botfile)

	cmd, _ := newTestSerialRunCommand(t, serialLogDir)
	err := cmd.execute(context.Background(), []string{"tests.json"})
	if !errors.Is(err, syscall.EISDIR) {
		t.Fatalf("expected EISDIR watcher error to supersede interrupted preflight error, got: %v", err)
	}
}

func TestExecutePreservesPreflightErrorWithActiveWatchers(t *testing.T) {
	serialLogDir := t.TempDir()
	serialLogFile := filepath.Join(serialLogDir, "serial_log.txt")

	botfile := filepath.Join(t.TempDir(), "botfile.json")
	botfileData, err := json.Marshal(map[string]any{
		"commands": [][]string{
			{
				"/bin/sh",
				"-c",
				`while [ ! -f "$1" ]; do sleep 0.01; done; exit 42`,
				"_",
				serialLogFile,
			},
		},
	})
	if err != nil {
		t.Fatalf("failed to marshal botfile: %v", err)
	}
	if err := os.WriteFile(botfile, botfileData, 0o644); err != nil {
		t.Fatalf("failed to write botfile: %v", err)
	}
	t.Setenv("SWARMING_BOT_FILE", botfile)

	cmd, _ := newTestSerialRunCommand(t, serialLogDir)
	err = cmd.execute(context.Background(), []string{"tests.json"})
	if err == nil || !strings.Contains(err.Error(), "exit status 42") {
		t.Fatalf("expected preflight exit status 42 error, got: %v", err)
	}
}

func TestDispatchTestsCreatesTestbedConfigAfterTargetSetup(t *testing.T) {
	tmpDir := t.TempDir()
	t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
	target := newFFXTarget(t, tmpDir, "#!/bin/sh\nexit 0\n", ffxutil.UseFFXLegacy)
	target.GetFFX().SetTarget("")

	var ffxTargetDuringTestConfig string
	var sshCallsDuringTestConfig int
	target.testConfigFunc = func(expectsSSH bool) (any, error) {
		ffxTargetDuringTestConfig = target.GetFFX().GetTarget()
		target.mu.Lock()
		sshCallsDuringTestConfig = target.sshClientCalls
		target.mu.Unlock()
		return targets.TestbedConfig(target, expectsSSH, nil)
	}

	cmd := &RunCommand{
		ffxPath:           filepath.Join(tmpDir, "ffx"),
		expectsSSH:        true,
		productBundles:    "test-bundles",
		productBundleName: "test-bundle-name",
	}

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	_ = runTestStages(
		ctx,
		cancel,
		cmd,
		[]targets.Base{target},
		[]targets.FuchsiaTarget{target},
		target,
		nil,
		filepath.Join(tmpDir, "nonexistent-tests.json"),
		make(botanist.Experiments),
	)

	if sshCallsDuringTestConfig == 0 {
		t.Error("expected SSH connection setup to run before TestConfig")
	}
	if ffxTargetDuringTestConfig != "127.0.0.1" {
		t.Errorf("FFX target during TestConfig = %q, want %q", ffxTargetDuringTestConfig, "127.0.0.1")
	}
}

func writeTestEd25519Key(t *testing.T, dir string) (string, string) {
	t.Helper()
	_, priv, err := ed25519.GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	pkcs8, err := x509.MarshalPKCS8PrivateKey(priv)
	if err != nil {
		t.Fatal(err)
	}
	pemBytes := pem.EncodeToMemory(&pem.Block{Type: "PRIVATE KEY", Bytes: pkcs8})
	privPath := filepath.Join(dir, "id_ed25519")
	pubPath := privPath + ".pub"
	if err := os.WriteFile(privPath, pemBytes, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(pubPath, []byte("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI test\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	return privPath, pubPath
}

func newStrictTestDevice(t *testing.T, ffxScript string, config targets.DeviceConfig, experiments botanist.Experiments) *targets.Device {
	t.Helper()
	tmpDir := t.TempDir()
	ffxPath := filepath.Join(tmpDir, "ffx")
	if err := os.WriteFile(ffxPath, []byte(ffxScript), 0o755); err != nil {
		t.Fatal(err)
	}
	sshPriv, sshPub := writeTestEd25519Key(t, tmpDir)
	baseFFX, err := ffxutil.NewFFXInstance(t.Context(), ffxPath, tmpDir, nil, "", &ffxutil.SSHInfo{SshPriv: sshPriv, SshPub: sshPub}, filepath.Join(tmpDir, "out"), ffxutil.UseFFXStrict)
	if err != nil {
		t.Fatal(err)
	}
	baseFFX.SetStdoutStderr(io.Discard, io.Discard)

	config.SSHKeys = []string{sshPriv}
	dev, err := targets.NewDevice(t.Context(), config, targets.Options{})
	if err != nil {
		t.Fatal(err)
	}
	dev.SetFFX(&targets.FFXInstance{FFXInstance: ffxutil.FFXWithTarget(baseFFX, ""), Experiments: experiments}, baseFFX.Env())
	return dev
}

func TestSetupFFXUSBDriver(t *testing.T) {
	t.Run("discovers_usb_address_and_populates_test_config", func(t *testing.T) {
		baseDir := t.TempDir()
		t.Chdir(baseDir)
		// Use a relative output directory to verify USBSocketPath is normalized
		// to an absolute path for subprocesses running from other directories.
		t.Setenv(testrunnerconstants.TestOutDirEnvKey, "rel_test_out")
		wantSocketDir := filepath.Join(baseDir, "rel_test_out")
		attemptsFile := filepath.Join(baseDir, "attempts")
		script := fmt.Sprintf(`#!/bin/bash
attempts=%q
if [[ "$*" == *"check-ssh-keys"* ]]; then
  exit 0
fi
if [[ "$*" == *"usb-driver"* ]]; then
  trap 'exit 0' TERM INT
  while true; do sleep 1 & wait $!; done
fi
if [[ "$*" == *"target list"* ]]; then
  if [[ "$*" != *"id:USB9876"* ]]; then
    echo '{"type":"user","code":1,"message":"missing target query: '"$*"'"}'
    exit 1
  fi
  count=0
  if [[ -f "$attempts" ]]; then
    count=$(cat "$attempts")
  fi
  count=$((count + 1))
  echo "$count" > "$attempts"
  if [[ "$count" -lt 2 ]]; then
    echo '[]'
    exit 0
  fi
  echo '[{"nodename":"<unknown>","rcs_state":"U","serial":"USB9876","addresses":[]},{"nodename":"fuchsia-usb-dut","rcs_state":"N","serial":"USB9876","addresses":[{"type":"Usb","cid":7}]}]'
  exit 0
fi
exit 0
`, attemptsFile)

		experiments := botanist.GetExperiments([]string{string(botanist.ForceFFXUSB)})
		dev := newStrictTestDevice(t, script, targets.DeviceConfig{
			SerialNumber: "USB9876",
			Network: targets.NetworkProperties{
				Nodename: "fuchsia-usb-dut",
				IPv4Addr: "192.168.42.99",
			},
		}, experiments)

		cmd := &RunCommand{
			usbTargetDiscoverBackoff: 10 * time.Millisecond,
			usbTargetDiscoverTimeout: 5 * time.Second,
		}
		cleanup, err := cmd.setupFFXUSBDriver(t.Context(), dev)
		if err != nil {
			t.Fatalf("setupFFXUSBDriver() failed: %v", err)
		}
		t.Cleanup(cleanup)

		gotSocket := dev.USBSocketPath()
		if !filepath.IsAbs(gotSocket) {
			t.Errorf("dev.USBSocketPath() = %q, want absolute path", gotSocket)
		}
		if filepath.Dir(gotSocket) != wantSocketDir {
			t.Errorf("filepath.Dir(dev.USBSocketPath()) = %q, want %q", filepath.Dir(gotSocket), wantSocketDir)
		}
		if got := dev.USBAddress(); got != "usb:cid:7" {
			t.Errorf("dev.USBAddress() = %q, want %q", got, "usb:cid:7")
		}
		cfgAny, err := dev.TestConfig(true)
		if err != nil {
			t.Fatalf("dev.TestConfig(true) failed: %v", err)
		}
		cfg := cfgAny.(targets.FuchsiaTestbedConfig)
		if cfg.IPv4 != "" || cfg.IPv6 != "" {
			t.Errorf("TestConfig IPv4=%q IPv6=%q, want both empty", cfg.IPv4, cfg.IPv6)
		}
		if cfg.DeviceUSB != "usb:cid:7" {
			t.Errorf("TestConfig DeviceUSB = %q, want %q", cfg.DeviceUSB, "usb:cid:7")
		}
		if cfg.USBSocketPath != gotSocket {
			t.Errorf("TestConfig USBSocketPath = %q, want %q", cfg.USBSocketPath, gotSocket)
		}
	})

	t.Run("multiple_usb_targets_fails", func(t *testing.T) {
		t.Setenv(testrunnerconstants.TestOutDirEnvKey, t.TempDir())
		script := `#!/bin/bash
if [[ "$*" == *"check-ssh-keys"* ]]; then
  exit 0
fi
if [[ "$*" == *"usb-driver"* ]]; then
  trap 'exit 0' TERM INT
  while true; do sleep 1 & wait $!; done
fi
if [[ "$*" == *"target list"* ]]; then
  echo '[{"nodename":"dut-a","rcs_state":"N","serial":"USB9876","addresses":[{"type":"Usb","cid":7}]},{"nodename":"dut-b","rcs_state":"N","serial":"USB9876","addresses":[{"type":"Usb","cid":8}]}]'
  exit 0
fi
exit 0
`
		experiments := botanist.GetExperiments([]string{string(botanist.ForceFFXUSB)})
		dev := newStrictTestDevice(t, script, targets.DeviceConfig{
			SerialNumber: "USB9876",
			Network:      targets.NetworkProperties{Nodename: "fuchsia-usb-dut"},
		}, experiments)
		cmd := &RunCommand{
			usbTargetDiscoverBackoff: 10 * time.Millisecond,
			usbTargetDiscoverTimeout: 5 * time.Second,
		}
		cleanup, err := cmd.setupFFXUSBDriver(t.Context(), dev)
		cleanup()
		if err == nil {
			t.Fatal("setupFFXUSBDriver() with multiple USB targets = nil, want error")
		}
	})

	t.Run("missing_serial_fails", func(t *testing.T) {
		t.Setenv(testrunnerconstants.TestOutDirEnvKey, t.TempDir())
		experiments := botanist.GetExperiments([]string{string(botanist.ForceFFXUSB)})
		dev := newStrictTestDevice(t, "#!/bin/bash\nexit 0\n", targets.DeviceConfig{
			Network: targets.NetworkProperties{Nodename: "fuchsia-usb-dut"},
		}, experiments)
		cmd := &RunCommand{}
		cleanup, err := cmd.setupFFXUSBDriver(t.Context(), dev)
		cleanup()
		if err == nil {
			t.Fatal("setupFFXUSBDriver() with missing serial = nil, want error")
		}
	})
}

// mockFFXPrelude begins a mock ffx script that accepts `check-ssh-keys`, which
// runs when an FFXInstance is created, so the rest of the script is free to
// fail by default.
const mockFFXPrelude = "#!/bin/bash\nif [[ \"$*\" == *\"check-ssh-keys\"* ]]; then\n  exit 0\nfi\n"

// checkRegisteredTargets checks the contents of ffx's
// $SHARED_DATA/targets.json, which must not exist if want is nil.
func checkRegisteredTargets(t *testing.T, ffx *ffxutil.FFXInstance, want []ffxutil.RegisteredTarget) {
	t.Helper()
	got, err := ffx.LoadRegisteredTargets()
	if want == nil {
		if !errors.Is(err, os.ErrNotExist) {
			t.Errorf("LoadRegisteredTargets() = %+v, %v; want os.ErrNotExist", got, err)
		}
		return
	}
	if err != nil || !slices.Equal(got, want) {
		t.Errorf("LoadRegisteredTargets() = %+v, %v; want %+v", got, err, want)
	}
}

func TestIdentifyTarget(t *testing.T) {
	const defaultAddr = "192.168.42.10"
	for _, tc := range []struct {
		name          string
		initialSerial string
		emptyNodename bool
		scriptBody    string
		wantSerial    string
		wantNodename  string
		wantLogSubstr string
		// wantNoFFXCall means identifyTarget must not query ffx.
		wantNoFFXCall bool
	}{
		{
			name:         "populates_serial_when_rcs_ready",
			scriptBody:   `echo '[{"nodename":"fuchsia-5254-1234-1234","rcs_state":"Y","serial":"EM-B89E30F7F"}]'`,
			wantSerial:   "EM-B89E30F7F",
			wantNodename: "mock-target",
		},
		{
			name:          "discovers_nodename_and_serial_when_target_nodename_empty",
			emptyNodename: true,
			scriptBody:    `echo '[{"nodename":"fuchsia-gce-1","rcs_state":"Y","serial":"GC-998877"}]'`,
			wantSerial:    "GC-998877",
			wantNodename:  "fuchsia-gce-1",
		},
		{
			name:          "skips_ffx_call_when_serial_and_nodename_already_known",
			initialSerial: "STATIC-SER001",
			scriptBody:    "exit 1",
			wantSerial:    "STATIC-SER001",
			wantNodename:  "mock-target",
			wantNoFFXCall: true,
		},
		{
			name:          "logs_and_ignores_failing_ffx",
			emptyNodename: true,
			scriptBody:    "exit 1",
			wantLogSubstr: "unable to identify target <unknown>",
		},
		{
			name:          "logs_and_ignores_when_rcs_not_ready",
			scriptBody:    `echo '[{"nodename":"192.168.42.10","rcs_state":"N","serial":"<unknown>"}]'`,
			wantNodename:  "mock-target",
			wantLogSubstr: "RCS not ready",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			script := fmt.Sprintf(`if [[ "$*" != *"-c discovery.timeout=15000"* || "$*" != *"target list %s"* ]]; then
  echo "unexpected ffx args: $*" >&2
  exit 1
fi
%s
`, defaultAddr, tc.scriptBody)
			target := newFFXTarget(t, t.TempDir(), mockFFXPrelude+script, ffxutil.UseFFXStrict)
			target.emptyNodename = tc.emptyNodename
			if tc.initialSerial != "" {
				target.SetSerialNumber(tc.initialSerial)
			}
			var logBuf syncBuffer
			logCtx := logger.WithLogger(t.Context(), logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))
			identifyTarget(logCtx, target, defaultAddr)

			if got := target.Nodename(); got != tc.wantNodename {
				t.Errorf("identifyTarget() target.Nodename() = %q, want %q", got, tc.wantNodename)
			}
			if got := target.SerialNumber(); got != tc.wantSerial {
				t.Errorf("identifyTarget() target.SerialNumber() = %q, want %q", got, tc.wantSerial)
			}
			// The mock ffx fails every query in the skip case, which
			// identifyTarget would log.
			if tc.wantNoFFXCall && strings.Contains(logBuf.String(), "unable to identify target") {
				t.Errorf("identifyTarget() queried ffx; log = %q", logBuf.String())
			}
			if tc.wantLogSubstr != "" && !strings.Contains(logBuf.String(), tc.wantLogSubstr) {
				t.Errorf("identifyTarget() log = %q, want substring %q", logBuf.String(), tc.wantLogSubstr)
			}
		})
	}
}

func TestDispatchTests_UseSerialTargetID(t *testing.T) {
	for _, tc := range []struct {
		name           string
		experiments    []string
		emptyNodename  bool
		wantSerial     string
		wantTarget     string
		wantRegistered []ffxutil.RegisteredTarget
		// wantNodenameEnv is the FUCHSIA_NODENAME that testrunner runs with.
		wantNodenameEnv string
	}{
		{
			name:        "with_use_serial_target_id",
			experiments: []string{string(botanist.UseSerialTargetID)},
			wantSerial:  "EM-DISPATCH1",
			wantTarget:  "id:EM-DISPATCH1",
			wantRegistered: []ffxutil.RegisteredTarget{
				{Nodename: "mock-target", ID: "EM-DISPATCH1", Address: "127.0.0.1"},
			},
			wantNodenameEnv: "mock-target",
		},
		{
			// A discovered nodename is registered, but FUCHSIA_NODENAME stays
			// empty so testrunner does not take the target for a physical
			// device with a static nodename.
			name:          "discovered_nodename_not_exported",
			experiments:   []string{string(botanist.UseSerialTargetID)},
			emptyNodename: true,
			wantSerial:    "EM-DISPATCH1",
			wantTarget:    "id:EM-DISPATCH1",
			wantRegistered: []ffxutil.RegisteredTarget{
				{Nodename: "mock-target", ID: "EM-DISPATCH1", Address: "127.0.0.1"},
			},
		},
		{
			// Without the experiment, botanist neither queries the target nor
			// records it in testbed.json or $SHARED_DATA/targets.json.
			name:            "without_experiment",
			wantTarget:      "127.0.0.1",
			wantNodenameEnv: "mock-target",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			script := `if [[ "$*" == *"target list 127.0.0.1"* ]]; then
  echo '[{"nodename":"mock-target","rcs_state":"Y","serial":"EM-DISPATCH1"}]'
fi
`
			tmpDir := t.TempDir()
			target := newFFXTarget(t, tmpDir, mockFFXPrelude+script, ffxutil.UseFFXStrict)
			target.emptyNodename = tc.emptyNodename
			target.testConfigFunc = func(expectsSSH bool) (any, error) {
				return targets.TestbedConfig(target, expectsSSH, nil)
			}
			experiments := botanist.GetExperiments(tc.experiments)
			target.ffx.Experiments = experiments

			t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
			t.Setenv(constants.NodenameEnvKey, "nodename-not-set-by-botanist")

			cmd := &RunCommand{
				ffxPath:           filepath.Join(tmpDir, "ffx"),
				expectsSSH:        true,
				productBundles:    "test-bundles",
				productBundleName: "test-bundle-name",
			}
			_ = runTestStages(
				t.Context(),
				func() {},
				cmd,
				[]targets.Base{target},
				[]targets.FuchsiaTarget{target},
				target,
				nil,
				filepath.Join(tmpDir, "nonexistent-tests.json"),
				experiments,
			)

			if len(cmd.testrunnerOptions.TestbedConfig) != 1 {
				t.Fatalf("len(TestbedConfig) = %d, want 1", len(cmd.testrunnerOptions.TestbedConfig))
			}
			gotCfg, ok := cmd.testrunnerOptions.TestbedConfig[0].(targets.FuchsiaTestbedConfig)
			if !ok {
				t.Fatalf("TestbedConfig[0] has type %T, want targets.FuchsiaTestbedConfig", cmd.testrunnerOptions.TestbedConfig[0])
			}
			if gotCfg.DeviceSerial != tc.wantSerial {
				t.Errorf("TestbedConfig[0].DeviceSerial = %q, want %q", gotCfg.DeviceSerial, tc.wantSerial)
			}
			if got := target.SerialNumber(); got != tc.wantSerial {
				t.Errorf("target.SerialNumber() = %q, want %q", got, tc.wantSerial)
			}
			if got := target.GetFFX().GetTarget(); got != tc.wantTarget {
				t.Errorf("target.GetFFX().GetTarget() = %q, want %q", got, tc.wantTarget)
			}
			if got := os.Getenv(constants.NodenameEnvKey); got != tc.wantNodenameEnv {
				t.Errorf("%s = %q, want %q", constants.NodenameEnvKey, got, tc.wantNodenameEnv)
			}

			checkRegisteredTargets(t, target.ffx.FFXInstance, tc.wantRegistered)
		})
	}
}

func TestConfigureAndRegisterTarget_MultiTarget(t *testing.T) {
	script := `if [[ "$*" == *"target list 192.168.42.12"* ]]; then
  echo '[{"nodename":"fuchsia-gce-1","rcs_state":"Y","serial":"GC-998877"}]'
  exit 0
fi
exit 1
`
	base := newFFXTarget(t, t.TempDir(), mockFFXPrelude+script, ffxutil.UseFFXStrict)
	experiments := botanist.GetExperiments([]string{string(botanist.UseSerialTargetID)})

	cmd := &RunCommand{}
	for _, tc := range []struct {
		ip           string
		nodename     string
		serial       string
		wantNodename string
		wantSerial   string
		// wantTarget is the expected ffx target, or empty for the IP address.
		wantTarget string
	}{
		// A target with a statically known serial number and nodename.
		{ip: "192.168.42.10", nodename: "fuchsia-dev-1", serial: "SER001", wantNodename: "fuchsia-dev-1", wantSerial: "SER001", wantTarget: "id:SER001"},
		// A target identified at runtime.
		{ip: "192.168.42.12", wantNodename: "fuchsia-gce-1", wantSerial: "GC-998877", wantTarget: "id:GC-998877"},
		// A target that can't be identified keeps using its IP address.
		{ip: "192.168.42.13"},
	} {
		target := &MockTarget{
			ffx:           &targets.FFXInstance{FFXInstance: ffxutil.FFXWithTarget(base.ffx.FFXInstance, "")},
			nodename:      tc.nodename,
			emptyNodename: tc.nodename == "",
			serialNum:     tc.serial,
			sharedData:    base.sharedData,
		}
		addr := net.IPAddr{IP: net.ParseIP(tc.ip)}
		forceUSB, cleanup, err := cmd.configureAndRegisterTarget(t.Context(), target, addr, experiments)
		if err != nil {
			t.Fatalf("configureAndRegisterTarget(%s) failed: %s", tc.ip, err)
		}
		t.Cleanup(cleanup)
		if forceUSB {
			t.Errorf("configureAndRegisterTarget(%s) forceUSB = %v, want false", tc.ip, forceUSB)
		}
		wantTarget := cmp.Or(tc.wantTarget, tc.ip)
		if got := target.GetFFX().GetTarget(); got != wantTarget {
			t.Errorf("configureAndRegisterTarget(%s) GetTarget() = %q, want %q", tc.ip, got, wantTarget)
		}
		if got := target.Nodename(); got != tc.wantNodename {
			t.Errorf("configureAndRegisterTarget(%s) Nodename() = %q, want %q", tc.ip, got, tc.wantNodename)
		}
		if got := target.SerialNumber(); got != tc.wantSerial {
			t.Errorf("configureAndRegisterTarget(%s) SerialNumber() = %q, want %q", tc.ip, got, tc.wantSerial)
		}
	}

	checkRegisteredTargets(t, base.ffx.FFXInstance, []ffxutil.RegisteredTarget{
		{Nodename: "fuchsia-dev-1", ID: "SER001", Address: "192.168.42.10"},
		{Nodename: "fuchsia-gce-1", ID: "GC-998877", Address: "192.168.42.12"},
	})
}

func setupExecuteTestEnv(t *testing.T) (ffxPath, configPath string) {
	t.Helper()
	tmpDir := t.TempDir()
	t.Setenv("HOME", tmpDir)
	t.Setenv(testrunnerconstants.TestOutDirEnvKey, filepath.Join(tmpDir, "out"))
	t.Setenv("SWARMING_BOT_FILE", "")

	sshDir := filepath.Join(tmpDir, ".ssh")
	if err := os.MkdirAll(sshDir, 0o700); err != nil {
		t.Fatal(err)
	}
	privPath, pubPath := writeTestEd25519Key(t, sshDir)
	if err := os.Rename(privPath, filepath.Join(sshDir, "fuchsia_ed25519")); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(pubPath, filepath.Join(sshDir, "fuchsia_ed25519.pub")); err != nil {
		t.Fatal(err)
	}

	ffxPath = filepath.Join(tmpDir, "ffx")
	if err := os.WriteFile(ffxPath, []byte("#!/bin/sh\nexit 0\n"), 0o755); err != nil {
		t.Fatal(err)
	}

	configPath = filepath.Join(tmpDir, "config.json")
	if err := os.WriteFile(configPath, []byte(`[{"type": "device", "network": {"nodename": "test-dut"}}]`), 0o600); err != nil {
		t.Fatal(err)
	}
	return ffxPath, configPath
}

func TestExecuteTimeoutLogging(t *testing.T) {
	runAndCheckTimeoutLog := func(t *testing.T, baseCtx context.Context, cmd *RunCommand, wantTimeoutLogged bool) error {
		t.Helper()
		var errBuf bytes.Buffer
		logCtx := logger.WithLogger(baseCtx, logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), io.Discard, &errBuf, "botanist "))
		err := cmd.execute(logCtx, []string{filepath.Join(t.TempDir(), "nonexistent-tests.json")})
		if err == nil {
			t.Fatal("expected execute() to return an error")
		}
		gotErrLog := errBuf.String()
		if wantTimeoutLogged {
			wantMsg := fmt.Sprintf("botanist ERROR: %s (%s)", constants.CommandExceededTimeoutMsg, cmd.timeout)
			if got := strings.Count(gotErrLog, wantMsg); got != 1 {
				t.Errorf("error log count for %q = %d, want 1; full error log:\n%s", wantMsg, got, gotErrLog)
			}
		} else if strings.Contains(gotErrLog, constants.CommandExceededTimeoutMsg) {
			t.Errorf("unexpected timeout log:\n%s", gotErrLog)
		}
		return err
	}

	t.Run("logs timeout without data race after errgroup reassigns ctx", func(t *testing.T) {
		ffxPath, configPath := setupExecuteTestEnv(t)
		tmpDir := t.TempDir()
		preflightMarker := filepath.Join(tmpDir, "preflight_started")
		botfilePath := filepath.Join(tmpDir, "botfile.json")
		if err := jsonutil.WriteToFile(botfilePath, map[string][][]string{
			"commands": {
				{"touch", preflightMarker},
				{"sleep", "60"},
			},
		}); err != nil {
			t.Fatal(err)
		}
		t.Setenv("SWARMING_BOT_FILE", botfilePath)

		err := runAndCheckTimeoutLog(t, t.Context(), &RunCommand{
			ffxPath:    ffxPath,
			configFile: configPath,
			timeout:    2 * time.Second,
		}, true)
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("execute() error = %v, want context.DeadlineExceeded", err)
		}
		if _, err := os.Stat(preflightMarker); err != nil {
			t.Fatalf("expected execute() to reach runPreflights after errgroup.WithContext: %v", err)
		}
	})

	t.Run("logs timeout before execute returns on immediate timeout", func(t *testing.T) {
		// An already-expired duration makes context.WithTimeout start in the
		// DeadlineExceeded state so execute() returns before the AfterFunc watcher
		// necessarily runs, exercising the deferred maybeLogTimeout path.
		_ = runAndCheckTimeoutLog(t, t.Context(), &RunCommand{
			skipSetup: true,
			timeout:   -1 * time.Nanosecond,
		}, true)
	})

	t.Run("does not log timeout when canceled before deadline", func(t *testing.T) {
		ffxPath, configPath := setupExecuteTestEnv(t)
		// Leave productBundles empty so dispatchTests cancels ctx and returns early.
		err := runAndCheckTimeoutLog(t, t.Context(), &RunCommand{
			ffxPath:    ffxPath,
			configFile: configPath,
			timeout:    time.Minute,
		}, false)
		if !strings.Contains(err.Error(), "-product-bundles is required") {
			t.Fatalf("execute() error = %v, want -product-bundles validation error", err)
		}
	})

	t.Run("does not log timeout when timeout is zero", func(t *testing.T) {
		expiredCtx, cancel := context.WithTimeout(t.Context(), -1*time.Nanosecond)
		defer cancel()
		_ = runAndCheckTimeoutLog(t, expiredCtx, &RunCommand{
			skipSetup: true,
			timeout:   0,
		}, false)
	})
}

type testSerialEnv struct {
	cmd         *RunCommand
	rs          *runSession
	ctx         context.Context
	cancel      context.CancelFunc
	stageCtx    context.Context
	stageCancel context.CancelFunc
	targetCtx   context.Context
	socketPath  string
}

func setupTestSerialEnvironment(t *testing.T) *testSerialEnv {
	t.Helper()
	t.Setenv("SWARMING_BOT_FILE", "")
	cmd, capturedTargetCtx := newTestSerialRunCommand(t, t.TempDir())
	ctx, cancel := context.WithCancel(context.Background())
	targetCtx, cancelTargets := context.WithCancel(ctx)
	stageCtx, stageCancel := context.WithCancel(ctx)
	t.Cleanup(func() {
		stageCancel()
		cancelTargets()
		cancel()
	})
	rs := &runSession{
		session:       botanist.NewSession(),
		cancel:        cancel,
		targetCtx:     targetCtx,
		cancelTargets: cancelTargets,
	}
	if err := cmd.setupEnvironment(stageCtx, rs); err != nil {
		t.Fatalf("setupEnvironment failed: %v", err)
	}
	socketPath := rs.primaryTarget.SerialSocketPath()
	if socketPath == "" {
		t.Fatal("expected non-empty SerialSocketPath for serial target")
	}
	if *capturedTargetCtx != targetCtx {
		t.Fatal("expected deriveTargetsFromFile to receive rs.targetCtx")
	}
	return &testSerialEnv{
		cmd:         cmd,
		rs:          rs,
		ctx:         ctx,
		cancel:      cancel,
		stageCtx:    stageCtx,
		stageCancel: stageCancel,
		targetCtx:   targetCtx,
		socketPath:  socketPath,
	}
}

func assertUnixSocketListening(t *testing.T, socketPath string) {
	t.Helper()
	conn, err := net.Dial("unix", socketPath)
	if err != nil {
		t.Fatalf("expected serial server to be listening: %v", err)
	}
	_ = conn.Close()
}

func waitForUnixSocketClosed(t *testing.T, socketPath string) {
	t.Helper()
	deadline := time.Now().Add(2 * time.Second)
	for time.Now().Before(deadline) {
		c, err := net.Dial("unix", socketPath)
		if err != nil {
			return
		}
		_ = c.Close()
		time.Sleep(20 * time.Millisecond)
	}
	t.Errorf("expected serial server socket %s to close", socketPath)
}

func TestSetupEnvironmentKeepsSerialServerAliveDuringTeardown(t *testing.T) {
	env := setupTestSerialEnvironment(t)

	cleanupRan := false
	env.rs.session.Cleanup(func() {
		cleanupRan = true
		if env.targetCtx.Err() != nil {
			t.Errorf("expected targetCtx to remain active during teardown, got: %v", env.targetCtx.Err())
		}
		// Verify serial server is still responsive during teardown even though stageCtx was canceled.
		conn, err := net.Dial("unix", env.socketPath)
		if err != nil {
			t.Errorf("expected serial server to be alive during teardown: %v", err)
		} else {
			_ = conn.Close()
		}
	})

	// Cancel the stage context as execute() does before Teardown().
	env.stageCancel()
	env.rs.session.Teardown()

	if !cleanupRan {
		t.Error("expected teardown cleanup to have run")
	}
	if env.rs.egErr != nil {
		t.Errorf("expected rs.egErr to be nil, got: %v", env.rs.egErr)
	}
	if env.targetCtx.Err() == nil {
		t.Error("expected targetCtx to be canceled after Teardown")
	}

	// After Teardown completes, the serial server should be stopped and connection should fail.
	waitForUnixSocketClosed(t, env.socketPath)
}

func TestSetupEnvironmentCancelsTargetCtxOnCommandTimeout(t *testing.T) {
	env := setupTestSerialEnvironment(t)
	assertUnixSocketListening(t, env.socketPath)

	// Cancel the outer command context mid-stage (simulating command timeout).
	env.cancel()

	waitForUnixSocketClosed(t, env.socketPath)

	env.stageCancel()
	env.rs.session.Teardown()
}

func TestSetupEnvironmentCancelsTargetCtxOnWatcherCrash(t *testing.T) {
	env := setupTestSerialEnvironment(t)
	assertUnixSocketListening(t, env.socketPath)

	triggerCrash := make(chan struct{})
	crashingTarget := &MockTarget{
		nodename: "crashing-target",
		waitFunc: func(waitCtx context.Context) error {
			<-triggerCrash
			return errors.New("simulated watcher crash")
		},
	}
	crashingRS := &runSession{
		session:        env.rs.session,
		cancel:         env.cancel,
		cancelTargets:  env.rs.cancelTargets,
		fuchsiaTargets: []targets.FuchsiaTarget{crashingTarget},
	}
	if err := env.cmd.startTargetWatchers(env.stageCtx, crashingRS); err != nil {
		t.Fatalf("startTargetWatchers failed: %v", err)
	}

	// Trigger the crash while stageCtx is still active.
	close(triggerCrash)

	select {
	case <-env.ctx.Done():
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for outer ctx to be canceled")
	}

	waitForUnixSocketClosed(t, env.socketPath)

	env.stageCancel()
	env.rs.session.Teardown()
}

func TestStartRegistryWatch(t *testing.T) {
	// The first watch exits at once; botanist restarts it, and the second one
	// reports that it is watching and runs until it is stopped.
	script := `if [[ "$*" == *"target registry watch"* ]]; then
  calls="$(dirname "$0")/watch_calls"
  echo "$*" >> "$calls"
  if [[ "$(wc -l < "$calls")" -eq 1 ]]; then
    exit 1
  fi
  echo '{"watching":{"path":"targets.json","queries":["id:EM-1","fuchsia-emulator"]}}'
  exec sleep 60
fi
exit 1
`
	tmpDir := t.TempDir()
	target := newFFXTarget(t, tmpDir, mockFFXPrelude+script, ffxutil.UseFFXStrict)
	var logBuf syncBuffer
	ctx := logger.WithLogger(t.Context(), logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""))

	stop := startRegistryWatch(ctx, target.ffx.FFXInstance, []string{"id:EM-1", "fuchsia-emulator"})
	stopped := make(chan struct{})
	go func() {
		stop()
		close(stopped)
	}()
	select {
	case <-stopped:
	case <-time.After(10 * time.Second):
		t.Fatal("stopping the registry watch did not return")
	}

	calls, err := os.ReadFile(filepath.Join(tmpDir, "watch_calls"))
	if err != nil {
		t.Fatal(err)
	}
	lines := strings.Split(strings.TrimSpace(string(calls)), "\n")
	if len(lines) != 2 {
		t.Errorf("ffx target registry watch ran %d times, want 2:\n%s", len(lines), calls)
	}
	for _, line := range lines {
		if !strings.HasSuffix(line, "target registry watch id:EM-1 fuchsia-emulator") {
			t.Errorf("ffx ran with %q, want it to end with the watch command and queries", line)
		}
	}
	logs := logBuf.String()
	if !strings.Contains(logs, `ffx target registry watch: {"watching"`) {
		t.Errorf("logs don't include the watch output:\n%s", logs)
	}
	if strings.Contains(logs, "did not start watching") {
		t.Errorf("startRegistryWatch returned after timing out instead of once the watch started:\n%s", logs)
	}

	t.Run("cancels_readiness_wait", func(t *testing.T) {
		neverReady := `if [[ "$*" == *"target registry watch"* ]]; then
  exec sleep 60
fi
exit 1
`
		tmpDir := t.TempDir()
		target := newFFXTarget(t, tmpDir, mockFFXPrelude+neverReady, ffxutil.UseFFXStrict)
		var cancelLogBuf syncBuffer
		ctx, cancel := context.WithCancel(logger.WithLogger(t.Context(), logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &cancelLogBuf, &cancelLogBuf, "")))
		cancel()

		done := make(chan func(), 1)
		go func() {
			done <- startRegistryWatch(ctx, target.ffx.FFXInstance, []string{"id:EM-1"})
		}()
		select {
		case stop := <-done:
			stop()
		case <-time.After(2 * time.Second):
			t.Fatal("startRegistryWatch did not return promptly after context cancellation")
		}
		if logs := cancelLogBuf.String(); strings.Contains(logs, "did not start watching") {
			t.Errorf("startRegistryWatch logged readiness timeout after cancellation:\n%s", logs)
		}
	})
}

func TestStartEmulatorRegistryWatch(t *testing.T) {
	// The mock ffx records each watch command line, reports that it is
	// watching, and runs until it is stopped.
	script := `if [[ "$*" == *"target registry watch"* ]]; then
  echo "$*" >> "$(dirname "$0")/watch_calls"
  echo '{"watching":{"path":"targets.json","queries":[]}}'
  exec sleep 60
fi
exit 1
`
	newEmulator := func(t *testing.T, base *ffxutil.FFXInstance, ffxTarget string) *targets.Emulator {
		t.Helper()
		emu, err := targets.NewEmulator(t.Context(), targets.EmulatorConfig{Target: targets.TargetX64}, targets.Options{}, "qemu")
		if err != nil {
			t.Fatalf("NewEmulator() failed: %s", err)
		}
		emu.SetFFX(&targets.FFXInstance{FFXInstance: ffxutil.FFXWithTarget(base, ffxTarget)}, nil)
		return emu
	}

	for _, tc := range []struct {
		name string
		// targets returns the run's targets, whose FFXInstances are copies of base.
		targets func(t *testing.T, base *ffxutil.FFXInstance) []targets.FuchsiaTarget
		// wantQueries is the queries the watch runs with, or empty if botanist
		// shouldn't start a watch.
		wantQueries string
	}{
		{
			// Only emulators addressed by `id:<serial>` have registry entries whose
			// addresses change, and each is watched by serial number and nodename.
			name: "watches_id_emulators",
			targets: func(t *testing.T, base *ffxutil.FFXInstance) []targets.FuchsiaTarget {
				return []targets.FuchsiaTarget{
					newEmulator(t, base, "fe80::1%qemu"),
					&MockTarget{ffx: &targets.FFXInstance{FFXInstance: ffxutil.FFXWithTarget(base, "id:SER-1")}},
					newEmulator(t, base, "id:EM-1"),
				}
			},
			wantQueries: "id:EM-1 " + targets.DefaultEmulatorNodename,
		},
		{
			name: "no_id_emulators",
			targets: func(t *testing.T, base *ffxutil.FFXInstance) []targets.FuchsiaTarget {
				return []targets.FuchsiaTarget{
					newEmulator(t, base, "fe80::1%qemu"),
					&MockTarget{ffx: &targets.FFXInstance{FFXInstance: ffxutil.FFXWithTarget(base, "id:SER-1")}},
				}
			},
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			base := newFFXTarget(t, tmpDir, mockFFXPrelude+script, ffxutil.UseFFXStrict).ffx.FFXInstance
			fuchsiaTargets := tc.targets(t, base)

			startEmulatorRegistryWatch(t.Context(), fuchsiaTargets)()

			calls, err := os.ReadFile(filepath.Join(tmpDir, "watch_calls"))
			if tc.wantQueries == "" {
				if !errors.Is(err, os.ErrNotExist) {
					t.Errorf("ffx target registry watch ran (%q, %v), want no watch", calls, err)
				}
				return
			}
			if err != nil {
				t.Fatal(err)
			}
			lines := strings.Split(strings.TrimSpace(string(calls)), "\n")
			if len(lines) != 1 {
				t.Fatalf("ffx target registry watch ran %d times, want 1:\n%s", len(lines), calls)
			}
			if want := "target registry watch " + tc.wantQueries; !strings.HasSuffix(lines[0], want) {
				t.Errorf("ffx ran with %q, want it to end with %q", lines[0], want)
			}
			const mdnsInterfaces = "discovery.mdns.interfaces=qemu"
			if !strings.Contains(lines[0], mdnsInterfaces) {
				t.Errorf("ffx ran with %q, want it to set %s", lines[0], mdnsInterfaces)
			}
			// The interface limit applies only to the watch, not to the targets'
			// own ffx commands.
			for _, target := range fuchsiaTargets {
				if args := strings.Join(target.GetFFX().Command("target", "echo").Args, " "); strings.Contains(args, mdnsInterfaces) {
					t.Errorf("%s's ffx commands set %s: %q", target.GetFFX().GetTarget(), mdnsInterfaces, args)
				}
			}
		})
	}
}

func TestDispatchTestsDMCUsbDiag(t *testing.T) {
	writeDMCLogger := func(t *testing.T, tmpDir, extraBody string) (string, string) {
		t.Helper()
		callsFile := filepath.Join(tmpDir, "dmc_calls.log")
		dmcPath := filepath.Join(tmpDir, "dmc")
		script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$*\" >> %q\n%s\n", callsFile, extraBody)
		if err := os.WriteFile(dmcPath, []byte(script), 0o755); err != nil {
			t.Fatalf("failed to write mock dmc script: %v", err)
		}
		return dmcPath, callsFile
	}

	readDMCCalls := func(t *testing.T, callsFile string) []string {
		t.Helper()
		data, err := os.ReadFile(callsFile)
		if errors.Is(err, os.ErrNotExist) {
			return nil
		}
		if err != nil {
			t.Fatalf("failed to read %s: %v", callsFile, err)
		}
		trimmed := strings.TrimSpace(string(data))
		if trimmed == "" {
			return nil
		}
		return strings.Split(trimmed, "\n")
	}

	sshAuthErr := errors.New("ssh auth failed")
	timeoutErr := sshutil.ConnectionError{
		Err: fmt.Errorf("timed out trying to connect to ssh after 2m0s: %w", context.DeadlineExceeded),
	}

	tests := []struct {
		name          string
		unsetDMCPath  bool
		dmcExtra      string
		nodename      string
		expectsSSH    bool
		startErr      error
		sshErr        error
		wantErrIs     error
		wantErrSubstr string
		wantCalls     []string
	}{
		{
			name:          "start_failure",
			nodename:      "fuchsia-node-1",
			startErr:      errors.New("start failed"),
			wantErrSubstr: constants.FailedToStartTargetMsg,
			wantCalls:     []string{"usb-diag -nodename fuchsia-node-1 -timeout 5"},
		},
		{
			name:       "ssh_non_timeout_failure",
			nodename:   "fuchsia-node-1",
			expectsSSH: true,
			sshErr:     sshAuthErr,
			wantErrIs:  sshAuthErr,
			wantCalls:  []string{"usb-diag -nodename fuchsia-node-1 -timeout 5"},
		},
		{
			name:       "ssh_timeout_power_cycle_fails",
			nodename:   "fuchsia-node-1",
			expectsSSH: true,
			dmcExtra:   "if [ \"$1\" = \"set-power-state\" ]; then exit 1; fi",
			sshErr:     timeoutErr,
			wantErrIs:  context.DeadlineExceeded,
			wantCalls: []string{
				"usb-diag -nodename fuchsia-node-1 -timeout 5",
				"set-power-state --nodename fuchsia-node-1 --state cycle",
			},
		},
		{
			name:       "ssh_timeout_power_cycle_succeeds_then_ssh_fails",
			nodename:   "fuchsia-node-1",
			expectsSSH: true,
			sshErr:     timeoutErr,
			wantErrIs:  context.DeadlineExceeded,
			wantCalls: []string{
				"usb-diag -nodename fuchsia-node-1 -timeout 5",
				"set-power-state --nodename fuchsia-node-1 --state cycle",
			},
		},
		{
			name:         "noop_dmc_path_unset",
			unsetDMCPath: true,
			nodename:     "fuchsia-node-1",
			expectsSSH:   true,
			sshErr:       sshAuthErr,
			wantErrIs:    sshAuthErr,
		},
		{
			name:          "noop_emulator_start_failure",
			nodename:      targets.DefaultEmulatorNodename,
			startErr:      errors.New("emu start failed"),
			wantErrSubstr: constants.FailedToStartTargetMsg,
		},
		{
			name:       "noop_emulator_ssh_timeout",
			nodename:   targets.DefaultEmulatorNodename,
			expectsSSH: true,
			sshErr:     timeoutErr,
			wantErrIs:  context.DeadlineExceeded,
		},
	}
	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
			dmcPath, callsFile := writeDMCLogger(t, tmpDir, tc.dmcExtra)
			if tc.unsetDMCPath {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, "")
			} else {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, dmcPath)
			}

			target := &MockTarget{nodename: tc.nodename}
			if tc.startErr != nil {
				target.startFunc = func(context.Context, []string, string, bool) error {
					return tc.startErr
				}
			}
			if tc.sshErr != nil {
				target.sshClientFunc = func(int) (*sshutil.Client, error) {
					return nil, tc.sshErr
				}
			}
			cmd := &RunCommand{
				expectsSSH:        tc.expectsSSH,
				productBundles:    "test-bundles",
				productBundleName: "test-bundle-name",
			}
			ctx, cancel := context.WithCancel(t.Context())
			defer cancel()
			err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{target}, target, nil, "tests.json", make(botanist.Experiments))
			if err == nil {
				t.Fatal("runTestStages error = nil, want non-nil error")
			}
			if tc.wantErrIs != nil && !errors.Is(err, tc.wantErrIs) {
				t.Fatalf("runTestStages error = %v, want %v", err, tc.wantErrIs)
			}
			if tc.wantErrSubstr != "" && !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Fatalf("runTestStages error = %v, want substring %q", err, tc.wantErrSubstr)
			}
			got := readDMCCalls(t, callsFile)
			if !slices.Equal(got, tc.wantCalls) {
				t.Errorf("dmc calls = %q, want %q", got, tc.wantCalls)
			}
		})
	}

	t.Run("start_targets_multi_target_failure", func(t *testing.T) {
		tests := []struct {
			name          string
			targetAUsePBs bool
			targetAFunc   func(context.Context, []string, string, bool) error
			targetBFunc   func(context.Context, []string, string, bool) error
			wantCalls     []string
		}{
			{
				name: "healthy_sibling_completed",
				targetAFunc: func(context.Context, []string, string, bool) error {
					return nil
				},
				targetBFunc: func(context.Context, []string, string, bool) error {
					return errors.New("start failed on target B")
				},
				wantCalls: []string{"usb-diag -nodename fuchsia-node-b -timeout 5"},
			},
			{
				name: "healthy_sibling_canceled_by_errgroup",
				targetAFunc: func(ctx context.Context, _ []string, _ string, _ bool) error {
					<-ctx.Done()
					return ctx.Err()
				},
				targetBFunc: func(context.Context, []string, string, bool) error {
					return errors.New("start failed on target B")
				},
				wantCalls: []string{"usb-diag -nodename fuchsia-node-b -timeout 5"},
			},
			{
				name:          "product_bundle_read_error_skips_canceled_sibling",
				targetAUsePBs: true,
				targetBFunc: func(ctx context.Context, _ []string, _ string, _ bool) error {
					<-ctx.Done()
					return ctx.Err()
				},
			},
		}
		for _, tc := range tests {
			t.Run(tc.name, func(t *testing.T) {
				tmpDir := t.TempDir()
				t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
				dmcPath, callsFile := writeDMCLogger(t, tmpDir, "")
				t.Setenv(testrunnerconstants.DMCPathEnvKey, dmcPath)

				targetA := &MockTarget{
					nodename:          "fuchsia-node-a",
					useProductBundles: tc.targetAUsePBs,
					startFunc:         tc.targetAFunc,
				}
				targetB := &MockTarget{
					nodename:  "fuchsia-node-b",
					startFunc: tc.targetBFunc,
				}
				cmd := &RunCommand{
					productBundles:    filepath.Join(tmpDir, "missing_bundles.json"),
					productBundleName: "test-bundle-name",
				}
				ctx, cancel := context.WithCancel(t.Context())
				defer cancel()
				err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{targetA, targetB}, targetA, nil, "tests.json", make(botanist.Experiments))
				if err == nil || !strings.Contains(err.Error(), constants.FailedToStartTargetMsg) {
					t.Fatalf("runTestStages error = %v, want %q", err, constants.FailedToStartTargetMsg)
				}
				got := readDMCCalls(t, callsFile)
				if !slices.Equal(got, tc.wantCalls) {
					t.Errorf("dmc calls = %q, want %q", got, tc.wantCalls)
				}
			})
		}
	})

	t.Run("start_targets_skips_duplicate_after_placeInFastboot", func(t *testing.T) {
		tmpDir := t.TempDir()
		t.Setenv(testrunnerconstants.TestOutDirEnvKey, tmpDir)
		dmcPath, callsFile := writeDMCLogger(t, tmpDir, `
if [ "$1" = "health-check" ]; then
  printf '[{"nodename":"fuchsia-node-1","state":"healthy","status_message":"","dms_state":"AVAILABLE"}]\n'
fi
`)
		t.Setenv(testrunnerconstants.DMCPathEnvKey, dmcPath)

		pbFile := filepath.Join(tmpDir, "product_bundles.json")
		if err := os.WriteFile(pbFile, []byte(`[{"name":"test-bundle-name","path":"/tmp/pb"}]`), 0o600); err != nil {
			t.Fatal(err)
		}
		ffxScript := mockFFXPrelude + `
if [[ "$*" == *"target flash"* ]]; then
  exit 1
fi
`
		dev := newStrictTestDevice(t, ffxScript, targets.DeviceConfig{
			SerialNumber:     "SER123",
			MaxFlashAttempts: 2,
			Network:          targets.NetworkProperties{Nodename: "fuchsia-node-1"},
		}, make(botanist.Experiments))
		defer dev.Stop()

		cmd := &RunCommand{
			productBundles:    pbFile,
			productBundleName: "test-bundle-name",
		}
		ctx, cancel := context.WithCancel(t.Context())
		defer cancel()
		err := runTestStages(ctx, cancel, cmd, nil, []targets.FuchsiaTarget{dev}, dev, nil, "tests.json", make(botanist.Experiments))
		if err == nil || !strings.Contains(err.Error(), constants.FailedToStartTargetMsg) {
			t.Fatalf("runTestStages error = %v, want %q", err, constants.FailedToStartTargetMsg)
		}
		got := readDMCCalls(t, callsFile)
		want := []string{
			"usb-diag -nodename fuchsia-node-1 -timeout 5",
			"reset-devices fuchsia-node-1",
			"health-check fuchsia-node-1",
		}
		if !slices.Equal(got, want) {
			t.Errorf("dmc calls = %q, want %q", got, want)
		}
	})
}

func TestDeriveTargetsFromFilePropagatesProductBundles(t *testing.T) {
	writeGCEConfig := func(t *testing.T, dir string) string {
		t.Helper()
		cfgPath := filepath.Join(dir, "gce.botanist.json")
		cfg := `[{"type":"gce","mediator_url":"mediator.example.com","cloud_project":"fuchsia-infra","swarming_server":"chromium-swarm.appspot.com","machine_shape":"n4-standard-4","static_loader_image":"static-x64"}]`
		if err := os.WriteFile(cfgPath, []byte(cfg), 0o600); err != nil {
			t.Fatal(err)
		}
		return cfgPath
	}

	t.Run("missing_product_bundles_rejected_in_initTarget", func(t *testing.T) {
		dir := t.TempDir()
		cfgPath := writeGCEConfig(t, dir)
		cmd := &RunCommand{
			configFile:        cfgPath,
			productBundleName: "bringup.x64",
		}
		_, _, err := cmd.deriveTargetsFromFile(t.Context(), targets.Options{})
		if err == nil || !strings.Contains(err.Error(), "-product-bundles is required") {
			t.Fatalf("deriveTargetsFromFile() err = %v, want -product-bundles is required", err)
		}
	})

	t.Run("missing_product_bundle_name_rejected_in_initTarget", func(t *testing.T) {
		dir := t.TempDir()
		cfgPath := writeGCEConfig(t, dir)
		cmd := &RunCommand{
			configFile:     cfgPath,
			productBundles: filepath.Join(dir, "product_bundles.json"),
		}
		_, _, err := cmd.deriveTargetsFromFile(t.Context(), targets.Options{})
		if err == nil || !strings.Contains(err.Error(), "-product-bundle-name is required") {
			t.Fatalf("deriveTargetsFromFile() err = %v, want -product-bundle-name is required", err)
		}
	})

	t.Run("propagates_product_bundles_and_name_before_NewGCE_initTarget", func(t *testing.T) {
		dir := t.TempDir()
		cfgPath := writeGCEConfig(t, dir)
		pbDir := filepath.Join(dir, "pb")
		if err := os.MkdirAll(pbDir, 0o755); err != nil {
			t.Fatal(err)
		}
		// Write a product_bundle.json intentionally lacking a system_a ZBI so
		// NewGCE -> initTarget proves it read both ProductBundles and
		// ProductBundleName passed from RunCommand before hitting network/gcem_client.
		if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), []byte(`{"version":"2","product_name":"bringup.x64","system_a":[]}`), 0o600); err != nil {
			t.Fatal(err)
		}
		pbManifest := filepath.Join(dir, "product_bundles.json")
		if err := os.WriteFile(pbManifest, []byte(`[{"name":"bringup.x64","path":"pb"}]`), 0o600); err != nil {
			t.Fatal(err)
		}

		cmd := &RunCommand{
			configFile:        cfgPath,
			productBundles:    pbManifest,
			productBundleName: "bringup.x64",
		}
		_, _, err := cmd.deriveTargetsFromFile(t.Context(), targets.Options{})
		if err == nil {
			t.Fatal("deriveTargetsFromFile() succeeded, want missing system_a ZBI error")
		}
		if !strings.Contains(err.Error(), pbDir) || !strings.Contains(err.Error(), "does not contain a system_a ZBI image") {
			t.Fatalf("deriveTargetsFromFile() err = %q, want resolved pbDir %q missing system_a ZBI error", err.Error(), pbDir)
		}
	})

	t.Run("setupEnvironment_propagates_product_bundles_and_name", func(t *testing.T) {
		t.Setenv("SWARMING_BOT_FILE", "")
		cmd, _ := newTestSerialRunCommand(t, t.TempDir())
		origFromJSON := cmd.fromJSON
		var gotOpts targets.Options
		cmd.productBundles = "/tmp/product_bundles.json"
		cmd.productBundleName = "bringup.x64"
		cmd.fromJSON = func(targetCtx context.Context, raw json.RawMessage, opts targets.Options) (targets.Base, error) {
			gotOpts = opts
			return origFromJSON(targetCtx, raw, opts)
		}
		ctx, cancel := context.WithCancel(context.Background())
		targetCtx, cancelTargets := context.WithCancel(ctx)
		stageCtx, stageCancel := context.WithCancel(ctx)
		t.Cleanup(func() {
			stageCancel()
			cancelTargets()
			cancel()
		})
		rs := &runSession{
			session:       botanist.NewSession(),
			cancel:        cancel,
			targetCtx:     targetCtx,
			cancelTargets: cancelTargets,
		}
		if err := cmd.setupEnvironment(stageCtx, rs); err != nil {
			t.Fatalf("setupEnvironment() failed: %v", err)
		}
		stageCancel()
		rs.session.Teardown()
		if gotOpts.ProductBundles != cmd.productBundles || gotOpts.ProductBundleName != cmd.productBundleName {
			t.Fatalf("setupEnvironment passed opts = %+v, want ProductBundles=%q ProductBundleName=%q", gotOpts, cmd.productBundles, cmd.productBundleName)
		}
	})

	t.Run("valid_product_bundle_reaches_swarming_task_id_check", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "")
		dir := t.TempDir()
		cfgPath := writeGCEConfig(t, dir)
		pbDir := filepath.Join(dir, "pb")
		if err := os.MkdirAll(pbDir, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(pbDir, "fuchsia.zbi"), []byte("zbi-data"), 0o600); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), []byte(`{"version":"2","product_name":"bringup.x64","system_a":[{"type":"zbi","name":"zircon-a","path":"fuchsia.zbi"}]}`), 0o600); err != nil {
			t.Fatal(err)
		}
		pbManifest := filepath.Join(dir, "product_bundles.json")
		if err := os.WriteFile(pbManifest, []byte(`[{"name":"bringup.x64","path":"pb"}]`), 0o600); err != nil {
			t.Fatal(err)
		}

		cmd := &RunCommand{
			configFile:        cfgPath,
			productBundles:    pbManifest,
			productBundleName: "bringup.x64",
		}
		_, _, err := cmd.deriveTargetsFromFile(t.Context(), targets.Options{})
		if err == nil || !strings.Contains(err.Error(), "task did not specify SWARMING_TASK_ID") {
			t.Fatalf("deriveTargetsFromFile() err = %v, want task did not specify SWARMING_TASK_ID after product bundle resolution", err)
		}
	})
}
