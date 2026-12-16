# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Utility functions used by multiple bazel rules and macros."""

load("@bazel_skylib//lib:paths.bzl", "paths")
load("@fuchsia_rules_common//:local_actions.bzl", "LOCAL_ONLY_ACTION_KWARGS")

def find_single_file(ctx, files, file):
    """Finds the single file in `files` named `file`.

    The files may come from a glob over another build system's outputs and not
    exist when Bazel analyzes the graph (such as during a `bazel cquery` on a
    clean build directory). Failing analysis in that case breaks queries, so a
    missing `file` creates a failing action instead. Multiple matches of `file`
    still fail analysis.

    Args:
        ctx: The rule context.
        files: A list of files.
        file: The basename of the file to find.

    Returns:
        A (matched_file, error_outputs) tuple. `matched_file` is the single
        file named `file`, or the failing action's output File if `file` is
        missing. Add `error_outputs` to both `DefaultInfo.files`, so direct
        builds and downstream actions consuming `files` fail before using the
        placeholder file, and `OutputGroupInfo(_validation = ...)`, so
        downstream builds fail even if they don't consume `DefaultInfo.files`
        as action inputs.
    """
    matching_files = [f for f in files if f.basename == file]
    if matching_files:
        return select_single_file(matching_files, file), []

    error_output = ctx.actions.declare_file(ctx.label.name + "_missing_" + file + ".error")
    ctx.actions.run_shell(
        outputs = [error_output],
        command = "printf '%s\\n' \"$1\" >&2 && exit 1",
        arguments = ["Could not find {} among the {} files of {}: {}{}".format(
            file,
            len(files),
            ctx.label,
            [f.path for f in files[:10]],
            " ..." if len(files) > 10 else "",
        )],
        mnemonic = "CheckAssemblyInputFiles",
        progress_message = "Reporting missing input files of %{label}",
        **LOCAL_ONLY_ACTION_KWARGS
    )

    return error_output, [error_output]

def find_dir_containing(ctx, files, file):
    """Finds the directory of the single file in `files` named `file`.

    Like `find_single_file()`, a missing `file` creates a failing action instead
    of failing analysis, so queries over unbuilt outputs still succeed. Multiple
    matches of `file` still fail analysis.

    Args:
        ctx: The rule context.
        files: A list of files.
        file: The basename of the file to find.

    Returns:
        A (directory, error_outputs) tuple. `directory` is the directory that
        contains `file` (or `files` itself, if it's a single directory), or a
        placeholder path if `file` is missing. Add `error_outputs` to both
        `DefaultInfo.files` and `OutputGroupInfo(_validation = ...)`.
    """
    if len(files) == 1 and files[0].is_directory:
        return files[0].path, []
    matched, error_outputs = find_single_file(ctx, files, file)
    if error_outputs:
        # Queries only see this path in providers, and any build that would pass
        # it to a tool also has to run the failing action from
        # find_single_file() first.
        return paths.join(matched.dirname, ctx.label.name + "_missing_dir"), error_outputs
    return paths.dirname(matched.path), []

def select_root_dir(files):
    """Finds the top-most directory in a set of files.

    Args:
      files: A list of files.

    Returns:
      The top-most directory.
    """
    if len(files) == 1 and files[0].is_directory:
        return files[0].path
    shortest = paths.dirname(files[0].path)
    for file in files:
        directory = paths.dirname(file.path)
        if len(directory) < len(shortest):
            shortest = directory
    return shortest

def select_single_file(files, basename, error_footer = ""):
    """Finds a single file with a given basename. Multiple matches will fail.

    Args:
      files: A list of files.
      basename: The basename of the desired file.
      error_footer: Optionally adds a non-generic error message footer.

    Returns:
      The single file matching the basename.
      It's guaranteed that exactly one file matches that basename.
    """
    matching_files = [file for file in files if file.basename == basename]

    if not matching_files:
        NO_MATCHING_FILE = "\n\nCould not find {} in {}.\n{}".format(
            basename,
            files,
            error_footer,
        ).rstrip() + "\n\n"
        fail(NO_MATCHING_FILE)

    if len(matching_files) > 1:
        AMBIGUOUS_FILE_MATCH = "\n\nToo many matches of {} in {}. (Multiple matches are not allowed).\n{}".format(
            basename,
            files,
            error_footer,
        ).rstrip() + "\n\n"
        fail(AMBIGUOUS_FILE_MATCH)

    return matching_files[0]

def select_multiple_files(files, basename, error_footer = ""):
    """Finds all files that match the given basename. Zero matches will fail.

    Args:
      files: A list of files.
      basename: The basename of the desired files.
      error_footer: Optionally adds a non-generic error message footer.

    Returns:
      A list of files matching the basename.
      It's guaranteed that this list is non-empty.
    """
    matching_files = [file for file in files if file.basename == basename]

    if not matching_files:
        # Assign error string to variable for a cleaner stack trace.
        NO_MATCHING_FILES = "\n\nCould not find any {} in {}.\n{}".format(
            basename,
            files,
            error_footer,
        ).rstrip() + "\n\n"
        fail(NO_MATCHING_FILES)

    return matching_files
