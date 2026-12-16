# `ProofLib/Solvers`: Deterministic Pure Solvers (Non-BV, Non-SMT)

`ProofLib/Solvers` provides deterministic, zero-TCB Lean 4 tactics for recurring pure structural and algebraic obligations outside bitvector SMT. Every tactic constructs standard Lean kernel proofs resting strictly on `[propext, Classical.choice, Quot.sound]` (zero `ofReduceBool`, zero external solver calls, zero Mathlib imports).

`ProofLib.Solvers` is re-exported by `ProofLib`, and can also be imported standalone (`import ProofLib.Solvers`) without pulling in ISA semantics, `SepProp`, `SymExec`, or `BV`.

---

## 1. `list_solve` & `list_norm` ([`ListSlice.lean`](ListSlice.lean), [`ListSliceLemmas.lean`](ListSliceLemmas.lean))

### When to Reach for `list_solve` / `list_norm`

Reach for **`list_solve`** whenever your goal is a pure `List α` or byte-buffer obligation involving any combination of:

- **Slice / concatenation algebra**: `[]`, `::`, `++`, `List.take`, `List.drop`, `List.extract`, `List.replicate`, `List.map`, `Carbon.Pure.readSlice`, `Carbon.Pure.writeSlice`, `List.set`
- **Adjacent segment coalescing & splitting**: e.g. `bs.take n ++ (bs.drop n).take m = bs.take (n + m)`, `(bs.drop off).take (rem + 1) = bs[off] :: (bs.drop (off + 1)).take rem`, `xs.extract a b ++ xs.extract b c = xs.extract a c`, `k ++ replicate n 0 ++ replicate (64 - (k ++ replicate n 0).length) 0 = k ++ replicate (64 - k.length) 0`
- **Prefix-loop invariants** with explicit unfolding: `list_solve [mapPrefix]`, `list_solve [copyPrefix]`, `list_solve [fillPrefix]`, or `list_solve [myDef1, myDef2]`
- **Little-endian byte-list roundtrips & splits**: `Arm64.leBytes{16,32,64,128} (Arm64.word*OfBytesLE bs off)`, `Arm64.leBytes128 (hi ++ lo)`, and slicing `leBytes128` into `leBytes64 ++ leBytes64`
- **Length, emptiness, & indexing**: `List.length` arithmetic (`=`, `≤`, `<`), `xs = []`, `xs ≠ []`, `xs[i]'h`, `xs[i]?`, `xs.getD i d`, and `List.set` / disjoint `writeSlice` commutation

Reach for **`list_norm`** when a list equality is only an intermediate step (e.g. before substituting a non-structural hypothesis `h : xs = ys`) or when you only want to simplify `List.length` subterms without failing if the goal remains open.

Do **not** use `list_solve` for:
- Bitvector arithmetic/mask/shift goals (use `bv_solve` from [`../BV/README.md`](../BV/README.md))
- Separation-logic spatial framing (`ptsTo` / `SepProp` — use `sep_perm` / `sep_frame` from [`../Sep/README.md`](../Sep/README.md))
- Inductive list properties (`List.foldl`, `List.filter`, `List.reverse` induction)

### How It Works

1. **Piece-table normalization**: Lowers every `List α` expression into a coalesced right-associated sequence of typed segments — `sliceSeg base lo len := (base.drop lo).take len` or `List.replicate len val` — with kernel equality proofs at every step. `List.map f` is pushed inward, `xs[i]`/`xs.getD i d` singletons are recognized as length-1 `sliceSeg`s so `x[off] :: (x.drop (off + 1)).take rem` coalesces immediately, and adjacent compatible segments merge unconditionally via `sliceSeg_append_adjacent_eq` / `replicate_append_replicate`.
2. **Common-partition refinement**: When matching two normalized segment lists whose boundary points differ, splits the longer front segment at the shorter segment's length and continues matching, discharging linear `Nat` offset/length side conditions via length-aware `omega`.
3. **Extensional & indexing fallback**: For symbolic `List.set` / overlapping indexing obligations not closed by segment matching, proves `lhs.length = rhs.length`, applies `List.ext_getElem`, and discharges the pointwise element equality via bounded `ite`/`dite` pruning and splitting.

### Extending with Custom Fixed-Width Encoders (`@[list_solve_len]`)

Tag any fixed-width byte-packer length lemma with `@[list_solve_len]` so `list_solve` tracks its length automatically inside `omega`:

```lean
@[list_solve_len] theorem packHeader_length (h : Header) : (packHeader h).length = 24 := ...
```

### Debugging

Enable `set_option proofLib.listSolve.trace true` to log segment counts and fallback diagnostics.

---

## 2. `nat_ring` & `nat_divmod` ([`NatAlgebra.lean`](NatAlgebra.lean), [`NatAlgebraLemmas.lean`](NatAlgebraLemmas.lean))

### When to Reach for `nat_ring`

Reach for **`nat_ring`** (Mathlib-free, `rfl`-reflected) whenever your goal is:

- **An exact `Nat` commutative semiring polynomial identity**: e.g. `(a + b) * (a + b) = a * a + 2 * a * b + b * b`, Horner base-`2^k` expansions (`b0 + 256 * (b1 + 256 * b2) = ...`), distributivity/associativity/commutativity rearrangements, or symbolic exponent shifts (`2 ^ (s + 7) = 128 * 2 ^ s`)
- **A `Nat` modular polynomial congruence `lhs % m = rhs % m`** for either **symbolic** or **concrete** `m`: e.g. `(a + b * m) % m = a % m`, `((a % m) * (b + c * m) + d * m) % m = (b * a) % m`, `(65522 * x + 131043 * y) % 65521 = (x + y) % 65521`
- **An exact `Int` commutative ring polynomial identity**: e.g. `(a - b) * (a + b) = a ^ 2 - b ^ 2`, `(x - y) ^ 3 = ...`, Barrett/Montgomery algebraic rearrangements

### When to Reach for `nat_divmod`

Reach for **`nat_divmod`** whenever your goal involves `Nat` Euclidean division, modulo, shifts, masks, or alignment:

- **Automatic `Nat.mod_eq_of_lt` / `Nat.div_eq_of_lt` elimination** (including automatic `BitVec.isLt` upper-bound harvesting): e.g. `(a.toNat + b.toNat) % 65536 = a.toNat + b.toNat` for `a b : BitVec 8`
- **Radix-`2^k` shift/mask lowering & Horner pack/unpack**: `((hi <<< 8) + lo) >>> 8 = hi`, `((hi <<< 8) + lo) &&& 0xff = lo`, `(256 * q + r) / 256 = q`, `(256 * q + r) % 256 = r`, `(x >>> 3) >>> 5 = x / 256`, `(x % 65536) / 256 = (x / 256) % 256`, `x &&& (2 ^ k - 1) = x`
- **Power-of-two & linear alignment divisibility (`e % d = 0`)**: `(2 ^ k) % 8 = 0` (`3 ≤ k`), `(2 ^ k) % (2 ^ j) = 0` (`j ≤ k`), `(16 * a + 2 ^ k + 32 * b) % 16 = 0`, `(8 * a - 8 * b) % 8 = 0`

Do **not** use `nat_ring` / `nat_divmod` for:
- Fixed-width `BitVec` bitwise/overflow/flag goals (use `bv_solve` from [`../BV/README.md`](../BV/README.md))
- Pure linear `Nat`/`Int` inequalities without nonlinear products or `div`/`mod` (use `omega` directly)

---

## 3. `cond_norm`, `cond_solve`, & `cond_solve!` ([`CondNorm.lean`](CondNorm.lean), [`CondNormLemmas.lean`](CondNormLemmas.lean))

### When to Reach for `cond_norm` / `cond_solve` / `cond_solve!`

Reach for **`cond_solve`** (or non-failing **`cond_norm`** mid-proof) whenever your goal involves:

- **Hypothesis-aware `ite`/`dite`/`cond` pruning** without unfolding user definitions: e.g. `(if a < c then (if b ≤ a then 0 else a + b) else 99) = a + b` under `a + 3 ≤ b`, `b < c`, or `if x.toNat < 256 then ...` for `x : BitVec 8`
- **`Bool`↔`Prop` reflection**: `((x == y) && !(a < b)) = true → x = y ∧ b ≤ a`, `((x == y) && (a != b)) = true ↔ x = y ∧ a ≠ b`
- **`Option` / `Except` / `Prod` `do`-block inversion**: unpacking `(do let a ← m; let b ← f a; g b) = some r` or guarded `(if c then Except.ok a else Except.error e) >>= f = Except.ok r` without manual `cases` / `simp` boilerplate

Reach for **`cond_solve!`** when an undecided `ite`/`dite` condition needs bounded `by_cases` splitting (depth ≤ 3), e.g. `(if a < b then b - a else 0) + a = if a < b then b else a`.

Do **not** use `cond_solve` for:
- Deep structural list/slice reasoning (use `list_solve`)
- Fixed-width `BitVec` bitwise goals (use `bv_solve`)

---

## 4. `list_sum_solve` ([`ListSum.lean`](ListSum.lean), [`ListSumLemmas.lean`](ListSumLemmas.lean))

### When to Reach for `list_sum_solve`

Reach for **`list_sum_solve`** whenever your goal is a linear `Nat` equality or inequality over `List.sum`, `List.map`, `List.filter`, `List.flatMap`, `List.take`, `List.drop`, `List.replicate`, `List.append`, or `List.length`:

- **Linear functional expansion**: `(xs.map fun x => 3 * f x + 2 * g x + 1).sum = 3 * (xs.map f).sum + 2 * (xs.map g).sum + xs.length`
- **Filter & slice partitions / budget bounds**: `((xs.filter p).map fun x => 4 * f x + 1).sum + ((xs.filter fun x => !p x).map fun x => 4 * f x + 1).sum = 4 * (xs.map f).sum + xs.length`, `((xs.filter p).map fun x => f x - g x).sum ≤ (xs.map f).sum`, `(xs.take n).sum ≤ xs.sum`, `(xs.filter p).length ≤ xs.length`
- **`flatMap` length/sum & pointwise monotonicity**: `(xs.flatMap f).length = (xs.map fun x => (f x).length).sum`, `(xs.map f).sum ≤ xs.length * k` under `∀ x ∈ xs, f x ≤ k`, `f x ≤ (xs.map f).sum` under `x ∈ xs`

Do **not** use `list_sum_solve` for:
- List equality / slice concatenation goals (use `list_solve`)
- Nonlinear `List.sum` products or general `List.foldl` inductions

---

## 5. `enc_cursor_solve`, `cursor_solve`, & `enc_cursor_norm` ([`EncCursor.lean`](EncCursor.lean), [`EncCursorLemmas.lean`](EncCursorLemmas.lean))

### When to Reach for `enc_cursor_solve` / `cursor_solve`

Reach for **`enc_cursor_solve`** (or **`enc_cursor_solve [myEncoder, ...]`**) whenever your goal involves:

- **Relational `Specs.Codec.Enc` combinators**: forward introduction (`(myEnc x).runs ctx () wire`), backward inversion (`(myEnc x).runs ctx () wire → ...`), canonical uniqueness (`w₁ = w₂`), and permissive/limit inclusion over `pure`, `bind`, `fail`, `emit`, `check`, `checkCanon`, `limit`, `pick`, `pickCanon`, `or`/`<|>`, `capture`, `ofFn`, and `encodeBy`
- **Prefix-cursor wire framing & splitting** (**`cursor_solve`**):
  - Length-matched append cancellation (`w₁ ++ r₁ = w₂ ++ r₂` with provable `w₁.length = w₂.length` or `r₁.length = r₂.length`)
  - Fixed-width / length-prefixed header extraction (`(hdr ++ payload ++ crc).take n = hdr`, `((hdr ++ payload ++ crc).drop n).take m = payload`)
  - `Option (α × List γ)` and `Except ε (α × List γ)` cursor-monad bind inversion and prefix-telescoping roundtrips (`parse (encode x ++ rest) = some (x, rest)`)
- **Custom relational encoders**: pass local `*_iff` rules via `enc_cursor_solve [MyEnc.bind_iff, MyEnc.emit_iff]` or tag them `@[enc_cursor_simp]`

Reach for **`enc_cursor_norm`** when you only want to unfold combinators, cancel matched prefixes, and unpack cursor hypotheses without failing if the remaining domain-specific goal still needs manual steps.

Do **not** use `enc_cursor_solve` for:
- Separation-logic read/write buffer framing (`SliceCursorOwn` / `BufMutSliceOwn` — use [`../Codec/README.md`](../Codec/README.md) and `sep_frame`)
- Pure non-cursor byte-slice coalescing or `writeSlice`/`List.set` goals (use `list_solve` above)
