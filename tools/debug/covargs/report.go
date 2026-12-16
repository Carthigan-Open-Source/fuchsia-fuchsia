// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package covargs

import (
	"bytes"
	"compress/zlib"
	"fmt"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"runtime"
	"sort"
	"strconv"
	"strings"
	"sync"

	"go.fuchsia.dev/fuchsia/tools/debug/covargs/api/llvm"
	"go.fuchsia.dev/fuchsia/tools/debug/covargs/api/third_party/codecoverage"
	"golang.org/x/sync/errgroup"
	"google.golang.org/protobuf/encoding/protojson"
)

// DiffMapping represents a source transformation done by a diff (i.e. patch),
// where for each file it has a mapping from the old line number to the new one.
type DiffMapping map[string]LineMapping

// LineMapping maps the old line number to the new one within a single file.
type LineMapping map[int]int

var hunkHeaderRe = regexp.MustCompile(`^@@ -(\d+)(?:,(\d+))? \+(\d+)(?:,(\d+))? @@`)

type diffHunk struct {
	oldStart int
	oldCount int
	newStart int
	newCount int
}

// ExtractMaxLines returns the maximum line number referenced by segments or
// function regions for each relative file path in export.
func ExtractMaxLines(export *llvm.Export, base string) map[string]int {
	maxLines := make(map[string]int)
	if export == nil {
		return maxLines
	}
	baseAbs, err := filepath.Abs(base)
	if err != nil {
		return maxLines
	}
	record := func(filename string, lineNum int) {
		if lineNum <= 0 {
			return
		}
		rel, ok := relPathUnderBase(baseAbs, filename)
		if !ok {
			return
		}
		if lineNum > maxLines[rel] {
			maxLines[rel] = lineNum
		}
	}
	for _, d := range export.Data {
		for _, f := range d.Files {
			if len(f.Segments) == 0 {
				continue
			}
			record(f.Filename, f.Segments[len(f.Segments)-1].LineNumber)
		}
		for _, fn := range d.Functions {
			for _, r := range fn.Regions {
				if r.FileID >= 0 && r.FileID < len(fn.Filenames) {
					record(fn.Filenames[r.FileID], r.LineEnd)
				}
			}
		}
	}
	return maxLines
}

func relPathUnderBase(baseAbs, filename string) (string, bool) {
	abs, err := filepath.Abs(filename)
	if err != nil {
		return "", false
	}
	rel, err := filepath.Rel(baseAbs, abs)
	if err != nil || !filepath.IsLocal(rel) {
		return "", false
	}
	return filepath.ToSlash(rel), true
}

// ParseGitDiffMapping parses zero-context unified diff output (must be
// generated with `--unified=0` / `-U0`, e.g.,
// `git diff -U0 <rebased> <unrebased>`) and builds a DiffMapping translating
// line numbers from the rebased working tree to the un-rebased patchset.
// Non-zero context diffs are not supported because hunk headers alone determine
// modified line ranges. Files not present in maxLines are skipped.
func ParseGitDiffMapping(diffOutput string, maxLines map[string]int) (DiffMapping, error) {
	mapping := make(DiffMapping)
	fileHunks := make(map[string][]diffHunk)
	var fileOrder []string
	var currentFile string
	inHeader := false

	for _, rawLine := range strings.Split(diffOutput, "\n") {
		if strings.HasPrefix(rawLine, "diff --git ") {
			inHeader = true
			currentFile = ""
			continue
		}
		if inHeader && strings.HasPrefix(rawLine, "--- ") {
			source := strings.TrimSpace(strings.TrimPrefix(rawLine, "--- "))
			if source == "/dev/null" {
				currentFile = ""
			} else {
				currentFile = strings.TrimPrefix(source, "a/")
			}
			continue
		}
		if inHeader && strings.HasPrefix(rawLine, "+++ ") {
			inHeader = false
			target := strings.TrimSpace(strings.TrimPrefix(rawLine, "+++ "))
			if target == "/dev/null" {
				if currentFile != "" {
					if _, ok := maxLines[currentFile]; ok {
						mapping[currentFile] = make(LineMapping)
					}
				}
				currentFile = ""
			} else if currentFile != "" {
				if _, ok := maxLines[currentFile]; ok {
					if _, exists := fileHunks[currentFile]; !exists {
						fileOrder = append(fileOrder, currentFile)
						fileHunks[currentFile] = nil
					}
				} else {
					currentFile = ""
				}
			}
			continue
		}
		if currentFile == "" || !strings.HasPrefix(rawLine, "@@ ") {
			continue
		}
		inHeader = false
		m := hunkHeaderRe.FindStringSubmatch(rawLine)
		if m == nil {
			return nil, fmt.Errorf("malformed hunk header: %q", rawLine)
		}
		oldStart, err := strconv.Atoi(m[1])
		if err != nil {
			return nil, err
		}
		oldCount := 1
		if m[2] != "" {
			oldCount, err = strconv.Atoi(m[2])
			if err != nil {
				return nil, err
			}
		}
		newStart, err := strconv.Atoi(m[3])
		if err != nil {
			return nil, err
		}
		newCount := 1
		if m[4] != "" {
			newCount, err = strconv.Atoi(m[4])
			if err != nil {
				return nil, err
			}
		}
		fileHunks[currentFile] = append(fileHunks[currentFile], diffHunk{
			oldStart: oldStart,
			oldCount: oldCount,
			newStart: newStart,
			newCount: newCount,
		})
	}

	for _, rel := range fileOrder {
		maxLine, ok := maxLines[rel]
		if !ok {
			continue
		}
		hunks := fileHunks[rel]
		lm := make(LineMapping)
		oldCur, newCur := 1, 1
		for _, h := range hunks {
			if oldCur > maxLine {
				break
			}
			if h.oldCount == 0 {
				for oldCur <= h.oldStart && oldCur <= maxLine {
					lm[oldCur] = newCur
					oldCur++
					newCur++
				}
				newCur = h.newStart + h.newCount
			} else {
				for oldCur < h.oldStart && oldCur <= maxLine {
					lm[oldCur] = newCur
					oldCur++
					newCur++
				}
				oldCur = h.oldStart + h.oldCount
				if h.newCount == 0 {
					newCur = h.newStart + 1
				} else {
					newCur = h.newStart + h.newCount
				}
			}
		}
		for oldCur <= maxLine {
			lm[oldCur] = newCur
			oldCur++
			newCur++
		}
		mapping[rel] = lm
	}

	return mapping, nil
}

// ComputeGitDiffMapping runs `git diff --no-ext-diff --no-renames --unified=0`
// between rebasedRev and unrebasedRev in repoDir and parses hunk headers into a
// DiffMapping keyed by paths relative to baseDir. Both rebasedRev and
// unrebasedRev should include the CL patchset so the diff captures only the
// upstream changes between the two bases. If repoDir is empty, baseDir is used.
func ComputeGitDiffMapping(baseDir, repoDir, rebasedRev, unrebasedRev string, maxLines map[string]int) (*DiffMapping, error) {
	if len(maxLines) == 0 {
		empty := make(DiffMapping)
		return &empty, nil
	}
	if repoDir == "" {
		repoDir = baseDir
	}
	baseAbs, err := filepath.Abs(baseDir)
	if err != nil {
		return nil, fmt.Errorf("resolving base directory %q: %w", baseDir, err)
	}
	repoAbs, err := filepath.Abs(repoDir)
	if err != nil {
		return nil, fmt.Errorf("resolving diff repo directory %q: %w", repoDir, err)
	}
	repoRel, err := filepath.Rel(baseAbs, repoAbs)
	if err != nil || !filepath.IsLocal(repoRel) {
		return nil, fmt.Errorf("diff repo %q is not within base directory %q", repoDir, baseDir)
	}
	repoRel = filepath.ToSlash(repoRel)

	repoMaxLines := maxLines
	if repoRel != "." {
		prefix := repoRel + "/"
		repoMaxLines = make(map[string]int)
		for rel, maxLine := range maxLines {
			normalized := filepath.ToSlash(rel)
			if strings.HasPrefix(normalized, prefix) {
				repoMaxLines[strings.TrimPrefix(normalized, prefix)] = maxLine
			}
		}
		if len(repoMaxLines) == 0 {
			empty := make(DiffMapping)
			return &empty, nil
		}
	}

	args := []string{
		"-c",
		"core.quotePath=false",
		"diff",
		"--no-ext-diff",
		"--no-renames",
		"--no-color",
		"--src-prefix=a/",
		"--dst-prefix=b/",
		"--relative",
		"--unified=0",
		rebasedRev,
		unrebasedRev,
		"--",
	}

	var stdout, stderr bytes.Buffer
	cmd := exec.Command("git", args...)
	cmd.Dir = repoAbs
	cmd.Stdout = &stdout
	cmd.Stderr = &stderr
	if err := cmd.Run(); err != nil {
		return nil, fmt.Errorf("git diff %s %s (%s): %w", rebasedRev, unrebasedRev, strings.TrimSpace(stderr.String()), err)
	}
	repoMapping, err := ParseGitDiffMapping(stdout.String(), repoMaxLines)
	if err != nil {
		return nil, err
	}
	if repoRel == "." {
		return &repoMapping, nil
	}
	mapping := make(DiffMapping, len(repoMapping))
	for rel, lm := range repoMapping {
		mapping[repoRel+"/"+rel] = lm
	}
	return &mapping, nil
}

// RemapSegments translates LLVM coverage segments from rebased line numbers to
// un-rebased line numbers according to mapping, preserving carried-over region
// state across mapped lines while preventing coverage from leaking into
// unmapped gaps.
func RemapSegments(segments []llvm.Segment, mapping LineMapping) []llvm.Segment {
	remapped := make([]llvm.Segment, 0, len(segments))
	if len(segments) == 0 || len(mapping) == 0 {
		return remapped
	}

	lastOldLine := segments[len(segments)-1].LineNumber
	nextSegIdx := 0

	var origWrapped *llvm.Segment
	var emittedWrapped *llvm.Segment
	lastEmittedLine := 0
	lastEmittedSegLine := 0

	appendSeg := func(s llvm.Segment) {
		remapped = append(remapped, s)
		lastEmittedSegLine = s.LineNumber
	}

	for oldLine := 1; oldLine <= lastOldLine; oldLine++ {
		var origLineSegs []llvm.Segment
		for nextSegIdx < len(segments) && segments[nextSegIdx].LineNumber == oldLine {
			origLineSegs = append(origLineSegs, segments[nextSegIdx])
			nextSegIdx++
		}

		newLine, ok := mapping[oldLine]
		if !ok || newLine <= 0 {
			if len(origLineSegs) > 0 {
				seg := origLineSegs[len(origLineSegs)-1]
				origWrapped = &seg
			}
			continue
		}

		emittedActive := emittedWrapped != nil && emittedWrapped.HasCount
		origActive := origWrapped != nil && origWrapped.HasCount

		// Terminate any active emitted region across unmapped gaps in the
		// target file so unmapped lines do not inherit carried-over counts.
		if emittedActive && lastEmittedLine > 0 && newLine > lastEmittedLine+1 {
			closing := llvm.Segment{
				LineNumber:    lastEmittedLine + 1,
				ColumnNumber:  1,
				Count:         0,
				HasCount:      false,
				IsRegionEntry: true,
				IsGapRegion:   false,
			}
			appendSeg(closing)
			emittedWrapped = &closing
			emittedActive = false
		}

		origStartsSkipped := len(origLineSegs) > 0 && !origLineSegs[0].HasCount && origLineSegs[0].IsRegionEntry
		origStartsNewRegion := false
		for _, s := range origLineSegs {
			if s.HasCount && s.IsRegionEntry {
				origStartsNewRegion = true
				break
			}
		}
		origCoverable := !origStartsSkipped && (origActive || origStartsNewRegion)

		// If the active emitted region no longer matches the original
		// carried-over state at newLine, close it before emitting newLine.
		if emittedActive && (!origActive || origWrapped.Count != emittedWrapped.Count) {
			if !origCoverable {
				if !origStartsSkipped {
					closing := llvm.Segment{
						LineNumber:    newLine,
						ColumnNumber:  1,
						Count:         0,
						HasCount:      false,
						IsRegionEntry: true,
						IsGapRegion:   false,
					}
					appendSeg(closing)
					emittedWrapped = &closing
					emittedActive = false
				}
			} else if emittedWrapped.Count == 0 {
				// Avoid mutating lastEmittedLine when it ended in an uncovered
				// region (Count == 0), as appending a closing segment there
				// would truncate its trailing UncoveredBlocks range ({col, -1}).
				// Entering newLine with w.Count == 0 cannot inflate newLine's
				// count; when !origActive and newLine's first segment starts
				// after column 1, close at (newLine, 1) so leading columns are
				// not marked uncovered. When origActive (with Count > 0), the
				// synthetic entry emitted at (newLine, 1) below supersedes it.
				if !origActive && (len(origLineSegs) == 0 || origLineSegs[0].ColumnNumber > 1) {
					closing := llvm.Segment{
						LineNumber:    newLine,
						ColumnNumber:  1,
						Count:         0,
						HasCount:      false,
						IsRegionEntry: false,
						IsGapRegion:   false,
					}
					appendSeg(closing)
					emittedWrapped = &closing
					emittedActive = false
				}
			} else {
				// emittedWrapped.Count > 0, so lastEmittedLine did not end in
				// an uncovered block; closing on lastEmittedLine resets w.Count
				// to 0 before newLine so a larger count cannot leak into newLine.
				closeCol := 1
				if len(remapped) > 0 && remapped[len(remapped)-1].LineNumber == lastEmittedLine {
					closeCol = remapped[len(remapped)-1].ColumnNumber + 1
				}
				closing := llvm.Segment{
					LineNumber:    lastEmittedLine,
					ColumnNumber:  closeCol,
					Count:         0,
					HasCount:      false,
					IsRegionEntry: false,
					IsGapRegion:   false,
				}
				appendSeg(closing)
				emittedWrapped = &closing
				emittedActive = false
			}
		}

		// Re-establish an active original carried-over region at column 1 of
		// newLine if the emitted stream does not already carry the same state.
		if origActive && !origStartsSkipped && (!emittedActive || emittedWrapped.Count != origWrapped.Count) {
			synth := llvm.Segment{
				LineNumber:    newLine,
				ColumnNumber:  1,
				Count:         origWrapped.Count,
				HasCount:      true,
				IsRegionEntry: true,
				IsGapRegion:   false,
			}
			appendSeg(synth)
			emittedWrapped = &synth
			emittedActive = true
		}

		for _, s := range origLineSegs {
			s.LineNumber = newLine
			appendSeg(s)
		}
		if len(origLineSegs) > 0 {
			last := origLineSegs[len(origLineSegs)-1]
			last.LineNumber = newLine
			origWrapped = &last
			emittedWrapped = &last
		}

		lastEmittedLine = newLine
	}

	// Close any trailing active region when the original stream ended closed so
	// downstream LLVM JSON consumers do not carry the count to EOF, or emit a
	// synthetic segment on lastEmittedLine if the original stream ended open
	// and lastEmittedLine had no segments of its own.
	if emittedWrapped != nil && emittedWrapped.HasCount {
		if origWrapped != nil && !origWrapped.HasCount {
			appendSeg(llvm.Segment{
				LineNumber:    lastEmittedLine + 1,
				ColumnNumber:  1,
				Count:         0,
				HasCount:      false,
				IsRegionEntry: true,
				IsGapRegion:   false,
			})
		} else if lastEmittedLine > lastEmittedSegLine {
			appendSeg(llvm.Segment{
				LineNumber:    lastEmittedLine,
				ColumnNumber:  1,
				Count:         emittedWrapped.Count,
				HasCount:      true,
				IsRegionEntry: true,
				IsGapRegion:   false,
			})
		}
	}

	return remapped
}

func remapRegionLineSpan(lineStart, lineEnd int, lm LineMapping) (newStart, newEnd int, startClamped, endClamped, ok bool) {
	if s, exists := lm[lineStart]; exists && s > 0 {
		newStart = s
	} else {
		startClamped = true
		for l := lineStart + 1; l <= lineEnd; l++ {
			if s, exists := lm[l]; exists && s > 0 {
				newStart = s
				break
			}
		}
	}
	if newStart == 0 {
		return 0, 0, false, false, false
	}
	if e, exists := lm[lineEnd]; exists && e > 0 {
		newEnd = e
	} else {
		endClamped = true
		for l := lineEnd - 1; l >= lineStart; l-- {
			if e, exists := lm[l]; exists && e > 0 {
				newEnd = e
				break
			}
		}
	}
	if newEnd < newStart {
		return 0, 0, false, false, false
	}
	return newStart, newEnd, startClamped, endClamped, true
}

// RemapExport rewrites file segment and function region line numbers in export
// in place using mapping, translating rebased checkout line numbers back to the
// un-rebased revision. Files and functions mapped to an empty LineMapping
// (e.g., files absent from the un-rebased revision) are omitted.
func RemapExport(export *llvm.Export, base string, mapping DiffMapping) error {
	if export == nil || len(mapping) == 0 {
		return nil
	}
	baseAbs, err := filepath.Abs(base)
	if err != nil {
		return err
	}
	for i := range export.Data {
		remappedFiles := make([]llvm.File, 0, len(export.Data[i].Files))
		for _, f := range export.Data[i].Files {
			if rel, ok := relPathUnderBase(baseAbs, f.Filename); ok {
				if lm, hasMap := mapping[rel]; hasMap {
					if len(lm) == 0 {
						continue
					}
					f.Segments = RemapSegments(f.Segments, lm)
				}
			}
			remappedFiles = append(remappedFiles, f)
		}
		export.Data[i].Files = remappedFiles

		if len(export.Data[i].Functions) > 0 {
			remappedFuncs := make([]llvm.Function, 0, len(export.Data[i].Functions))
			for _, fn := range export.Data[i].Functions {
				if len(fn.Filenames) > 0 {
					if rel, ok := relPathUnderBase(baseAbs, fn.Filenames[0]); ok {
						if lm, hasMap := mapping[rel]; hasMap && len(lm) == 0 {
							continue
						}
					}
				}
				if len(fn.Regions) > 0 {
					remappedRegions := make([]llvm.Region, 0, len(fn.Regions))
					for _, r := range fn.Regions {
						if r.FileID >= 0 && r.FileID < len(fn.Filenames) {
							if rel, ok := relPathUnderBase(baseAbs, fn.Filenames[r.FileID]); ok {
								if lm, hasMap := mapping[rel]; hasMap {
									if len(lm) == 0 {
										continue
									}
									ns, ne, sc, ec, mapped := remapRegionLineSpan(r.LineStart, r.LineEnd, lm)
									if !mapped {
										continue
									}
									r.LineStart = ns
									r.LineEnd = ne
									if sc {
										r.ColumnStart = 1
									}
									if ec {
										r.ColumnEnd = 1
									}
								}
							}
						}
						remappedRegions = append(remappedRegions, r)
					}
					if len(remappedRegions) == 0 {
						continue
					}
					fn.Regions = remappedRegions
				}
				remappedFuncs = append(remappedFuncs, fn)
			}
			export.Data[i].Functions = remappedFuncs
		}
	}
	return nil
}

type line struct {
	line, count int
}
type lineData []line
type block struct {
	first, last int
}
type blockData map[int][]block

func extractData(segments []llvm.Segment) (lineData, blockData) {
	var ld lineData
	bd := blockData{}
	if len(segments) == 0 {
		return ld, bd
	}

	// The most recent segment that starts from a previous line.
	var w *llvm.Segment

	var lineSegments []llvm.Segment
	nextSegmentIndex := 0

	for i := 1; i <= segments[len(segments)-1].LineNumber; i += 1 {
		// Calculate the execution count for each line. Follow the logic in llvm-cov:
		// https://github.com/llvm-mirror/llvm/blob/3b35e17b21e388832d7b560a06a4f9eeaeb35330/lib/ProfileData/Coverage/CoverageMapping.cpp#L686
		if len(lineSegments) > 0 {
			w = &lineSegments[len(lineSegments)-1]
		}

		lineSegments = nil
		for nextSegmentIndex < len(segments) && segments[nextSegmentIndex].LineNumber == i {
			lineSegments = append(lineSegments, segments[nextSegmentIndex])
			nextSegmentIndex += 1
		}

		lineStartsNewRegion := false
		for _, s := range lineSegments {
			if s.HasCount && s.IsRegionEntry {
				lineStartsNewRegion = true
				break
			}
		}
		startOfSkippedRegion := (len(lineSegments) > 0 && !lineSegments[0].HasCount) && lineSegments[0].IsRegionEntry
		coverable := !startOfSkippedRegion && ((w != nil && w.HasCount) || lineStartsNewRegion)
		if !coverable {
			continue
		}

		count := 0
		if w != nil {
			count = w.Count
		}

		for _, s := range lineSegments {
			if s.HasCount && s.IsRegionEntry {
				if s.Count > count {
					count = s.Count
				}
			}
		}

		ld = append(ld, line{i, count})

		// Calculate the uncovered blocks within the current line. Follow the logic in llvm-cov:
		// https://github.com/llvm-mirror/llvm/blob/993ef0ca960f8ffd107c33bfbf1fd603bcf5c66c/tools/llvm-cov/SourceCoverageViewText.cpp#L114
		if count == 0 {
			// Skips calculating uncovered blocks if the whole line is not covered.
			continue
		}

		columnStart := 1
		isBlockNotCovered := (w != nil && w.HasCount) && w.Count == 0
		for _, s := range lineSegments {
			columnEnd := s.ColumnNumber
			if isBlockNotCovered && columnEnd > columnStart {
				bd[s.LineNumber] = append(bd[s.LineNumber], block{columnStart, columnEnd - 1})
			}
			isBlockNotCovered = s.HasCount && s.Count == 0
			columnStart = columnEnd
		}
		if isBlockNotCovered {
			lastSegment := lineSegments[len(lineSegments)-1]
			bd[lastSegment.LineNumber] = append(bd[lastSegment.LineNumber], block{columnStart, -1})
		}
	}

	return ld, bd
}

func rebaseData(lines lineData, blocks blockData, mapping LineMapping) (lineData, blockData) {
	var ld lineData
	for _, l := range lines {
		if _, ok := mapping[l.line]; !ok {
			continue
		}
		ld = append(ld, line{mapping[l.line], l.count})
	}

	bd := make(blockData)
	for i, b := range blocks {
		if _, ok := mapping[i]; !ok {
			continue
		}
		bd[mapping[i]] = b
	}

	return ld, bd
}

func compressData(lines lineData, blocks blockData) ([]*codecoverage.LineRange, []*codecoverage.ColumnRanges) {
	// Aggregate contiguous blocks of lines with the exact same hit count.
	var lr []*codecoverage.LineRange
	last := 0
	for i := 1; i <= len(lines); i++ {
		isContinuous := i < len(lines) && lines[i].line == lines[i-1].line+1
		hasSameCount := i < len(lines) && lines[i].count == lines[i-1].count
		// Merge two lines iff they have continuous line number and exactly the same count, e.g. (101, 10) and (102, 10).
		if isContinuous && hasSameCount {
			continue
		}
		lr = append(lr, &codecoverage.LineRange{
			First: int32(lines[last].line),
			Last:  int32(lines[i-1].line),
			Count: int64(lines[last].count),
		})
		last = i
	}

	var cr []*codecoverage.ColumnRanges
	for i, block := range blocks {
		var ranges []*codecoverage.ColumnRange
		for _, b := range block {
			ranges = append(ranges, &codecoverage.ColumnRange{
				First: int32(b.first),
				Last:  int32(b.last),
			})
		}
		cr = append(cr, &codecoverage.ColumnRanges{
			Line:   int32(i),
			Ranges: ranges,
		})
	}

	return lr, cr
}

func getRevision(path string) (string, int64, error) {
	if _, err := os.Stat(path); os.IsNotExist(err) {
		return "", 0, nil
	}
	var stdout bytes.Buffer
	rel, err := filepath.Rel(filepath.Dir(path), path)
	if err != nil {
		return "", 0, err
	}
	cmd := exec.Command("git", "--literal-pathspecs", "log", "-n", "1", `--pretty=format:%H:%ct`, rel)
	cmd.Dir = filepath.Dir(path)
	cmd.Stdout = &stdout
	if err := cmd.Run(); err != nil {
		return "", 0, fmt.Errorf("failed to obtain revision: %w", err)
	}
	out := strings.TrimSpace(stdout.String())
	if out == "" {
		return "", 0, nil
	}
	parts := strings.Split(out, ":")
	if len(parts) != 2 {
		return "", 0, fmt.Errorf("not in hash:timestamp format: %s", out)
	}
	hash := parts[0]
	timestamp, err := strconv.ParseInt(parts[1], 10, 64)
	if err != nil {
		return "", 0, fmt.Errorf("invalid timestamp %q: %w", parts[1], err)
	}
	return hash, timestamp, nil
}

func convertFile(file llvm.File, base string, mapping *DiffMapping) (*codecoverage.File, error) {
	if len(file.Segments) == 0 {
		return nil, nil
	}

	// The filename is expected to be relative to the current working
	// directory. However, in the report, we need to make it relative to the
	// base directory of the source tree.
	baseAbs, err := filepath.Abs(base)
	if err != nil {
		return nil, err
	}
	abs, err := filepath.Abs(file.Filename)
	if err != nil {
		return nil, err
	}
	rel, err := filepath.Rel(baseAbs, abs)
	if err != nil {
		return nil, err
	}
	rel = filepath.ToSlash(rel)

	ld, bd := extractData(file.Segments)
	sort.Slice(ld, func(i, j int) bool {
		return ld[i].line < ld[j].line
	})

	var revision string
	var timestamp int64
	if mapping != nil {
		if _, ok := (*mapping)[rel]; ok {
			ld, bd = rebaseData(ld, bd, (*mapping)[rel])
		}
	} else {
		revision, timestamp, err = getRevision(file.Filename)
		if err != nil {
			return nil, err
		}
	}

	lr, cr := compressData(ld, bd)

	return &codecoverage.File{
		Path:            "//" + rel,
		Lines:           lr,
		UncoveredBlocks: cr,
		Summaries: []*codecoverage.Metric{
			{
				Name:    "function",
				Covered: int32(file.Summary.Functions.Covered),
				Total:   int32(file.Summary.Functions.Count),
			},
			{
				Name:    "region",
				Covered: int32(file.Summary.Regions.Covered),
				Total:   int32(file.Summary.Regions.Count),
			},
			{
				Name:    "line",
				Covered: int32(file.Summary.Lines.Covered),
				Total:   int32(file.Summary.Lines.Count),
			},
			{
				Name:    "branch",
				Covered: int32(file.Summary.Branches.Covered),
				Total:   int32(file.Summary.Branches.Count),
			},
		},
		Revision:  revision,
		Timestamp: timestamp,
	}, nil
}

func mergeSummaries(summaries ...[]*codecoverage.Metric) []*codecoverage.Metric {
	s := []*codecoverage.Metric{
		{
			Name:    "function",
			Covered: 0,
			Total:   0,
		},
		{
			Name:    "region",
			Covered: 0,
			Total:   0,
		},
		{
			Name:    "line",
			Covered: 0,
			Total:   0,
		},
		{
			Name:    "branch",
			Covered: 0,
			Total:   0,
		},
	}
	d := map[string]int{}
	for i, m := range s {
		d[m.Name] = i
	}
	for _, m := range summaries {
		if m != nil {
			for _, n := range m {
				s[d[n.Name]].Covered += n.Covered
				s[d[n.Name]].Total += n.Total
			}
		}
	}
	return s
}

// ComputeSummaries calculates aggregate summaries for all directories.
func ComputeSummaries(files []*codecoverage.File) ([]*codecoverage.GroupCoverageSummary, []*codecoverage.Metric) {
	summaries := map[string][]*codecoverage.Metric{}
	for _, f := range files {
		// We can't use filepath.Dir and filepath.Base because they normalize '//'.
		dir, _ := filepath.Split(f.Path)
		for dir != "//" {
			// In the coverage data format, dirs end with '/' except for root.
			summaries[dir] = mergeSummaries(summaries[dir], f.Summaries)
			dir, _ = filepath.Split(dir[:len(dir)-1])
		}
		summaries["//"] = mergeSummaries(summaries["//"], f.Summaries)
	}

	fileSummaries := map[string][]*codecoverage.CoverageSummary{}
	for _, f := range files {
		dir, file := filepath.Split(f.Path)
		fileSummaries[dir] = append(fileSummaries[dir], &codecoverage.CoverageSummary{
			Name:      file,
			Path:      f.Path,
			Summaries: f.Summaries,
		})
	}

	dirSummaries := map[string][]*codecoverage.CoverageSummary{}
	for p, s := range summaries {
		if p == "//" {
			continue
		}
		// The path already ends with '/' so we have to omit it.
		dir, file := filepath.Split(p[:len(p)-1])
		dirSummaries[dir] = append(dirSummaries[dir], &codecoverage.CoverageSummary{
			Name:      file + "/",
			Path:      p,
			Summaries: s,
		})
	}

	var groupSummaries []*codecoverage.GroupCoverageSummary
	for p, s := range summaries {
		groupSummaries = append(groupSummaries, &codecoverage.GroupCoverageSummary{
			Path:      p,
			Dirs:      dirSummaries[p],
			Files:     fileSummaries[p],
			Summaries: s,
		})
	}
	sort.Slice(groupSummaries, func(i, j int) bool {
		return groupSummaries[i].Path < groupSummaries[j].Path
	})

	return groupSummaries, summaries["//"]
}

// ConvertFiles converts the data in LLVM coverage JSON format into the
// compressed coverage format used by Chromium coverage service.
func ConvertFiles(export *llvm.Export, base string, mapping *DiffMapping) ([]*codecoverage.File, error) {
	var files []*codecoverage.File
	var g errgroup.Group
	var mu sync.Mutex
	s := make(chan struct{}, runtime.NumCPU())
	for _, d := range export.Data {
		for _, f := range d.Files {
			f := f
			s <- struct{}{}
			g.Go(func() error {
				defer func() { <-s }()
				file, err := convertFile(f, base, mapping)
				if err != nil {
					return err
				}
				if file == nil {
					return nil
				}
				mu.Lock()
				files = append(files, file)
				mu.Unlock()
				return nil
			})
		}
	}
	if err := g.Wait(); err != nil {
		return nil, err
	}
	return files, nil
}

func saveReport(report *codecoverage.CoverageReport, filename string) error {
	f, err := os.Create(filename)
	if err != nil {
		return fmt.Errorf("cannot open file %q: %v", filename, err)
	}
	defer f.Close()
	w := zlib.NewWriter(f)
	defer w.Close()
	b, err := protojson.MarshalOptions{
		UseProtoNames:   true,
		EmitUnpopulated: true,
	}.Marshal(report)
	if err != nil {
		return fmt.Errorf("cannot marshal report: %w", err)
	}
	if _, err := w.Write(b); err != nil {
		return fmt.Errorf("cannot emit report: %w", err)
	}
	return nil
}

// SaveReport saves compresses coverage data to disk, optionally sharding the
// data into multiple files each of the same size.
func SaveReport(files []*codecoverage.File, shardSize int, dir string) (*codecoverage.CoverageReport, error) {
	dirs, summaries := ComputeSummaries(files)
	report := &codecoverage.CoverageReport{
		Dirs:      dirs,
		Summaries: summaries,
	}
	if numFiles := len(files); numFiles > shardSize {
		const filename = "files%0*d.json.gz"
		numShards := int(math.Ceil(float64(numFiles) / float64(shardSize)))
		width := 1 + int(math.Log10(float64(numShards)))
		fileShards := make([]string, numShards)
		// TODO(phosek): Use goroutines to process slices in parallel.
		for i := 0; i < numShards; i++ {
			from := i * shardSize
			to := min((i+1)*shardSize, numFiles)
			report := codecoverage.CoverageReport{Files: files[from:to]}
			filename := fmt.Sprintf(filename, width, i+1)
			if err := saveReport(&report, filepath.Join(dir, filename)); err != nil {
				return nil, fmt.Errorf("failed to save report %q: %w", filename, err)
			}
			fileShards[i] = filename
		}
		report.FileShards = fileShards
	} else {
		report.Files = files
	}
	const filename = "all.json.gz"
	if err := saveReport(report, filepath.Join(dir, filename)); err != nil {
		return nil, fmt.Errorf("failed to save report %q: %w", filename, err)
	}
	return report, nil
}
