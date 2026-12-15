// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package botanist

import (
	"context"
	"errors"

	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

// Stage represents an execution step bound to a canonical lifecycle phase.
// If Run is nil, the stage is a no-op and does not log completion.
type Stage struct {
	// Phase is the canonical lifecycle phase for this stage.
	Phase Phase

	// Skip returns a non-empty reason if this stage should be skipped.
	Skip func() string

	// Run executes the stage logic against the session.
	Run func(ctx context.Context, s *Session) error
}

// RunStages runs stages sequentially against the session.
// It guarantees:
//   - Stage execution context is canceled and Session.Teardown() is called when
//     execution completes (success or failure).
//   - Progression milestones ("INFO: phase completed: <phase>") are logged on
//     success for valid phases.
//   - Skip markers ("INFO: phase skipped: <phase> (reason: <reason>)") are
//     logged on skip for valid phases.
//   - Any raw error returned by a stage is wrapped with
//     NewPhaseError(stage.Phase, err).
//   - Pre-existing valid *PhaseErrors (such as granular sub-phase attributions)
//     are preserved via NewPhaseError.
func RunStages(ctx context.Context, s *Session, stages []Stage) error {
	if s == nil {
		return errors.New("pipeline session cannot be nil")
	}

	ctx, cancel := context.WithCancel(ctx)
	defer func() {
		// Cancel the stage context before Teardown so background routines
		// (such as target watchers) treat shutdown as intentional. Teardown
		// cleanups derive their own logger-backed contexts and are unaffected.
		cancel()
		s.Teardown()
	}()

	for _, stage := range stages {
		phase := stage.Phase
		if stage.Skip != nil {
			if reason := stage.Skip(); reason != "" {
				if phase.IsValid() && ctx.Err() == nil {
					logger.Infof(ctx, "INFO: phase skipped: %s (reason: %s)", phase, reason)
				}
				continue
			}
		}

		if err := ctx.Err(); err != nil {
			return NewPhaseError(phase, err)
		}

		if stage.Run == nil {
			continue
		}

		if err := stage.Run(ctx, s); err != nil {
			return NewPhaseError(phase, err)
		}

		if err := ctx.Err(); err != nil {
			return NewPhaseError(phase, err)
		}

		if phase.IsValid() {
			logger.Infof(ctx, "INFO: phase completed: %s", phase)
		}
	}

	return ctx.Err()
}
