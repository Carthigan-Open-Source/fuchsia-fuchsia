// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Package owners parses OWNERS files and resolves directory ownership in a
// Fuchsia checkout.
package owners

import (
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
)

// An OWNERS file can import another OWNERS file using a line of the form
// `include /path/to/other/OWNERS`.
var includeRegex = regexp.MustCompile(`^include (\S+)$`)

// OWNERS file lines that match this regex (a very crude email matcher) will be
// considered to represent owners.
var ownerRegex = regexp.MustCompile(`^\S+@\S+$`)

// Find walks up from relDir toward checkoutDir, stopping before the checkout
// root, and returns the owners from the nearest non-empty OWNERS file.
func Find(checkoutDir, relDir string) ([]string, error) {
	currentDir := filepath.Join(checkoutDir, filepath.FromSlash(relDir))

	// Give up if we reach the checkout root before finding an OWNERS file. We
	// want to avoid falling back to global owners since global owners are for
	// large-scale change reviews and are not responsible for arbitrary
	// subdirectories.
	for loopDir := currentDir; loopDir != checkoutDir; loopDir = filepath.Dir(loopDir) {
		foundOwners, err := loadOwners(filepath.Join(loopDir, "OWNERS"), checkoutDir)
		if err != nil {
			return nil, err
		}
		if len(foundOwners) > 0 {
			return foundOwners, nil
		}
	}
	return nil, nil
}

func loadOwners(ownersFile, checkoutDir string) ([]string, error) {
	queue := []string{ownersFile}
	visitedFiles := make(map[string]bool)
	seenOwners := make(map[string]bool)
	var foundOwners []string

	for len(queue) > 0 {
		currFile := queue[0]
		queue = queue[1:]
		cleanPath := filepath.Clean(currFile)
		if visitedFiles[cleanPath] {
			continue
		}
		visitedFiles[cleanPath] = true

		b, err := os.ReadFile(currFile)
		if err != nil {
			// Ignore missing OWNERS files.
			if errors.Is(err, fs.ErrNotExist) {
				continue
			}
			return foundOwners, err
		}
		for _, line := range strings.Split(string(b), "\n") {
			includeMatches := includeRegex.FindStringSubmatch(line)
			ownerMatch := ownerRegex.FindString(line)
			if includeMatches != nil {
				includedFileParts := strings.Split(strings.TrimLeft(includeMatches[1], "/"), "/")
				var includedPath string
				// Included paths can be relative.
				if strings.HasPrefix(includedFileParts[0], ".") {
					includedPath, err = filepath.Abs(filepath.Join(filepath.Dir(currFile), filepath.Join(includedFileParts...)))
					if err != nil {
						return nil, fmt.Errorf("reading included lines in OWNERS file: %v", err)
					}
				} else {
					includedPath = filepath.Join(checkoutDir, filepath.Join(includedFileParts...))
				}
				queue = append(queue, includedPath)
			}
			if ownerMatch != "" && !seenOwners[line] {
				seenOwners[line] = true
				foundOwners = append(foundOwners, line)
			}
		}
	}
	return foundOwners, nil
}
