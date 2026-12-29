# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the check in //scripts/shac/inclusive_language.star."""

load("//scripts/shac/inclusive_language.star", "inclusive_language")

# Split disallowed terms and directive prefix so this test file itself does not
# trigger findings or alter directive state.
_BLACKLIST = "black" + "list"
_DUMMY = "dum" + "my"
_GHETTO = "gh" + "etto"
_MAN_IN_THE_MIDDLE = "man-in-the-" + "middle"
_MASTER = "mast" + "er"
_SANITY = "san" + "ity"
_SLAVE = "sla" + "ve"
_WHITEHAT = "white" + "hat"

_DIR = "inclusive-" + "language:"
_DOC = "https://fuchsia.dev/fuchsia-src/contribute/respectful_code"

_WORDS = {
    _BLACKLIST: "denylist, blocklist",
    _DUMMY: "placeholder, sample",
    _GHETTO: "no suggestion",
    _MAN_IN_THE_MIDDLE: "person-in-the-middle",
    _MASTER: "main, primary",
    _SANITY: "check, quick check",
    _SLAVE: "secondary, replica",
    _WHITEHAT: "ethical",
}

_WORDS_FILE = testing.file(
    content = json.encode(_WORDS),
    affected = False,
)

def _run(files = None, commits = (), words_content = None, **kwargs):
    all_files = {
        "tools/mdlint/rules/respectful_code_words.json": (
            _WORDS_FILE if words_content == None else testing.file(
                content = words_content,
                affected = False,
            )
        ),
    }
    if files:
        all_files.update(files)
    return testing.run(
        inclusive_language,
        files = all_files,
        commits = commits,
        **kwargs
    )

def _msg(matched, suggestion = None):
    if suggestion and suggestion != "no suggestion":
        return 'Avoid non-inclusive term "%s"; consider using: %s. See %s' % (
            matched,
            suggestion,
            _DOC,
        )
    return 'Avoid non-inclusive term "%s". See %s' % (matched, _DOC)

def _file_finding(filepath, line, col, matched, suggestion = None):
    return testing.finding(
        level = "warning",
        message = _msg(matched, suggestion),
        filepath = filepath,
        line = line,
        col = col,
        end_col = col + len(matched),
    )

def _commit_finding(commit_hash, line, col, matched, suggestion = None):
    return testing.finding(
        level = "warning",
        message = _msg(matched, suggestion),
        commit_hash = commit_hash,
        line = line,
        col = col,
        end_col = col + len(matched),
    )

def test_basic_file_finding_and_no_autofix():
    content = "use %s here\n" % _BLACKLIST
    res = _run(files = {"src/foo.cc": content})
    asserts.eq(
        res.findings,
        (_file_finding("src/foo.cc", 1, 5, _BLACKLIST, _WORDS[_BLACKLIST]),),
    )

    # Multi-choice and prose suggestions must not emit auto-fix replacements.
    asserts.eq(res.files["src/foo.cc"], content)

def test_single_and_no_suggestion_messages():
    content = "a %s and %s test\n" % (_WHITEHAT, _GHETTO)
    res = _run(files = {"src/foo.cc": content})
    asserts.eq(
        res.findings,
        (
            _file_finding("src/foo.cc", 1, 3, _WHITEHAT, _WORDS[_WHITEHAT]),
            _file_finding("src/foo.cc", 1, 16, _GHETTO, "no suggestion"),
        ),
    )
    asserts.eq(res.files["src/foo.cc"], content)

def test_case_insensitive_and_hyphenated_terms():
    """Verifies case-insensitive matching and hyphenated terms."""
    cap_master = "Mast" + "er"
    upper_sanity = "SAN" + "ITY"
    content = "%s plan\n%s check\n%s attack\n" % (
        cap_master,
        upper_sanity,
        _MAN_IN_THE_MIDDLE,
    )
    res = _run(files = {"docs/guide.md": content})
    asserts.eq(
        res.findings,
        (
            _file_finding("docs/guide.md", 1, 1, cap_master, _WORDS[_MASTER]),
            _file_finding("docs/guide.md", 2, 1, upper_sanity, _WORDS[_SANITY]),
            _file_finding("docs/guide.md", 3, 1, _MAN_IN_THE_MIDDLE, _WORDS[_MAN_IN_THE_MIDDLE]),
        ),
    )

def test_word_boundaries_skip_identifiers_and_substrings():
    content = "\n".join([
        "int MS_%s = 0;" % ("SLA" + "VE"),
        "int %s_d = 1;" % _SLAVE,
        "int heap_%s = 2;" % _DUMMY,
        "// remast" + "ered edition, sanitation",
    ]) + "\n"
    res = _run(files = {"src/foo.cc": content})
    asserts.eq(res.findings, ())

def test_multiple_matches_and_utf8_byte_offsets():
    """Verifies multiple hits on one line and UTF-8 byte-offset columns."""

    # "\u2014" is a 3-byte UTF-8 em-dash.
    prefix = "\u2014 "
    content = "%s%s and %s\n" % (prefix, _MASTER, _SLAVE)
    res = _run(files = {"src/foo.cc": content})
    first_col = len(prefix) + 1
    second_col = first_col + len(_MASTER) + len(" and ")
    asserts.eq(
        res.findings,
        (
            _file_finding("src/foo.cc", 1, first_col, _MASTER, _WORDS[_MASTER]),
            _file_finding("src/foo.cc", 1, second_col, _SLAVE, _WORDS[_SLAVE]),
        ),
    )

def test_urls_skipped_while_non_url_matches_on_same_line_flagged():
    content = "\n".join([
        "// See https://example.com/refs/heads/%s/foo" % _MASTER,
        "// [docs](http://example.com/%s/bar)" % _BLACKLIST,
        'foo("https://example.com/%s","%s")' % (_MASTER, _DUMMY),
        "[%s](https://example.com/%s)" % (_MASTER, _MASTER),
    ]) + "\n"
    res = _run(files = {"src/foo.cc": content})
    line3_col = len('foo("https://example.com/') + len(_MASTER) + len('","') + 1
    asserts.eq(
        res.findings,
        (
            _file_finding("src/foo.cc", 3, line3_col, _DUMMY, _WORDS[_DUMMY]),
            _file_finding("src/foo.cc", 4, 2, _MASTER, _WORDS[_MASTER]),
        ),
    )

def test_ignore_and_disable_enable_directives():
    content = "\n".join([
        "int a = 0; // %s %s ignore" % (_DUMMY, _DIR),
        "// %s disable" % _DIR,
        "int b = 0; // %s" % _MASTER,
        "int c = 0; // %s" % _SLAVE,
        "// %s enable" % _DIR,
        "int d = 0; // %s" % _BLACKLIST,
        "// %s disable" % _DIR,
        "int e = 0; // %s" % _SANITY,
    ]) + "\n"
    res = _run(files = {"src/foo.cc": content})
    asserts.eq(
        res.findings,
        (_file_finding("src/foo.cc", 6, 15, _BLACKLIST, _WORDS[_BLACKLIST]),),
    )

def test_disable_directive_on_unchanged_earlier_line():
    # Line 1 (disable) and line 3 (enable) are NOT in affected_lines; only lines
    # 2 and 4 changed. Line 2 must still be suppressed, while line 4 is flagged.
    content = "\n".join([
        "// %s disable" % _DIR,
        "int x = 0; // %s" % _MASTER,
        "// %s enable" % _DIR,
        "int y = 0; // %s" % _DUMMY,
    ]) + "\n"
    res = _run(files = {
        "src/foo.cc": testing.file(
            content = content,
            affected_lines = [
                (2, "int x = 0; // %s" % _MASTER),
                (4, "int y = 0; // %s" % _DUMMY),
            ],
        ),
    })
    asserts.eq(
        res.findings,
        (_file_finding("src/foo.cc", 4, 15, _DUMMY, _WORDS[_DUMMY]),),
    )

def test_only_changed_lines_and_affected_files_checked():
    res = _run(files = {
        "src/modified.cc": testing.file(
            content = "// %s\n// clean line\n" % _MASTER,
            affected_lines = [(2, "// clean line")],
        ),
        "src/unmodified.cc": testing.file(
            content = "// %s\n" % _BLACKLIST,
            affected = False,
        ),
        "src/unmodified_in_all.cc": testing.file(
            content = "// %s\n" % _SLAVE,
            action = "",
        ),
    })
    asserts.eq(res.findings, ())

def test_excluded_and_included_paths():
    bad = "// %s\n" % _MASTER
    res = _run(files = {
        "third_party/foo/bar.cc": bad,
        "scripts/third_party/d3/d3.js": bad,
        "golden/foo.txt": bad,
        "src/foo/golden/bar.txt": bad,
        "goldens/foo.txt": bad,
        "src/foo/goldens/bar.txt": bad,
        "docs/contribute/governance/rfcs/0001_foo.md": bad,
        "docs/contribute/governance/rfcs/sub/0002_bar.md": bad,
        # Non-excluded paths that should still be checked:
        "docs/contribute/other.md": bad,
        "src/my_golden_file.cc": bad,
        "docs/contribute/governance/rfcs/_rfcs.yaml": bad,
    })
    asserts.eq(
        res.findings,
        (
            _file_finding("docs/contribute/governance/rfcs/_rfcs.yaml", 1, 4, _MASTER, _WORDS[_MASTER]),
            _file_finding("docs/contribute/other.md", 1, 4, _MASTER, _WORDS[_MASTER]),
            _file_finding("src/my_golden_file.cc", 1, 4, _MASTER, _WORDS[_MASTER]),
        ),
    )

def test_words_file_itself_excluded():
    # Even when respectful_code_words.json itself is modified, it must not flag.
    res = testing.run(
        inclusive_language,
        files = {
            "tools/mdlint/rules/respectful_code_words.json": json.encode(_WORDS),
        },
    )
    asserts.eq(res.findings, ())

def test_commit_messages_checked_and_urls_and_directives_respected():
    msg = "\n".join([
        "[foo] Update %s config" % _MASTER,
        "",
        "Matches https://example.com/refs/heads/%s/foo cleanly." % _MASTER,
        "Ignored %s line %s ignore" % (_DUMMY, _DIR),
        "%s disable" % _DIR,
        "Quoted upstream %s error" % _SLAVE,
        "%s enable" % _DIR,
        "Run a %s check." % _SANITY,
    ])
    commit = testing.commit(hash = "a" * 40, message = msg)
    res = _run(commits = [commit])
    asserts.eq(
        res.findings,
        (
            _commit_finding("a" * 40, 1, 14, _MASTER, _WORDS[_MASTER]),
            _commit_finding("a" * 40, 8, 7, _SANITY, _WORDS[_SANITY]),
        ),
    )

def test_capitalized_word_list_keys():
    cap_key = "Mast" + "er"
    res = _run(
        files = {"src/foo.cc": "hello %s\n" % _MASTER},
        words_content = json.encode({cap_key: "main, primary"}),
    )
    asserts.eq(
        res.findings,
        (_file_finding("src/foo.cc", 1, 7, _MASTER, "main, primary"),),
    )

def test_empty_word_list():
    res = _run(
        files = {"src/foo.cc": "hello %s\n" % _MASTER},
        words_content = "{}",
    )
    asserts.eq(res.findings, ())
