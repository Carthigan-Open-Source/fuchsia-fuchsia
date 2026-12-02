// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Procedural macros for Curry `#![no_std]` Fuchsia AArch64 crates, built using
//! only `proc_macro`.
//!
//! Provides boundary attributes (`verified`, `component_main`, `main`) and PIC
//! `.rodata` lookup table macros (`rodata_str_table!`,
//! `rodata_bool_kv_table!`, `rodata_kv_table!`, `rodata_table!`). See each
//! macro's documentation for details.

use proc_macro::{Delimiter, Group, Punct, Spacing, TokenStream, TokenTree};

fn compile_error(msg: &str) -> TokenStream {
    format!("compile_error!({msg:?});").parse().expect("valid compile_error! tokens")
}

/// Parse a single optional identifier argument in an attribute invocation.
fn parse_optional_mode(attr: TokenStream) -> Result<Option<String>, TokenStream> {
    let tokens: Vec<TokenTree> = attr.into_iter().collect();
    match tokens.as_slice() {
        [] => Ok(None),
        [TokenTree::Ident(id)] => Ok(Some(id.to_string())),
        _ => Err(compile_error("expected empty attribute or a single identifier mode")),
    }
}

/// Inspect the token stream immediately after `fn <ident>` to determine whether
/// the function declares any type or const generic parameters (`<T>`, `<const N: usize>`, etc.).
/// Lifetime-only generic lists (`<'a>`, `<'a: 'b>`, `<'a, 'b>`) return `Ok(false)` because
/// lifetimes are erased before codegen and do not monomorphize.
fn has_type_or_const_generics(tokens: &[TokenTree], fn_pos: usize) -> Result<bool, TokenStream> {
    match tokens.get(fn_pos + 1) {
        Some(TokenTree::Ident(_)) => {}
        _ => return Err(compile_error("#[curry::verified] expected function name after `fn`")),
    }
    let Some(TokenTree::Punct(p)) = tokens.get(fn_pos + 2) else {
        return Ok(false);
    };
    if p.as_char() != '<' {
        return Ok(false);
    }

    let mut j = fn_pos + 2;
    let mut depth = 0usize;
    let mut prev_punct: Option<char> = None;
    let mut gt_pos = None;
    while j < tokens.len() {
        match &tokens[j] {
            TokenTree::Punct(p2) => {
                let ch = p2.as_char();
                if ch == '<' {
                    depth += 1;
                } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        gt_pos = Some(j);
                        break;
                    }
                }
                prev_punct = Some(ch);
            }
            _ => {
                prev_punct = None;
            }
        }
        j += 1;
    }

    let Some(end_gt) = gt_pos else {
        return Err(compile_error(
            "#[curry::verified] unterminated `<...>` generic parameter list",
        ));
    };

    let generic_tokens = &tokens[fn_pos + 3..end_gt];
    let mut k = 0usize;
    while k < generic_tokens.len() {
        match &generic_tokens[k] {
            // Optional outer attribute on a lifetime parameter: `#[...]`
            TokenTree::Punct(hash) if hash.as_char() == '#' => {
                if let Some(TokenTree::Group(g)) = generic_tokens.get(k + 1) {
                    if g.delimiter() == Delimiter::Bracket {
                        k += 2;
                        continue;
                    }
                }
                return Ok(true);
            }
            // Lifetime `'ident` (e.g. `'a`, `'b`, `'static`)
            TokenTree::Punct(apos) if apos.as_char() == '\'' => {
                if matches!(generic_tokens.get(k + 1), Some(TokenTree::Ident(_))) {
                    k += 2;
                    continue;
                }
                return Ok(true);
            }
            // Separators & lifetime bounds (`'a: 'b + 'c,`)
            TokenTree::Punct(sep) if matches!(sep.as_char(), ',' | ':' | '+') => {
                k += 1;
            }
            // Any other token (non-lifetime ident like `T`, `P`, `const N: usize`, etc.)
            _ => return Ok(true),
        }
    }

    Ok(false)
}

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
    let (prefix_src, inject_extern_c, allow_generics) = match parse_optional_mode(attr) {
        Ok(None) => ("#[inline(never)]", false, false),
        Ok(Some(mode)) if mode == "template" => ("#[inline(never)]", false, true),
        Ok(Some(mode)) if mode == "c" => ("#[unsafe(no_mangle)] #[inline(never)]", true, false),
        Ok(Some(mode)) if mode == "naked" => ("#[unsafe(no_mangle)] #[unsafe(naked)]", true, false),
        Ok(Some(_)) | Err(_) => {
            return compile_error(
                "expected #[curry::verified], #[curry::verified(c)], #[curry::verified(naked)], or #[curry::verified(template)]",
            );
        }
    };

    let tokens: Vec<TokenTree> = item.into_iter().collect();
    let mut i = 0usize;

    // Skip leading outer attributes `#[...]`.
    while i + 1 < tokens.len() {
        if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[i], &tokens[i + 1]) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                i += 2;
                continue;
            }
        }
        break;
    }

    // Scan visibility and qualifiers up to `fn`, checking for an existing `extern`.
    let mut has_extern = false;
    let mut fn_idx = None;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) => {
                let s = id.to_string();
                if s == "fn" {
                    fn_idx = Some(i);
                    break;
                } else if s == "extern" {
                    has_extern = true;
                }
            }
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
            _ => {}
        }
        i += 1;
    }

    let Some(fn_pos) = fn_idx else {
        return compile_error("#[curry::verified] can only be applied to a `fn` item");
    };

    if !allow_generics {
        match has_type_or_const_generics(&tokens, fn_pos) {
            Ok(true) => {
                return compile_error(
                    "#[curry::verified] rejects type/const generic parameters because generic \
                     functions monomorphize into every caller binary and cannot be proved once \
                     in an SDK crate (lifetime-only generics like `<'a>` are allowed). Factor out \
                     a non-generic #[curry::verified] core taking concrete types, slices, or fn \
                     pointers, or opt into #[curry::verified(template)] if an uninlined generic \
                     wrapper is intentionally desired.",
                );
            }
            Ok(false) => {}
            Err(err) => return err,
        }
    }

    let mut out: TokenStream = prefix_src.parse().expect("valid verified attributes");
    if !inject_extern_c || has_extern {
        out.extend(tokens);
    } else {
        let mut iter = tokens.into_iter();
        out.extend(iter.by_ref().take(fn_pos));
        let extern_c: TokenStream = "extern \"C\"".parse().expect("valid extern C tokens");
        out.extend(extern_c);
        out.extend(iter);
    }
    out
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainMode {
    /// Standalone `#[curry::main]` taking `dir: vx_types::ZxHandle` or `()`.
    StandaloneDir,
    /// `#[vx_component::main]` / `#[curry::component_main]` taking
    /// `dir: vx_component::OutgoingDir` or `()`.
    VxComponent,
    /// `#[vx_component::main(bootstrap)]` passing raw bootstrap handle via `vx_component::__vx`.
    VxComponentBootstrap,
    /// `#[vx_component::main]` / `#[vx_component::main(safe_entry)]` emitting a
    /// zero-`unsafe` `__vx_component_main`:
    /// - Under `#[cfg(curry_fls_entry)]` (enabled by `vx_component_library` and
    ///   `rust_fuchsia_binary(..., component_entry = True, standalone_fls = True)`):
    ///   emits `pub fn __vx_component_main() -> !` backed by `vx_runtime` /
    ///   `vx_component_client` and `vx_std::process::exit`.
    /// - Under `#[cfg(not(curry_fls_entry))]`: emits the legacy bootstrap-channel
    ///   `pub fn __vx_component_main(bootstrap: ::vx_component::__vx::ZxHandle) -> !`.
    VxComponentSafeEntry,
    /// `#[vx_component::main(fls)]` unconditionally emitting the zero-`unsafe`,
    /// zero-argument FLS-backed `pub fn __vx_component_main() -> !` without a
    /// `#[cfg(curry_fls_entry)]` gate.
    VxComponentFls,
    /// `#[curry::main(bootstrap)]` passing raw bootstrap handle directly.
    Bootstrap,
    /// `#[curry::main(bare)]` initializing vDSO trampolines and forwarding args.
    Bare,
    /// `#[curry::main(raw)]` with minimal `loop {}` panic handler and no vDSO init.
    Raw,
}

struct FnSigInfo {
    name: String,
    param_count: usize,
    first_param_type_ident: Option<String>,
    returns_never: bool,
    returns_result: bool,
    is_unsafe: bool,
}

fn is_result_return_type(ret_tokens: &[&TokenTree]) -> bool {
    if ret_tokens.is_empty() {
        return false;
    }
    let mut i = 0usize;
    // Skip optional leading `::`.
    if i + 1 < ret_tokens.len() {
        if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (ret_tokens[i], ret_tokens[i + 1]) {
            if p1.as_char() == ':' && p2.as_char() == ':' {
                i += 2;
            }
        }
    }
    // Parse a `::`-separated leading type path and inspect its final identifier.
    let mut last_ident: String;
    loop {
        match ret_tokens.get(i) {
            Some(TokenTree::Ident(id)) => {
                last_ident = id.to_string();
                i += 1;
            }
            _ => return false,
        }
        if i + 1 < ret_tokens.len() {
            if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (ret_tokens[i], ret_tokens[i + 1])
            {
                if p1.as_char() == ':' && p2.as_char() == ':' {
                    i += 2;
                    continue;
                }
            }
        }
        break;
    }
    if last_ident != "Result" {
        return false;
    }
    if i == ret_tokens.len() {
        return true;
    }
    // Require `<...>` generic arguments spanning the entire remainder of the return type.
    if let TokenTree::Punct(p) = ret_tokens[i] {
        if p.as_char() == '<' {
            let mut depth = 0usize;
            let mut prev_punct: Option<char> = None;
            while i < ret_tokens.len() {
                if let TokenTree::Punct(p2) = ret_tokens[i] {
                    let ch = p2.as_char();
                    if ch == '<' {
                        depth += 1;
                    } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            return i + 1 == ret_tokens.len();
                        }
                    }
                    prev_punct = Some(ch);
                } else {
                    prev_punct = None;
                }
                i += 1;
            }
        }
    }
    false
}

fn count_params(params: TokenStream) -> usize {
    let tokens: Vec<TokenTree> = params.into_iter().collect();
    if tokens.is_empty() {
        return 0;
    }
    let mut count = 0usize;
    let mut angle_depth = 0usize;
    let mut has_token = false;
    let mut prev_punct: Option<char> = None;

    for tt in tokens {
        match &tt {
            TokenTree::Punct(p) => {
                let ch = p.as_char();
                if ch == '<' {
                    angle_depth += 1;
                    has_token = true;
                } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                    angle_depth = angle_depth.saturating_sub(1);
                    has_token = true;
                } else if ch == ',' && angle_depth == 0 {
                    if has_token {
                        count += 1;
                        has_token = false;
                    }
                } else {
                    has_token = true;
                }
                prev_punct = Some(ch);
            }
            _ => {
                has_token = true;
                prev_punct = None;
            }
        }
    }
    if has_token {
        count += 1;
    }
    count
}

/// For a single-parameter list `[mut] <pat> : [::]a::b::Type [,]`, return the
/// trailing path identifier (e.g. `"IncomingSvc"`, `"ComponentContext"`,
/// `"OutgoingDir"`). Returns `None` for non-path or multi-parameter signatures.
fn extract_single_param_type_ident(params: TokenStream) -> Option<String> {
    let tokens: Vec<TokenTree> = params.into_iter().collect();
    let mut i = 0usize;
    while i < tokens.len() {
        if let TokenTree::Punct(p) = &tokens[i] {
            if p.as_char() == ':' {
                i += 1;
                break;
            }
        }
        i += 1;
    }
    if i >= tokens.len() {
        return None;
    }
    // Skip optional leading `::`.
    if i + 1 < tokens.len() {
        if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (&tokens[i], &tokens[i + 1]) {
            if p1.as_char() == ':' && p2.as_char() == ':' {
                i += 2;
            }
        }
    }
    // Parse a `::`-separated path of identifiers and keep the trailing one.
    let mut last_ident: Option<String>;
    loop {
        match tokens.get(i) {
            Some(TokenTree::Ident(id)) => {
                last_ident = Some(id.to_string());
                i += 1;
            }
            _ => return None,
        }
        if i + 1 < tokens.len() {
            if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (&tokens[i], &tokens[i + 1]) {
                if p1.as_char() == ':' && p2.as_char() == ':' {
                    i += 2;
                    continue;
                }
            }
        }
        break;
    }
    if i == tokens.len() {
        return last_ident;
    }
    if i + 1 == tokens.len() {
        if let TokenTree::Punct(p) = &tokens[i] {
            if p.as_char() == ',' {
                return last_ident;
            }
        }
    }
    None
}

fn inspect_fn(item: &TokenStream) -> Result<FnSigInfo, TokenStream> {
    let tokens: Vec<TokenTree> = item.clone().into_iter().collect();
    let mut i = 0usize;

    // Skip leading outer attributes `#[...]`.
    while i + 1 < tokens.len() {
        if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[i], &tokens[i + 1]) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                i += 2;
                continue;
            }
        }
        break;
    }

    // Scan modifiers up to `fn`.
    let mut is_unsafe = false;
    let mut fn_idx = None;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Ident(id) => {
                let s = id.to_string();
                if s == "fn" {
                    fn_idx = Some(i);
                    break;
                } else if s == "unsafe" {
                    is_unsafe = true;
                }
            }
            TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
            _ => {}
        }
        i += 1;
    }

    let fn_pos =
        fn_idx.ok_or_else(|| compile_error("#[curry::main] can only be applied to a `fn` item"))?;

    let name = match tokens.get(fn_pos + 1) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        _ => {
            return Err(compile_error("#[curry::main] expected function name after `fn`"));
        }
    };

    // Advance past optional generics `<...>` to the parameter list `(...)`.
    let mut j = fn_pos + 2;
    if let Some(TokenTree::Punct(p)) = tokens.get(j) {
        if p.as_char() == '<' {
            let mut depth = 0usize;
            while j < tokens.len() {
                if let TokenTree::Punct(p2) = &tokens[j] {
                    if p2.as_char() == '<' {
                        depth += 1;
                    } else if p2.as_char() == '>' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            j += 1;
                            break;
                        }
                    }
                }
                j += 1;
            }
        }
    }

    let (param_count, first_param_type_ident) = match tokens.get(j) {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
            let count = count_params(g.stream());
            let first_ty =
                if count == 1 { extract_single_param_type_ident(g.stream()) } else { None };
            (count, first_ty)
        }
        _ => {
            return Err(compile_error("#[curry::main] expected parameter list `(...)`"));
        }
    };

    // Inspect optional return type `-> ...` before `where` or `{`.
    let mut returns_never = false;
    let mut returns_result = false;
    let k = j + 1;
    if k + 2 < tokens.len() {
        if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (&tokens[k], &tokens[k + 1]) {
            if p1.as_char() == '-' && p2.as_char() == '>' {
                let mut ret_tokens = Vec::new();
                let mut r = k + 2;
                while r < tokens.len() {
                    match &tokens[r] {
                        TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => break,
                        TokenTree::Ident(id) if id.to_string() == "where" => break,
                        other => ret_tokens.push(other),
                    }
                    r += 1;
                }
                if ret_tokens.len() == 1 {
                    if let TokenTree::Punct(bang) = ret_tokens[0] {
                        if bang.as_char() == '!' {
                            returns_never = true;
                        }
                    }
                }
                if !returns_never && is_result_return_type(&ret_tokens) {
                    returns_result = true;
                }
            }
        }
    }

    Ok(FnSigInfo {
        name,
        param_count,
        first_param_type_ident,
        returns_never,
        returns_result,
        is_unsafe,
    })
}

fn expand_main(mode: MainMode, item: TokenStream) -> TokenStream {
    let info = match inspect_fn(&item) {
        Ok(i) => i,
        Err(err) => return err,
    };

    let call_expr = |args: &str| -> String {
        if info.is_unsafe {
            format!("unsafe {{ {}({}) }}", info.name, args)
        } else {
            format!("{}({})", info.name, args)
        }
    };

    let finish_call = |args: &str, exit_fn: Option<&str>| -> String {
        let call = call_expr(args);
        if info.returns_never {
            call
        } else if info.returns_result {
            if let Some(exit) = exit_fn {
                format!(
                    "let __curry_exit: i64 = match {call} {{\n        \
                         ::core::result::Result::Ok(()) => 0,\n        \
                         ::core::result::Result::Err(_) => 1,\n    \
                     }};\n    \
                     unsafe {{ {exit}(__curry_exit) }}"
                )
            } else {
                format!(
                    "let _ = match {call} {{\n        \
                         ::core::result::Result::Ok(()) => 0i64,\n        \
                         ::core::result::Result::Err(_) => 1i64,\n    \
                     }};\n    \
                     loop {{}}"
                )
            }
        } else if let Some(exit) = exit_fn {
            format!("let _ = {call};\n    unsafe {{ {exit}(0) }}")
        } else {
            format!("let _ = {call};\n    loop {{}}")
        }
    };

    let generated = match mode {
        MainMode::VxComponent => {
            let safe_exit = "::vx_component::__vx::exit";
            let finish_safe = |args: &str| -> String {
                let call = call_expr(args);
                if info.returns_never {
                    call
                } else if info.returns_result {
                    format!(
                        "let __curry_exit: i64 = match {call} {{\n        \
                             ::core::result::Result::Ok(()) => 0,\n        \
                             ::core::result::Result::Err(_) => 1,\n    \
                         }};\n    \
                         {safe_exit}(__curry_exit)"
                    )
                } else {
                    format!("let _ = {call};\n    {safe_exit}(0)")
                }
            };
            let body = match info.param_count {
                0 => finish_safe(""),
                1 => match info.first_param_type_ident.as_deref() {
                    Some("IncomingSvc") => {
                        let tail = finish_safe("svc");
                        format!(
                            "let svc = match ::vx_component_client::__vx::take_incoming_svc(bootstrap) {{\n        \
                                 ::core::result::Result::Ok(v) => v,\n        \
                                 ::core::result::Result::Err(_) => {safe_exit}(1),\n    \
                             }};\n    \
                             {tail}"
                        )
                    }
                    Some("ComponentContext") => {
                        let tail = finish_safe("ctx");
                        format!(
                            "let ctx = match ::vx_component_client::__vx::take_component_context(bootstrap) {{\n        \
                                 ::core::result::Result::Ok(v) => v,\n        \
                                 ::core::result::Result::Err(_) => {safe_exit}(1),\n    \
                             }};\n    \
                             {tail}"
                        )
                    }
                    Some("OutgoingDir") => {
                        let tail = finish_safe("dir");
                        format!(
                            "let dir = match ::vx_component::__vx::take_outgoing_dir(bootstrap) {{\n        \
                                 ::core::option::Option::Some(v) => v,\n        \
                                 ::core::option::Option::None => {safe_exit}(1),\n    \
                             }};\n    \
                             {tail}"
                        )
                    }
                    _ => {
                        return compile_error(
                            "#[vx_component::main(inline_entry)] unrecognized parameter type; expected `OutgoingDir`, `IncomingSvc`, or `ComponentContext` (use `#[vx_component::main(bootstrap)]` for raw `ZxHandle`)",
                        );
                    }
                },
                _ => {
                    return compile_error(
                        "#[vx_component::main(inline_entry)] expects `fn main()`, `fn main(dir: OutgoingDir)`, `fn main(svc: IncomingSvc)`, or `fn main(ctx: ComponentContext)`",
                    );
                }
            };
            let boot_param = if info.param_count == 0 { "_bootstrap" } else { "bootstrap" };
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     {safe_exit}(1)\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start({boot_param}: ::vx_component::__vx::ZxHandle, vdso_base: usize) -> ! {{\n    \
                     if vdso_base == 0 || unsafe {{ ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) }} == 0 {{\n        \
                         loop {{}}\n    \
                     }}\n    \
                     {body}\n\
                 }}\n"
            )
        }
        MainMode::VxComponentBootstrap => {
            let safe_exit = "::vx_component::__vx::exit";
            if info.param_count != 1 {
                return compile_error(
                    "#[vx_component::main(bootstrap)] expects 1 parameter `fn main(bootstrap: ZxHandle)`",
                );
            }
            let call = call_expr("bootstrap");
            let tail = if info.returns_never {
                call
            } else if info.returns_result {
                format!(
                    "let __curry_exit: i64 = match {call} {{\n        \
                         ::core::result::Result::Ok(()) => 0,\n        \
                         ::core::result::Result::Err(_) => 1,\n    \
                     }};\n    \
                     {safe_exit}(__curry_exit)"
                )
            } else {
                format!("let _ = {call};\n    {safe_exit}(0)")
            };
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     {safe_exit}(1)\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start(bootstrap: ::vx_component::__vx::ZxHandle, vdso_base: usize) -> ! {{\n    \
                     if vdso_base == 0 || unsafe {{ ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) }} == 0 {{\n        \
                         loop {{}}\n    \
                     }}\n    \
                     {tail}\n\
                 }}\n"
            )
        }
        MainMode::VxComponentSafeEntry | MainMode::VxComponentFls => {
            if info.is_unsafe {
                return compile_error("#[vx_component::main] cannot be applied to an `unsafe fn`");
            }
            let fn_name = &info.name;
            let fls_exit_fn = "::vx_std::process::exit";
            let fls_exit_code = |arg: &str| -> String {
                if info.returns_result {
                    format!(
                        "match {fn_name}({arg}) {{\n            \
                             ::core::result::Result::Ok(()) => 0,\n            \
                             ::core::result::Result::Err(_) => 1,\n        \
                         }}"
                    )
                } else {
                    format!("{{\n            let _ = {fn_name}({arg});\n            0\n        }}")
                }
            };
            let fls_body = match info.param_count {
                0 => {
                    if info.returns_never {
                        format!("{fn_name}()")
                    } else if info.returns_result {
                        format!(
                            "let __curry_exit: i32 = match {fn_name}() {{\n        \
                                 ::core::result::Result::Ok(()) => 0,\n        \
                                 ::core::result::Result::Err(_) => 1,\n    \
                             }};\n    \
                             {fls_exit_fn}(__curry_exit)"
                        )
                    } else {
                        format!("let _ = {fn_name}();\n    {fls_exit_fn}(0)")
                    }
                }
                1 => match info.first_param_type_ident.as_deref() {
                    Some("IncomingSvc") => {
                        if info.returns_never {
                            format!(
                                "match ::vx_component_client::IncomingSvc::from_fls() {{\n        \
                                     ::core::result::Result::Ok(svc) => {fn_name}(svc),\n        \
                                     ::core::result::Result::Err(_) => {fls_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = fls_exit_code("svc");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component_client::IncomingSvc::from_fls() {{\n        \
                                     ::core::result::Result::Ok(svc) => {eval},\n        \
                                     ::core::result::Result::Err(_) => 1,\n    \
                                 }};\n    \
                                 {fls_exit_fn}(__curry_exit)"
                            )
                        }
                    }
                    Some("ComponentContext") => {
                        if info.returns_never {
                            format!(
                                "match ::vx_component_client::ComponentContext::from_fls() {{\n        \
                                     ::core::result::Result::Ok(ctx) => {fn_name}(ctx),\n        \
                                     ::core::result::Result::Err(_) => {fls_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = fls_exit_code("ctx");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component_client::ComponentContext::from_fls() {{\n        \
                                     ::core::result::Result::Ok(ctx) => {eval},\n        \
                                     ::core::result::Result::Err(_) => 1,\n    \
                                 }};\n    \
                                 {fls_exit_fn}(__curry_exit)"
                            )
                        }
                    }
                    Some("OutgoingDir") => {
                        if info.returns_never {
                            format!(
                                "match ::vx_runtime::take_startup_handle(\n        \
                                     ::vx_runtime::HandleInfo::DIRECTORY_REQUEST,\n    \
                                 ) {{\n        \
                                     ::core::option::Option::Some(__h) => {{\n            \
                                         let dir = ::vx_component::OutgoingDir::from_channel(\n                \
                                             ::vx_runtime::Channel::from(__h),\n            \
                                         );\n            \
                                         {fn_name}(dir)\n        \
                                     }}\n        \
                                     ::core::option::Option::None => {fls_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = fls_exit_code("dir");
                            format!(
                                "let __curry_exit: i32 = match ::vx_runtime::take_startup_handle(\n        \
                                     ::vx_runtime::HandleInfo::DIRECTORY_REQUEST,\n    \
                                 ) {{\n        \
                                     ::core::option::Option::Some(__h) => {{\n            \
                                         let dir = ::vx_component::OutgoingDir::from_channel(\n                \
                                             ::vx_runtime::Channel::from(__h),\n            \
                                         );\n            \
                                         {eval}\n        \
                                     }}\n        \
                                     ::core::option::Option::None => 1,\n    \
                                 }};\n    \
                                 {fls_exit_fn}(__curry_exit)"
                            )
                        }
                    }
                    _ => {
                        return compile_error(
                            "#[vx_component::main] unrecognized parameter type; expected `OutgoingDir`, `IncomingSvc`, or `ComponentContext`",
                        );
                    }
                },
                _ => {
                    return compile_error(
                        "#[vx_component::main] expects `fn main()`, `fn main(dir: OutgoingDir)`, `fn main(svc: IncomingSvc)`, or `fn main(ctx: ComponentContext)`",
                    );
                }
            };

            if mode == MainMode::VxComponentFls {
                format!(
                    "#[doc(hidden)]\n\
                     #[inline(never)]\n\
                     pub fn __vx_component_main() -> ! {{\n    \
                         {fls_body}\n\
                     }}\n"
                )
            } else {
                let exit_fn = "::vx_component::__vx::exit";
                let safe_exit_code = |arg: &str| -> String {
                    if info.returns_result {
                        format!(
                            "match {fn_name}({arg}) {{\n            \
                                 ::core::result::Result::Ok(()) => 0,\n            \
                                 ::core::result::Result::Err(_) => 1,\n        \
                             }}"
                        )
                    } else {
                        format!(
                            "{{\n            let _ = {fn_name}({arg});\n            0\n        }}"
                        )
                    }
                };
                let legacy_body = match info.param_count {
                    0 => {
                        if info.returns_never {
                            format!("{fn_name}()")
                        } else if info.returns_result {
                            format!(
                                "let __curry_exit: i64 = match {fn_name}() {{\n        \
                                     ::core::result::Result::Ok(()) => 0,\n        \
                                     ::core::result::Result::Err(_) => 1,\n    \
                                 }};\n    \
                                 {exit_fn}(__curry_exit)"
                            )
                        } else {
                            format!("let _ = {fn_name}();\n    {exit_fn}(0)")
                        }
                    }
                    1 => match info.first_param_type_ident.as_deref() {
                        Some("IncomingSvc") => {
                            if info.returns_never {
                                format!(
                                    "match ::vx_component_client::__vx::take_incoming_svc(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(svc) => {fn_name}(svc),\n        \
                                         ::core::result::Result::Err(_) => {exit_fn}(1),\n    \
                                     }}"
                                )
                            } else {
                                let eval = safe_exit_code("svc");
                                format!(
                                    "let __curry_exit: i64 = match ::vx_component_client::__vx::take_incoming_svc(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(svc) => {eval},\n        \
                                         ::core::result::Result::Err(_) => 1,\n    \
                                     }};\n    \
                                     {exit_fn}(__curry_exit)"
                                )
                            }
                        }
                        Some("ComponentContext") => {
                            if info.returns_never {
                                format!(
                                    "match ::vx_component_client::__vx::take_component_context(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(ctx) => {fn_name}(ctx),\n        \
                                         ::core::result::Result::Err(_) => {exit_fn}(1),\n    \
                                     }}"
                                )
                            } else {
                                let eval = safe_exit_code("ctx");
                                format!(
                                    "let __curry_exit: i64 = match ::vx_component_client::__vx::take_component_context(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(ctx) => {eval},\n        \
                                         ::core::result::Result::Err(_) => 1,\n    \
                                     }};\n    \
                                     {exit_fn}(__curry_exit)"
                                )
                            }
                        }
                        Some("OutgoingDir") => {
                            if info.returns_never {
                                format!(
                                    "match ::vx_component::__vx::take_outgoing_dir(bootstrap) {{\n        \
                                         ::core::option::Option::Some(dir) => {fn_name}(dir),\n        \
                                         ::core::option::Option::None => {exit_fn}(1),\n    \
                                     }}"
                                )
                            } else {
                                let eval = safe_exit_code("dir");
                                format!(
                                    "let __curry_exit: i64 = match ::vx_component::__vx::take_outgoing_dir(bootstrap) {{\n        \
                                         ::core::option::Option::Some(dir) => {eval},\n        \
                                         ::core::option::Option::None => 1,\n    \
                                     }};\n    \
                                     {exit_fn}(__curry_exit)"
                                )
                            }
                        }
                        _ => unreachable!(),
                    },
                    _ => unreachable!(),
                };
                let boot_param = if info.param_count == 0 { "_bootstrap" } else { "bootstrap" };
                format!(
                    "#[cfg(curry_fls_entry)]\n\
                     #[doc(hidden)]\n\
                     #[inline(never)]\n\
                     pub fn __vx_component_main() -> ! {{\n    \
                         {fls_body}\n\
                     }}\n\
                     #[cfg(not(curry_fls_entry))]\n\
                     #[doc(hidden)]\n\
                     #[inline(never)]\n\
                     pub fn __vx_component_main({boot_param}: ::vx_component::__vx::ZxHandle) -> ! {{\n    \
                         {legacy_body}\n\
                     }}\n"
                )
            }
        }
        MainMode::StandaloneDir => {
            let exit_fn = "::vx_sys::zx_process_exit";
            let body = match info.param_count {
                0 => finish_call("", Some(exit_fn)),
                1 => {
                    let tail = finish_call("dir", Some(exit_fn));
                    format!(
                        "let dir = match ::vx_runtime::take_startup_handle(\n        \
                             ::vx_runtime::HandleInfo::DIRECTORY_REQUEST,\n    \
                         ) {{\n        \
                             ::core::option::Option::Some(h) if !h.is_invalid() => h.into_raw(),\n        \
                             _ => unsafe {{ {exit_fn}(1) }},\n    \
                         }};\n    \
                         {tail}"
                    )
                }
                _ => {
                    return compile_error(
                        "#[curry::main] expects 0 parameters `fn main()` or 1 parameter `fn main(dir: ZxHandle)`; use #[curry::main(bare)] for `(bootstrap, vdso_base)`",
                    );
                }
            };
            let boot_param = "_bootstrap";
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     unsafe {{ {exit_fn}(1) }}\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start({boot_param}: ::vx_types::ZxHandle, vdso_base: usize) -> ! {{\n    \
                     if vdso_base == 0 || unsafe {{ ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) }} == 0 {{\n        \
                         loop {{}}\n    \
                     }}\n    \
                     {body}\n\
                 }}\n"
            )
        }
        MainMode::Bootstrap => {
            let exit_fn = "::vx_sys::zx_process_exit";
            if info.param_count != 1 {
                return compile_error(
                    "#[curry::main(bootstrap)] expects 1 parameter `fn main(bootstrap: ZxHandle)`",
                );
            }
            let tail = finish_call("bootstrap", Some(exit_fn));
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     unsafe {{ {exit_fn}(1) }}\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start(bootstrap: ::vx_types::ZxHandle, vdso_base: usize) -> ! {{\n    \
                     if vdso_base == 0 || unsafe {{ ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) }} == 0 {{\n        \
                         loop {{}}\n    \
                     }}\n    \
                     {tail}\n\
                 }}\n"
            )
        }
        MainMode::Bare => {
            let exit_fn = "::vx_sys::zx_process_exit";
            let (boot_param, call_args) = match info.param_count {
                0 => ("_bootstrap", ""),
                1 => ("bootstrap", "bootstrap"),
                2 => ("bootstrap", "bootstrap, vdso_base"),
                _ => {
                    return compile_error("#[curry::main(bare)] expects 0, 1, or 2 parameters");
                }
            };
            let tail = finish_call(call_args, Some(exit_fn));
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     unsafe {{ {exit_fn}(1) }}\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start({boot_param}: ::vx_types::ZxHandle, vdso_base: usize) -> ! {{\n    \
                     if vdso_base == 0 || unsafe {{ ::vx_vdso_trampolines::vx_vdso_init(vdso_base, 0x10_0000) }} == 0 {{\n        \
                         loop {{}}\n    \
                     }}\n    \
                     {tail}\n\
                 }}\n"
            )
        }
        MainMode::Raw => {
            let (boot_param, vdso_param, call_args) = match info.param_count {
                0 => ("_bootstrap", "_vdso_base", ""),
                1 => ("bootstrap", "_vdso_base", "bootstrap"),
                2 => ("bootstrap", "vdso_base", "bootstrap, vdso_base"),
                _ => {
                    return compile_error("#[curry::main(raw)] expects 0, 1, or 2 parameters");
                }
            };
            let tail = finish_call(call_args, None);
            format!(
                "#[panic_handler]\n\
                 fn _curry_panic(_: &::core::panic::PanicInfo) -> ! {{\n    \
                     loop {{}}\n\
                 }}\n\
                 #[unsafe(no_mangle)]\n\
                 #[inline(never)]\n\
                 pub extern \"C\" fn _start({boot_param}: ::vx_types::ZxHandle, {vdso_param}: usize) -> ! {{\n    \
                     {tail}\n\
                 }}\n"
            )
        }
    };

    let mut out = TokenStream::new();
    match mode {
        MainMode::VxComponentSafeEntry => {
            let attr_ts: TokenStream = "#[cfg_attr(curry_fls_entry, inline(never))]"
                .parse()
                .expect("valid cfg_attr inline(never)");
            out.extend(attr_ts);
        }
        MainMode::VxComponentFls => {
            let attr_ts: TokenStream = "#[inline(never)]".parse().expect("valid inline(never)");
            out.extend(attr_ts);
        }
        _ => {}
    }
    out.extend(item);
    let extra: TokenStream = generated.parse().expect("valid generated entry point");
    out.extend(extra);
    out
}

/// Generates a Fuchsia AArch64 `_start` entry point and `#[panic_handler]` for
/// direct-vDSO binaries.
///
/// Supported forms:
/// - `#[curry::main]` on `fn main()` or `fn main(dir: ZxHandle)`
/// - `#[curry::main(component)]` on `fn main()` or `fn main(dir: vx_component::OutgoingDir)`
/// - `#[curry::main(bootstrap)]` on `fn main(bootstrap: ZxHandle)`
/// - `#[curry::main(bare)]` on `fn main(bootstrap: ZxHandle, vdso_base: usize)`
/// - `#[curry::main(raw)]` on `fn main(bootstrap: ZxHandle, vdso_base: usize)` (no vDSO init)
#[proc_macro_attribute]
pub fn main(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mode = match parse_optional_mode(attr) {
        Ok(None) => MainMode::StandaloneDir,
        Ok(Some(m)) if m == "component" => MainMode::VxComponent,
        Ok(Some(m)) if m == "bootstrap" => MainMode::Bootstrap,
        Ok(Some(m)) if m == "bare" => MainMode::Bare,
        Ok(Some(m)) if m == "raw" => MainMode::Raw,
        Ok(Some(_)) | Err(_) => {
            return compile_error(
                "expected #[curry::main], #[curry::main(component)], #[curry::main(bootstrap)], #[curry::main(bare)], or #[curry::main(raw)]",
            );
        }
    };
    expand_main(mode, item)
}

/// Component entry point macro re-exported as `#[vx_component::main]`.
///
/// Supported forms:
/// - `#[vx_component::main]` (and explicit alias `#[vx_component::main(safe_entry)]`)
///   on `fn main()`, `fn main(dir: OutgoingDir)`, `fn main(svc: IncomingSvc)`, or
///   `fn main(ctx: ComponentContext)` - emits zero `unsafe` tokens (compatible
///   with crate-level `#![forbid(unsafe_code)]`) and generates:
///   - under `#[cfg(curry_fls_entry)]` (`vx_component_library` and
///     `rust_fuchsia_binary(..., component_entry = True, standalone_fls = True)`):
///     `#[doc(hidden)] pub fn __vx_component_main() -> !` backed by `vx_runtime` /
///     `vx_component_client` and `vx_std::process::exit`.
///   - under `#[cfg(not(curry_fls_entry))]`:
///     `#[doc(hidden)] pub fn __vx_component_main(bootstrap: ZxHandle) -> !` for
///     legacy bootstrap-channel `rust_fuchsia_binary(..., component_entry = True)`.
/// - `#[vx_component::main(fls)]` on the same 4 `main` signatures - unconditionally
///   emits the zero-argument FLS-backed `pub fn __vx_component_main() -> !`.
/// - `#[vx_component::main(inline_entry)]` on the same 4 `main` signatures -
///   generates `_start` and `#[panic_handler]` inline for legacy targets without
///   `component_entry = True`.
/// - `#[vx_component::main(bootstrap)]` on `fn main(bootstrap: ZxHandle)`
///
/// Functions returning `Result<(), E>` exit with `0` on `Ok(())` and `1` on
/// `Err(_)` after dropping all local RAII values in `main`.
#[proc_macro_attribute]
pub fn component_main(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mode = match parse_optional_mode(attr) {
        Ok(None) => MainMode::VxComponentSafeEntry,
        Ok(Some(m)) if m == "safe_entry" => MainMode::VxComponentSafeEntry,
        Ok(Some(m)) if m == "fls" => MainMode::VxComponentFls,
        Ok(Some(m)) if m == "inline_entry" => MainMode::VxComponent,
        Ok(Some(m)) if m == "bootstrap" => MainMode::VxComponentBootstrap,
        Ok(Some(_)) | Err(_) => {
            return compile_error(
                "expected #[vx_component::main], #[vx_component::main(fls)], #[vx_component::main(inline_entry)], #[vx_component::main(safe_entry)], or #[vx_component::main(bootstrap)]",
            );
        }
    };
    expand_main(mode, item)
}

fn parse_ts(src: &str) -> TokenStream {
    src.parse().expect("valid generated Rust tokens")
}

fn make_group(delim: Delimiter, stream: TokenStream) -> TokenTree {
    TokenTree::Group(Group::new(delim, stream))
}

/// Split `stream` on top-level commas in expression position, keeping commas
/// inside turbofish `::< ... >` intact.
fn split_comma_items(stream: TokenStream) -> Result<Vec<Vec<TokenTree>>, TokenStream> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut items = Vec::new();
    let mut cur = Vec::new();
    let mut turbofish_depth = 0usize;
    let mut prev1: Option<char> = None;
    let mut prev2: Option<char> = None;

    for tt in tokens {
        match &tt {
            TokenTree::Punct(p) => {
                let ch = p.as_char();
                if ch == ',' && turbofish_depth == 0 {
                    if cur.is_empty() {
                        return Err(compile_error("unexpected empty item before `,` in table"));
                    }
                    items.push(std::mem::take(&mut cur));
                    prev2 = None;
                    prev1 = None;
                    continue;
                }
                if ch == '<' && (turbofish_depth > 0 || (prev2 == Some(':') && prev1 == Some(':')))
                {
                    turbofish_depth += 1;
                } else if ch == '>'
                    && turbofish_depth > 0
                    && prev1 != Some('-')
                    && prev1 != Some('=')
                {
                    turbofish_depth -= 1;
                }
                prev2 = prev1;
                prev1 = Some(ch);
                cur.push(tt);
            }
            _ => {
                prev2 = prev1;
                prev1 = None;
                cur.push(tt);
            }
        }
    }
    if !cur.is_empty() {
        items.push(cur);
    }
    Ok(items)
}

/// Split `stream` on top-level commas in type position, keeping commas inside
/// generic angle brackets `< ... >` intact.
fn split_comma_items_type(stream: TokenStream) -> Result<Vec<Vec<TokenTree>>, TokenStream> {
    let tokens: Vec<TokenTree> = stream.into_iter().collect();
    let mut items = Vec::new();
    let mut cur = Vec::new();
    let mut angle_depth = 0usize;
    let mut prev_punct: Option<char> = None;

    for tt in tokens {
        match &tt {
            TokenTree::Punct(p) => {
                let ch = p.as_char();
                if ch == ',' && angle_depth == 0 {
                    if cur.is_empty() {
                        return Err(compile_error("unexpected empty type before `,` in table"));
                    }
                    items.push(std::mem::take(&mut cur));
                    prev_punct = None;
                    continue;
                }
                if ch == '<' {
                    angle_depth += 1;
                } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                    angle_depth = angle_depth.saturating_sub(1);
                }
                prev_punct = Some(ch);
                cur.push(tt);
            }
            _ => {
                prev_punct = None;
                cur.push(tt);
            }
        }
    }
    if !cur.is_empty() {
        items.push(cur);
    }
    Ok(items)
}

/// Return `true` iff `tokens` spells `&str` or `&'static str`.
fn is_static_str_ty(tokens: &[TokenTree]) -> bool {
    match tokens {
        [TokenTree::Punct(amp), TokenTree::Ident(str_id)] => {
            amp.as_char() == '&' && str_id.to_string() == "str"
        }
        [
            TokenTree::Punct(amp),
            TokenTree::Punct(tick),
            TokenTree::Ident(life),
            TokenTree::Ident(str_id),
        ] => {
            amp.as_char() == '&'
                && tick.as_char() == '\''
                && life.to_string() == "static"
                && str_id.to_string() == "str"
        }
        _ => false,
    }
}

struct TableHeader {
    vis: String,
    fn_name: String,
    type_ann: Option<Vec<TokenTree>>,
    items: Vec<Vec<TokenTree>>,
}

/// Parse `[pub[(...)]] [fn] <name> [: <Type>], [ <items...> ] [,]`.
///
/// Default visibility when neither `pub` nor `fn` is given is `pub ` (matching
/// `curry::rodata_str_table!(fn_name, [...])`); writing `fn fn_name, [...]`
/// produces a private item.
fn parse_table_invocation(
    input: TokenStream,
    macro_name: &str,
) -> Result<TableHeader, TokenStream> {
    let tokens: Vec<TokenTree> = input.into_iter().collect();
    let mut i = 0usize;

    let vis = match tokens.get(i) {
        Some(TokenTree::Ident(id)) if id.to_string() == "pub" => {
            i += 1;
            if let Some(TokenTree::Group(g)) = tokens.get(i) {
                if g.delimiter() == Delimiter::Parenthesis {
                    i += 1;
                    format!("pub({}) ", g.stream())
                } else {
                    "pub ".to_string()
                }
            } else {
                "pub ".to_string()
            }
        }
        Some(TokenTree::Ident(id)) if id.to_string() == "fn" => String::new(),
        _ => "pub ".to_string(),
    };

    if let Some(TokenTree::Ident(id)) = tokens.get(i) {
        if id.to_string() == "fn" {
            i += 1;
        }
    }

    let fn_name = match tokens.get(i) {
        Some(TokenTree::Ident(id)) => {
            i += 1;
            id.to_string()
        }
        _ => {
            return Err(compile_error(&format!("{macro_name} expected function name before `,`")));
        }
    };

    let type_ann = match tokens.get(i) {
        Some(TokenTree::Punct(p)) if p.as_char() == ':' => {
            i += 1;
            let mut ty_tokens = Vec::new();
            let mut angle_depth = 0usize;
            let mut prev_punct: Option<char> = None;
            let mut found_comma = false;
            while i < tokens.len() {
                match &tokens[i] {
                    TokenTree::Punct(p2) => {
                        let ch = p2.as_char();
                        if ch == ',' && angle_depth == 0 {
                            i += 1;
                            found_comma = true;
                            break;
                        }
                        if ch == '<' {
                            angle_depth += 1;
                        } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                            angle_depth = angle_depth.saturating_sub(1);
                        }
                        prev_punct = Some(ch);
                        ty_tokens.push(tokens[i].clone());
                    }
                    other => {
                        prev_punct = None;
                        ty_tokens.push(other.clone());
                    }
                }
                i += 1;
            }
            if !found_comma {
                return Err(compile_error(&format!(
                    "{macro_name} expected `,` after type annotation for `{fn_name}`"
                )));
            }
            if ty_tokens.is_empty() {
                return Err(compile_error(&format!(
                    "{macro_name} expected type after `:` for `{fn_name}`"
                )));
            }
            Some(ty_tokens)
        }
        Some(TokenTree::Punct(p)) if p.as_char() == ',' => {
            i += 1;
            None
        }
        _ => {
            return Err(compile_error(&format!(
                "{macro_name} expected `,` or `: <type>,` after function name `{fn_name}`"
            )));
        }
    };

    let items_group = match tokens.get(i) {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Bracket => {
            i += 1;
            g.stream()
        }
        _ => {
            return Err(compile_error(&format!(
                "{macro_name} expected `[ ... ]` entry list after `,`"
            )));
        }
    };

    // Allow optional trailing comma after `[...]`.
    if let Some(TokenTree::Punct(p)) = tokens.get(i) {
        if p.as_char() == ',' {
            i += 1;
        }
    }
    if i != tokens.len() {
        return Err(compile_error(&format!(
            "{macro_name} received unexpected trailing tokens after `[ ... ]`"
        )));
    }

    let items = split_comma_items(items_group)?;
    Ok(TableHeader { vis, fn_name, type_ann, items })
}

fn parse_str_literal(tt: &TokenTree) -> Result<String, TokenStream> {
    let TokenTree::Literal(lit) = tt else {
        return Err(compile_error("expected a string literal in rodata table"));
    };
    let raw = lit.to_string();

    // Raw string literal: `r"..."`, `r#"..."#`, ...
    if let Some(rest) = raw.strip_prefix('r') {
        let hashes = rest.bytes().take_while(|&b| b == b'#').count();
        let after_hashes = &rest[hashes..];
        if !after_hashes.starts_with('"') {
            return Err(compile_error("invalid raw string literal in rodata table"));
        }
        let suffix_len = 1 + hashes;
        if after_hashes.len() < 1 + suffix_len {
            return Err(compile_error("unterminated raw string literal in rodata table"));
        }
        let body = &after_hashes[1..after_hashes.len() - suffix_len];
        let closing = &after_hashes[after_hashes.len() - suffix_len..];
        if !closing.starts_with('"') || !closing[1..].bytes().all(|b| b == b'#') {
            return Err(compile_error("malformed raw string literal in rodata table"));
        }
        return Ok(body.to_string());
    }

    // Standard UTF-8 string literal: `"..."`
    if !(raw.starts_with('"') && raw.ends_with('"') && raw.len() >= 2) {
        return Err(compile_error(
            "expected a UTF-8 string literal (`\"...\"` or `r#\"...\"#`) in rodata table",
        ));
    }
    let inner = &raw[1..raw.len() - 1];
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch != '\\' {
            out.push(ch);
            continue;
        }
        let Some(esc) = chars.next() else {
            return Err(compile_error("incomplete escape in string literal"));
        };
        match esc {
            'n' => out.push('\n'),
            'r' => out.push('\r'),
            't' => out.push('\t'),
            '\\' => out.push('\\'),
            '\'' => out.push('\''),
            '"' => out.push('"'),
            '0' => out.push('\0'),
            'x' => {
                let Some(h1) = chars.next() else {
                    return Err(compile_error("incomplete \\x escape in string literal"));
                };
                let Some(h2) = chars.next() else {
                    return Err(compile_error("incomplete \\x escape in string literal"));
                };
                let hex = [h1, h2].iter().collect::<String>();
                let Ok(val) = u8::from_str_radix(&hex, 16) else {
                    return Err(compile_error("invalid \\x hex escape in string literal"));
                };
                if val > 0x7f {
                    return Err(compile_error(
                        "\\x escape in UTF-8 string literal must be <= 0x7f",
                    ));
                }
                out.push(val as char);
            }
            'u' => {
                if chars.next() != Some('{') {
                    return Err(compile_error("expected `{` after \\u in string literal"));
                }
                let mut hex = String::new();
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '}' {
                        closed = true;
                        break;
                    }
                    if c != '_' {
                        hex.push(c);
                    }
                }
                if !closed || hex.is_empty() || hex.len() > 6 {
                    return Err(compile_error("invalid \\u{...} escape in string literal"));
                }
                let Ok(code) = u32::from_str_radix(&hex, 16) else {
                    return Err(compile_error("invalid hex digits in \\u{...} escape"));
                };
                let Some(uc) = char::from_u32(code) else {
                    return Err(compile_error("invalid Unicode scalar in \\u{...} escape"));
                };
                out.push(uc);
            }
            '\n' | '\r' => {
                if esc == '\r' && chars.peek() == Some(&'\n') {
                    chars.next();
                }
                while let Some(&ws) = chars.peek() {
                    if ws == ' ' || ws == '\t' || ws == '\n' || ws == '\r' {
                        chars.next();
                    } else {
                        break;
                    }
                }
            }
            _ => {
                return Err(compile_error("unsupported escape sequence in string literal"));
            }
        }
    }
    Ok(out)
}

fn parse_bool_literal(tt: &TokenTree) -> Result<bool, TokenStream> {
    match tt {
        TokenTree::Ident(id) if id.to_string() == "true" => Ok(true),
        TokenTree::Ident(id) if id.to_string() == "false" => Ok(false),
        _ => Err(compile_error("expected boolean literal (`true` or `false`) in rodata table")),
    }
}

fn parse_tuple_elems(
    item: &[TokenTree],
    expected_arity: usize,
) -> Result<Vec<Vec<TokenTree>>, TokenStream> {
    if item.len() != 1 {
        return Err(compile_error("expected tuple entry `(...)` in rodata table"));
    }
    let TokenTree::Group(g) = &item[0] else {
        return Err(compile_error("expected tuple entry `(...)` in rodata table"));
    };
    if g.delimiter() != Delimiter::Parenthesis {
        return Err(compile_error("expected parenthesized tuple entry `(...)`"));
    }
    let elems = split_comma_items(g.stream())?;
    if elems.len() != expected_arity {
        return Err(compile_error(&format!(
            "expected {expected_arity}-element tuple entry in rodata table"
        )));
    }
    Ok(elems)
}

fn choose_offset_ty(total_bytes: usize) -> Result<&'static str, TokenStream> {
    if total_bytes <= u16::MAX as usize {
        Ok("u16")
    } else if total_bytes <= u32::MAX as usize {
        Ok("u32")
    } else {
        Err(compile_error("rodata table exceeds 4 GiB offset limit"))
    }
}

fn format_usize_array(vals: &[usize]) -> String {
    let mut s = String::from("[");
    for (i, v) in vals.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push_str(&v.to_string());
    }
    s.push(']');
    s
}

fn format_bool_u8_array(vals: &[bool]) -> String {
    let mut s = String::from("[");
    for (i, &b) in vals.iter().enumerate() {
        if i > 0 {
            s.push_str(", ");
        }
        s.push(if b { '1' } else { '0' });
    }
    s.push(']');
    s
}

fn emit_str_table(
    vis: &str,
    fn_name: &str,
    entries: &[String],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let code = if n == 0 {
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = 0;\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(_idx: usize) -> ::core::option::Option<&'static str> {{\n    \
                 ::core::option::Option::None\n\
             }}\n"
        )
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(n + 1);
        offsets.push(0usize);
        for s in entries {
            concat.push_str(s);
            offsets.push(concat.len());
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let off_len = n + 1;
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = {n};\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(idx: usize) -> ::core::option::Option<&'static str> {{\n    \
                 const DATA: &str = {concat:?};\n    \
                 static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n    \
                 if idx >= {n} {{\n        \
                     return ::core::option::Option::None;\n    \
                 }}\n    \
                 let start = match OFFSETS.get(idx) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let end = match OFFSETS.get(idx + 1) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 DATA.get(start..end)\n\
             }}\n"
        )
    };
    Ok(code.parse().expect("valid rodata_str_table! expansion"))
}

fn emit_bool_kv_table(
    vis: &str,
    fn_name: &str,
    entries: &[(String, bool)],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let code = if n == 0 {
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = 0;\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(_idx: usize) -> ::core::option::Option<(&'static str, bool)> {{\n    \
                 ::core::option::Option::None\n\
             }}\n"
        )
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(n + 1);
        let mut flags = Vec::with_capacity(n);
        offsets.push(0usize);
        for (k, flag) in entries {
            concat.push_str(k);
            offsets.push(concat.len());
            flags.push(*flag);
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let flags_lit = format_bool_u8_array(&flags);
        let off_len = n + 1;
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = {n};\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(idx: usize) -> ::core::option::Option<(&'static str, bool)> {{\n    \
                 const DATA: &str = {concat:?};\n    \
                 static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n    \
                 static FLAGS: [u8; {n}] = {flags_lit};\n    \
                 if idx >= {n} {{\n        \
                     return ::core::option::Option::None;\n    \
                 }}\n    \
                 let start = match OFFSETS.get(idx) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let end = match OFFSETS.get(idx + 1) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let flag = match FLAGS.get(idx) {{\n        \
                     ::core::option::Option::Some(&v) => v != 0,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 match DATA.get(start..end) {{\n        \
                     ::core::option::Option::Some(s) => ::core::option::Option::Some((s, flag)),\n        \
                     ::core::option::Option::None => ::core::option::Option::None,\n    \
                 }}\n\
             }}\n"
        )
    };
    Ok(code.parse().expect("valid rodata_bool_kv_table! expansion"))
}

fn emit_str_pair_table(
    vis: &str,
    fn_name: &str,
    entries: &[(String, String)],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let code = if n == 0 {
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = 0;\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(_idx: usize) -> ::core::option::Option<(&'static str, &'static str)> {{\n    \
                 ::core::option::Option::None\n\
             }}\n"
        )
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(2 * n + 1);
        offsets.push(0usize);
        for (a, b) in entries {
            concat.push_str(a);
            offsets.push(concat.len());
            concat.push_str(b);
            offsets.push(concat.len());
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let off_len = 2 * n + 1;
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = {n};\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(idx: usize) -> ::core::option::Option<(&'static str, &'static str)> {{\n    \
                 const DATA: &str = {concat:?};\n    \
                 static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n    \
                 if idx >= {n} {{\n        \
                     return ::core::option::Option::None;\n    \
                 }}\n    \
                 let base = idx << 1;\n    \
                 let o0 = match OFFSETS.get(base) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let o1 = match OFFSETS.get(base + 1) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let o2 = match OFFSETS.get(base + 2) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let a = match DATA.get(o0..o1) {{\n        \
                     ::core::option::Option::Some(s) => s,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let b = match DATA.get(o1..o2) {{\n        \
                     ::core::option::Option::Some(s) => s,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 ::core::option::Option::Some((a, b))\n\
             }}\n"
        )
    };
    Ok(code.parse().expect("valid rodata_table! pair expansion"))
}

fn emit_bool_kv_pair_table(
    vis: &str,
    fn_name: &str,
    entries: &[(String, bool, String)],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let code = if n == 0 {
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = 0;\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(_idx: usize) -> ::core::option::Option<(&'static str, bool, &'static str)> {{\n    \
                 ::core::option::Option::None\n\
             }}\n"
        )
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(2 * n + 1);
        let mut flags = Vec::with_capacity(n);
        offsets.push(0usize);
        for (k, flag, exported) in entries {
            concat.push_str(k);
            offsets.push(concat.len());
            concat.push_str(exported);
            offsets.push(concat.len());
            flags.push(*flag);
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let flags_lit = format_bool_u8_array(&flags);
        let off_len = 2 * n + 1;
        format!(
            "#[allow(dead_code)]\n\
             {vis}const {count_name}: usize = {n};\n\
             #[inline(never)]\n\
             {vis}fn {fn_name}(idx: usize) -> ::core::option::Option<(&'static str, bool, &'static str)> {{\n    \
                 const DATA: &str = {concat:?};\n    \
                 static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n    \
                 static FLAGS: [u8; {n}] = {flags_lit};\n    \
                 if idx >= {n} {{\n        \
                     return ::core::option::Option::None;\n    \
                 }}\n    \
                 let base = idx << 1;\n    \
                 let o0 = match OFFSETS.get(base) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let o1 = match OFFSETS.get(base + 1) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let o2 = match OFFSETS.get(base + 2) {{\n        \
                     ::core::option::Option::Some(&v) => v as usize,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let flag = match FLAGS.get(idx) {{\n        \
                     ::core::option::Option::Some(&v) => v != 0,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let k = match DATA.get(o0..o1) {{\n        \
                     ::core::option::Option::Some(s) => s,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 let v = match DATA.get(o1..o2) {{\n        \
                     ::core::option::Option::Some(s) => s,\n        \
                     ::core::option::Option::None => return ::core::option::Option::None,\n    \
                 }};\n    \
                 ::core::option::Option::Some((k, flag, v))\n\
             }}\n"
        )
    };
    Ok(code.parse().expect("valid rodata_table! triple expansion"))
}

fn emit_typed_kv_table(
    vis: &str,
    fn_name: &str,
    val_ty: &[TokenTree],
    entries: &[(String, Vec<TokenTree>)],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let param = if n == 0 { "_idx" } else { "idx" };

    let mut ret_tuple = parse_ts("&'static str, ");
    ret_tuple.extend(val_ty.iter().cloned());

    let body = if n == 0 {
        parse_ts("::core::option::Option::None")
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(n + 1);
        offsets.push(0usize);
        for (k, _) in entries {
            concat.push_str(k);
            offsets.push(concat.len());
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let off_len = n + 1;

        let mut body = parse_ts(&format!(
            "const DATA: &str = {concat:?};\n\
             static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n\
             static VALUES: "
        ));
        let mut val_arr_ty = TokenStream::new();
        val_arr_ty.extend(val_ty.iter().cloned());
        val_arr_ty.extend(parse_ts(&format!("; {n}")));
        body.extend(core::iter::once(make_group(Delimiter::Bracket, val_arr_ty)));
        body.extend(parse_ts(" = "));

        let mut val_arr_init = TokenStream::new();
        for (idx, (_, expr_tokens)) in entries.iter().enumerate() {
            if idx > 0 {
                val_arr_init
                    .extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
            }
            val_arr_init.extend(expr_tokens.iter().cloned());
        }
        body.extend(core::iter::once(make_group(Delimiter::Bracket, val_arr_init)));
        body.extend(parse_ts(&format!(
            ";\n\
             if idx >= {n} {{\n    \
                 return ::core::option::Option::None;\n\
             }}\n\
             let start = match OFFSETS.get(idx) {{\n    \
                 ::core::option::Option::Some(&v) => v as usize,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let end = match OFFSETS.get(idx + 1) {{\n    \
                 ::core::option::Option::Some(&v) => v as usize,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let val = match VALUES.get(idx) {{\n    \
                 ::core::option::Option::Some(&v) => v,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             match DATA.get(start..end) {{\n    \
                 ::core::option::Option::Some(s) => ::core::option::Option::Some((s, val)),\n    \
                 ::core::option::Option::None => ::core::option::Option::None,\n\
             }}"
        )));
        body
    };

    let mut out = parse_ts(&format!(
        "#[allow(dead_code)]\n\
         {vis}const {count_name}: usize = {n};\n\
         #[inline(never)]\n\
         {vis}fn {fn_name}({param}: usize) -> ::core::option::Option<"
    ));
    out.extend(core::iter::once(make_group(Delimiter::Parenthesis, ret_tuple)));
    out.extend(parse_ts(">"));
    out.extend(core::iter::once(make_group(Delimiter::Brace, body)));
    Ok(out)
}

fn emit_typed_kv_pair_table(
    vis: &str,
    fn_name: &str,
    val_ty: &[TokenTree],
    entries: &[(String, Vec<TokenTree>, String)],
) -> Result<TokenStream, TokenStream> {
    let count_name = format!("{}_COUNT", fn_name.to_ascii_uppercase());
    let n = entries.len();
    let param = if n == 0 { "_idx" } else { "idx" };

    let mut ret_tuple = parse_ts("&'static str, ");
    ret_tuple.extend(val_ty.iter().cloned());
    ret_tuple.extend(parse_ts(", &'static str"));

    let body = if n == 0 {
        parse_ts("::core::option::Option::None")
    } else {
        let mut concat = String::new();
        let mut offsets = Vec::with_capacity(2 * n + 1);
        offsets.push(0usize);
        for (k, _, exported) in entries {
            concat.push_str(k);
            offsets.push(concat.len());
            concat.push_str(exported);
            offsets.push(concat.len());
        }
        let off_ty = choose_offset_ty(concat.len())?;
        let off_lit = format_usize_array(&offsets);
        let off_len = 2 * n + 1;

        let mut body = parse_ts(&format!(
            "const DATA: &str = {concat:?};\n\
             static OFFSETS: [{off_ty}; {off_len}] = {off_lit};\n\
             static VALUES: "
        ));
        let mut val_arr_ty = TokenStream::new();
        val_arr_ty.extend(val_ty.iter().cloned());
        val_arr_ty.extend(parse_ts(&format!("; {n}")));
        body.extend(core::iter::once(make_group(Delimiter::Bracket, val_arr_ty)));
        body.extend(parse_ts(" = "));

        let mut val_arr_init = TokenStream::new();
        for (idx, (_, expr_tokens, _)) in entries.iter().enumerate() {
            if idx > 0 {
                val_arr_init
                    .extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
            }
            val_arr_init.extend(expr_tokens.iter().cloned());
        }
        body.extend(core::iter::once(make_group(Delimiter::Bracket, val_arr_init)));
        body.extend(parse_ts(&format!(
            ";\n\
             if idx >= {n} {{\n    \
                 return ::core::option::Option::None;\n\
             }}\n\
             let base = idx << 1;\n\
             let o0 = match OFFSETS.get(base) {{\n    \
                 ::core::option::Option::Some(&v) => v as usize,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let o1 = match OFFSETS.get(base + 1) {{\n    \
                 ::core::option::Option::Some(&v) => v as usize,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let o2 = match OFFSETS.get(base + 2) {{\n    \
                 ::core::option::Option::Some(&v) => v as usize,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let val = match VALUES.get(idx) {{\n    \
                 ::core::option::Option::Some(&v) => v,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let k = match DATA.get(o0..o1) {{\n    \
                 ::core::option::Option::Some(s) => s,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             let v = match DATA.get(o1..o2) {{\n    \
                 ::core::option::Option::Some(s) => s,\n    \
                 ::core::option::Option::None => return ::core::option::Option::None,\n\
             }};\n\
             ::core::option::Option::Some((k, val, v))"
        )));
        body
    };

    let mut out = parse_ts(&format!(
        "#[allow(dead_code)]\n\
         {vis}const {count_name}: usize = {n};\n\
         #[inline(never)]\n\
         {vis}fn {fn_name}({param}: usize) -> ::core::option::Option<"
    ));
    out.extend(core::iter::once(make_group(Delimiter::Parenthesis, ret_tuple)));
    out.extend(parse_ts(">"));
    out.extend(core::iter::once(make_group(Delimiter::Brace, body)));
    Ok(out)
}

fn parse_typed_kv_entries(
    items: &[Vec<TokenTree>],
    macro_name: &str,
) -> Result<Vec<(String, Vec<TokenTree>)>, TokenStream> {
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let elems = parse_tuple_elems(item, 2)?;
        if elems[0].len() != 1 {
            return Err(compile_error(&format!(
                "{macro_name} expected string literal key as first tuple element"
            )));
        }
        if elems[1].is_empty() {
            return Err(compile_error(&format!(
                "{macro_name} expected constant value expression as second tuple element"
            )));
        }
        let k = parse_str_literal(&elems[0][0])?;
        entries.push((k, elems[1].clone()));
    }
    Ok(entries)
}

fn parse_typed_kv_pair_entries(
    items: &[Vec<TokenTree>],
    macro_name: &str,
) -> Result<Vec<(String, Vec<TokenTree>, String)>, TokenStream> {
    let mut entries = Vec::with_capacity(items.len());
    for item in items {
        let elems = parse_tuple_elems(item, 3)?;
        if elems[0].len() != 1 || elems[2].len() != 1 {
            return Err(compile_error(&format!(
                "{macro_name} expected `(\"key\", <value>, \"exported\")` entry"
            )));
        }
        if elems[1].is_empty() {
            return Err(compile_error(&format!(
                "{macro_name} expected constant value expression as second tuple element"
            )));
        }
        let k = parse_str_literal(&elems[0][0])?;
        let exported = parse_str_literal(&elems[2][0])?;
        entries.push((k, elems[1].clone(), exported));
    }
    Ok(entries)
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
    let hdr = match parse_table_invocation(input, "curry::rodata_str_table!") {
        Ok(h) => h,
        Err(e) => return e,
    };
    if hdr.type_ann.is_some() {
        return compile_error(
            "curry::rodata_str_table! does not accept a `: Type` annotation; use `curry::rodata_table!` for typed tables",
        );
    }
    let mut entries = Vec::with_capacity(hdr.items.len());
    for item in &hdr.items {
        if item.len() != 1 {
            return compile_error(
                "curry::rodata_str_table! entries must be single string literals",
            );
        }
        match parse_str_literal(&item[0]) {
            Ok(s) => entries.push(s),
            Err(e) => return e,
        }
    }
    match emit_str_table(&hdr.vis, &hdr.fn_name, &entries) {
        Ok(ts) => ts,
        Err(e) => e,
    }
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
    let hdr = match parse_table_invocation(input, "curry::rodata_bool_kv_table!") {
        Ok(h) => h,
        Err(e) => return e,
    };
    if hdr.type_ann.is_some() {
        return compile_error(
            "curry::rodata_bool_kv_table! does not accept a `: Type` annotation; use `curry::rodata_kv_table!` or `curry::rodata_table!` for typed tables",
        );
    }
    let mut entries = Vec::with_capacity(hdr.items.len());
    for item in &hdr.items {
        let elems = match parse_tuple_elems(item, 2) {
            Ok(el) => el,
            Err(e) => return e,
        };
        if elems[0].len() != 1 || elems[1].len() != 1 {
            return compile_error(
                "curry::rodata_bool_kv_table! entries must be `(\"key\", true|false)`",
            );
        }
        let k = match parse_str_literal(&elems[0][0]) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let b = match parse_bool_literal(&elems[1][0]) {
            Ok(v) => v,
            Err(e) => return e,
        };
        entries.push((k, b));
    }
    match emit_bool_kv_table(&hdr.vis, &hdr.fn_name, &entries) {
        Ok(ts) => ts,
        Err(e) => e,
    }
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
    let hdr = match parse_table_invocation(input, "curry::rodata_kv_table!") {
        Ok(h) => h,
        Err(e) => return e,
    };
    let Some(ty_tokens) = hdr.type_ann else {
        return compile_error(
            "curry::rodata_kv_table! requires a value type annotation, e.g. `curry::rodata_kv_table!(fn name: ValTy, [...])`",
        );
    };
    let val_ty = if ty_tokens.len() == 1 {
        if let TokenTree::Group(g) = &ty_tokens[0] {
            if g.delimiter() == Delimiter::Parenthesis {
                let elems = match split_comma_items_type(g.stream()) {
                    Ok(el) => el,
                    Err(e) => return e,
                };
                if elems.len() == 2 && is_static_str_ty(&elems[0]) {
                    elems[1].clone()
                } else {
                    ty_tokens
                }
            } else {
                ty_tokens
            }
        } else {
            ty_tokens
        }
    } else {
        ty_tokens
    };
    let entries = match parse_typed_kv_entries(&hdr.items, "curry::rodata_kv_table!") {
        Ok(e) => e,
        Err(e) => return e,
    };
    match emit_typed_kv_table(&hdr.vis, &hdr.fn_name, &val_ty, &entries) {
        Ok(ts) => ts,
        Err(e) => e,
    }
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
    let hdr = match parse_table_invocation(input, "curry::rodata_table!") {
        Ok(h) => h,
        Err(e) => return e,
    };

    if let Some(ty_tokens) = hdr.type_ann {
        if is_static_str_ty(&ty_tokens) {
            let mut entries = Vec::with_capacity(hdr.items.len());
            for item in &hdr.items {
                if item.len() != 1 {
                    return compile_error("curry::rodata_table! expected string literal entry");
                }
                match parse_str_literal(&item[0]) {
                    Ok(s) => entries.push(s),
                    Err(e) => return e,
                }
            }
            return match emit_str_table(&hdr.vis, &hdr.fn_name, &entries) {
                Ok(ts) => ts,
                Err(e) => e,
            };
        }
        if ty_tokens.len() == 1 {
            if let TokenTree::Group(g) = &ty_tokens[0] {
                if g.delimiter() == Delimiter::Parenthesis {
                    let elems = match split_comma_items_type(g.stream()) {
                        Ok(el) => el,
                        Err(e) => return e,
                    };
                    match elems.len() {
                        2 => {
                            if !is_static_str_ty(&elems[0]) {
                                return compile_error(
                                    "curry::rodata_table! tuple key type must be `&'static str`",
                                );
                            }
                            if is_static_str_ty(&elems[1]) {
                                let mut entries = Vec::with_capacity(hdr.items.len());
                                for item in &hdr.items {
                                    let tup = match parse_tuple_elems(item, 2) {
                                        Ok(el) => el,
                                        Err(e) => return e,
                                    };
                                    if tup[0].len() != 1 || tup[1].len() != 1 {
                                        return compile_error(
                                            "curry::rodata_table! expected `(\"a\", \"b\")` entry",
                                        );
                                    }
                                    let a = match parse_str_literal(&tup[0][0]) {
                                        Ok(s) => s,
                                        Err(e) => return e,
                                    };
                                    let b = match parse_str_literal(&tup[1][0]) {
                                        Ok(s) => s,
                                        Err(e) => return e,
                                    };
                                    entries.push((a, b));
                                }
                                return match emit_str_pair_table(&hdr.vis, &hdr.fn_name, &entries) {
                                    Ok(ts) => ts,
                                    Err(e) => e,
                                };
                            }
                            let entries =
                                match parse_typed_kv_entries(&hdr.items, "curry::rodata_table!") {
                                    Ok(e) => e,
                                    Err(e) => return e,
                                };
                            return match emit_typed_kv_table(
                                &hdr.vis,
                                &hdr.fn_name,
                                &elems[1],
                                &entries,
                            ) {
                                Ok(ts) => ts,
                                Err(e) => e,
                            };
                        }
                        3 => {
                            if !is_static_str_ty(&elems[0]) || !is_static_str_ty(&elems[2]) {
                                return compile_error(
                                    "curry::rodata_table! 3-tuple type must be `(&'static str, <ValTy>, &'static str)`",
                                );
                            }
                            let entries = match parse_typed_kv_pair_entries(
                                &hdr.items,
                                "curry::rodata_table!",
                            ) {
                                Ok(e) => e,
                                Err(e) => return e,
                            };
                            return match emit_typed_kv_pair_table(
                                &hdr.vis,
                                &hdr.fn_name,
                                &elems[1],
                                &entries,
                            ) {
                                Ok(ts) => ts,
                                Err(e) => e,
                            };
                        }
                        _ => {}
                    }
                }
            }
        }
        return compile_error(
            "curry::rodata_table! type annotation must be `&'static str`, `(&'static str, <ValTy>)`, `(&'static str, &'static str)`, or `(&'static str, <ValTy>, &'static str)`",
        );
    }

    let Some(first) = hdr.items.first() else {
        return compile_error(
            "curry::rodata_table! requires at least one entry or an explicit `: <Type>` annotation",
        );
    };

    if first.len() == 1 {
        if let TokenTree::Literal(_) = &first[0] {
            let mut entries = Vec::with_capacity(hdr.items.len());
            for item in &hdr.items {
                if item.len() != 1 {
                    return compile_error("curry::rodata_table! expected string literal entry");
                }
                match parse_str_literal(&item[0]) {
                    Ok(s) => entries.push(s),
                    Err(e) => return e,
                }
            }
            return match emit_str_table(&hdr.vis, &hdr.fn_name, &entries) {
                Ok(ts) => ts,
                Err(e) => e,
            };
        }
        if let TokenTree::Group(g) = &first[0] {
            if g.delimiter() == Delimiter::Parenthesis {
                let first_elems = match split_comma_items(g.stream()) {
                    Ok(el) => el,
                    Err(e) => return e,
                };
                match first_elems.len() {
                    2 => {
                        if first_elems[1].len() == 1 {
                            if matches!(&first_elems[1][0], TokenTree::Ident(_)) {
                                let mut entries = Vec::with_capacity(hdr.items.len());
                                for item in &hdr.items {
                                    let elems = match parse_tuple_elems(item, 2) {
                                        Ok(el) => el,
                                        Err(e) => return e,
                                    };
                                    if elems[0].len() != 1 || elems[1].len() != 1 {
                                        return compile_error(
                                            "curry::rodata_table! expected `(\"key\", bool)` entry",
                                        );
                                    }
                                    let k = match parse_str_literal(&elems[0][0]) {
                                        Ok(s) => s,
                                        Err(e) => return e,
                                    };
                                    let b = match parse_bool_literal(&elems[1][0]) {
                                        Ok(v) => v,
                                        Err(e) => return e,
                                    };
                                    entries.push((k, b));
                                }
                                return match emit_bool_kv_table(&hdr.vis, &hdr.fn_name, &entries) {
                                    Ok(ts) => ts,
                                    Err(e) => e,
                                };
                            }
                            if matches!(&first_elems[1][0], TokenTree::Literal(_)) {
                                let mut entries = Vec::with_capacity(hdr.items.len());
                                for item in &hdr.items {
                                    let elems = match parse_tuple_elems(item, 2) {
                                        Ok(el) => el,
                                        Err(e) => return e,
                                    };
                                    if elems[0].len() != 1 || elems[1].len() != 1 {
                                        return compile_error(
                                            "curry::rodata_table! expected `(\"a\", \"b\")` entry",
                                        );
                                    }
                                    let a = match parse_str_literal(&elems[0][0]) {
                                        Ok(s) => s,
                                        Err(e) => return e,
                                    };
                                    let b = match parse_str_literal(&elems[1][0]) {
                                        Ok(s) => s,
                                        Err(e) => return e,
                                    };
                                    entries.push((a, b));
                                }
                                return match emit_str_pair_table(&hdr.vis, &hdr.fn_name, &entries) {
                                    Ok(ts) => ts,
                                    Err(e) => e,
                                };
                            }
                        }
                    }
                    3 => {
                        let mut entries = Vec::with_capacity(hdr.items.len());
                        for item in &hdr.items {
                            let elems = match parse_tuple_elems(item, 3) {
                                Ok(el) => el,
                                Err(e) => return e,
                            };
                            if elems[0].len() != 1 || elems[1].len() != 1 || elems[2].len() != 1 {
                                return compile_error(
                                    "curry::rodata_table! expected `(\"key\", bool, \"exported\")` entry",
                                );
                            }
                            let k = match parse_str_literal(&elems[0][0]) {
                                Ok(s) => s,
                                Err(e) => return e,
                            };
                            let b = match parse_bool_literal(&elems[1][0]) {
                                Ok(v) => v,
                                Err(e) => return e,
                            };
                            let v = match parse_str_literal(&elems[2][0]) {
                                Ok(s) => s,
                                Err(e) => return e,
                            };
                            entries.push((k, b, v));
                        }
                        return match emit_bool_kv_pair_table(&hdr.vis, &hdr.fn_name, &entries) {
                            Ok(ts) => ts,
                            Err(e) => e,
                        };
                    }
                    _ => {}
                }
            }
        }
    }

    compile_error(
        "curry::rodata_table! entries must be `\"str\"`, `(\"str\", bool)`, `(\"str\", \"str\")`, or `(\"str\", bool, \"str\")`",
    )
}
