# Commit message style guide

The Git project provides [general guidelines][general-guidelines]{:.external}
which include how to compose commit messages. When writing a commit message,
follow these guidelines:

* [General guidelines](#general-guidelines)
* [Add a paragraph](#add-paragraph)
* [Add an associated bug](#add-bug)
* [Optionally indicate multiple steps](#indicate-multiple-steps)
* [Add test information](#add-tests)
* [Keep footers in the final paragraph](#footers)
* [Use Change-Id to refer to related changes](#use-change-id)

## General guidelines {#general-guidelines}

* Add an empty line between the capitalized first line (summary of the commit)
  and the additional [detailed description](#add-paragraph).

* If possible, limit the first line to 50 characters and the
  [detailed description](#add-paragraph) to 72 characters per line.

  * The detailed description is recommended but can be omitted if the change
    is well explained by the first line.
  * The 50 characters limit is not a hard limit.

* Make use of [issue tracker integration](#add-bug), but not in the first line.
* Use the [imperative mood](https://en.wikipedia.org/wiki/Imperative_mood)
  with a specific verb that states the behavioral change or outcome. For
  example, "Drop expired neighbor entries" or "Fix memory leak in file.cc",
  not "Align neighbor cache handling" or "I fixed a memory leak in file.cc".

* Do not reference relative points in time, private URLs, private API keys, or
  passwords. Avoid referencing individuals or user names unless they are
  directly the subject of the change.

  * As a narrow exception, tool-injected tracking [footers](#footers) (such as
    `Intent:`) may contain private URLs.

## Add paragraph {#add-paragraph}

Help reviewers understand the change in the context of the surrounding project
and related changes: explain what changes in concept, why it is needed now
(rather than relying solely on a linked bug), and any subtleties, trade-offs,
or caveats that do not belong in code comments. Keep the body concise and
scannable, using short paragraphs as the default and brief bullets when a
change covers several distinct behaviors, edge cases, or non-obvious choices.

When writing the body:

* Focus on the behavioral change (at whatever level it operates), its user or
  caller impact, and why it is needed, rather than prior state, unchanged
  behavior, incidental details, or how the change was developed.
* Apply a high bar when documenting rationale or trade-offs: cover
  hard-to-reverse choices, public interface changes, risks, and real
  alternatives you seriously considered. Omit routine choices, never
  invent straw-man alternatives, and do not cite private discussions or
  attribute choices to individuals.
* Write in plain language using short, direct, active-voice sentences rather
  than walking through files, pasting commands, listing test cases, or repeating
  implementation details that are clearer in the diff.
* Mention specific symbols only when they are part of an external or
  user-facing interface.
* Keep messages self-contained and timeless. Track out-of-scope follow-ups and
  remaining gaps on the bug rather than listing them in the commit body.

For example, see [this commit][style-guide-example]:

```none {:.devsite-disable-click-to-copy}
Adding Fuchsia Commit message style guide

This change centralizes all commit message style guide into one style
guide. It also removes duplicate content from existing pages and points
to the new style guide instead.

Change-Id: I307e5b24df4273661d22c52c81038de50600c76c
```

## Add bug {#add-bug}

If you want Fuchsia Gerrit to know what issue this change is associated with,
you need to add the `Bug: <issue-tracker-ID>` line. To associate multiple issues
with a change, list each bug in a separate line. For example:

```none {:.devsite-disable-click-to-copy}
[parent][component] Update component in Fuchsia

Write the details of a commit message here.

Bug: 82657
Bug: 82658
Test: Added test X.
```

The difference between `Bug:` and `Fixed:` (or `Fixes:`) is that `Fixed:` and
`Fixes:` automatically close the issue for you once your change is submitted,
whereas `Bug:` only comments on your issue once submitted. If you have multiple
changes attached to your issue, use the `Bug:` tag for all the changes up until
the final change. Use `Fixed:` or `Fixes:` on the final change, so that the
issue is closed.

When no tracking issue applies, omit the issue footer rather than writing
`Bug: None`, and never invent an issue ID.

## Indicate multiple steps {#indicate-multiple-steps}

When executing a change that requires multiple steps across various repositories
(for instance, to soft transition APIs defined in one repository and used in
others), indicate multiple steps by referencing the last step taken and the next
step taken.

This enables reviewers and those looking at the log to understand and navigate
the totality of the change. When possible, it is encouraged to provide all steps
to complete the migration in each commit log (but that may be impractical in
some cases).

Here's an example (adapted from
[this commit message][multi-step-example])
with multiple steps:

```none {:.devsite-disable-click-to-copy}
Support for flexible enums (1/3)

Step 1 of 3. Generate flexible enum helpers and default unknown
placeholders in Go FIDL bindings so runtimes can distinguish unknown
strict and flexible enum values during marshaling.

Step 2: I1102f244aa5ab4545fab21218c1da90be08604ec
Step 3: If0a047a4db804a183e984676217b31e17b4af0ea

Test: fx test fidl_go_conformance at If0a047a4db804a183e984676217b31e17b4af0ea
Change-Id: Id71eb879e4d7dfabe228cc7b4e2fedb7f52db7b7
```

## Add test information {#add-tests}

Developers are responsible for high-quality automated testing of their code.
Reviewers are responsible for pushing back on changes that do not include
sufficient tests. See
[Fuchsia testability rubrics](/docs/development/testing/testability_rubric.md)
for more information on how to introduce testable and tested code in the Fuchsia
project.

If the testing instructions are complex, create an issue and provide a link to
that issue in the change description.

In some cases, certain behavior changes cannot be tested because Fuchsia lacks
some particular piece of infrastructure. If so, create an issue in the tracker
about the necessary infrastructure support and provide the bug number in the
change description, in addition to describing how the change is tested manually.

Sometimes, people will specify the `Test:` tag to indicate tests run on the
change. This line is only an indicator to human reviewers and has no effect on
the behavior of presubmit tests.

For more commit message options, see the
[Commit message options][commit-message-options] guide.

## Keep footers in the final paragraph {#footers}

The Change-Id gets added automatically when you commit your changes. Place all
colon footers (such as `Bug:`, `Fixed:`, `Test:`, and options in
[Commit message options][commit-message-options]) in a single contiguous final
paragraph with no blank lines between them and `Change-Id:` last, so Git,
Gerrit, and presubmit can parse them. Keep every footer unwrapped on a single
line (use multiple lines for multiple entries), and place equals-sign
pseudo-footers (such as `NO_IFTTT=`) in a separate paragraph immediately above
the colon trailer block so `git interpret-trailers` parsing stays intact.

For more specific details, see the
[Git interpret trailer rules](https://git-scm.com/docs/git-interpret-trailers).

## Use Change-Id to refer to related changes {#use-change-id}

To reference another Gerrit change in a commit message, always use the
Change-Id.

Using the Change-Id is preferred since:

The git SHA is only known after a change is merged, and while guidance could be
given to use the Change-Id in one case, and the git SHA in the other, prefer
uniform guidance. Furthermore, you cannot reference other repositories using the
git SHA.

The link to the change is assigned by Gerrit, and is not part of the persistent
history of the repository. Should the review mechanism change, the Change-Id
will continue to be part of the recorded history, whereas the change's number
will not. There are also rare occurrences where change numbers may be lost, for
example, due to re-indexing issues.

For instance, to refer to the change that added
[RFC-0042](/docs/contribute/governance/rfcs/0042_non_nullable_types.md), use
`I32b966810d21a249647887fa45b61720ad01714c`, and not the git SHA
`5d40ee8c42d1b0e4d8b690786da12a0a947c1aaa` or the link to the change,
<https://fuchsia-review.googlesource.com/c/fuchsia/+/284569>.

<!-- Reference links -->

[commit-message-options]: /docs/development/source_code/commit_message_options.md
[general-guidelines]: https://git-scm.com/book/en/v2/Distributed-Git-Contributing-to-a-Project
[multi-step-example]: https://fuchsia-review.googlesource.com/c/fuchsia/+/423314
[style-guide-example]: https://fuchsia-review.googlesource.com/c/fuchsia/+/569681
