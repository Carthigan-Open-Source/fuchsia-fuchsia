/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import ProofLib.Object.Types

/-!
# Declarative Static ELF64 Carving Descriptors (`ProofLib.Object.StaticTypes`)

- **Layer / Role**: Untrusted proof infrastructure (`ProofLib.Object`, pure descriptors, 0 theorems).
- **Purpose & Key Exports**: Defines `StaticAtomKind`, `StaticAtomEntry`, and `StaticElfConfig`,
  emitted by `rust-obj2lean place-elf` inside generated `<Prefix>Placement.lean` modules and
  consumed by `elab_static_carve` (`ProofLib.Process.StaticCarve`) to synthesize whole-binary
  static memory carving, world initialization, and persistent context projections automatically.
-/

@[expose] public section

namespace Carbon.ObjLink

/-- Classification and generated-constant names for one static ELF64 memory interval. -/
inductive StaticAtomKind where
  /-- Mapped read-only byte slice (`PF_R`, not `PF_W`), e.g. in-image ELF64 `AT_PHDR` table
      (`phdrMapsFileSlice hdr ePhnum fileOff vaddr size 4 2 = true`). -/
  | rawRoSlice (fileOff : Nat) (sliceConst phdrThm : Lean.Name)
  /-- Mapped writable byte slice (`PF_R | PF_W`, not `PF_X`) frozen once via `|==>` to `.discarded`
      (`phdrMapsFileSlice hdr ePhnum fileOff vaddr size 6 1 = true`), e.g. `PT_GNU_RELRO`
      `.tdata`/`.init_array`/`.fini_array` slices. -/
  | rawRelroSlice (fileOff : Nat) (sliceConst phdrThm : Lean.Name)
  /-- Executable `.text` `CodeAtom` verified by `checkPhdrSliceCodeAtom`. -/
  | codeSlice (fileOff : Nat) (atomConst sliceConst sliceThm : Lean.Name)
  /-- Executable `.text` `CodeAtom` with veneers or non-zero GOT relaxation verified by
      `phdrMapsFileSlice ... 5 2` + `codeAtomRealizesSlice`. -/
  | codePhdrAndRealizes (fileOff : Nat) (atomConst sliceConst phdrThm realizesThm : Lean.Name)
  /-- Read-only `.rodata` `ObjDataAtom` verified by `checkPhdrSliceRODataAtom`. -/
  | roDataSlice (fileOff : Nat) (atomConst sliceConst sliceThm : Lean.Name)
  /-- `PT_GNU_RELRO` `.data.rel.ro` (or read-only `.rodata` placed in a `PF_W` segment) `ObjDataAtom`
      frozen once via `|==>` into persistent `RODataAtomLoaded`. -/
  | relroDataAtom (fileOff : Nat) (atomConst sliceConst phdrThm realizesThm : Lean.Name)
  /-- Relocated 8-byte `.got` slot in `PF_R` (`isRw = false`) or `PT_GNU_RELRO` `PF_R | PF_W`
      (`isRw = true`), yielding persistent `GotSlotFrozen pl target`. -/
  | gotSlot (fileOff : Nat) (isRw : Bool) (target : TargetRef)
      (sliceConst phdrThm bytesThm : Lean.Name)
  /-- Mutable `.data` `ObjDataAtom` yielding linear `RWDataAtomInit atom pl`. -/
  | rwDataAtom (fileOff : Nat) (atomConst sliceConst phdrThm realizesThm : Lean.Name)
  /-- Zero-initialized `.bss` `ObjDataAtom` (`p_filesz .. p_memsz`) verified by `checkPhdrBssDataAtom`,
      yielding linear `BssDataAtomInit atom pl`. -/
  | bssDataAtom (atomConst bssThm : Lean.Name)
  /-- Zero-initialized `.bss` `ObjDataAtom` placed inside the file-backed part of a `PF_W` segment
      (`phdrMapsFileSlice ... 6 1` + `dataAtomRealizesSlice`), yielding linear `BssDataAtomInit atom pl`. -/
  | bssInFileSlice (fileOff : Nat) (atomConst sliceConst phdrThm realizesThm : Lean.Name)
  deriving Repr, Inhabited, BEq

/-- Declarative static memory interval entry ordered by ascending `vaddr`. -/
structure StaticAtomEntry where
  vaddr : BitVec 64
  size : Nat
  kind : StaticAtomKind
  deriving Repr, Inhabited, BEq

/-- Complete generated static ELF64 metadata and sorted `StaticAtomEntry` table for `elab_static_carve`. -/
structure StaticElfConfig where
  placementConst : Lean.Name
  hdrBytesConst : Lean.Name
  phdrBytesConst? : Option Lean.Name := none
  phdrVaddr : BitVec 64
  entryVaddr : BitVec 64
  ePhnum : Nat
  elfFileSize : Nat
  elfRelPath : Option String := none
  entries : Array StaticAtomEntry
  deriving Repr, Inhabited

end Carbon.ObjLink

end
