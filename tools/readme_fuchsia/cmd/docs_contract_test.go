// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"io/fs"
	"os"
	"path/filepath"
	"reflect"
	"regexp"
	"strings"
	"testing"

	"go.fuchsia.dev/fuchsia/tools/readme_fuchsia"
)

var (
	markdownPipeTableRE = regexp.MustCompile(`(?m)^\s*\|.*\|\s*$`)
	markdownGridTableRE = regexp.MustCompile(`(?m)^\s*\+[-=+]+\+\s*$`)
	markdownLinkRE      = regexp.MustCompile(`\[[^\]]+\]\(([^)#]+)(?:#[^)]*)?\)`)
	inlineCommandRE     = regexp.MustCompile("`((?:fx )?readme_fuchsia [^`]+)`")
	flagRE              = regexp.MustCompile(`(?:^|[\s\[|])--?([a-z][a-z0-9_-]*)`)
	subcommandRE        = regexp.MustCompile(`^[a-z][a-z|-]*$`)
)

func packageRootFS(t *testing.T) fs.FS {
	t.Helper()
	for _, dir := range []string{"docs_contract_test_data", ".", ".."} {
		if _, err := os.Stat(filepath.Join(dir, "AGENTS.md")); err == nil {
			return os.DirFS(dir)
		}
	}
	t.Fatalf("could not locate tools/readme_fuchsia package root containing AGENTS.md")
	return nil
}

func TestTemplateMatchesSchema(t *testing.T) {
	rootFS := packageRootFS(t)
	raw, err := fs.ReadFile(rootFS, "README.fuchsia.template")
	if err != nil {
		t.Fatalf("ReadFile(README.fuchsia.template) failed: %v", err)
	}

	readmes, err := readme_fuchsia.Parse(raw)
	if err != nil {
		t.Fatalf("Parse(README.fuchsia.template) failed: %v", err)
	}
	if len(readmes) != 1 {
		t.Fatalf("Parse(README.fuchsia.template) returned %d blocks, want 1", len(readmes))
	}
	if len(readmes[0].UnknownFields) != 0 {
		t.Errorf("README.fuchsia.template contains unknown fields: %+v", readmes[0].UnknownFields)
	}

	wantOrder := canonicalSchemaDirectives()
	gotOrder := templateDirectiveKeys(string(raw))

	if len(gotOrder) != len(wantOrder) {
		t.Fatalf("README.fuchsia.template directive count = %d (%v), want %d (%v)", len(gotOrder), gotOrder, len(wantOrder), wantOrder)
	}
	for i := range wantOrder {
		if gotOrder[i] != wantOrder[i] {
			t.Errorf("README.fuchsia.template directive[%d] = %q, want %q (full got=%v, want=%v)", i, gotOrder[i], wantOrder[i], gotOrder, wantOrder)
		}
	}
}

func TestDocsNoMarkdownTablesAndIndexed(t *testing.T) {
	rootFS := packageRootFS(t)
	agentsRaw, err := fs.ReadFile(rootFS, "AGENTS.md")
	if err != nil {
		t.Fatalf("ReadFile(AGENTS.md) failed: %v", err)
	}
	indexSection, ok := documentationIndexSection(string(agentsRaw))
	if !ok {
		t.Fatalf("AGENTS.md missing '## Documentation Index' section")
	}

	var seen int
	err = fs.WalkDir(rootFS, ".", func(path string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() || !strings.HasSuffix(path, ".md") {
			return nil
		}
		seen++

		raw, err := fs.ReadFile(rootFS, path)
		if err != nil {
			return err
		}
		doc := string(raw)
		if strings.TrimSpace(doc) == "" {
			t.Errorf("%s is empty", path)
		}
		if match := markdownPipeTableRE.FindString(doc); match != "" {
			t.Errorf("%s contains forbidden Markdown pipe table line %q", path, match)
		}
		if match := markdownGridTableRE.FindString(doc); match != "" {
			t.Errorf("%s contains forbidden Markdown grid table line %q", path, match)
		}
		if !strings.Contains(indexSection, "("+path+")") {
			t.Errorf("AGENTS.md Documentation Index missing link to %s", path)
		}
		return nil
	})
	if err != nil {
		t.Fatalf("WalkDir(packageRootFS) failed: %v", err)
	}
	for _, m := range markdownLinkRE.FindAllStringSubmatch(indexSection, -1) {
		target := strings.TrimSpace(m[1])
		if target == "" || strings.HasPrefix(target, "/") || strings.HasPrefix(target, "http://") || strings.HasPrefix(target, "https://") {
			continue
		}
		if !strings.HasSuffix(target, ".md") {
			continue
		}
		clean := filepath.ToSlash(filepath.Clean(target))
		if strings.HasPrefix(clean, "..") {
			continue
		}
		if _, err := fs.Stat(rootFS, clean); err != nil {
			t.Errorf("AGENTS.md Documentation Index links %q, which is missing from test data (add new docs to docs_contract_test_data in BUILD.bazel or remove stale links): %v", target, err)
		}
	}
	if wantMin := 9; seen < wantMin {
		t.Errorf("inspected %d Markdown files, want >= %d", seen, wantMin)
	}
}

func documentationIndexSection(doc string) (string, bool) {
	const heading = "## Documentation Index"
	idx := strings.Index(doc, heading)
	if idx == -1 {
		return "", false
	}
	section := doc[idx+len(heading):]
	if next := strings.Index(section, "\n## "); next != -1 {
		section = section[:next]
	}
	return section, true
}

func TestDocsUseRealCLICommandsAndFlags(t *testing.T) {
	rootFS := packageRootFS(t)
	specs := commandSpecs()
	byName := make(map[string]map[string]bool, len(specs))
	for _, s := range specs {
		flags := make(map[string]bool, len(s.flags))
		for _, f := range s.flags {
			flags[f] = true
		}
		byName[s.name] = flags
	}

	var totalCmds int
	documentedInCLIUserGuide := make(map[string]bool)

	err := fs.WalkDir(rootFS, ".", func(path string, d fs.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if d.IsDir() || !strings.HasSuffix(path, ".md") {
			return nil
		}
		raw, err := fs.ReadFile(rootFS, path)
		if err != nil {
			return err
		}
		for _, command := range documentedCommands(string(raw)) {
			subcmds := extractSubcommands(command)
			if len(subcmds) == 0 {
				continue
			}
			totalCmds++
			flags := flagRE.FindAllStringSubmatch(command, -1)
			for _, sub := range subcmds {
				validFlags, ok := byName[sub]
				if !ok {
					t.Errorf("%s: %q references unknown subcommand %q", path, command, sub)
					continue
				}
				if path == "docs/users/cli.md" {
					documentedInCLIUserGuide[sub] = true
				}
				for _, m := range flags {
					if !validFlags[m[1]] {
						t.Errorf("%s: %q uses unknown flag -%s for subcommand %q", path, command, m[1], sub)
					}
				}
			}
		}
		return nil
	})
	if err != nil {
		t.Fatalf("WalkDir(packageRootFS) failed: %v", err)
	}
	if totalCmds == 0 {
		t.Fatalf("expected at least one documented CLI command across Markdown files")
	}

	for _, s := range specs {
		if !documentedInCLIUserGuide[s.name] {
			t.Errorf("docs/users/cli.md does not document subcommand %q", s.name)
		}
	}
}

func canonicalSchemaDirectives() []string {
	t := reflect.TypeOf(readme_fuchsia.Readme{})
	var keys []string
	for i := 0; i < t.NumField(); i++ {
		tag := t.Field(i).Tag.Get("readme")
		if tag == "" || tag == "-" {
			continue
		}
		canonical := strings.Split(tag, ",")[0]
		keys = append(keys, canonical)
	}
	return keys
}

func templateDirectiveKeys(doc string) []string {
	var keys []string
	for _, line := range strings.Split(doc, "\n") {
		if line == "" || strings.HasPrefix(line, " ") || strings.HasPrefix(line, "\t") || strings.HasPrefix(line, "#") {
			continue
		}
		key, _, ok := strings.Cut(line, ":")
		if !ok {
			continue
		}
		keys = append(keys, strings.TrimSpace(key))
	}
	return keys
}

func documentedCommands(doc string) []string {
	var cmds []string
	for _, m := range inlineCommandRE.FindAllStringSubmatch(doc, -1) {
		cmds = append(cmds, m[1])
	}
	inFence := false
	var pending string
	for _, line := range strings.Split(doc, "\n") {
		trimmed := strings.TrimSpace(line)
		if strings.HasPrefix(trimmed, "```") {
			inFence = !inFence
			pending = ""
			continue
		}
		if !inFence {
			continue
		}
		if pending != "" {
			trimmed = pending + " " + trimmed
			pending = ""
		}
		if cont, ok := strings.CutSuffix(trimmed, `\`); ok {
			pending = strings.TrimSpace(cont)
			continue
		}
		code, _, _ := strings.Cut(trimmed, " # ")
		if strings.HasPrefix(code, "fx readme_fuchsia ") || strings.HasPrefix(code, "readme_fuchsia ") {
			cmds = append(cmds, code)
		}
	}
	return cmds
}

func extractSubcommands(command string) []string {
	fields := strings.Fields(command)
	idx := 0
	if len(fields) > 0 && fields[0] == "fx" {
		idx = 1
	}
	if len(fields) <= idx+1 || fields[idx] != "readme_fuchsia" {
		return nil
	}
	sub := fields[idx+1]
	if !subcommandRE.MatchString(sub) {
		return nil
	}
	return strings.Split(sub, "|")
}
