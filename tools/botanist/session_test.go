// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package botanist

import (
	"slices"
	"sync"
	"testing"
)

func TestSessionTeardownLIFO(t *testing.T) {
	s := NewSession()
	var order []int

	s.Cleanup(func() {
		order = append(order, 1)
	})
	s.Cleanup(func() {
		order = append(order, 2)
	})
	s.Cleanup(func() {
		order = append(order, 3)
	})

	s.Teardown()

	want := []int{3, 2, 1}
	if !slices.Equal(order, want) {
		t.Errorf("Teardown order = %v, want LIFO %v", order, want)
	}

	// Verify idempotency (subsequent call does nothing).
	s.Teardown()
	if !slices.Equal(order, want) {
		t.Errorf("second Teardown mutated order: %v", order)
	}
}

func TestSessionTeardownPanicStillRunsRemainingCleanups(t *testing.T) {
	s := NewSession()
	var order []int

	s.Cleanup(func() {
		order = append(order, 1)
	})
	s.Cleanup(func() {
		order = append(order, 2)
		panic("cleanup 2 failed")
	})
	s.Cleanup(func() {
		order = append(order, 3)
	})

	defer func() {
		if r := recover(); r == nil {
			t.Errorf("expected panic from cleanup 2 to propagate")
		}
		want := []int{3, 2, 1}
		if !slices.Equal(order, want) {
			t.Errorf("Teardown order on panic = %v, want %v", order, want)
		}
	}()

	s.Teardown()
}

func TestSessionCleanupNil(t *testing.T) {
	s := NewSession()
	s.Cleanup(nil) // should not panic
	s.Teardown()
}

func TestSessionNilReceiver(t *testing.T) {
	var s *Session
	s.Cleanup(func() {}) // should not panic
	s.Teardown()         // should not panic
}

func TestSessionTeardownNestedCleanup(t *testing.T) {
	s := NewSession()
	var order []int

	s.Cleanup(func() {
		order = append(order, 1)
	})
	s.Cleanup(func() {
		order = append(order, 2)
		s.Cleanup(func() {
			order = append(order, 3)
		})
	})

	s.Teardown()

	want := []int{2, 1, 3}
	if !slices.Equal(order, want) {
		t.Errorf("Teardown order with nested Cleanup = %v, want %v", order, want)
	}

	// Verify subsequent Teardown does nothing.
	s.Teardown()
	if !slices.Equal(order, want) {
		t.Errorf("second Teardown mutated order: %v", order)
	}
}

func TestSessionTeardownConcurrentWaits(t *testing.T) {
	s := NewSession()
	started := make(chan struct{})
	release := make(chan struct{})
	var finished bool

	s.Cleanup(func() {
		close(started)
		<-release
		finished = true
	})

	var wg sync.WaitGroup
	wg.Add(1)
	go func() {
		defer wg.Done()
		s.Teardown()
	}()

	<-started

	secondDone := make(chan struct{})
	wg.Add(1)
	go func() {
		defer wg.Done()
		s.Teardown()
		if !finished {
			t.Errorf("concurrent Teardown returned before cleanup finished")
		}
		close(secondDone)
	}()

	select {
	case <-secondDone:
		t.Fatal("concurrent Teardown returned before first Teardown completed")
	default:
	}

	close(release)
	wg.Wait()
}
