// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package leancq

import (
	"context"

	"go.fuchsia.dev/fuchsia/tools/lib/logger"
)

// Result holds the builders and tests selected for a change.
type Result struct {
	Builders []string `json:"builders"`
	Tests    []string `json:"tests"`
}

// Select computes the builders and tests to run.
// Currently a skeleton returning an empty Result.
func Select(ctx context.Context) (*Result, error) {
	logger.Debugf(ctx, "running lean-cq skeleton")
	return &Result{
		Builders: []string{},
		Tests:    []string{},
	}, nil
}
