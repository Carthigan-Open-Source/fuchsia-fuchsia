# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Checks for non-inclusive terminology in changed lines and commit messages."""

load("./common.star", "get_fuchsia_dir", "get_subrepo_prefix")

_WORDS_RELPATH = "tools/mdlint/rules/respectful_code_words.json"
_RESPECTFUL_CODE_DOC = "https://fuchsia.dev/fuchsia-src/contribute/respectful_code"

# Split directive prefix so this check does not treat its own source as a
# directive.
_DIRECTIVE_PREFIX = "inclusive-" + "language:"
_DISABLE_RE = _DIRECTIVE_PREFIX + r"\s*disable"
_ENABLE_RE = _DIRECTIVE_PREFIX + r"\s*enable"
_IGNORE_RE = _DIRECTIVE_PREFIX + r"\s*ignore"

# Stop at whitespace, quotes, angle brackets, and parentheses so URLs inside
# string literals or Markdown links don't swallow adjacent tokens on the line.
_URL_RE = r"""\w+://[^\s"'<>()]*"""

_RE_SPECIAL_CHARS = "\\.+*?()|[]{}^$"

def _escape_re(text):
    out = []
    for i in range(len(text)):
        ch = text[i]
        if ch in _RE_SPECIAL_CHARS:
            out.append("\\" + ch)
        else:
            out.append(ch)
    return "".join(out)

def _build_word_re(words):
    sorted_words = sorted(words.keys(), key = lambda w: (-len(w), w))
    return r"(?i)\b(" + "|".join([_escape_re(w) for w in sorted_words]) + r")\b"

def _format_message(matched, suggestion):
    if suggestion and suggestion != "no suggestion":
        return (
            'Avoid non-inclusive term "%s"; consider using: %s. See %s' % (
                matched,
                suggestion,
                _RESPECTFUL_CODE_DOC,
            )
        )
    return 'Avoid non-inclusive term "%s". See %s' % (
        matched,
        _RESPECTFUL_CODE_DOC,
    )

def _disabled_lines(ctx, content, max_line):
    """Returns a set of 1-based line numbers suppressed by directives."""
    disabled = set()
    enabled = True
    for i, line in enumerate(content.splitlines()):
        line_num = i + 1
        if line_num > max_line:
            break
        if not enabled:
            if not ctx.re.match(_ENABLE_RE, line):
                disabled.add(line_num)
                continue
            enabled = True
        if ctx.re.match(_DISABLE_RE, line):
            enabled = False
            disabled.add(line_num)
            continue
        if ctx.re.match(_IGNORE_RE, line):
            disabled.add(line_num)
    return disabled

def _match_line(ctx, word_re, line):
    """Returns (matched_text, col, end_col) tuples for non-URL matches on line."""
    matches = ctx.re.allmatches(word_re, line)
    if not matches:
        return []

    url_spans = []
    if "://" in line:
        url_spans = [
            (m.offset, m.offset + len(m.groups[0]))
            for m in ctx.re.allmatches(_URL_RE, line)
        ]

    hits = []
    for match in matches:
        matched = match.groups[0]
        start = match.offset
        end = start + len(matched)
        in_url = False
        for u_start, u_end in url_spans:
            if u_start <= start and end <= u_end:
                in_url = True
                break
        if in_url:
            continue
        hits.append((matched, start + 1, end + 1))
    return hits

def _load_words(ctx):
    words_path = get_fuchsia_dir(ctx) + "/" + _WORDS_RELPATH
    raw = json.decode(str(ctx.io.read_file(words_path)))
    return {k.lower(): v for k, v in raw.items()}

def _affected_file_globs(ctx):
    globs = [
        "**",
        "!**/third_party/**",
        "!**/golden/**",
        "!**/goldens/**",
    ]
    if not get_subrepo_prefix(ctx):
        globs.extend([
            # Avoid duplicating warnings already emitted by mdlint on RFCs.
            "!/docs/contribute/governance/rfcs/**/*.md",
            # The word list itself necessarily contains all disallowed terms.
            "!/" + _WORDS_RELPATH,
        ])
    return globs

def inclusive_language(ctx):
    """Warns on non-inclusive terminology in changed lines and commit messages.

    Uses //tools/mdlint/rules/respectful_code_words.json as the single source
    of truth. Supports `inclusive-language:` `ignore`, `disable`, and `enable`
    directives.

    Args:
        ctx: A ctx instance.
    """
    commits = ctx.scm.commits()

    # Use changed_only = True so `shac check --all` does not scan unmodified
    # files across the entire repository or emit pre-existing warnings.
    files_to_check = []
    for path, meta in ctx.scm.affected_files(glob = _affected_file_globs(ctx)).items():
        changed_lines = meta.affected_lines(changed_only = True)
        if changed_lines:
            files_to_check.append((path, changed_lines))

    if not commits and not files_to_check:
        return

    words = _load_words(ctx)
    if not words:
        return
    word_re = _build_word_re(words)

    for commit in commits:
        lines = commit.message.splitlines()
        disabled = (
            _disabled_lines(ctx, commit.message, len(lines)) if _DIRECTIVE_PREFIX in commit.message else set()
        )
        for i, line in enumerate(lines):
            line_num = i + 1
            if line_num in disabled:
                continue
            for matched, col, end_col in _match_line(ctx, word_re, line):
                ctx.emit.commit_message_finding(
                    level = "warning",
                    message = _format_message(matched, words[matched.lower()]),
                    commit = commit,
                    line = line_num,
                    col = col,
                    end_col = end_col,
                )

    for path, changed_lines in files_to_check:
        candidates = []
        max_hit_line = 0
        for line_num, line in changed_lines:
            if _DIRECTIVE_PREFIX in line and (
                ctx.re.match(_IGNORE_RE, line) or ctx.re.match(_DISABLE_RE, line)
            ):
                continue
            hits = _match_line(ctx, word_re, line)
            if hits:
                candidates.append((line_num, hits))
                if line_num > max_hit_line:
                    max_hit_line = line_num

        if not candidates:
            continue

        # Only read the full file when a changed line actually has a candidate
        # hit, so disable/enable directives on unchanged earlier lines are still
        # respected without reading files that have no matches.
        content = str(ctx.io.read_file(path))
        disabled = (
            _disabled_lines(ctx, content, max_hit_line) if _DIRECTIVE_PREFIX in content else set()
        )

        for line_num, hits in candidates:
            if line_num in disabled:
                continue
            for matched, col, end_col in hits:
                ctx.emit.finding(
                    level = "warning",
                    message = _format_message(matched, words[matched.lower()]),
                    filepath = path,
                    line = line_num,
                    col = col,
                    end_col = end_col,
                )
