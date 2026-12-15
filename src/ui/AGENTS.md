# Fuchsia UI (`//src/ui`)

## Governing DESIGN.md Contracts

Some subdirectories under `//src/ui` maintain an in-tree `DESIGN.md` stating
cross-object, cross-thread, and cross-frame invariants that headers alone
cannot express.

Before editing or reviewing files under `//src/ui`:

- Check for a `DESIGN.md` in the file's directory or ancestor directories, as
  well as any `DESIGN.md#anchor` citations in comments on the touched files or
  their paired header/source files.
- For files inside a `DESIGN.md`'s directory tree, read the full `DESIGN.md`
  (or `#changing` and every section governing the change). For external files
  citing a `DESIGN.md`, read `#changing` and every cited `#anchor` section.
- Follow each applicable `DESIGN.md`'s `#changing` rules when editing code or
  `DESIGN.md` (a change that contradicts a stated rule must amend that rule in
  the same CL, stating the measurement, bug, or API change that prompted it;
  renaming or removing an `{#anchor}` updates every citation in the same CL).
- Repeat the path prefix on every anchor in multi-anchor citations (for
  example, `(DESIGN.md#priority, DESIGN.md#metrics)`) so `git grep` finds each
  citation.
