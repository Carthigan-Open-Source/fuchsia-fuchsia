// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementations of `#[curry::main]` and `#[curry::component_main]`.

use proc_macro::{Delimiter, TokenStream, TokenTree};

use crate::tokens::{compile_error, parse_optional_mode};

#[derive(Clone, Copy, PartialEq, Eq)]
enum MainMode {
    /// Standalone `#[curry::main]` taking `()`.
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
    ///   `vx_component::client` and `vx_std::process::exit`.
    /// - Under `#[cfg(not(curry_fls_entry))]`: emits the legacy bootstrap-channel
    ///   `pub fn __vx_component_main(bootstrap: ::vx_component::__vx::ZxHandle) -> !`.
    VxComponentSafeEntry,
    /// `#[vx_component::main(startup)]` unconditionally emitting the zero-`unsafe`,
    /// zero-argument runtime-backed `pub fn __vx_component_main() -> !` without a
    /// `#[cfg(curry_fls_entry)]` gate.
    VxComponentStartup,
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
    is_unsafe: bool,
}

/// Emit a block expression evaluating `call` and converting its return value
/// (`()` or `Result<(), E>`, including through type aliases) into an `i32`
/// exit code (`0` for `()` / `Ok(())`, `1` for `Err(_)`) via a private local
/// `Termination` trait, avoiding syntactic `Result` token scanning and needing
/// no dependencies beyond `core`.
fn report_exit_code(call: &str) -> String {
    format!(
        "{{\n        \
             trait __CurryTermination {{ fn report(self) -> i32; }}\n        \
             impl __CurryTermination for () {{ #[inline(always)] fn report(self) -> i32 {{ 0 }} }}\n        \
             impl<E> __CurryTermination for ::core::result::Result<(), E> {{\n            \
                 #[inline(always)]\n            \
                 fn report(self) -> i32 {{\n                \
                     match self {{\n                    \
                         ::core::result::Result::Ok(()) => 0,\n                    \
                         ::core::result::Result::Err(_) => 1,\n                \
                     }}\n            \
                 }}\n        \
             }}\n        \
             __CurryTermination::report({call})\n    \
         }}"
    )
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

    // Check whether the optional return type is `-> !` before `where` or `{`.
    let mut returns_never = false;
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
            }
        }
    }

    Ok(FnSigInfo { name, param_count, first_param_type_ident, returns_never, is_unsafe })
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
        } else {
            let code = report_exit_code(&call);
            if let Some(exit) = exit_fn {
                format!(
                    "let __curry_exit: i64 = ({code}) as i64;\n    unsafe {{ {exit}(__curry_exit) }}"
                )
            } else {
                format!("let _ = {code};\n    loop {{}}")
            }
        }
    };

    let generated = match mode {
        MainMode::VxComponent => {
            let safe_exit = "::vx_component::__vx::exit";
            let finish_safe = |args: &str| -> String {
                let call = call_expr(args);
                if info.returns_never {
                    call
                } else {
                    let code = report_exit_code(&call);
                    format!(
                        "let __curry_exit: i64 = ({code}) as i64;\n    {safe_exit}(__curry_exit)"
                    )
                }
            };
            let body = match info.param_count {
                0 => finish_safe(""),
                1 => match info.first_param_type_ident.as_deref() {
                    Some("IncomingSvc") => {
                        let tail = finish_safe("svc");
                        format!(
                            "let svc = match ::vx_component::client::__vx::take_incoming_svc(bootstrap) {{\n        \
                                 ::core::result::Result::Ok(v) => v,\n        \
                                 ::core::result::Result::Err(_) => {safe_exit}(1),\n    \
                             }};\n    \
                             {tail}"
                        )
                    }
                    Some("ComponentContext") => {
                        let tail = finish_safe("ctx");
                        format!(
                            "let ctx = match ::vx_component::client::__vx::take_component_context(bootstrap) {{\n        \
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
            } else {
                let code = report_exit_code(&call);
                format!("let __curry_exit: i64 = ({code}) as i64;\n    {safe_exit}(__curry_exit)")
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
        MainMode::VxComponentSafeEntry | MainMode::VxComponentStartup => {
            if info.is_unsafe {
                return compile_error("#[vx_component::main] cannot be applied to an `unsafe fn`");
            }
            let fn_name = &info.name;
            let startup_exit_fn = "::vx_std::process::exit";
            let startup_exit_code =
                |arg: &str| -> String { report_exit_code(&format!("{fn_name}({arg})")) };
            let startup_body = match info.param_count {
                0 => {
                    if info.returns_never {
                        format!("{fn_name}()")
                    } else {
                        let eval = startup_exit_code("");
                        format!(
                            "let __curry_exit: i32 = {eval};\n    {startup_exit_fn}(__curry_exit)"
                        )
                    }
                }
                1 => match info.first_param_type_ident.as_deref() {
                    Some("IncomingSvc") => {
                        if info.returns_never {
                            format!(
                                "match ::vx_component::client::IncomingSvc::from_fls() {{\n        \
                                     ::core::result::Result::Ok(svc) => {fn_name}(svc),\n        \
                                     ::core::result::Result::Err(_) => {startup_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = startup_exit_code("svc");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component::client::IncomingSvc::from_fls() {{\n        \
                                     ::core::result::Result::Ok(svc) => {eval},\n        \
                                     ::core::result::Result::Err(_) => 1,\n    \
                                 }};\n    \
                                 {startup_exit_fn}(__curry_exit)"
                            )
                        }
                    }
                    Some("ComponentContext") => {
                        if info.returns_never {
                            format!(
                                "match ::vx_component::client::ComponentContext::from_fls() {{\n        \
                                     ::core::result::Result::Ok(ctx) => {fn_name}(ctx),\n        \
                                     ::core::result::Result::Err(_) => {startup_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = startup_exit_code("ctx");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component::client::ComponentContext::from_fls() {{\n        \
                                     ::core::result::Result::Ok(ctx) => {eval},\n        \
                                     ::core::result::Result::Err(_) => 1,\n    \
                                 }};\n    \
                                 {startup_exit_fn}(__curry_exit)"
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
                                     ::core::option::Option::None => {startup_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = startup_exit_code("dir");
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
                                 {startup_exit_fn}(__curry_exit)"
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

            if mode == MainMode::VxComponentStartup {
                format!(
                    "#[doc(hidden)]\n\
                     #[inline(never)]\n\
                     pub fn __vx_component_main() -> ! {{\n    \
                         {startup_body}\n\
                     }}\n"
                )
            } else {
                let exit_fn = "::vx_component::__vx::exit";
                let safe_exit_code = |arg: &str| -> String {
                    format!("({}) as i64", report_exit_code(&format!("{fn_name}({arg})")))
                };
                let legacy_body = match info.param_count {
                    0 => {
                        if info.returns_never {
                            format!("{fn_name}()")
                        } else {
                            let eval = safe_exit_code("");
                            format!("let __curry_exit: i64 = {eval};\n    {exit_fn}(__curry_exit)")
                        }
                    }
                    1 => match info.first_param_type_ident.as_deref() {
                        Some("IncomingSvc") => {
                            if info.returns_never {
                                format!(
                                    "match ::vx_component::client::__vx::take_incoming_svc(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(svc) => {fn_name}(svc),\n        \
                                         ::core::result::Result::Err(_) => {exit_fn}(1),\n    \
                                     }}"
                                )
                            } else {
                                let eval = safe_exit_code("svc");
                                format!(
                                    "let __curry_exit: i64 = match ::vx_component::client::__vx::take_incoming_svc(bootstrap) {{\n        \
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
                                    "match ::vx_component::client::__vx::take_component_context(bootstrap) {{\n        \
                                         ::core::result::Result::Ok(ctx) => {fn_name}(ctx),\n        \
                                         ::core::result::Result::Err(_) => {exit_fn}(1),\n    \
                                     }}"
                                )
                            } else {
                                let eval = safe_exit_code("ctx");
                                format!(
                                    "let __curry_exit: i64 = match ::vx_component::client::__vx::take_component_context(bootstrap) {{\n        \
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
                         {startup_body}\n\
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
                    return compile_error(
                        "#[curry::main] with a directory parameter does not initialize vx_runtime startup handles; use `#[vx_component::main(startup)]` (or `#[curry::main(bootstrap)]` for the raw bootstrap handle)",
                    );
                }
                _ => {
                    return compile_error(
                        "#[curry::main] expects 0 parameters `fn main()`; use `#[curry::main(bootstrap)]` for `(bootstrap)` or `#[curry::main(bare)]` for `(bootstrap, vdso_base)`",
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
        MainMode::VxComponentStartup => {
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

pub(crate) fn expand_main_attr(attr: TokenStream, item: TokenStream) -> TokenStream {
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

pub(crate) fn expand_component_main_attr(attr: TokenStream, item: TokenStream) -> TokenStream {
    let mode = match parse_optional_mode(attr) {
        Ok(None) => MainMode::VxComponentSafeEntry,
        Ok(Some(m)) if m == "safe_entry" => MainMode::VxComponentSafeEntry,
        Ok(Some(m)) if m == "startup" => MainMode::VxComponentStartup,
        Ok(Some(m)) if m == "inline_entry" => MainMode::VxComponent,
        Ok(Some(m)) if m == "bootstrap" => MainMode::VxComponentBootstrap,
        Ok(Some(_)) | Err(_) => {
            return compile_error(
                "expected #[vx_component::main], #[vx_component::main(startup)], #[vx_component::main(inline_entry)], #[vx_component::main(safe_entry)], or #[vx_component::main(bootstrap)]",
            );
        }
    };
    expand_main(mode, item)
}
