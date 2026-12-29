// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package targets

import (
	"bytes"
	"context"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/ffxutil"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	testrunnerconstants "go.fuchsia.dev/fuchsia/tools/testing/testrunner/constants"
)

func TestLoadConfigs(t *testing.T) {
	tests := []struct {
		name        string
		jsonStr     string
		expectedLen int
		expectErr   bool
	}{
		// Valid configs.
		{"ValidConfig", `[{"nodename":"upper-drank-wick-creek"},{"nodename":"siren-swoop-wick-hasty"}]`, 2, false},
		// Invalid configs.
		{"InvalidConfig", `{{"nodename":"upper-drank-wick-creek"},{"nodename":"siren-swoop-wick-hasty"}}`, 0, true},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			configs, err := LoadDeviceConfigs(mkTempFile(t, test.jsonStr))
			if test.expectErr && err == nil {
				t.Error("expected errors; no errors found")
			}
			if !test.expectErr && err != nil {
				t.Errorf("expected no errors; found error %s", err)
			}
			if len(configs) != test.expectedLen {
				t.Errorf("expected %d nodes; found %d", test.expectedLen, len(configs))
			}
		})
	}
}

// mkTempFile returns a new temporary file with the specified content that will
// be cleaned up automatically.
func mkTempFile(t *testing.T, content string) string {
	name := filepath.Join(t.TempDir(), "foo")
	if err := os.WriteFile(name, []byte(content), 0o600); err != nil {
		t.Fatal(err)
	}
	return name
}

func TestCheckDMCHealthCheckOutput(t *testing.T) {
	for _, tc := range []struct {
		name    string
		output  string
		wantErr bool
	}{
		{
			name:    "healthy single device",
			output:  `[{"nodename":"fuchsia-node-1","state":"healthy","status_message":"","dms_state":"AVAILABLE"}]`,
			wantErr: false,
		},
		{
			name:    "empty stdout rejected",
			output:  "  \n\t ",
			wantErr: true,
		},
		{
			name:    "empty JSON array rejected",
			output:  `[]`,
			wantErr: true,
		},
		{
			name:    "malformed JSON rejected",
			output:  `not-json`,
			wantErr: true,
		},
		{
			name:    "unhealthy state rejected",
			output:  `[{"nodename":"fuchsia-node-1","state":"unhealthy","status_message":"failed to place device in fastboot","dms_state":"REPAIRING"}]`,
			wantErr: true,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			err := checkDMCHealthCheckOutput([]byte(tc.output))
			if tc.wantErr && err == nil {
				t.Fatalf("checkDMCHealthCheckOutput(%q) = nil, want error", tc.output)
			}
			if !tc.wantErr && err != nil {
				t.Fatalf("checkDMCHealthCheckOutput(%q) = %v, want nil", tc.output, err)
			}
		})
	}
}

func TestPlaceInFastbootNonZeroExitIncludesStdout(t *testing.T) {
	origBackoff := fastbootRetryBackoff
	fastbootRetryBackoff = time.Millisecond
	t.Cleanup(func() { fastbootRetryBackoff = origBackoff })

	fakeDMC := filepath.Join(t.TempDir(), "dmc")
	script := "#!/bin/sh\nif [ \"$1\" = \"health-check\" ]; then\n  printf 'diagnostic failure detail'\n  exit 1\nfi\nexit 0\n"
	if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DMC_PATH", fakeDMC)

	dev := &Device{
		config: DeviceConfig{
			Network: NetworkProperties{Nodename: "fuchsia-node-1"},
		},
	}
	err := dev.placeInFastboot(context.Background())
	if err == nil {
		t.Fatal("placeInFastboot() = nil, want error")
	}
	if !strings.Contains(err.Error(), "dmc health-check failed:") || !strings.Contains(err.Error(), "diagnostic failure detail") {
		t.Fatalf("placeInFastboot() error = %q, want stdout included in error message", err.Error())
	}
}

func TestPlaceInFastbootNonZeroExitIncludesStderr(t *testing.T) {
	origBackoff := fastbootRetryBackoff
	fastbootRetryBackoff = time.Millisecond
	t.Cleanup(func() { fastbootRetryBackoff = origBackoff })

	fakeDMC := filepath.Join(t.TempDir(), "dmc")
	script := "#!/bin/sh\nif [ \"$1\" = \"health-check\" ]; then\n  printf 'stderr diagnostic failure' >&2\n  exit 1\nfi\nexit 0\n"
	if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("DMC_PATH", fakeDMC)

	dev := &Device{
		config: DeviceConfig{
			Network: NetworkProperties{Nodename: "fuchsia-node-1"},
		},
	}
	err := dev.placeInFastboot(context.Background())
	if err == nil {
		t.Fatal("placeInFastboot() = nil, want error")
	}
	if !strings.Contains(err.Error(), "dmc health-check failed:") || !strings.Contains(err.Error(), "stderr diagnostic failure") {
		t.Fatalf("placeInFastboot() error = %q, want stderr included in error message", err.Error())
	}
}

func TestDeviceStartClosesSerialWatcherSocket(t *testing.T) {
	testCases := []struct {
		name              string
		connectionTimeout time.Duration
		sendBootSignature bool
		cancelAfterAccept bool
		wantErrContains   string
		wantErrIs         error
	}{
		{
			name:              "boot signature received",
			connectionTimeout: 10 * time.Second,
			sendBootSignature: true,
		},
		{
			name:              "boot timeout",
			connectionTimeout: 100 * time.Millisecond,
			wantErrContains:   "timed out after",
		},
		{
			name:              "parent context cancellation",
			connectionTimeout: 10 * time.Second,
			cancelAfterAccept: true,
			wantErrIs:         context.Canceled,
		},
	}

	for _, tc := range testCases {
		t.Run(tc.name, func(t *testing.T) {
			sockPath := filepath.Join(t.TempDir(), "serial.sock")
			listener, err := net.Listen("unix", sockPath)
			if err != nil {
				t.Fatal(err)
			}

			var (
				mu   sync.Mutex
				conn net.Conn
			)
			accepted := make(chan struct{})
			clientClosed := make(chan struct{})
			var wg sync.WaitGroup
			wg.Add(1)
			go func() {
				defer wg.Done()
				c, acceptErr := listener.Accept()
				if acceptErr != nil {
					if !errors.Is(acceptErr, net.ErrClosed) {
						t.Errorf("Accept() failed: %v", acceptErr)
					}
					return
				}
				mu.Lock()
				conn = c
				mu.Unlock()
				defer c.Close()
				close(accepted)
				var buf [1]byte
				_, _ = c.Read(buf[:])
				close(clientClosed)
			}()

			base, err := newGenericFuchsia(context.Background(), "fuchsia-node-test", sockPath, nil, nil)
			if err != nil {
				t.Fatal(err)
			}
			dev := &Device{
				genericFuchsiaTarget: base,
				config: DeviceConfig{
					Network: NetworkProperties{Nodename: "fuchsia-node-test"},
				},
			}
			dev.SetConnectionTimeout(tc.connectionTimeout)
			defer dev.Stop()

			ctx, cancel := context.WithCancel(context.Background())
			defer func() {
				_ = listener.Close()
				mu.Lock()
				if conn != nil {
					_ = conn.Close()
				}
				mu.Unlock()
				wg.Wait()
			}()
			defer cancel()

			startDone := make(chan error, 1)
			go func() {
				startDone <- dev.Start(ctx, nil, "", false)
			}()

			select {
			case <-accepted:
			case <-time.After(2 * time.Second):
				t.Fatal("timed out waiting for serial watcher to connect")
			}

			if tc.sendBootSignature {
				mu.Lock()
				c := conn
				mu.Unlock()
				if _, writeErr := c.Write([]byte(bootedLogSignature + "\n")); writeErr != nil {
					t.Fatalf("Write() failed: %v", writeErr)
				}
			}
			if tc.cancelAfterAccept {
				cancel()
			}

			select {
			case err = <-startDone:
			case <-time.After(2 * time.Second):
				t.Fatal("timed out waiting for Start() to return")
			}
			wantErr := tc.wantErrContains != "" || tc.wantErrIs != nil
			if wantErr {
				if err == nil {
					t.Fatal("Start() = nil, want error")
				}
				if tc.wantErrContains != "" && !strings.Contains(err.Error(), tc.wantErrContains) {
					t.Errorf("Error() = %q, want substring %q", err.Error(), tc.wantErrContains)
				}
				if tc.wantErrIs != nil && !errors.Is(err, tc.wantErrIs) {
					t.Errorf("Start() error = %v, want %v", err, tc.wantErrIs)
				}
			} else if err != nil {
				t.Fatalf("Start() = %v, want nil", err)
			}
			select {
			case <-clientClosed:
			case <-time.After(2 * time.Second):
				t.Errorf("expected serial watcher socket to be closed promptly")
			}
		})
	}
}

func TestDeviceResolveFastbootTransport(t *testing.T) {
	ipv6Addr := &net.IPAddr{IP: net.ParseIP("fe80::1"), Zone: "eth0"}
	for _, tc := range []struct {
		name         string
		serialNumber string
		tcpFastboot  bool
		ipv6         *net.IPAddr
		wantTarget   string
		wantTCPFlash bool
		wantErr      bool
	}{
		{
			name:         "usb_fastboot_uses_id_prefix",
			serialNumber: "SER12345",
			ipv6:         ipv6Addr,
			wantTarget:   "id:SER12345",
		},
		{
			name:         "tcp_fastboot_without_serial_number_uses_ipv6",
			tcpFastboot:  true,
			ipv6:         ipv6Addr,
			wantTarget:   "fe80::1%eth0",
			wantTCPFlash: true,
		},
		{
			name:         "tcp_fastboot_takes_precedence_over_serial_number",
			serialNumber: "SER12345",
			tcpFastboot:  true,
			ipv6:         ipv6Addr,
			wantTarget:   "fe80::1%eth0",
			wantTCPFlash: true,
		},
		{
			name:         "tcp_fastboot_without_ipv6_rejected",
			serialNumber: "SER12345",
			tcpFastboot:  true,
			wantErr:      true,
		},
		{
			name:        "tcp_fastboot_with_empty_ip_rejected",
			tcpFastboot: true,
			ipv6:        &net.IPAddr{},
			wantErr:     true,
		},
		{
			name:    "usb_fastboot_without_serial_number_rejected",
			ipv6:    ipv6Addr,
			wantErr: true,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			dev := &Device{
				genericFuchsiaTarget: &genericFuchsiaTarget{
					addrResolved: true,
					ipv6:         tc.ipv6,
				},
				config: DeviceConfig{
					SerialNumber: tc.serialNumber,
					TCPFastboot:  tc.tcpFastboot,
					Network:      NetworkProperties{Nodename: "fuchsia-node-1"},
				},
			}
			gotTarget, gotTCP, err := dev.resolveFastbootTransport()
			if (err != nil) != tc.wantErr {
				t.Fatalf("resolveFastbootTransport() error = %v, wantErr %v", err, tc.wantErr)
			}
			if !tc.wantErr && (gotTarget != tc.wantTarget || gotTCP != tc.wantTCPFlash) {
				t.Errorf("resolveFastbootTransport() = (%q, %v), want (%q, %v)", gotTarget, gotTCP, tc.wantTarget, tc.wantTCPFlash)
			}
		})
	}
}

func TestDeviceAccessorsPreferConfig(t *testing.T) {
	dev := &Device{genericFuchsiaTarget: &genericFuchsiaTarget{}}
	dev.SetNodename("fuchsia-discovered")
	dev.SetSerialNumber("SER-DISCOVERED")
	if got := dev.Nodename(); got != "fuchsia-discovered" {
		t.Errorf("Nodename() = %q, want %q", got, "fuchsia-discovered")
	}
	if got := dev.SerialNumber(); got != "SER-DISCOVERED" {
		t.Errorf("SerialNumber() = %q, want %q", got, "SER-DISCOVERED")
	}

	configured := &Device{
		genericFuchsiaTarget: &genericFuchsiaTarget{},
		config: DeviceConfig{
			SerialNumber: "SER-CONFIGURED",
			Network:      NetworkProperties{Nodename: "fuchsia-configured"},
		},
	}
	configured.SetNodename("fuchsia-discovered")
	configured.SetSerialNumber("SER-DISCOVERED")
	if got := configured.Nodename(); got != "fuchsia-configured" {
		t.Errorf("Nodename() = %q, want %q", got, "fuchsia-configured")
	}
	if got := configured.SerialNumber(); got != "SER-CONFIGURED" {
		t.Errorf("SerialNumber() = %q, want %q", got, "SER-CONFIGURED")
	}
}

func TestRunDMCUsbDiag(t *testing.T) {
	newLogCtx := func() (context.Context, *bytes.Buffer) {
		var logBuf bytes.Buffer
		logCtx := logger.WithLogger(
			context.Background(),
			logger.NewLogger(logger.InfoLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""),
		)
		return logCtx, &logBuf
	}

	execTests := []struct {
		name              string
		scriptBody        string
		env               map[string]string
		preCancelCtx      bool
		wantCall          string
		wantLogSubstrings []string
	}{
		{
			name: "logs_stdout_stderr_and_inherits_env",
			env: map[string]string{
				"DMS_HOST": "dms.example",
				"DMS_PORT": "12345",
			},
			scriptBody: "printf 'usb diag stdout line\\n'\nprintf 'usb diag stderr line\\n' >&2\n",
			wantCall:   "usb-diag -nodename fuchsia-node-1 -timeout 5|dms.example|12345",
			wantLogSubstrings: []string{
				"dmc usb-diag stdout:\nusb diag stdout line",
				"dmc usb-diag stderr:\nusb diag stderr line",
			},
		},
		{
			name:       "non_zero_exit_logs_warning_and_returns",
			scriptBody: "printf 'usb diag err detail\\n' >&2\nexit 1\n",
			wantCall:   "usb-diag -nodename fuchsia-node-1 -timeout 5||",
			wantLogSubstrings: []string{
				"dmc usb-diag stderr:\nusb diag err detail",
				"dmc usb-diag failed:",
			},
		},
		{
			name:         "pre_canceled_context_still_runs",
			preCancelCtx: true,
			scriptBody:   "printf 'post-cancel diag\\n'\n",
			wantCall:     "usb-diag -nodename fuchsia-node-1 -timeout 5||",
			wantLogSubstrings: []string{
				"post-cancel diag",
			},
		},
	}
	for _, tc := range execTests {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			callsFile := filepath.Join(tmpDir, "calls.log")
			fakeDMC := filepath.Join(tmpDir, "dmc")
			script := fmt.Sprintf("#!/bin/sh\nprintf '%%s|%%s|%%s\\n' \"$*\" \"$DMS_HOST\" \"$DMS_PORT\" >> %q\n%s\n", callsFile, tc.scriptBody)
			if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
				t.Fatal(err)
			}
			t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)
			t.Setenv("DMS_HOST", tc.env["DMS_HOST"])
			t.Setenv("DMS_PORT", tc.env["DMS_PORT"])

			ctx, logBuf := newLogCtx()
			if tc.preCancelCtx {
				var cancel context.CancelFunc
				ctx, cancel = context.WithCancel(ctx)
				cancel()
			}
			RunDMCUsbDiag(ctx, "fuchsia-node-1")

			callsBytes, err := os.ReadFile(callsFile)
			if err != nil {
				t.Fatalf("failed to read %s: %v", callsFile, err)
			}
			if got := strings.TrimSpace(string(callsBytes)); got != tc.wantCall {
				t.Errorf("dmc call = %q, want %q", got, tc.wantCall)
			}
			for _, want := range tc.wantLogSubstrings {
				if !strings.Contains(logBuf.String(), want) {
					t.Errorf("expected %q in logs, got:\n%s", want, logBuf.String())
				}
			}
		})
	}

	noopTests := []struct {
		name     string
		setDMC   bool
		nodename string
	}{
		{name: "noop_dmc_path_unset", setDMC: false, nodename: "fuchsia-node-1"},
		{name: "noop_empty_nodename", setDMC: true, nodename: ""},
		{name: "noop_emulator_nodename", setDMC: true, nodename: DefaultEmulatorNodename},
	}
	for _, tc := range noopTests {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			callsFile := filepath.Join(tmpDir, "calls.log")
			fakeDMC := filepath.Join(tmpDir, "dmc")
			script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$*\" >> %q\n", callsFile)
			if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
				t.Fatal(err)
			}
			if tc.setDMC {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)
			} else {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, "")
			}

			RunDMCUsbDiag(context.Background(), tc.nodename)

			if _, err := os.Stat(callsFile); !errors.Is(err, os.ErrNotExist) {
				t.Errorf("expected no dmc invocation, got stat err = %v", err)
			}
		})
	}

	t.Run("timeout_is_non_blocking", func(t *testing.T) {
		origTimeout := dmcUsbDiagTimeout
		dmcUsbDiagTimeout = 100 * time.Millisecond
		t.Cleanup(func() { dmcUsbDiagTimeout = origTimeout })

		fakeDMC := filepath.Join(t.TempDir(), "dmc")
		if err := os.WriteFile(fakeDMC, []byte("#!/bin/sh\nexec sleep 30\n"), 0o700); err != nil {
			t.Fatal(err)
		}
		t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)

		logCtx, logBuf := newLogCtx()
		start := time.Now()
		RunDMCUsbDiag(logCtx, "fuchsia-node-1")
		if elapsed := time.Since(start); elapsed > 2*time.Second {
			t.Errorf("RunDMCUsbDiag() took %v, expected <= 2s", elapsed)
		}
		if !strings.Contains(logBuf.String(), "dmc usb-diag failed:") {
			t.Errorf("expected timeout warning in logs, got:\n%s", logBuf.String())
		}
	})

	t.Run("in_flight_cancel_does_not_interrupt", func(t *testing.T) {
		tmpDir := t.TempDir()
		startedFile := filepath.Join(tmpDir, "started")
		releaseFile := filepath.Join(tmpDir, "release")
		fakeDMC := filepath.Join(tmpDir, "dmc")
		script := fmt.Sprintf(`#!/bin/sh
touch %q
while [ ! -f %q ]; do
  sleep 0.01
done
printf 'in-flight diag completed\n'
`, startedFile, releaseFile)
		if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
			t.Fatal(err)
		}
		t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)

		logCtx, logBuf := newLogCtx()
		cancelableCtx, cancel := context.WithCancel(logCtx)
		defer cancel()

		done := make(chan struct{})
		go func() {
			defer close(done)
			RunDMCUsbDiag(cancelableCtx, "fuchsia-node-1")
		}()

		deadline := time.Now().Add(5 * time.Second)
		for {
			if _, err := os.Stat(startedFile); err == nil {
				break
			}
			if time.Now().After(deadline) {
				t.Fatal("timed out waiting for fake dmc to start")
			}
			time.Sleep(10 * time.Millisecond)
		}

		// Cancel parent context while subprocess is blocked, then release it
		// after a brief pause to confirm SIGTERM/SIGKILL was not sent.
		cancel()
		time.Sleep(20 * time.Millisecond)
		if err := os.WriteFile(releaseFile, []byte("go"), 0o600); err != nil {
			t.Fatal(err)
		}

		select {
		case <-done:
		case <-time.After(5 * time.Second):
			t.Fatal("timed out waiting for RunDMCUsbDiag to return")
		}
		if !strings.Contains(logBuf.String(), "in-flight diag completed") {
			t.Errorf("expected stdout in logs, got:\n%s", logBuf.String())
		}
		if strings.Contains(logBuf.String(), "dmc usb-diag failed:") {
			t.Errorf("unexpected failure warning in logs:\n%s", logBuf.String())
		}
	})
}

func TestPlaceInFastbootUSBDiag(t *testing.T) {
	recoveryTests := []struct {
		name              string
		usbDiagScript     string
		timeoutOverride   time.Duration
		maxElapsed        time.Duration
		wantLogSubstrings []string
	}{
		{
			name:          "usb_diag_succeeds_and_logs_output",
			usbDiagScript: "printf 'usb diag out\\n'\nprintf 'usb diag err\\n' >&2\nexit 0",
			wantLogSubstrings: []string{
				"usb diag out",
				"usb diag err",
			},
		},
		{
			name:          "usb_diag_failure_non_blocking",
			usbDiagScript: "exit 1",
		},
		{
			name:            "usb_diag_timeout_non_blocking",
			usbDiagScript:   "exec sleep 30",
			timeoutOverride: 100 * time.Millisecond,
			maxElapsed:      2 * time.Second,
		},
	}
	for _, tc := range recoveryTests {
		t.Run(tc.name, func(t *testing.T) {
			origBackoff := fastbootRetryBackoff
			fastbootRetryBackoff = time.Millisecond
			t.Cleanup(func() { fastbootRetryBackoff = origBackoff })

			if tc.timeoutOverride > 0 {
				origTimeout := dmcUsbDiagTimeout
				dmcUsbDiagTimeout = tc.timeoutOverride
				t.Cleanup(func() { dmcUsbDiagTimeout = origTimeout })
			}

			tmpDir := t.TempDir()
			callsFile := filepath.Join(tmpDir, "calls.log")
			fakeDMC := filepath.Join(tmpDir, "dmc")
			script := fmt.Sprintf(`#!/bin/sh
printf '%%s\n' "$*" >> %q
if [ "$1" = "usb-diag" ]; then
%s
fi
if [ "$1" = "health-check" ]; then
  printf '[{"nodename":"fuchsia-node-1","state":"healthy","status_message":"","dms_state":"AVAILABLE"}]\n'
  exit 0
fi
exit 0
`, callsFile, tc.usbDiagScript)
			if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
				t.Fatal(err)
			}
			t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)

			var logBuf bytes.Buffer
			logCtx := logger.WithLogger(
				context.Background(),
				logger.NewLogger(logger.InfoLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""),
			)
			dev := &Device{
				config: DeviceConfig{
					Network: NetworkProperties{Nodename: "fuchsia-node-1"},
				},
			}
			start := time.Now()
			if err := dev.placeInFastboot(logCtx); err != nil {
				t.Fatalf("placeInFastboot() = %v, want nil", err)
			}
			if tc.maxElapsed > 0 {
				if elapsed := time.Since(start); elapsed > tc.maxElapsed {
					t.Errorf("placeInFastboot() took %v, expected <= %v", elapsed, tc.maxElapsed)
				}
			}

			callsBytes, err := os.ReadFile(callsFile)
			if err != nil {
				t.Fatalf("failed to read %s: %v", callsFile, err)
			}
			lines := strings.Split(strings.TrimSpace(string(callsBytes)), "\n")
			wantLines := []string{
				"usb-diag -nodename fuchsia-node-1 -timeout 5",
				"reset-devices fuchsia-node-1",
				"health-check fuchsia-node-1",
			}
			if !slices.Equal(lines, wantLines) {
				t.Errorf("dmc calls = %q, want %q", lines, wantLines)
			}
			for _, want := range tc.wantLogSubstrings {
				if !strings.Contains(logBuf.String(), want) {
					t.Errorf("expected %q in logs, got:\n%s", want, logBuf.String())
				}
			}
			if !dev.ConsumeFastbootUSBDiag() {
				t.Error("ConsumeFastbootUSBDiag() = false, want true")
			}
			if dev.ConsumeFastbootUSBDiag() {
				t.Error("second ConsumeFastbootUSBDiag() = true, want false")
			}
		})
	}

	skipTests := []struct {
		name      string
		setDMC    bool
		cancelCtx bool
		wantErrIs error
	}{
		{name: "skips_when_dmc_path_unset", setDMC: false},
		{name: "skips_when_context_canceled", setDMC: true, cancelCtx: true, wantErrIs: context.Canceled},
	}
	for _, tc := range skipTests {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			callsFile := filepath.Join(tmpDir, "calls.log")
			fakeDMC := filepath.Join(tmpDir, "dmc")
			script := fmt.Sprintf("#!/bin/sh\nprintf '%%s\\n' \"$*\" >> %q\n", callsFile)
			if err := os.WriteFile(fakeDMC, []byte(script), 0o700); err != nil {
				t.Fatal(err)
			}
			if tc.setDMC {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)
			} else {
				t.Setenv(testrunnerconstants.DMCPathEnvKey, "")
			}

			ctx, cancel := context.WithCancel(context.Background())
			if tc.cancelCtx {
				cancel()
			} else {
				defer cancel()
			}

			dev := &Device{
				config: DeviceConfig{
					Network: NetworkProperties{Nodename: "fuchsia-node-1"},
				},
			}
			err := dev.placeInFastboot(ctx)
			if err == nil {
				t.Fatal("placeInFastboot() = nil, want error")
			}
			if tc.wantErrIs != nil && !errors.Is(err, tc.wantErrIs) {
				t.Errorf("placeInFastboot() error = %v, want %v", err, tc.wantErrIs)
			}
			if _, statErr := os.Stat(callsFile); !errors.Is(statErr, os.ErrNotExist) {
				t.Errorf("expected no dmc invocation, got stat err = %v", statErr)
			}
			if dev.ConsumeFastbootUSBDiag() {
				t.Error("ConsumeFastbootUSBDiag() = true, want false")
			}
		})
	}
}

func TestDeviceStartFlashRetryResetsFastbootUSBDiag(t *testing.T) {
	origBackoff := fastbootRetryBackoff
	fastbootRetryBackoff = time.Millisecond
	t.Cleanup(func() { fastbootRetryBackoff = origBackoff })

	tmpDir := t.TempDir()
	callsFile := filepath.Join(tmpDir, "dmc_calls.log")
	fakeDMC := filepath.Join(tmpDir, "dmc")
	dmcScript := fmt.Sprintf(`#!/bin/sh
printf '%%s\n' "$*" >> %q
if [ "$1" = "health-check" ]; then
  printf '[{"nodename":"fuchsia-node-1","state":"healthy","status_message":"","dms_state":"AVAILABLE"}]\n'
fi
exit 0
`, callsFile)
	if err := os.WriteFile(fakeDMC, []byte(dmcScript), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv(testrunnerconstants.DMCPathEnvKey, fakeDMC)

	attemptMarker := filepath.Join(tmpDir, "flash_attempted")
	ffxPath := filepath.Join(tmpDir, "ffx")
	ffxScript := fmt.Sprintf(`#!/bin/sh
case "$*" in
  *"target flash"*)
    if [ ! -f %q ]; then
      touch %q
      exit 1
    fi
    exit 0
    ;;
esac
exit 0
`, attemptMarker, attemptMarker)
	if err := os.WriteFile(ffxPath, []byte(ffxScript), 0o755); err != nil {
		t.Fatal(err)
	}
	sshPriv := filepath.Join(tmpDir, "ssh_priv")
	sshPub := filepath.Join(tmpDir, "ssh_pub")
	if err := os.WriteFile(sshPriv, []byte("PRIVATE KEY"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sshPub, []byte("PUBLIC KEY"), 0o600); err != nil {
		t.Fatal(err)
	}
	ffxInstance, err := ffxutil.NewFFXInstance(
		context.Background(), ffxPath, tmpDir, nil, "",
		&ffxutil.SSHInfo{SshPriv: sshPriv, SshPub: sshPub},
		filepath.Join(tmpDir, "out"), ffxutil.UseFFXStrict,
	)
	if err != nil {
		t.Fatal(err)
	}
	ffxInstance.SetStdoutStderr(io.Discard, io.Discard)

	sockPath := filepath.Join(tmpDir, "serial.sock")
	listener, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		c, acceptErr := listener.Accept()
		if acceptErr != nil {
			return
		}
		defer c.Close()
		var buf [1]byte
		_, _ = c.Read(buf[:])
	}()
	t.Cleanup(func() {
		_ = listener.Close()
		wg.Wait()
	})

	base, err := newGenericFuchsia(context.Background(), "fuchsia-node-1", sockPath, nil, nil)
	if err != nil {
		t.Fatal(err)
	}
	base.ffx = &FFXInstance{FFXInstance: ffxInstance}
	dev := &Device{
		genericFuchsiaTarget: base,
		config: DeviceConfig{
			SerialNumber:     "SER123",
			MaxFlashAttempts: 2,
			Network:          NetworkProperties{Nodename: "fuchsia-node-1"},
		},
	}
	dev.SetConnectionTimeout(50 * time.Millisecond)
	defer dev.Stop()

	err = StartTargets(context.Background(), StartOptions{}, []FuchsiaTarget{dev})
	if err == nil || !strings.Contains(err.Error(), "timed out after") {
		t.Fatalf("StartTargets() error = %v, want boot timeout error", err)
	}
	if dev.ConsumeFastbootUSBDiag() {
		t.Error("ConsumeFastbootUSBDiag() = true after post-flash failure, want false")
	}
	callsBytes, err := os.ReadFile(callsFile)
	if err != nil {
		t.Fatalf("failed to read %s: %v", callsFile, err)
	}
	got := strings.Split(strings.TrimSpace(string(callsBytes)), "\n")
	want := []string{
		"usb-diag -nodename fuchsia-node-1 -timeout 5",
		"reset-devices fuchsia-node-1",
		"health-check fuchsia-node-1",
		"usb-diag -nodename fuchsia-node-1 -timeout 5",
	}
	if !slices.Equal(got, want) {
		t.Errorf("dmc calls = %q, want %q", got, want)
	}
}
