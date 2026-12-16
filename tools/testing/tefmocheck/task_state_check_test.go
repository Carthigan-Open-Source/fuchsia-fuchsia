// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"testing"

	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

func TestTaskStateCheck(t *testing.T) {
	const stateName = "STATE_NAME"
	c := taskStateCheck{State: stateName}
	gotName := c.Name()
	wantName := "task_state/" + stateName
	if gotName != wantName {
		t.Errorf("c.Name() returned %q, want %q", gotName, wantName)
	}
	shouldMatch := TestingOutputs{
		SwarmingSummary: &SwarmingTaskSummary{
			Results: &SwarmingRpcsTaskResult{
				State: stateName,
			},
		},
	}
	if !c.Check(&shouldMatch) {
		t.Errorf("c.Check(%q) returned false, expected true", stateName)
	}
	shouldNotMatch := TestingOutputs{
		SwarmingSummary: &SwarmingTaskSummary{
			Results: &SwarmingRpcsTaskResult{
				State: "NOT_" + stateName,
			},
		},
	}
	if c.Check(&shouldNotMatch) {
		t.Errorf("c.Check(%q) returned true, expected false", "NOT_"+stateName)
	}
	if len(c.DebugText()) == 0 {
		t.Error("c.DebugText() returned empty string")
	}
}

func TestTaskStateChecksCategory(t *testing.T) {
	want := map[string]runtests.FailureCategory{
		"task_internal_failure":   runtests.CategoryInfra,
		"task_failure":            runtests.CategoryInfraOrSystem,
		"task_state/BOT_DIED":     runtests.CategoryInfra,
		"task_state/CANCELED":     runtests.CategoryInfra,
		"task_state/CLIENT_ERROR": runtests.CategoryInfra,
		"task_state/EXPIRED":      runtests.CategoryInfra,
		"task_state/INVALID":      runtests.CategoryInfra,
		"task_state/KILLED":       runtests.CategoryInfra,
		"task_state/NO_RESOURCE":  runtests.CategoryInfra,
		"task_state/PENDING":      runtests.CategoryInfra,
		"task_state/RUNNING":      runtests.CategoryInfra,
		"task_state/TIMED_OUT":    runtests.CategoryInfraOrSystem,
	}
	for _, check := range TaskStateChecks {
		expected, ok := want[check.Name()]
		if !ok {
			t.Errorf("unexpected check %q in TaskStateChecks", check.Name())
			continue
		}
		if got := check.Category(); got != expected {
			t.Errorf("%s Category() = %q, want %q", check.Name(), got, expected)
		}
	}
}
