// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"bytes"
	"io"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

func TestExecute(t *testing.T) {
	origTimeout := timeout
	origSuccess := successString
	origFailure := failureString
	t.Cleanup(func() {
		timeout = origTimeout
		successString = origSuccess
		failureString = origFailure
	})

	t.Run("matches success string and mirrors serial output", func(t *testing.T) {
		timeout = 5 * time.Second
		successString = "BOOT_TEST_SUCCESS"
		failureString = "FAILED TEST"

		serialPath := filepath.Join(t.TempDir(), "serial_log.txt")
		content := "[00001.000] [ RUN      ] BootSuite.Pass\n[00001.002] [       OK ] BootSuite.Pass (2 ms)\nBOOT_TEST_SUCCESS\n"
		if err := os.WriteFile(serialPath, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}

		var out bytes.Buffer
		if err := execute(t.Context(), serialPath, &out); err != nil {
			t.Fatalf("execute() unexpected error: %s", err)
		}
		if out.String() != content {
			t.Errorf("mirrored output = %q, want %q", out.String(), content)
		}
	})

	t.Run("matches failure string and mirrors serial output", func(t *testing.T) {
		timeout = 5 * time.Second
		successString = "BOOT_TEST_SUCCESS"
		failureString = "FAILED TEST"

		serialPath := filepath.Join(t.TempDir(), "serial_log.txt")
		content := "[00001.000] [ RUN      ] BootSuite.Fail\n[00001.002] [  FAILED  ] BootSuite.Fail (2 ms)\nFAILED TEST\n"
		if err := os.WriteFile(serialPath, []byte(content), 0o600); err != nil {
			t.Fatal(err)
		}

		var out bytes.Buffer
		err := execute(t.Context(), serialPath, &out)
		if err == nil {
			t.Fatalf("execute() returned nil, want failure string error")
		}
		if !strings.Contains(err.Error(), "failure string found") {
			t.Fatalf("execute() error = %s, want failure string error", err)
		}
		if out.String() != content {
			t.Errorf("mirrored output = %q, want %q", out.String(), content)
		}
	})

	t.Run("times out when neither string appears", func(t *testing.T) {
		timeout = 150 * time.Millisecond
		successString = "BOOT_TEST_SUCCESS"
		failureString = "FAILED TEST"

		serialPath := filepath.Join(t.TempDir(), "serial_log.txt")
		if err := os.WriteFile(serialPath, []byte("still booting...\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		var out, logBuf bytes.Buffer
		log := logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, "seriallistener ")
		ctx := logger.WithLogger(t.Context(), log)
		err := execute(ctx, serialPath, &out)
		if err == nil {
			t.Fatalf("execute() returned nil, want timeout error")
		}
		if !strings.Contains(err.Error(), "timed out") {
			t.Fatalf("execute() error = %s, want timeout error", err)
		}
		if !strings.Contains(logBuf.String(), "last") {
			t.Errorf("log output %q missing timeout summary", logBuf.String())
		}
	})

	t.Run("stops ticker goroutine before returning", func(t *testing.T) {
		timeout = 100 * time.Millisecond
		successString = "BOOT_TEST_SUCCESS"
		failureString = "FAILED TEST"

		serialPath := filepath.Join(t.TempDir(), "serial_log.txt")
		if err := os.WriteFile(serialPath, []byte("BOOT_TEST_SUCCESS\n"), 0o600); err != nil {
			t.Fatal(err)
		}

		// Warm up once before measuring goroutine count.
		if err := execute(t.Context(), serialPath, io.Discard); err != nil {
			t.Fatalf("warmup execute() unexpected error: %s", err)
		}

		const iterations = 20
		before := runtime.NumGoroutine()
		for range iterations {
			var logBuf bytes.Buffer
			log := logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &logBuf, &logBuf, "seriallistener ")
			ctx := logger.WithLogger(t.Context(), log)
			if err := execute(ctx, serialPath, io.Discard); err != nil {
				t.Fatalf("execute() unexpected error: %s", err)
			}
			_ = logBuf.String()
		}
		// wg.Done() runs just before runtime.goexit decrements the runtime's
		// goroutine counter, so poll briefly for teardown to finish.
		deadline := time.Now().Add(time.Second)
		for runtime.NumGoroutine() > before && time.Now().Before(deadline) {
			runtime.Gosched()
			time.Sleep(10 * time.Millisecond)
		}
		if got := runtime.NumGoroutine(); got > before {
			t.Errorf("goroutine count = %d, want <= %d after %d execute() calls", got, before, iterations)
		}
	})
}
