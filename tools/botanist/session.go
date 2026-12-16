// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package botanist

import (
	"sync"
)

// Session manages cleanup callbacks across pipeline stages and guarantees LIFO teardown.
type Session struct {
	teardownMu sync.Mutex
	mu         sync.Mutex
	cleanups   []func()
}

// NewSession creates a new empty Session.
func NewSession() *Session {
	return &Session{}
}

// Cleanup registers a function to be executed during pipeline teardown in LIFO (reverse) order.
// This matches the standard Go testing.TB.Cleanup convention.
// If s or fn is nil, it is a no-op.
func (s *Session) Cleanup(fn func()) {
	if s == nil || fn == nil {
		return
	}
	s.mu.Lock()
	defer s.mu.Unlock()
	s.cleanups = append(s.cleanups, fn)
}

// Teardown executes all registered cleanup functions in LIFO (reverse) order,
// including any cleanups registered from within a cleanup callback.
// Concurrent callers block until the active teardown finishes.
// It is idempotent and safe to call multiple times; subsequent calls or a nil receiver do nothing.
func (s *Session) Teardown() {
	if s == nil {
		return
	}
	s.teardownMu.Lock()
	defer s.teardownMu.Unlock()

	// Loop to drain any cleanups registered by a cleanup callback.
	for {
		s.mu.Lock()
		cleanups := s.cleanups
		s.cleanups = nil
		s.mu.Unlock()
		if len(cleanups) == 0 {
			return
		}
		runCleanupsLIFO(cleanups)
	}
}

// runCleanupsLIFO uses defer in its own frame so each batch runs immediately
// in LIFO order and a panic in one cleanup still runs the rest.
func runCleanupsLIFO(cleanups []func()) {
	for _, fn := range cleanups {
		defer fn()
	}
}
