# `ProofLib/Object`: Relocatable Atoms, `LinkPlacement`, & `.rodata` Tables

`ProofLib/Object/` and [`../Core/ObjUnit.lean`](../Core/ObjUnit.lean) (`namespace Carbon.ObjLink`) model compiler-emitted `.text`, `.rodata`, `.data.rel.ro`, `.data`, and `.bss` sections as relocation-carrying **atoms** verified over an **abstract `pl : LinkPlacement`**. Subsystem proofs never hardcode concrete ELF virtual addresses (`0x20...`) and never import concrete `*BinPlacement.lean` files; concrete addresses are bound once at the very top level (`Link.lean`) via [`../Process/StaticCarve.lean`](../Process/StaticCarve.lean).

---

## 1. Atom & Placement Model ([`Types.lean`](Types.lean), [`ElfSlice.lean`](ElfSlice.lean), [`StaticTypes.lean`](StaticTypes.lean))

### Relocatable Object AST (`Carbon.ObjLink`)

```lean
structure AtomId where
  unit : String
  idx  : Nat

inductive TargetRef where
  | atom (id : AtomId) (secOff : Nat)
  | sym  (name : String) (weak : Bool)

structure RelocSite where
  offset : Nat
  kind   : Arm64.Obj.RelocKind    -- .call26, .jump26, .adrPrelPgHi21, .addAbsLo12Nc, .ldst*AbsLo12Nc,
                                  -- .adrGotPage, .ld64GotLo12Nc, .abs64, .abs32, .prel32, ...
  target : TargetRef
  addend : Int := 0

structure CodeAtom where
  id        : AtomId
  debugName : String := ""
  align     : Nat := 4
  bytes     : List (BitVec 8)
  relocs    : List RelocSite := []

inductive DataKind where | rodata | dataRelRo | writableData | bss

structure ObjDataAtom where
  id        : AtomId
  debugName : String := ""
  kind      : DataKind
  align     : Nat := 1
  size      : Nat
  bytes     : List (BitVec 8) := []
  relocs    : List RelocSite := []

structure ExportDef where name : String; atom : AtomId; offset : Nat := 0; weak : Bool := false
structure ObjUnit   where name : String; code : List CodeAtom := []; data : List ObjDataAtom := []; exports : List ExportDef := []
```

### Abstract `LinkPlacement`

```lean
structure LinkPlacement where
  atomAddr  : AtomId → BitVec 64             := fun _ => 0#64
  symAddr   : String → BitVec 64             := fun _ => 0#64
  undefWeak : String → Bool                  := fun _ => false
  gotSlot   : TargetRef → BitVec 64          := fun _ => 0#64
  veneerAt  : AtomId → Nat → Option (BitVec 64) := fun _ _ => none
```

- **`pl.resolveTarget (t : TargetRef) (addend : Int) : BitVec 64`**: Computes target base (`pl.atomAddr id + secOff` or `pl.symAddr name`, or `0#64` if `pl.isUndefWeakTarget t`) plus signed `addend`.
- **`pl.callTargetAddend (atomId : AtomId) (off : Nat) (tgt : TargetRef) (addend : Int) : BitVec 64`**: Effective direct-branch destination at `(atomId, off)` (`pl.veneerAt atomId off` when present, or `pl.resolveTarget tgt addend`; `@[simp]` lemmas `callTargetAddend_zero`, `_noVeneer`, `_veneer`). Backs non-zero-addend `.call26`/`.jump26` steppers `step_{atom,range,singleReloc}_call26_addend` (`_frameX30`) and `tail_{atom,range,singleReloc}_jump26_addend`, while un-relocated intra-atom `BL` calls step via `step_{atom,range}_bl_noReloc` (`_frameX30`) and `step_word_bl` (`_frameX30`) in [`../Core/ObjUnit.lean`](../Core/ObjUnit.lean).
- **`pl.isUndefWeakTarget : TargetRef → Bool`**:
  - `.atom _ _` → `false` (definitionally!)
  - `.sym _ false` → `false` (definitionally! Non-weak symbols need **zero** `undefWeak` hypotheses!)
  - `.sym name true` → `pl.undefWeak name` (only weak symbols require `pl.undefWeak name = false` when resolved).
- **Placement rebinding & dead-symbol masking ([`Types.lean`](Types.lean), [`../Core/ObjUnit.lean`](../Core/ObjUnit.lean))**:
  - `rebindPlSym pl callerId canonId`: Rebinds `canonId`'s `atomAddr` and `veneerAt` to `callerId` while preserving `symAddr`, `undefWeak`, and `gotSlot`; pair with `codeAtomLoaded_rebindSym : CodeAtomLoaded callerAtom pl ⊢ CodeAtomLoaded canonAtom (rebindPlSym pl callerAtom.id canonAtom.id)` to reuse a canonical atom proof across duplicate/identical code atoms whose relocations target symbols only.
  - `rebindPlAtom1 pl callerId canonCallerId calleeId canonCalleeId`: Rebinds both caller and callee `atomAddr` (and caller `veneerAt`) while preserving `symAddr`, `undefWeak`, and `gotSlot`.
  - `maskDeadSyms pl dead`: Zeroes `pl.symAddr s` for `s ∈ dead` while preserving every other field (`codeAtomLoaded_maskDeadSyms`, `roDataAtomLoaded_maskDeadSyms`, `gotSlotFrozen_maskDeadSyms`, etc.; wired into `elab_static_carve ... masking [...]` in [`../Process/README.md`](../Process/README.md)).

---

## 2. Per-Atom Spatial Assertions ([`../Core/ObjUnit.lean`](../Core/ObjUnit.lean))

| Assertion (`Carbon.ObjLink`) | Persistence / Ownership | Meaning |
|---|---|---|
| `CodeAtomLoaded (atom : CodeAtom) (pl : LinkPlacement)` | `[SepPersistent]` | `atom` is 4-byte aligned in user VA space and mapped executable (`codeAt`) with all `atom.relocs` validly encoded at `pl.atomAddr atom.id`. |
| `CodeAtomRangeLoaded (atom : CodeAtom) (pl : LinkPlacement) (startOff endOff : Nat)` | `[SepPersistent]` | Sub-range `[startOff, endOff)` of `atom` is mapped executable at `pl.atomAddr atom.id + startOff` while preserving `atom.id`, `pl.atomAddr atom.id + off`, and `pl.veneerAt atom.id off` (`CodeAtomLoaded.rangeLoaded`, `CodeAtomRangeLoaded.subrange`, `CodeAtomLoaded.sliceRangeLoaded`). |
| `RODataAtomLoaded (atom : ObjDataAtom) (pl : LinkPlacement)` | `[SepPersistent]` | `atom` is aligned and frozen (`ptsTo _ .discarded _`) at `pl.atomAddr atom.id` realizing `atom.bytes` + relocated `.abs64`/`.abs32` entries (see [`../ABI/RodataReloc.lean`](../ABI/RodataReloc.lean)). |
| `GotSlotFrozen (pl : LinkPlacement) (tgt : TargetRef)` | `[SepPersistent]` | 8-byte GOT entry at `pl.gotSlot tgt` permanently holds `leBytes64 (pl.resolveTarget tgt 0)` (used by `ADRP + LDR [Xn, #:got_lo12:sym]`). |
| `VeneerLoaded (veneerAddr targetAddr : BitVec 64)` | `[SepPersistent]` | Standard 4-instruction linker range-extension veneer (`ADRP x16 + ADD x16 + BR x16`) at `veneerAddr` jumping to `targetAddr`. |
| `RWDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement)` | Exclusive (`.full`) | Writable `.data` / `.tdata` atom initialized at `execve` start (`ptsTo (pl.atomAddr atom.id) .full slice`). |
| `BssDataAtomInit (atom : ObjDataAtom) (pl : LinkPlacement)` | Exclusive (`.full`) | Zero-initialized `.bss` atom `ptsTo (pl.atomAddr atom.id) .full (List.replicate atom.size 0#8)` (`BssDataAtomInit.of_rwDataAtomInit_zero`). |

Static ELF descriptors emitted into `<Target>BinPlacement.lean` (`StaticAtomKind`, `StaticAtomEntry`, `StaticElfConfig`) live in [`StaticTypes.lean`](StaticTypes.lean) and feed `elab_static_carve` (see [`../Process/README.md`](../Process/README.md)).

---

## 3. The Per-Module `*Placement pl` Structure Pattern

Rather than threading 15 separate `hsym_*` and `hven_*` hypotheses into every theorem—or worse, importing concrete `*BinPlacement.lean` into proof files—bundle all placement equalities for a subsystem into a single `Prop` structure with **`by rfl` / `by decide` field defaults**:

```lean
/-- Abstract link-placement hypotheses required by the `Widget` subsystem. -/
structure WidgetPlacement (pl : LinkPlacement) : Prop where
  sym_init      : pl.symAddr "widget_init" = pl.atomAddr widgetInitAtom.id := by rfl
  sym_step      : pl.symAddr "widget_step" = pl.atomAddr widgetStepAtom.id := by rfl
  -- Direct BL (.call26) and tail B (.jump26) sites that do not route through a veneer:
  ven_step_0x14 : pl.veneerAt widgetStepAtom.id 0x14 = none := by rfl
  ven_step_0x2c : pl.veneerAt widgetStepAtom.id 0x2c = none := by rfl
  -- Optional GOT / TLS / non-overlapping data bounds:
  table_align   : (pl.atomAddr widgetTableAtom.id).toNat % 8 = 0 := by decide

/-- Persistent code & `.rodata` context required by `Widget`. -/
@[expose] def WidgetLoadedCtx (pl : LinkPlacement) : SepProp :=
  CodeAtomLoaded widgetInitAtom pl ∗
  CodeAtomLoaded widgetStepAtom pl ∗
  RODataAtomLoaded widgetTableAtom pl
```

**Why this pattern scales:**
1. Every subsystem proof file depends only on `hpl : WidgetPlacement pl` and `(hctx : ctx ⊢ WidgetLoadedCtx pl)`.
2. Finding required `veneerAt` offsets takes 2 seconds: run `./tools/dev/lean-sig/lean-sig disasm <AtomsTarget> widget_step` and list every `.call26` / `.jump26` offset.
3. In `Link.lean`, instantiating `WidgetPlacement concreteBinPl` is literally **`{}`** because every field default (`by rfl` / `by decide`) discharges automatically on the concrete placement!

---

## 4. Certifying Large `.rodata` Lookup Tables in Low RSS

For small `.rodata` atoms without relocations (`≤ 512` bytes), `roDataAtomLoaded_noRelocs` (`RODataAtomLoaded atom pl ⊢ ptsTo (pl.atomAddr atom.id) .discarded atom.bytes`) and `ptsTo_focus` work immediately.

However, on **multi-kilobyte `.rodata` lookup tables (`4–64 KiB`, e.g. precomputed math/crypto/compression tables)**, running naive `by decide` or unary `List.getElem` / `List.take` / `List.drop` over `atom.bytes` builds millions of kernel WHNF thunks and spikes memory to **`15+ GiB` RSS** (or hits `maxRecDepth`).

### Low-RSS Pattern (`< 2 GiB` RSS): `Carbon.Process.withNat` + `ByteTree` / `Nat.beq`

[`../Process/FastElf.lean`](../Process/FastElf.lean) (re-exported by `ProofLib`) provides call-by-value WHNF guards and $O(\log N)$ balanced byte trees in `namespace Carbon.Process`:
- `withNat (n : Nat) (k : Nat → α) : α` (`@[simp] theorem withNat_eq : withNat n k = k n := rfl`)
- `withList (xs : List β) (k : List β → α) : α` (`@[simp] theorem withList_eq : withList xs k = k xs := rfl`)
- `ByteTree.ofList (bs : List (BitVec 8)) : ByteTree` & `ByteTree.extractSlice` (`ByteTree.extractSlice_ofList : (ByteTree.ofList bs).extractSlice off len = (bs.drop off).take len`)

When writing a computable boolean validator `checkWidgetTable : List (BitVec 8) → Bool` over a large `atom.bytes` list:
1. Wrap every arithmetic index/accumulator (`off + 32`, `idx + 1`) in **`Carbon.Process.withNat (...) fun nextOff => ...`** and step through byte chunks with strided drop helpers (or `ByteTree.ofList`) using primitive `Nat.beq` / `Nat.blt` (`&&`), **never** `decide (...)` over symbolic-looking `Prop`s inside recursive loops.
2. Prove the closed boolean check `private theorem widgetTable_check_ok : checkWidgetTable widgetTableAtom.bytes = true := by exact_refl_true` (or `set_option maxRecDepth 2000000 in decide +kernel` on the `withNat`-guarded `Bool` checker).
3. Prove a small generic soundness theorem `checkWidgetTable_sound : checkWidgetTable bs = true → ∀ i < N, readSlice bs (32 * i) 32 = encodeEntry (specTable i)` once by induction, unfolding `withNat_eq` with `simp only [withNat_eq]`.

---

## 5. Sharding Multi-Function Mega-Atoms (`CodeAtomRangeLoaded` & `slice_atom_bytes%`)

When `--no-function-sections` or LTO bundles multiple functions into a single multi-KiB `CodeAtom`, verify each `[startOff, endOff)` sub-function independently without duplicating or importing the entire parent byte list into every sub-proof:

1. **Direct range ownership on the parent atom**: Parameterize the sub-function theorem over **`CodeAtomRangeLoaded megaAtom pl 0x120 0x240`** (carved at link time via `CodeAtomLoaded.rangeLoaded`). All `sym_step`, `sym_steps`, `sym_block`, `sym_branch`, `sym_call`, `sym_jump`, `sym_stxr`, and `sym_ret` tactics step inside `[startOff, endOff)` directly while preserving `megaAtom.id` and `pl.veneerAt megaAtom.id off`.
2. **Turnkey sub-atom carving (`CodeAtomLoaded.sliceRange_noReloc` & `CodeAtomLoaded.sliceSubAtom_noReloc`)**:
   - `CodeAtomLoaded.sliceRange_noReloc : CodeAtomLoaded parent pl ⊢ CodeAtomRangeLoaded sub pl startOff endOff` carves a pre-sliced sub-atom (`sub.id = parent.id`) when neither boundary (`startOff`, `endOff`) carries a relocation, discharging all alignment/byte/relocation checks via default `:= by decide +kernel` (without unfolding relaxable-pair or `rangeBytes` machinery).
   - `CodeAtomLoaded.sliceSubAtom_noReloc : CodeAtomLoaded parent pl ⊢ CodeAtomLoaded sub pl'` carves a standalone relocation-free `sub : CodeAtom` (with arbitrary `sub.id`) given `pl'.atomAddr sub.id = pl.atomAddr parent.id + BitVec.ofNat 64 startOff`, likewise closing its validity proof via default `:= by decide +kernel`.
3. **Compile-time byte-slice extraction (`slice_atom_bytes%`)**: When building a lightweight sliced `CodeAtom` (`CodeAtomLoaded.sliceRange_noReloc` / `sliceRangeLoaded` / `CodeAtomRangeLoaded.of_slicedSubAtom`) or extracting a ground `.rodata` sub-table in $O(1)$ stack depth (unfolding `abbrev` and `@[expose]` definitions automatically):
   ```lean
   def widgetSubBytes : List (BitVec 8) := slice_atom_bytes% megaAtom 0x120 0x120
   ```
