// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

package main

import (
	"flag"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"testing"

	"github.com/google/subcommands"
)

var (
	markdownPipeTableRE = regexp.MustCompile(`(?m)^\s*\|.*\|\s*$`)
	markdownGridTableRE = regexp.MustCompile(`(?m)^\s*\+[-=+]+\+\s*$`)
	markdownLinkRE      = regexp.MustCompile(`\[[^\]]+\]\(([^)#]+)(?:#[^)]*)?\)`)
	inlineCommandRE     = regexp.MustCompile("`((?:fx\\s+)?check-licenses\\s+[^`]+)`")
	subcommandTokenRE   = regexp.MustCompile(`^[a-z][a-z0-9_-]*$`)
)

type cliFlagMeta struct {
	isBool bool
}

type cliCommandNode struct {
	name     string
	flags    map[string]cliFlagMeta
	children map[string]*cliCommandNode
}

func extractFlags(cmd subcommands.Command) map[string]cliFlagMeta {
	fs := flag.NewFlagSet(cmd.Name(), flag.ContinueOnError)
	cmd.SetFlags(fs)
	out := map[string]cliFlagMeta{
		"h":    {isBool: true},
		"help": {isBool: true},
	}
	fs.VisitAll(func(f *flag.Flag) {
		isBool := false
		if bf, ok := f.Value.(interface{ IsBoolFlag() bool }); ok {
			isBool = bf.IsBoolFlag()
		}
		out[f.Name] = cliFlagMeta{isBool: isBool}
	})
	return out
}

func newNode(cmd subcommands.Command, children ...subcommands.Command) *cliCommandNode {
	n := &cliCommandNode{
		name:     cmd.Name(),
		flags:    extractFlags(cmd),
		children: make(map[string]*cliCommandNode, len(children)),
	}
	for _, child := range children {
		n.children[child.Name()] = newNode(child)
	}
	return n
}

func liveCommandTree() map[string]*cliCommandNode {
	top := []*cliCommandNode{
		newNode(subcommands.NewCommander(flag.NewFlagSet("check-licenses", flag.ContinueOnError), "check-licenses").HelpCommand()),
		newNode(&GenerateCommand{}),
		newNode(&ValidateCommand{}),
		newNode(&FixCommand{}),
		newNode(&ClassifyCommand{}),
		newNode(
			&ProjectCommand{},
			&ProjectCheckCommand{},
			&ProjectInfoCommand{},
			&ProjectListCommand{},
			&ProjectUpdateCommand{},
		),
		newNode(
			&ReadmeCommand{},
			&ReadmeFormatCommand{},
			&ReadmeCheckCommand{},
			&ReadmeListCommand{},
		),
		newNode(
			&CopyrightCommand{},
			&CopyrightAddCommand{},
			&CopyrightCheckCommand{},
		),
		newNode(
			&PolicyCommand{},
			&PolicyAddCommand{},
		),
		newNode(
			&AllowlistCommand{},
			&AllowlistAddCommand{},
		),
	}
	tree := make(map[string]*cliCommandNode, len(top))
	for _, n := range top {
		tree[n.name] = n
	}
	return tree
}

func packageRootFS(t *testing.T) fs.FS {
	t.Helper()
	for _, dir := range []string{"docs_contract_test_data", ".", ".."} {
		if _, err := os.Stat(filepath.Join(dir, "AGENTS.md")); err == nil {
			return os.DirFS(dir)
		}
	}
	t.Fatalf("could not locate tools/check-licenses package root containing AGENTS.md")
	return nil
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
		if strings.ContainsAny(doc, "\u2013\u2014") {
			t.Errorf("%s contains Unicode en-dash or em-dash; use plain ASCII punctuation", path)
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
	if wantMin := 20; seen < wantMin {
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
	tree := liveCommandTree()

	var totalCmds int
	documentedInCLIGuide := make(map[string]bool)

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
			tokens := splitCommandTokens(command)
			idx := 0
			if len(tokens) > 0 && tokens[0] == "fx" {
				idx = 1
			}
			if len(tokens) <= idx+1 || tokens[idx] != "check-licenses" {
				continue
			}
			rest := tokens[idx+1:]
			if len(rest) == 0 || !subcommandTokenRE.MatchString(rest[0]) {
				continue
			}

			topName := rest[0]
			node, ok := tree[topName]
			if !ok {
				t.Errorf("%s: %q references unknown subcommand %q", path, command, topName)
				continue
			}
			totalCmds++
			cmdPath := topName
			i := 1

			for i < len(rest) {
				tok := stripOptionalBrackets(rest[i])
				if tok == "" || tok == "--" {
					break
				}
				if strings.HasPrefix(tok, "-") && tok != "-" {
					name, hasEq := parseFlagName(tok)
					if name == "" {
						i++
						continue
					}
					meta, valid := node.flags[name]
					if !valid {
						t.Errorf("%s: %q uses unknown flag -%s for subcommand %q", path, command, name, cmdPath)
						i++
						continue
					}
					i++
					if !meta.isBool && !hasEq && i < len(rest) {
						i++
					}
					continue
				}
				if len(node.children) > 0 {
					if subcommandTokenRE.MatchString(tok) {
						child, ok := node.children[tok]
						if !ok {
							t.Errorf("%s: %q references unknown nested subcommand %q under %q", path, command, tok, cmdPath)
							break
						}
						node = child
						cmdPath = cmdPath + " " + tok
						i++
						continue
					}
				}
				// Remaining tokens are positional arguments (e.g. file paths).
				break
			}

			if path == "docs/users/cli.md" {
				documentedInCLIGuide[cmdPath] = true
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

	for _, top := range tree {
		if len(top.children) == 0 {
			if !documentedInCLIGuide[top.name] {
				t.Errorf("docs/users/cli.md does not document subcommand %q", top.name)
			}
			continue
		}
		for _, child := range top.children {
			full := top.name + " " + child.name
			if !documentedInCLIGuide[full] {
				t.Errorf("docs/users/cli.md does not document nested subcommand %q", full)
			}
		}
	}
}

func stripOptionalBrackets(tok string) string {
	tok = strings.TrimPrefix(tok, "[")
	tok = strings.TrimSuffix(tok, "]")
	return tok
}

func parseFlagName(tok string) (string, bool) {
	trimmed := strings.TrimLeft(tok, "-")
	if trimmed == "" {
		return "", false
	}
	if name, _, ok := strings.Cut(trimmed, "="); ok {
		return name, true
	}
	return trimmed, false
}

func splitCommandTokens(cmd string) []string {
	var tokens []string
	var cur strings.Builder
	inQuote := byte(0)
	for i := 0; i < len(cmd); i++ {
		c := cmd[i]
		if inQuote != 0 {
			if c == inQuote {
				inQuote = 0
			} else {
				cur.WriteByte(c)
			}
			continue
		}
		switch c {
		case '"', '\'':
			inQuote = c
		case ' ', '\t', '\n', '\r':
			if cur.Len() > 0 {
				tokens = append(tokens, cur.String())
				cur.Reset()
			}
		default:
			cur.WriteByte(c)
		}
	}
	if cur.Len() > 0 {
		tokens = append(tokens, cur.String())
	}
	return tokens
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
		if strings.HasPrefix(code, "fx check-licenses ") || strings.HasPrefix(code, "check-licenses ") {
			cmds = append(cmds, code)
		}
	}
	return cmds
}
