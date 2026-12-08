# `ProofLib/Meta`: Standard-Library Compatibility Shims

[`Compat.lean`](Compat.lean) (re-exported automatically by `public import ProofLib`) conditionally backfills standard `Init` lemmas added in Lean `4.34+` when elaborating under Lean `4.33`, while emitting **zero declarations** whenever `Init` already defines the constant.

---

## 1. Conditional Backfill Command (`backfill_if_missing`)

Defined in `namespace ProofLib.Meta.Compat` (`open scoped ProofLib.Meta.Compat`):

```lean
scoped syntax "backfill_if_missing " ident " : " command : command
```

`elabBackfillIfMissing` checks `(← Lean.getEnv).contains id.getId` and elaborates the trailing command **only** if `id` is absent from the environment. Use this pattern whenever introducing a compatibility shim so upgrading the Lean toolchain never causes duplicate-declaration errors.

---

## 2. Available Backfilled Lemmas (Root Namespace)

Because `ProofLib` re-exports `Compat.lean`, all lemmas below are directly available in every proof module with no extra `open`:

| Category | Exact Lemma Names | Signature / Notes |
|---|---|---|
| Conditional (`ite` / `dite`) | `ite_eq_left`, `ite_eq_right`, `dite_eq_left`, `dite_eq_right` | `(hc : c) → (ite c t e) = t`, `(hnc : ¬c) → (ite c t e) = e`, and dependent `dite` equivalents (use instead of deprecated `if_pos`/`if_neg`) |
| `Bool` equalities | `Bool.eq_false_of_ne_true`, `Bool.eq_true_of_ne_false`, `Bool.ne_false_of_eq_true` | `b ≠ true → b = false`, `b ≠ false → b = true`, `b = true → b ≠ false` |
| `List.Nodup` injectivity | `List.nodup_iff_eq_of_getElem_eq`, `List.Nodup.eq_of_getElem_eq`, `List.Nodup.getElem_inj`, `List.Nodup.getElem?_inj` | Index injectivity `xs[i] = xs[j] ↔ i = j` and `xs[i]? = xs[j]? ↔ i = j` for duplicate-free lists |
