// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package botanist

import (
	"bytes"
	"context"
	"errors"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/lib/color"
	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

func newTestLoggerContext(t *testing.T) (context.Context, *bytes.Buffer) {
	t.Helper()
	var buf bytes.Buffer
	l := logger.NewLogger(logger.DebugLevel, color.NewColor(color.ColorNever), &buf, &buf, "botanist ")
	return logger.WithLogger(t.Context(), l), &buf
}

func TestRunStagesSuccessfulExecution(t *testing.T) {
	ctx, logBuf := newTestLoggerContext(t)
	session := NewSession()

	var executed []string
	var teardownCalled bool
	var capturedStageCtx context.Context
	session.Cleanup(func() {
		teardownCalled = true
		if capturedStageCtx == nil {
			t.Error("capturedStageCtx = nil, want non-nil before teardown runs")
		} else if capturedStageCtx.Err() == nil {
			t.Errorf("capturedStageCtx.Err() = %v, want non-nil before teardown runs", capturedStageCtx.Err())
		}
	})

	stages := []Stage{
		{
			Phase: PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *Session) error {
				capturedStageCtx = stageCtx
				executed = append(executed, "env")
				return nil
			},
		},
		{
			Phase: PhaseTargetBoot,
			Run: func(_ context.Context, _ *Session) error {
				executed = append(executed, "boot")
				return nil
			},
		},
	}

	if err := RunStages(ctx, session, stages); err != nil {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want nil", err)
	}

	if len(executed) != 2 || executed[0] != "env" || executed[1] != "boot" {
		t.Errorf("executed stages = %v, want ['env', 'boot']", executed)
	}
	if !teardownCalled {
		t.Errorf("teardownCalled = %t, want true on pipeline exit", teardownCalled)
	}

	logs := logBuf.String()
	wantCompleted1 := "botanist INFO: phase completed: environment_and_tools"
	wantCompleted2 := "botanist INFO: phase completed: target_boot"
	if !strings.Contains(logs, wantCompleted1) {
		t.Errorf("logs missing %q; got:\n%s", wantCompleted1, logs)
	}
	if !strings.Contains(logs, wantCompleted2) {
		t.Errorf("logs missing %q; got:\n%s", wantCompleted2, logs)
	}
}

func TestRunStagesSkipStage(t *testing.T) {
	ctx, logBuf := newTestLoggerContext(t)
	session := NewSession()

	var executed []string
	stages := []Stage{
		{
			Phase: PhaseTargetProvisioning,
			Skip: func() string {
				return "emulator targets do not perform hardware flashing"
			},
			Run: func(_ context.Context, _ *Session) error {
				executed = append(executed, "provision")
				return nil
			},
		},
		{
			Phase: PhaseTargetBoot,
			Run: func(_ context.Context, _ *Session) error {
				executed = append(executed, "boot")
				return nil
			},
		},
	}

	if err := RunStages(ctx, session, stages); err != nil {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want nil", err)
	}

	if len(executed) != 1 || executed[0] != "boot" {
		t.Errorf("executed stages = %v, want ['boot']", executed)
	}

	logs := logBuf.String()
	wantSkipped := "botanist INFO: phase skipped: target_provisioning (reason: emulator targets do not perform hardware flashing)"
	if !strings.Contains(logs, wantSkipped) {
		t.Errorf("logs missing %q; got:\n%s", wantSkipped, logs)
	}
	if strings.Contains(logs, "phase completed: target_provisioning") {
		t.Errorf("logs unexpectedly contained completed marker for skipped phase:\n%s", logs)
	}
	if !strings.Contains(logs, "phase completed: target_boot") {
		t.Errorf("logs missing completed marker for unskipped phase:\n%s", logs)
	}
}

func TestRunStagesAutomaticErrorWrapping(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	session := NewSession()

	stages := []Stage{
		{
			Phase: PhaseTargetConnectivity,
			Run: func(_ context.Context, _ *Session) error {
				// Engineer returns a raw stdlib error without NewPhaseError!
				return errors.New("connection refused")
			},
		},
	}

	err := RunStages(ctx, session, stages)
	if err == nil {
		t.Fatal("RunStages(ctx, session, stages) = nil, want *PhaseError")
	}

	var pErr *PhaseError
	if !errors.As(err, &pErr) {
		t.Fatalf("RunStages(ctx, session, stages) = %v (%T), want *PhaseError", err, err)
	}
	if got := pErr.Phase(); got != PhaseTargetConnectivity {
		t.Errorf("pErr.Phase() = %v, want %v", got, PhaseTargetConnectivity)
	}
}

func TestRunStagesPreservesSubPhase(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	session := NewSession()

	stages := []Stage{
		{
			Phase: PhaseTargetBoot,
			Run: func(_ context.Context, _ *Session) error {
				// Step inside boot stage specifically experienced provisioning failure.
				return NewPhaseError(PhaseTargetProvisioning, errors.New("flashing failed"))
			},
		},
	}

	err := RunStages(ctx, session, stages)
	if err == nil {
		t.Fatal("RunStages(ctx, session, stages) = nil, want *PhaseError")
	}

	var pErr *PhaseError
	if !errors.As(err, &pErr) {
		t.Fatalf("RunStages(ctx, session, stages) = %v (%T), want *PhaseError", err, err)
	}
	if got := pErr.Phase(); got != PhaseTargetProvisioning {
		t.Errorf("pErr.Phase() = %v, want %v (granular sub-phase)", got, PhaseTargetProvisioning)
	}
}

func TestRunStagesUnknownPhaseLeavesErrorUntagged(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	session := NewSession()

	baseErr := errors.New("unclassified stage error")
	stages := []Stage{
		{
			Phase: PhaseUnknown,
			Run: func(_ context.Context, _ *Session) error {
				return baseErr
			},
		},
	}

	err := RunStages(ctx, session, stages)
	if err != baseErr {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want %v", err, baseErr)
	}

	var pErr *PhaseError
	if errors.As(err, &pErr) {
		t.Errorf("errors.As(err, &pErr) = true (%v), want false for PhaseUnknown", pErr)
	}

	// Verify PhaseUnknown stages suppress phase completed/skipped logs.
	ctx2, logBuf := newTestLoggerContext(t)
	stages2 := []Stage{
		{
			Phase: PhaseUnknown,
			Run:   func(_ context.Context, _ *Session) error { return nil },
		},
		{
			Phase: PhaseUnknown,
			Skip:  func() string { return "ignored" },
		},
	}
	if err := RunStages(ctx2, NewSession(), stages2); err != nil {
		t.Fatalf("RunStages(ctx2, session, stages2) = %v, want nil", err)
	}
	if logs := logBuf.String(); strings.Contains(logs, "phase completed") || strings.Contains(logs, "phase skipped") {
		t.Errorf("RunStages logs = %q, want no phase completed/skipped logs", logs)
	}
}

func TestRunStagesWrapsDeadlineExceededWithRunningPhase(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	session := NewSession()

	stages := []Stage{
		{
			Phase: PhaseTestExecution,
			Run: func(_ context.Context, _ *Session) error {
				return context.DeadlineExceeded
			},
		},
	}

	err := RunStages(ctx, session, stages)
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want %v", err, context.DeadlineExceeded)
	}

	var pErr *PhaseError
	if !errors.As(err, &pErr) {
		t.Fatalf("RunStages(ctx, session, stages) = %v (%T), want *PhaseError", err, err)
	}
	if got := pErr.Phase(); got != PhaseTestExecution {
		t.Errorf("pErr.Phase() = %v, want %v", got, PhaseTestExecution)
	}
}

func TestRunStagesTeardownOnError(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	session := NewSession()

	var teardownCalled bool
	var capturedStageCtx context.Context
	session.Cleanup(func() {
		teardownCalled = true
		if capturedStageCtx == nil {
			t.Error("capturedStageCtx = nil, want non-nil before teardown runs")
		} else if capturedStageCtx.Err() == nil {
			t.Errorf("capturedStageCtx.Err() = %v, want non-nil before teardown runs", capturedStageCtx.Err())
		}
	})

	stages := []Stage{
		{
			Phase: PhaseEnvironmentAndTools,
			Run: func(stageCtx context.Context, _ *Session) error {
				capturedStageCtx = stageCtx
				return errors.New("boom")
			},
		},
	}

	if err := RunStages(ctx, session, stages); err == nil {
		t.Fatal("RunStages(ctx, session, stages) = nil, want non-nil error")
	}
	if !teardownCalled {
		t.Errorf("teardownCalled = %t, want true when stage fails", teardownCalled)
	}
}

func TestRunStagesContextCanceledDuringStageReturningNil(t *testing.T) {
	baseCtx, logBuf := newTestLoggerContext(t)
	ctx, cancel := context.WithCancel(baseCtx)
	defer cancel()
	session := NewSession()

	secondStageCalled := false
	stages := []Stage{
		{
			Phase: PhaseEnvironmentAndTools,
			Run: func(_ context.Context, _ *Session) error {
				cancel()
				return nil
			},
		},
		{
			Phase: PhaseTargetProvisioning,
			Skip: func() string {
				return "should not evaluate skip after ctx cancel"
			},
		},
		{
			Phase: PhaseTargetBoot,
			Run: func(_ context.Context, _ *Session) error {
				secondStageCalled = true
				return nil
			},
		},
	}

	err := RunStages(ctx, session, stages)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want %v", err, context.Canceled)
	}
	var pErr *PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != PhaseEnvironmentAndTools {
		t.Errorf("RunStages(ctx, session, stages) = %v, want *PhaseError(%v)", err, PhaseEnvironmentAndTools)
	}
	if secondStageCalled {
		t.Errorf("secondStageCalled = %t, want false after context cancellation", secondStageCalled)
	}
	logs := logBuf.String()
	if strings.Contains(logs, "phase completed") {
		t.Errorf("RunStages logs = %q, want no phase completed log after cancel", logs)
	}
	if strings.Contains(logs, "phase skipped") {
		t.Errorf("RunStages logs = %q, want no phase skipped log after cancel", logs)
	}
}

func TestRunStagesNilSessionReturnsError(t *testing.T) {
	ctx, _ := newTestLoggerContext(t)
	called := false
	stages := []Stage{
		{
			Phase: PhaseEnvironmentAndTools,
			Run: func(_ context.Context, _ *Session) error {
				called = true
				return nil
			},
		},
	}

	if err := RunStages(ctx, nil, stages); err == nil {
		t.Fatal("RunStages(ctx, nil, stages) = nil, want non-nil error")
	}
	if called {
		t.Errorf("stage.Run called = %t, want false when session is nil", called)
	}
}

func TestRunStagesNilRun(t *testing.T) {
	ctx, logBuf := newTestLoggerContext(t)
	session := NewSession()

	var executed []string
	stages := []Stage{
		{
			Phase: PhaseTargetProvisioning,
			Run:   nil,
		},
		{
			Phase: PhaseTargetBoot,
			Run: func(_ context.Context, _ *Session) error {
				executed = append(executed, "boot")
				return nil
			},
		},
	}

	if err := RunStages(ctx, session, stages); err != nil {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want nil", err)
	}
	if len(executed) != 1 || executed[0] != "boot" {
		t.Errorf("executed stages = %v, want ['boot']", executed)
	}

	logs := logBuf.String()
	if strings.Contains(logs, "phase completed: target_provisioning") {
		t.Errorf("RunStages logs = %q, want no completed log for deferred stage", logs)
	}
	if !strings.Contains(logs, "phase completed: target_boot") {
		t.Errorf("RunStages logs = %q, want completed marker for target_boot", logs)
	}
}

func TestRunStagesCanceledContextSkipsInapplicableStages(t *testing.T) {
	baseCtx, logBuf := newTestLoggerContext(t)
	ctx, cancel := context.WithCancel(baseCtx)
	cancel()

	stages := []Stage{
		{
			Phase: PhaseEnvironmentAndTools,
			Skip:  func() string { return "skip-setup" },
			Run: func(_ context.Context, _ *Session) error {
				t.Error("skipped stage Run called")
				return nil
			},
		},
		{
			Phase: PhaseTestExecution,
			Run: func(_ context.Context, _ *Session) error {
				t.Error("Run called with canceled context")
				return nil
			},
		},
	}

	err := RunStages(ctx, NewSession(), stages)
	if !errors.Is(err, context.Canceled) {
		t.Fatalf("RunStages(ctx, session, stages) = %v, want %v", err, context.Canceled)
	}
	var pErr *PhaseError
	if !errors.As(err, &pErr) || pErr.Phase() != PhaseTestExecution {
		t.Errorf("RunStages(ctx, session, stages) = %v, want *PhaseError(%v)", err, PhaseTestExecution)
	}
	if logs := logBuf.String(); strings.Contains(logs, "phase skipped") {
		t.Errorf("RunStages logs = %q, want no phase skipped log after cancel", logs)
	}
}
