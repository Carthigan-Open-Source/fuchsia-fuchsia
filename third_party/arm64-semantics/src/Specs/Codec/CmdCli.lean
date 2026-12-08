/-
Copyright 2026 Google LLC

All code is licensed under the Apache License, Version 2.0 (the "Apache 2.0"); you may not use this file except in compliance with the Apache 2.0 license. You may obtain a copy of the License at https://www.apache.org/licenses/LICENSE-2.0

Unless required by applicable law or agreed to in writing, software distributed under the License is distributed on an "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied. See the License for the specific language governing permissions and
limitations under the License.
-/

module

public import Specs.Codec.Codec

/-!
# Byte-Framed Command-Script CLI (`Specs.Codec.CmdCli`)

- **Role:** `Role::Spec` (trusted, 0 theorems, 0 `Arm64.*` imports).
- **Purpose:** shared wire format for standards whose contract is an API rather than a codec
  (stateful containers and multi-argument operations). `stdin` is a *script* of commands; the
  standard's pure model runs the script and the CLI prints the framed responses. An `ApiSpec` lifts
  to a `CodecSpec` via `ApiSpec.toCodec`, verified with `CodecSpec.DecodeStmt` ([`Cli.lean`](Cli.lean)).

## Wire format

All lengths are unsigned 32-bit little-endian.

| Item | Bytes |
|---|---|
| script | `command*` (the whole of `stdin`, no trailing bytes) |
| command | `op : u8`, `nargs : u8`, then `nargs` × `arg` |
| arg | `len : u32le`, then `len` bytes |
| output | one `len : u32le` + `len` bytes frame per command, in order |

A script is rejected as a whole (exit `1`) when it does not parse (truncated header or argument,
trailing bytes) or when the model rejects any command (unknown `op`, wrong arity, malformed
argument, or a precondition the standard leaves undefined).
-/

set_option autoImplicit false

@[expose] public section

namespace Specs.Codec.CmdCli

/-- One command: operation code and argument byte strings. -/
structure Cmd where
  op : BitVec 8
  args : List Bytes
  deriving DecidableEq

/-- `n` as 4 little-endian bytes (`n mod 2 ^ 32`). -/
def u32le (n : Nat) : Bytes :=
  [BitVec.ofNat 8 n, BitVec.ofNat 8 (n / 2 ^ 8), BitVec.ofNat 8 (n / 2 ^ 16),
    BitVec.ofNat 8 (n / 2 ^ 24)]

/-- `bs` framed as `len : u32le` followed by `bs`. -/
def frame (bs : Bytes) : Bytes :=
  u32le bs.length ++ bs

/-- Read one frame `len : u32le, len bytes` from the front of `bs`, returning it and the rest. -/
def readFrame : Bytes → Option (Bytes × Bytes)
  | b0 :: b1 :: b2 :: b3 :: rest =>
    let n := b0.toNat + 2 ^ 8 * b1.toNat + 2 ^ 16 * b2.toNat + 2 ^ 24 * b3.toNat
    if n ≤ rest.length then some (rest.take n, rest.drop n) else none
  | _ => none

/-- Read `k` frames from the front of `bs`. -/
def readArgs : Nat → Bytes → Option (List Bytes × Bytes)
  | 0, bs => some ([], bs)
  | k + 1, bs => do
    let (a, bs) ← readFrame bs
    let (as, bs) ← readArgs k bs
    pure (a :: as, bs)

/-- Parse commands from `bs` until it is empty. Every command consumes at least its 2 header
    bytes, so `fuel = bs.length` (as used by `parse`) is always enough; running out of fuel
    rejects. -/
def parseCmds : Nat → Bytes → Option (List Cmd)
  | _, [] => some []
  | 0, _ :: _ => none
  | fuel + 1, op :: nargs :: rest => do
    let (args, rest) ← readArgs nargs.toNat rest
    let cmds ← parseCmds fuel rest
    pure (⟨op, args⟩ :: cmds)
  | _ + 1, [_] => none

/-- Parse a whole script. -/
def parse (bs : Bytes) : Option (List Cmd) :=
  parseCmds bs.length bs

/-- Encode a script (the inverse of `parse`, for writing test vectors). -/
def encode (cmds : List Cmd) : Bytes :=
  (cmds.map fun c => [c.op, BitVec.ofNat 8 c.args.length] ++ (c.args.map frame).flatten).flatten

/-! ## Encoder-First Command-Script APIs (`ApiSpec`) -/

/-- Well-formedness of a wire command: argument count fits in `u8` and each argument fits in `u32le`. -/
def Cmd.Wf (c : Cmd) : Prop :=
  c.args.length < 256 ∧ ∀ a ∈ c.args, a.length < 2 ^ 32

/-- Wire encoding of one command (`encode cmds = (cmds.map Cmd.toBytes).flatten`). -/
def Cmd.toBytes (c : Cmd) : Bytes :=
  [c.op, BitVec.ofNat 8 c.args.length] ++ (c.args.map frame).flatten

/-- Declarative multi-step execution trace from state `s` over `ops`, emitting responses `resps`. -/
inductive Trace {σ Op : Type} (Step : σ → Op → σ → Bytes → Prop) :
    σ → List Op → List Bytes → Prop where
  | nil (s : σ) : Trace Step s [] []
  | cons {s s' : σ} {op : Op} {ops : List Op} {r : Bytes} {rs : List Bytes} :
      Step s op s' r → Trace Step s' ops rs → Trace Step s (op :: ops) (r :: rs)

/-- State-machine specification of a command-script API over state `σ` and typed commands `Op`
    (use `σ = Unit` for stateless APIs, and parameterize by `cfg : Config` when implementations
    have implementation-defined dialect flags). -/
structure ApiSpec (σ Op : Type) where
  init : σ
  toCmd : Op → Cmd
  OpWf : Op → Prop := fun _ => True
  Step : σ → Op → σ → Bytes → Prop
  deterministic : Bool := true
  budget : Budget := {}
  opLimit : Op → Prop := fun _ => True
  examples : List (List Op × List Bytes)

/-- Build a `(wire, (ops, resps))` example pair from typed operations `ops` and unframed `resps`. -/
def scriptExample {Op : Type} (toCmd : Op → Cmd) (ops : List Op) (resps : List Bytes) :
    Bytes × (List Op × List Bytes) :=
  (encode (ops.map toCmd), (ops, resps))

/-- Lift an `ApiSpec σ Op` to an encoder-first `CodecSpec` whose wire inputs are
    `encode (ops.map toCmd)` and whose canonical outputs are concatenated `u32le`-framed responses. -/
def ApiSpec.toCodec {σ Op : Type} (a : ApiSpec σ Op) : CodecSpec (List Op × List Bytes) where
  Encodes := fun (ops, resps) wire =>
    (∀ op ∈ ops, a.OpWf op ∧ (a.toCmd op).Wf) ∧
    encode (ops.map a.toCmd) = wire ∧
    Trace a.Step a.init ops resps
  dump := fun (_, resps) => (resps.map frame).flatten
  deterministic := a.deterministic
  budget := a.budget
  decodeLimit := fun (ops, _) _ => ∀ op ∈ ops, a.opLimit op
  examples := a.examples.map fun (ops, resps) => scriptExample a.toCmd ops resps

end Specs.Codec.CmdCli
