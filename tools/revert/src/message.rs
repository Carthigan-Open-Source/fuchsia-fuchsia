// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::collections::HashSet;

/// Marker separating a rolled commit's message from the roll commit's own footers.
const PRIVATE_MARKER: &str = "---PRIVATE---";

/// Footers emitted exclusively by automated rollers on their own commits.
const ROLLER_FOOTERS: &[&str] = &["Rolled-Repo", "Rolled-Commits", "Roller-URL"];

/// Footers naming the original commit embedded by a roller or Copybara export, marking the end
/// of the rolled commit's footers within a roll commit message.
const ORIGINAL_COMMIT_FOOTERS: &[&str] = &[
    "Original-Reviewed-on",
    "Original-Original-Reviewed-on",
    "Original-Revision",
    "Original-Original-Revision",
];

fn is_footer(key: &str, set: &[&str]) -> bool {
    set.iter().any(|candidate| key.eq_ignore_ascii_case(candidate))
}

/// `[NoRollback]` marker parsed from a commit message's subject and/or footers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoRollback {
    /// True if the unwrapped subject carries a `[NoRollback]` bracket tag (with an even number of
    /// leading `Revert` wrappers).
    pub subject_tag: bool,
    /// Justification text(s) collected from unquoted `NoRollback:` / `No-Rollback-Justification:`
    /// footers across the commit message.
    pub justifications: Vec<String>,
}

fn is_indented(line: &str) -> bool {
    line.starts_with(' ') || line.starts_with('\t')
}

/// Returns true if `line` is an unindented `KEY=VALUE` trailer (e.g. `FOO=bar`) with an uppercase
/// identifier key (`[A-Z][A-Z0-9_]*`).
fn is_kv_trailer(line: &str) -> bool {
    let Some((key, _)) = line.trim().split_once('=') else {
        return false;
    };
    let mut chars = key.chars();
    chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

fn is_unindented_trailer_line(line: &str) -> bool {
    !is_indented(line)
        && (parse_footer_line(line).is_some()
            || parse_no_rollback_footer_line(line).is_some()
            || is_kv_trailer(line))
}

fn is_footer_paragraph(para: &[&str]) -> bool {
    let [first, rest @ ..] = para else {
        return false;
    };
    is_unindented_trailer_line(first)
        && (rest.iter().any(|l| is_unindented_trailer_line(l))
            || rest.iter().all(|l| is_indented(l)))
}

fn strip_ascii_prefix_ignore_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix).then(|| &s[prefix.len()..])
}

/// Strips mandatory leading whitespace followed by an opening `"` or `\"` wrapper quote.
fn strip_wrapper_open(s: &str) -> Option<&str> {
    if !s.starts_with(char::is_whitespace) {
        return None;
    }
    let trimmed = s.trim_start();
    let after_quote = trimmed.strip_prefix("\\\"").or_else(|| trimmed.strip_prefix('"'))?;
    Some(after_quote.trim_start())
}

/// Unwraps leading `Revert "`, `Revert^N "`, `Reland "`, and `Reapply "` wrappers from `subject`,
/// returning `(revert_count_is_odd, remainder)`.
fn unwrap_subject_wrappers(subject: &str) -> (bool, &str) {
    let mut s = subject.trim_start();
    let mut odd_reverts = false;
    loop {
        let (flips_parity, after_prefix) =
            if let Some(rest) = strip_ascii_prefix_ignore_case(s, "revert") {
                if let Some(after_caret) = rest.strip_prefix('^') {
                    let digits_len = after_caret.bytes().take_while(u8::is_ascii_digit).count();
                    let digits = &after_caret[..digits_len];
                    if !digits.bytes().any(|b| b != b'0') {
                        break;
                    }
                    // Parity of a positive decimal integer depends only on its last digit.
                    let is_odd = (digits.as_bytes()[digits_len - 1] - b'0') % 2 == 1;
                    (is_odd, &after_caret[digits_len..])
                } else {
                    (true, rest)
                }
            } else if let Some(rest) = strip_ascii_prefix_ignore_case(s, "reland")
                .or_else(|| strip_ascii_prefix_ignore_case(s, "reapply"))
            {
                (false, rest)
            } else {
                break;
            };
        let Some(inner) = strip_wrapper_open(after_prefix) else {
            break;
        };
        odd_reverts ^= flips_parity;
        s = inner;
    }
    (odd_reverts, s)
}

fn normalize_no_rollback_token(s: &str) -> String {
    s.chars().filter(|c| !matches!(c, '-' | '_' | ' ')).map(|c| c.to_ascii_lowercase()).collect()
}

fn subject_has_no_rollback_tag(subject: &str) -> bool {
    let (odd_reverts, remainder) = unwrap_subject_wrappers(subject);
    if odd_reverts {
        return false;
    }
    remainder.split('[').skip(1).any(|part| {
        part.split_once(']')
            .is_some_and(|(tag, _)| normalize_no_rollback_token(tag) == "norollback")
    })
}

/// Parses an unindented `NoRollback:` / `No-Rollback-Justification:` footer line, returning the
/// trimmed inline value if the normalized key is `"norollback"` or `"norollbackjustification"`.
fn parse_no_rollback_footer_line(line: &str) -> Option<&str> {
    let (raw_key, raw_val) = line.split_once(':')?;
    if raw_val.starts_with("//") {
        return None;
    }
    let key = raw_key.trim();
    if key.is_empty()
        || !key.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' '))
    {
        return None;
    }
    match normalize_no_rollback_token(key).as_str() {
        "norollback" | "norollbackjustification" => Some(raw_val.trim()),
        _ => None,
    }
}

impl NoRollback {
    /// Scans `raw` for a `[NoRollback]` subject tag and/or unquoted `NoRollback:` /
    /// `No-Rollback-Justification:` footers (including multiline continuations).
    ///
    /// Scans unquoted lines across the entire commit message (including above `---PRIVATE---`),
    /// while stopping multiline justification continuations at blank lines, `>`-quoted lines,
    /// `---PRIVATE---`, unindented footer lines, and unindented `KEY=VALUE` trailers.
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        let lines: Vec<&str> = trimmed.lines().collect();
        if lines.is_empty() {
            return None;
        }

        let subject_tag = subject_has_no_rollback_tag(lines[0]);
        let mut has_footer = false;
        let mut justifications = Vec::new();

        let mut i = 1;
        while i < lines.len() {
            let line = lines[i];
            if line.trim_start().starts_with('>') || is_indented(line) {
                i += 1;
                continue;
            }
            let Some(first_val) = parse_no_rollback_footer_line(line) else {
                i += 1;
                continue;
            };
            has_footer = true;
            let mut parts: Vec<&str> = Vec::new();
            if !first_val.is_empty() {
                parts.push(first_val);
            }
            i += 1;
            while i < lines.len() {
                let next = lines[i];
                let next_trimmed = next.trim();
                if next_trimmed.is_empty()
                    || next_trimmed.starts_with('>')
                    || next.contains(PRIVATE_MARKER)
                {
                    break;
                }
                if is_unindented_trailer_line(next) {
                    break;
                }
                parts.push(next_trimmed);
                i += 1;
            }
            let joined = parts.join(" ");
            if !joined.is_empty() {
                justifications.push(joined);
            }
        }

        (subject_tag || has_footer).then_some(Self { subject_tag, justifications })
    }
}

/// Parsed commit message containing subject, body, footers, and extracted dependencies.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedCommitMessage {
    pub subject: String,
    pub body: String,
    pub raw_message: String,
    pub footers: Vec<(String, String)>,
    pub depends_on: Vec<String>,
    pub change_id: Option<String>,
    /// True if the commit's own trailing footer block carries automated roller markers
    /// (`---PRIVATE---` or `Rolled-Repo` / `Rolled-Commits` / `Roller-URL`).
    pub is_roller: bool,
}

impl ParsedCommitMessage {
    /// Parses a git commit message into subject, body, footers, and dependencies.
    pub fn parse(raw_message: &str) -> Self {
        let trimmed = raw_message.trim();
        let lines: Vec<&str> = trimmed.lines().collect();
        if lines.is_empty() {
            return Self {
                subject: String::new(),
                body: String::new(),
                raw_message: raw_message.to_string(),
                footers: Vec::new(),
                depends_on: Vec::new(),
                change_id: None,
                is_roller: false,
            };
        }

        let subject = lines[0].trim().to_string();
        let mut footers = Vec::new();
        let mut depends_on = Vec::new();
        let mut change_id = None;

        // Split paragraphs (separated by blank lines)
        let paragraphs: Vec<&[&str]> =
            lines.split(|l| l.trim().is_empty()).filter(|p| !p.is_empty()).collect();

        // Scan backwards through trailing paragraphs that consist entirely of footer lines.
        // Roll commits embed the rolled commit's message (including its footers) above a
        // `---PRIVATE---` marker, so never treat anything above that marker as footers of the
        // outer commit. For example, an integration roll commit message looks like:
        //
        //     [roll] Roll fuchsia [foo] Fix README typo
        //
        //     Fix a typo in the foo README.
        //
        //     Depends-on: I1111111111111111111111111111111111111111
        //     Original-Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/1234567
        //     Original-Revision: 0123456789abcdef0123456789abcdef01234567
        //     ---PRIVATE---
        //
        //     Rolled-Repo: https://fuchsia.googlesource.com/fuchsia
        //     Change-Id: I2222222222222222222222222222222222222222
        //     Reviewed-on: https://turquoise-internal-review.googlesource.com/c/integration/+/7654
        //
        // Only the footers below the marker (`Rolled-Repo`, `Change-Id`, `Reviewed-on`) belong to
        // the roll commit; the rolled commit's footers above it (including its `Depends-on`) do
        // not.
        let mut has_private_marker = false;
        let mut footer_paragraphs = Vec::new();
        for para in paragraphs.iter().skip(1).rev() {
            if let Some(marker_idx) = para.iter().rposition(|l| l.contains(PRIVATE_MARKER)) {
                let below_marker = &para[marker_idx + 1..];
                let below_all_footers =
                    below_marker.iter().all(|line| parse_footer_line(line).is_some());
                if !below_marker.is_empty() && below_all_footers {
                    footer_paragraphs.push(below_marker);
                }
                if para[marker_idx].trim() == PRIVATE_MARKER
                    && below_all_footers
                    && !footer_paragraphs.is_empty()
                {
                    has_private_marker = true;
                }
                break;
            }
            if is_footer_paragraph(para) {
                footer_paragraphs.push(*para);
            } else {
                break;
            }
        }
        footer_paragraphs.reverse();

        for para in footer_paragraphs {
            for line in para {
                if !is_indented(line)
                    && let Some((k, v)) = parse_footer_line(line)
                {
                    footers.push((k, v));
                }
            }
        }

        // Copybara strips `---PRIVATE---` when exporting roll commits, merging the rolled
        // commit's footers into the same block as the roll commit's own footers. Any
        // `Depends-on` preceding a roller/original-commit boundary footer belongs to the rolled
        // commit rather than to this commit.
        let boundary_idx = footers.iter().rposition(|(k, _)| {
            is_footer(k, ROLLER_FOOTERS) || is_footer(k, ORIGINAL_COMMIT_FOOTERS)
        });
        for (idx, (k, v)) in footers.iter().enumerate() {
            if k.eq_ignore_ascii_case("Depends-on") {
                if boundary_idx.is_none_or(|b| idx > b) {
                    depends_on.push(v.clone());
                }
            } else if k.eq_ignore_ascii_case("Change-Id") {
                change_id = Some(v.clone());
            }
        }

        let is_roller =
            has_private_marker || footers.iter().any(|(k, _)| is_footer(k, ROLLER_FOOTERS));

        let body =
            if lines.len() > 1 { lines[1..].join("\n").trim().to_string() } else { String::new() };

        Self {
            subject,
            body,
            raw_message: raw_message.to_string(),
            footers,
            depends_on,
            change_id,
            is_roller,
        }
    }
}

fn parse_footer_line(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim();
    let colon_idx = trimmed.find(':')?;
    let key = trimmed[..colon_idx].trim();
    // Keys in git trailers typically contain alphanumeric and dashes
    if key.is_empty() || key.contains(' ') || !key.chars().all(|c| c.is_alphanumeric() || c == '-')
    {
        return None;
    }
    let after_colon = &trimmed[colon_idx + 1..];
    // Reject bare URIs like `https://example.com` (while still allowing `Test: //src/foo:bar`).
    if after_colon.starts_with("//") {
        return None;
    }
    let value = after_colon.trim();
    Some((key.to_string(), value.to_string()))
}

/// Formats a pure revert commit message adhering to Gerrit and Rubber Stamper rules.
///
/// If `new_change_id` is `None`, no `Change-Id` footer is emitted; Gerrit generates one
/// server-side when the revert change is created through its REST API.
///
/// Note: `Bug:` lines in the reason are stripped from the reason block
/// and emitted in the bottom git trailer block instead.
pub fn format_pure_revert_message(
    original_commit_sha: &str,
    original_subject: &str,
    original_message: &str,
    reason: &str,
    depends_on: &[String],
    new_change_id: Option<&str>,
) -> String {
    let clean_subj = original_subject.trim();
    let revert_subject = format!("Revert \"{clean_subj}\"");

    let mut quoted_lines = Vec::new();
    for line in original_message.trim().lines() {
        if line.trim().is_empty() {
            quoted_lines.push(">".to_string());
        } else {
            quoted_lines.push(format!("> {}", line));
        }
    }
    let quoted_description = quoted_lines.join("\n");

    let mut clean_reason = Vec::new();
    let mut bug_lines = Vec::new();
    let mut seen_bugs = HashSet::new();
    for line in reason.lines() {
        if let Some((key, value)) = parse_footer_line(line)
            && key.eq_ignore_ascii_case("Bug")
        {
            if !value.is_empty() && seen_bugs.insert(value.clone()) {
                bug_lines.push(format!("Bug: {}", value));
            }
            continue;
        }
        clean_reason.push(line);
    }

    let mut collapsed_reason = Vec::new();
    let mut last_was_empty = false;
    for line in clean_reason {
        let is_empty = line.trim().is_empty();
        if is_empty && last_was_empty {
            continue;
        }
        collapsed_reason.push(line);
        last_was_empty = is_empty;
    }
    let reason_text = collapsed_reason.join("\n").trim().to_string();

    let mut footers = Vec::new();
    footers.extend(bug_lines);
    let mut seen_deps = HashSet::new();
    for dep in depends_on {
        let dep = dep.trim();
        if !dep.is_empty() && seen_deps.insert(dep.to_string()) {
            footers.push(format!("Depends-on: {}", dep));
        }
    }
    if let Some(cid) = new_change_id {
        footers.push(format!("Change-Id: {}", cid));
    }

    let reason_block = if reason_text.starts_with("Reason for revert:") {
        reason_text
    } else {
        format!("Reason for revert:\n{}", reason_text)
    };

    let mut message = format!(
        "{revert_subject}\n\nThis reverts commit {original_commit_sha}.\n\n{reason_block}\n\nOriginal change's description:\n{quoted_description}\n"
    );
    if !footers.is_empty() {
        message.push('\n');
        message.push_str(&footers.join("\n"));
        message.push('\n');
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_parse_commit_with_colon_in_subject_only() {
        let msg = ParsedCommitMessage::parse("starnix: fix memory leak");
        assert_eq!(msg.subject, "starnix: fix memory leak");
        assert_eq!(msg.body, "");
        assert!(msg.footers.is_empty());
    }

    #[fuchsia::test]
    fn test_parse_commit_message_footers() {
        let msg = r#"[fidl] Update protocol

This updates the fidl protocol for testing.

Depends-on: turquoise-internal:I1234567890abcdef1234567890abcdef12345678
Change-Id: Iabcdef1234567890abcdef1234567890abcdef12"#;

        let parsed = ParsedCommitMessage::parse(msg);
        assert_eq!(parsed.subject, "[fidl] Update protocol");
        assert_eq!(
            parsed.depends_on,
            vec!["turquoise-internal:I1234567890abcdef1234567890abcdef12345678"]
        );
        assert_eq!(parsed.change_id.as_deref(), Some("Iabcdef1234567890abcdef1234567890abcdef12"));
    }

    #[fuchsia::test]
    fn test_parse_multi_paragraph_footers() {
        let msg = r#"[core] Refactor service

Detailed explanation of the change.

Depends-on: turquoise-internal:I1111111111111111111111111111111111111111
Change-Id: I2222222222222222222222222222222222222222

Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/123456
Reviewed-by: Alice <alice@google.com>
Commit-Queue: Bob <bob@google.com>"#;

        let parsed = ParsedCommitMessage::parse(msg);
        assert_eq!(parsed.subject, "[core] Refactor service");
        assert_eq!(
            parsed.depends_on,
            vec!["turquoise-internal:I1111111111111111111111111111111111111111"]
        );
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));
        assert_eq!(parsed.footers.len(), 5);
    }

    #[fuchsia::test]
    fn test_parse_private_roll_commit_ignores_rolled_footers() {
        // turquoise-internal-review roll commit: the rolled CL's message and footers appear
        // above `---PRIVATE---`, and the roll commit's own footers appear below it.
        let msg = r#"[roll] Roll fuchsia [diagnostics][inspect-fetcher] Fix README typo

Fix a typo in the inspect-fetcher README.

Original-Original-Bug: None
Test: None, documentation change.
Depends-on: Iff33face412aeaa25007911f72c624c53dc4e1da
Original-Original-Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/1885744
Original-Original-Revision: 9556313fb2eed72ff65c2c7778540a69a7564e0f
---PRIVATE---

Rolled-Repo: https://fuchsia.googlesource.com/fuchsia
Rolled-Commits: 851c282b4ac521..9556313fb2eed7
Roller-URL: https://cr-buildbucket.appspot.com/build/8668054359904622977
CQ-Do-Not-Cancel-Tryjobs: true
Change-Id: I521ca48e12f61d133b414b0a05d784a546628a63
Original-Reviewed-on: https://turquoise-internal-review.googlesource.com/c/integration/+/1690837
GitOrigin-RevId: d6e2c11553eb4cd626c51ef8ec216594e823df3b
Reviewed-on: https://turquoise-internal-review.googlesource.com/c/smart-integration/+/1685575
Cr-Commit-Position: refs/heads/main@{#127603}"#;

        let parsed = ParsedCommitMessage::parse(msg);
        assert!(parsed.depends_on.is_empty(), "{:?}", parsed.depends_on);
        assert_eq!(parsed.change_id.as_deref(), Some("I521ca48e12f61d133b414b0a05d784a546628a63"));
        assert_eq!(parsed.footers.len(), 9);
        assert!(!parsed.footers.iter().any(|(k, _)| k == "Depends-on"));

        // `---PRIVATE---` sharing a paragraph with the roll commit's footers.
        let msg = "[roll] Roll fuchsia Foo\n\nDepends-on: I_rolled\n---PRIVATE---\n\
                   Rolled-Repo: https://fuchsia.googlesource.com/fuchsia\nChange-Id: I_roll";
        let parsed = ParsedCommitMessage::parse(msg);
        assert!(parsed.depends_on.is_empty(), "{:?}", parsed.depends_on);
        assert_eq!(parsed.change_id.as_deref(), Some("I_roll"));
        assert_eq!(parsed.footers.len(), 2);
    }

    #[fuchsia::test]
    fn test_parse_copybara_roll_commit_ignores_rolled_depends_on() {
        // fuchsia-review roll commit exported by Copybara: `---PRIVATE---` is stripped and the
        // rolled CL's footers are merged into the roll commit's footer block.
        let msg = r#"[roll] Roll fuchsia [diagnostics][inspect-fetcher] Fix README typo

Fix a typo in the inspect-fetcher README.

Depends-on: Iff33face412aeaa25007911f72c624c53dc4e1da
Original-Original-Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/1885744
Original-Original-Revision: 9556313fb2eed72ff65c2c7778540a69a7564e0f
GitOrigin-RevId: 4f389ea7ef68aa35520a79ca3cc52e63d6d24996
Change-Id: I521ca48e12f61d133b414b0a05d784a546628a63
Reviewed-on: https://fuchsia-review.googlesource.com/c/integration/+/1888500"#;

        let parsed = ParsedCommitMessage::parse(msg);
        assert!(parsed.depends_on.is_empty(), "{:?}", parsed.depends_on);
        assert_eq!(parsed.change_id.as_deref(), Some("I521ca48e12f61d133b414b0a05d784a546628a63"));
        assert_eq!(parsed.footers.len(), 6);
        assert!(!parsed.is_roller);
    }

    #[fuchsia::test]
    fn test_parse_is_roller() {
        // Real internal roll with both `---PRIVATE---` and `Rolled-*`/`Roller-URL`.
        let internal_roll = "[roll] Roll fuchsia Foo\n\nBody.\n\n---PRIVATE---\n\n\
            Rolled-Repo: https://fuchsia.googlesource.com/fuchsia\n\
            Rolled-Commits: a..b\n\
            Roller-URL: https://cr-buildbucket.appspot.com/build/1\n\
            Change-Id: I_roll";
        assert!(ParsedCommitMessage::parse(internal_roll).is_roller);

        // Footers-only roll (e.g. vendor/google roll without `---PRIVATE---`).
        let footers_only = "[roll] Roll third_party\n\n\
            Rolled-Repo: https://example.com/repo\n\
            Rolled-Commits: a..b\n\
            Change-Id: I_roll";
        assert!(ParsedCommitMessage::parse(footers_only).is_roller);

        // Marker-only roll.
        let marker_only = "[roll] Roll manifest\n\n---PRIVATE---\n\nChange-Id: I_roll";
        assert!(ParsedCommitMessage::parse(marker_only).is_roller);

        // Case-insensitive roller footer key.
        let lowercase = "[roll] Roll\n\nroller-url: https://example.com/build/1\nChange-Id: I_roll";
        assert!(ParsedCommitMessage::parse(lowercase).is_roller);

        // Normal human CL (even with `[roll]` subject).
        let normal = "[roll] Manual update\n\nBody.\n\nChange-Id: I_human";
        assert!(!ParsedCommitMessage::parse(normal).is_roller);

        // Revert quoting a roll commit's `---PRIVATE---` and `Roller-URL:`.
        let revert_of_roll = "Revert \"[roll] Roll fuchsia Foo\"\n\n\
            This reverts commit 0123456789abcdef0123456789abcdef01234567.\n\n\
            Original change's description:\n\
            > [roll] Roll fuchsia Foo\n\
            >\n\
            > ---PRIVATE---\n\
            >\n\
            > Rolled-Repo: https://fuchsia.googlesource.com/fuchsia\n\
            > Roller-URL: https://cr-buildbucket.appspot.com/build/1\n\n\
            Change-Id: I_revert";
        assert!(!ParsedCommitMessage::parse(revert_of_roll).is_roller);

        // `Roller-URL:` appearing in a body paragraph above prose is not a trailing footer.
        let body_mention = "[core] Mention roller\n\n\
            Roller-URL: https://cr-buildbucket.appspot.com/build/1\n\n\
            Discussing the build above.\n\n\
            Change-Id: I_human";
        assert!(!ParsedCommitMessage::parse(body_mention).is_roller);

        // Standalone `---PRIVATE---` followed by prose or with no trailing footers is not a roll.
        let marker_then_prose = "[core] Mention marker\n\n\
            ---PRIVATE---\n\
            This prose follows the marker in the same paragraph.\n\n\
            Change-Id: I_human";
        assert!(!ParsedCommitMessage::parse(marker_then_prose).is_roller);

        let marker_no_footers = "[core] Trailing marker only\n\nBody.\n\n---PRIVATE---";
        assert!(!ParsedCommitMessage::parse(marker_no_footers).is_roller);

        let marker_above_prose =
            "[core] Marker above prose\n\n---PRIVATE---\n\nProse.\n\nChange-Id: I_human";
        assert!(!ParsedCommitMessage::parse(marker_above_prose).is_roller);
    }

    #[fuchsia::test]
    fn test_parse_depends_on_after_roller_boundary_is_kept() {
        // Normal CL whose own footer block has no roller boundary markers.
        let msg = "[core] Change\n\nBody.\n\nDepends-on: fuchsia:I_dep\nChange-Id: I_self\n\n\
                   Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/1\n\
                   GitOrigin-RevId: abc";
        let parsed = ParsedCommitMessage::parse(msg);
        assert_eq!(parsed.depends_on, vec!["fuchsia:I_dep"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I_self"));

        // Depends-on footers after the last boundary footer belong to the outer commit.
        let msg = "[core] Change\n\nDepends-on: I_rolled\nOriginal-Revision: abc\n\
                   Depends-on: turquoise-internal:I_own\nChange-Id: I_self";
        let parsed = ParsedCommitMessage::parse(msg);
        assert_eq!(parsed.depends_on, vec!["turquoise-internal:I_own"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I_self"));
    }

    #[fuchsia::test]
    fn test_format_pure_revert_message() {
        let original_sha = "0123456789abcdef0123456789abcdef01234567";
        let original_subj = "[core] Fix memory leak";
        let original_msg = "[core] Fix memory leak\n\nFixed a leak in handler.\n\nChange-Id: Iold";
        let reason = "Causing flakes in CI";
        let deps = vec!["turquoise-internal:Inew_dep".to_string()];
        let new_cid = "Inew_cid_1234567890abcdef1234567890abcdef12";

        let formatted = format_pure_revert_message(
            original_sha,
            original_subj,
            original_msg,
            reason,
            &deps,
            Some(new_cid),
        );

        assert!(formatted.starts_with("Revert \"[core] Fix memory leak\"\n\n"));
        assert!(
            formatted.contains("This reverts commit 0123456789abcdef0123456789abcdef01234567.")
        );
        assert!(formatted.contains("Reason for revert:\nCausing flakes in CI"));
        assert!(formatted.contains("> [core] Fix memory leak\n>\n> Fixed a leak in handler."));
        assert!(formatted.contains("Depends-on: turquoise-internal:Inew_dep\nChange-Id: Inew_cid_1234567890abcdef1234567890abcdef12"));
    }

    #[fuchsia::test]
    fn test_format_pure_revert_message_with_bug() {
        let original_sha = "0123456789abcdef0123456789abcdef01234567";
        let original_subj = "[core] Fix memory leak";
        let original_msg = "[core] Fix memory leak\n\nFixed a leak in handler.\n\nChange-Id: Iold";
        let reason = "Causing flakes in CI\n\nBug: 12345\nbug: 12345\n\nBUG: 67890";
        let deps = vec!["turquoise-internal:Inew_dep".to_string()];
        let new_cid = "Inew_cid_1234567890abcdef1234567890abcdef12";

        let formatted = format_pure_revert_message(
            original_sha,
            original_subj,
            original_msg,
            reason,
            &deps,
            Some(new_cid),
        );

        assert!(formatted.starts_with("Revert \"[core] Fix memory leak\"\n\n"));
        assert!(formatted.contains("Reason for revert:\nCausing flakes in CI\n\nOriginal"));
        assert!(formatted.contains("\nBug: 12345\nBug: 67890\nDepends-on: turquoise-internal:Inew_dep\nChange-Id: Inew_cid_1234567890abcdef1234567890abcdef12"));
    }

    #[fuchsia::test]
    fn test_format_pure_revert_message_double_revert() {
        let original_sha = "0123456789abcdef0123456789abcdef01234567";
        let original_subj = "Revert \"Foo\"";
        let original_msg = "Revert \"Foo\"\n\nChange-Id: Iold";
        let reason = "Reverting the revert";
        let deps = vec![];
        let new_cid = "Inew_cid_1234567890abcdef1234567890abcdef12";

        let formatted = format_pure_revert_message(
            original_sha,
            original_subj,
            original_msg,
            reason,
            &deps,
            Some(new_cid),
        );

        assert!(formatted.starts_with(
            r#"Revert "Revert "Foo""

"#
        ));
    }

    #[fuchsia::test]
    fn test_format_pure_revert_message_without_change_id() {
        let formatted = format_pure_revert_message(
            "0123456789abcdef0123456789abcdef01234567",
            "[core] Fix memory leak",
            "[core] Fix memory leak\n\nChange-Id: Iold",
            "Reason for revert: Relanding",
            &["turquoise-internal:Idep".to_string(), "turquoise-internal:Idep".to_string()],
            None,
        );

        assert!(formatted.starts_with("Revert \"[core] Fix memory leak\"\n\n"));
        assert!(formatted.contains("\n\nReason for revert: Relanding\n\n"));
        // The original Change-Id is only present as quoted text, never as a footer.
        assert!(formatted.contains("> Change-Id: Iold"));
        assert!(!formatted.contains("\nChange-Id: "), "{formatted}");
        assert_eq!(formatted.matches("Depends-on: turquoise-internal:Idep").count(), 1);
        assert!(formatted.ends_with("\n\nDepends-on: turquoise-internal:Idep\n"), "{formatted}");

        let no_footers = format_pure_revert_message("abc1234", "S", "S", "R", &[], None);
        assert!(no_footers.ends_with("Original change's description:\n> S\n"), "{no_footers}");
    }

    #[fuchsia::test]
    fn test_parse_no_rollback_subject_tags_and_wrappers() {
        // Tag variants.
        for subj in [
            "[NoRollback][fxfs] Bump on-disk format",
            "[NoRollBack][fxfs] Bump on-disk format",
            "[no-rollback] Bump on-disk format",
            "[no_rollback] Bump on-disk format",
            "[no rollback] Bump on-disk format",
            "[roll] Roll fuchsia [NoRollback] Bump version",
        ] {
            let nr = NoRollback::parse(subj).unwrap_or_else(|| panic!("expected Some for {subj}"));
            assert!(nr.subject_tag, "{subj}");
            assert!(nr.justifications.is_empty(), "{subj}: {:?}", nr.justifications);
        }

        // Non-tags.
        for subj in [
            "[NoRollbackTests] Add tests",
            "Update NoRollback documentation",
            "[fxfs] Normal change",
        ] {
            assert_eq!(NoRollback::parse(subj), None, "{subj}");
        }

        // Wrapper parity: odd revert count is NOT tagged (reverting it is a reland); even is.
        assert_eq!(NoRollback::parse("Revert \"[NoRollback][fxfs] Bump\""), None);
        assert_eq!(NoRollback::parse("Revert \"Reland \"[NoRollback] Bump\"\""), None);
        assert_eq!(NoRollback::parse("Revert^3 \"[NoRollback] Bump\""), None);
        // Very large odd exponent must not flip parity via saturating overflow.
        assert_eq!(
            NoRollback::parse("Revert^99999999999999999999999999999 \"[NoRollback] Bump\""),
            None
        );

        for subj in [
            "Revert^2 \"[NoRollback] Bump\"",
            "Revert^100000000000000000000000000000 \"[NoRollback] Bump\"",
            "Revert \"Revert \"[NoRollback] Bump\"\"",
            "Revert \"Revert \\\"[NoRollback] Bump\\\"\"",
            "Reland \"[NoRollback] Bump\"",
            "Reapply \"[NoRollback] Bump\"",
            "revert^2 \"[norollback] Bump\"",
        ] {
            let nr = NoRollback::parse(subj).unwrap_or_else(|| panic!("expected Some for {subj}"));
            assert!(nr.subject_tag, "{subj}");
        }
    }

    #[fuchsia::test]
    fn test_parse_no_rollback_footers_and_continuations() {
        // Unindented multiline continuation stopping at `Test:`, preserving bare URL continuation.
        let msg = "[fxfs] Bump format\n\nBody.\n\n\
            NoRollback: Increments storage version so data\n\
            written after this cannot be read by older versions.\n\
            https://example.com/details\n\
            Test: //src/storage/fxfs:tests\n\
            Change-Id: I1111111111111111111111111111111111111111";
        let nr = NoRollback::parse(msg).unwrap();
        assert!(!nr.subject_tag);
        assert_eq!(
            nr.justifications,
            vec![
                "Increments storage version so data written after this cannot be read by older versions. https://example.com/details"
            ]
        );

        // `No-Rollback-Justification:` followed by `FOO=bar` paragraph.
        let msg = "[fxfs] Bump format\n\n\
            No-Rollback-Justification: Persisted state is not\n\
            backward compatible.\n\
            FOO=bar\n\n\
            Test: fx test fxfs\n\
            Change-Id: I2222222222222222222222222222222222222222";
        let nr = NoRollback::parse(msg).unwrap();
        assert_eq!(nr.justifications, vec!["Persisted state is not backward compatible."]);

        // Footer placed above body prose.
        let msg = "[fxfs] Bump format\n\n\
            NoRollback: One-way migration\n\
            must not be rolled back.\n\n\
            Detailed prose explaining the migration.\n\n\
            Change-Id: I3333333333333333333333333333333333333333";
        let nr = NoRollback::parse(msg).unwrap();
        assert_eq!(nr.justifications, vec!["One-way migration must not be rolled back."]);

        // Indented continuation line containing a colon still continues the justification.
        let msg = "[fxfs] Bump format\n\n\
            NoRollback: Format change\n  \
            note: old binaries cannot read new metadata.\n\
            Test: fx test foo";
        let nr = NoRollback::parse(msg).unwrap();
        assert_eq!(
            nr.justifications,
            vec!["Format change note: old binaries cannot read new metadata."]
        );

        // Quoted `> NoRollback:` inside a revert's embedded original description is ignored.
        let revert_msg = "Revert \"[NoRollback] Bump\"\n\n\
            This reverts commit 0123456789abcdef0123456789abcdef01234567.\n\n\
            Original change's description:\n\
            > [NoRollback] Bump\n\
            >\n\
            > NoRollback: Do not revert.\n\n\
            Change-Id: I4444444444444444444444444444444444444444";
        assert_eq!(NoRollback::parse(revert_msg), None);

        // Hypothetical prefix-sharing keys like `No-Rollback-Exempt:` must not match.
        let exempt_msg = "[core] Change\n\nNo-Rollback-Exempt: false\nChange-Id: I5555";
        assert_eq!(NoRollback::parse(exempt_msg), None);

        // `---PRIVATE---` stops multiline continuation while unquoted footers on both sides are
        // still scanned.
        let roll_msg = "[roll] Roll fuchsia Foo\n\n\
            NoRollback: Wrapped justification\n\
            ---PRIVATE---\n\
            Rolled-Repo: https://fuchsia.googlesource.com/fuchsia\n\
            No-Rollback-Justification: Outer justification\n\
            Change-Id: I6666";
        let nr = NoRollback::parse(roll_msg).unwrap();
        assert_eq!(nr.justifications, vec!["Wrapped justification", "Outer justification"]);
    }

    #[fuchsia::test]
    fn test_wrapped_trailer_does_not_hide_depends_on_or_change_id() {
        let msg = "[fxfs] Bump version\n\n\
            Note: this prose paragraph starts with a word and a colon\n\
            and continues as ordinary prose.\n\n\
            NoRollback: Increments version so older binaries\n\
            cannot read newly written data.\n\
            Depends-on: turquoise-internal:I1111111111111111111111111111111111111111\n\
            Test: //src/storage/fxfs:tests\n\
            Change-Id: I2222222222222222222222222222222222222222";
        let parsed = ParsedCommitMessage::parse(msg);
        assert_eq!(
            parsed.depends_on,
            vec!["turquoise-internal:I1111111111111111111111111111111111111111"]
        );
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));
        // The `Note:` prose paragraph above is NOT included in `footers`.
        assert!(!parsed.footers.iter().any(|(k, _)| k == "Note"), "{:?}", parsed.footers);
        assert!(
            parsed.footers.iter().any(|(k, v)| k == "Test" && v == "//src/storage/fxfs:tests"),
            "{:?}",
            parsed.footers
        );

        // Author trailer block ending in an unindented wrapped continuation line (followed by
        // Gerrit's Reviewed-on paragraph).
        let wrapped_end = "[fxfs] Bump version\n\nBody.\n\n\
            Depends-on: fuchsia:I1111111111111111111111111111111111111111\n\
            Change-Id: I2222222222222222222222222222222222222222\n\
            NoRollback: Increments storage version so older binaries\n\
            cannot read newly written data.\n\n\
            Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/999";
        let parsed = ParsedCommitMessage::parse(wrapped_end);
        assert_eq!(parsed.depends_on, vec!["fuchsia:I1111111111111111111111111111111111111111"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));

        // Trailer paragraph starting with a `KEY=VALUE` line (e.g. `FOO=bar`), and standalone
        // `KEY=VALUE` paragraph separating `Depends-on` from `Change-Id`.
        let kv_start = "[core] Update\n\nBody.\n\n\
            FOO=bar\n\
            Bug: 12345\n\
            Depends-on: I1111111111111111111111111111111111111111\n\
            Change-Id: I2222222222222222222222222222222222222222\n\
            Reviewed-on: https://fuchsia-review.googlesource.com/c/fuchsia/+/999";
        let parsed = ParsedCommitMessage::parse(kv_start);
        assert_eq!(parsed.depends_on, vec!["I1111111111111111111111111111111111111111"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));

        let kv_between = "[core] Update\n\nBody.\n\n\
            Depends-on: I1111111111111111111111111111111111111111\n\n\
            FOO=bar\n\n\
            Change-Id: I2222222222222222222222222222222222222222";
        let parsed = ParsedCommitMessage::parse(kv_between);
        assert_eq!(parsed.depends_on, vec!["I1111111111111111111111111111111111111111"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));
    }

    #[fuchsia::test]
    fn test_no_rollback_key_variants_start_footer_block() {
        for key in ["No_Rollback", "No Rollback"] {
            let msg = format!(
                "[fxfs] Bump\n\nBody.\n\n\
                {key}: On-disk bump.\n\
                Depends-on: fuchsia:I1111111111111111111111111111111111111111\n\
                Change-Id: I2222222222222222222222222222222222222222"
            );
            let parsed = ParsedCommitMessage::parse(&msg);
            assert_eq!(
                parsed.depends_on,
                vec!["fuchsia:I1111111111111111111111111111111111111111"],
                "{key}"
            );
            assert_eq!(
                parsed.change_id.as_deref(),
                Some("I2222222222222222222222222222222222222222"),
                "{key}"
            );
            assert_eq!(
                NoRollback::parse(&msg).unwrap().justifications,
                vec!["On-disk bump."],
                "{key}"
            );
        }
    }

    #[fuchsia::test]
    fn test_heading_with_bullets_is_not_a_footer_paragraph() {
        let msg = "[core] Refactor\n\n\
            Depends-on: I1111111111111111111111111111111111111111\n\n\
            Changes:\n\
            - Stop the scan at body paragraphs whose last\n  \
            bullet wraps.\n\n\
            Change-Id: I2222222222222222222222222222222222222222";
        let parsed = ParsedCommitMessage::parse(msg);
        assert!(parsed.depends_on.is_empty(), "{:?}", parsed.depends_on);
        assert_eq!(
            parsed.footers,
            vec![(
                "Change-Id".to_string(),
                "I2222222222222222222222222222222222222222".to_string()
            )]
        );

        // Positive control: a single folded trailer with an indented continuation line is still
        // recognized as a footer paragraph.
        let folded = "[core] Refactor\n\n\
            Depends-on: fuchsia:I1111111111111111111111111111111111111111\n\n\
            NoRollback: long text\n  \
            folded continuation.\n\n\
            Change-Id: I2222222222222222222222222222222222222222";
        let parsed = ParsedCommitMessage::parse(folded);
        assert_eq!(parsed.depends_on, vec!["fuchsia:I1111111111111111111111111111111111111111"]);
        assert_eq!(parsed.change_id.as_deref(), Some("I2222222222222222222222222222222222222222"));
    }
}
