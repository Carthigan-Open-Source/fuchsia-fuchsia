// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package tefmocheck

import (
	"fmt"
	"path"

	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

type taskCheck struct {
	baseCheck
	swarmingSummary *SwarmingTaskSummary
}

func (c *taskCheck) DebugText() string {
	return debugTextForSwarmingSummary(c.swarmingSummary)
}

// taskStateCheck checks if the swarming task is in State.
type taskStateCheck struct {
	taskCheck
	State    string
	category runtests.FailureCategory
}

func (c *taskStateCheck) Check(to *TestingOutputs) bool {
	c.swarmingSummary = to.SwarmingSummary
	return to.SwarmingSummary.Results.State == c.State
}

func (c *taskStateCheck) Name() string {
	return path.Join("task_state", c.State)
}

func (c *taskStateCheck) IsInfraFailure() bool {
	return c.category == runtests.CategoryInfra
}

func (c *taskStateCheck) Category() runtests.FailureCategory {
	return c.category
}

// taskFailureCheck checks if the swarming task failed.
type taskFailureCheck struct {
	taskCheck
}

func (c *taskFailureCheck) Check(to *TestingOutputs) bool {
	c.swarmingSummary = to.SwarmingSummary
	return to.SwarmingSummary.Results.State == "COMPLETED" && to.SwarmingSummary.Results.Failure
}

func (c *taskFailureCheck) Name() string {
	return "task_failure"
}

func (c *taskFailureCheck) Category() runtests.FailureCategory {
	return runtests.CategoryInfraOrSystem
}

// taskInternalFailureCheck checks if the swarming task internally failed.
type taskInternalFailureCheck struct {
	taskCheck
}

func (c *taskInternalFailureCheck) Check(to *TestingOutputs) bool {
	c.swarmingSummary = to.SwarmingSummary
	return to.SwarmingSummary.Results.State == "COMPLETED" && to.SwarmingSummary.Results.InternalFailure
}

func (c *taskInternalFailureCheck) Name() string {
	return "task_internal_failure"
}

func (c *taskInternalFailureCheck) Category() runtests.FailureCategory {
	return runtests.CategoryInfra
}

func (c *taskInternalFailureCheck) IsInfraFailure() bool {
	return true
}
func debugTextForSwarmingSummary(swarmingSummary *SwarmingTaskSummary) string {
	ret := fmt.Sprintf("Swarming task state: %s.", swarmingSummary.Results.State)
	if swarmingSummary.Results.Failure {
		ret += "\nTask failure."
	}
	if swarmingSummary.Results.InternalFailure {
		ret += "\nTask internal failure."
	}
	return fmt.Sprintf(`%s
The task's log is in %s.
The task URL is %s.
The task ran on bot %s.`,
		ret, swarmingOutputType, swarmingSummary.TaskURL(), swarmingSummary.BotURL())
}

// TaskStateChecks contains checks to cover every possible state.
// A task can only be in one state, so their relative order doesn't matter.
var TaskStateChecks []FailureModeCheck = []FailureModeCheck{
	// Covers state == COMPLETED.
	&taskInternalFailureCheck{},
	&taskFailureCheck{},
	// All other states. Non-COMPLETED states other than TIMED_OUT indicate a
	// Swarming, recipe, or external cancellation/orchestration issue rather than
	// a product or test bug, so they are categorized as infra failures.
	&taskStateCheck{State: "BOT_DIED", category: runtests.CategoryInfra},
	&taskStateCheck{State: "CANCELED", category: runtests.CategoryInfra},
	&taskStateCheck{State: "CLIENT_ERROR", category: runtests.CategoryInfra},
	&taskStateCheck{State: "EXPIRED", category: runtests.CategoryInfra},
	&taskStateCheck{State: "INVALID", category: runtests.CategoryInfra},
	&taskStateCheck{State: "KILLED", category: runtests.CategoryInfra},
	&taskStateCheck{State: "NO_RESOURCE", category: runtests.CategoryInfra},
	&taskStateCheck{State: "PENDING", category: runtests.CategoryInfra},
	&taskStateCheck{State: "RUNNING", category: runtests.CategoryInfra},
	&taskStateCheck{State: "TIMED_OUT", category: runtests.CategoryInfraOrSystem},
}
