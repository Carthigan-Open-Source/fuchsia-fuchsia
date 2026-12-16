// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Procedural macros for Curry `#![no_std]` Fuchsia AArch64 crates, built using
//! only `proc_macro`.
//!
//! Provides boundary attributes (`verified`, `opaque`, `stable`, `component_main`, `main`) and PIC
//! `.rodata` lookup table macros (`rodata_str_table!`,
//! `rodata_bool_kv_table!`, `rodata_kv_table!`, `rodata_table!`). See each
//! macro's documentation for details.

mod entry;
mod opaque;
mod rodata;
mod rodata_parse;
mod stable;
mod tokens;
mod verified;

use proc_macro::TokenStream;

/// Marks a function as a verified Curry unit with an explicit non-inlined boundary:
///
/// - `#[curry::verified]` (default): attaches ONLY `#[inline(never)]` (Rust ABI,
///   no `#[unsafe(no_mangle)]`, no `extern "C"`). Compatible with
///   `#![forbid(unsafe_code)]`, slices (`&[u8]`, `&str`), RAII handles,
///   `Option<T>`, and `Result<T, E>`, with zero linker symbol collisions.
///   Allows lifetime-only generics (`<'a>`) and rejects type/const generics.
/// - `#[curry::verified(template)]`: attaches `#[inline(never)]` and permits
///   type/const generic parameters when an uninlined generic wrapper is
///   intentionally desired.
/// - `#[curry::verified(c)]`: attaches `#[unsafe(no_mangle)] #[inline(never)]`
///   and injects `extern "C"` right before `fn` if the function does not already
///   specify `extern` (explicit opt-in for C-FFI boundaries).
/// - `#[curry::verified(naked)]`: attaches `#[unsafe(no_mangle)] #[unsafe(naked)]`
///   and injects `extern "C"` right before `fn` if not already present.
///
/// Preserves doc comments, other outer attributes, visibility, `unsafe`,
/// generics, signature, and body verbatim; idempotent if `extern "C"` is
/// already present.
#[proc_macro_attribute]
pub fn verified(attr: TokenStream, item: TokenStream) -> TokenStream {
    verified::expand_verified(attr, item)
}

/// Marks a `struct` or `enum` as an opaque SDK aggregate whose internal layout
/// and teardown are sealed behind verified constructors, accessors, and
/// non-inlined `sealed_drop()` (see `docs/sdk_binary_fragility.md` §3B).
///
/// Enforced at Rust compile time:
/// - Applied to a `struct` or `enum` item.
/// - Requires an explicit ABI representation (`#[repr(C)]` or
///   `#[repr(transparent)]` on structs; `#[repr(C)]`, `#[repr(transparent)]`,
///   or an explicit integer `#[repr(u8/u16/...)]` on enums), placed *after*
///   `#[curry::opaque]`.
/// - Rejects unrestricted `pub` fields on annotated structs (private fields and
///   `pub(crate)` / `pub(super)` / `pub(in ...)` crate-internal fields are
///   allowed).
/// - On non-generic structs (no type/const generic parameters and not marked
///   `#[curry::opaque(generic)]`):
///   - Any field annotated `#[owned]` has `#[owned]` stripped and its type
///     wrapped in `::core::mem::ManuallyDrop<T>`.
///   - Every unmarked field receives a compile-time
///     `const _: () = assert!(!::core::mem::needs_drop::<F>());` check (with
///     struct lifetime parameters replaced by `'static`), preventing accidental
///     inlined field drop glue in downstream callers.
///   - If the struct declares at least one `#[owned]` field or specifies
///     `drop = <path>`:
///     - Generates `impl<...> Drop for Struct<...> { #[inline(always)] fn drop(&mut self) { self.sealed_drop(); } }`.
///     - Auto-generates `#[inline(never)] pub fn sealed_drop(&mut self)`
///       (zero `unsafe`, idempotent) that runs the optional pre-drop hook
///       (`<path>(self);`) and drops each `#[owned]` field in declaration order
///       via `let _ = ::core::mem::take(&mut *self.<field>);`.
/// - Enforces alignment at compile time (default `expected_align = 8`, matching
///   Lean `*Abi` 8-byte alignment, or explicit `#[curry::opaque(align = N)]` for
///   canonical power-of-two `N` in `{1, 2, 4, 8, 16}`):
///   - Emits `const _: () = { ::core::assert!(::core::mem::align_of::<...>() == expected_align, ...); };`
///     on every concrete item, lifetime-only generic item, primitive const-generic-only
///     item (empty `where`), and unbounded layout-independent generic struct
///     (`PhantomData`/`NonNull`/raw-ptr/ref-only type params with empty `where`, plus
///     compile-time type-identity verification against `::core::marker::PhantomData`
///     and `::core::ptr::NonNull` to prevent type-alias shadowing).
///   - Default (implicit) check is skipped only when alignment depends on a generic
///     type parameter `T`, when trait/`where` bounds are present on type/const generics,
///     or when non-primitive const parameters are used; specifying an explicit
///     `align = N` on such a skipped generic item is a **hard compile error** rather
///     than being silently ignored.
/// - Emits a zero-overhead `#[doc(hidden)]` inherent marker (`__CURRY_ABI_CLASS = "opaque"`,
///   `__CURRY_ABI_OPAQUE = true`) so tooling can distinguish `#[curry::opaque]`
///   from `#[curry::stable]` and forbid applying both to the same type.
#[proc_macro_attribute]
pub fn opaque(attr: TokenStream, item: TokenStream) -> TokenStream {
    opaque::expand_opaque(attr, item)
}

/// Marks a Tier-1 ABI-stable leaf `struct`, `enum`, or `union` (e.g. `Handle`,
/// `PendingCall`, `ReplyLen`, `UnionTag`, `Dirent`, `ZxProfileInfoUnion`) whose
/// layout is intentionally part of the stable SDK ABI.
///
/// Sibling to [`opaque`]: every `pub struct`, `pub enum`, and `pub union` in
/// shared Curry libraries carries either `#[curry::opaque]` (sealed evolving
/// aggregate) or `#[curry::stable]` (ABI-stable leaf), eliminating hardcoded
/// leaf allowlists in tooling.
///
/// Enforced at Rust compile time:
/// - Applied to a `struct`, `enum`, or `union` item.
/// - Requires an explicit ABI representation (`#[repr(C)]` or
///   `#[repr(transparent)]` on structs/unions; `#[repr(C)]`,
///   `#[repr(transparent)]`, or an explicit integer `#[repr(u8/u16/...)]` on
///   enums), placed *after* `#[curry::stable]`.
/// - For non-`handle_leaf` items (`struct`, `enum`, `union`):
///   - Implements `::curry_abi::StableLayout` and `::curry_abi::StableAbi`
///     (zero `unsafe`, `#![forbid(unsafe_code)]`-safe, strictly drop-free,
///     bounded by `<FieldTy>: ::curry_abi::StableAbi` on generic fields).
///   - Emits a `MustNotImplDrop` coherence check rejecting any explicit
///     `impl Drop` on BOTH generic and non-generic items.
///   - Recursively enforces `::curry_abi::StableAbi` on **every field** (and
///     every enum variant payload field), mechanically rejecting `Result<T, E>`,
///     `Option<T>`, tuples, Rust-ABI `fn(...)` pointers, `#[curry::opaque]`
///     types, droppable `HandleLeaf` values/arrays, and unannotated types at
///     compile time (including definition-site checks on generic items).
///   - Enforces `!::core::mem::needs_drop` on every concrete field and on
///     non-generic `Self`.
/// - For `#[curry::stable(handle_leaf)]`:
///   - Supported ONLY on `struct` items carrying `#[repr(transparent)]` placed
///     after `#[curry::stable(handle_leaf)]`.
///   - Requires **exactly 1 non-`PhantomData` field** (verifying every other
///     field is genuinely `::core::marker::PhantomData<_>`).
///   - Implements `::curry_abi::StableLayout`, `::curry_abi::HandleLeaf`, and
///     `::curry_abi::HandleLeafInner` (propagating `<Inner as HandleLeafInner>::__CurryNiche`;
///     deliberately NOT `StableAbi`, so handle leaves cannot leak drop glue into
///     plain `#[curry::stable]` value structs or arrays `[Channel; N]`).
///   - Enforces `::curry_abi::HandleLeafInner` on the single inner field
///     (strictly `NonZero<u32>`, `Option<H: HandleLeafInner<__CurryNiche = __NicheYes>>`,
///     or nested `handle_leaf` structs - rejecting `u64`, `f32`, `Option<char>`,
///     `Option<enum>`, `Option<NullableHandle>`, `Result<T, E>`, and unconstrained
///     generics `Leaf<T>(T)`).
///   - Emits `const _: () = { assert!(size_of::<Self>() == 4 && align_of::<Self>() == 4); };`
///     (plus concrete inner-field 4B/4B check on `PhantomData`-generic handle
///     leaves such as `ClientEnd<P>` and `ServerEnd<P>`).
/// - Emits a zero-overhead `#[doc(hidden)]` inherent marker
///   (`__CURRY_ABI_CLASS`, `__CURRY_ABI_STABLE`, `__CURRY_ABI_HANDLE_LEAF`)
///   with zero runtime, `.text`, `.rodata`, or layout overhead, and guarantees
///   compile-time mutual exclusion with `#[curry::opaque]`.
#[proc_macro_attribute]
pub fn stable(attr: TokenStream, item: TokenStream) -> TokenStream {
    stable::expand_stable(attr, item)
}

/// Generates a Fuchsia AArch64 `_start` entry point and `#[panic_handler]` for
/// direct-vDSO binaries.
///
/// Supported forms:
/// - `#[curry::main]` on `fn main()`
/// - `#[curry::main(component)]` on `fn main()`
/// - `#[curry::main(bootstrap)]` on `fn main(bootstrap: ZxHandle)`
/// - `#[curry::main(bare)]` on `fn main(bootstrap: ZxHandle, vdso_base: usize)`
/// - `#[curry::main(raw)]` on `fn main(bootstrap: ZxHandle, vdso_base: usize)` (no vDSO init)
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    entry::expand_main_attr(attr, item)
}

/// Component entry point macro re-exported as `#[vx_component::main]`.
///
/// Supported forms:
/// - `#[vx_component::main]` (and explicit alias `#[vx_component::main(safe_entry)]`) -
///   emits zero `unsafe` tokens (compatible with crate-level `#![forbid(unsafe_code)]`)
///   and generates:
///   - under `#[cfg(curry_fls_entry)]` (`vx_component_library` and
///     `rust_fuchsia_binary(..., component_entry = True, standalone_fls = True)`):
///     accepts `fn main()`, `fn main(dir: OutgoingDir)`, `fn main(svc: IncomingSvc)`,
///     or `fn main(ctx: ComponentContext)`, emitting
///     `#[doc(hidden)] pub fn __vx_component_main() -> !` backed by `vx_runtime` /
///     `vx_component::client` and `vx_std::process::exit`.
///   - under `#[cfg(not(curry_fls_entry))]`:
///     accepts `fn main()` only, emitting
///     `#[doc(hidden)] pub fn __vx_component_main(bootstrap: ZxHandle) -> !` for
///     legacy bootstrap-channel `rust_fuchsia_binary(..., component_entry = True)`.
/// - `#[vx_component::main(startup)]` on `fn main()`, `fn main(dir: OutgoingDir)`,
///   `fn main(svc: IncomingSvc)`, or `fn main(ctx: ComponentContext)` - unconditionally
///   emits the zero-argument runtime-backed `pub fn __vx_component_main() -> !`.
/// - `#[vx_component::main(inline_entry)]` on `fn main()` -
///   generates `_start` and `#[panic_handler]` inline for legacy targets without
///   `component_entry = True`.
/// - `#[vx_component::main(bootstrap)]` on `fn main(bootstrap: ZxHandle)`
///
/// Functions returning `Result<(), E>` exit with `0` on `Ok(())` and `1` on
/// `Err(_)` after dropping all local RAII values in `main`.
#[proc_macro_attribute]
pub fn component_main(attr: TokenStream, item: TokenStream) -> TokenStream {
    entry::expand_component_main_attr(attr, item)
}

/// Generates a PIC, zero-`unsafe`, zero-dynamic-relocation `.rodata` string
/// lookup table and `<FN_NAME>_COUNT` constant.
///
/// Usage:
/// ```ignore
/// curry::rodata_str_table!(allowed_keys, ["key0", "key1"]);
/// // Optional visibility: `pub fn`, `pub(crate) fn`, or `fn` (private)
/// ```
///
/// Expands to `<vis> const <FN_NAME>_COUNT: usize = N;` and
/// `#[inline(never)] <vis> fn <fn_name>(idx: usize) -> Option<&'static str>`
/// backed by a single concatenated UTF-8 `.rodata` blob and `u16`/`u32` offset
/// table (zero `.data.rel.ro` pointer arrays, zero indirect `br` jump tables,
/// zero `unsafe`, and O(1) lookup).
#[proc_macro]
pub fn rodata_str_table(input: TokenStream) -> TokenStream {
    rodata::expand_rodata_str_table(input)
}

/// Generates a PIC, zero-`unsafe`, zero-dynamic-relocation `.rodata`
/// `(str, bool)` key-value lookup table and `<FN_NAME>_COUNT` constant.
///
/// Usage:
/// ```ignore
/// curry::rodata_bool_kv_table!(allowed_bools, [
///     ("console.shell", false),
///     ("netsvc.advertise", true),
/// ]);
/// ```
///
/// Expands to `<vis> const <FN_NAME>_COUNT: usize = N;` and
/// `#[inline(never)] <vis> fn <fn_name>(idx: usize) -> Option<(&'static str, bool)>`
/// backed by a concatenated UTF-8 `.rodata` blob, `u16`/`u32` offset table,
/// and `[u8; N]` boolean table (zero `.data.rel.ro`, zero `br` jump tables,
/// zero `unsafe`, and O(1) lookup).
#[proc_macro]
pub fn rodata_bool_kv_table(input: TokenStream) -> TokenStream {
    rodata::expand_rodata_bool_kv_table(input)
}

/// Generates a PIC, zero-`unsafe`, zero-dynamic-relocation `.rodata`
/// `(&'static str, ValTy)` key-value lookup table for any `Copy + Sync` enum,
/// primitive, or const-constructible value type.
///
/// Usage:
/// ```ignore
/// curry::rodata_kv_table!(fn allowed_bool_keys: DefaultBool, [
///     ("astro.sysconfig.abr-wear-leveling", DefaultBool::False),
///     ("netsvc.advertise", DefaultBool::True),
/// ]);
/// // Also accepts `: (&'static str, DefaultBool)` and optional `pub`/`pub(crate)` visibility.
/// ```
///
/// Expands to `<vis> const <FN_NAME>_COUNT: usize = N;` and
/// `#[inline(never)] <vis> fn <fn_name>(idx: usize) -> Option<(&'static str, ValTy)>`
/// backed by a concatenated UTF-8 `.rodata` blob, `u16`/`u32` offset table,
/// and `static VALUES: [ValTy; N]` array (zero `.data.rel.ro`, zero `br` jump
/// tables, zero `unsafe`, and O(1) lookup).
#[proc_macro]
pub fn rodata_kv_table(input: TokenStream) -> TokenStream {
    rodata::expand_rodata_kv_table(input)
}

/// Polymorphic PIC, zero-`unsafe`, zero-dynamic-relocation `.rodata` lookup
/// table macro supporting:
/// - Inferred forms:
///   - `["s0", "s1", ...]` → `Option<&'static str>`
///   - `[("k0", false), ...]` → `Option<(&'static str, bool)>`
///   - `[("k0", "v0"), ...]` → `Option<(&'static str, &'static str)>`
///   - `[("k0", false, "v0"), ...]` → `Option<(&'static str, bool, &'static str)>`
/// - Explicit typed forms (also supporting empty `[]` tables and arbitrary
///   `Copy + Sync` enum/primitive value types with constant expressions):
///   - `fn name: &'static str, ["s0", ...]` → `Option<&'static str>`
///   - `fn name: (&'static str, ValTy), [("k0", ValTy::A), ...]` → `Option<(&'static str, ValTy)>`
///   - `fn name: (&'static str, &'static str), [("k0", "v0"), ...]` → `Option<(&'static str, &'static str)>`
///   - `fn name: (&'static str, ValTy, &'static str), [("k0", ValTy::A, "v0"), ...]` → `Option<(&'static str, ValTy, &'static str)>`
#[proc_macro]
pub fn rodata_table(input: TokenStream) -> TokenStream {
    rodata::expand_rodata_table(input)
}
