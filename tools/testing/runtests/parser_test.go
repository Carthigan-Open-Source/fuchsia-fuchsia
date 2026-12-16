// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package runtests

import (
	"bytes"
	"context"
	"errors"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/google/go-cmp/cmp"

	"go.fuchsia.dev/fuchsia/tools/lib/jsonutil"
)

func TestRunTestParser(t *testing.T) {
	for _, tc := range []struct {
		name               string
		args               []string
		cancelBeforeStart  bool
		skipSummaryPath    bool
		wantErr            bool
		wantErrIs          error
		wantRetCode        int
		wantStdoutContains string
		wantParseCalled    bool
		wantCanceled       bool
		wantSummary        *TestResult
	}{
		{
			name:               "passing command mirrors stdout and writes summary",
			args:               []string{"sh", "-c", "echo 'hello test'"},
			wantRetCode:        0,
			wantStdoutContains: "hello test",
			wantParseCalled:    true,
			wantSummary: &TestResult{
				Cases:             []TestCaseResult{{CaseName: "hello test", Status: TestSuccess}},
				SetupSucceeded:    new(true),
				TeardownSucceeded: new(true),
				ExitCode:          new(0),
			},
		},
		{
			name:               "failing command propagates exit code and writes summary",
			args:               []string{"sh", "-c", "echo 'case1'; exit 42"},
			wantErr:            true,
			wantRetCode:        42,
			wantStdoutContains: "case1",
			wantParseCalled:    true,
			wantSummary: &TestResult{
				Cases:             []TestCaseResult{{CaseName: "case1", Status: TestSuccess}},
				SetupSucceeded:    new(true),
				TeardownSucceeded: new(false),
				ExitCode:          new(42),
			},
		},
		{
			name:              "pre-start cancellation skips child and reports canceledBeforeStart",
			cancelBeforeStart: true,
			wantErr:           true,
			wantErrIs:         context.Canceled,
			wantRetCode:       1,
			wantParseCalled:   true,
			wantCanceled:      true,
			wantSummary: &TestResult{
				Cases: []TestCaseResult{},
			},
		},
		{
			name:            "spawn failure sets canceledBeforeStart false and records setup failure",
			args:            []string{"/nonexistent/test/binary"},
			wantErr:         true,
			wantRetCode:     1,
			wantParseCalled: true,
			wantSummary: &TestResult{
				Cases:          []TestCaseResult{},
				SetupSucceeded: new(false),
			},
		},
		{
			name:            "empty summary path skips parse and file write",
			args:            []string{"sh", "-c", "exit 0"},
			skipSummaryPath: true,
			wantRetCode:     0,
			wantParseCalled: false,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			tmpDir := t.TempDir()
			summaryPath := ""
			if !tc.skipSummaryPath {
				summaryPath = filepath.Join(tmpDir, "summary.json")
			}

			ctx := t.Context()
			args := tc.args
			var markerPath string
			if tc.cancelBeforeStart {
				var cancel context.CancelFunc
				ctx, cancel = context.WithCancel(ctx)
				cancel()
				markerPath = filepath.Join(tmpDir, "ran")
				args = []string{"sh", "-c", "touch " + markerPath}
			}

			var stdout bytes.Buffer
			var parseCalled, gotCanceled bool
			retCode, err := RunTestParser(
				ctx,
				args,
				&stdout,
				summaryPath,
				func(captured []byte, runErr error, canceledBeforeStart bool) TestResult {
					parseCalled = true
					gotCanceled = canceledBeforeStart
					cases := []TestCaseResult{}
					if name := strings.TrimSpace(string(captured)); name != "" {
						cases = append(cases, TestCaseResult{CaseName: name, Status: TestSuccess})
					}
					r := TestResult{Cases: cases}
					if !canceledBeforeStart {
						r.SetLifecycleFromRunError(runErr, 1)
					}
					return r
				},
			)

			if tc.wantErrIs != nil {
				if !errors.Is(err, tc.wantErrIs) {
					t.Errorf("RunTestParser() error = %v, want %v", err, tc.wantErrIs)
				}
			} else if (err != nil) != tc.wantErr {
				t.Errorf("RunTestParser() error = %v, wantErr = %v", err, tc.wantErr)
			}
			if retCode != tc.wantRetCode {
				t.Errorf("retCode = %d, want %d", retCode, tc.wantRetCode)
			}
			if parseCalled != tc.wantParseCalled {
				t.Errorf("parseCalled = %v, want %v", parseCalled, tc.wantParseCalled)
			}
			if gotCanceled != tc.wantCanceled {
				t.Errorf("canceledBeforeStart = %v, want %v", gotCanceled, tc.wantCanceled)
			}
			if tc.wantStdoutContains != "" && !strings.Contains(stdout.String(), tc.wantStdoutContains) {
				t.Errorf("mirrored stdout %q missing %q", stdout.String(), tc.wantStdoutContains)
			}
			if markerPath != "" {
				if _, statErr := os.Stat(markerPath); !os.IsNotExist(statErr) {
					t.Errorf("child command should not have run when context was already canceled")
				}
			}

			if tc.wantSummary == nil {
				return
			}
			var got TestResult
			if err := jsonutil.ReadFromFile(summaryPath, &got); err != nil {
				t.Fatalf("ReadFromFile(%q) failed: %s", summaryPath, err)
			}
			if diff := cmp.Diff(got, *tc.wantSummary); diff != "" {
				t.Errorf("unexpected summary (-got +want):\n%s", diff)
			}
		})
	}
}

type triggerWriter struct {
	mu      sync.Mutex
	buf     bytes.Buffer
	trigger string
	once    sync.Once
	ready   chan struct{}
}

func (w *triggerWriter) Write(p []byte) (int, error) {
	w.mu.Lock()
	n, err := w.buf.Write(p)
	if strings.Contains(w.buf.String(), w.trigger) {
		w.once.Do(func() { close(w.ready) })
	}
	w.mu.Unlock()
	return n, err
}

func TestRunTestParserMidRunCancel(t *testing.T) {
	tmpDir := t.TempDir()
	summaryPath := filepath.Join(tmpDir, "summary.json")

	ctx, cancel := context.WithCancel(t.Context())
	defer cancel()

	stdout := &triggerWriter{
		trigger: "case1\n",
		ready:   make(chan struct{}),
	}
	go func() {
		<-stdout.ready
		cancel()
	}()

	var parseCalled, gotCanceled bool
	retCode, err := RunTestParser(
		ctx,
		[]string{"sh", "-c", "echo 'case1'; exec sleep 60"},
		stdout,
		summaryPath,
		func(captured []byte, runErr error, canceledBeforeStart bool) TestResult {
			parseCalled = true
			gotCanceled = canceledBeforeStart
			cases := []TestCaseResult{}
			if name := strings.TrimSpace(string(captured)); name != "" {
				cases = append(cases, TestCaseResult{CaseName: name, Status: TestSuccess})
			}
			r := TestResult{Cases: cases}
			if !canceledBeforeStart {
				r.SetLifecycleFromRunError(runErr, 1)
			}
			return r
		},
	)

	if !errors.Is(err, context.Canceled) {
		t.Errorf("RunTestParser() error = %v, want %v", err, context.Canceled)
	}
	if retCode != 1 {
		t.Errorf("retCode = %d, want 1", retCode)
	}
	if !parseCalled {
		t.Errorf("parseCalled = false, want true")
	}
	if gotCanceled {
		t.Errorf("canceledBeforeStart = true, want false")
	}

	var got TestResult
	if err := jsonutil.ReadFromFile(summaryPath, &got); err != nil {
		t.Fatalf("ReadFromFile(%q) failed: %s", summaryPath, err)
	}
	want := TestResult{
		Cases:             []TestCaseResult{{CaseName: "case1", Status: TestSuccess}},
		SetupSucceeded:    new(true),
		TeardownSucceeded: new(false),
	}
	if diff := cmp.Diff(got, want); diff != "" {
		t.Errorf("unexpected summary (-got +want):\n%s", diff)
	}
}
