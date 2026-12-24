// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package targets

import (
	"bufio"
	"bytes"
	"context"
	"crypto/sha256"
	"crypto/x509"
	"encoding/hex"
	"encoding/json"
	"encoding/pem"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"sync"
	"sync/atomic"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/build"
	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
	"go.fuchsia.dev/fuchsia/tools/lib/productbundle"
	"go.fuchsia.dev/fuchsia/tools/lib/retry"
	"go.fuchsia.dev/fuchsia/tools/lib/serial"
	serialconstants "go.fuchsia.dev/fuchsia/tools/lib/serial/constants"
	"golang.org/x/crypto/ssh"
)

func TestGeneratePrivateKey(t *testing.T) {
	path, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: got %s, want <nil> error", err)
	}
	defer os.Remove(path)

	// Load the pkey and ensure that it's in the right format.
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("ReadFile(%s) failed: got %s, want <nil> error", path, err)
	}
	block, _ := pem.Decode(b)
	pkey, err := x509.ParsePKCS1PrivateKey(block.Bytes)
	if err != nil {
		t.Fatalf("x509.ParsePKCS1PrivateKey(bytes) failed: got %s, want <nil> error", err)
	}
	if err := pkey.Validate(); err != nil {
		t.Errorf("pkey.Validate() failed: got %s, want <nil> error", err)
	}
}

func TestGeneratePublicKey(t *testing.T) {
	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: got %s, want <nil> error", err)
	}
	defer os.Remove(pkeyPath)
	path, err := generatePublicKey(pkeyPath)
	if err != nil {
		t.Fatalf("generatePublicKey(%s) failed: got %s, want <nil> error", pkeyPath, err)
	}
	defer os.Remove(path)

	// Load the public key and ensure that it's in the right format.
	b, err := os.ReadFile(path)
	if err != nil {
		t.Fatalf("ReadFile(%s) failed: got %s, want <nil> error", path, err)
	}
	key, _, _, _, err := ssh.ParseAuthorizedKey(b)
	if err != nil {
		t.Fatalf("ssh.ParseAuthorizedKey(pubkeyBytes) failed: got %s, want <nil> error", err)
	}
	if key.Type() != "ssh-rsa" {
		t.Errorf("key %s has wrong type: got %s, want ssh-rsa", key, key.Type())
	}
}

func TestGetSerialEndpoint(t *testing.T) {
	tests := []struct {
		zone string
		want string
	}{
		{
			zone: "us-east1-b",
			want: "us-east1-ssh-serialport.googleapis.com:9600",
		},
		{
			zone: "us-east4-a",
			want: "us-east4-ssh-serialport.googleapis.com:9600",
		},
		{
			zone: "us-west1-a",
			want: "us-west1-ssh-serialport.googleapis.com:9600",
		},
		{
			zone: "us-central1-a",
			want: "us-central1-ssh-serialport.googleapis.com:9600",
		},
	}
	for _, tc := range tests {
		if got := getSerialEndpoint(tc.zone); got != tc.want {
			t.Errorf("getSerialEndpoint(%q) = %q, want %q", tc.zone, got, tc.want)
		}
	}
}

// fakePipeSerial wraps an in-memory bidirectional pipe to simulate a GCE serial console.
type fakePipeSerial struct {
	r  io.ReadCloser
	w  io.WriteCloser
	in io.Closer
}

func (f *fakePipeSerial) Read(p []byte) (int, error) {
	return f.r.Read(p)
}

func (f *fakePipeSerial) Write(p []byte) (int, error) {
	return f.w.Write(p)
}

func (f *fakePipeSerial) Close() error {
	_ = f.w.Close()
	_ = f.in.Close()
	return f.r.Close()
}

var provisionCmdRe = regexp.MustCompile(`echo "([^"]+)" > /data/ssh/authorized_keys.*echo "(SSH_KEY_PROVISIONED) \$line"`)

func TestGCEProvisionSSHKeyAndSerialLog(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: %s", err)
	}
	defer os.Remove(pkeyPath)
	pubkeyPath, err := generatePublicKey(pkeyPath)
	if err != nil {
		t.Fatalf("generatePublicKey() failed: %s", err)
	}
	defer os.Remove(pubkeyPath)

	// Target -> host pipe (serial output from VM) and host -> target pipe (serial input to VM).
	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	var corruptFirstAttempt atomic.Bool
	corruptFirstAttempt.Store(true)
	var provisionAttempts atomic.Int32

	// Simulate early boot serial logs (replay-from=0) and shell responses.
	go func() {
		defer targetOutW.Close()
		_, _ = io.WriteString(targetOutW, "[00000.000] early boot log from replay-from=0\n$ ")
		dumbTerm := false
		scanner := bufio.NewScanner(hostInR)
		for scanner.Scan() {
			line := scanner.Text()
			if strings.TrimSpace(line) == "" {
				_, _ = io.WriteString(targetOutW, "$ ")
				continue
			}
			if !dumbTerm {
				// Echo the typed command line just like UART echo mode.
				_, _ = fmt.Fprintf(targetOutW, "%s\n", line)
			}
			if strings.Contains(line, "export TERM=dumb") && strings.Contains(line, "echo TERM_IS_$TERM") {
				dumbTerm = true
				_, _ = io.WriteString(targetOutW, "TERM_IS_dumb\n$ ")
				continue
			}
			if strings.Contains(line, `echo "DATA_MOUNTED $d"`) {
				_, _ = io.WriteString(targetOutW, "DATA_MOUNTED /data\n$ ")
				continue
			}
			if m := provisionCmdRe.FindStringSubmatch(line); m != nil {
				provisionAttempts.Add(1)
				writtenKey := m[1]
				marker := m[2]
				if corruptFirstAttempt.CompareAndSwap(true, false) {
					// Simulate a dropped character on the first attempt.
					writtenKey = writtenKey[:len(writtenKey)-3]
				}
				_, _ = fmt.Fprintf(targetOutW, "%s %s\n$ ", marker, writtenKey)
			}
		}
	}()

	const instName = "fuchsia-gce-test-node"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH:    true,
		SSHKey:        pkeyPath,
		AuthorizedKey: pubkeyPath,
	}
	base, err := newGenericFuchsia(ctx, instName, "", []string{opts.SSHKey}, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    5 * time.Second,
		serialReadTimeout:    200 * time.Millisecond,
		serialRetryDelay:     50 * time.Millisecond,
	}

	if got := g.Nodename(); got != instName {
		t.Errorf("g.Nodename() = %q, want %q", got, instName)
	}

	if err := g.StartSerialServer(); err != nil {
		t.Fatalf("g.StartSerialServer() failed: %s", err)
	}

	serialLogPath := filepath.Join(t.TempDir(), "serial_log.txt")
	captureDone := make(chan error, 1)
	go func() {
		captureDone <- g.CaptureSerialLog(serialLogPath)
	}()

	// Verify early boot serial logs are captured before Start() runs.
	earlyLogDeadline := time.Now().Add(5 * time.Second)
	for {
		if b, err := os.ReadFile(serialLogPath); err == nil && strings.Contains(string(b), "early boot log from replay-from=0") {
			break
		}
		if time.Now().After(earlyLogDeadline) {
			t.Fatal("timed out waiting for CaptureSerialLog to record early boot log before Start()")
		}
		time.Sleep(10 * time.Millisecond)
	}

	if err := g.Start(ctx, nil, "", false); err != nil {
		t.Fatalf("g.Start() failed: %s", err)
	}
	if got := provisionAttempts.Load(); got != 2 {
		t.Errorf("provisionAttempts = %d, want 2", got)
	}

	if err := g.Stop(); err != nil {
		t.Fatalf("g.Stop() failed: %s", err)
	}
	if err := <-captureDone; err != nil {
		t.Fatalf("g.CaptureSerialLog() failed: %s", err)
	}

	logBytes, err := os.ReadFile(serialLogPath)
	if err != nil {
		t.Fatalf("ReadFile(%s) failed: %s", serialLogPath, err)
	}
	logStr := string(logBytes)
	if !strings.Contains(logStr, "early boot log from replay-from=0") {
		t.Errorf("serial_log.txt missing early boot log; got:\n%s", logStr)
	}
	if !strings.Contains(logStr, "TERM_IS_dumb") {
		t.Errorf("serial_log.txt missing TERM_IS_dumb confirmation; got:\n%s", logStr)
	}
	if !strings.Contains(logStr, "DATA_MOUNTED /data") {
		t.Errorf("serial_log.txt missing DATA_MOUNTED /data confirmation; got:\n%s", logStr)
	}
	if !strings.Contains(logStr, "SSH_KEY_PROVISIONED ") {
		t.Errorf("serial_log.txt missing provisioning marker SSH_KEY_PROVISIONED; got:\n%s", logStr)
	}
}

func TestGCEProvisionSSHKeyAcceptsDelayedAttemptOutput(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: %s", err)
	}
	defer os.Remove(pkeyPath)
	pubkeyPath, err := generatePublicKey(pkeyPath)
	if err != nil {
		t.Fatalf("generatePublicKey() failed: %s", err)
	}
	defer os.Remove(pubkeyPath)

	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	var provisionAttempts atomic.Int32
	var firstAttemptKey string
	var firstAttemptMarker string
	go func() {
		defer targetOutW.Close()
		_, _ = io.WriteString(targetOutW, "[00000.665] Console.shell: enabled\n$ ")
		scanner := bufio.NewScanner(hostInR)
		for scanner.Scan() {
			line := scanner.Text()
			if strings.TrimSpace(line) == "" {
				_, _ = io.WriteString(targetOutW, "$ ")
				continue
			}
			_, _ = fmt.Fprintf(targetOutW, "%s\n", line)
			if strings.Contains(line, "export TERM=dumb") && strings.Contains(line, "echo TERM_IS_$TERM") {
				_, _ = io.WriteString(targetOutW, "TERM_IS_dumb\n$ ")
				continue
			}
			if strings.Contains(line, `echo "DATA_MOUNTED $d"`) {
				_, _ = io.WriteString(targetOutW, "DATA_MOUNTED /data\n$ ")
				continue
			}
			if m := provisionCmdRe.FindStringSubmatch(line); m != nil {
				attempt := provisionAttempts.Add(1)
				if attempt == 1 {
					// Record Attempt 1's key and marker, but withhold the output
					// until Attempt 2 arrives so Attempt 1 deterministically
					// hits serialReadTimeout without relying on wall-clock sleeps.
					firstAttemptKey = m[1]
					firstAttemptMarker = m[2]
					continue
				}
				if attempt == 2 {
					_, _ = fmt.Fprintf(targetOutW, "%s %s\n$ ", firstAttemptMarker, firstAttemptKey)
				}
			}
		}
	}()

	const instName = "fuchsia-gce-delayed-serial"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH:    true,
		SSHKey:        pkeyPath,
		AuthorizedKey: pubkeyPath,
	}
	base, err := newGenericFuchsia(ctx, instName, "", []string{opts.SSHKey}, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    5 * time.Second,
		serialReadTimeout:    100 * time.Millisecond,
		serialRetryDelay:     20 * time.Millisecond,
	}
	defer func() {
		_ = g.Stop()
	}()

	if err := g.Start(ctx, nil, "", false); err != nil {
		t.Fatalf("g.Start() failed when Attempt 1 output arrived after readTimeout: %s", err)
	}
	if got := provisionAttempts.Load(); got != 2 {
		t.Errorf("provisionAttempts = %d, want 2", got)
	}
}

func TestGCEProvisionSSHKeyFailsClearlyWhenTermNotSet(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: %s", err)
	}
	defer os.Remove(pkeyPath)
	pubkeyPath, err := generatePublicKey(pkeyPath)
	if err != nil {
		t.Fatalf("generatePublicKey() failed: %s", err)
	}
	defer os.Remove(pubkeyPath)

	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	// Echo commands verbatim (as in UART echo mode) without ever executing
	// export TERM=dumb or printing TERM_IS_dumb, verifying that echoed
	// "TERM=dumb" does not falsely satisfy the readiness check.
	var dataWaitSeen atomic.Bool
	go func() {
		defer targetOutW.Close()
		_, _ = io.WriteString(targetOutW, "$ ")
		scanner := bufio.NewScanner(hostInR)
		for scanner.Scan() {
			line := scanner.Text()
			if strings.TrimSpace(line) == "" {
				_, _ = io.WriteString(targetOutW, "$ ")
				continue
			}
			_, _ = fmt.Fprintf(targetOutW, "%s\n$ ", line)
			if strings.Contains(line, "DATA_MOUNTED") {
				dataWaitSeen.Store(true)
			}
		}
	}()

	const instName = "fuchsia-gce-term-fail"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH:    true,
		SSHKey:        pkeyPath,
		AuthorizedKey: pubkeyPath,
	}
	base, err := newGenericFuchsia(ctx, instName, "", []string{opts.SSHKey}, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    5 * time.Second,
		serialReadTimeout:    80 * time.Millisecond,
		serialRetryDelay:     10 * time.Millisecond,
	}
	defer func() {
		_ = g.Stop()
	}()

	err = g.Start(ctx, nil, "", false)
	if err == nil {
		t.Fatal("g.Start() succeeded, want error when TERM=dumb is only echoed and never executed")
	}
	if !strings.Contains(err.Error(), "failed to set TERM=dumb over serial") {
		t.Errorf("g.Start() error = %q, want substring %q", err.Error(), "failed to set TERM=dumb over serial")
	}
	if dataWaitSeen.Load() {
		t.Errorf("sent /data wait command even though TERM=dumb readiness check failed")
	}
}

func TestGCEProvisionSSHKeyFailsClearlyWhenDataNotMounted(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: %s", err)
	}
	defer os.Remove(pkeyPath)
	pubkeyPath, err := generatePublicKey(pkeyPath)
	if err != nil {
		t.Fatalf("generatePublicKey() failed: %s", err)
	}
	defer os.Remove(pubkeyPath)

	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	// Confirm TERM=dumb, but simulate /data never mounting (echoing the
	// command without printing DATA_MOUNTED /data).
	var provisionSeen atomic.Bool
	go func() {
		defer targetOutW.Close()
		_, _ = io.WriteString(targetOutW, "$ ")
		scanner := bufio.NewScanner(hostInR)
		for scanner.Scan() {
			line := scanner.Text()
			if strings.TrimSpace(line) == "" {
				_, _ = io.WriteString(targetOutW, "$ ")
				continue
			}
			_, _ = fmt.Fprintf(targetOutW, "%s\n", line)
			if strings.Contains(line, "export TERM=dumb") && strings.Contains(line, "echo TERM_IS_$TERM") {
				_, _ = io.WriteString(targetOutW, "TERM_IS_dumb\n$ ")
				continue
			}
			if provisionCmdRe.MatchString(line) {
				provisionSeen.Store(true)
			}
		}
	}()

	const instName = "fuchsia-gce-data-fail"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH:    true,
		SSHKey:        pkeyPath,
		AuthorizedKey: pubkeyPath,
	}
	base, err := newGenericFuchsia(ctx, instName, "", []string{opts.SSHKey}, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    5 * time.Second,
		serialReadTimeout:    80 * time.Millisecond,
		serialRetryDelay:     10 * time.Millisecond,
	}
	defer func() {
		_ = g.Stop()
	}()

	err = g.Start(ctx, nil, "", false)
	if err == nil {
		t.Fatal("g.Start() succeeded, want error when /data never mounts")
	}
	if !strings.Contains(err.Error(), "failed waiting for /data to be mounted over serial") {
		t.Errorf("g.Start() error = %q, want substring %q", err.Error(), "failed waiting for /data to be mounted over serial")
	}
	if provisionSeen.Load() {
		t.Errorf("sent SSH key provisioning command even though /data was not mounted")
	}
}

func TestGCEStartBringupWaitsForSerialReady(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	// Simulate Gigaboot loading zircon_a for longer than serialReadTimeout
	// before the serial shell cursor ("$ ") appears. Keep targetOutW open
	// until hostInR closes on g.Stop() so serial.Server does not exit early.
	go func() {
		defer targetOutW.Close()
		_, _ = io.WriteString(targetOutW, "zircon_boot: ABR: loading kernel from zircon_a...\n")
		time.Sleep(250 * time.Millisecond)
		_, _ = io.WriteString(targetOutW, "[00001.234] Console.shell: enabled\n$ ")
		_, _ = io.Copy(io.Discard, hostInR)
	}()

	const instName = "fuchsia-gce-bringup-node"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH: false,
	}
	base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    5 * time.Second,
		serialReadTimeout:    150 * time.Millisecond,
		serialRetryDelay:     30 * time.Millisecond,
	}
	defer func() {
		_ = g.Stop()
	}()

	if err := g.Start(ctx, nil, "", false); err != nil {
		t.Fatalf("g.Start() failed for bringup target: %s", err)
	}

	// Verify that a subsequent serial socket connection (as opened by
	// testrunner's NewFuchsiaSerialTester) immediately sees "$ " from the
	// serial server's AuxiliaryOutput buffer without waiting again.
	testerSocket, err := serial.NewSocketWithIOTimeout(ctx, g.SerialSocketPath(), 200*time.Millisecond, true)
	if err != nil {
		t.Fatalf("serial.NewSocketWithIOTimeout() after Start() failed: %s", err)
	}
	_ = testerSocket.Close()
}

func TestGCEStartBringupBoundsBootTimeout(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	targetOutR, targetOutW := io.Pipe()
	hostInR, hostInW := io.Pipe()
	fakeSerial := &fakePipeSerial{
		r:  targetOutR,
		w:  hostInW,
		in: targetOutW,
	}

	go func() {
		_, _ = io.Copy(io.Discard, hostInR)
	}()

	// Trickle boot logs faster than serialReadTimeout without ever printing "$ ",
	// verifying that serialBootTimeout still bounds the overall wait instead of
	// stalling on NewSocketWithIOTimeout's internal 45s timeout.
	go func() {
		defer targetOutW.Close()
		ticker := time.NewTicker(15 * time.Millisecond)
		defer ticker.Stop()
		for {
			select {
			case <-ctx.Done():
				return
			case <-ticker.C:
				if _, err := io.WriteString(targetOutW, "still booting without cursor...\n"); err != nil {
					return
				}
			}
		}
	}()

	const instName = "fuchsia-gce-bringup-stalled"
	cfg := GCEConfig{
		CloudProject: "fuchsia-infra",
	}
	opts := Options{
		ExpectsSSH: false,
	}
	base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g := &GCE{
		genericFuchsiaTarget: base,
		config:               cfg,
		currentUser:          "swarming",
		instanceName:         instName,
		zone:                 "us-east1-b",
		loggerCtx:            ctx,
		opts:                 opts,
		serial:               fakeSerial,
		serialBootTimeout:    250 * time.Millisecond,
		serialReadTimeout:    200 * time.Millisecond,
		serialRetryDelay:     30 * time.Millisecond,
	}
	defer func() {
		_ = g.Stop()
	}()

	start := time.Now()
	err = g.Start(ctx, nil, "", false)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("g.Start() succeeded, want timeout error when serial cursor never appears")
	}
	if !strings.Contains(err.Error(), serialconstants.FailedToFindCursorMsg) {
		t.Errorf("g.Start() error = %q, want substring %q", err.Error(), serialconstants.FailedToFindCursorMsg)
	}
	if elapsed > 5*time.Second {
		t.Errorf("g.Start() took %s, want bounded by serialBootTimeout (<< 45s)", elapsed)
	}
}

func TestGCEInitTargetRetriesCreateInstanceOnSerialTimeout(t *testing.T) {
	ctx := context.Background()
	var createCalls int
	var connectCalls int

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:            ctx,
		serialConnectTimeout: 30 * time.Millisecond,
		serialConnectBackoff: retry.NewConstantBackoff(10 * time.Millisecond),
	}
	g.createInstanceFn = func() error {
		createCalls++
		if createCalls == 1 {
			g.instanceName = "fuchsia-gce-dead-c"
			g.zone = "us-central1-c"
			return nil
		}
		g.instanceName = "fuchsia-gce-live-a"
		g.zone = "us-central1-a"
		return nil
	}
	g.connectToSerialFn = func() error {
		connectCalls++
		if g.zone == "us-central1-c" {
			return fmt.Errorf("ssh: handshake failed: ssh: unable to authenticate")
		}
		return nil
	}
	g.resolveIPv4Fn = func() error {
		g.ipv4 = net.IPv4(10, 128, 0, 2)
		return nil
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed: %s", err)
	}
	if createCalls != 2 {
		t.Errorf("createCalls = %d, want 2", createCalls)
	}
	if connectCalls < 2 {
		t.Errorf("connectCalls = %d, want >= 2", connectCalls)
	}
	if g.instanceName != "fuchsia-gce-live-a" || g.zone != "us-central1-a" {
		t.Errorf("g.(instanceName, zone) = (%q, %q), want (\"fuchsia-gce-live-a\", \"us-central1-a\")", g.instanceName, g.zone)
	}
	if got := g.Nodename(); got != "fuchsia-4201-0a80-0002" {
		t.Errorf("g.Nodename() = %q, want %q", got, "fuchsia-4201-0a80-0002")
	}
}

func TestGCEInitTargetExhaustsMaxCreateInstanceAttemptsOnSerialTimeout(t *testing.T) {
	ctx := context.Background()
	var createCalls int
	var connectCalls int
	errSerial := errors.New("ssh: handshake failed: ssh: unable to authenticate")

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:            ctx,
		serialConnectTimeout: 25 * time.Millisecond,
		serialConnectBackoff: retry.NewConstantBackoff(10 * time.Millisecond),
	}
	g.createInstanceFn = func() error {
		createCalls++
		g.instanceName = fmt.Sprintf("fuchsia-gce-dead-%d", createCalls)
		g.zone = "us-central1-c"
		return nil
	}
	g.connectToSerialFn = func() error {
		connectCalls++
		return errSerial
	}

	err := g.initTarget(ctx)
	if err == nil {
		t.Fatal("g.initTarget() succeeded, want error after exhausting max attempts")
	}
	if !errors.Is(err, errSerial) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, errSerial)
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if got := strings.Count(err.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("g.initTarget() error = %q, got %d occurrences of %q, want 1", err.Error(), got, context.DeadlineExceeded.Error())
	}
	wantSubstr := fmt.Sprintf("after %d attempts", maxCreateInstanceAttempts)
	if !strings.Contains(err.Error(), wantSubstr) {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), wantSubstr)
	}
	if createCalls != maxCreateInstanceAttempts {
		t.Errorf("createCalls = %d, want %d", createCalls, maxCreateInstanceAttempts)
	}
	if connectCalls < maxCreateInstanceAttempts {
		t.Errorf("connectCalls = %d, want >= %d", connectCalls, maxCreateInstanceAttempts)
	}
}

func TestGCEInitTargetBoundsCreateInstanceTimeoutWithoutOuterLoop(t *testing.T) {
	ctx := context.Background()
	var createCalls int
	var connectCalls int
	errMediator := errors.New("gcem_client: mediator RPC failed")

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:             ctx,
		createInstanceTimeout: 25 * time.Millisecond,
		serialConnectBackoff:  retry.NewConstantBackoff(10 * time.Millisecond),
		createInstanceFn: func() error {
			createCalls++
			return errMediator
		},
		connectToSerialFn: func() error {
			connectCalls++
			return nil
		},
	}

	err := g.initTarget(ctx)
	if err == nil {
		t.Fatal("g.initTarget() succeeded, want error when createInstance always fails")
	}
	if !errors.Is(err, errMediator) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, errMediator)
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if got := strings.Count(err.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("g.initTarget() error = %q, got %d occurrences of %q, want 1", err.Error(), got, context.DeadlineExceeded.Error())
	}
	if !strings.Contains(err.Error(), "failed to create GCE instance") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "failed to create GCE instance")
	}
	if createCalls < 2 {
		t.Errorf("createCalls = %d, want >= 2 retries within createInstanceTimeout", createCalls)
	}
	if connectCalls != 0 {
		t.Errorf("connectCalls = %d, want 0", connectCalls)
	}
}

func TestGCEInitTargetRetriesCreateInstanceWhileImagePendingAndSucceeds(t *testing.T) {
	ctx := context.Background()
	var createCalls int
	var connectCalls int

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:             ctx,
		createInstanceTimeout: 100 * time.Millisecond,
		serialConnectBackoff:  retry.NewConstantBackoff(5 * time.Millisecond),
	}
	// Simulate createInstance failing more than maxCreateInstanceAttempts (3)
	// times while the GCE image is still PENDING, then succeeding within a
	// single createInstanceTimeout window.
	g.createInstanceFn = func() error {
		createCalls++
		if createCalls <= maxCreateInstanceAttempts+1 {
			return errors.New("source image fuchsia-123 is not ready yet (status: PENDING)")
		}
		g.instanceName = "fuchsia-gce-live-a"
		g.zone = "us-central1-a"
		return nil
	}
	g.connectToSerialFn = func() error {
		connectCalls++
		return nil
	}
	g.resolveIPv4Fn = func() error {
		g.ipv4 = net.IPv4(10, 128, 5, 155)
		return nil
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed: %s", err)
	}
	if createCalls != maxCreateInstanceAttempts+2 {
		t.Errorf("createCalls = %d, want %d", createCalls, maxCreateInstanceAttempts+2)
	}
	if connectCalls != 1 {
		t.Errorf("connectCalls = %d, want 1", connectCalls)
	}
}

func TestGCEInitTargetStopsOnContextCanceledDuringSerialConnect(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var createCalls int
	var connectCalls int

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:            ctx,
		serialConnectTimeout: 1 * time.Second,
		serialConnectBackoff: retry.NewConstantBackoff(10 * time.Millisecond),
	}
	g.createInstanceFn = func() error {
		createCalls++
		g.instanceName = "fuchsia-gce-canceled"
		g.zone = "us-central1-a"
		return nil
	}
	g.connectToSerialFn = func() error {
		connectCalls++
		cancel()
		return context.Canceled
	}

	err := g.initTarget(ctx)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("g.initTarget() error = %v, want %v", err, context.Canceled)
	}
	if !strings.Contains(err.Error(), "failed to connect to GCE instance") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "failed to connect to GCE instance")
	}
	if createCalls != 1 {
		t.Errorf("createCalls = %d, want 1 (should not recreate after ctx cancel)", createCalls)
	}
	if connectCalls != 1 {
		t.Errorf("connectCalls = %d, want 1", connectCalls)
	}
}

func TestNewGCESerialHandshakeTimeout(t *testing.T) {
	pkeyPath, err := generatePrivateKey()
	if err != nil {
		t.Fatalf("generatePrivateKey() failed: %s", err)
	}
	defer os.Remove(pkeyPath)

	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatalf("net.Listen() failed: %s", err)
	}
	defer ln.Close()

	accepted := make(chan net.Conn, 1)
	go func() {
		conn, err := ln.Accept()
		if err == nil {
			accepted <- conn
		}
	}()
	defer func() {
		select {
		case c := <-accepted:
			_ = c.Close()
		default:
		}
	}()

	_, err = newGCESerialWithTimeout(pkeyPath, "test-user", ln.Addr().String(), 50*time.Millisecond)
	if err == nil {
		t.Fatal("newGCESerialWithTimeout() succeeded against stalled SSH server, want timeout error")
	}
}

func TestGCENodename(t *testing.T) {
	tests := []struct {
		name         string
		instanceName string
		ipv4         net.IP
		want         string
	}{
		{
			name:         "derives fuchsia nodename from GCE IPv4 MAC (arm64 shard example)",
			instanceName: "fuchsia-gce-7bdb5b497c24d410-yth",
			ipv4:         net.IPv4(10, 128, 5, 155),
			want:         "fuchsia-4201-0a80-059b",
		},
		{
			name:         "derives fuchsia nodename from GCE IPv4 MAC (x64 shard example)",
			instanceName: "fuchsia-gce-7bc97a19a29f4610-377",
			ipv4:         net.ParseIP("10.128.18.117"),
			want:         "fuchsia-4201-0a80-1275",
		},
		{
			name:         "falls back to GCE instance name when IPv4 is unresolved",
			instanceName: "fuchsia-gce-fallback-instance",
			ipv4:         nil,
			want:         "fuchsia-gce-fallback-instance",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			ctx, cancel := context.WithCancel(context.Background())
			defer cancel()

			base, err := newGenericFuchsia(ctx, tc.instanceName, "", nil, nil)
			if err != nil {
				t.Fatalf("newGenericFuchsia() failed: %s", err)
			}
			g := &GCE{
				genericFuchsiaTarget: base,
				instanceName:         tc.instanceName,
				ipv4:                 tc.ipv4,
				loggerCtx:            ctx,
			}
			defer func() {
				_ = g.Stop()
			}()

			if got := g.Nodename(); got != tc.want {
				t.Errorf("g.Nodename() = %q, want %q", got, tc.want)
			}
		})
	}
}

func TestGCEInitTargetRetriesResolveIPv4AndSetsConsistentNodename(t *testing.T) {
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	var resolveCalls int
	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:            ctx,
		resolveIPTimeout:     100 * time.Millisecond,
		serialConnectBackoff: retry.NewConstantBackoff(5 * time.Millisecond),
		connectToSerialFn: func() error {
			return nil
		},
	}
	g.createInstanceFn = func() error {
		g.instanceName = "fuchsia-gce-7bdb5b497c24d410-yth"
		g.zone = "us-central1-a"
		return nil
	}
	g.resolveIPv4Fn = func() error {
		resolveCalls++
		if resolveCalls < 3 {
			return errors.New("lookup fuchsia-gce-7bdb5b497c24d410-yth.us-central1-a.c.fuchsia-infra.internal: no such host")
		}
		g.ipv4 = net.IPv4(10, 128, 5, 155)
		return nil
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed: %s", err)
	}
	if resolveCalls != 3 {
		t.Errorf("resolveCalls = %d, want 3", resolveCalls)
	}
	base, err := newGenericFuchsia(ctx, g.Nodename(), "", nil, nil)
	if err != nil {
		t.Fatalf("newGenericFuchsia() failed: %s", err)
	}
	g.genericFuchsiaTarget = base
	defer func() {
		_ = g.Stop()
	}()

	const wantNodename = "fuchsia-4201-0a80-059b"
	if got := g.Nodename(); got != wantNodename {
		t.Errorf("g.Nodename() = %q, want %q", got, wantNodename)
	}
	if g.genericFuchsiaTarget.nodename != wantNodename {
		t.Errorf("g.genericFuchsiaTarget.nodename = %q, want %q", g.genericFuchsiaTarget.nodename, wantNodename)
	}
}

func TestGCEInitTargetBoundsResolveIPv4Timeout(t *testing.T) {
	ctx := context.Background()
	var resolveCalls int
	errDNS := errors.New("no such host")

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:            ctx,
		resolveIPTimeout:     25 * time.Millisecond,
		serialConnectBackoff: retry.NewConstantBackoff(10 * time.Millisecond),
		connectToSerialFn: func() error {
			return nil
		},
		resolveIPv4Fn: func() error {
			resolveCalls++
			return errDNS
		},
	}
	g.createInstanceFn = func() error {
		g.instanceName = "fuchsia-gce-existing"
		g.zone = "us-central1-a"
		return nil
	}

	err := g.initTarget(ctx)
	if err == nil {
		t.Fatal("g.initTarget() succeeded, want error when resolveIPv4 always fails")
	}
	if !errors.Is(err, errDNS) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, errDNS)
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if got := strings.Count(err.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("g.initTarget() error = %q, got %d occurrences of %q, want 1", err.Error(), got, context.DeadlineExceeded.Error())
	}
	if !strings.Contains(err.Error(), "failed to resolve IPv4") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "failed to resolve IPv4")
	}
	if resolveCalls < 2 {
		t.Errorf("resolveCalls = %d, want >= 2 retries within resolveIPTimeout", resolveCalls)
	}
}

func TestDefaultExponentialBackoff(t *testing.T) {
	b := defaultExponentialBackoff()
	// First interval is 15s plus retry.ExponentialBackoff's jitter of [0, min(10s, 15s/2)].
	first := b.Next()
	if first < 15*time.Second || first > 22500*time.Millisecond {
		t.Errorf("defaultExponentialBackoff().Next() call 1 = %s, want in [15s, 22.5s]", first)
	}
	// Subsequent intervals double to >= 30s and must be capped at 30s.
	for i := 2; i <= 5; i++ {
		if got := b.Next(); got != 30*time.Second {
			t.Errorf("defaultExponentialBackoff().Next() call %d = %s, want 30s", i, got)
		}
	}
}

type recordingBackoff struct {
	label      string
	delay      time.Duration
	order      *[]string
	onNext     func()
	nextCalls  int
	resetCalls int
}

func (b *recordingBackoff) Reset() {
	b.resetCalls++
}

func (b *recordingBackoff) Next() time.Duration {
	b.nextCalls++
	if b.order != nil {
		*b.order = append(*b.order, b.label)
	}
	if b.onNext != nil {
		b.onNext()
	}
	return b.delay
}

func TestCreateInstanceBackoffTransitions(t *testing.T) {
	t.Run("routes and resets independent backoffs", func(t *testing.T) {
		var order []string
		defaultBO := &recordingBackoff{
			label: "default",
			delay: 11 * time.Millisecond,
			order: &order,
		}
		imageNotReadyBO := &recordingBackoff{
			label: "image-not-ready",
			delay: 3 * time.Millisecond,
			order: &order,
		}
		b := (&GCE{
			serialConnectBackoff: defaultBO,
			imageNotReadyBackoff: imageNotReadyBO,
		}).newCreateInstanceBackoff()

		b.useImageNotReady = true
		b.Reset()
		if b.useImageNotReady {
			t.Errorf("b.useImageNotReady = true after initial Reset(), want false")
		}
		if defaultBO.resetCalls != 1 || imageNotReadyBO.resetCalls != 1 {
			t.Errorf("initial resetCalls = (default=%d, imageNotReady=%d), want (1, 1)", defaultBO.resetCalls, imageNotReadyBO.resetCalls)
		}

		if got := b.Next(); got != defaultBO.delay {
			t.Errorf("Next() with useImageNotReady=false = %s, want %s", got, defaultBO.delay)
		}
		b.useImageNotReady = true
		if got := b.Next(); got != imageNotReadyBO.delay {
			t.Errorf("image-not-ready Next() call 1 = %s, want %s", got, imageNotReadyBO.delay)
		}
		if got := b.Next(); got != imageNotReadyBO.delay {
			t.Errorf("image-not-ready Next() call 2 = %s, want %s", got, imageNotReadyBO.delay)
		}
		b.useImageNotReady = false
		if got := b.Next(); got != defaultBO.delay {
			t.Errorf("default Next() after image-not-ready = %s, want %s", got, defaultBO.delay)
		}
		b.useImageNotReady = true
		if got := b.Next(); got != imageNotReadyBO.delay {
			t.Errorf("image-not-ready Next() after default = %s, want %s", got, imageNotReadyBO.delay)
		}

		// Reset clears useImageNotReady and resets both underlying backoffs.
		b.Reset()
		if b.useImageNotReady {
			t.Errorf("b.useImageNotReady = true after Reset(), want false")
		}
		if defaultBO.resetCalls != 2 || imageNotReadyBO.resetCalls != 2 {
			t.Errorf("resetCalls after Reset() = (default=%d, imageNotReady=%d), want (2, 2)", defaultBO.resetCalls, imageNotReadyBO.resetCalls)
		}
		if got := b.Next(); got != defaultBO.delay {
			t.Errorf("Next() after Reset() = %s, want %s", got, defaultBO.delay)
		}

		wantOrder := []string{"default", "image-not-ready", "image-not-ready", "default", "image-not-ready", "default"}
		if !slices.Equal(order, wantOrder) {
			t.Errorf("backoff order = %v, want %v", order, wantOrder)
		}
		if defaultBO.nextCalls != 3 || imageNotReadyBO.nextCalls != 3 {
			t.Errorf("nextCalls = (default=%d, imageNotReady=%d), want (3, 3)", defaultBO.nextCalls, imageNotReadyBO.nextCalls)
		}
	})

	t.Run("routes both paths through serialConnectBackoff override", func(t *testing.T) {
		override := &recordingBackoff{delay: 7 * time.Millisecond}
		overridden := (&GCE{serialConnectBackoff: override}).newCreateInstanceBackoff()

		overridden.useImageNotReady = true
		overridden.Reset()
		if overridden.useImageNotReady {
			t.Errorf("overridden.useImageNotReady = true after Reset(), want false")
		}
		if override.resetCalls != 1 {
			t.Errorf("override.resetCalls = %d, want 1", override.resetCalls)
		}

		overridden.useImageNotReady = true
		if got := overridden.Next(); got != override.delay {
			t.Errorf("overridden image-not-ready Next() = %s, want %s", got, override.delay)
		}
		overridden.useImageNotReady = false
		if got := overridden.Next(); got != override.delay {
			t.Errorf("overridden default Next() = %s, want %s", got, override.delay)
		}
		if override.nextCalls != 2 {
			t.Errorf("override.nextCalls = %d, want 2", override.nextCalls)
		}
	})

	t.Run("initializes non-nil defaults when unset", func(t *testing.T) {
		defaults := (&GCE{}).newCreateInstanceBackoff()
		if defaults.defaultBackoff == nil {
			t.Errorf("(&GCE{}).newCreateInstanceBackoff().defaultBackoff = nil, want non-nil")
		}
		if defaults.imageNotReady == nil {
			t.Errorf("(&GCE{}).newCreateInstanceBackoff().imageNotReady = nil, want non-nil")
		}
	})
}

func TestHelperGCEMClient(t *testing.T) {
	if os.Getenv("GO_WANT_GCEM_HELPER_PROCESS") != "1" {
		return
	}
	if captureDir := os.Getenv("GCEM_HELPER_CAPTURE_DIR"); captureDir != "" {
		var capturedArgs []string
		for i, arg := range os.Args {
			if arg == "--" {
				capturedArgs = os.Args[i+1:]
				break
			}
		}
		if b, err := json.Marshal(capturedArgs); err == nil {
			_ = os.WriteFile(filepath.Join(captureDir, "args.json"), b, 0o600)
		}
		for i, arg := range capturedArgs {
			if arg == "-boot-metadata" && i+1 < len(capturedArgs) {
				kv := capturedArgs[i+1]
				if path, ok := strings.CutPrefix(kv, "fuchsia-boot=@"); ok {
					_ = os.WriteFile(filepath.Join(captureDir, "fuchsia-boot.path"), []byte(path), 0o600)
					if info, err := os.Stat(path); err == nil {
						_ = os.WriteFile(filepath.Join(captureDir, "fuchsia-boot.mode"), []byte(fmt.Sprintf("%04o", info.Mode().Perm())), 0o600)
					}
					if data, err := os.ReadFile(path); err == nil {
						_ = os.WriteFile(filepath.Join(captureDir, "fuchsia-boot.json"), data, 0o600)
					}
				}
			}
		}
	}
	switch os.Getenv("GCEM_HELPER_MODE") {
	case "sleep":
		if s := os.Getenv("GCEM_HELPER_STDERR"); s != "" {
			fmt.Fprintln(os.Stderr, s)
		}
		time.Sleep(30 * time.Second)
		os.Exit(0)
	case "fail":
		fmt.Fprintln(os.Stderr, os.Getenv("GCEM_HELPER_STDERR"))
		os.Exit(1)
	case "succeed":
		fmt.Fprint(os.Stdout, os.Getenv("GCEM_HELPER_STDOUT"))
		os.Exit(0)
	default:
		os.Exit(2)
	}
}

func fakeGCEMCommand(mode, stdout, stderr string) func(ctx context.Context, name string, args ...string) *exec.Cmd {
	return fakeGCEMCommandWithCapture(mode, stdout, stderr, "")
}

func fakeGCEMCommandWithCapture(mode, stdout, stderr, captureDir string) func(ctx context.Context, name string, args ...string) *exec.Cmd {
	return func(ctx context.Context, name string, args ...string) *exec.Cmd {
		cmdArgs := []string{"-test.run=^TestHelperGCEMClient$", "--"}
		if captureDir != "" {
			cmdArgs = append(cmdArgs, append([]string{name}, args...)...)
		}
		cmd := exec.CommandContext(ctx, os.Args[0], cmdArgs...)
		cmd.Env = append(os.Environ(),
			"GO_WANT_GCEM_HELPER_PROCESS=1",
			"GCEM_HELPER_MODE="+mode,
			"GCEM_HELPER_STDOUT="+stdout,
			"GCEM_HELPER_STDERR="+stderr,
			"GCEM_HELPER_CAPTURE_DIR="+captureDir,
		)
		return cmd
	}
}

func TestGCEInitTargetEnforcesSharedOuterDeadline(t *testing.T) {
	ctx := context.Background()
	var createCalls int
	var connectCalls int
	errSerial := errors.New("ssh: handshake failed")

	g := &GCE{
		config: GCEConfig{
			CloudProject: "fuchsia-infra",
			MachineShape: "c4a-standard-4",
		},
		loggerCtx:             ctx,
		createInstanceTimeout: 5 * time.Second,
		serialConnectTimeout:  5 * time.Second,
		initTargetTimeout:     40 * time.Millisecond,
		serialConnectBackoff:  retry.NewConstantBackoff(5 * time.Millisecond),
	}
	g.createInstanceFn = func() error {
		createCalls++
		g.instanceName = fmt.Sprintf("fuchsia-gce-outer-%d", createCalls)
		g.zone = "us-central1-a"
		return nil
	}
	g.connectToSerialFn = func() error {
		connectCalls++
		// Wait past initTargetTimeout so the shared outer deadline expires
		// during attempt 1, preventing attempts 2..maxCreateInstanceAttempts.
		time.Sleep(60 * time.Millisecond)
		return errSerial
	}

	err := g.initTarget(ctx)
	if err == nil {
		t.Fatal("g.initTarget() succeeded, want outer deadline timeout error")
	}
	if !errors.Is(err, errSerial) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, errSerial)
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if got := strings.Count(err.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("g.initTarget() error = %q, got %d occurrences of %q, want 1", err.Error(), got, context.DeadlineExceeded.Error())
	}
	if !strings.Contains(err.Error(), "failed to create and connect to GCE instance") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "failed to create and connect to GCE instance")
	}
	if !strings.Contains(err.Error(), "timed out initializing GCE instance") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "timed out initializing GCE instance")
	}
	if createCalls != 1 {
		t.Errorf("createCalls = %d, want 1 (outer deadline should stop before recreate)", createCalls)
	}
	if connectCalls != 1 {
		t.Errorf("connectCalls = %d, want 1", connectCalls)
	}
}

func TestIsPermanentCreateInstanceError(t *testing.T) {
	tests := []struct {
		name   string
		stderr string
		want   bool
	}{
		{
			name:   "InvalidArgument",
			stderr: "CreateInstance() call failed: rpc error: code = InvalidArgument desc = machine shape bad is unsupported",
			want:   true,
		},
		{
			name:   "ResourceExhausted",
			stderr: "CreateInstance() call failed: rpc error: code = ResourceExhausted desc = build b1 has exhausted allowed number of instances (48)",
			want:   true,
		},
		{
			name:   "PermissionDenied",
			stderr: "CreateInstance() call failed: rpc error: code = PermissionDenied desc = caller lacks permission",
			want:   true,
		},
		{
			name:   "Unauthenticated",
			stderr: "CreateInstance() call failed: rpc error: code = Unauthenticated desc = missing token",
			want:   true,
		},
		{
			name:   "terminal image FAILED",
			stderr: "CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is in terminal status FAILED",
			want:   true,
		},
		{
			name:   "terminal image DELETING",
			stderr: "CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is in terminal status DELETING",
			want:   true,
		},
		{
			name:   "unreadable pubkey",
			stderr: "failed to read pubkey file /missing: no such file or directory",
			want:   true,
		},
		{
			name:   "unparseable pubkey",
			stderr: "failed to parse public key: ssh: no key found",
			want:   true,
		},
		{
			name:   "empty machine shape",
			stderr: "-machine-shape cannot be empty",
			want:   true,
		},
		{
			name:   "transient Unavailable",
			stderr: "CreateInstance() call failed: rpc error: code = Unavailable desc = ZONE_RESOURCE_POOL_EXHAUSTED",
			want:   false,
		},
		{
			name:   "transient DeadlineExceeded",
			stderr: "CreateInstance() call failed: rpc error: code = DeadlineExceeded desc = context deadline exceeded",
			want:   false,
		},
		{
			name:   "transient image PENDING",
			stderr: "CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)",
			want:   false,
		},
		{
			name:   "transient image NOT_FOUND creating in Datastore",
			stderr: "CreateInstance() call failed: rpc error: code = NotFound desc = source image fuchsia-123 in project p: NOT_FOUND (Creating in Datastore)",
			want:   false,
		},
		{
			name:   "empty stderr",
			stderr: "",
			want:   false,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := isPermanentCreateInstanceError(tc.stderr); got != tc.want {
				t.Errorf("isPermanentCreateInstanceError(%q) = %v, want %v", tc.stderr, got, tc.want)
			}
		})
	}
}

func TestIsImageNotReadyCreateInstanceError(t *testing.T) {
	tests := []struct {
		name string
		err  error
		want bool
	}{
		{
			name: "image PENDING",
			err:  errors.New("CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)"),
			want: true,
		},
		{
			name: "image NOT_FOUND creating in Datastore",
			err:  errors.New("CreateInstance() call failed: rpc error: code = NotFound desc = source image fuchsia-123 in project p: NOT_FOUND (Creating in Datastore)"),
			want: true,
		},
		{
			name: "terminal image FAILED",
			err:  errors.New("CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is in terminal status FAILED"),
			want: false,
		},
		{
			name: "terminal image DELETING",
			err:  errors.New("CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is in terminal status DELETING"),
			want: false,
		},
		{
			name: "stockout Unavailable",
			err:  errors.New("CreateInstance() call failed: rpc error: code = Unavailable desc = ZONE_RESOURCE_POOL_EXHAUSTED"),
			want: false,
		},
		{
			name: "generic NotFound",
			err:  errors.New("CreateInstance() call failed: rpc error: code = NotFound desc = source image fuchsia-123 does not exist"),
			want: false,
		},
		{
			name: "DeadlineExceeded",
			err:  errors.New("CreateInstance() call failed: rpc error: code = DeadlineExceeded desc = context deadline exceeded"),
			want: false,
		},
		{
			name: "InvalidArgument",
			err:  errors.New("CreateInstance() call failed: rpc error: code = InvalidArgument desc = machine shape bad is unsupported"),
			want: false,
		},
		{
			name: "empty error",
			err:  errors.New(""),
			want: false,
		},
		{
			name: "nil error",
			err:  nil,
			want: false,
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			if got := isImageNotReadyCreateInstanceError(tc.err); got != tc.want {
				t.Errorf("isImageNotReadyCreateInstanceError(%v) = %v, want %v", tc.err, got, tc.want)
			}
		})
	}
}

func TestGCEInitTargetFailsFastOnPermanentCreateInstanceError(t *testing.T) {
	tests := []struct {
		name          string
		taskID        string
		stderr        string
		wantErrSubstr string
	}{
		{
			name:          "missing SWARMING_TASK_ID",
			taskID:        "",
			wantErrSubstr: "task did not specify SWARMING_TASK_ID",
		},
		{
			name:          "permanent gcem_client error",
			taskID:        "task-123",
			stderr:        "CreateInstance() call failed: rpc error: code = InvalidArgument desc = machine shape bad is unsupported",
			wantErrSubstr: "code = InvalidArgument",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("SWARMING_TASK_ID", tc.taskID)
			ctx := context.Background()
			var execCalls atomic.Int32

			g := &GCE{
				config: GCEConfig{
					MediatorURL:    "mediator.example.com",
					CloudProject:   "fuchsia-testing-vms",
					BuildID:        "build-123",
					SwarmingServer: "chromium-swarm.appspot.com",
					MachineShape:   "c4a-standard-4",
				},
				currentUser:           "swarming",
				loggerCtx:             ctx,
				createInstanceTimeout: 5 * time.Second,
				serialConnectBackoff:  retry.NewConstantBackoff(1 * time.Millisecond),
				execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
					execCalls.Add(1)
					return fakeGCEMCommand("fail", "", tc.stderr)(ctx, name, args...)
				},
			}

			err := g.initTarget(ctx)
			if err == nil {
				t.Fatal("g.initTarget() succeeded, want permanent error")
			}
			if !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), tc.wantErrSubstr)
			}
			if strings.Contains(err.Error(), "EOF") {
				t.Errorf("g.initTarget() error = %q, must surface stderr rather than EOF", err.Error())
			}
			wantCalls := int32(1)
			if tc.taskID == "" {
				wantCalls = 0
			}
			if got := execCalls.Load(); got != wantCalls {
				t.Errorf("execCalls = %d, want %d (must fail fast without retrying)", got, wantCalls)
			}
		})
	}
}

func TestGCECreateInstanceRetriesTransientStderrAndSucceeds(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx := context.Background()
	var execCalls atomic.Int32
	const pendingStderr = "CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)"

	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser:           "swarming",
		loggerCtx:             ctx,
		createInstanceTimeout: 5 * time.Second,
		serialConnectBackoff:  retry.NewConstantBackoff(5 * time.Millisecond),
		connectToSerialFn: func() error {
			return nil
		},
		resolveIPv4Fn: func() error {
			return nil
		},
	}
	g.execCommand = func(ctx context.Context, name string, args ...string) *exec.Cmd {
		if execCalls.Add(1) == 1 {
			return fakeGCEMCommand("fail", "", pendingStderr)(ctx, name, args...)
		}
		return fakeGCEMCommand("succeed", `{"instanceName":"fuchsia-gce-1","zone":"us-east4-a","machineShape":"c4a-standard-8"}`, "")(ctx, name, args...)
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed: %s", err)
	}
	if got := execCalls.Load(); got != 2 {
		t.Errorf("execCalls = %d, want 2", got)
	}
	if g.instanceName != "fuchsia-gce-1" || g.zone != "us-east4-a" {
		t.Errorf("g.(instanceName, zone) = (%q, %q), want (\"fuchsia-gce-1\", \"us-east4-a\")", g.instanceName, g.zone)
	}
	if g.createdMachineShape != "c4a-standard-8" {
		t.Errorf("g.createdMachineShape = %q, want %q", g.createdMachineShape, "c4a-standard-8")
	}
	if g.config.MachineShape != "c4a-standard-4" {
		t.Errorf("g.config.MachineShape = %q, want %q (must preserve requested shape)", g.config.MachineShape, "c4a-standard-4")
	}
}

func TestGCEInitTargetCreateInstanceBackoffSelection(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx := context.Background()

	var order []string
	defaultBO := &recordingBackoff{
		label: "default",
		delay: time.Millisecond,
		order: &order,
	}
	imageNotReadyBO := &recordingBackoff{
		label: "image-not-ready",
		delay: time.Millisecond,
		order: &order,
	}
	stderrs := []string{
		"CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)",
		"CreateInstance() call failed: rpc error: code = NotFound desc = source image fuchsia-123 in project p: NOT_FOUND (Creating in Datastore)",
		"CreateInstance() call failed: rpc error: code = Unavailable desc = ZONE_RESOURCE_POOL_EXHAUSTED",
		"CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)",
		"CreateInstance() call failed: rpc error: code = DeadlineExceeded desc = context deadline exceeded",
	}
	var execCalls atomic.Int32

	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser:           "swarming",
		loggerCtx:             ctx,
		createInstanceTimeout: 5 * time.Second,
		serialConnectBackoff:  defaultBO,
		imageNotReadyBackoff:  imageNotReadyBO,
		connectToSerialFn: func() error {
			return nil
		},
		resolveIPv4Fn: func() error {
			return nil
		},
		execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
			idx := int(execCalls.Add(1)) - 1
			if idx < len(stderrs) {
				return fakeGCEMCommand("fail", "", stderrs[idx])(ctx, name, args...)
			}
			return fakeGCEMCommand("succeed", `{"instanceName":"fuchsia-gce-1","zone":"us-central1-a"}`, "")(ctx, name, args...)
		},
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed: %s", err)
	}
	wantOrder := []string{"image-not-ready", "image-not-ready", "default", "image-not-ready", "default"}
	if !slices.Equal(order, wantOrder) {
		t.Errorf("backoff order = %v, want %v", order, wantOrder)
	}
	if got := int(execCalls.Load()); got != len(stderrs)+1 {
		t.Errorf("execCalls = %d, want %d", got, len(stderrs)+1)
	}
	if g.instanceName != "fuchsia-gce-1" || g.zone != "us-central1-a" {
		t.Errorf("g.(instanceName, zone) = (%q, %q), want (\"fuchsia-gce-1\", \"us-central1-a\")", g.instanceName, g.zone)
	}
}

func TestGCEInitTargetCreateInstancePermanentErrorStopsAfterImageNotReady(t *testing.T) {
	tests := []struct {
		name          string
		stderrs       []string
		wantOrder     []string
		wantErrSubstr string
	}{
		{
			name: "pending followed by terminal FAILED",
			stderrs: []string{
				"CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is not ready yet (status: PENDING)",
				"CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 in project p is in terminal status FAILED",
			},
			wantOrder:     []string{"image-not-ready"},
			wantErrSubstr: "is in terminal status FAILED",
		},
		{
			name: "permanent error containing pending substring remains fatal",
			stderrs: []string{
				"CreateInstance() call failed: rpc error: code = InvalidArgument desc = source image fuchsia-123 is not ready yet (status: PENDING)",
			},
			wantOrder:     nil,
			wantErrSubstr: "code = InvalidArgument",
		},
	}

	for _, tc := range tests {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("SWARMING_TASK_ID", "task-123")
			ctx := context.Background()
			var order []string
			var execCalls atomic.Int32

			g := &GCE{
				config: GCEConfig{
					MediatorURL:    "mediator.example.com",
					CloudProject:   "fuchsia-testing-vms",
					BuildID:        "build-123",
					SwarmingServer: "chromium-swarm.appspot.com",
					MachineShape:   "c4a-standard-4",
				},
				currentUser:           "swarming",
				loggerCtx:             ctx,
				createInstanceTimeout: 5 * time.Second,
				serialConnectBackoff:  &recordingBackoff{label: "default", delay: time.Millisecond, order: &order},
				imageNotReadyBackoff:  &recordingBackoff{label: "image-not-ready", delay: time.Millisecond, order: &order},
				execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
					idx := int(execCalls.Add(1)) - 1
					return fakeGCEMCommand("fail", "", tc.stderrs[idx])(ctx, name, args...)
				},
			}

			err := g.initTarget(ctx)
			if err == nil {
				t.Fatal("g.initTarget() succeeded, want fatal error")
			}
			if !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), tc.wantErrSubstr)
			}
			if got := int(execCalls.Load()); got != len(tc.stderrs) {
				t.Errorf("execCalls = %d, want %d", got, len(tc.stderrs))
			}
			if !slices.Equal(order, tc.wantOrder) {
				t.Errorf("backoff order = %v, want %v", order, tc.wantOrder)
			}
		})
	}
}

func TestGCEInitTargetCancelsDuringImageNotReadyBackoff(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	enteredBackoff := make(chan struct{})
	done := make(chan struct{})
	defer close(done)
	go func() {
		select {
		case <-enteredBackoff:
			cancel()
		case <-done:
		}
	}()

	var execCalls atomic.Int32
	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser:           "swarming",
		loggerCtx:             ctx,
		createInstanceTimeout: 10 * time.Second,
		serialConnectBackoff:  retry.NewConstantBackoff(10 * time.Second),
		imageNotReadyBackoff: &recordingBackoff{
			delay: 10 * time.Second,
			onNext: func() {
				close(enteredBackoff)
			},
		},
		execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
			execCalls.Add(1)
			return fakeGCEMCommand("fail", "", "CreateInstance() call failed: rpc error: code = FailedPrecondition desc = source image fuchsia-123 is not ready yet (status: PENDING)")(ctx, name, args...)
		},
	}

	start := time.Now()
	err := g.initTarget(ctx)
	elapsed := time.Since(start)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.Canceled)
	}
	if elapsed > 3*time.Second {
		t.Errorf("g.initTarget() took %s after cancel during image-not-ready backoff, want prompt exit", elapsed)
	}
	if got := execCalls.Load(); got != 1 {
		t.Errorf("execCalls = %d, want 1", got)
	}
}

func TestGCEInitTargetConnectSerialBackoff(t *testing.T) {
	t.Run("honors serialConnectBackoff override", func(t *testing.T) {
		ctx := context.Background()
		override := &recordingBackoff{delay: time.Millisecond}
		var connectCalls int

		g := &GCE{
			config: GCEConfig{
				CloudProject: "fuchsia-infra",
				MachineShape: "c4a-standard-4",
			},
			loggerCtx:            ctx,
			serialConnectTimeout: time.Second,
			serialConnectBackoff: override,
			createInstanceFn: func() error {
				return nil
			},
			connectToSerialFn: func() error {
				connectCalls++
				if connectCalls < 3 {
					return errors.New("serial not ready")
				}
				return nil
			},
			resolveIPv4Fn: func() error {
				return nil
			},
		}
		if err := g.initTarget(ctx); err != nil {
			t.Fatalf("g.initTarget() failed: %s", err)
		}
		if connectCalls != 3 {
			t.Errorf("connectCalls = %d, want 3", connectCalls)
		}
		if override.nextCalls != 2 {
			t.Errorf("override.nextCalls = %d, want 2", override.nextCalls)
		}
	})

	t.Run("uses short default backoff when unset", func(t *testing.T) {
		ctx := context.Background()
		var connectCalls int

		g := &GCE{
			config: GCEConfig{
				CloudProject: "fuchsia-infra",
				MachineShape: "c4a-standard-4",
			},
			loggerCtx: ctx,
			// Strictly below defaultExponentialBackoff()'s 15s minimum and well
			// above defaultSerialConnectBackoff()'s 1s-1.5s first sleep.
			serialConnectTimeout: 10 * time.Second,
			createInstanceFn: func() error {
				return nil
			},
			connectToSerialFn: func() error {
				connectCalls++
				if connectCalls == 1 {
					return errors.New("serial not ready")
				}
				return nil
			},
			resolveIPv4Fn: func() error {
				return nil
			},
		}
		start := time.Now()
		if err := g.initTarget(ctx); err != nil {
			t.Fatalf("g.initTarget() failed: %s", err)
		}
		elapsed := time.Since(start)
		if connectCalls != 2 {
			t.Errorf("connectCalls = %d, want 2", connectCalls)
		}
		if elapsed < time.Second {
			t.Errorf("connectSerial retry elapsed = %s, want >= 1s", elapsed)
		}
	})
}

func TestGCECreateInstanceCancelsSubprocessOnContextCancel(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx, cancel := context.WithTimeout(context.Background(), 250*time.Millisecond)
	defer cancel()

	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser: "swarming",
		loggerCtx:   ctx,
		execCommand: fakeGCEMCommand("sleep", "", "dialing mediator..."),
	}

	start := time.Now()
	err := g.createInstance(ctx)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("g.createInstance() succeeded, want error on timed-out context")
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.createInstance() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if !strings.Contains(err.Error(), "context deadline exceeded") {
		t.Errorf("g.createInstance() error = %q, want substring %q", err.Error(), "context deadline exceeded")
	}
	if !strings.Contains(err.Error(), "dialing mediator...") {
		t.Errorf("g.createInstance() error = %q, want substring %q", err.Error(), "dialing mediator...")
	}
	if elapsed > 5*time.Second {
		t.Errorf("g.createInstance() took %s after context timeout, want prompt termination", elapsed)
	}
}

func TestGCEInitTargetCreateInstanceTimeoutHardInterruptsSubprocess(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx := context.Background()
	var execCalls atomic.Int32

	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser:           "swarming",
		loggerCtx:             ctx,
		createInstanceTimeout: 50 * time.Millisecond,
		initTargetTimeout:     10 * time.Second,
		serialConnectBackoff:  retry.NewConstantBackoff(5 * time.Second),
		execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
			execCalls.Add(1)
			return fakeGCEMCommand("sleep", "", "")(ctx, name, args...)
		},
	}

	start := time.Now()
	err := g.initTarget(ctx)
	elapsed := time.Since(start)
	if err == nil {
		t.Fatal("g.initTarget() succeeded, want createInstanceTimeout error")
	}
	if elapsed > 3*time.Second {
		t.Errorf("g.initTarget() took %s, want hard interrupt at createInstanceTimeout << initTargetTimeout", elapsed)
	}
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Errorf("g.initTarget() error = %v, want errors.Is(..., %v)", err, context.DeadlineExceeded)
	}
	if got := strings.Count(err.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("g.initTarget() error = %q, got %d occurrences of %q, want 1", err.Error(), got, context.DeadlineExceeded.Error())
	}
	if !strings.Contains(err.Error(), "failed to create GCE instance") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "failed to create GCE instance")
	}
	if !strings.Contains(err.Error(), "context deadline exceeded") {
		t.Errorf("g.initTarget() error = %q, want substring %q", err.Error(), "context deadline exceeded")
	}
	if strings.Contains(err.Error(), "timed out initializing GCE instance") {
		t.Errorf("g.initTarget() error = %q, must report createInstance timeout rather than outer initTargetTimeout", err.Error())
	}
	if got := execCalls.Load(); got != 1 {
		t.Errorf("execCalls = %d, want 1", got)
	}
}

func TestGCEInitTargetRecreatesSubprocessWithFreshCreateContext(t *testing.T) {
	t.Setenv("SWARMING_TASK_ID", "task-123")
	ctx := context.Background()
	var execCalls atomic.Int32

	g := &GCE{
		config: GCEConfig{
			MediatorURL:    "mediator.example.com",
			CloudProject:   "fuchsia-testing-vms",
			BuildID:        "build-123",
			SwarmingServer: "chromium-swarm.appspot.com",
			MachineShape:   "c4a-standard-4",
		},
		currentUser:           "swarming",
		loggerCtx:             ctx,
		createInstanceTimeout: 5 * time.Second,
		serialConnectTimeout:  20 * time.Millisecond,
		serialConnectBackoff:  retry.NewConstantBackoff(5 * time.Millisecond),
		execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
			attempt := execCalls.Add(1)
			stdout := fmt.Sprintf(`{"instanceName":"fuchsia-gce-%d","zone":"us-east4-a"}`, attempt)
			return fakeGCEMCommand("succeed", stdout, "")(ctx, name, args...)
		},
	}
	g.resolveIPv4Fn = func() error {
		g.ipv4 = net.IPv4(10, 128, 0, 9)
		return nil
	}
	g.connectToSerialFn = func() error {
		if g.instanceName == "fuchsia-gce-1" {
			return errors.New("serial unreachable on attempt 1")
		}
		return nil
	}

	if err := g.initTarget(ctx); err != nil {
		t.Fatalf("g.initTarget() failed on recreate attempt: %s", err)
	}
	if got := execCalls.Load(); got != 2 {
		t.Errorf("execCalls = %d, want 2", got)
	}
	if g.instanceName != "fuchsia-gce-2" {
		t.Errorf("g.instanceName = %q, want %q", g.instanceName, "fuchsia-gce-2")
	}
}

func TestWrapContextErr(t *testing.T) {
	errSerial := errors.New("ssh: handshake failed")

	if got := wrapContextErr(context.Background(), nil); got != nil {
		t.Errorf("wrapContextErr(liveCtx, nil) = %v, want nil", got)
	}
	if got := wrapContextErr(context.Background(), errSerial); !errors.Is(got, errSerial) || errors.Is(got, context.DeadlineExceeded) {
		t.Errorf("wrapContextErr(liveCtx, errSerial) = %v, want unwrapped %v", got, errSerial)
	}

	expiredCtx, cancel := context.WithDeadline(context.Background(), time.Now().Add(-time.Second))
	defer cancel()

	wrappedOnce := wrapContextErr(expiredCtx, errSerial)
	if !errors.Is(wrappedOnce, errSerial) {
		t.Errorf("wrapContextErr(expiredCtx, errSerial) = %v, want errors.Is(..., %v)", wrappedOnce, errSerial)
	}
	if !errors.Is(wrappedOnce, context.DeadlineExceeded) {
		t.Errorf("wrapContextErr(expiredCtx, errSerial) = %v, want errors.Is(..., %v)", wrappedOnce, context.DeadlineExceeded)
	}
	if got := strings.Count(wrappedOnce.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("wrappedOnce = %q, got %d occurrences of %q, want 1", wrappedOnce.Error(), got, context.DeadlineExceeded.Error())
	}

	wrappedTwice := wrapContextErr(expiredCtx, wrappedOnce)
	if got := strings.Count(wrappedTwice.Error(), context.DeadlineExceeded.Error()); got != 1 {
		t.Errorf("wrapContextErr(expiredCtx, wrappedOnce) = %q, got %d occurrences of %q, want 1 (idempotent)", wrappedTwice.Error(), got, context.DeadlineExceeded.Error())
	}
}

type gceTestSyncBuffer struct {
	mu  sync.Mutex
	buf bytes.Buffer
}

func (s *gceTestSyncBuffer) Write(p []byte) (int, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.buf.Write(p)
}

func (s *gceTestSyncBuffer) String() string {
	s.mu.Lock()
	defer s.mu.Unlock()
	return s.buf.String()
}

func writeTestProductBundle(
	t *testing.T,
	rootDir string,
	pbName string,
	pbSubdir string,
	images map[string][]byte,
	systemA []productbundle.SystemImage,
) string {
	t.Helper()
	pbDir := filepath.Join(rootDir, pbSubdir)
	if err := os.MkdirAll(pbDir, 0o755); err != nil {
		t.Fatalf("MkdirAll(%s) failed: %v", pbDir, err)
	}
	for relPath, content := range images {
		fullPath := filepath.Join(pbDir, relPath)
		if err := os.MkdirAll(filepath.Dir(fullPath), 0o755); err != nil {
			t.Fatalf("MkdirAll(%s) failed: %v", filepath.Dir(fullPath), err)
		}
		if err := os.WriteFile(fullPath, content, 0o600); err != nil {
			t.Fatalf("WriteFile(%s) failed: %v", fullPath, err)
		}
	}
	pb := productbundle.ProductBundle{
		Version:     "2",
		ProductName: pbName,
		SystemA:     systemA,
	}
	pbBytes, err := json.Marshal(pb)
	if err != nil {
		t.Fatalf("json.Marshal(pb) failed: %v", err)
	}
	if err := os.WriteFile(filepath.Join(pbDir, "product_bundle.json"), pbBytes, 0o600); err != nil {
		t.Fatalf("WriteFile(product_bundle.json) failed: %v", err)
	}
	manifestPath := filepath.Join(rootDir, "product_bundles.json")
	manifest := []build.ProductBundle{
		{
			Name: pbName,
			Path: pbSubdir,
		},
	}
	manifestBytes, err := json.Marshal(manifest)
	if err != nil {
		t.Fatalf("json.Marshal(manifest) failed: %v", err)
	}
	if err := os.WriteFile(manifestPath, manifestBytes, 0o600); err != nil {
		t.Fatalf("WriteFile(product_bundles.json) failed: %v", err)
	}
	return manifestPath
}

func sha256HexBytes(b []byte) string {
	sum := sha256.Sum256(b)
	return hex.EncodeToString(sum[:])
}

func makeTestSparsePayload(fill byte, bodyLen int) []byte {
	payload := append([]byte(nil), androidSparseMagic...)
	payload = append(payload, bytes.Repeat([]byte{fill}, bodyLen)...)
	return payload
}

func TestGCEConfigStaticLoaderJSONAndUseProductBundles(t *testing.T) {
	raw := `{"mediator_url":"m","cloud_project":"p","swarming_server":"s","machine_shape":"n4-standard-4","static_loader_image":"static-x64","boot_http_port":9091}`
	var cfg GCEConfig
	if err := json.Unmarshal([]byte(raw), &cfg); err != nil {
		t.Fatalf("json.Unmarshal failed: %v", err)
	}
	if cfg.StaticLoaderImage != "static-x64" {
		t.Errorf("cfg.StaticLoaderImage = %q, want %q", cfg.StaticLoaderImage, "static-x64")
	}
	if cfg.BootHTTPPort != 9091 {
		t.Errorf("cfg.BootHTTPPort = %d, want 9091", cfg.BootHTTPPort)
	}
	if got := (&GCE{config: cfg}).UseProductBundles(); !got {
		t.Errorf("UseProductBundles() with StaticLoaderImage = %v, want true", got)
	}
	if got := (&GCE{config: GCEConfig{BuildID: "b1"}}).UseProductBundles(); got {
		t.Errorf("UseProductBundles() for legacy BuildID = %v, want false", got)
	}
	if got := (&GCE{config: GCEConfig{StaticLoaderImage: "   "}}).UseProductBundles(); got {
		t.Errorf("UseProductBundles() for whitespace StaticLoaderImage = %v, want false", got)
	}

	legacyMarshaled, err := json.Marshal(GCEConfig{BuildID: "b1"})
	if err != nil {
		t.Fatalf("json.Marshal(legacy) failed: %v", err)
	}
	if strings.Contains(string(legacyMarshaled), "static_loader_image") || strings.Contains(string(legacyMarshaled), "boot_http_port") {
		t.Errorf("legacy marshaled GCEConfig unexpectedly included static loader fields: %s", legacyMarshaled)
	}
}

func TestDiscoverLocalVPCIPv4Helpers(t *testing.T) {
	for _, tc := range []struct {
		name string
		ip   net.IP
		want bool
	}{
		{name: "10/8", ip: net.IPv4(10, 128, 0, 15), want: true},
		{name: "172.16/12", ip: net.IPv4(172, 16, 4, 2), want: true},
		{name: "172.31/12", ip: net.IPv4(172, 31, 255, 254), want: true},
		{name: "192.168/16", ip: net.IPv4(192, 168, 10, 2), want: true},
		{name: "loopback", ip: net.IPv4(127, 0, 0, 1), want: false},
		{name: "link_local_metadata", ip: net.IPv4(169, 254, 169, 254), want: false},
		{name: "link_local_other", ip: net.IPv4(169, 254, 1, 2), want: false},
		{name: "cgnat", ip: net.IPv4(100, 64, 0, 1), want: false},
		{name: "public", ip: net.IPv4(8, 8, 8, 8), want: false},
		{name: "ipv6_ula", ip: net.ParseIP("fd00::1"), want: false},
		{name: "nil", ip: nil, want: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			ip4, got := isRFC1918IPv4(tc.ip)
			if got != tc.want {
				t.Errorf("isRFC1918IPv4(%v) = (%v, %v), want %v", tc.ip, ip4, got, tc.want)
			}
		})
	}

	got, err := selectRFC1918IPv4FromAddrs([]net.Addr{
		&net.IPNet{IP: net.IPv4(127, 0, 0, 1), Mask: net.CIDRMask(8, 32)},
		&net.IPNet{IP: net.IPv4(169, 254, 169, 254), Mask: net.CIDRMask(32, 32)},
		&net.IPNet{IP: net.IPv4(8, 8, 8, 8), Mask: net.CIDRMask(24, 32)},
		&net.IPNet{IP: net.ParseIP("fd00::1"), Mask: net.CIDRMask(64, 128)},
		&net.IPAddr{IP: net.IPv4(10, 142, 0, 7)},
	})
	if err != nil {
		t.Fatalf("selectRFC1918IPv4FromAddrs failed: %v", err)
	}
	if !got.Equal(net.IPv4(10, 142, 0, 7)) {
		t.Errorf("selectRFC1918IPv4FromAddrs = %v, want 10.142.0.7", got)
	}

	if _, err := selectRFC1918IPv4FromAddrs([]net.Addr{
		&net.IPNet{IP: net.IPv4(127, 0, 0, 1), Mask: net.CIDRMask(8, 32)},
		&net.IPNet{IP: net.IPv4(169, 254, 1, 1), Mask: net.CIDRMask(16, 32)},
	}); err == nil {
		t.Fatal("selectRFC1918IPv4FromAddrs succeeded with no private IPv4, want error")
	}
}

func TestGCEStaticLoaderValidationFailsFast(t *testing.T) {
	for _, tc := range []struct {
		name          string
		setup         func(t *testing.T) (GCEConfig, Options, func() (net.IP, error))
		wantErrSubstr string
	}{
		{
			name: "static_loader_image_with_non_empty_build_id",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				return GCEConfig{
					StaticLoaderImage: "static-x64",
					BuildID:           "build-123",
				}, Options{ProductBundles: "pb.json", ProductBundleName: "pb"}, nil
			},
			wantErrSubstr: "static_loader_image cannot be combined with non-empty build_id",
		},
		{
			name: "missing_product_bundles",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				return GCEConfig{
					StaticLoaderImage: "static-x64",
				}, Options{ProductBundleName: "pb"}, nil
			},
			wantErrSubstr: "-product-bundles is required",
		},
		{
			name: "missing_product_bundle_name",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				return GCEConfig{
					StaticLoaderImage: "static-x64",
				}, Options{ProductBundles: "pb.json"}, nil
			},
			wantErrSubstr: "-product-bundle-name is required",
		},
		{
			name: "invalid_boot_http_port",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				return GCEConfig{
					StaticLoaderImage: "static-x64",
					BootHTTPPort:      70000,
				}, Options{ProductBundles: "pb.json", ProductBundleName: "pb"}, nil
			},
			wantErrSubstr: "invalid boot_http_port",
		},
		{
			name: "missing_system_a_zbi",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "bringup.x64", "pb", map[string][]byte{
					"fuchsia.vbmeta": []byte("vbmeta"),
				}, []productbundle.SystemImage{
					{Type: "vbmeta", Name: "zircon-a", Path: "fuchsia.vbmeta"},
				})
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "bringup.x64",
				}, nil
			},
			wantErrSubstr: "does not contain a system_a ZBI image",
		},
		{
			name: "non_sparse_fxfs_blk_fallback_fails",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "core.x64", "pb", map[string][]byte{
					"fuchsia.zbi": []byte("zbi-payload"),
					"fxfs.blk":    []byte("RAW_NON_SPARSE_DISK_IMAGE_BYTES"),
				}, []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
					{Type: "fxfs-blk", Name: "storage-full", Path: "fxfs.blk"},
				})
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "core.x64",
				}, nil
			},
			wantErrSubstr: "is not an Android sparse image",
		},
		{
			name: "zero_size_zbi_fails",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "bringup.x64", "pb", map[string][]byte{
					"fuchsia.zbi": nil,
				}, []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
				})
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "bringup.x64",
				}, nil
			},
			wantErrSubstr: "outside allowed range",
		},
		{
			name: "oversize_zbi_fails",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "bringup.x64", "pb", map[string][]byte{
					"fuchsia.zbi": []byte("x"),
				}, []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
				})
				zbiFile := filepath.Join(dir, "pb", "fuchsia.zbi")
				if err := os.Truncate(zbiFile, maxStaticBootZBIBytes+1); err != nil {
					t.Fatalf("Truncate(%s) failed: %v", zbiFile, err)
				}
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "bringup.x64",
				}, nil
			},
			wantErrSubstr: "outside allowed range",
		},
		{
			name: "oversize_vbmeta_fails",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "bringup.x64", "pb", map[string][]byte{
					"fuchsia.zbi":    []byte("zbi"),
					"fuchsia.vbmeta": bytes.Repeat([]byte{0x11}, int(maxStaticBootVBMetaBytes)+1),
				}, []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
					{Type: "vbmeta", Name: "zircon-a", Path: "fuchsia.vbmeta"},
				})
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "bringup.x64",
				}, nil
			},
			wantErrSubstr: "outside allowed range",
		},
		{
			name: "non_rfc1918_local_ip_rejected",
			setup: func(t *testing.T) (GCEConfig, Options, func() (net.IP, error)) {
				dir := t.TempDir()
				pbJSON := writeTestProductBundle(t, dir, "bringup.x64", "pb", map[string][]byte{
					"fuchsia.zbi": []byte("zbi"),
				}, []productbundle.SystemImage{
					{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
				})
				return GCEConfig{StaticLoaderImage: "static-x64"}, Options{
					ProductBundles:    pbJSON,
					ProductBundleName: "bringup.x64",
				}, func() (net.IP, error) {
					return net.IPv4(169, 254, 169, 254), nil
				}
			},
			wantErrSubstr: "not an RFC1918 private IPv4 address",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("SWARMING_TASK_ID", "task-123")
			cfg, opts, ipHook := tc.setup(t)
			if cfg.MediatorURL == "" {
				cfg.MediatorURL = "mediator.example.com"
			}
			if cfg.CloudProject == "" {
				cfg.CloudProject = "fuchsia-testing-vms"
			}
			if cfg.SwarmingServer == "" {
				cfg.SwarmingServer = "chromium-swarm.appspot.com"
			}
			if cfg.MachineShape == "" {
				cfg.MachineShape = "n4-standard-4"
			}

			var execCalls atomic.Int32
			ctx := context.Background()
			g := &GCE{
				config:                cfg,
				opts:                  opts,
				currentUser:           "swarming",
				loggerCtx:             ctx,
				createInstanceTimeout: 5 * time.Second,
				serialConnectBackoff:  retry.NewConstantBackoff(time.Millisecond),
				localVPCIPv4Fn:        ipHook,
				execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
					execCalls.Add(1)
					return fakeGCEMCommand("succeed", `{"instanceName":"vm","zone":"us-central1-a"}`, "")(ctx, name, args...)
				},
			}
			err := g.initTarget(ctx)
			if err == nil {
				_ = g.Stop()
				t.Fatal("initTarget() succeeded, want fatal validation error")
			}
			if !strings.Contains(err.Error(), tc.wantErrSubstr) {
				t.Errorf("initTarget() error = %q, want substring %q", err.Error(), tc.wantErrSubstr)
			}
			if got := execCalls.Load(); got != 0 {
				t.Errorf("execCalls = %d, want 0 (must fail fast before invoking gcem_client)", got)
			}
		})
	}

	t.Run("new_gce_rejects_invalid_static_loader_config_before_init_target", func(t *testing.T) {
		_, err := NewGCE(
			t.Context(),
			GCEConfig{StaticLoaderImage: "static-x64", BuildID: "b1"},
			Options{ProductBundles: "pb.json", ProductBundleName: "pb"},
		)
		if err == nil || !strings.Contains(err.Error(), "static_loader_image cannot be combined with non-empty build_id") {
			t.Fatalf("NewGCE() err = %v, want static_loader_image/build_id conflict error", err)
		}
	})
}

func TestGCEStaticLoaderCreateInstanceManifestAndHTTPServer(t *testing.T) {
	t.Run("bringup_manifest_http_serving_redaction_and_stop_cleanup", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "swarming-task-1")
		pbRoot := t.TempDir()
		captureDir := t.TempDir()
		zbiBytes := []byte("STAGE2_BRINGUP_ZBI_BYTES")
		pbJSON := writeTestProductBundle(t, pbRoot, "bringup.x64", "pb", map[string][]byte{
			"fuchsia.zbi": zbiBytes,
		}, []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
		})

		var logBuf gceTestSyncBuffer
		logCtx := logger.WithLogger(
			context.Background(),
			logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, ""),
		)

		g := &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser: "swarming",
			loggerCtx:   logCtx,
			opts: Options{
				ProductBundles:    pbJSON,
				ProductBundleName: "bringup.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(10, 128, 0, 9), nil
			},
			execCommand: fakeGCEMCommandWithCapture(
				"succeed",
				`{"instanceName":"fuchsia-static-1","zone":"us-central1-a","machineShape":"n4-standard-4"}`,
				"",
				captureDir,
			),
			connectToSerialFn: func() error { return nil },
			resolveIPv4Fn: func() error {
				return nil
			},
		}

		if err := g.initTarget(logCtx); err != nil {
			t.Fatalf("initTarget() failed: %v", err)
		}
		defer func() {
			_ = g.Stop()
		}()

		// Verify @tmpfile was private 0600 and deleted immediately after createInstance returned.
		tmpPathBytes, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.path"))
		if err != nil {
			t.Fatalf("missing captured fuchsia-boot.path: %v", err)
		}
		tmpPath := string(tmpPathBytes)
		if _, err := os.Stat(tmpPath); !errors.Is(err, os.ErrNotExist) {
			t.Errorf("temp boot metadata file %s still exists after createInstance (stat err=%v)", tmpPath, err)
		}
		modeBytes, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.mode"))
		if err != nil {
			t.Fatalf("missing captured fuchsia-boot.mode: %v", err)
		}
		if gotMode := string(modeBytes); gotMode != "0600" {
			t.Errorf("temp boot metadata mode = %q, want %q", gotMode, "0600")
		}

		// Verify gcem_client argv flags.
		argsBytes, err := os.ReadFile(filepath.Join(captureDir, "args.json"))
		if err != nil {
			t.Fatalf("missing captured args.json: %v", err)
		}
		var gotArgs []string
		if err := json.Unmarshal(argsBytes, &gotArgs); err != nil {
			t.Fatalf("json.Unmarshal(args.json) failed: %v", err)
		}
		wantPair := func(flag, val string) {
			t.Helper()
			idx := slices.Index(gotArgs, flag)
			if idx < 0 || idx+1 >= len(gotArgs) || gotArgs[idx+1] != val {
				t.Errorf("gcem_client args %v missing %s %s", gotArgs, flag, val)
			}
		}
		wantPair("-host", "mediator.example.com")
		wantPair("-project", "fuchsia-testing-vms")
		wantPair("-static-loader-image", "static-x64")
		wantPair("-boot-metadata", "fuchsia-boot=@"+tmpPath)
		wantPair("-task-id", "swarming-task-1")
		wantPair("-swarming-host", "chromium-swarm.appspot.com")
		wantPair("-machine-shape", "n4-standard-4")
		for _, forbidden := range []string{"-build-id", "-user", "-pubkey"} {
			if slices.Contains(gotArgs, forbidden) {
				t.Errorf("gcem_client args %v unexpectedly included %s", gotArgs, forbidden)
			}
		}

		// Verify fuchsia-boot JSON schema and exact values.
		rawManifestBytes, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.json"))
		if err != nil {
			t.Fatalf("missing captured fuchsia-boot.json: %v", err)
		}
		var rawMap map[string]any
		if err := json.Unmarshal(rawManifestBytes, &rawMap); err != nil {
			t.Fatalf("json.Unmarshal(rawMap) failed: %v", err)
		}
		for _, disallowed := range []string{"vbmeta", "storage", "extra_cmdline"} {
			if _, exists := rawMap[disallowed]; exists {
				t.Errorf("bringup fuchsia-boot JSON unexpectedly included %q: %s", disallowed, rawManifestBytes)
			}
		}
		var manifest fuchsiaBootManifest
		if err := json.Unmarshal(rawManifestBytes, &manifest); err != nil {
			t.Fatalf("json.Unmarshal(manifest) failed: %v", err)
		}
		if manifest.Version != 1 {
			t.Errorf("manifest.Version = %d, want 1", manifest.Version)
		}
		if manifest.Mode != "bringup" {
			t.Errorf("manifest.Mode = %q, want bringup", manifest.Mode)
		}
		if len(manifest.BootNonce) != 16 {
			t.Errorf("manifest.BootNonce = %q (len %d), want 16 hex chars", manifest.BootNonce, len(manifest.BootNonce))
		}
		if manifest.ZBI.SHA256 != sha256HexBytes(zbiBytes) {
			t.Errorf("manifest.ZBI.SHA256 = %q, want %q", manifest.ZBI.SHA256, sha256HexBytes(zbiBytes))
		}
		if manifest.ZBI.Size != int64(len(zbiBytes)) {
			t.Errorf("manifest.ZBI.Size = %d, want %d", manifest.ZBI.Size, len(zbiBytes))
		}
		parsedURL, err := url.Parse(manifest.ZBI.URL)
		if err != nil {
			t.Fatalf("url.Parse(%q) failed: %v", manifest.ZBI.URL, err)
		}
		if parsedURL.Scheme != "http" || parsedURL.Hostname() != "10.128.0.9" {
			t.Errorf("manifest.ZBI.URL = %q, want http://10.128.0.9:<port>/...", manifest.ZBI.URL)
		}
		pathParts := strings.Split(strings.TrimPrefix(parsedURL.Path, "/"), "/")
		if len(pathParts) != 2 || len(pathParts[0]) != 64 || pathParts[1] != "zbi" {
			t.Fatalf("manifest.ZBI.URL path = %q, want /<64-hex>/zbi", parsedURL.Path)
		}
		token := pathParts[0]

		// Verify token and raw manifest are never logged.
		logs := logBuf.String()
		if strings.Contains(logs, token) {
			t.Errorf("logs leaked secret boot HTTP path token")
		}
		if strings.Contains(logs, string(rawManifestBytes)) {
			t.Errorf("logs leaked raw fuchsia-boot JSON")
		}

		// Exercise HTTP server over loopback against bound port.
		localBase := fmt.Sprintf("http://127.0.0.1:%s", parsedURL.Port())
		resp, err := http.Get(localBase + "/" + token + "/zbi")
		if err != nil {
			t.Fatalf("GET zbi failed: %v", err)
		}
		gotBody, err := io.ReadAll(resp.Body)
		_ = resp.Body.Close()
		if err != nil {
			t.Fatalf("ReadAll(GET zbi) failed: %v", err)
		}
		if resp.StatusCode != http.StatusOK || !bytes.Equal(gotBody, zbiBytes) {
			t.Errorf("GET zbi = (%d, %q), want (200, %q)", resp.StatusCode, gotBody, zbiBytes)
		}

		headResp, err := http.Head(localBase + "/" + token + "/zbi")
		if err != nil {
			t.Fatalf("HEAD zbi failed: %v", err)
		}
		headBody, _ := io.ReadAll(headResp.Body)
		_ = headResp.Body.Close()
		if headResp.StatusCode != http.StatusOK || headResp.ContentLength != int64(len(zbiBytes)) || len(headBody) != 0 {
			t.Errorf("HEAD zbi = (status=%d, contentLen=%d, bodyLen=%d), want (200, %d, 0)", headResp.StatusCode, headResp.ContentLength, len(headBody), len(zbiBytes))
		}

		for _, missingPath := range []string{
			"/",
			"/" + token,
			"/" + token + "/",
			"/" + token + "/vbmeta",
			"/" + token + "/storage",
			"/" + token + "/../" + token + "/zbi",
			"/" + token + "//zbi",
			"/wrongtoken/zbi",
		} {
			noRedirectClient := &http.Client{
				CheckRedirect: func(*http.Request, []*http.Request) error {
					return http.ErrUseLastResponse
				},
			}
			r, err := noRedirectClient.Get(localBase + missingPath)
			if err != nil {
				t.Fatalf("GET %s failed: %v", missingPath, err)
			}
			_ = r.Body.Close()
			if r.StatusCode != http.StatusNotFound {
				t.Errorf("GET %s status = %d, want 404", missingPath, r.StatusCode)
			}
		}

		for _, method := range []string{http.MethodPost, http.MethodPut, http.MethodDelete} {
			req, err := http.NewRequest(method, localBase+"/"+token+"/zbi", nil)
			if err != nil {
				t.Fatal(err)
			}
			r, err := http.DefaultClient.Do(req)
			if err != nil {
				t.Fatalf("%s /zbi failed: %v", method, err)
			}
			_ = r.Body.Close()
			if r.StatusCode != http.StatusMethodNotAllowed {
				t.Errorf("%s /zbi status = %d, want 405", method, r.StatusCode)
			}
		}

		if err := g.Stop(); err != nil {
			t.Fatalf("g.Stop() failed: %v", err)
		}
		if g.bootHTTPServer != nil || g.bootHTTPListener != nil || g.bootHTTPPort != 0 {
			t.Errorf("expected boot HTTP server/listener/port cleared after g.Stop()")
		}
		if r, err := http.Get(localBase + "/" + token + "/zbi"); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server still accepting connections after g.Stop()")
		}
	})

	t.Run("core_prefers_fxfs_fastboot_with_vbmeta_and_ssh_key_args", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "swarming-task-core")
		pbRoot := t.TempDir()
		captureDir := t.TempDir()
		zbiBytes := []byte("CORE_ZBI_BYTES")
		vbmetaBytes := []byte("CORE_VBMETA_BYTES")
		sparseBytes := makeTestSparsePayload(0xab, 64)
		rawFxfsBytes := []byte("RAW_NON_SPARSE_SHOULD_BE_IGNORED")

		pbJSON := writeTestProductBundle(t, pbRoot, "core.x64", "pb", map[string][]byte{
			"fuchsia.zbi":     zbiBytes,
			"fuchsia.vbmeta":  vbmetaBytes,
			"fxfs.sparse.blk": sparseBytes,
			"fxfs.blk":        rawFxfsBytes,
		}, []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
			{Type: "vbmeta", Name: "zircon-a", Path: "fuchsia.vbmeta"},
			{Type: "fxfs-blk", Name: "storage-full", Path: "fxfs.blk"},
			{Type: "blk", Name: "fxfs.fastboot", Path: "fxfs.sparse.blk"},
		})

		pubPath := filepath.Join(pbRoot, "id.pub")
		if err := os.WriteFile(pubPath, []byte("ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAI test\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		g := &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser: "swarming",
			loggerCtx:   context.Background(),
			opts: Options{
				AuthorizedKey:     pubPath,
				ProductBundles:    pbJSON,
				ProductBundleName: "core.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(172, 16, 4, 8), nil
			},
			execCommand: fakeGCEMCommandWithCapture(
				"succeed",
				`{"instanceName":"fuchsia-static-core","zone":"us-central1-b"}`,
				"",
				captureDir,
			),
		}

		if err := g.createInstance(context.Background()); err != nil {
			t.Fatalf("createInstance() failed: %v", err)
		}
		defer g.closeBootHTTPServer()

		argsBytes, err := os.ReadFile(filepath.Join(captureDir, "args.json"))
		if err != nil {
			t.Fatal(err)
		}
		var gotArgs []string
		if err := json.Unmarshal(argsBytes, &gotArgs); err != nil {
			t.Fatal(err)
		}
		if !slices.Contains(gotArgs, "-user") || !slices.Contains(gotArgs, "-pubkey") {
			t.Errorf("core gcem_client args %v missing -user/-pubkey when AuthorizedKey is set", gotArgs)
		}
		if slices.Contains(gotArgs, "-build-id") {
			t.Errorf("core gcem_client args %v unexpectedly included -build-id", gotArgs)
		}

		rawManifestBytes, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.json"))
		if err != nil {
			t.Fatal(err)
		}
		var manifest fuchsiaBootManifest
		if err := json.Unmarshal(rawManifestBytes, &manifest); err != nil {
			t.Fatal(err)
		}
		if manifest.Mode != "core" {
			t.Errorf("manifest.Mode = %q, want core", manifest.Mode)
		}
		if manifest.VBMeta == nil || manifest.VBMeta.SHA256 != sha256HexBytes(vbmetaBytes) || manifest.VBMeta.Size != int64(len(vbmetaBytes)) {
			t.Errorf("manifest.VBMeta = %+v, want sha256=%s size=%d", manifest.VBMeta, sha256HexBytes(vbmetaBytes), len(vbmetaBytes))
		}
		if manifest.Storage == nil {
			t.Fatal("manifest.Storage = nil, want non-nil in core mode")
		}
		if manifest.Storage.Partition != "fvm" || manifest.Storage.Format != "android_sparse" {
			t.Errorf("manifest.Storage = %+v, want partition=fvm format=android_sparse", manifest.Storage)
		}
		if manifest.Storage.SHA256 != sha256HexBytes(sparseBytes) || manifest.Storage.Size != int64(len(sparseBytes)) {
			t.Errorf("manifest.Storage digest/size = (%s, %d), want (%s, %d)", manifest.Storage.SHA256, manifest.Storage.Size, sha256HexBytes(sparseBytes), len(sparseBytes))
		}

		vbURL, _ := url.Parse(manifest.VBMeta.URL)
		stURL, _ := url.Parse(manifest.Storage.URL)
		for _, check := range []struct {
			u    *url.URL
			want []byte
		}{
			{u: vbURL, want: vbmetaBytes},
			{u: stURL, want: sparseBytes},
		} {
			resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%s%s", check.u.Port(), check.u.Path))
			if err != nil {
				t.Fatalf("GET %s failed: %v", check.u.Path, err)
			}
			body, _ := io.ReadAll(resp.Body)
			_ = resp.Body.Close()
			if resp.StatusCode != http.StatusOK || !bytes.Equal(body, check.want) {
				t.Errorf("GET %s = (%d, %x), want (200, %x)", check.u.Path, resp.StatusCode, body, check.want)
			}
		}
	})

	t.Run("core_fallback_sparse_fxfs_blk", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "swarming-task-fallback")
		pbRoot := t.TempDir()
		captureDir := t.TempDir()
		zbiBytes := []byte("FALLBACK_ZBI")
		sparseFxfs := makeTestSparsePayload(0xcd, 48)
		pbJSON := writeTestProductBundle(t, pbRoot, "core.x64", "pb", map[string][]byte{
			"fuchsia.zbi": zbiBytes,
			"fxfs.blk":    sparseFxfs,
		}, []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
			{Type: "fxfs-blk", Name: "storage-full", Path: "fxfs.blk"},
		})

		g := &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser: "swarming",
			loggerCtx:   context.Background(),
			opts: Options{
				ProductBundles:    pbJSON,
				ProductBundleName: "core.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(192, 168, 1, 20), nil
			},
			execCommand: fakeGCEMCommandWithCapture(
				"succeed",
				`{"instanceName":"fuchsia-static-fb","zone":"us-central1-a"}`,
				"",
				captureDir,
			),
		}

		if err := g.createInstance(context.Background()); err != nil {
			t.Fatalf("createInstance() failed for sparse fxfs-blk fallback: %v", err)
		}
		defer g.closeBootHTTPServer()

		rawManifestBytes, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.json"))
		if err != nil {
			t.Fatal(err)
		}
		var manifest fuchsiaBootManifest
		if err := json.Unmarshal(rawManifestBytes, &manifest); err != nil {
			t.Fatal(err)
		}
		if manifest.Mode != "core" || manifest.Storage == nil || manifest.Storage.SHA256 != sha256HexBytes(sparseFxfs) {
			t.Errorf("fallback manifest = %+v, want core mode with sparse fxfs-blk", manifest)
		}
	})

	t.Run("closes_boot_http_server_on_gcem_or_init_failure", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "swarming-task-fail")
		pbRoot := t.TempDir()
		pbJSON := writeTestProductBundle(t, pbRoot, "bringup.x64", "pb", map[string][]byte{
			"fuchsia.zbi": []byte("zbi"),
		}, []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
		})

		// 1. gcem_client failure closes boot HTTP server.
		var g *GCE
		var capturedPort1 int
		g = &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser: "swarming",
			loggerCtx:   context.Background(),
			opts: Options{
				ProductBundles:    pbJSON,
				ProductBundleName: "bringup.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(10, 128, 0, 2), nil
			},
			execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
				g.bootHTTPMu.Lock()
				capturedPort1 = g.bootHTTPPort
				g.bootHTTPMu.Unlock()
				if capturedPort1 <= 0 {
					t.Errorf("expected bootHTTPPort > 0 during gcem_client, got %d", capturedPort1)
				} else {
					resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", capturedPort1))
					if err != nil {
						t.Errorf("expected live boot HTTP server during gcem_client on port %d: %v", capturedPort1, err)
					} else {
						_ = resp.Body.Close()
						if resp.StatusCode != http.StatusNotFound {
							t.Errorf("live boot HTTP server GET / status = %d, want 404", resp.StatusCode)
						}
					}
				}
				return fakeGCEMCommand("fail", "", "rpc error: code = InvalidArgument desc = bad")(ctx, name, args...)
			},
		}
		if err := g.createInstance(context.Background()); err == nil {
			t.Fatal("createInstance() succeeded, want error")
		}
		if capturedPort1 <= 0 {
			t.Fatal("failed to capture live bootHTTPPort during gcem_client failure")
		}
		if g.bootHTTPServer != nil || g.bootHTTPListener != nil || g.bootHTTPPort != 0 {
			t.Errorf("bootHTTPServer/listener/port still set after createInstance failure")
		}
		if r, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", capturedPort1)); err == nil {
			_ = r.Body.Close()
			t.Fatalf("boot HTTP server on port %d remained open after createInstance failure", capturedPort1)
		}

		// 2. initTarget serial failure closes boot HTTP server.
		var g2 *GCE
		var observedPorts []int
		g2 = &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser:          "swarming",
			loggerCtx:            context.Background(),
			serialConnectTimeout: 20 * time.Millisecond,
			serialConnectBackoff: retry.NewConstantBackoff(5 * time.Millisecond),
			opts: Options{
				ProductBundles:    pbJSON,
				ProductBundleName: "bringup.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(10, 128, 0, 2), nil
			},
			execCommand: fakeGCEMCommand("succeed", `{"instanceName":"vm-fail-serial","zone":"us-central1-a"}`, ""),
			connectToSerialFn: func() error {
				g2.bootHTTPMu.Lock()
				port := g2.bootHTTPPort
				g2.bootHTTPMu.Unlock()
				if port <= 0 {
					t.Errorf("expected bootHTTPPort > 0 before connectToSerial failure, got %d", port)
				} else {
					if !slices.Contains(observedPorts, port) {
						observedPorts = append(observedPorts, port)
					}
					resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", port))
					if err != nil {
						t.Errorf("expected live boot HTTP server before connectToSerial failure on port %d: %v", port, err)
					} else {
						_ = resp.Body.Close()
						if resp.StatusCode != http.StatusNotFound {
							t.Errorf("live boot HTTP server GET / status = %d, want 404", resp.StatusCode)
						}
					}
				}
				return errors.New("serial dial failed")
			},
		}
		if err := g2.initTarget(context.Background()); err == nil {
			t.Fatal("initTarget() succeeded, want serial failure")
		}
		if len(observedPorts) == 0 {
			t.Fatal("failed to capture live bootHTTPPort before connectToSerial failure")
		}
		if g2.bootHTTPServer != nil || g2.bootHTTPListener != nil || g2.bootHTTPPort != 0 {
			t.Errorf("bootHTTPServer/listener/port still set after initTarget failure")
		}
		for _, port := range observedPorts {
			if r, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", port)); err == nil {
				_ = r.Body.Close()
				t.Fatalf("boot HTTP server on port %d remained open after initTarget failure", port)
			}
		}
	})

	t.Run("closes_unserved_boot_http_listener_immediately", func(t *testing.T) {
		ln, err := net.Listen("tcp", "127.0.0.1:0")
		if err != nil {
			t.Fatal(err)
		}
		port := ln.Addr().(*net.TCPAddr).Port
		g := &GCE{
			loggerCtx:        t.Context(),
			bootHTTPServer:   &http.Server{},
			bootHTTPListener: ln,
			bootHTTPPort:     port,
		}
		g.closeBootHTTPServer()
		if g.bootHTTPServer != nil || g.bootHTTPListener != nil || g.bootHTTPPort != 0 {
			t.Fatalf("expected server, listener, and port cleared; got srv=%v ln=%v port=%d", g.bootHTTPServer, g.bootHTTPListener, g.bootHTTPPort)
		}
		if _, err := ln.Accept(); !errors.Is(err, net.ErrClosed) {
			t.Fatalf("ln.Accept() error = %v, want net.ErrClosed", err)
		}
	})

	t.Run("reuses_cached_artifacts_and_rotates_boot_http_port_on_transient_retry", func(t *testing.T) {
		t.Setenv("SWARMING_TASK_ID", "swarming-task-retry")
		pbRoot := t.TempDir()
		captureDir := t.TempDir()
		zbiBytes := []byte("RETRY_CACHED_ZBI")
		pbJSON := writeTestProductBundle(t, pbRoot, "bringup.x64", "pb", map[string][]byte{
			"fuchsia.zbi": zbiBytes,
		}, []productbundle.SystemImage{
			{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
		})

		var attempts atomic.Int32
		var port1, port2 int
		var nonce1, nonce2 string
		var cached1, cached2 *staticBootArtifacts
		var g *GCE
		g = &GCE{
			config: GCEConfig{
				MediatorURL:       "mediator.example.com",
				CloudProject:      "fuchsia-testing-vms",
				StaticLoaderImage: "static-x64",
				SwarmingServer:    "chromium-swarm.appspot.com",
				MachineShape:      "n4-standard-4",
			},
			currentUser:           "swarming",
			loggerCtx:             t.Context(),
			createInstanceTimeout: 5 * time.Second,
			serialConnectBackoff:  retry.NewConstantBackoff(time.Millisecond),
			opts: Options{
				ProductBundles:    pbJSON,
				ProductBundleName: "bringup.x64",
			},
			localVPCIPv4Fn: func() (net.IP, error) {
				return net.IPv4(10, 128, 0, 12), nil
			},
			connectToSerialFn: func() error { return nil },
			resolveIPv4Fn:     func() error { return nil },
			execCommand: func(ctx context.Context, name string, args ...string) *exec.Cmd {
				attempt := attempts.Add(1)
				g.bootHTTPMu.Lock()
				port := g.bootHTTPPort
				nonce := g.bootNonce
				cachePtr := g.staticBootCache
				g.bootHTTPMu.Unlock()

				if port <= 0 {
					t.Errorf("attempt %d: expected bootHTTPPort > 0, got %d", attempt, port)
				} else {
					resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", port))
					if err != nil {
						t.Errorf("attempt %d: expected live boot HTTP server on port %d: %v", attempt, port, err)
					} else {
						_ = resp.Body.Close()
						if resp.StatusCode != http.StatusNotFound {
							t.Errorf("attempt %d: GET / status = %d, want 404", attempt, resp.StatusCode)
						}
					}
				}

				if attempt == 1 {
					port1 = port
					nonce1 = nonce
					cached1 = cachePtr
					// Delete product_bundles.json after attempt 1 so attempt 2 must
					// reuse g.staticBootCache rather than re-reading disk.
					if err := os.Remove(pbJSON); err != nil {
						t.Errorf("os.Remove(%s) failed: %v", pbJSON, err)
					}
					return fakeGCEMCommand("fail", "", "rpc error: code = Unavailable desc = transient")(ctx, name, args...)
				}

				port2 = port
				nonce2 = nonce
				cached2 = cachePtr
				if r, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d/", port1)); err == nil {
					_ = r.Body.Close()
					t.Errorf("attempt 1 boot HTTP port %d remained open during attempt 2", port1)
				}
				return fakeGCEMCommandWithCapture(
					"succeed",
					`{"instanceName":"vm-retry","zone":"us-central1-a"}`,
					"",
					captureDir,
				)(ctx, name, args...)
			},
		}

		if err := g.initTarget(t.Context()); err != nil {
			t.Fatalf("initTarget() failed on transient retry: %v", err)
		}
		defer func() {
			_ = g.Stop()
		}()

		if got := attempts.Load(); got != 2 {
			t.Errorf("attempts = %d, want 2", got)
		}
		if cached1 == nil || cached2 != cached1 {
			t.Errorf("staticBootCache mismatch across retry: cached1=%p cached2=%p", cached1, cached2)
		}
		if port2 <= 0 || port2 == port1 {
			t.Errorf("expected rotated boot HTTP port across retry: port1=%d port2=%d", port1, port2)
		}
		if nonce2 == "" || nonce2 == nonce1 {
			t.Errorf("expected fresh boot_nonce across retry: nonce1=%q nonce2=%q", nonce1, nonce2)
		}

		rawManifest, err := os.ReadFile(filepath.Join(captureDir, "fuchsia-boot.json"))
		if err != nil {
			t.Fatalf("missing captured fuchsia-boot.json: %v", err)
		}
		var manifest fuchsiaBootManifest
		if err := json.Unmarshal(rawManifest, &manifest); err != nil {
			t.Fatal(err)
		}
		u, err := url.Parse(manifest.ZBI.URL)
		if err != nil {
			t.Fatal(err)
		}
		if u.Port() != fmt.Sprintf("%d", port2) || manifest.BootNonce != nonce2 {
			t.Errorf("manifest = (port=%s, nonce=%s), want (port=%d, nonce=%s)", u.Port(), manifest.BootNonce, port2, nonce2)
		}
		resp, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d%s", port2, u.Path))
		if err != nil {
			t.Fatalf("GET %s failed: %v", u.Path, err)
		}
		body, _ := io.ReadAll(resp.Body)
		_ = resp.Body.Close()
		if resp.StatusCode != http.StatusOK || !bytes.Equal(body, zbiBytes) {
			t.Errorf("GET %s = (%d, %q), want (200, %q)", u.Path, resp.StatusCode, body, zbiBytes)
		}
		if err := g.Stop(); err != nil {
			t.Fatalf("g.Stop() failed: %v", err)
		}
		if r, err := http.Get(fmt.Sprintf("http://127.0.0.1:%d%s", port2, u.Path)); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server remained open after g.Stop()")
		}
	})
}

func TestIsPermanentCreateInstanceErrorStaticLoader(t *testing.T) {
	for _, tc := range []struct {
		name   string
		stderr string
		want   bool
	}{
		{
			name:   "invalid boot-metadata flag",
			stderr: `invalid value "bad" for flag -boot-metadata: expected key=value`,
			want:   true,
		},
		{
			name:   "mutually exclusive static-loader-image flag",
			stderr: "cannot specify both -build-id and -static-loader-image",
			want:   true,
		},
		{
			name:   "invalid fuchsia-boot payload",
			stderr: "invalid fuchsia-boot JSON: unknown field",
			want:   true,
		},
		{
			name:   "invalid boot_metadata key",
			stderr: "invalid boot_metadata key ssh-keys",
			want:   true,
		},
		{
			name:   "transient Unavailable remains retryable",
			stderr: "CreateInstance() call failed: rpc error: code = Unavailable desc = backend timeout",
			want:   false,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			if got := isPermanentCreateInstanceError(tc.stderr); got != tc.want {
				t.Errorf("isPermanentCreateInstanceError(%q) = %v, want %v", tc.stderr, got, tc.want)
			}
		})
	}
}

func startStaticBootTestHTTPServer(t *testing.T, g *GCE) string {
	t.Helper()
	pbRoot := t.TempDir()
	pbJSON := writeTestProductBundle(t, pbRoot, "test.pb", "pb", map[string][]byte{
		"fuchsia.zbi": []byte("TEST_ZBI_DATA"),
	}, []productbundle.SystemImage{
		{Type: "zbi", Name: "zircon-a", Path: "fuchsia.zbi"},
	})
	g.opts.ProductBundles = pbJSON
	g.opts.ProductBundleName = "test.pb"
	g.localVPCIPv4Fn = func() (net.IP, error) {
		return net.IPv4(10, 128, 0, 11), nil
	}
	artifacts, err := g.prepareStaticBootArtifacts()
	if err != nil {
		t.Fatalf("prepareStaticBootArtifacts() failed: %v", err)
	}
	manifestBytes, err := g.startBootHTTPServer(artifacts)
	if err != nil {
		t.Fatalf("startBootHTTPServer() failed: %v", err)
	}
	var m fuchsiaBootManifest
	if err := json.Unmarshal(manifestBytes, &m); err != nil {
		t.Fatalf("json.Unmarshal(manifest) failed: %v", err)
	}
	u, err := url.Parse(m.ZBI.URL)
	if err != nil {
		t.Fatalf("url.Parse(%q) failed: %v", m.ZBI.URL, err)
	}
	return fmt.Sprintf("http://127.0.0.1:%s%s", u.Port(), u.Path)
}

func TestGCEStaticLoaderStartHandoffAndStage2Transitions(t *testing.T) {
	t.Run("bringup_ignores_pre_handoff_prompt_closes_http_on_handoff_and_waits_stage2", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		targetOutR, targetOutW := io.Pipe()
		hostInR, hostInW := io.Pipe()
		fakeSerial := &fakePipeSerial{
			r:  targetOutR,
			w:  hostInW,
			in: targetOutW,
		}

		const instName = "fuchsia-static-bringup"
		base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
		if err != nil {
			t.Fatalf("newGenericFuchsia() failed: %v", err)
		}
		g := &GCE{
			genericFuchsiaTarget: base,
			config: GCEConfig{
				CloudProject:      "fuchsia-infra",
				StaticLoaderImage: "static-x64",
			},
			currentUser:       "swarming",
			instanceName:      instName,
			zone:              "us-central1-a",
			loggerCtx:         ctx,
			opts:              Options{ExpectsSSH: false},
			serial:            fakeSerial,
			serialBootTimeout: 5 * time.Second,
			serialReadTimeout: 100 * time.Millisecond,
			serialRetryDelay:  20 * time.Millisecond,
		}
		defer func() {
			_ = g.Stop()
		}()

		localZBIURL := startStaticBootTestHTTPServer(t, g)
		bootNonce := g.bootNonce

		// Verify HTTP server is serving BEFORE Stage-1 handoff.
		preResp, err := http.Get(localZBIURL)
		if err != nil {
			t.Fatalf("expected boot HTTP server up before HANDOFF, got: %v", err)
		}
		_ = preResp.Body.Close()
		if preResp.StatusCode != http.StatusOK {
			t.Fatalf("pre-handoff GET status = %d, want 200", preResp.StatusCode)
		}

		// Start draining host serial input in its own goroutine before Stage-1
		// emits a deceptive "$ " prompt so any live pre-HANDOFF nudge is
		// observed immediately instead of blocking on the unbuffered io.Pipe.
		var sawPreHandoffNudge atomic.Bool
		handoffSent := make(chan struct{})
		stage1Done := make(chan struct{})
		scannerReady := make(chan struct{})
		scannerDone := make(chan struct{})
		defer func() {
			<-scannerDone
		}()
		defer func() {
			_ = g.Stop()
		}()
		go func() {
			defer close(scannerDone)
			defer func() {
				<-stage1Done
				_ = targetOutW.Close()
			}()
			scanner := bufio.NewScanner(hostInR)
			close(scannerReady)
			for scanner.Scan() {
				line := scanner.Text()
				if strings.TrimSpace(line) == "" {
					select {
					case <-handoffSent:
						_, _ = io.WriteString(targetOutW, "[00003.000] Stage-2 console ready\n$ ")
					default:
						sawPreHandoffNudge.Store(true)
					}
				}
			}
		}()

		<-scannerReady
		go func() {
			defer close(stage1Done)
			_, _ = io.WriteString(targetOutW, "[00001.000] stage-1 booting\n$ ")
			time.Sleep(100 * time.Millisecond)

			// Verify boot HTTP server is still alive while Stage-1 hasn't handed off.
			if r, err := http.Get(localZBIURL); err != nil {
				return
			} else {
				_ = r.Body.Close()
			}

			close(handoffSent)
			_, _ = fmt.Fprintf(targetOutW, "[00002.000] [gce-netboot] INFO: [gce-netboot] HANDOFF %s\n", bootNonce)
		}()

		if err := g.Start(ctx, nil, "", false); err != nil {
			t.Fatalf("g.Start() failed: %v", err)
		}
		if sawPreHandoffNudge.Load() {
			t.Errorf("sent Stage-2 nudge before Stage-1 HANDOFF completed")
		}
		if g.bootHTTPServer != nil || g.bootHTTPListener != nil || g.bootHTTPPort != 0 {
			t.Errorf("expected boot HTTP server/listener/port cleared after HANDOFF")
		}
		if r, err := http.Get(localZBIURL); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server remained open after Stage-1 HANDOFF")
		}
	})

	t.Run("core_reuses_post_handoff_socket_for_ssh_provisioning", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		pkeyPath, err := generatePrivateKey()
		if err != nil {
			t.Fatal(err)
		}
		defer os.Remove(pkeyPath)
		pubkeyPath, err := generatePublicKey(pkeyPath)
		if err != nil {
			t.Fatal(err)
		}
		defer os.Remove(pubkeyPath)

		targetOutR, targetOutW := io.Pipe()
		hostInR, hostInW := io.Pipe()
		fakeSerial := &fakePipeSerial{
			r:  targetOutR,
			w:  hostInW,
			in: targetOutW,
		}

		const instName = "fuchsia-static-core"
		opts := Options{
			ExpectsSSH:    true,
			SSHKey:        pkeyPath,
			AuthorizedKey: pubkeyPath,
		}
		base, err := newGenericFuchsia(ctx, instName, "", []string{opts.SSHKey}, fakeSerial)
		if err != nil {
			t.Fatal(err)
		}
		g := &GCE{
			genericFuchsiaTarget: base,
			config: GCEConfig{
				CloudProject:      "fuchsia-infra",
				StaticLoaderImage: "static-x64",
			},
			currentUser:       "swarming",
			instanceName:      instName,
			zone:              "us-central1-a",
			loggerCtx:         ctx,
			opts:              opts,
			serial:            fakeSerial,
			serialBootTimeout: 5 * time.Second,
			serialReadTimeout: 200 * time.Millisecond,
			serialRetryDelay:  30 * time.Millisecond,
		}
		defer func() {
			_ = g.Stop()
		}()

		localZBIURL := startStaticBootTestHTTPServer(t, g)
		bootNonce := g.bootNonce

		var provisioned atomic.Bool
		go func() {
			defer targetOutW.Close()
			// Pre-HANDOFF "$ " must NOT trigger early TERM=dumb or provisioning.
			_, _ = io.WriteString(targetOutW, "[00000.500] stage-1 noisy prompt $ \n")
			time.Sleep(80 * time.Millisecond)

			// Split HANDOFF sentinel across two writes spaced past serial.Server's
			// 50ms flush ticker to exercise cross-read partial buffering.
			handoff := fmt.Sprintf("[gce-netboot] HANDOFF %s\n", bootNonce)
			split := len(handoff) / 2
			_, _ = io.WriteString(targetOutW, handoff[:split])
			time.Sleep(70 * time.Millisecond)
			_, _ = io.WriteString(targetOutW, handoff[split:])

			dumbTerm := false
			scanner := bufio.NewScanner(hostInR)
			for scanner.Scan() {
				line := scanner.Text()
				if strings.TrimSpace(line) == "" {
					_, _ = io.WriteString(targetOutW, "$ ")
					continue
				}
				if !dumbTerm {
					_, _ = fmt.Fprintf(targetOutW, "%s\n", line)
				}
				if strings.Contains(line, "export TERM=dumb") && strings.Contains(line, "echo TERM_IS_$TERM") {
					dumbTerm = true
					_, _ = io.WriteString(targetOutW, "TERM_IS_dumb\n$ ")
					continue
				}
				if strings.Contains(line, `echo "DATA_MOUNTED $d"`) {
					_, _ = io.WriteString(targetOutW, "DATA_MOUNTED /data\n$ ")
					continue
				}
				if m := provisionCmdRe.FindStringSubmatch(line); m != nil {
					provisioned.Store(true)
					_, _ = fmt.Fprintf(targetOutW, "%s %s\n$ ", m[2], m[1])
				}
			}
		}()

		if err := g.Start(ctx, nil, "", false); err != nil {
			t.Fatalf("core static-loader Start() failed: %v", err)
		}
		if !provisioned.Load() {
			t.Errorf("SSH key provisioning command did not run")
		}
		if r, err := http.Get(localZBIURL); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server remained open after HANDOFF")
		}
	})

	t.Run("fails_fast_on_stage1_error_and_closes_http_server", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		targetOutR, targetOutW := io.Pipe()
		hostInR, hostInW := io.Pipe()
		fakeSerial := &fakePipeSerial{
			r:  targetOutR,
			w:  hostInW,
			in: targetOutW,
		}
		go func() {
			_, _ = io.Copy(io.Discard, hostInR)
		}()

		const instName = "fuchsia-static-err"
		base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
		if err != nil {
			t.Fatal(err)
		}
		g := &GCE{
			genericFuchsiaTarget: base,
			config: GCEConfig{
				CloudProject:      "fuchsia-infra",
				StaticLoaderImage: "static-x64",
			},
			currentUser:       "swarming",
			instanceName:      instName,
			zone:              "us-central1-a",
			loggerCtx:         ctx,
			opts:              Options{ExpectsSSH: true},
			serial:            fakeSerial,
			serialBootTimeout: 30 * time.Second,
			serialReadTimeout: 200 * time.Millisecond,
			serialRetryDelay:  30 * time.Millisecond,
		}
		defer func() {
			_ = g.Stop()
		}()

		localZBIURL := startStaticBootTestHTTPServer(t, g)

		go func() {
			_, _ = io.WriteString(targetOutW, "[00001.234] [gce-netboot] ERROR: [gce-netboot] ERROR: sha256 mismatch for zbi\n")
		}()

		start := time.Now()
		err = g.Start(ctx, nil, "", false)
		elapsed := time.Since(start)
		if err == nil {
			t.Fatal("Start() succeeded, want stage-1 error")
		}
		want := "stage-1 static bootloader failed: sha256 mismatch for zbi"
		if err.Error() != want {
			t.Errorf("Start() error = %q, want %q", err.Error(), want)
		}
		if elapsed > 3*time.Second {
			t.Errorf("Start() took %s, want fast fail << 30s bootTimeout", elapsed)
		}
		if r, err := http.Get(localZBIURL); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server remained open after Stage-1 ERROR")
		}
	})

	t.Run("fails_fast_on_post_handoff_stage1_error", func(t *testing.T) {
		for _, tc := range []struct {
			name       string
			emitChunks func(bootNonce string) []string
			wantErr    string
		}{
			{
				name: "same_chunk_with_handoff",
				emitChunks: func(bootNonce string) []string {
					return []string{
						fmt.Sprintf("[gce-netboot] HANDOFF %s\n[gce-netboot] ERROR: Admin.Shutdown failed\n", bootNonce),
					}
				},
				wantErr: "stage-1 static bootloader failed: Admin.Shutdown failed",
			},
			{
				name: "straddling_leftover_and_first_read",
				emitChunks: func(bootNonce string) []string {
					return []string{
						fmt.Sprintf("[gce-netboot] HANDOFF %s\n[00004.000] noisy post-handoff log tail before error\n[gce-netboot] ER", bootNonce),
						"ROR: ABR loop guard halted\n",
					}
				},
				wantErr: "stage-1 static bootloader failed: ABR loop guard halted",
			},
			{
				name: "split_across_reads_after_handoff",
				emitChunks: func(bootNonce string) []string {
					return []string{
						fmt.Sprintf("[gce-netboot] HANDOFF %s\n", bootNonce),
						"[00004.000] ABR recovery\n[gce-netboot] ER",
						"ROR: post-handoff split error\n",
					}
				},
				wantErr: "stage-1 static bootloader failed: post-handoff split error",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				ctx, cancel := context.WithCancel(context.Background())
				defer cancel()

				targetOutR, targetOutW := io.Pipe()
				hostInR, hostInW := io.Pipe()
				fakeSerial := &fakePipeSerial{
					r:  targetOutR,
					w:  hostInW,
					in: targetOutW,
				}
				go func() {
					_, _ = io.Copy(io.Discard, hostInR)
				}()

				const instName = "fuchsia-static-post-handoff-err"
				base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
				if err != nil {
					t.Fatal(err)
				}
				g := &GCE{
					genericFuchsiaTarget: base,
					config: GCEConfig{
						CloudProject:      "fuchsia-infra",
						StaticLoaderImage: "static-x64",
					},
					currentUser:       "swarming",
					instanceName:      instName,
					zone:              "us-central1-a",
					loggerCtx:         ctx,
					opts:              Options{ExpectsSSH: false},
					serial:            fakeSerial,
					serialBootTimeout: 30 * time.Second,
					serialReadTimeout: 200 * time.Millisecond,
					serialRetryDelay:  30 * time.Millisecond,
				}
				defer func() {
					_ = g.Stop()
				}()

				localZBIURL := startStaticBootTestHTTPServer(t, g)
				chunks := tc.emitChunks(g.bootNonce)
				go func() {
					for i, ch := range chunks {
						if i > 0 {
							// Exceed serial.Server's 50ms flush ticker so each chunk
							// arrives in a separate socket.Read call.
							time.Sleep(70 * time.Millisecond)
						}
						if _, err := io.WriteString(targetOutW, ch); err != nil {
							return
						}
					}
				}()

				start := time.Now()
				err = g.Start(ctx, nil, "", false)
				elapsed := time.Since(start)
				if err == nil {
					t.Fatal("Start() succeeded, want post-HANDOFF stage-1 error")
				}
				if !strings.Contains(err.Error(), tc.wantErr) {
					t.Errorf("Start() error = %q, want substring %q", err.Error(), tc.wantErr)
				}
				if elapsed > 3*time.Second {
					t.Errorf("Start() took %s, want fast fail << 30s bootTimeout", elapsed)
				}
				if g.bootHTTPServer != nil || g.bootHTTPListener != nil || g.bootHTTPPort != 0 {
					t.Errorf("expected boot HTTP server/listener/port cleared after HANDOFF + ERROR")
				}
				if r, err := http.Get(localZBIURL); err == nil {
					_ = r.Body.Close()
					t.Fatal("boot HTTP server remained open after HANDOFF")
				}
			})
		}
	})

	t.Run("ignores_wrong_nonce_and_bounds_boot_timeout", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		targetOutR, targetOutW := io.Pipe()
		hostInR, hostInW := io.Pipe()
		fakeSerial := &fakePipeSerial{
			r:  targetOutR,
			w:  hostInW,
			in: targetOutW,
		}
		go func() {
			_, _ = io.Copy(io.Discard, hostInR)
		}()
		go func() {
			defer targetOutW.Close()
			_, _ = io.WriteString(targetOutW, "[gce-netboot] HANDOFF deadbeefdeadbeef\n")
			ticker := time.NewTicker(15 * time.Millisecond)
			defer ticker.Stop()
			for {
				select {
				case <-ctx.Done():
					return
				case <-ticker.C:
					if _, err := io.WriteString(targetOutW, "still waiting...\n"); err != nil {
						return
					}
				}
			}
		}()

		const instName = "fuchsia-static-timeout"
		base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
		if err != nil {
			t.Fatal(err)
		}
		g := &GCE{
			genericFuchsiaTarget: base,
			config: GCEConfig{
				CloudProject:      "fuchsia-infra",
				StaticLoaderImage: "static-x64",
			},
			currentUser:       "swarming",
			instanceName:      instName,
			zone:              "us-central1-a",
			loggerCtx:         ctx,
			opts:              Options{ExpectsSSH: false},
			serial:            fakeSerial,
			serialBootTimeout: 250 * time.Millisecond,
			serialReadTimeout: 200 * time.Millisecond,
			serialRetryDelay:  30 * time.Millisecond,
		}
		defer func() {
			_ = g.Stop()
		}()

		localZBIURL := startStaticBootTestHTTPServer(t, g)
		start := time.Now()
		err = g.Start(ctx, nil, "", false)
		elapsed := time.Since(start)
		if err == nil {
			t.Fatal("Start() succeeded with mismatched boot_nonce, want timeout")
		}
		if !strings.Contains(err.Error(), "timed out waiting for stage-1 static bootloader handoff") {
			t.Errorf("Start() error = %q, want stage-1 handoff timeout", err.Error())
		}
		if elapsed > 5*time.Second {
			t.Errorf("Start() took %s, want bounded by serialBootTimeout", elapsed)
		}
		if r, err := http.Get(localZBIURL); err == nil {
			_ = r.Body.Close()
			t.Fatal("boot HTTP server remained open after Start() timeout")
		}
	})

	t.Run("stage2_cursor_in_leftover_and_straddling_read", func(t *testing.T) {
		for _, tc := range []struct {
			name        string
			expectNudge bool
			initialFn   func(bootNonce string) string
			onNudge     string
		}{
			{
				name:        "same_chunk_with_handoff",
				expectNudge: false,
				initialFn: func(bootNonce string) string {
					return fmt.Sprintf("[gce-netboot] HANDOFF %s\n$ ", bootNonce)
				},
			},
			{
				name:        "straddling_leftover_and_first_read",
				expectNudge: true,
				initialFn: func(bootNonce string) string {
					return fmt.Sprintf("[gce-netboot] HANDOFF %s\nstage-2$", bootNonce)
				},
				onNudge: " ",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				ctx, cancel := context.WithCancel(context.Background())
				defer cancel()

				targetOutR, targetOutW := io.Pipe()
				hostInR, hostInW := io.Pipe()
				fakeSerial := &fakePipeSerial{r: targetOutR, w: hostInW, in: targetOutW}

				const instName = "fuchsia-static-stage2-cursor"
				base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
				if err != nil {
					t.Fatal(err)
				}
				g := &GCE{
					genericFuchsiaTarget: base,
					config: GCEConfig{
						CloudProject:      "fuchsia-infra",
						StaticLoaderImage: "static-x64",
					},
					currentUser:       "swarming",
					instanceName:      instName,
					zone:              "us-central1-a",
					loggerCtx:         ctx,
					opts:              Options{ExpectsSSH: false},
					serial:            fakeSerial,
					serialBootTimeout: 5 * time.Second,
					serialReadTimeout: 100 * time.Millisecond,
					serialRetryDelay:  20 * time.Millisecond,
				}
				defer func() {
					_ = g.Stop()
				}()

				_ = startStaticBootTestHTTPServer(t, g)
				initialChunk := tc.initialFn(g.bootNonce)
				var nudges atomic.Int32
				scannerDone := make(chan struct{})
				defer func() {
					_ = g.Stop()
					<-scannerDone
				}()
				go func() {
					defer close(scannerDone)
					scanner := bufio.NewScanner(hostInR)
					for scanner.Scan() {
						if strings.TrimSpace(scanner.Text()) == "" {
							nudges.Add(1)
							if tc.onNudge != "" {
								_, _ = io.WriteString(targetOutW, tc.onNudge)
							}
						}
					}
				}()
				go func() {
					_, _ = io.WriteString(targetOutW, initialChunk)
				}()

				if err := g.Start(ctx, nil, "", false); err != nil {
					t.Fatalf("Start() failed: %v", err)
				}
				_ = g.Stop()
				<-scannerDone
				if tc.expectNudge && nudges.Load() == 0 {
					t.Errorf("expected Stage-2 nudge for straddling cursor, got 0")
				}
				if !tc.expectNudge && nudges.Load() != 0 {
					t.Errorf("sent %d Stage-2 nudges when cursor was already in leftover", nudges.Load())
				}
			})
		}
	})

	t.Run("stage2_periodic_nudges_and_cursor_timeout", func(t *testing.T) {
		ctx, cancel := context.WithCancel(context.Background())
		defer cancel()

		targetOutR, targetOutW := io.Pipe()
		hostInR, hostInW := io.Pipe()
		fakeSerial := &fakePipeSerial{r: targetOutR, w: hostInW, in: targetOutW}

		const instName = "fuchsia-static-stage2-timeout"
		base, err := newGenericFuchsia(ctx, instName, "", nil, fakeSerial)
		if err != nil {
			t.Fatal(err)
		}
		g := &GCE{
			genericFuchsiaTarget: base,
			config: GCEConfig{
				CloudProject:      "fuchsia-infra",
				StaticLoaderImage: "static-x64",
			},
			currentUser:       "swarming",
			instanceName:      instName,
			zone:              "us-central1-a",
			loggerCtx:         ctx,
			opts:              Options{ExpectsSSH: false},
			serial:            fakeSerial,
			serialBootTimeout: 450 * time.Millisecond,
			serialReadTimeout: 50 * time.Millisecond,
			serialRetryDelay:  30 * time.Millisecond,
		}
		defer func() {
			_ = g.Stop()
		}()

		_ = startStaticBootTestHTTPServer(t, g)
		handoffLine := fmt.Sprintf("[gce-netboot] HANDOFF %s\n", g.bootNonce)
		var nudges atomic.Int32
		scannerDone := make(chan struct{})
		defer func() {
			_ = g.Stop()
			<-scannerDone
		}()
		go func() {
			defer close(scannerDone)
			scanner := bufio.NewScanner(hostInR)
			for scanner.Scan() {
				if strings.TrimSpace(scanner.Text()) == "" {
					nudges.Add(1)
				}
			}
		}()
		go func() {
			_, _ = io.WriteString(targetOutW, handoffLine)
		}()

		start := time.Now()
		err = g.Start(ctx, nil, "", false)
		elapsed := time.Since(start)
		_ = g.Stop()
		<-scannerDone
		if err == nil {
			t.Fatal("Start() succeeded without Stage-2 cursor, want timeout")
		}
		if !strings.Contains(err.Error(), serialconstants.FailedToFindCursorMsg) {
			t.Errorf("Start() error = %q, want substring %q", err.Error(), serialconstants.FailedToFindCursorMsg)
		}
		if elapsed > 3*time.Second {
			t.Errorf("Start() took %s, want bounded by serialBootTimeout", elapsed)
		}
		if got := nudges.Load(); got < 2 {
			t.Errorf("Stage-2 nudges = %d, want >= 2 periodic nudges before timeout", got)
		}
	})
}

func TestWaitForSerialMarkerDirectChunkBoundaries(t *testing.T) {
	wrapStage1CtxErr := func(err error) error { return err }
	wrapStage1IOErr := func(err error) error { return err }

	t.Run("handoff_straddling_keepTail_across_reads", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()

		serverConn, clientConn := net.Pipe()
		socket := &serial.SerialSocket{Conn: clientConn}
		writerDone := make(chan struct{})
		defer func() { <-writerDone }()
		defer socket.Close()
		defer serverConn.Close()

		targetMarker := []byte(stage1HandoffPrefix + "0123456789abcdef")
		keepTail := len(targetMarker) - 1
		go func() {
			defer close(writerDone)
			chunk1 := append(bytes.Repeat([]byte("a"), 50), targetMarker[:keepTail]...)
			if _, err := serverConn.Write(chunk1); err != nil {
				return
			}
			chunk2 := append(append([]byte(nil), targetMarker[keepTail:]...), []byte("tail-bytes")...)
			_, _ = serverConn.Write(chunk2)
		}()

		leftover, err := waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
			targetMarker: targetMarker,
			readTimeout:  200 * time.Millisecond,
			wrapCtxErr:   wrapStage1CtxErr,
			wrapIOErr:    wrapStage1IOErr,
		})
		if err != nil {
			t.Fatalf("waitForSerialMarker() failed: %v", err)
		}
		if string(leftover) != "tail-bytes" {
			t.Errorf("leftover = %q, want %q", leftover, "tail-bytes")
		}
	})

	t.Run("stage1_error_straddling_keepTail_and_double_prefix_split_reads", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()

		serverConn, clientConn := net.Pipe()
		socket := &serial.SerialSocket{Conn: clientConn}
		writerDone := make(chan struct{})
		defer func() { <-writerDone }()
		defer socket.Close()
		defer serverConn.Close()

		go func() {
			defer close(writerDone)
			chunks := []string{
				strings.Repeat("b", 40) + "[gce-netboot] ER",
				"ROR: [gce-netboot] ER",
				"ROR: double ",
				"prefixed error\n",
			}
			for _, ch := range chunks {
				if _, err := io.WriteString(serverConn, ch); err != nil {
					return
				}
			}
		}()

		_, err := waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
			targetMarker: []byte(stage1HandoffPrefix + "0123456789abcdef"),
			readTimeout:  200 * time.Millisecond,
			wrapCtxErr:   wrapStage1CtxErr,
			wrapIOErr:    wrapStage1IOErr,
		})
		want := "stage-1 static bootloader failed: double prefixed error"
		if err == nil || err.Error() != want {
			t.Fatalf("waitForSerialMarker() err = %v, want %q", err, want)
		}
	})

	t.Run("stage1_error_single_prefix_and_empty_double_prefix", func(t *testing.T) {
		for _, tc := range []struct {
			name    string
			chunks  []string
			wantErr string
		}{
			{
				name:    "single_prefix_split_reads",
				chunks:  []string{"[gce-netboot] ERROR: single ", "split error\n"},
				wantErr: "stage-1 static bootloader failed: single split error",
			},
			{
				name:    "empty_double_prefix",
				chunks:  []string{"[gce-netboot] ERROR: [gce-netboot] ERROR:\n"},
				wantErr: "stage-1 static bootloader failed",
			},
		} {
			t.Run(tc.name, func(t *testing.T) {
				ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
				defer cancel()

				serverConn, clientConn := net.Pipe()
				socket := &serial.SerialSocket{Conn: clientConn}
				writerDone := make(chan struct{})
				defer func() { <-writerDone }()
				defer socket.Close()
				defer serverConn.Close()

				go func() {
					defer close(writerDone)
					for _, ch := range tc.chunks {
						if _, err := io.WriteString(serverConn, ch); err != nil {
							return
						}
					}
				}()

				_, err := waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
					targetMarker: []byte(stage1HandoffPrefix + "0123456789abcdef"),
					readTimeout:  200 * time.Millisecond,
					wrapCtxErr:   wrapStage1CtxErr,
					wrapIOErr:    wrapStage1IOErr,
				})
				if err == nil || err.Error() != tc.wantErr {
					t.Fatalf("waitForSerialMarker() err = %v, want %q", err, tc.wantErr)
				}
			})
		}
	})

	t.Run("stage2_initial_leftover_straddling_keepTail_and_nudge", func(t *testing.T) {
		ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
		defer cancel()

		serverConn, clientConn := net.Pipe()
		socket := &serial.SerialSocket{Conn: clientConn}
		peerDone := make(chan struct{})
		defer func() { <-peerDone }()
		defer socket.Close()
		defer serverConn.Close()

		var nudgeErr error
		go func() {
			defer close(peerDone)
			buf := make([]byte, 2)
			if _, err := io.ReadFull(serverConn, buf); err != nil {
				nudgeErr = err
				return
			}
			if string(buf) != "\r\n" {
				nudgeErr = fmt.Errorf("nudge = %q, want %q", buf, "\r\n")
				return
			}
			_, _ = io.WriteString(serverConn, " ")
		}()

		initial := append(bytes.Repeat([]byte("z"), 40), '$')
		_, err := waitForSerialMarker(ctx, socket, serialMarkerWaitConfig{
			initial:       initial,
			targetMarker:  []byte("$ "),
			readTimeout:   200 * time.Millisecond,
			nudgeInterval: 50 * time.Millisecond,
			wrapCtxErr:    wrapStage1CtxErr,
			wrapIOErr:     wrapStage1IOErr,
		})
		if err != nil {
			t.Fatalf("waitForSerialMarker() failed: %v", err)
		}
		<-peerDone
		if nudgeErr != nil {
			t.Fatalf("peer error: %v", nudgeErr)
		}
	})
}
