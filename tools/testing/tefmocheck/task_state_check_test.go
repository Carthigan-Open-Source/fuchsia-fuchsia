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
	want := map[string]struct {
		category     runtests.FailureCategory
		infraFailure bool
	}{
		"task_internal_failure":   {category: runtests.CategoryInfra, infraFailure: true},
		"task_failure":            {category: runtests.CategoryInfraOrSystem, infraFailure: false},
		"task_state/BOT_DIED":     {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/CANCELED":     {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/CLIENT_ERROR": {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/EXPIRED":      {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/INVALID":      {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/KILLED":       {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/NO_RESOURCE":  {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/PENDING":      {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/RUNNING":      {category: runtests.CategoryInfra, infraFailure: true},
		"task_state/TIMED_OUT":    {category: runtests.CategoryInfraOrSystem, infraFailure: false},
	}
	for _, check := range TaskStateChecks {
		expected, ok := want[check.Name()]
		if !ok {
			t.Errorf("unexpected check %q in TaskStateChecks", check.Name())
			continue
		}
		if got := check.Category(); got != expected.category {
			t.Errorf("%s Category() = %q, want %q", check.Name(), got, expected.category)
		}
		if got := check.IsInfraFailure(); got != expected.infraFailure {
			t.Errorf("%s IsInfraFailure() = %v, want %v", check.Name(), got, expected.infraFailure)
		}
	}
}
