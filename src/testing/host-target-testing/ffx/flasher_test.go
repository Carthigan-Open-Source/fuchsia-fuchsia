// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package ffx

import (
	"context"
	"crypto/rand"
	"crypto/rsa"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"golang.org/x/crypto/ssh"
)

// The easiest way to make a fake key is to just generate a real one.
func generatePublicKey(t *testing.T) ssh.PublicKey {
	privateKey, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		t.Fatal(err)
	}
	pub, err := ssh.NewPublicKey(&privateKey.PublicKey)
	if err != nil {
		t.Fatal(err)
	}
	return pub
}

func createAndRunFlasher(t *testing.T, setupFlasher func(t *testing.T, flasher *Flasher)) string {
	// createScript returns the path to a bash script that outputs its name and
	// all its arguments.
	ffxPath := filepath.Join(t.TempDir(), "ffx.sh")
	contents := "#!/bin/sh\necho \"$0 $@\"\n"
	if err := os.WriteFile(ffxPath, []byte(contents), 0o700); err != nil {
		t.Fatal(err)
	}

	ffxRunDir := NewRunDir(filepath.Join(t.TempDir(), "ffx-run-dir"))
	ffx, err := NewFFXTool(ffxPath, ffxRunDir)
	if err != nil {
		t.Fatal(err)
	}

	flasher := ffx.Flasher()
	flasher.SetManifest("dir/flash.json")
	setupFlasher(t, flasher)

	stdout, err := flasher.Flash(context.Background())
	if err != nil {
		t.Fatal(err)
	}

	return strings.Trim(strings.ReplaceAll(stdout, ffxPath, "ffx"), "\n")
}

func TestDefault(t *testing.T) {
	result := createAndRunFlasher(t, func(t *testing.T, flasher *Flasher) {})
	expected_result := "target flash --timeout-rate 1 --min-timeout-secs 600 --manifest dir/flash.json"
	if !strings.HasPrefix(result, "ffx") || !strings.HasSuffix(result, expected_result) {
		t.Fatalf("target flash result mismatched: %s", result)
	}
}

func TestSSHKeys(t *testing.T) {
	sshKey := generatePublicKey(t)
	result := createAndRunFlasher(t, func(t *testing.T, flasher *Flasher) {
		flasher.SetSSHPublicKey(sshKey)
	})
	segs := strings.Fields(result)
	result = strings.Join(segs[:len(segs)-3], " ")
	expected_result := "target flash --timeout-rate 1 --min-timeout-secs 600 --authorized-keys"
	if !strings.HasPrefix(result, "ffx") || !strings.HasSuffix(result, expected_result) {
		t.Fatalf("target flash result mismatched: %s", result)
	}
}

func TestDiscoveryTimeout(t *testing.T) {
	result := createAndRunFlasher(t, func(t *testing.T, flasher *Flasher) {
		flasher.SetDiscoveryTimeout(12000)
	})
	expected_result := "-c discovery.timeout=12000 target flash --timeout-rate 1 --min-timeout-secs 600 --manifest dir/flash.json"
	if !strings.HasPrefix(result, "ffx") || !strings.HasSuffix(result, expected_result) {
		t.Fatalf("target flash result mismatched: %s", result)
	}
}

func TestPreRetryCalledBetweenFailedAttempts(t *testing.T) {
	tmpDir := t.TempDir()
	attemptFile := filepath.Join(tmpDir, "attempts")
	ffxPath := filepath.Join(tmpDir, "ffx.sh")
	contents := `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "flash" ]; then
    count=0
    if [ -f "` + attemptFile + `" ]; then
      count=$(cat "` + attemptFile + `")
    fi
    count=$((count + 1))
    echo "$count" > "` + attemptFile + `"
    if [ "$count" -eq 1 ]; then
      echo "simulated flash stall" >&2
      exit 1
    fi
    echo "flash ok"
    exit 0
  fi
done
exit 0
`
	if err := os.WriteFile(ffxPath, []byte(contents), 0o700); err != nil {
		t.Fatal(err)
	}

	ffxRunDir := NewRunDir(filepath.Join(tmpDir, "ffx-run-dir"))
	ffxTool, err := NewFFXTool(ffxPath, ffxRunDir)
	if err != nil {
		t.Fatal(err)
	}

	preRetryCalls := 0
	flasher := ffxTool.Flasher()
	flasher.SetManifest("dir/flash.json")
	flasher.SetRetries(3)
	flasher.SetPreRetryFunc(func(ctx context.Context) error {
		preRetryCalls++
		return nil
	})

	if _, err := flasher.Flash(context.Background()); err != nil {
		t.Fatalf("Flash() failed: %v", err)
	}
	if preRetryCalls != 1 {
		t.Fatalf("preRetryCalls = %d, want 1", preRetryCalls)
	}
}

func TestFlashStopsRetryingOnContextCancel(t *testing.T) {
	tmpDir := t.TempDir()
	attemptFile := filepath.Join(tmpDir, "attempts")
	startedFile := filepath.Join(tmpDir, "started")
	ffxPath := filepath.Join(tmpDir, "ffx.sh")
	contents := `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "flash" ]; then
    count=0
    if [ -f "` + attemptFile + `" ]; then
      count=$(cat "` + attemptFile + `")
    fi
    count=$((count + 1))
    echo "$count" > "` + attemptFile + `"
    touch "` + startedFile + `"
    exec sleep 30
  fi
done
exit 0
`
	if err := os.WriteFile(ffxPath, []byte(contents), 0o700); err != nil {
		t.Fatal(err)
	}

	ffxRunDir := NewRunDir(filepath.Join(tmpDir, "ffx-run-dir"))
	ffxTool, err := NewFFXTool(ffxPath, ffxRunDir)
	if err != nil {
		t.Fatal(err)
	}

	preRetryCalls := 0
	flasher := ffxTool.Flasher()
	flasher.SetManifest("dir/flash.json")
	flasher.SetRetries(3)
	flasher.SetPreRetryFunc(func(ctx context.Context) error {
		preRetryCalls++
		return nil
	})

	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()

	done := make(chan error, 1)
	go func() {
		_, err := flasher.Flash(ctx)
		done <- err
	}()

	deadline := time.Now().Add(5 * time.Second)
	for {
		if _, err := os.Stat(startedFile); err == nil {
			break
		}
		if time.Now().After(deadline) {
			t.Fatal("timed out waiting for fake ffx flash to start")
		}
		time.Sleep(10 * time.Millisecond)
	}
	cancel()

	select {
	case err := <-done:
		if !errors.Is(err, context.Canceled) {
			t.Fatalf("Flash() err = %v, want context.Canceled", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for Flash() to exit after cancellation")
	}

	if preRetryCalls != 0 {
		t.Fatalf("preRetryCalls = %d, want 0", preRetryCalls)
	}
	attemptsBytes, err := os.ReadFile(attemptFile)
	if err != nil {
		t.Fatalf("failed to read attempt count: %v", err)
	}
	if got := strings.TrimSpace(string(attemptsBytes)); got != "1" {
		t.Fatalf("attempt count = %q, want %q", got, "1")
	}
}

func TestFlashExitsRetrySleepOnContextCancel(t *testing.T) {
	tmpDir := t.TempDir()
	attemptFile := filepath.Join(tmpDir, "attempts")
	ffxPath := filepath.Join(tmpDir, "ffx.sh")
	contents := `#!/bin/sh
for arg in "$@"; do
  if [ "$arg" = "flash" ]; then
    touch "` + attemptFile + `"
  fi
done
exit 0
`
	if err := os.WriteFile(ffxPath, []byte(contents), 0o700); err != nil {
		t.Fatal(err)
	}

	ffxRunDir := NewRunDir(filepath.Join(tmpDir, "ffx-run-dir"))
	ffxTool, err := NewFFXTool(ffxPath, ffxRunDir)
	if err != nil {
		t.Fatal(err)
	}

	flasher := ffxTool.Flasher()
	flasher.SetManifest("dir/flash.json")
	flasher.SetRetries(2)
	flasher.SetRetrySleep(time.Hour)

	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Millisecond)
	defer cancel()

	done := make(chan error, 1)
	go func() {
		_, err := flasher.Flash(ctx)
		done <- err
	}()

	select {
	case err := <-done:
		if !errors.Is(err, context.DeadlineExceeded) {
			t.Fatalf("Flash() err = %v, want context.DeadlineExceeded", err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("timed out waiting for Flash() to abort retrySleep")
	}

	if _, err := os.Stat(attemptFile); !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("expected flash not to run after retrySleep cancellation, stat err = %v", err)
	}
}
