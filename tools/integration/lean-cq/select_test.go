// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package leancq

import (
	"context"
	"testing"
)

func TestSelect(t *testing.T) {
	res, err := Select(context.Background())
	if err != nil {
		t.Fatalf("Select() returned unexpected error: %v", err)
	}
	if res == nil {
		t.Fatal("Select() returned nil Result")
	}
}
