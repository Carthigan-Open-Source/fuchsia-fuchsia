/-
Copyright 2026 The Fuchsia Authors. All rights reserved.
Use of this source code is governed by a BSD-style license that can be
found in the LICENSE file.
-/
import sdk.vx.tcb.fidl.Wire
import sdk.vx.tcb.fidl.Schema

/-!
# Architecture-Neutral Static FIDL Validator Contracts (`role = "spec"`)

Static, tactic-free, ISA-independent validation verdict predicates and contract
definitions over fuel-free trusted `Sdk.Vx.Tcb.Fidl.Schema.decodeTransactionalMsg`.

Because `decodeTransactionalMsg` composes `refUnfoldFuel env` (and
`decodeTransactionalMsg_ne_outOfFuel` proves `FuelError.outOfFuel` is
unreachable for every environment, method, and payload), these contracts require
no external `fuel` parameter and no `CodingTable` witness, keeping the
specification layer completely independent of `vx_fidl_walk`'s `.rodata`
word-stream implementation.
-/

namespace Sdk.Vx.Specs.Fidl

open Sdk.Vx.Tcb.Fidl.Wire
open Sdk.Vx.Tcb.Fidl.Schema

/-! ## 1. Method-, Protocol-, and Library-Level Wire Validation Verdicts -/

/-- Type of a pure FIDL v2 message validation verdict over raw bytes and handles. -/
abbrev ValidatorVerdict := List Byte → List FidlHandle → Bool

/-- Declarative single-method transactional validation verdict. -/
def specValidateMethod (env : FidlTypeEnv) (method : FidlMethod)
    (dir : MsgDirection) (bytes : List Byte) (hs : List FidlHandle) : Bool :=
  (decodeTransactionalMsg env method dir bytes hs).isOk

/-- Declarative per-protocol transactional validation verdict for known methods of `proto`
    in direction `dir` (`request` on servers; `response` for two-way replies and events on
    clients, rejecting any ordinal belonging to a different protocol in the same library). -/
def specValidateProtocolDir (env : FidlTypeEnv) (proto : FidlProtocol)
    (dir : MsgDirection) (bytes : List Byte) (hs : List FidlHandle) : Bool :=
  match msgOrdinal? bytes with
  | none => false
  | some ord =>
    match proto.findMethod ord with
    | none => false
    | some m => (decodeTransactionalMsg env m dir bytes hs).isOk

/-- Declarative crate-level ordinal pre-filter verdict over a list of library methods in
    direction `dir` (modeling a library crate's shared `validate_request` / `validate_response`
    table walker; per-protocol server and client entry points must further restrict ordinals to
    `proto.methods` via `specValidateProtocolDir`, `decodeRequestVerdict`, or
    `decodeResponseVerdict`). -/
def specValidateLibraryDir (env : FidlTypeEnv) (methods : List FidlMethod)
    (dir : MsgDirection) (bytes : List Byte) (hs : List FidlHandle) : Bool :=
  match msgOrdinal? bytes with
  | none => false
  | some ord =>
    match methods.find? (fun m => m.ordinal == ord) with
    | none => false
    | some m => (decodeTransactionalMsg env m dir bytes hs).isOk

/-- Alias for `specValidateLibraryDir`. -/
abbrev validateLibraryDir := specValidateLibraryDir

/-- Trusted semantic verdict of a per-protocol server request decoder `decode_<proto>_request`:
    returns `some m` iff `msgPtr` is 8-byte aligned, `16 ≤ msgLen`, the header ordinal matches
    a request-bearing method `m ∈ protoMethods`, and `decodeTransactionalMsg` accepts `(bytes, hs)`
    against that exact method `m` (avoiding cross-protocol ordinal collisions under `@selector`);
    otherwise `none`. -/
def decodeRequestVerdict (env : FidlTypeEnv) (protoMethods : List FidlMethod)
    (msgPtr msgLen : BitVec 64) (bytes : List Byte) (hs : List FidlHandle) :
    Option FidlMethod :=
  if (msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat) then
    match msgOrdinal? bytes with
    | none => none
    | some ord =>
      match protoMethods.find? (fun m => m.ordinal == ord) with
      | none => none
      | some m =>
        if (decodeTransactionalMsg env m .request bytes hs).isOk then some m else none
  else
    none

/-- Trusted semantic verdict of a per-protocol client response/event decoder:
    returns `some m` iff `msgPtr` is 8-byte aligned, `16 ≤ msgLen`, the header ordinal matches
    a response- or event-bearing method `m ∈ protoMethods`, and `decodeTransactionalMsg` accepts
    `(bytes, hs)` against that exact method `m` (rejecting events or replies from any other
    protocol, even if two protocols share an ordinal via `@selector`). -/
def decodeResponseVerdict (env : FidlTypeEnv) (protoMethods : List FidlMethod)
    (msgPtr msgLen : BitVec 64) (bytes : List Byte) (hs : List FidlHandle) :
    Option FidlMethod :=
  if (msgPtr &&& 7#64) == 0#64 && decide (16 ≤ msgLen.toNat) then
    match msgOrdinal? bytes with
    | none => none
    | some ord =>
      match protoMethods.find? (fun m => m.ordinal == ord) with
      | none => none
      | some m =>
        if (decodeTransactionalMsg env m .response bytes hs).isOk then some m else none
  else
    none

/-! ## 2. Architecture-Neutral Validator Contracts -/

/-- Well-formedness precondition on raw message buffer and handle-info array bounds
    shared by all ISA-specific FIDL validator ABI contracts. -/
def ValidatorInputsValid (bufAddr nbytes nhandles : BitVec 64)
    (bytes : List Byte) (hs : List FidlHandle) : Prop :=
  bytes.length = nbytes.toNat ∧
  hs.length = nhandles.toNat ∧
  nhandles.toNat * 16 < 2 ^ 64 ∧
  bufAddr.toNat % 8 = 0

/-- Pure functional correctness contract for any validator implementation
    `impl : List Byte → List FidlHandle → Bool` against a `ValidatorVerdict`. -/
def PureValidatorContract (impl : ValidatorVerdict) (verdict : ValidatorVerdict) : Prop :=
  ∀ (bytes : List Byte) (hs : List FidlHandle), impl bytes hs = verdict bytes hs

/-- Pure functional correctness contract for a single-method FIDL validator. -/
def PureMethodValidatorContract (env : FidlTypeEnv) (impl : ValidatorVerdict)
    (method : FidlMethod) (dir : MsgDirection) : Prop :=
  PureValidatorContract impl (specValidateMethod env method dir)

/-- Pure functional correctness contract for a per-protocol directional validator. -/
def PureProtocolDirValidatorContract (env : FidlTypeEnv) (impl : ValidatorVerdict)
    (proto : FidlProtocol) (dir : MsgDirection) : Prop :=
  PureValidatorContract impl (specValidateProtocolDir env proto dir)

/-- Pure functional correctness contract for a crate-wide directional pre-validator. -/
def PureLibraryDirValidatorContract (env : FidlTypeEnv) (impl : ValidatorVerdict)
    (methods : List FidlMethod) (dir : MsgDirection) : Prop :=
  PureValidatorContract impl (specValidateLibraryDir env methods dir)

/-- Bundled static metadata for a generated FIDL library's request and response validators. -/
structure WireLibrarySpec where
  env             : FidlTypeEnv
  requestMethods  : List FidlMethod
  responseMethods : List FidlMethod

/-- Combined architecture-neutral functional contract for a FIDL library's request and
    response validators against fuel-free trusted `Schema.decodeTransactionalMsg`. -/
structure PureLibraryValidatorContract (lib : WireLibrarySpec)
    (validateRequest validateResponse : ValidatorVerdict) : Prop where
  request  : PureLibraryDirValidatorContract lib.env validateRequest lib.requestMethods .request
  response : PureLibraryDirValidatorContract lib.env validateResponse lib.responseMethods .response

end Sdk.Vx.Specs.Fidl
