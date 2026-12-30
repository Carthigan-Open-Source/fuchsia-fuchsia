// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"compress/zlib"
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/google/go-cmp/cmp"
	"go.fuchsia.dev/fuchsia/tools/debug/covargs"
	"go.fuchsia.dev/fuchsia/tools/debug/covargs/api/llvm"
	"go.fuchsia.dev/fuchsia/tools/testing/runtests"
)

func TestSplitVersion(t *testing.T) {
	for _, tc := range []struct {
		name            string
		arg             string
		expectedVersion string
		expectedPath    string
	}{
		{
			name:            "arg with key",
			arg:             "llvm_profdata=key",
			expectedVersion: "key",
			expectedPath:    "llvm_profdata",
		}, {
			name:            "arg without key",
			arg:             "llvm_profdata",
			expectedVersion: "",
			expectedPath:    "llvm_profdata",
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			version, path := covargs.SplitVersion(tc.arg)
			if version != tc.expectedVersion {
				t.Errorf("got version %s, want %s", version, tc.expectedVersion)
			}
			if path != tc.expectedPath {
				t.Errorf("got path %s, want %s", path, tc.expectedPath)
			}
		})
	}
}

func TestReadSummary(t *testing.T) {
	tempDir := t.TempDir()
	var summaryFiles []string
	for i := 0; i < 3; i++ {
		summaryBytes, err := json.Marshal(runtests.TestSummary{
			Tests: []runtests.TestDetails{
				{
					Name:   fmt.Sprintf("foo%d", i),
					Status: runtests.TestSuccess,
					TestResult: runtests.TestResult{
						DataSinks: runtests.DataSinkMap{"llvm-profile": []runtests.DataSink{{Name: fmt.Sprintf("profile%d", i), File: fmt.Sprintf("llvm-profile/profile%d", i)}}},
					},
				},
			},
		})
		if err != nil {
			t.Fatalf("failed to marshal summary: %s", err)
		}
		summaryFile := filepath.Join(tempDir, fmt.Sprintf("summary%d.json", i))
		if err := os.WriteFile(summaryFile, summaryBytes, os.ModePerm); err != nil {
			t.Fatalf("failed to write summary file: %s", err)
		}
		if i > 0 {
			summaryFile += "=version"
		}
		summaryFiles = append(summaryFiles, summaryFile)
	}

	expected := map[string]string{
		filepath.Join(tempDir, "llvm-profile/profile0"): "",
		filepath.Join(tempDir, "llvm-profile/profile1"): "version",
		filepath.Join(tempDir, "llvm-profile/profile2"): "version",
	}

	actual, err := readSummary(summaryFiles)
	if err != nil {
		t.Errorf("failed to read summaries: %s", err)
	}

	if diff := cmp.Diff(actual, expected); diff != "" {
		t.Errorf("Unexpected sinks (-got +want):\n%s", diff)
	}
}

func saveAndResetDiffGlobals(t *testing.T) {
	t.Helper()
	origCoverageReport := coverageReport
	origReportDir := reportDir
	origBasePath := basePath
	origDiffMappingFile := diffMappingFile
	origRebasedRevision := rebasedRevision
	origUnrebasedRevision := unrebasedRevision
	origDiffRepo := diffRepo
	t.Cleanup(func() {
		coverageReport = origCoverageReport
		reportDir = origReportDir
		basePath = origBasePath
		diffMappingFile = origDiffMappingFile
		rebasedRevision = origRebasedRevision
		unrebasedRevision = origUnrebasedRevision
		diffRepo = origDiffRepo
	})
	coverageReport = true
	reportDir = ""
	basePath = ""
	diffMappingFile = ""
	rebasedRevision = ""
	unrebasedRevision = ""
	diffRepo = ""
}

func TestValidateDiffMappingFlags(t *testing.T) {
	cases := []struct {
		name              string
		diffMappingFile   string
		rebasedRevision   string
		unrebasedRevision string
		diffRepo          string
		wantErr           bool
	}{
		{
			name:    "none set",
			wantErr: false,
		},
		{
			name:            "diff mapping only",
			diffMappingFile: "mapping.json",
			wantErr:         false,
		},
		{
			name:              "both revisions set",
			rebasedRevision:   "abc123",
			unrebasedRevision: "def456",
			wantErr:           false,
		},
		{
			name:              "both revisions and diff repo set",
			rebasedRevision:   "abc123",
			unrebasedRevision: "def456",
			diffRepo:          "/tmp/repo",
			wantErr:           false,
		},
		{
			name:              "only unrebased revision",
			unrebasedRevision: "def456",
			wantErr:           true,
		},
		{
			name:            "only rebased revision",
			rebasedRevision: "abc123",
			wantErr:         true,
		},
		{
			name:     "diff repo without revisions",
			diffRepo: "/tmp/repo",
			wantErr:  true,
		},
		{
			name:              "diff mapping combined with revisions",
			diffMappingFile:   "mapping.json",
			rebasedRevision:   "abc123",
			unrebasedRevision: "def456",
			wantErr:           true,
		},
		{
			name:            "diff mapping combined with diff repo",
			diffMappingFile: "mapping.json",
			diffRepo:        "/tmp/repo",
			wantErr:         true,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			saveAndResetDiffGlobals(t)
			diffMappingFile = tc.diffMappingFile
			rebasedRevision = tc.rebasedRevision
			unrebasedRevision = tc.unrebasedRevision
			diffRepo = tc.diffRepo

			err := validateDiffMappingFlags()
			if (err != nil) != tc.wantErr {
				t.Fatalf("validateDiffMappingFlags() err = %v, wantErr = %v", err, tc.wantErr)
			}
		})
	}
}

func runGitForTest(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", args...)
	cmd.Dir = dir
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_GLOBAL=/dev/null",
		"GIT_CONFIG_SYSTEM=/dev/null",
		"GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=Test",
		"GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=Test",
		"GIT_COMMITTER_EMAIL=test@example.com",
	)
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v failed: %s\n%s", args, err, string(out))
	}
	return strings.TrimSpace(string(out))
}

func verifyRemappedOutputs(t *testing.T, tempDir, reportDir, wantFilename, wantReportPath string, withReport bool) {
	t.Helper()
	covBytes, err := os.ReadFile(filepath.Join(tempDir, "coverage.json"))
	if err != nil {
		t.Fatalf("reading coverage.json: %s", err)
	}
	if strings.Contains(string(covBytes), `"LineNumber"`) {
		t.Fatalf("coverage.json serialized segments as objects instead of LLVM arrays: %s", string(covBytes))
	}
	var gotExport llvm.Export
	if err := json.Unmarshal(covBytes, &gotExport); err != nil {
		t.Fatalf("unmarshaling remapped coverage.json: %s", err)
	}
	if len(gotExport.Data) != 1 || len(gotExport.Data[0].Files) != 1 {
		t.Fatalf("got %+v, want 1 remapped file", gotExport.Data)
	}
	gotFile := gotExport.Data[0].Files[0]
	if gotFile.Filename != wantFilename {
		t.Fatalf("got filename %q, want %q", gotFile.Filename, wantFilename)
	}
	wantSegs := []llvm.Segment{
		{LineNumber: 1, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
		{LineNumber: 4, ColumnNumber: 10, Count: 0, HasCount: false, IsRegionEntry: false},
	}
	if diff := cmp.Diff(gotFile.Segments, wantSegs); diff != "" {
		t.Errorf("remapped coverage.json segments mismatch (-got +want):\n%s", diff)
	}

	reportFile := filepath.Join(reportDir, "all.json.gz")
	if !withReport {
		if _, err := os.Stat(reportFile); !os.IsNotExist(err) {
			t.Errorf("os.Stat(%s) err = %v, want not-exist error when coverageReport=false", reportFile, err)
		}
		return
	}

	// Verify all.json.gz has lines 1..4 (and was NOT double-remapped).
	f, err := os.Open(reportFile)
	if err != nil {
		t.Fatalf("opening all.json.gz: %s", err)
	}
	defer f.Close()
	zr, err := zlib.NewReader(f)
	if err != nil {
		t.Fatalf("zlib.NewReader: %s", err)
	}
	defer zr.Close()
	var gotReport struct {
		Files []struct {
			Path  string `json:"path"`
			Lines []struct {
				First int   `json:"first"`
				Last  int   `json:"last"`
				Count int64 `json:"count,string"`
			} `json:"lines"`
		} `json:"files"`
	}
	if err := json.NewDecoder(zr).Decode(&gotReport); err != nil {
		t.Fatalf("decoding all.json.gz: %s", err)
	}
	if len(gotReport.Files) != 1 {
		t.Fatalf("got %+v in all.json.gz, want 1 file", gotReport.Files)
	}
	if gotReport.Files[0].Path != wantReportPath {
		t.Errorf("got report path %q, want %q", gotReport.Files[0].Path, wantReportPath)
	}
	if len(gotReport.Files[0].Lines) != 1 ||
		gotReport.Files[0].Lines[0].First != 1 ||
		gotReport.Files[0].Lines[0].Last != 4 ||
		gotReport.Files[0].Lines[0].Count != 5 {
		t.Errorf("unexpected report lines (double-remapped?): %+v", gotReport.Files[0].Lines)
	}
}

func makeRemapTestExport(t *testing.T, trackedFile, upstreamOnlyFile string) []byte {
	t.Helper()
	rawExport := llvm.Export{
		Type:    "llvm.coverage.json.export",
		Version: "2.0.1",
		Data: []llvm.Data{
			{
				Files: []llvm.File{
					{
						Filename: trackedFile,
						Segments: []llvm.Segment{
							// Covers rebased lines 3..6 (un-rebased lines 1..4).
							{LineNumber: 3, ColumnNumber: 1, Count: 5, HasCount: true, IsRegionEntry: true},
							{LineNumber: 6, ColumnNumber: 10, Count: 0, HasCount: false, IsRegionEntry: false},
						},
					},
					{
						Filename: upstreamOnlyFile,
						Segments: []llvm.Segment{
							{LineNumber: 1, ColumnNumber: 1, Count: 1, HasCount: true, IsRegionEntry: true},
							{LineNumber: 2, ColumnNumber: 5, Count: 0, HasCount: false, IsRegionEntry: false},
						},
					},
				},
			},
		},
	}
	rawBytes, err := json.Marshal(&rawExport)
	if err != nil {
		t.Fatalf("marshaling raw export: %s", err)
	}
	return rawBytes
}

func TestWriteAndReportCoverageRemapping(t *testing.T) {
	t.Run("diff-mapping file", func(t *testing.T) {
		baseDir := t.TempDir()
		tracked := filepath.Join(baseDir, "src/foo.cc")
		upstreamOnly := filepath.Join(baseDir, "src/upstream_only.cc")
		rawBytes := makeRemapTestExport(t, tracked, upstreamOnly)

		mappingPath := filepath.Join(t.TempDir(), "mapping.json")
		mappingJSON := `{"src/foo.cc":{"3":1,"4":2,"5":3,"6":4},"src/upstream_only.cc":{}}`
		if err := os.WriteFile(mappingPath, []byte(mappingJSON), 0o644); err != nil {
			t.Fatal(err)
		}

		for _, withReport := range []bool{false, true} {
			t.Run(fmt.Sprintf("coverageReport=%v", withReport), func(t *testing.T) {
				saveAndResetDiffGlobals(t)
				coverageReport = withReport
				basePath = baseDir
				diffMappingFile = mappingPath
				reportDir = t.TempDir()
				tempDir := t.TempDir()

				if err := writeAndReportCoverage(rawBytes, tempDir); err != nil {
					t.Fatalf("writeAndReportCoverage() failed: %s", err)
				}
				verifyRemappedOutputs(t, tempDir, reportDir, tracked, "//src/foo.cc", withReport)
			})
		}
	})

	t.Run("empty diff-mapping preserves raw coverage.json", func(t *testing.T) {
		saveAndResetDiffGlobals(t)
		baseDir := t.TempDir()
		mappingPath := filepath.Join(t.TempDir(), "empty_mapping.json")
		if err := os.WriteFile(mappingPath, []byte(`{}`), 0o644); err != nil {
			t.Fatal(err)
		}
		// Include an unmodeled LLVM export field ("branches") to verify rawExport
		// bytes are written verbatim when the diff mapping is empty.
		rawJSON := fmt.Sprintf(
			`{"type":"llvm.coverage.json.export","version":"2.0.1","data":[{"files":[{"filename":%q,"segments":[[1,1,5,true,true,false],[2,10,0,false,false,false]],"branches":[[1,1,1,10,5,0,0,0,4]]}]}]}`,
			filepath.Join(baseDir, "src/foo.cc"),
		)

		coverageReport = true
		basePath = baseDir
		diffMappingFile = mappingPath
		reportDir = t.TempDir()
		tempDir := t.TempDir()

		if err := writeAndReportCoverage([]byte(rawJSON), tempDir); err != nil {
			t.Fatalf("writeAndReportCoverage() failed: %s", err)
		}
		gotBytes, err := os.ReadFile(filepath.Join(tempDir, "coverage.json"))
		if err != nil {
			t.Fatalf("reading coverage.json: %s", err)
		}
		if string(gotBytes) != rawJSON {
			t.Errorf("coverage.json was modified on empty mapping:\ngot:  %s\nwant: %s", string(gotBytes), rawJSON)
		}
	})

	setupRebasedRepo := func(t *testing.T, repoDir string) (rebasedRev, unrebasedRev string) {
		t.Helper()
		if _, err := exec.LookPath("git"); err != nil {
			t.Skip("git binary not found in PATH")
		}
		if err := os.MkdirAll(repoDir, 0o755); err != nil {
			t.Fatal(err)
		}
		runGitForTest(t, repoDir, "init")
		runGitForTest(t, repoDir, "checkout", "-b", "main")

		writeFile := func(rel, content string) {
			t.Helper()
			p := filepath.Join(repoDir, rel)
			if err := os.MkdirAll(filepath.Dir(p), 0o755); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(p, []byte(content), 0o644); err != nil {
				t.Fatal(err)
			}
		}

		// Base commit: 4 lines in src/foo.cc.
		writeFile("src/foo.cc", "l1\nl2\nl3\nl4\n")
		runGitForTest(t, repoDir, "add", ".")
		runGitForTest(t, repoDir, "commit", "-m", "base")
		baseRev := runGitForTest(t, repoDir, "rev-parse", "HEAD")

		// Un-rebased CL commit on baseRev: changes l4 -> l4_cl.
		runGitForTest(t, repoDir, "checkout", "-b", "unrebased", baseRev)
		writeFile("src/foo.cc", "l1\nl2\nl3\nl4_cl\n")
		runGitForTest(t, repoDir, "add", ".")
		runGitForTest(t, repoDir, "commit", "-m", "cl")
		unrebasedRev = runGitForTest(t, repoDir, "rev-parse", "HEAD")

		// Upstream advances on main: inserts 2 lines at top of src/foo.cc and adds src/upstream_only.cc.
		runGitForTest(t, repoDir, "checkout", "main")
		writeFile("src/foo.cc", "u1\nu2\nl1\nl2\nl3\nl4\n")
		writeFile("src/upstream_only.cc", "a\nb\n")
		runGitForTest(t, repoDir, "add", ".")
		runGitForTest(t, repoDir, "commit", "-m", "upstream")

		// Rebased CL commit on main: has u1, u2, l1, l2, l3, l4_cl.
		writeFile("src/foo.cc", "u1\nu2\nl1\nl2\nl3\nl4_cl\n")
		runGitForTest(t, repoDir, "add", ".")
		runGitForTest(t, repoDir, "commit", "-m", "cl rebased")
		rebasedRev = runGitForTest(t, repoDir, "rev-parse", "HEAD")

		// Advance HEAD further to verify rebasedRevision is used rather than HEAD.
		writeFile("src/foo.cc", "later1\nlater2\nlater3\nu1\nu2\nl1\nl2\nl3\nl4_cl\n")
		runGitForTest(t, repoDir, "add", ".")
		runGitForTest(t, repoDir, "commit", "-m", "later commit")
		return rebasedRev, unrebasedRev
	}

	t.Run("git revisions root repo", func(t *testing.T) {
		baseDir := t.TempDir()
		rebasedRev, unrebasedRev := setupRebasedRepo(t, baseDir)
		tracked := filepath.Join(baseDir, "src/foo.cc")
		upstreamOnly := filepath.Join(baseDir, "src/upstream_only.cc")
		rawBytes := makeRemapTestExport(t, tracked, upstreamOnly)

		for _, withReport := range []bool{false, true} {
			t.Run(fmt.Sprintf("coverageReport=%v", withReport), func(t *testing.T) {
				saveAndResetDiffGlobals(t)
				coverageReport = withReport
				basePath = baseDir
				rebasedRevision = rebasedRev
				unrebasedRevision = unrebasedRev
				reportDir = t.TempDir()
				tempDir := t.TempDir()

				if err := writeAndReportCoverage(rawBytes, tempDir); err != nil {
					t.Fatalf("writeAndReportCoverage() failed: %s", err)
				}
				verifyRemappedOutputs(t, tempDir, reportDir, tracked, "//src/foo.cc", withReport)
			})
		}
	})

	t.Run("git revisions nested diff-repo", func(t *testing.T) {
		baseDir := t.TempDir()
		nestedRepo := filepath.Join(baseDir, "subrepo")
		rebasedRev, unrebasedRev := setupRebasedRepo(t, nestedRepo)
		tracked := filepath.Join(nestedRepo, "src/foo.cc")
		upstreamOnly := filepath.Join(nestedRepo, "src/upstream_only.cc")
		rawBytes := makeRemapTestExport(t, tracked, upstreamOnly)

		saveAndResetDiffGlobals(t)
		coverageReport = true
		basePath = baseDir
		diffRepo = nestedRepo
		rebasedRevision = rebasedRev
		unrebasedRevision = unrebasedRev
		reportDir = t.TempDir()
		tempDir := t.TempDir()

		if err := writeAndReportCoverage(rawBytes, tempDir); err != nil {
			t.Fatalf("writeAndReportCoverage() failed: %s", err)
		}
		verifyRemappedOutputs(t, tempDir, reportDir, tracked, "//subrepo/src/foo.cc", true)
	})
}

func writeFakeTool(t *testing.T, script string) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "llvm-cov")
	if err := os.WriteFile(path, []byte(script), 0o755); err != nil {
		t.Fatalf("writing fake llvm-cov: %s", err)
	}
	return path
}

func TestSupportsExclusionMarkersFlag(t *testing.T) {
	cases := []struct {
		name   string
		script string
		want   bool
	}{
		{
			name:   "supported",
			script: "#!/bin/sh\necho '  --respect-coverage-exclusion-markers - Exclude coverage'\n",
			want:   true,
		},
		{
			name:   "unsupported",
			script: "#!/bin/sh\necho '  --skip-expansions - Do not export expanded source regions'\n",
			want:   false,
		},
		{
			name:   "help exits nonzero",
			script: "#!/bin/sh\necho '  --respect-coverage-exclusion-markers'\nexit 1\n",
			want:   false,
		},
	}

	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			tool := writeFakeTool(t, tc.script)
			if got := supportsExclusionMarkersFlag(tool); got != tc.want {
				t.Errorf("supportsExclusionMarkersFlag() = %v, want %v", got, tc.want)
			}
		})
	}
}

func TestExportCompilationDir(t *testing.T) {
	checkoutDir := t.TempDir()
	buildDir := filepath.Join(checkoutDir, "out", "default")
	if err := os.MkdirAll(buildDir, 0o755); err != nil {
		t.Fatal(err)
	}

	for _, tc := range []struct {
		name           string
		workingDir     string
		compilationDir string
		want           []string
	}{
		{
			name:           "absolute path, run from build dir",
			workingDir:     buildDir,
			compilationDir: buildDir,
			want:           []string{"."},
		},
		{
			name:           "absolute path, run from checkout",
			workingDir:     checkoutDir,
			compilationDir: buildDir,
			want:           []string{"out/default"},
		},
		{
			name:           "relative path",
			workingDir:     checkoutDir,
			compilationDir: "out/default",
			want:           []string{"out/default"},
		},
		{
			name:           "unset",
			workingDir:     buildDir,
			compilationDir: "",
			want:           nil,
		},
	} {
		t.Run(tc.name, func(t *testing.T) {
			saveAndResetDiffGlobals(t)
			origLLVMCov := llvmCov
			origCompilationDir := compilationDir
			t.Cleanup(func() {
				llvmCov = origLLVMCov
				compilationDir = origCompilationDir
			})

			argsLog := filepath.Join(t.TempDir(), "args.log")
			llvmCov = writeFakeTool(t, fmt.Sprintf(`#!/bin/sh
printf '%%s\n' "$@" > %q
`, argsLog))
			compilationDir = tc.compilationDir
			coverageReport = false
			reportDir = t.TempDir()
			tempDir := t.TempDir()
			t.Chdir(tc.workingDir)

			covFile := filepath.Join(tempDir, "llvm-cov.rsp")
			if err := exportCoverageData(context.Background(), "merged.profdata", covFile, tempDir); err != nil {
				t.Fatalf("exportCoverageData() failed: %s", err)
			}

			loggedBytes, err := os.ReadFile(argsLog)
			if err != nil {
				t.Fatalf("reading args log: %s", err)
			}
			args := strings.Split(strings.TrimSpace(string(loggedBytes)), "\n")
			var got []string
			for i, arg := range args {
				if arg == "-compilation-dir" && i+1 < len(args) {
					got = append(got, args[i+1])
				}
			}
			if diff := cmp.Diff(tc.want, got); diff != "" {
				t.Errorf("-compilation-dir values in %q mismatch (-want +got):\n%s", args, diff)
			}
		})
	}
}

func TestLLVMCovExclusionMarkersFlag(t *testing.T) {
	for _, tc := range []struct {
		name      string
		supported bool
	}{
		{name: "supported", supported: true},
		{name: "unsupported", supported: false},
	} {
		t.Run(tc.name, func(t *testing.T) {
			saveAndResetDiffGlobals(t)
			origLLVMCov := llvmCov
			origOutputDir := outputDir
			origOutputFormat := outputFormat
			origCompilationDir := compilationDir
			origPathRemapping := pathRemapping
			origSkipFunctions := skipFunctions
			t.Cleanup(func() {
				llvmCov = origLLVMCov
				outputDir = origOutputDir
				outputFormat = origOutputFormat
				compilationDir = origCompilationDir
				pathRemapping = origPathRemapping
				skipFunctions = origSkipFunctions
			})

			argsLog := filepath.Join(t.TempDir(), "args.log")
			helpLine := "  --skip-expansions"
			if tc.supported {
				helpLine = "  --respect-coverage-exclusion-markers"
			}
			script := fmt.Sprintf(`#!/bin/sh
if [ "$1" = "export" ] && [ "$2" = "--help" ]; then
  echo "%s"
  exit 0
fi
printf '%%s\n' "$*" >> %q
if [ "$1" = "export" ]; then
  echo '{"type":"llvm.coverage.json.export","version":"2.0.1","data":[]}'
fi
`, helpLine, argsLog)

			llvmCov = writeFakeTool(t, script)
			outputDir = filepath.Join(t.TempDir(), "html")
			outputFormat = "html"
			compilationDir = ""
			pathRemapping = nil
			skipFunctions = true
			coverageReport = false
			reportDir = filepath.Join(t.TempDir(), "report")
			tempDir := t.TempDir()
			covFile := filepath.Join(tempDir, "llvm-cov.rsp")
			if err := os.WriteFile(covFile, nil, 0o644); err != nil {
				t.Fatal(err)
			}

			ctx := context.Background()
			if err := showCoverageData(ctx, "merged.profdata", covFile); err != nil {
				t.Fatalf("showCoverageData() failed: %s", err)
			}
			if err := exportCoverageData(ctx, "merged.profdata", covFile, tempDir); err != nil {
				t.Fatalf("exportCoverageData() failed: %s", err)
			}

			loggedBytes, err := os.ReadFile(argsLog)
			if err != nil {
				t.Fatalf("reading args log: %s", err)
			}
			lines := strings.Split(strings.TrimSpace(string(loggedBytes)), "\n")
			if len(lines) != 2 {
				t.Fatalf("got %d llvm-cov invocations (%q), want 2", len(lines), string(loggedBytes))
			}
			for _, line := range lines {
				hasFlag := strings.Contains(line, "-respect-coverage-exclusion-markers=false")
				if hasFlag != tc.supported {
					t.Errorf("invocation %q has -respect-coverage-exclusion-markers=false = %v, want %v", line, hasFlag, tc.supported)
				}
			}
		})
	}
}
