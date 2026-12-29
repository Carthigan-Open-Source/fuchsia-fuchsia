// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package classify

import (
	"bufio"
	"bytes"
	"context"
	"fmt"
	"log"
	"os"
	"path/filepath"
	"runtime"
	"sort"
	"strings"
	"sync"
	"unicode/utf8"

	classifierLib "github.com/google/licenseclassifier/v2"

	"go.fuchsia.dev/fuchsia/tools/check-licenses/metrics"
	"go.fuchsia.dev/fuchsia/tools/check-licenses/pipeline"
)

// Classifier implements pipeline.Classifier using a clean, stateless implementation
// of the Google License Classifier (v2). It does not rely on any legacy global state.
type Classifier struct {
	// The underlying Google License Classifier instance.
	Engine *classifierLib.Classifier

	// Map of extensions to classify. If empty, all files are classified.
	TargetExtensions map[string]bool
}

// NewClassifier creates a new, state-free classifier worker.
func NewClassifier(config Config) (*Classifier, error) {
	threshold := config.Threshold
	if threshold == 0.0 {
		threshold = 0.8 // default
	}

	engine := classifierLib.NewClassifier(threshold)

	for _, path := range config.PatternDirs {
		if err := engine.LoadLicenses(path); err != nil {
			return nil, fmt.Errorf("failed to load custom license patterns from %s: %w", path, err)
		}
	}

	targetExtensions := config.TargetExtensions
	if targetExtensions == nil {
		targetExtensions = make(map[string]bool)
	}

	return &Classifier{
		Engine:           engine,
		TargetExtensions: targetExtensions,
	}, nil
}

// Run listens to the input channel of FilteredProjects, reads and normalizes each file,
// executes the classification engine, and emits a ClassifiedFile struct.
func (c *Classifier) Run(ctx context.Context, in <-chan pipeline.FilteredProject) (<-chan pipeline.ClassifiedFile, error) {
	out := make(chan pipeline.ClassifiedFile, 100)

	go func() {
		defer close(out)
		defer metrics.AnalyzeDuration.Track()()

		numWorkers := runtime.NumCPU()
		if numWorkers < 1 {
			numWorkers = 1
		}
		var wg sync.WaitGroup
		wg.Add(numWorkers)

		for i := 0; i < numWorkers; i++ {
			go func() {
				defer wg.Done()
				for proj := range in {
					readmePath := ""
					if proj.Readme != nil {
						readmePath = proj.Readme.Path
					}
					isFirstParty := proj.IsFirstParty()

					for _, fileInfo := range proj.Files {
						path := fileInfo.Path
						if ctx.Err() != nil {
							return
						}

						metrics.TotalFilesProcessed.Inc()

						ext := filepath.Ext(path)
						if fileInfo.IsNonLicense {
							metrics.FilesProcessed.Inc(ext, "skipped_non_license")
							// Emit an unclassified file
							select {
							case <-ctx.Done():
								return
							case out <- pipeline.ClassifiedFile{Path: path, ProjectRoot: proj.RootPath, IsLicenseFile: false, ReadmePath: readmePath, IsFirstParty: isFirstParty}:
							}
							continue
						}

						// If TargetExtensions is configured, skip files that don't match.
						// Always classify explicitly declared license files (fileInfo.IsLicenseFile)
						// and files whose filename looks like a dedicated license file (e.g.,
						// LICENSE, NOTICE, COPYING). Skip the filename heuristic for files whose
						// extension is in TargetExtensions so source/script files are classified
						// normally for copyright/license headers without being forced into
						// IsLicenseFile = true (AllLicenseTextsMustBeRecognized).
						isTargetExt := ext != "" && (c.TargetExtensions[ext] || c.TargetExtensions[strings.ToLower(ext)])
						isLicense := fileInfo.IsLicenseFile || (!isTargetExt && IsLicenseFilename(path))
						if len(c.TargetExtensions) > 0 && !isLicense && !isTargetExt {
							metrics.FilesProcessed.Inc(ext, "skipped_extension")
							// Emit an unclassified file
							select {
							case <-ctx.Done():
								return
							case out <- pipeline.ClassifiedFile{Path: path, ProjectRoot: proj.RootPath, IsLicenseFile: isLicense, ReadmePath: readmePath, IsFirstParty: isFirstParty}:
							}
							continue
						}

						classified, err := c.ClassifyFile(path, proj.RootPath, isLicense, fileInfo.LicenseParser)
						if err != nil {
							log.Printf("Failed to read/classify file %s: %v\n", path, err)
							continue
						}
						classified.ReadmePath = readmePath
						classified.IsFirstParty = isFirstParty

						metrics.FilesProcessed.Inc(ext, "classified")

						if classified.IsLicenseFile {
							metrics.LicenseFilesFound.Inc()
						} else if len(classified.Matches) > 0 {
							metrics.SourceFilesWithLicenses.Inc()
						}

						select {
						case <-ctx.Done():
							return
						case out <- *classified:
						}
					}
				}
			}()
		}
		wg.Wait()
	}()

	return out, nil
}

// extractLines returns a zero-allocation slice of the original byte array
// containing only the specified 1-based start and end lines.
func extractLines(data []byte, startLine, endLine int) []byte {
	if startLine <= 0 || endLine < startLine || len(data) == 0 {
		return data
	}

	startByte := 0
	currentLine := 1

	// Find the start byte offset
	for i := 0; i < len(data) && currentLine < startLine; i++ {
		if data[i] == '\n' {
			currentLine++
			startByte = i + 1
		}
	}

	// Find the end byte offset
	endByte := startByte
	for i := startByte; i < len(data) && currentLine <= endLine; i++ {
		if data[i] == '\n' {
			currentLine++
		}
		endByte = i + 1
	}

	return data[startByte:endByte]
}

// nonLicenseExtensions lists lowercase file extensions that never represent
// standalone dedicated license text files (except SPDX JSON license files
// ending in ".spdx.json"). Files explicitly declared via "License File:" in
// README.fuchsia bypass IsLicenseFilename through fileInfo.IsLicenseFile.
var nonLicenseExtensions = map[string]bool{
	// Structured data, configuration, IDL, and build files.
	".aidl":  true,
	".bazel": true,
	".bzl":   true,
	".cfg":   true,
	".cmake": true,
	".conf":  true,
	".csv":   true,
	".gn":    true,
	".gni":   true,
	".ini":   true,
	".json":  true,
	".json5": true,
	".lock":  true,
	".proto": true,
	".star":  true,
	".sum":   true,
	".toml":  true,
	".tsv":   true,
	".xml":   true,
	".yaml":  true,
	".yml":   true,

	// Source code and scripts.
	".bat":   true,
	".c":     true,
	".cc":    true,
	".cjs":   true,
	".cml":   true,
	".cpp":   true,
	".cs":    true,
	".css":   true,
	".dart":  true,
	".fidl":  true,
	".go":    true,
	".h":     true,
	".hh":    true,
	".hpp":   true,
	".inc":   true,
	".java":  true,
	".js":    true,
	".jsx":   true,
	".kt":    true,
	".mjs":   true,
	".php":   true,
	".pl":    true,
	".py":    true,
	".rb":    true,
	".rs":    true,
	".scss":  true,
	".sh":    true,
	".sql":   true,
	".swift": true,
	".ts":    true,
	".tsx":   true,

	// Binaries, archives, media, and compiled documents.
	".a":         true,
	".bin":       true,
	".dll":       true,
	".dylib":     true,
	".exe":       true,
	".far":       true,
	".gif":       true,
	".gz":        true,
	".ico":       true,
	".jar":       true,
	".jpeg":      true,
	".jpg":       true,
	".o":         true,
	".pb":        true,
	".pdf":       true,
	".png":       true,
	".pyc":       true,
	".so":        true,
	".svg":       true,
	".tar":       true,
	".textproto": true,
	".tgz":       true,
	".wasm":      true,
	".whl":       true,
	".zip":       true,
}

// IsLicenseFilename returns true if the file name looks like a dedicated license file.
func IsLicenseFilename(path string) bool {
	base := filepath.Base(path)
	ext := strings.ToLower(filepath.Ext(base))
	if nonLicenseExtensions[ext] && !strings.HasSuffix(path, ".spdx.json") {
		return false
	}
	upper := strings.ToUpper(base)
	// Android Soong/Make build directories use empty marker files named
	// MODULE_LICENSE_<LICENSE> (e.g., MODULE_LICENSE_APACHE2,
	// MODULE_LICENSE_BSD, MODULE_LICENSE_MIT) to declare a module's license
	// type without containing any license text.
	if strings.HasPrefix(upper, "MODULE_LICENSE_") {
		return false
	}
	return strings.Contains(upper, "LICENSE") || strings.Contains(upper, "NOTICE") || strings.Contains(upper, "COPYING")
}

// readFile reads a file from disk. For known license files (like LICENSE or NOTICE),
// it reads the entire file. For standard source files (like .cc or .py), it attempts
// to extract only the comment header at the top of the file to save CPU and memory
// without risk of truncating mid-word.
// Returns the extracted bytes and an error.
func (c *Classifier) ReadFile(path string, isLicense bool) ([]byte, error) {
	// Explicit license files must be read in their entirety
	if isLicense {
		return os.ReadFile(path)
	}

	// For standard source files, extract the semantic comment header
	f, err := os.Open(path)
	if err != nil {
		return nil, err
	}
	defer f.Close()

	var buf bytes.Buffer
	scanner := bufio.NewScanner(f)

	// A basic heuristic: if we hit a blank line or a line that isn't a comment
	// (or shebang) within the first 100 lines, we assume the copyright header is over.
	lineCount := 0
	inHeader := true

	for scanner.Scan() && inHeader && lineCount < 150 {
		line := scanner.Text()
		trimmed := strings.TrimSpace(line)

		// Let blank lines pass through if they are near the top,
		// but don't count them as breaking the header unless we've seen text
		if trimmed == "" {
			buf.WriteString(line + "\n")
			lineCount++
			continue
		}

		// Comment prefixes common in Fuchsia
		isComment := strings.HasPrefix(trimmed, "//") ||
			strings.HasPrefix(trimmed, "#") ||
			strings.HasPrefix(trimmed, "/*") ||
			strings.HasPrefix(trimmed, "*") ||
			strings.HasPrefix(trimmed, "<!--")

		if isComment {
			buf.WriteString(line + "\n")
		} else {
			// We hit actual source code, the header is over.
			inHeader = false
		}
		lineCount++
	}

	if err := scanner.Err(); err != nil {
		return nil, err
	}

	// If we somehow didn't find any comments, fallback to just returning
	// what we read so far to prevent missing a weirdly formatted license.
	return buf.Bytes(), nil
}

// windows1252 is a lookup table used to translate the upper 128 bytes (0x80 to 0xFF)
// of the legacy Windows-1252 character encoding into modern Unicode code points.
var windows1252 = [128]rune{
	0x20AC, 0xFFFD, 0x201A, 0x0192, 0x201E, 0x2026, 0x2020, 0x2021,
	0x02C6, 0x2030, 0x0160, 0x2039, 0x0152, 0xFFFD, 0x017D, 0xFFFD,
	0xFFFD, 0x2018, 0x2019, 0x201C, 0x201D, 0x2022, 0x2013, 0x2014,
	0x02DC, 0x2122, 0x0161, 0x203A, 0x0153, 0xFFFD, 0x017E, 0x0178,
	0x00A0, 0x00A1, 0x00A2, 0x00A3, 0x00A4, 0x00A5, 0x00A6, 0x00A7,
	0x00A8, 0x00A9, 0x00AA, 0x00AB, 0x00AC, 0x00AD, 0x00AE, 0x00AF,
	0x00B0, 0x00B1, 0x00B2, 0x00B3, 0x00B4, 0x00B5, 0x00B6, 0x00B7,
	0x00B8, 0x00B9, 0x00BA, 0x00BB, 0x00BC, 0x00BD, 0x00BE, 0x00BF,
	0x00C0, 0x00C1, 0x00C2, 0x00C3, 0x00C4, 0x00C5, 0x00C6, 0x00C7,
	0x00C8, 0x00C9, 0x00CA, 0x00CB, 0x00CC, 0x00CD, 0x00CE, 0x00CF,
	0x00D0, 0x00D1, 0x00D2, 0x00D3, 0x00D4, 0x00D5, 0x00D6, 0x00D7,
	0x00D8, 0x00D9, 0x00DA, 0x00DB, 0x00DC, 0x00DD, 0x00DE, 0x00DF,
	0x00E0, 0x00E1, 0x00E2, 0x00E3, 0x00E4, 0x00E5, 0x00E6, 0x00E7,
	0x00E8, 0x00E9, 0x00EA, 0x00EB, 0x00EC, 0x00ED, 0x00EE, 0x00EF,
	0x00F0, 0x00F1, 0x00F2, 0x00F3, 0x00F4, 0x00F5, 0x00F6, 0x00F7,
	0x00F8, 0x00F9, 0x00FA, 0x00FB, 0x00FC, 0x00FD, 0x00FE, 0x00FF,
}

// forceUTF8 checks if the provided byte slice is valid UTF-8.
// If not, it assumes Windows-1252 and decodes it.
func forceUTF8(data []byte) []byte {
	if utf8.Valid(data) {
		return data
	}

	var buf bytes.Buffer
	for _, b := range data {
		if b < 0x80 {
			buf.WriteByte(b)
		} else {
			buf.WriteRune(windows1252[b-0x80])
		}
	}
	return buf.Bytes()
}

// ClassifyFile reads a file from disk, normalizes it, chunks it, and runs the classification engine.
func (c *Classifier) ClassifyFile(path string, projectRoot string, isLicense bool, parser string) (*pipeline.ClassifiedFile, error) {
	// 1. Read the file (with truncation logic)
	rawBytes, err := c.ReadFile(path, isLicense)
	if err != nil {
		return nil, err
	}

	// 2. Normalize text to UTF-8
	normalizedText := forceUTF8(rawBytes)

	// 3. Chunk the text based on the file-level LicenseParser
	var chunks [][]byte
	if parser == "" {
		parser = "Single License" // Default parser behavior
	}
	if parser == "Single License" && filepath.Base(path) == "NOTICE.fuchsia" {
		parser = "Fuchsia"
	}

	if strings.HasPrefix(parser, "Delimiter: ") {
		delim := strings.TrimPrefix(parser, "Delimiter: ")
		if len(delim) > 0 {
			blocks := bytes.Split(normalizedText, []byte(delim))
			for _, block := range blocks {
				block = bytes.TrimSpace(block)
				if len(block) > 0 {
					chunks = append(chunks, block)
				}
			}
			chunks = deduplicateChunks(chunks)
		}
	} else {
		switch parser {
		case "Android":
			chunks = parseAndroid(normalizedText)
		case "Chromium":
			chunks = parseChromium(normalizedText)
		case "Flutter":
			chunks = parseFlutter(normalizedText)
		case "Fuchsia":
			chunks = parseFuchsia(normalizedText)
		case "Google":
			chunks = parseGoogle(normalizedText)
		case "OneDelimiter":
			chunks = parseOneDelimiter(normalizedText)
		default:
			chunks = [][]byte{normalizedText}
		}
	}

	// 4. Classify each chunk and extract data
	var matches []pipeline.LicenseMatch
	for _, chunk := range chunks {
		func() {
			defer metrics.ClassifierDuration.Track()()
			results := c.Engine.Match(chunk)
			var chunkMatches []pipeline.LicenseMatch
			for _, match := range results.Matches {
				if match.Name != "" && !strings.HasPrefix(match.MatchType, "_") {
					metrics.LicenseDetected.Inc(match.Name, "unrecognized", "unrecognized")
					chunkMatches = append(chunkMatches, pipeline.LicenseMatch{
						SPDXID:      match.Name,
						MatchType:   match.MatchType,
						PatternName: match.Variant,
						StartLine:   match.StartLine,
						EndLine:     match.EndLine,
					})
				}
			}

			sort.SliceStable(chunkMatches, func(i, j int) bool {
				if chunkMatches[i].StartLine != chunkMatches[j].StartLine {
					return chunkMatches[i].StartLine < chunkMatches[j].StartLine
				}
				return chunkMatches[i].EndLine < chunkMatches[j].EndLine
			})

			lines := bytes.Split(chunk, []byte("\n"))
			for i := range chunkMatches {
				startLine := chunkMatches[i].StartLine
				if chunkMatches[i].IsLicense() {
					minLine := 1
					for j := 0; j < i; j++ {
						if chunkMatches[j].IsLicense() && chunkMatches[j].EndLine < startLine && chunkMatches[j].EndLine >= minLine {
							minLine = chunkMatches[j].EndLine + 1
						}
					}
					startLine = expandNoticeStartLine(lines, startLine, minLine)
				}
				chunkMatches[i].Text = extractLines(chunk, startLine, chunkMatches[i].EndLine)
			}
			matches = append(matches, chunkMatches...)
		}()
	}

	return &pipeline.ClassifiedFile{
		Path:          path,
		ProjectRoot:   projectRoot,
		IsLicenseFile: isLicense,
		AnalyzedText:  normalizedText,
		Matches:       matches,
	}, nil
}

// isCPreprocessorOrShebang returns true if a trimmed '#'-prefixed line is a
// shebang (#!) or a C/C++ preprocessor directive rather than a license comment.
func isCPreprocessorOrShebang(trimmed string) bool {
	if strings.HasPrefix(trimmed, "#!") {
		return true
	}
	directives := []string{
		"#ifndef", "#define", "#include", "#pragma", "#ifdef", "#if ", "#elif", "#else", "#endif", "#error", "#undef",
	}
	for _, d := range directives {
		if strings.HasPrefix(trimmed, d) {
			return true
		}
	}
	return false
}

// lineContainsCopyright returns true if line contains a copyright indicator.
func lineContainsCopyright(line []byte) bool {
	lower := strings.ToLower(string(line))
	return strings.Contains(lower, "copyright") || strings.Contains(lower, "(c)") || strings.Contains(lower, "©")
}

// linesContainCopyright returns true if any line in slice contains a copyright indicator.
func linesContainCopyright(slice [][]byte) bool {
	for _, line := range slice {
		if lineContainsCopyright(line) {
			return true
		}
	}
	return false
}

// isCommentParagraphBreak returns true if line contains only whitespace, comment
// delimiters ("/*", "*", "*/", "//", "///", "//!", "#"), and optional horizontal
// divider punctuation ("-", "=", "*", "_", "~").
func isCommentParagraphBreak(line []byte) bool {
	trimmed := strings.TrimSpace(string(line))
	switch {
	case strings.HasPrefix(trimmed, "/*"):
		trimmed = strings.TrimPrefix(trimmed, "/*")
		trimmed = strings.TrimSuffix(trimmed, "*/")
	case strings.HasPrefix(trimmed, "*"):
		trimmed = strings.TrimPrefix(trimmed, "*")
	case strings.HasPrefix(trimmed, "//!"):
		trimmed = strings.TrimPrefix(trimmed, "//!")
	case strings.HasPrefix(trimmed, "///"):
		trimmed = strings.TrimPrefix(trimmed, "///")
	case strings.HasPrefix(trimmed, "//"):
		trimmed = strings.TrimPrefix(trimmed, "//")
	case strings.HasPrefix(trimmed, "#"):
		trimmed = strings.TrimPrefix(trimmed, "#")
	}
	return strings.Trim(trimmed, "-=*_~ \t") == ""
}

// trimLeadingNonCopyrightParagraphs trims leading documentation or changelog paragraphs
// separated by blank/divider comment lines before the copyright header in [blockStart, matchStartLine).
// This avoids pulling unrelated file-level prose into NOTICE.fuchsia blocks, which causes
// downstream classifiers (such as identify_license) to flag the prose as unidentified.
func trimLeadingNonCopyrightParagraphs(lines [][]byte, blockStart int, matchStartLine int) int {
	if blockStart >= matchStartLine {
		return blockStart
	}

	// Find the first line containing a copyright indicator before matchStartLine.
	anchorLine := 0
	for lineNum := blockStart; lineNum < matchStartLine; lineNum++ {
		if lineContainsCopyright(lines[lineNum-1]) {
			anchorLine = lineNum
			break
		}
	}

	var paraStart int
	if anchorLine > 0 {
		// Walk backwards from the first copyright line to the start of its paragraph.
		paraStart = anchorLine
		for lineNum := anchorLine - 1; lineNum >= blockStart; lineNum-- {
			if isCommentParagraphBreak(lines[lineNum-1]) {
				break
			}
			paraStart = lineNum
		}
	} else {
		// No copyright indicator before matchStartLine: keep only an immediately
		// attached non-blank paragraph directly above matchStartLine.
		paraStart = matchStartLine
		for lineNum := matchStartLine - 1; lineNum >= blockStart; lineNum-- {
			if isCommentParagraphBreak(lines[lineNum-1]) {
				break
			}
			paraStart = lineNum
		}
	}

	// If nothing non-blank preceded paraStart inside this comment block (for example,
	// an opening "/*" line directly above the copyright notice), keep blockStart so
	// the comment opener remains attached.
	for lineNum := blockStart; lineNum < paraStart; lineNum++ {
		if !isCommentParagraphBreak(lines[lineNum-1]) {
			return paraStart
		}
	}
	return blockStart
}

// expandPrecedingCopyrightBlockComment checks whether a C-style block comment starting at
// startLine (which does not itself contain a copyright line before matchStartLine) is
// immediately preceded by an adjacent /* ... */ comment block containing a copyright notice.
func expandPrecedingCopyrightBlockComment(lines [][]byte, startLine int, matchStartLine int, minLine int) int {
	if startLine <= minLine || linesContainCopyright(lines[startLine-1:matchStartLine]) {
		return startLine
	}
	prevEnd := startLine - 1
	if prevEnd < minLine || !strings.HasSuffix(strings.TrimSpace(string(lines[prevEnd-1])), "*/") {
		return startLine
	}
	prevStart := 0
	for lineNum := prevEnd; lineNum >= minLine; lineNum-- {
		trimmed := strings.TrimSpace(string(lines[lineNum-1]))
		if lineNum < prevEnd && strings.HasSuffix(trimmed, "*/") {
			break
		}
		if strings.HasPrefix(trimmed, "/*") {
			prevStart = lineNum
			break
		}
		if strings.HasPrefix(trimmed, "*") || trimmed == "" {
			continue
		}
		break
	}
	if prevStart >= minLine && linesContainCopyright(lines[prevStart-1:prevEnd]) {
		return prevStart
	}
	return startLine
}

// expandNoticeStartLine walks backwards from matchStartLine (1-based) down to minLine (1-based)
// to include preceding copyright and authorship lines within the same comment block.
func expandNoticeStartLine(lines [][]byte, matchStartLine int, minLine int) int {
	if matchStartLine <= 1 || matchStartLine > len(lines) {
		return matchStartLine
	}
	if minLine < 1 {
		minLine = 1
	}
	if minLine >= matchStartLine {
		return matchStartLine
	}

	firstLine := strings.TrimSpace(string(lines[matchStartLine-1]))
	startLine := matchStartLine

	switch {
	case strings.HasPrefix(firstLine, "/*"):
		// The match already begins on the opening line of a C-style block comment.
		// Check if an immediately adjacent preceding /* ... */ block holds the copyright line.
		startLine = expandPrecedingCopyrightBlockComment(lines, startLine, matchStartLine, minLine)

	case strings.HasPrefix(firstLine, "*"):
		// Inside a C-style /* ... */ block comment. Walk backwards to the opening /*.
		for lineNum := matchStartLine - 1; lineNum >= minLine; lineNum-- {
			trimmed := strings.TrimSpace(string(lines[lineNum-1]))
			if strings.HasSuffix(trimmed, "*/") {
				break
			}
			if strings.HasPrefix(trimmed, "/*") {
				startLine = lineNum
				break
			}
			if strings.HasPrefix(trimmed, "*") || trimmed == "" {
				startLine = lineNum
				continue
			}
			break
		}
		// If we reached the opening /* of this block comment, check if an immediately
		// adjacent preceding /* ... */ block holds the copyright line.
		if strings.HasPrefix(strings.TrimSpace(string(lines[startLine-1])), "/*") {
			startLine = expandPrecedingCopyrightBlockComment(lines, startLine, matchStartLine, minLine)
		}
		// If we stopped at minLine inside a shared block comment without hitting /*,
		// skip any leading empty '*' or blank lines before the copyright header.
		for startLine < matchStartLine {
			trimmed := strings.TrimSpace(string(lines[startLine-1]))
			if trimmed == "*" || trimmed == "" {
				startLine++
				continue
			}
			break
		}

	case strings.HasPrefix(firstLine, "//"):
		// Contiguous // line-comment block.
		for lineNum := matchStartLine - 1; lineNum >= minLine; lineNum-- {
			trimmed := strings.TrimSpace(string(lines[lineNum-1]))
			if strings.HasPrefix(trimmed, "//") {
				startLine = lineNum
				continue
			}
			break
		}
		for startLine < matchStartLine {
			if isCommentParagraphBreak(lines[startLine-1]) {
				startLine++
				continue
			}
			break
		}

	case strings.HasPrefix(firstLine, "#"):
		// Contiguous # line-comment block (excluding shebangs and C preprocessor directives).
		for lineNum := matchStartLine - 1; lineNum >= minLine; lineNum-- {
			trimmed := strings.TrimSpace(string(lines[lineNum-1]))
			if strings.HasPrefix(trimmed, "#") && !isCPreprocessorOrShebang(trimmed) {
				startLine = lineNum
				continue
			}
			break
		}
		for startLine < matchStartLine {
			if isCommentParagraphBreak(lines[startLine-1]) {
				startLine++
				continue
			}
			break
		}
	}

	return trimLeadingNonCopyrightParagraphs(lines, startLine, matchStartLine)
}
