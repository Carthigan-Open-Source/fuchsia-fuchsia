// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package report

import (
	"bytes"
	"context"
	"log"
	"strings"
	"testing"
	"time"

	"go.fuchsia.dev/fuchsia/tools/check-licenses/metrics"
	"go.fuchsia.dev/fuchsia/tools/check-licenses/pipeline"
)

func TestSummaryMetricsPrinter_Run(t *testing.T) {
	tempDir := t.TempDir()
	printer := NewSummaryMetricsPrinter(tempDir, time.Now())

	projects := []*pipeline.Project{
		{
			RootPath: tempDir,
			Files: []pipeline.FileInfo{
				{Path: "foo.cc"},
			},
			ClassifiedFiles: []pipeline.ClassifiedFile{
				{Path: "foo.cc", IsLicenseFile: true},
			},
		},
	}

	if err := printer.Run(context.Background(), projects, nil); err != nil {
		t.Errorf("Expected nil error from SummaryMetricsPrinter.Run, got %v", err)
	}
}

func TestMetricsRenderer_DoesNotDoubleCountSharedCheckNames(t *testing.T) {
	const checkName = "TestUniqueCheck_NoDoubleCount"
	if err := metrics.ValidationErrors.Inc(checkName); err != nil {
		t.Fatal(err)
	}
	if err := metrics.ValidationErrors.Inc(checkName); err != nil {
		t.Fatal(err)
	}
	if err := metrics.AllowlistHits.Inc(checkName); err != nil {
		t.Fatal(err)
	}

	var buf bytes.Buffer
	origOut := log.Writer()
	log.SetOutput(&buf)
	defer log.SetOutput(origOut)

	renderer := NewMetricsRenderer("")
	errs := []pipeline.ComplianceError{
		{CheckName: checkName},
		{CheckName: checkName},
	}
	if err := renderer.Run(context.Background(), nil, errs); err != nil {
		t.Fatalf("MetricsRenderer.Run failed: %v", err)
	}
	want := "Validation Errors:         2 (1 Hidden by Allowlist)"
	if !strings.Contains(buf.String(), want) {
		t.Errorf("expected log to contain %q, got:\n%s", want, buf.String())
	}
}
