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

/// Return `true` iff an outer attribute's `[...]` token stream is `repr(...)`
/// containing `transparent`.
fn attr_has_repr_transparent(attr_group: &Group) -> bool {
    let inner: Vec<TokenTree> = attr_group.stream().into_iter().collect();
    if inner.len() != 2 {
        return false;
    }
    let TokenTree::Ident(attr_name) = &inner[0] else {
        return false;
    };
    if attr_name.to_string() != "repr" {
        return false;
    }
    let TokenTree::Group(repr_args) = &inner[1] else {
        return false;
    };
    if repr_args.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let arg_tokens: Vec<TokenTree> = repr_args.stream().into_iter().collect();
    let mut k = 0usize;
    while k < arg_tokens.len() {
        if let TokenTree::Ident(id) = &arg_tokens[k] {
            if id.to_string() == "transparent" {
                return true;
            }
        }
        while k < arg_tokens.len() {
            if let TokenTree::Punct(p) = &arg_tokens[k] {
                if p.as_char() == ',' {
                    k += 1;
                    break;
                }
            }
            k += 1;
        }
    }
    false
}

/// Return `true` iff an outer attribute's `[...]` token stream is `repr(...)`
/// containing `C` or `transparent` (or, for `enum` items, an explicit integer
/// representation such as `u8`, `u32`, `i32`, etc.).
fn attr_has_valid_abi_repr(attr_group: &Group, is_enum: bool) -> bool {
    let inner: Vec<TokenTree> = attr_group.stream().into_iter().collect();
    if inner.len() != 2 {
        return false;
    }
    let TokenTree::Ident(attr_name) = &inner[0] else {
        return false;
    };
    if attr_name.to_string() != "repr" {
        return false;
    }
    let TokenTree::Group(repr_args) = &inner[1] else {
        return false;
    };
    if repr_args.delimiter() != Delimiter::Parenthesis {
        return false;
    }
    let arg_tokens: Vec<TokenTree> = repr_args.stream().into_iter().collect();
    let mut k = 0usize;
    while k < arg_tokens.len() {
        if let TokenTree::Ident(id) = &arg_tokens[k] {
            let s = id.to_string();
            if s == "C" || s == "transparent" {
                return true;
            }
            if is_enum
                && matches!(
                    s.as_str(),
                    "u8" | "u16"
                        | "u32"
                        | "u64"
                        | "u128"
                        | "usize"
                        | "i8"
                        | "i16"
                        | "i32"
                        | "i64"
                        | "i128"
                        | "isize"
                )
            {
                return true;
            }
        }
        // Advance to the next top-level `,` in `#[repr(...)]`.
        while k < arg_tokens.len() {
            if let TokenTree::Punct(p) = &arg_tokens[k] {
                if p.as_char() == ',' {
                    k += 1;
                    break;
                }
            }
            k += 1;
        }
    }
    false
}

#[derive(Default)]
struct OpaqueOptions {
    generic: bool,
    manual_drop: bool,
    drop_hook: Option<Vec<TokenTree>>,
    align: Option<usize>,
}

/// Parse optional comma-separated `#[curry::opaque(...)]` arguments:
/// - `generic`
/// - `manual_drop`
/// - `drop = <path>`
/// - `align = <N>` where `N` is a power of two in `{1, 2, 4, 8, 16}` (defaults to `8`)
fn parse_opaque_options(attr: TokenStream) -> Result<OpaqueOptions, TokenStream> {
    let tokens: Vec<TokenTree> = attr.into_iter().collect();
    let mut opts = OpaqueOptions::default();
    let mut pos = 0usize;

    while pos < tokens.len() {
        let TokenTree::Ident(key) = &tokens[pos] else {
            return Err(compile_error(
                "#[curry::opaque] expected optional `generic`, `manual_drop`, `drop = <path>`, or `align = <N>`",
            ));
        };
        let key_str = key.to_string();
        pos += 1;

        match key_str.as_str() {
            "generic" => {
                if opts.generic {
                    return Err(compile_error("#[curry::opaque] duplicate `generic` option"));
                }
                opts.generic = true;
            }
            "manual_drop" => {
                if opts.manual_drop {
                    return Err(compile_error("#[curry::opaque] duplicate `manual_drop` option"));
                }
                opts.manual_drop = true;
            }
            "drop" => {
                if opts.drop_hook.is_some() {
                    return Err(compile_error("#[curry::opaque] duplicate `drop = ...` option"));
                }
                let Some(TokenTree::Punct(eq)) = tokens.get(pos) else {
                    return Err(compile_error(
                        "#[curry::opaque] expected `=` after `drop` (e.g. `drop = Self::on_drop`)",
                    ));
                };
                if eq.as_char() != '=' {
                    return Err(compile_error(
                        "#[curry::opaque] expected `=` after `drop` (e.g. `drop = Self::on_drop`)",
                    ));
                }
                pos += 1;
                let start = pos;
                while pos < tokens.len() {
                    if let TokenTree::Punct(p) = &tokens[pos] {
                        if p.as_char() == ',' {
                            break;
                        }
                    }
                    pos += 1;
                }
                if pos == start {
                    return Err(compile_error(
                        "#[curry::opaque] expected hook path after `drop =`",
                    ));
                }
                opts.drop_hook = Some(tokens[start..pos].to_vec());
            }
            "align" => {
                if opts.align.is_some() {
                    return Err(compile_error("#[curry::opaque] duplicate `align = ...` option"));
                }
                let Some(TokenTree::Punct(eq)) = tokens.get(pos) else {
                    return Err(compile_error(
                        "#[curry::opaque] expected `=` after `align` (e.g. `align = 8`)",
                    ));
                };
                if eq.as_char() != '=' {
                    return Err(compile_error(
                        "#[curry::opaque] expected `=` after `align` (e.g. `align = 8`)",
                    ));
                }
                pos += 1;
                let start = pos;
                while pos < tokens.len() {
                    if let TokenTree::Punct(p) = &tokens[pos] {
                        if p.as_char() == ',' {
                            break;
                        }
                    }
                    pos += 1;
                }
                let align_tokens = &tokens[start..pos];
                let [TokenTree::Literal(lit)] = align_tokens else {
                    return Err(compile_error(
                        "#[curry::opaque] expected integer literal in {1, 2, 4, 8, 16} after `align =`",
                    ));
                };
                let lit_str = lit.to_string();
                let n = match lit_str.as_str() {
                    "1" => 1,
                    "2" => 2,
                    "4" => 4,
                    "8" => 8,
                    "16" => 16,
                    _ => {
                        if !lit_str.is_empty() && lit_str.chars().all(|c| c.is_ascii_digit()) {
                            return Err(compile_error(&format!(
                                "#[curry::opaque] invalid `align = {lit_str}`: alignment must be a canonical power of two in {{1, 2, 4, 8, 16}}"
                            )));
                        }
                        return Err(compile_error(
                            "#[curry::opaque] expected integer literal in {1, 2, 4, 8, 16} after `align =`",
                        ));
                    }
                };
                opts.align = Some(n);
            }
            _ => {
                return Err(compile_error(
                    "#[curry::opaque] expected optional `generic`, `manual_drop`, `drop = <path>`, or `align = <N>`",
                ));
            }
        }

        if pos < tokens.len() {
            match &tokens[pos] {
                TokenTree::Punct(p) if p.as_char() == ',' => {
                    pos += 1;
                }
                _ => {
                    return Err(compile_error("#[curry::opaque] expected `,` between options"));
                }
            }
        }
    }

    if opts.manual_drop && opts.drop_hook.is_some() {
        return Err(compile_error(
            "#[curry::opaque] cannot combine `manual_drop` with `drop = ...`",
        ));
    }
    if opts.generic && opts.drop_hook.is_some() {
        return Err(compile_error("#[curry::opaque] cannot combine `generic` with `drop = ...`"));
    }

    Ok(opts)
}

enum GenericParamKind {
    Lifetime,
    Type { name: String, has_bounds: bool },
    Const { ty_str: String },
}

struct ItemGenerics {
    has_type_or_const: bool,
    /// Generic parameter declarations for `impl<...>` (with top-level `= default`
    /// clauses stripped so inherent `impl` blocks compile for defaulted params).
    impl_params: Vec<TokenTree>,
    /// Bare generic arguments (`'a, T, N`) for `TypeName<...>`.
    type_args: Vec<TokenTree>,
    /// Declared lifetime parameter names (without leading `'`), e.g. `["a", "b"]`.
    lifetime_names: Vec<String>,
    /// Declared type generic parameter names, e.g. `["T", "U"]`.
    type_param_names: Vec<String>,
    /// Declared const generic parameter names, e.g. `["N", "MAX_SLOTS"]`.
    const_param_names: Vec<String>,
    /// Ordered generic parameters matching declaration order (supports interleaved
    /// const and type parameters like `<const N: usize, S = ()>`).
    ordered_params: Vec<GenericParamKind>,
}

impl ItemGenerics {
    fn empty() -> Self {
        Self {
            has_type_or_const: false,
            impl_params: Vec::new(),
            type_args: Vec::new(),
            lifetime_names: Vec::new(),
            type_param_names: Vec::new(),
            const_param_names: Vec::new(),
            ordered_params: Vec::new(),
        }
    }
}

/// Split a `<...>` generic parameter list into `impl<...>` parameter declarations
/// (stripping top-level `= <default>` clauses), bare `Type<...>` arguments, and
/// declared lifetime names.
fn parse_item_generics(generic_inner: &[TokenTree]) -> ItemGenerics {
    if generic_inner.is_empty() {
        return ItemGenerics::empty();
    }

    // Split `generic_inner` on top-level commas (outside nested `<...>`).
    let mut params: Vec<&[TokenTree]> = Vec::new();
    let mut start = 0usize;
    let mut angle_depth = 0usize;
    let mut prev_punct: Option<char> = None;
    for (idx, tok) in generic_inner.iter().enumerate() {
        match tok {
            TokenTree::Punct(p) => {
                let ch = p.as_char();
                if ch == '<' {
                    angle_depth += 1;
                } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                    angle_depth = angle_depth.saturating_sub(1);
                } else if ch == ',' && angle_depth == 0 {
                    params.push(&generic_inner[start..idx]);
                    start = idx + 1;
                }
                prev_punct = Some(ch);
            }
            _ => {
                prev_punct = None;
            }
        }
    }
    if start < generic_inner.len() {
        params.push(&generic_inner[start..]);
    }

    let mut impl_params: Vec<TokenTree> = Vec::new();
    let mut type_args: Vec<TokenTree> = Vec::new();
    let mut lifetime_names: Vec<String> = Vec::new();
    let mut type_param_names: Vec<String> = Vec::new();
    let mut const_param_names: Vec<String> = Vec::new();
    let mut ordered_params: Vec<GenericParamKind> = Vec::new();
    let mut has_type_or_const = false;

    for param in params {
        if param.is_empty() {
            continue;
        }

        // Skip leading outer attributes `#[...]` on this parameter when locating its name.
        let mut p_idx = 0usize;
        while p_idx + 1 < param.len() {
            if let (TokenTree::Punct(hash), TokenTree::Group(g)) =
                (&param[p_idx], &param[p_idx + 1])
            {
                if hash.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                    p_idx += 2;
                    continue;
                }
            }
            break;
        }

        // Strip any top-level `= <default>` suffix for `impl<...>`.
        let mut decl_end = param.len();
        let mut d = 0usize;
        let mut prev_p: Option<char> = None;
        for (idx, tok) in param.iter().enumerate().skip(p_idx) {
            match tok {
                TokenTree::Punct(p) => {
                    let ch = p.as_char();
                    if ch == '<' {
                        d += 1;
                    } else if ch == '>' && prev_p != Some('-') && prev_p != Some('=') {
                        d = d.saturating_sub(1);
                    } else if ch == '=' && d == 0 {
                        decl_end = idx;
                        break;
                    }
                    prev_p = Some(ch);
                }
                _ => {
                    prev_p = None;
                }
            }
        }

        if !impl_params.is_empty() {
            impl_params.push(TokenTree::Punct(Punct::new(',', Spacing::Alone)));
        }
        impl_params.extend(param[..decl_end].iter().cloned());

        if !type_args.is_empty() {
            type_args.push(TokenTree::Punct(Punct::new(',', Spacing::Alone)));
        }

        match param.get(p_idx) {
            // Lifetime parameter `'a` (with optional bounds `'a: 'b + 'c`).
            Some(TokenTree::Punct(apos)) if apos.as_char() == '\'' => {
                if let Some(TokenTree::Ident(id)) = param.get(p_idx + 1) {
                    lifetime_names.push(id.to_string());
                    type_args.push(param[p_idx].clone());
                    type_args.push(param[p_idx + 1].clone());
                    ordered_params.push(GenericParamKind::Lifetime);
                } else {
                    has_type_or_const = true;
                }
            }
            // Const generic parameter `const N: usize [= default]`.
            Some(TokenTree::Ident(id)) if id.to_string() == "const" => {
                has_type_or_const = true;
                if let Some(name_tok) = param.get(p_idx + 1) {
                    if let TokenTree::Ident(cname) = name_tok {
                        const_param_names.push(cname.to_string());
                    }
                    type_args.push(name_tok.clone());
                }
                let ty_str = if matches!(param.get(p_idx + 2), Some(TokenTree::Punct(p)) if p.as_char() == ':')
                    && p_idx + 3 < decl_end
                {
                    param[p_idx + 3..decl_end]
                        .iter()
                        .map(|t| t.to_string())
                        .collect::<Vec<_>>()
                        .join("")
                } else {
                    String::new()
                };
                ordered_params.push(GenericParamKind::Const { ty_str });
            }
            // Type generic parameter `T[: Bounds] [= default]`.
            Some(TokenTree::Ident(id)) => {
                has_type_or_const = true;
                let name = id.to_string();
                let bound_slice = &param[p_idx + 1..decl_end];
                let has_bounds = match bound_slice {
                    [] => false,
                    [TokenTree::Punct(c), TokenTree::Punct(q), TokenTree::Ident(sz)]
                        if c.as_char() == ':'
                            && q.as_char() == '?'
                            && sz.to_string() == "Sized" =>
                    {
                        false
                    }
                    _ => true,
                };
                type_param_names.push(name.clone());
                type_args.push(param[p_idx].clone());
                ordered_params.push(GenericParamKind::Type { name, has_bounds });
            }
            _ => {
                has_type_or_const = true;
            }
        }
    }

    ItemGenerics {
        has_type_or_const,
        impl_params,
        type_args,
        lifetime_names,
        type_param_names,
        const_param_names,
        ordered_params,
    }
}

/// Return `true` iff any standalone identifier token in `tokens` (recursing into nested
/// delimiter groups, ignoring lifetime `'ident` tokens and path segments immediately
/// preceded by `::` such as `m::T`) appears in `names`.
fn tokens_mention_any_ident(tokens: &[TokenTree], names: &[String]) -> bool {
    if names.is_empty() {
        return false;
    }
    let mut i = 0usize;
    let mut prev_was_double_colon = false;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Punct(p1) if p1.as_char() == ':' => {
                if let Some(TokenTree::Punct(p2)) = tokens.get(i + 1) {
                    if p2.as_char() == ':' {
                        prev_was_double_colon = true;
                        i += 2;
                        continue;
                    }
                }
                prev_was_double_colon = false;
            }
            TokenTree::Punct(apos) if apos.as_char() == '\'' => {
                // Skip lifetime `'a` so `'T` (if ever written) is not confused with type `T`.
                prev_was_double_colon = false;
                if matches!(tokens.get(i + 1), Some(TokenTree::Ident(_))) {
                    i += 2;
                    continue;
                }
            }
            TokenTree::Ident(id) => {
                if !prev_was_double_colon {
                    let s = id.to_string();
                    if names.iter().any(|n| n == &s) {
                        return true;
                    }
                }
                prev_was_double_colon = false;
            }
            TokenTree::Group(g) => {
                prev_was_double_colon = false;
                let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                if tokens_mention_any_ident(&inner, names) {
                    return true;
                }
            }
            _ => {
                prev_was_double_colon = false;
            }
        }
        i += 1;
    }
    false
}

/// Return `true` iff `ty_tokens` mentions any type or const generic parameter.
fn field_mentions_type_or_const_generic(ty_tokens: &[TokenTree], generics: &ItemGenerics) -> bool {
    tokens_mention_any_ident(ty_tokens, &generics.type_param_names)
        || tokens_mention_any_ident(ty_tokens, &generics.const_param_names)
}

/// Replace any `Self` identifier in `tokens` (recursing into nested groups) with
/// `replacement` so field types referencing `Self` (e.g. `*const Self`) compile
/// inside free `const _: ()` assertions.
fn replace_self_ident(tokens: &[TokenTree], replacement: &[TokenTree]) -> Vec<TokenTree> {
    let mut out = Vec::with_capacity(tokens.len());
    for tok in tokens {
        match tok {
            TokenTree::Ident(id) if id.to_string() == "Self" => {
                out.extend(replacement.iter().cloned());
            }
            TokenTree::Group(g) => {
                let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                let rewritten = replace_self_ident(&inner, replacement);
                out.push(TokenTree::Group(Group::new(
                    g.delimiter(),
                    rewritten.into_iter().collect(),
                )));
            }
            other => out.push(other.clone()),
        }
    }
    out
}

/// Return `true` iff `ty_tokens` is a single generic type path ending in `target_name<...>`
/// (e.g. `PhantomData<T>`, `::core::marker::PhantomData<T>`, `NonNull<T>`, `core::ptr::NonNull<T>`).
fn is_single_generic_path_type(ty_tokens: &[TokenTree], target_name: &str) -> bool {
    let mut i = 0usize;
    if ty_tokens.is_empty() {
        return false;
    }
    // Optional leading `::`.
    if i + 1 < ty_tokens.len() {
        if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (&ty_tokens[i], &ty_tokens[i + 1]) {
            if p1.as_char() == ':' && p2.as_char() == ':' {
                i += 2;
            }
        }
    }
    let mut last_ident: String;
    loop {
        match ty_tokens.get(i) {
            Some(TokenTree::Ident(id)) => {
                last_ident = id.to_string();
                i += 1;
            }
            _ => return false,
        }
        if i + 1 < ty_tokens.len() {
            if let (TokenTree::Punct(p1), TokenTree::Punct(p2)) = (&ty_tokens[i], &ty_tokens[i + 1])
            {
                if p1.as_char() == ':' && p2.as_char() == ':' {
                    i += 2;
                    continue;
                }
            }
        }
        break;
    }
    if last_ident != target_name {
        return false;
    }
    // Must be followed by `<...>` spanning the entire remainder of the field type.
    let Some(TokenTree::Punct(lt)) = ty_tokens.get(i) else {
        return false;
    };
    if lt.as_char() != '<' {
        return false;
    }
    let mut depth = 0usize;
    let mut prev_punct: Option<char> = None;
    while i < ty_tokens.len() {
        if let TokenTree::Punct(p) = &ty_tokens[i] {
            let ch = p.as_char();
            if ch == '<' {
                depth += 1;
            } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1 == ty_tokens.len();
                }
            }
            prev_punct = Some(ch);
        } else {
            prev_punct = None;
        }
        i += 1;
    }
    false
}

/// Return `true` iff `ty_tokens` is a `PhantomData<...>` type path
/// (`PhantomData<T>`, `core::marker::PhantomData<T>`, `::core::marker::PhantomData<T>`, etc.).
///
/// Note: `#[curry::stable(handle_leaf)]` ALSO emits a compile-time
/// `::core::marker::PhantomData<_>` type-identity check on every field matched
/// here so type-alias shadowing (`type PhantomData<T> = u64;`) is mechanically rejected.
fn is_phantom_data_type(ty_tokens: &[TokenTree]) -> bool {
    is_single_generic_path_type(ty_tokens, "PhantomData")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayoutIndependentKind {
    BuiltinRefOrPtr,
    PhantomData,
    NonNull,
}

/// Classify a field type whose alignment is independent of any type parameter it mentions:
/// built-in `&`/`&mut`/`*const`/`*mut` (unshadowable), `PhantomData<...>`, or `NonNull<...>`.
///
/// Note: every field matched as `PhantomData` or `NonNull` ALSO receives a compile-time
/// type-identity check against `::core::marker::PhantomData<_>` / `::core::ptr::NonNull<_>`
/// so local type-alias shadowing (`type NonNull<T> = T;`) is mechanically rejected.
fn classify_layout_independent_field_type(
    ty_tokens: &[TokenTree],
) -> Option<LayoutIndependentKind> {
    match ty_tokens.first() {
        Some(TokenTree::Punct(p)) if p.as_char() == '&' || p.as_char() == '*' => {
            Some(LayoutIndependentKind::BuiltinRefOrPtr)
        }
        _ if is_phantom_data_type(ty_tokens) => Some(LayoutIndependentKind::PhantomData),
        _ if is_single_generic_path_type(ty_tokens, "NonNull") => {
            Some(LayoutIndependentKind::NonNull)
        }
        _ => None,
    }
}

/// Build a concrete probe type `ItemName<...>` whose `::core::mem::align_of` can be
/// checked at compile time for `#[curry::opaque]`, together with any field indices
/// whose `PhantomData`/`NonNull` identity must be verified against `::core`:
/// - Non-generic items: `ItemName`
/// - Lifetime-only generic items (structs and enums): `ItemName<'static, ...>`
/// - Const-generic-only items (with empty `where` clause and primitive integer/bool const
///   params, e.g. `StrBuf<const N: usize>`): substitutes `0` / `false` (arrays `[T; N]`
///   preserve `align_of::<T>()` for all `N`).
/// - Type-generic structs (empty `where` clause) whose type params are unbounded (or `?Sized`)
///   and appear ONLY in layout-independent positions (`PhantomData`, `NonNull`, `*const`/`*mut`,
///   `&`/`&mut`, e.g. `Box<T>`, `Vec<T>`): substitutes `()`.
/// - Returns `None` when alignment genuinely depends on a generic type parameter `T`, when
///   any `where` clause / trait bound is present on type/const generics, or when non-primitive
///   const parameters prevent constructing a concrete probe type at definition site.
fn build_opaque_align_probe_type(
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    is_enum: bool,
    parsed_fields: &[ParsedOpaqueField],
) -> Option<(TokenStream, Vec<(usize, LayoutIndependentKind)>)> {
    if !generics.has_type_or_const {
        let ty_src = if generics.lifetime_names.is_empty() {
            item_name.to_string()
        } else {
            let statics = vec!["'static"; generics.lifetime_names.len()].join(", ");
            format!("{item_name}<{statics}>")
        };
        return ty_src.parse().ok().map(|ts| (ts, Vec::new()));
    }

    if !where_tokens.is_empty() || generics.ordered_params.is_empty() {
        return None;
    }

    let mut probe_args: Vec<&'static str> = Vec::with_capacity(generics.ordered_params.len());
    let mut identity_checks: Vec<(usize, LayoutIndependentKind)> = Vec::new();
    for param in &generics.ordered_params {
        match param {
            GenericParamKind::Lifetime => probe_args.push("'static"),
            GenericParamKind::Const { ty_str } => match ty_str.as_str() {
                "usize" | "isize" | "u8" | "u16" | "u32" | "u64" | "u128" | "i8" | "i16"
                | "i32" | "i64" | "i128" => probe_args.push("0"),
                "bool" => probe_args.push("false"),
                _ => return None,
            },
            GenericParamKind::Type { name, has_bounds } => {
                if is_enum || *has_bounds {
                    return None;
                }
                let single = [name.clone()];
                for (f_idx, f) in parsed_fields.iter().enumerate() {
                    if !tokens_mention_any_ident(&f.ty_tokens, &single) {
                        continue;
                    }
                    let Some(kind) = classify_layout_independent_field_type(&f.ty_tokens) else {
                        return None;
                    };
                    if matches!(
                        kind,
                        LayoutIndependentKind::PhantomData | LayoutIndependentKind::NonNull
                    ) && !identity_checks.iter().any(|(idx, _)| *idx == f_idx)
                    {
                        identity_checks.push((f_idx, kind));
                    }
                }
                probe_args.push("()");
            }
        }
    }

    format!("{item_name}<{}>", probe_args.join(", ")).parse().ok().map(|ts| (ts, identity_checks))
}

/// Emit a zero-`unsafe` compile-time type-identity check verifying that every
/// `PhantomData<...>` / `NonNull<...>` field relied upon by the generic alignment
/// probe genuinely resolves to `::core::marker::PhantomData<_>` / `::core::ptr::NonNull<_>`
/// (rejecting local type-alias shadowing such as `type NonNull<T> = T;`).
fn emit_opaque_layout_identity_checks(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    self_type_tokens: &[TokenTree],
    parsed_fields: &[ParsedOpaqueField],
    identity_checks: &[(usize, LayoutIndependentKind)],
) {
    if identity_checks.is_empty() {
        return;
    }

    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }

    let has_phantom = identity_checks.iter().any(|(_, k)| *k == LayoutIndependentKind::PhantomData);
    let has_non_null = identity_checks.iter().any(|(_, k)| *k == LayoutIndependentKind::NonNull);

    let mut const_body = TokenStream::new();
    if has_phantom {
        const_body.extend(
            "#[allow(dead_code)] fn _curry_assert_opaque_phantom_data<__CurryT: ?Sized>(_: ::core::marker::PhantomData<__CurryT>) {}"
                .parse::<TokenStream>()
                .expect("valid opaque phantom assert helper"),
        );
    }
    if has_non_null {
        const_body.extend(
            "#[allow(dead_code)] fn _curry_assert_opaque_non_null<__CurryT: ?Sized>(_: ::core::ptr::NonNull<__CurryT>) {}"
                .parse::<TokenStream>()
                .expect("valid opaque non_null assert helper"),
        );
    }

    const_body.extend(
        "#[allow(dead_code, unused_qualifications)] fn _curry_check_opaque_layout_identities"
            .parse::<TokenStream>()
            .expect("valid layout identity fn"),
    );
    if !generics.impl_params.is_empty() {
        const_body.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        const_body.extend(generics.impl_params.iter().cloned());
        const_body.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }

    let mut fn_params: TokenStream = "_self: &".parse().expect("valid self ref param");
    fn_params.extend(self_type_tokens.iter().cloned());
    for (idx, (f_idx, _)) in identity_checks.iter().enumerate() {
        let field = &parsed_fields[*f_idx];
        fn_params.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        for cfg in &field.cfg_attrs {
            fn_params.extend(cfg.iter().cloned());
        }
        let param_prefix: TokenStream = format!("_f{idx}: ").parse().expect("valid param");
        fn_params.extend(param_prefix);
        fn_params.extend(replace_self_ident(&field.ty_tokens, self_type_tokens));
    }
    const_body
        .extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Parenthesis, fn_params))));
    const_body.extend(build_where_clause_with_extra_predicates(where_tokens, &[]));

    let mut fn_body = TokenStream::new();
    for (idx, (f_idx, kind)) in identity_checks.iter().enumerate() {
        let field = &parsed_fields[*f_idx];
        for cfg in &field.cfg_attrs {
            fn_body.extend(cfg.iter().cloned());
        }
        let helper = match kind {
            LayoutIndependentKind::PhantomData => "_curry_assert_opaque_phantom_data",
            LayoutIndependentKind::NonNull => "_curry_assert_opaque_non_null",
            LayoutIndependentKind::BuiltinRefOrPtr => continue,
        };
        let call: TokenStream = format!("{helper}(_f{idx});").parse().expect("valid identity call");
        fn_body.extend(call);
    }
    const_body.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, fn_body))));

    out.extend("const _: () = ".parse::<TokenStream>().unwrap());
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, const_body))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
}

/// Emit `const _: () = { ::core::assert!(::core::mem::align_of::<TY>() == EXPECTED, MSG); };`.
fn emit_opaque_align_assert(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    ty_tokens: TokenStream,
    expected_align: usize,
    explicit_align: bool,
    item_name: &str,
) {
    let msg = if explicit_align {
        format!(
            "#[curry::opaque(align = {expected_align})] type `{item_name}` alignment does not match declared `align = {expected_align}` (`align_of::<{item_name}>() == {expected_align}`)"
        )
    } else {
        format!(
            "#[curry::opaque] type `{item_name}` must have default 8-byte alignment (`align_of == 8`, matching `*Abi`); add `#[repr(C, align(8))]` for smaller structs that may grow pointer/u64 fields, or annotate `#[curry::opaque(align = N)]` when intentionally non-8-byte aligned"
        )
    };
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    let mut assert_args = TokenStream::new();
    assert_args.extend("::core::mem::align_of::<".parse::<TokenStream>().unwrap());
    assert_args.extend(ty_tokens);
    assert_args.extend(format!(">() == {expected_align}, {msg:?}").parse::<TokenStream>().unwrap());

    let mut body = TokenStream::new();
    body.extend("::core::assert!".parse::<TokenStream>().unwrap());
    body.extend(core::iter::once(TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        assert_args,
    ))));
    body.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));

    out.extend("const _: () = ".parse::<TokenStream>().unwrap());
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, body))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
}

/// Parse `<...>` generics, optional `where ...` clause, and (for structs) the
/// index & kind (`is_tuple`) of the field group immediately after `struct Name`
/// or `enum Name`.
fn parse_item_generics_and_where(
    tokens: &[TokenTree],
    start_idx: usize,
    is_enum: bool,
    macro_name: &str,
) -> Result<(ItemGenerics, Option<(usize, bool)>, Vec<TokenTree>), TokenStream> {
    let mut j = start_idx;
    let mut generics = ItemGenerics::empty();
    if let Some(TokenTree::Punct(p)) = tokens.get(j) {
        if p.as_char() == '<' {
            let gen_start = j + 1;
            let mut depth = 0usize;
            let mut prev_punct: Option<char> = None;
            let mut end_gt = None;
            while j < tokens.len() {
                if let TokenTree::Punct(p2) = &tokens[j] {
                    let ch = p2.as_char();
                    if ch == '<' {
                        depth += 1;
                    } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            end_gt = Some(j);
                            j += 1;
                            break;
                        }
                    }
                    prev_punct = Some(ch);
                } else {
                    prev_punct = None;
                }
                j += 1;
            }
            let Some(gt_idx) = end_gt else {
                return Err(compile_error(&format!(
                    "{macro_name} unterminated `<...>` generic parameter list"
                )));
            };
            generics = parse_item_generics(&tokens[gen_start..gt_idx]);
        }
    }

    let mut fields_idx: Option<(usize, bool)> = None;
    let mut where_tokens: Vec<TokenTree> = Vec::new();
    match tokens.get(j) {
        Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => {
            fields_idx = Some((j, false));
        }
        Some(TokenTree::Group(g)) if !is_enum && g.delimiter() == Delimiter::Parenthesis => {
            fields_idx = Some((j, true));
            if let Some(TokenTree::Ident(id)) = tokens.get(j + 1) {
                if id.to_string() == "where" {
                    let mut k = j + 1;
                    while k < tokens.len() {
                        if let TokenTree::Punct(p) = &tokens[k] {
                            if p.as_char() == ';' {
                                break;
                            }
                        }
                        where_tokens.push(tokens[k].clone());
                        k += 1;
                    }
                }
            }
        }
        Some(TokenTree::Ident(id)) if id.to_string() == "where" => {
            let mut k = j;
            while k < tokens.len() {
                match &tokens[k] {
                    TokenTree::Group(g) if g.delimiter() == Delimiter::Brace => {
                        fields_idx = Some((k, false));
                        break;
                    }
                    TokenTree::Punct(p) if p.as_char() == ';' => break,
                    other => where_tokens.push(other.clone()),
                }
                k += 1;
            }
        }
        _ => {}
    }

    Ok((generics, fields_idx, where_tokens))
}

/// Extract item-level `#[cfg(...)]` outer attributes from the leading attribute
/// prefix `tokens[..attr_end]`.
fn extract_item_cfg_attrs(tokens: &[TokenTree], attr_end: usize) -> Vec<Vec<TokenTree>> {
    let mut cfgs = Vec::new();
    let mut i = 0usize;
    while i + 1 < attr_end {
        if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[i], &tokens[i + 1]) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                if let Some(TokenTree::Ident(id)) = inner.first() {
                    if id.to_string() == "cfg" {
                        cfgs.push(vec![tokens[i].clone(), tokens[i + 1].clone()]);
                    }
                }
                i += 2;
                continue;
            }
        }
        break;
    }
    cfgs
}

/// Build a `where ...` clause combining `where_tokens` with extra `T: <bound>` predicates
/// for every type parameter listed in `extra_bounded_type_params`.
fn build_where_clause_with_extra_bounds(
    where_tokens: &[TokenTree],
    extra_bounded_type_params: &[String],
    bound_path: &str,
) -> TokenStream {
    let mut ts = TokenStream::new();
    if where_tokens.is_empty() && extra_bounded_type_params.is_empty() {
        return ts;
    }
    if where_tokens.is_empty() {
        ts.extend("where ".parse::<TokenStream>().expect("valid where"));
    } else {
        ts.extend(where_tokens.iter().cloned());
        if !extra_bounded_type_params.is_empty() {
            let needs_comma = !matches!(
                where_tokens.last(),
                Some(TokenTree::Punct(p)) if p.as_char() == ','
            );
            if needs_comma {
                ts.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
            }
        }
    }
    for (idx, param) in extra_bounded_type_params.iter().enumerate() {
        if idx > 0 {
            ts.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        }
        let pred: TokenStream =
            format!("{param}: {bound_path}").parse().expect("valid where predicate");
        ts.extend(pred);
    }
    ts
}

/// Build `impl[<impl_params>] <trait_prefix><item_name>[<type_args>] <where_tokens>`.
fn build_item_impl_header(
    generics: &ItemGenerics,
    trait_prefix: &str,
    item_name: &str,
    where_tokens: &[TokenTree],
) -> TokenStream {
    build_item_impl_header_with_extra_bounds(
        generics,
        trait_prefix,
        item_name,
        where_tokens,
        &[],
        "",
    )
}

/// Build `impl[<impl_params>] <trait_prefix><item_name>[<type_args>]` with `where_tokens`
/// augmented by `<T>: <bound_path>` for each `T` in `extra_bounded_type_params`.
fn build_item_impl_header_with_extra_bounds(
    generics: &ItemGenerics,
    trait_prefix: &str,
    item_name: &str,
    where_tokens: &[TokenTree],
    extra_bounded_type_params: &[String],
    bound_path: &str,
) -> TokenStream {
    let mut ts: TokenStream = "impl".parse().expect("valid impl");
    if !generics.impl_params.is_empty() {
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        ts.extend(generics.impl_params.iter().cloned());
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }
    if !trait_prefix.is_empty() {
        let prefix_ts: TokenStream = trait_prefix.parse().expect("valid impl trait prefix");
        ts.extend(prefix_ts);
    }
    let name_ts: TokenStream = item_name.parse().expect("valid item name");
    ts.extend(name_ts);
    if !generics.type_args.is_empty() {
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        ts.extend(generics.type_args.iter().cloned());
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }
    ts.extend(build_where_clause_with_extra_bounds(
        where_tokens,
        extra_bounded_type_params,
        bound_path,
    ));
    ts
}

/// Emit a compile-time `const _: () = assert!(!::core::mem::needs_drop::<TY>(), MSG);`
/// guarded by `item_cfgs` and `field_cfgs`.
fn emit_needs_drop_assert(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    field_cfgs: &[Vec<TokenTree>],
    ty_tokens: TokenStream,
    msg: &str,
) {
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    for cfg in field_cfgs {
        out.extend(cfg.iter().cloned());
    }
    let prefix: TokenStream = "const _: () = assert!".parse().expect("valid const assert");
    let mut assert_args: TokenStream =
        "!::core::mem::needs_drop::<".parse().expect("valid needs_drop prefix");
    assert_args.extend(ty_tokens);
    let tail: TokenStream = format!(">(), {msg:?}").parse().expect("valid needs_drop tail");
    assert_args.extend(tail);
    out.extend(prefix);
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Parenthesis, assert_args))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
}

enum AbiMarkerKind {
    Opaque,
    Stable { handle_leaf: bool },
}

/// Emit a zero-overhead `#[doc(hidden)]` inherent `impl` marking the item's
/// Curry ABI classification (`__CURRY_ABI_CLASS` plus `__CURRY_ABI_OPAQUE` or
/// `__CURRY_ABI_STABLE` / `__CURRY_ABI_HANDLE_LEAF`).
///
/// Emitting `__CURRY_ABI_CLASS` on both `#[curry::opaque]` and `#[curry::stable]`
/// guarantees zero runtime/code/layout overhead while making accidental dual
/// annotation (`#[curry::opaque]` + `#[curry::stable]` on the same type) an
/// automatic compile-time error.
fn emit_abi_marker(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    kind: AbiMarkerKind,
) {
    emit_abi_marker_with_extra_predicates(
        out,
        item_cfgs,
        item_name,
        generics,
        where_tokens,
        &[],
        kind,
    );
}

fn emit_abi_marker_with_extra_predicates(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    extra_predicates: &[TokenStream],
    kind: AbiMarkerKind,
) {
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    out.extend(build_item_impl_header_with_extra_predicates(
        generics,
        "",
        item_name,
        where_tokens,
        extra_predicates,
    ));
    let body_src = match kind {
        AbiMarkerKind::Opaque => {
            "{ #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_CLASS: &'static str = \"opaque\"; #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_OPAQUE: bool = true; }"
        }
        AbiMarkerKind::Stable { handle_leaf: false } => {
            "{ #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_CLASS: &'static str = \"stable\"; #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_STABLE: bool = true; #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_HANDLE_LEAF: bool = false; }"
        }
        AbiMarkerKind::Stable { handle_leaf: true } => {
            "{ #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_CLASS: &'static str = \"stable_handle_leaf\"; #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_STABLE: bool = true; #[doc(hidden)] #[allow(dead_code)] pub const __CURRY_ABI_HANDLE_LEAF: bool = true; }"
        }
    };
    let body: TokenStream = body_src.parse().expect("valid ABI marker impl body");
    out.extend(body);
}

struct ParsedOpaqueField {
    cfg_attrs: Vec<Vec<TokenTree>>,
    is_owned: bool,
    access_name: String,
    ty_tokens: Vec<TokenTree>,
}

/// Inspect and rewrite a struct's `{ ... }` or `( ... )` field list:
/// - Rejects unrestricted `pub` fields (private and `pub(...)` are allowed).
/// - Strips `#[owned]` and wraps those field types in `::core::mem::ManuallyDrop<T>`.
/// - Collects parsed field metadata for `const _` `!needs_drop` checks and
///   `sealed_drop()` generation.
fn parse_and_rewrite_opaque_fields(
    fields_group: &Group,
    is_tuple: bool,
) -> Result<(Group, Vec<ParsedOpaqueField>), TokenStream> {
    let tokens: Vec<TokenTree> = fields_group.stream().into_iter().collect();
    let mut out_tokens: Vec<TokenTree> = Vec::new();
    let mut parsed_fields: Vec<ParsedOpaqueField> = Vec::new();
    let mut pos = 0usize;
    let mut field_index = 0usize;

    while pos < tokens.len() {
        let mut is_owned = false;
        let mut cfg_attrs: Vec<Vec<TokenTree>> = Vec::new();
        let mut kept_attrs: Vec<TokenTree> = Vec::new();

        // Collect leading outer attributes `#[...]` on this field.
        while pos + 1 < tokens.len() {
            if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[pos], &tokens[pos + 1]) {
                if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                    let attr_inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    if let Some(TokenTree::Ident(id)) = attr_inner.first() {
                        let attr_name = id.to_string();
                        if attr_name == "owned" {
                            if attr_inner.len() != 1 {
                                return Err(compile_error(
                                    "#[curry::opaque] `#[owned]` field attribute takes no arguments",
                                ));
                            }
                            if is_owned {
                                return Err(compile_error(
                                    "#[curry::opaque] duplicate `#[owned]` attribute on field",
                                ));
                            }
                            is_owned = true;
                            pos += 2;
                            continue;
                        }
                        if attr_name == "cfg" {
                            cfg_attrs.push(vec![tokens[pos].clone(), tokens[pos + 1].clone()]);
                        }
                    }
                    kept_attrs.push(tokens[pos].clone());
                    kept_attrs.push(tokens[pos + 1].clone());
                    pos += 2;
                    continue;
                }
            }
            break;
        }

        if pos >= tokens.len() {
            break;
        }

        // Scan optional visibility (`pub` or `pub(...)`).
        let mut vis_tokens: Vec<TokenTree> = Vec::new();
        if let TokenTree::Ident(id) = &tokens[pos] {
            if id.to_string() == "pub" {
                let is_restricted = matches!(
                    tokens.get(pos + 1),
                    Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis
                );
                if !is_restricted {
                    return Err(compile_error(
                        "#[curry::opaque] struct must not declare unrestricted `pub` fields (use private or `pub(crate)` fields behind verified methods)",
                    ));
                }
                vis_tokens.push(tokens[pos].clone());
                vis_tokens.push(tokens[pos + 1].clone());
                pos += 2;
            }
        }

        // Field name (for braced structs) or tuple index.
        let mut name_and_colon: Vec<TokenTree> = Vec::new();
        let access_name = if is_tuple {
            field_index.to_string()
        } else {
            let Some(TokenTree::Ident(field_ident)) = tokens.get(pos) else {
                return Err(compile_error("#[curry::opaque] expected struct field name"));
            };
            let Some(TokenTree::Punct(colon)) = tokens.get(pos + 1) else {
                return Err(compile_error("#[curry::opaque] expected `:` after struct field name"));
            };
            if colon.as_char() != ':' {
                return Err(compile_error("#[curry::opaque] expected `:` after struct field name"));
            }
            let name = field_ident.to_string();
            name_and_colon.push(tokens[pos].clone());
            name_and_colon.push(tokens[pos + 1].clone());
            pos += 2;
            name
        };

        // Collect the field type tokens up to the next top-level `,`.
        let ty_start = pos;
        let mut angle_depth = 0usize;
        let mut prev_punct: Option<char> = None;
        let mut has_comma = false;
        while pos < tokens.len() {
            match &tokens[pos] {
                TokenTree::Punct(p) => {
                    let ch = p.as_char();
                    if ch == '<' {
                        angle_depth += 1;
                    } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                        angle_depth = angle_depth.saturating_sub(1);
                    } else if ch == ',' && angle_depth == 0 {
                        has_comma = true;
                        break;
                    }
                    prev_punct = Some(ch);
                }
                _ => {
                    prev_punct = None;
                }
            }
            pos += 1;
        }
        let ty_tokens = tokens[ty_start..pos].to_vec();
        if ty_tokens.is_empty() {
            return Err(compile_error("#[curry::opaque] expected field type"));
        }

        out_tokens.extend(kept_attrs);
        out_tokens.extend(vis_tokens);
        out_tokens.extend(name_and_colon);
        if is_owned {
            let open: TokenStream =
                "::core::mem::ManuallyDrop<".parse().expect("valid ManuallyDrop prefix");
            out_tokens.extend(open);
            out_tokens.extend(ty_tokens.iter().cloned());
            out_tokens.push(TokenTree::Punct(Punct::new('>', Spacing::Alone)));
        } else {
            out_tokens.extend(ty_tokens.iter().cloned());
        }

        if has_comma {
            out_tokens.push(tokens[pos].clone());
            pos += 1;
        }

        parsed_fields.push(ParsedOpaqueField { cfg_attrs, is_owned, access_name, ty_tokens });
        field_index += 1;
    }

    let rewritten = Group::new(fields_group.delimiter(), out_tokens.into_iter().collect());
    Ok((rewritten, parsed_fields))
}

/// Replace any lifetime token matching one of `param_names` with `'static`,
/// recursing into nested token groups (`(...)`, `[...]`, `{...}`) so
/// `const _: () = assert!(!::core::mem::needs_drop::<F>());` compiles for
/// lifetime-parameterized structs like `Executor<'a>`.
fn replace_lifetimes_with_static(tokens: &[TokenTree], param_names: &[String]) -> TokenStream {
    let mut out = TokenStream::new();
    let mut i = 0usize;
    while i < tokens.len() {
        match &tokens[i] {
            TokenTree::Punct(apos) if apos.as_char() == '\'' => {
                if let Some(TokenTree::Ident(id)) = tokens.get(i + 1) {
                    if param_names.iter().any(|p| p == &id.to_string()) {
                        let static_lt: TokenStream = "'static".parse().expect("valid 'static");
                        out.extend(static_lt);
                        i += 2;
                        continue;
                    }
                }
                out.extend(core::iter::once(tokens[i].clone()));
                i += 1;
            }
            TokenTree::Group(g) => {
                let inner: Vec<TokenTree> = g.stream().into_iter().collect();
                let rewritten = replace_lifetimes_with_static(&inner, param_names);
                out.extend(core::iter::once(TokenTree::Group(Group::new(
                    g.delimiter(),
                    rewritten,
                ))));
                i += 1;
            }
            other => {
                out.extend(core::iter::once(other.clone()));
                i += 1;
            }
        }
    }
    out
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
///     - Unless `#[curry::opaque(manual_drop)]` is set, auto-generates
///       `#[inline(never)] pub fn sealed_drop(&mut self)` (zero `unsafe`,
///       idempotent) that runs the optional pre-drop hook (`<path>(self);`) and
///       drops each `#[owned]` field in declaration order via
///       `let _ = ::core::mem::take(&mut *self.<field>);`.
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
    let opts = match parse_opaque_options(attr) {
        Ok(o) => o,
        Err(err) => return err,
    };
    let expected_align = opts.align.unwrap_or(8);

    let mut tokens: Vec<TokenTree> = item.into_iter().collect();
    let mut i = 0usize;
    let mut attr_groups: Vec<Group> = Vec::new();

    // Collect leading outer attributes `#[...]` (including doc comments and `#[repr(...)]`).
    while i + 1 < tokens.len() {
        if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[i], &tokens[i + 1]) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                attr_groups.push(g.clone());
                i += 2;
                continue;
            }
        }
        break;
    }
    let item_cfgs = extract_item_cfg_attrs(&tokens, i);

    // Skip optional visibility (`pub`, `pub(crate)`, `pub(super)`, `pub(in ...)`).
    if let Some(TokenTree::Ident(id)) = tokens.get(i) {
        if id.to_string() == "pub" {
            i += 1;
            if let Some(TokenTree::Group(g)) = tokens.get(i) {
                if g.delimiter() == Delimiter::Parenthesis {
                    i += 1;
                }
            }
        }
    }

    let is_enum = match tokens.get(i) {
        Some(TokenTree::Ident(id)) => match id.to_string().as_str() {
            "struct" => false,
            "enum" => true,
            _ => {
                return compile_error(
                    "#[curry::opaque] can only be applied to a `struct` or `enum` item",
                );
            }
        },
        _ => {
            return compile_error(
                "#[curry::opaque] can only be applied to a `struct` or `enum` item",
            );
        }
    };

    if is_enum && (opts.generic || opts.manual_drop || opts.drop_hook.is_some()) {
        return compile_error(
            "#[curry::opaque] `generic`, `manual_drop`, and `drop = ...` options are only supported on structs",
        );
    }

    if !attr_groups.iter().any(|g| attr_has_valid_abi_repr(g, is_enum)) {
        return compile_error(if is_enum {
            "#[curry::opaque] enum requires #[repr(C)], #[repr(transparent)], or an explicit integer #[repr(...)] placed after #[curry::opaque]"
        } else {
            "#[curry::opaque] struct requires #[repr(C)] or #[repr(transparent)] placed after #[curry::opaque]"
        });
    }

    let item_name = match tokens.get(i + 1) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        _ => {
            return compile_error(if is_enum {
                "#[curry::opaque] expected enum name after `enum`"
            } else {
                "#[curry::opaque] expected struct name after `struct`"
            });
        }
    };

    let (generics, fields_idx, where_tokens) =
        match parse_item_generics_and_where(&tokens, i + 2, is_enum, "#[curry::opaque]") {
            Ok(parsed) => parsed,
            Err(err) => return err,
        };

    if is_enum {
        let mut out: TokenStream = tokens.into_iter().collect();
        emit_abi_marker(
            &mut out,
            &item_cfgs,
            &item_name,
            &generics,
            &where_tokens,
            AbiMarkerKind::Opaque,
        );
        if let Some((probe_ty, _)) =
            build_opaque_align_probe_type(&item_name, &generics, &where_tokens, true, &[])
        {
            emit_opaque_align_assert(
                &mut out,
                &item_cfgs,
                probe_ty,
                expected_align,
                opts.align.is_some(),
                &item_name,
            );
        } else if let Some(n) = opts.align {
            return compile_error(&format!(
                "#[curry::opaque(align = {n})] cannot verify explicit alignment on generic enum `{item_name}` whose layout depends on generic type parameters, trait/`where` bounds, or non-primitive const parameters"
            ));
        }
        return out;
    }

    let is_generic = opts.generic || generics.has_type_or_const;
    let mut parsed_fields: Vec<ParsedOpaqueField> = Vec::new();

    if let Some((idx, is_tuple)) = fields_idx {
        let TokenTree::Group(orig_group) = &tokens[idx] else {
            unreachable!("fields_idx always points to a Group");
        };
        let (rewritten_group, fields) = match parse_and_rewrite_opaque_fields(orig_group, is_tuple)
        {
            Ok(res) => res,
            Err(err) => return err,
        };
        if is_generic && fields.iter().any(|f| f.is_owned) {
            return compile_error(
                "#[curry::opaque] `#[owned]` fields are not supported on type/const-generic structs",
            );
        }
        tokens[idx] = TokenTree::Group(rewritten_group);
        parsed_fields = fields;
    }

    let mut out: TokenStream = tokens.into_iter().collect();
    emit_abi_marker(
        &mut out,
        &item_cfgs,
        &item_name,
        &generics,
        &where_tokens,
        AbiMarkerKind::Opaque,
    );

    let self_type_tokens: Vec<TokenTree> = {
        let mut s = item_name.clone();
        if !generics.type_args.is_empty() {
            let args_str: TokenStream = generics.type_args.iter().cloned().collect();
            s.push('<');
            s.push_str(&args_str.to_string());
            s.push('>');
        }
        s.parse::<TokenStream>().expect("valid Self replacement").into_iter().collect()
    };

    if let Some((probe_ty, identity_checks)) =
        build_opaque_align_probe_type(&item_name, &generics, &where_tokens, false, &parsed_fields)
    {
        emit_opaque_layout_identity_checks(
            &mut out,
            &item_cfgs,
            &generics,
            &where_tokens,
            &self_type_tokens,
            &parsed_fields,
            &identity_checks,
        );
        emit_opaque_align_assert(
            &mut out,
            &item_cfgs,
            probe_ty,
            expected_align,
            opts.align.is_some(),
            &item_name,
        );
    } else if let Some(n) = opts.align {
        return compile_error(&format!(
            "#[curry::opaque(align = {n})] cannot verify explicit alignment on generic struct `{item_name}` whose layout depends on generic type parameters, trait/`where` bounds, or non-primitive const parameters"
        ));
    }

    // Emit compile-time `!needs_drop` assertions on every unmarked field whose type
    // does not reference type/const generic parameters (covering 100% of fields on
    // non-generic structs AND all concrete fields on generic structs so unmarked
    // RAII handles/aggregates can never slip into generic `#[curry::opaque]` structs).
    for field in &parsed_fields {
        if field.is_owned {
            continue;
        }
        if field_mentions_type_or_const_generic(&field.ty_tokens, &generics) {
            continue;
        }
        let ty_no_self = replace_self_ident(&field.ty_tokens, &self_type_tokens);
        let ty_static = replace_lifetimes_with_static(&ty_no_self, &generics.lifetime_names);
        let msg = format!(
            "#[curry::opaque] unmarked field `{item_name}::{}` needs Drop; mark it `#[owned]` so its drop glue is sealed in `sealed_drop()`",
            field.access_name
        );
        emit_needs_drop_assert(&mut out, &item_cfgs, &field.cfg_attrs, ty_static, &msg);
    }

    if is_generic {
        return out;
    }

    let has_owned = parsed_fields.iter().any(|f| f.is_owned);
    if !has_owned && opts.drop_hook.is_none() {
        return out;
    }

    // Generate `impl<...> Drop for Struct<...>`.
    for cfg in &item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    out.extend(build_item_impl_header(
        &generics,
        "::core::ops::Drop for ",
        &item_name,
        &where_tokens,
    ));
    let drop_body: TokenStream = "{ #[inline(always)] fn drop(&mut self) { self.sealed_drop(); } }"
        .parse()
        .expect("valid Drop impl body");
    out.extend(drop_body);

    // Unless `manual_drop`, auto-generate non-inlined `pub fn sealed_drop(&mut self)`.
    if !opts.manual_drop {
        for cfg in &item_cfgs {
            out.extend(cfg.iter().cloned());
        }
        out.extend(build_item_impl_header(&generics, "", &item_name, &where_tokens));
        let mut fn_body = TokenStream::new();
        if let Some(hook) = &opts.drop_hook {
            fn_body.extend(hook.iter().cloned());
            let call_self: TokenStream = "(self);".parse().expect("valid hook call");
            fn_body.extend(call_self);
        }
        for field in &parsed_fields {
            if !field.is_owned {
                continue;
            }
            for cfg in &field.cfg_attrs {
                fn_body.extend(cfg.iter().cloned());
            }
            let stmt: TokenStream =
                format!("let _ = ::core::mem::take(&mut *self.{});", field.access_name)
                    .parse()
                    .expect("valid take stmt");
            fn_body.extend(stmt);
        }
        let mut impl_items: TokenStream = "#[inline(never)] pub fn sealed_drop(&mut self)"
            .parse()
            .expect("valid sealed_drop sig");
        impl_items
            .extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, fn_body))));
        out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, impl_items))));
    }

    out
}

#[derive(Default)]
struct StableOptions {
    handle_leaf: bool,
    generic: bool,
}

/// Parse optional comma-separated `#[curry::stable(...)]` arguments:
/// - `handle_leaf`
/// - `generic`
fn parse_stable_options(attr: TokenStream) -> Result<StableOptions, TokenStream> {
    let tokens: Vec<TokenTree> = attr.into_iter().collect();
    let mut opts = StableOptions::default();
    let mut pos = 0usize;

    while pos < tokens.len() {
        let TokenTree::Ident(key) = &tokens[pos] else {
            return Err(compile_error(
                "#[curry::stable] expected optional `handle_leaf` or `generic`",
            ));
        };
        let key_str = key.to_string();
        pos += 1;

        match key_str.as_str() {
            "handle_leaf" => {
                if opts.handle_leaf {
                    return Err(compile_error("#[curry::stable] duplicate `handle_leaf` option"));
                }
                opts.handle_leaf = true;
            }
            "generic" => {
                if opts.generic {
                    return Err(compile_error("#[curry::stable] duplicate `generic` option"));
                }
                opts.generic = true;
            }
            _ => {
                return Err(compile_error(
                    "#[curry::stable] expected optional `handle_leaf` or `generic`",
                ));
            }
        }

        if pos < tokens.len() {
            match &tokens[pos] {
                TokenTree::Punct(p) if p.as_char() == ',' => {
                    pos += 1;
                }
                _ => {
                    return Err(compile_error("#[curry::stable] expected `,` between options"));
                }
            }
        }
    }

    Ok(opts)
}

struct ParsedStableField {
    cfg_attrs: Vec<Vec<TokenTree>>,
    access_name: String,
    ty_tokens: Vec<TokenTree>,
}

/// Inspect a `#[curry::stable]` struct's `{ ... }` or `( ... )` field list:
/// - Permits `pub`, `pub(...)`, and private fields (unlike `#[curry::opaque]`).
/// - Rejects `#[owned]` field attributes (which belong exclusively to `#[curry::opaque]`).
/// - Collects field `#[cfg(...)]` guards, names/indices, and types for
///   compile-time `!::core::mem::needs_drop::<F>()` assertions.
fn parse_stable_fields(
    fields_group: &Group,
    is_tuple: bool,
) -> Result<Vec<ParsedStableField>, TokenStream> {
    let tokens: Vec<TokenTree> = fields_group.stream().into_iter().collect();
    let mut parsed_fields: Vec<ParsedStableField> = Vec::new();
    let mut pos = 0usize;
    let mut field_index = 0usize;

    while pos < tokens.len() {
        let mut cfg_attrs: Vec<Vec<TokenTree>> = Vec::new();

        // Scan leading outer attributes `#[...]` on this field.
        while pos + 1 < tokens.len() {
            if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[pos], &tokens[pos + 1]) {
                if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                    let attr_inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    if let Some(TokenTree::Ident(id)) = attr_inner.first() {
                        let attr_name = id.to_string();
                        if attr_name == "owned" {
                            return Err(compile_error(
                                "#[curry::stable] does not support `#[owned]` fields (use `#[curry::opaque]` for stateful RAII aggregates or `#[curry::stable(handle_leaf)]` for single-word handle leaves)",
                            ));
                        }
                        if attr_name == "cfg" {
                            cfg_attrs.push(vec![tokens[pos].clone(), tokens[pos + 1].clone()]);
                        }
                    }
                    pos += 2;
                    continue;
                }
            }
            break;
        }

        if pos >= tokens.len() {
            break;
        }

        // Skip optional visibility (`pub` or `pub(...)`).
        if let TokenTree::Ident(id) = &tokens[pos] {
            if id.to_string() == "pub" {
                pos += 1;
                if let Some(TokenTree::Group(g)) = tokens.get(pos) {
                    if g.delimiter() == Delimiter::Parenthesis {
                        pos += 1;
                    }
                }
            }
        }

        // Field name (for braced structs) or tuple index.
        let access_name = if is_tuple {
            field_index.to_string()
        } else {
            let Some(TokenTree::Ident(field_ident)) = tokens.get(pos) else {
                return Err(compile_error("#[curry::stable] expected struct field name"));
            };
            let Some(TokenTree::Punct(colon)) = tokens.get(pos + 1) else {
                return Err(compile_error("#[curry::stable] expected `:` after struct field name"));
            };
            if colon.as_char() != ':' {
                return Err(compile_error("#[curry::stable] expected `:` after struct field name"));
            }
            let name = field_ident.to_string();
            pos += 2;
            name
        };

        // Collect the field type tokens up to the next top-level `,`.
        let ty_start = pos;
        let mut angle_depth = 0usize;
        let mut prev_punct: Option<char> = None;
        let mut has_comma = false;
        while pos < tokens.len() {
            match &tokens[pos] {
                TokenTree::Punct(p) => {
                    let ch = p.as_char();
                    if ch == '<' {
                        angle_depth += 1;
                    } else if ch == '>' && prev_punct != Some('-') && prev_punct != Some('=') {
                        angle_depth = angle_depth.saturating_sub(1);
                    } else if ch == ',' && angle_depth == 0 {
                        has_comma = true;
                        break;
                    }
                    prev_punct = Some(ch);
                }
                _ => {
                    prev_punct = None;
                }
            }
            pos += 1;
        }
        let ty_tokens = tokens[ty_start..pos].to_vec();
        if ty_tokens.is_empty() {
            return Err(compile_error("#[curry::stable] expected field type"));
        }
        if has_comma {
            pos += 1;
        }

        parsed_fields.push(ParsedStableField { cfg_attrs, access_name, ty_tokens });
        field_index += 1;
    }

    Ok(parsed_fields)
}

/// Parse every variant's payload fields inside a `#[curry::stable]` enum's `{ ... }` body
/// so recursive `::curry_abi::StableAbi` and `!::core::mem::needs_drop` checks cover
/// data-carrying enums (tuple variants, struct variants, and `#[cfg(...)]`-guarded variants).
fn parse_stable_enum_variant_fields(
    body_group: &Group,
) -> Result<Vec<ParsedStableField>, TokenStream> {
    let tokens: Vec<TokenTree> = body_group.stream().into_iter().collect();
    let mut parsed_fields: Vec<ParsedStableField> = Vec::new();
    let mut pos = 0usize;

    while pos < tokens.len() {
        let mut variant_cfgs: Vec<Vec<TokenTree>> = Vec::new();
        while pos + 1 < tokens.len() {
            if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[pos], &tokens[pos + 1]) {
                if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                    let attr_inner: Vec<TokenTree> = g.stream().into_iter().collect();
                    if let Some(TokenTree::Ident(id)) = attr_inner.first() {
                        if id.to_string() == "cfg" {
                            variant_cfgs.push(vec![tokens[pos].clone(), tokens[pos + 1].clone()]);
                        }
                    }
                    pos += 2;
                    continue;
                }
            }
            break;
        }
        if pos >= tokens.len() {
            break;
        }

        let TokenTree::Ident(variant_ident) = &tokens[pos] else {
            return Err(compile_error("#[curry::stable] expected enum variant name"));
        };
        let variant_name = variant_ident.to_string();
        pos += 1;

        match tokens.get(pos) {
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Parenthesis => {
                let fields = parse_stable_fields(g, true)?;
                for mut f in fields {
                    let mut combined_cfgs = variant_cfgs.clone();
                    combined_cfgs.extend(f.cfg_attrs);
                    f.cfg_attrs = combined_cfgs;
                    f.access_name = format!("{variant_name}::{}", f.access_name);
                    parsed_fields.push(f);
                }
                pos += 1;
            }
            Some(TokenTree::Group(g)) if g.delimiter() == Delimiter::Brace => {
                let fields = parse_stable_fields(g, false)?;
                for mut f in fields {
                    let mut combined_cfgs = variant_cfgs.clone();
                    combined_cfgs.extend(f.cfg_attrs);
                    f.cfg_attrs = combined_cfgs;
                    f.access_name = format!("{variant_name}::{}", f.access_name);
                    parsed_fields.push(f);
                }
                pos += 1;
            }
            _ => {}
        }

        // Skip optional `= <discriminant>` up to the next top-level `,`.
        while pos < tokens.len() {
            if let TokenTree::Punct(p) = &tokens[pos] {
                if p.as_char() == ',' {
                    pos += 1;
                    break;
                }
            }
            pos += 1;
        }
    }

    Ok(parsed_fields)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum StableItemKind {
    Struct,
    Enum,
    Union,
}

/// Emit `const _: () = { ::core::assert!(::core::mem::size_of::<TY>() == 4 && ::core::mem::align_of::<TY>() == 4, MSG); };`.
fn emit_handle_leaf_size_align_assert(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    ty_tokens: TokenStream,
    msg: &str,
) {
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    let mut assert_args = TokenStream::new();
    assert_args.extend("::core::mem::size_of::<".parse::<TokenStream>().unwrap());
    assert_args.extend(ty_tokens.clone());
    assert_args.extend(">() == 4 && ::core::mem::align_of::<".parse::<TokenStream>().unwrap());
    assert_args.extend(ty_tokens);
    assert_args.extend(format!(">() == 4, {msg:?}").parse::<TokenStream>().unwrap());

    let mut body = TokenStream::new();
    body.extend("::core::assert!".parse::<TokenStream>().unwrap());
    body.extend(core::iter::once(TokenTree::Group(Group::new(
        Delimiter::Parenthesis,
        assert_args,
    ))));
    body.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));

    out.extend("const _: () = ".parse::<TokenStream>().unwrap());
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, body))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
}

/// Build a `where ...` clause combining `where_tokens` with extra raw predicate token streams
/// (e.g. `ManuallyDrop<T>: ::curry_abi::StableAbi`).
fn build_where_clause_with_extra_predicates(
    where_tokens: &[TokenTree],
    extra_predicates: &[TokenStream],
) -> TokenStream {
    let mut ts = TokenStream::new();
    if where_tokens.is_empty() && extra_predicates.is_empty() {
        return ts;
    }
    if where_tokens.is_empty() {
        ts.extend("where ".parse::<TokenStream>().expect("valid where"));
    } else {
        ts.extend(where_tokens.iter().cloned());
        if !extra_predicates.is_empty() {
            let needs_comma = !matches!(
                where_tokens.last(),
                Some(TokenTree::Punct(p)) if p.as_char() == ','
            );
            if needs_comma {
                ts.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
            }
        }
    }
    for (idx, pred) in extra_predicates.iter().enumerate() {
        if idx > 0 {
            ts.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        }
        ts.extend(pred.clone());
    }
    ts
}

/// Build `impl[<impl_params>] <trait_prefix><item_name>[<type_args>]` with `where_tokens`
/// augmented by `extra_predicates`.
fn build_item_impl_header_with_extra_predicates(
    generics: &ItemGenerics,
    trait_prefix: &str,
    item_name: &str,
    where_tokens: &[TokenTree],
    extra_predicates: &[TokenStream],
) -> TokenStream {
    let mut ts: TokenStream = "impl".parse().expect("valid impl");
    if !generics.impl_params.is_empty() {
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        ts.extend(generics.impl_params.iter().cloned());
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }
    if !trait_prefix.is_empty() {
        let prefix_ts: TokenStream = trait_prefix.parse().expect("valid impl trait prefix");
        ts.extend(prefix_ts);
    }
    let name_ts: TokenStream = item_name.parse().expect("valid item name");
    ts.extend(name_ts);
    if !generics.type_args.is_empty() {
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        ts.extend(generics.type_args.iter().cloned());
        ts.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }
    ts.extend(build_where_clause_with_extra_predicates(where_tokens, extra_predicates));
    ts
}

/// Emit `impl ::curry_abi::StableLayout` + `impl ::curry_abi::StableAbi` for a non-`handle_leaf`
/// `#[curry::stable]` item, bounded by `<FieldTy>: ::curry_abi::StableAbi` on each generic field.
fn emit_stable_value_trait_impls(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    field_stable_predicates: &[TokenStream],
) {
    for (trait_prefix, seal_name) in [
        ("::curry_abi::StableLayout for ", "__CURRY_STABLE_LAYOUT_SEAL"),
        ("::curry_abi::StableAbi for ", "__CURRY_STABLE_ABI_SEAL"),
    ] {
        for cfg in item_cfgs {
            out.extend(cfg.iter().cloned());
        }
        out.extend(build_item_impl_header_with_extra_predicates(
            generics,
            trait_prefix,
            item_name,
            where_tokens,
            field_stable_predicates,
        ));
        let body: TokenStream = format!(
            "{{ #[doc(hidden)] const {seal_name}: ::curry_abi::__PrivateSeal = ::curry_abi::__PrivateSeal::__NEW; }}"
        )
        .parse()
        .expect("valid StableAbi trait impl body");
        out.extend(body);
    }
}

/// Emit `impl ::curry_abi::StableLayout`, `impl ::curry_abi::HandleLeaf`, and
/// `impl ::curry_abi::HandleLeafInner` (propagating `<Inner as HandleLeafInner>::__CurryNiche`)
/// for a `#[curry::stable(handle_leaf)]` struct (deliberately NOT `StableAbi`!).
fn emit_handle_leaf_trait_impls(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    inner_ty_tokens: &[TokenTree],
) {
    for (trait_prefix, seal_name) in [
        ("::curry_abi::StableLayout for ", "__CURRY_STABLE_LAYOUT_SEAL"),
        ("::curry_abi::HandleLeaf for ", "__CURRY_HANDLE_LEAF_SEAL"),
    ] {
        for cfg in item_cfgs {
            out.extend(cfg.iter().cloned());
        }
        out.extend(build_item_impl_header(generics, trait_prefix, item_name, where_tokens));
        let body: TokenStream = format!(
            "{{ #[doc(hidden)] const {seal_name}: ::curry_abi::__PrivateSeal = ::curry_abi::__PrivateSeal::__NEW; }}"
        )
        .parse()
        .expect("valid HandleLeaf trait impl body");
        out.extend(body);
    }

    // Emit `impl HandleLeafInner` propagating `__CurryNiche` from the single transparent
    // inner field (`Handle(NonZeroU32)` -> `__NicheYes`, `NullableHandle(Option<Handle>)` -> `__NicheNo`,
    // rejecting double-wrapped `Option<NullableHandle>` without needing `trivial_bounds`).
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    out.extend(build_item_impl_header(
        generics,
        "::curry_abi::HandleLeafInner for ",
        item_name,
        where_tokens,
    ));
    let mut inner_impl_body: TokenStream =
        "#[doc(hidden)] type __CurryNiche = <".parse().expect("valid niche assoc prefix");
    inner_impl_body.extend(inner_ty_tokens.iter().cloned());
    inner_impl_body.extend(
        " as ::curry_abi::HandleLeafInner>::__CurryNiche; #[doc(hidden)] const __CURRY_HANDLE_LEAF_INNER_SEAL: ::curry_abi::__PrivateSeal = ::curry_abi::__PrivateSeal::__NEW;"
            .parse::<TokenStream>()
            .expect("valid HandleLeafInner impl tail"),
    );
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, inner_impl_body))));
}

/// Emit the `pin-project` `MustNotImplDrop` coherence check (100% `#![forbid(unsafe_code)]`-safe)
/// rejecting any explicit `impl Drop for ItemName<...>` on BOTH generic and non-generic
/// non-`handle_leaf` `#[curry::stable]` items at compile time.
fn emit_must_not_impl_drop_check(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    item_name: &str,
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    extra_predicates: &[TokenStream],
) {
    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }
    let mut body: TokenStream =
        "#[allow(dead_code)] trait __CurryMustNotImplDrop {} #[allow(drop_bounds)] impl<__CurryDropCheckT: ?Sized + ::core::ops::Drop> __CurryMustNotImplDrop for __CurryDropCheckT {}"
            .parse()
            .expect("valid MustNotImplDrop helper");
    body.extend(build_item_impl_header_with_extra_predicates(
        generics,
        "__CurryMustNotImplDrop for ",
        item_name,
        where_tokens,
        extra_predicates,
    ));
    body.extend("{}".parse::<TokenStream>().unwrap());

    out.extend("const _: () = ".parse::<TokenStream>().unwrap());
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, body))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
}

/// Append `extra_predicates` onto the item's own `where` clause in `tokens` (before `{`
/// for braced structs/enums/unions, or before `;` for tuple structs) so non-`StableAbi`
/// instantiations such as `Pair<Option<u64>>` or `Pair<Channel>` are ill-formed at every
/// use site, not only inside `StableAbi` trait checks.
fn append_predicates_to_item_where(
    tokens: &mut Vec<TokenTree>,
    fields_idx: Option<(usize, bool)>,
    where_tokens: &[TokenTree],
    extra_predicates: &[TokenStream],
) {
    if extra_predicates.is_empty() {
        return;
    }
    let Some((idx, is_tuple)) = fields_idx else {
        return;
    };
    let insert_pos = if is_tuple {
        match tokens
            .iter()
            .enumerate()
            .skip(idx + 1)
            .find(|(_, t)| matches!(t, TokenTree::Punct(p) if p.as_char() == ';'))
        {
            Some((semi_idx, _)) => semi_idx,
            None => tokens.len(),
        }
    } else {
        idx
    };

    let mut suffix = TokenStream::new();
    if where_tokens.is_empty() {
        suffix.extend("where ".parse::<TokenStream>().expect("valid where"));
    } else {
        let needs_comma = !matches!(
            where_tokens.last(),
            Some(TokenTree::Punct(p)) if p.as_char() == ','
        );
        if needs_comma {
            suffix.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        }
    }
    for (p_idx, pred) in extra_predicates.iter().enumerate() {
        if p_idx > 0 {
            suffix.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        }
        suffix.extend(pred.clone());
    }
    let suffix_vec: Vec<TokenTree> = suffix.into_iter().collect();
    tokens.splice(insert_pos..insert_pos, suffix_vec);
}

/// Emit a definition-site compile-time check verifying recursive `::curry_abi::StableAbi`
/// (or `::curry_abi::HandleLeafInner` + `::core::marker::PhantomData` identity for `handle_leaf`)
/// on every field of a `#[curry::stable]` struct, enum, or union (including generic items).
fn emit_stable_field_trait_checks(
    out: &mut TokenStream,
    item_cfgs: &[Vec<TokenTree>],
    generics: &ItemGenerics,
    where_tokens: &[TokenTree],
    bounded_type_params: &[String],
    self_type_tokens: &[TokenTree],
    regular_fields: &[&ParsedStableField],
    handle_leaf_inner: Option<&ParsedStableField>,
    phantom_fields: &[&ParsedStableField],
) {
    if regular_fields.is_empty() && handle_leaf_inner.is_none() && phantom_fields.is_empty() {
        return;
    }

    for cfg in item_cfgs {
        out.extend(cfg.iter().cloned());
    }

    let mut const_body = TokenStream::new();
    if !regular_fields.is_empty() {
        const_body.extend(
            "#[allow(dead_code)] fn _curry_assert_stable_abi<__CurryField: ::curry_abi::StableAbi>() {}"
                .parse::<TokenStream>()
                .expect("valid stable assert helper"),
        );
    }
    if handle_leaf_inner.is_some() {
        const_body.extend(
            "#[allow(dead_code)] fn _curry_assert_handle_leaf_inner<__CurryInner: ::curry_abi::HandleLeafInner>() {}"
                .parse::<TokenStream>()
                .expect("valid handle_leaf_inner assert helper"),
        );
    }
    if !phantom_fields.is_empty() {
        const_body.extend(
            "#[allow(dead_code)] fn _curry_assert_phantom_data<__CurryT: ?Sized>(_: ::core::marker::PhantomData<__CurryT>) {}"
                .parse::<TokenStream>()
                .expect("valid phantom assert helper"),
        );
    }

    // Build `#[allow(dead_code, unused_qualifications)] fn _curry_check_fields<...>(...) where ... { ... }`.
    const_body.extend(
        "#[allow(dead_code, unused_qualifications)] fn _curry_check_fields"
            .parse::<TokenStream>()
            .expect("valid check fn"),
    );
    if !generics.impl_params.is_empty() {
        const_body.extend(core::iter::once(TokenTree::Punct(Punct::new('<', Spacing::Alone))));
        const_body.extend(generics.impl_params.iter().cloned());
        const_body.extend(core::iter::once(TokenTree::Punct(Punct::new('>', Spacing::Alone))));
    }

    // Pass `_self: &ItemName<...>` so Rust automatically supplies all implied well-formedness
    // bounds of the item (such as `T: 'a` on `Unowned<'a, T> { marker: PhantomData<&'a T> }`),
    // followed by PhantomData fields as zero-unsafe value parameters so `_curry_assert_phantom_data`
    // rejects any type-alias shadowing (`type PhantomData<T> = u64;`) at compile time.
    let mut fn_params: TokenStream = "_self: &".parse().expect("valid self ref param");
    fn_params.extend(self_type_tokens.iter().cloned());
    for (idx, pf) in phantom_fields.iter().enumerate() {
        fn_params.extend(core::iter::once(TokenTree::Punct(Punct::new(',', Spacing::Alone))));
        for cfg in &pf.cfg_attrs {
            fn_params.extend(cfg.iter().cloned());
        }
        let param_prefix: TokenStream = format!("_p{idx}: ").parse().expect("valid param");
        fn_params.extend(param_prefix);
        fn_params.extend(replace_self_ident(&pf.ty_tokens, self_type_tokens));
    }
    const_body
        .extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Parenthesis, fn_params))));
    const_body.extend(build_where_clause_with_extra_bounds(
        where_tokens,
        bounded_type_params,
        "::curry_abi::StableAbi",
    ));

    let mut fn_body = TokenStream::new();
    for field in regular_fields {
        for cfg in &field.cfg_attrs {
            fn_body.extend(cfg.iter().cloned());
        }
        fn_body.extend("_curry_assert_stable_abi::<".parse::<TokenStream>().unwrap());
        fn_body.extend(replace_self_ident(&field.ty_tokens, self_type_tokens));
        fn_body.extend(">();".parse::<TokenStream>().unwrap());
    }
    if let Some(inner) = handle_leaf_inner {
        fn_body.extend("_curry_assert_handle_leaf_inner::<".parse::<TokenStream>().unwrap());
        fn_body.extend(replace_self_ident(&inner.ty_tokens, self_type_tokens));
        fn_body.extend(">();".parse::<TokenStream>().unwrap());
    }
    for (idx, pf) in phantom_fields.iter().enumerate() {
        for cfg in &pf.cfg_attrs {
            fn_body.extend(cfg.iter().cloned());
        }
        let call: TokenStream =
            format!("_curry_assert_phantom_data(_p{idx});").parse().expect("valid phantom call");
        fn_body.extend(call);
    }
    const_body.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, fn_body))));

    out.extend("const _: () = ".parse::<TokenStream>().unwrap());
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, const_body))));
    out.extend(core::iter::once(TokenTree::Punct(Punct::new(';', Spacing::Alone))));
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
    let opts = match parse_stable_options(attr) {
        Ok(o) => o,
        Err(err) => return err,
    };

    let tokens: Vec<TokenTree> = item.into_iter().collect();
    let mut i = 0usize;
    let mut attr_groups: Vec<Group> = Vec::new();

    // Collect leading outer attributes `#[...]` (including doc comments, `#[derive(...)]`, and `#[repr(...)]`).
    while i + 1 < tokens.len() {
        if let (TokenTree::Punct(p), TokenTree::Group(g)) = (&tokens[i], &tokens[i + 1]) {
            if p.as_char() == '#' && g.delimiter() == Delimiter::Bracket {
                attr_groups.push(g.clone());
                i += 2;
                continue;
            }
        }
        break;
    }
    let item_cfgs = extract_item_cfg_attrs(&tokens, i);

    // Skip optional visibility (`pub`, `pub(crate)`, `pub(super)`, `pub(in ...)`).
    if let Some(TokenTree::Ident(id)) = tokens.get(i) {
        if id.to_string() == "pub" {
            i += 1;
            if let Some(TokenTree::Group(g)) = tokens.get(i) {
                if g.delimiter() == Delimiter::Parenthesis {
                    i += 1;
                }
            }
        }
    }

    let item_kind = match tokens.get(i) {
        Some(TokenTree::Ident(id)) => match id.to_string().as_str() {
            "struct" => StableItemKind::Struct,
            "enum" => StableItemKind::Enum,
            "union" => StableItemKind::Union,
            _ => {
                return compile_error(
                    "#[curry::stable] can only be applied to a `struct`, `enum`, or `union` item",
                );
            }
        },
        _ => {
            return compile_error(
                "#[curry::stable] can only be applied to a `struct`, `enum`, or `union` item",
            );
        }
    };
    let is_enum = item_kind == StableItemKind::Enum;

    if opts.handle_leaf {
        if item_kind != StableItemKind::Struct {
            return compile_error("#[curry::stable(handle_leaf)] is only supported on structs");
        }
        if !attr_groups.iter().any(attr_has_repr_transparent) {
            return compile_error(
                "#[curry::stable(handle_leaf)] struct requires #[repr(transparent)] placed after #[curry::stable]",
            );
        }
    } else if !attr_groups.iter().any(|g| attr_has_valid_abi_repr(g, is_enum)) {
        return compile_error(match item_kind {
            StableItemKind::Enum => {
                "#[curry::stable] enum requires #[repr(C)], #[repr(transparent)], or an explicit integer #[repr(...)] placed after #[curry::stable]"
            }
            StableItemKind::Struct => {
                "#[curry::stable] struct requires #[repr(C)] or #[repr(transparent)] placed after #[curry::stable]"
            }
            StableItemKind::Union => {
                "#[curry::stable] union requires #[repr(C)] or #[repr(transparent)] placed after #[curry::stable]"
            }
        });
    }

    let item_name = match tokens.get(i + 1) {
        Some(TokenTree::Ident(id)) => id.to_string(),
        _ => {
            return compile_error(match item_kind {
                StableItemKind::Enum => "#[curry::stable] expected enum name after `enum`",
                StableItemKind::Struct => "#[curry::stable] expected struct name after `struct`",
                StableItemKind::Union => "#[curry::stable] expected union name after `union`",
            });
        }
    };

    let (generics, fields_idx, where_tokens) =
        match parse_item_generics_and_where(&tokens, i + 2, is_enum, "#[curry::stable]") {
            Ok(parsed) => parsed,
            Err(err) => return err,
        };

    let mut parsed_fields: Vec<ParsedStableField> = Vec::new();
    if let Some((idx, is_tuple)) = fields_idx {
        let TokenTree::Group(orig_group) = &tokens[idx] else {
            unreachable!("fields_idx always points to a Group");
        };
        parsed_fields = if is_enum {
            match parse_stable_enum_variant_fields(orig_group) {
                Ok(fields) => fields,
                Err(err) => return err,
            }
        } else {
            match parse_stable_fields(orig_group, is_tuple) {
                Ok(fields) => fields,
                Err(err) => return err,
            }
        };
    }

    let self_type_tokens: Vec<TokenTree> = {
        let mut s = item_name.clone();
        if !generics.type_args.is_empty() {
            let args_str: TokenStream = generics.type_args.iter().cloned().collect();
            s.push('<');
            s.push_str(&args_str.to_string());
            s.push('>');
        }
        s.parse::<TokenStream>().expect("valid Self replacement").into_iter().collect()
    };

    // Determine which type generic parameters appear in non-`PhantomData` fields so
    // `impl StableAbi` bounds ONLY layout-affecting type parameters (e.g. `PairLeaf<T>`
    // requires `T: StableAbi`, whereas `ClientEnd<P: ProtocolMarker>` only puts `P` in
    // `PhantomData<P>` so `ClientEnd<P>` implements `StableAbi` for any `ProtocolMarker`).
    let non_phantom_fields: Vec<&ParsedStableField> =
        parsed_fields.iter().filter(|f| !is_phantom_data_type(&f.ty_tokens)).collect();
    let phantom_fields: Vec<&ParsedStableField> =
        parsed_fields.iter().filter(|f| is_phantom_data_type(&f.ty_tokens)).collect();

    let bounded_type_params: Vec<String> = generics
        .type_param_names
        .iter()
        .filter(|tp| {
            let single = [(*tp).clone()];
            non_phantom_fields.iter().any(|f| tokens_mention_any_ident(&f.ty_tokens, &single))
        })
        .cloned()
        .collect();

    if opts.handle_leaf {
        if non_phantom_fields.len() != 1 {
            return compile_error(&format!(
                "#[curry::stable(handle_leaf)] struct `{item_name}` requires exactly 1 non-PhantomData handle field (found {}); use #[curry::opaque] for multi-field RAII structs",
                non_phantom_fields.len()
            ));
        }
        let inner_field = non_phantom_fields[0];
        if !inner_field.cfg_attrs.is_empty() {
            return compile_error(
                "#[curry::stable(handle_leaf)] inner handle field cannot be `#[cfg(...)]`-gated",
            );
        }

        let inner_no_self = replace_self_ident(&inner_field.ty_tokens, &self_type_tokens);
        let mut out: TokenStream = tokens.into_iter().collect();
        emit_abi_marker(
            &mut out,
            &item_cfgs,
            &item_name,
            &generics,
            &where_tokens,
            AbiMarkerKind::Stable { handle_leaf: true },
        );
        emit_handle_leaf_trait_impls(
            &mut out,
            &item_cfgs,
            &item_name,
            &generics,
            &where_tokens,
            &inner_no_self,
        );
        // Pass empty `bounded_type_params` so any unconstrained generic `struct Leaf<T>(T)`
        // fails `_curry_assert_handle_leaf_inner::<T>()` immediately at definition site,
        // while `PhantomData`-only generics (`ClientEnd<P: ProtocolMarker>`) pass cleanly.
        emit_stable_field_trait_checks(
            &mut out,
            &item_cfgs,
            &generics,
            &where_tokens,
            &[],
            &self_type_tokens,
            &[],
            Some(inner_field),
            &phantom_fields,
        );

        let size_msg = format!(
            "#[curry::stable(handle_leaf)] struct `{item_name}` must be a single 4-byte, 4-byte-aligned Zircon handle word (size_of == 4 && align_of == 4)"
        );
        if !generics.has_type_or_const {
            let self_ty_src = if generics.lifetime_names.is_empty() {
                item_name.clone()
            } else {
                let statics = vec!["'static"; generics.lifetime_names.len()].join(", ");
                format!("{item_name}<{statics}>")
            };
            let self_ty: TokenStream = self_ty_src.parse().expect("valid handle_leaf self type");
            emit_handle_leaf_size_align_assert(&mut out, &item_cfgs, self_ty, &size_msg);
        } else if !field_mentions_type_or_const_generic(&inner_field.ty_tokens, &generics) {
            let inner_static =
                replace_lifetimes_with_static(&inner_no_self, &generics.lifetime_names);
            emit_handle_leaf_size_align_assert(&mut out, &item_cfgs, inner_static, &size_msg);
        }
        return out;
    }

    // Build exact field-level `FieldTy: ::curry_abi::StableAbi` where-predicates for any
    // non-`PhantomData` field mentioning a type parameter (e.g. `ManuallyDrop<T>: StableAbi`
    // on `Unowned<'a, T>` so `HandleRef<'a> = Unowned<'a, NullableHandle>` satisfies `StableAbi`,
    // while `PairLeaf<T>` requires `T: StableAbi` and rejects `PairLeaf<Channel>`!).
    let mut field_stable_predicates: Vec<TokenStream> = Vec::new();
    let mut seen_pred_keys: Vec<String> = Vec::new();
    for field in &non_phantom_fields {
        if !tokens_mention_any_ident(&field.ty_tokens, &generics.type_param_names) {
            continue;
        }
        let field_no_self = replace_self_ident(&field.ty_tokens, &self_type_tokens);
        let key: TokenStream = field_no_self.iter().cloned().collect();
        let key_str = key.to_string();
        if seen_pred_keys.iter().any(|k| k == &key_str) {
            continue;
        }
        seen_pred_keys.push(key_str);
        let mut pred = key;
        pred.extend(": ::curry_abi::StableAbi".parse::<TokenStream>().unwrap());
        field_stable_predicates.push(pred);
    }

    let mut tokens = tokens;
    append_predicates_to_item_where(
        &mut tokens,
        fields_idx,
        &where_tokens,
        &field_stable_predicates,
    );

    let mut out: TokenStream = tokens.into_iter().collect();
    emit_abi_marker_with_extra_predicates(
        &mut out,
        &item_cfgs,
        &item_name,
        &generics,
        &where_tokens,
        &field_stable_predicates,
        AbiMarkerKind::Stable { handle_leaf: false },
    );
    emit_stable_value_trait_impls(
        &mut out,
        &item_cfgs,
        &item_name,
        &generics,
        &where_tokens,
        &field_stable_predicates,
    );
    emit_must_not_impl_drop_check(
        &mut out,
        &item_cfgs,
        &item_name,
        &generics,
        &where_tokens,
        &field_stable_predicates,
    );

    let all_field_refs: Vec<&ParsedStableField> = parsed_fields.iter().collect();
    emit_stable_field_trait_checks(
        &mut out,
        &item_cfgs,
        &generics,
        &where_tokens,
        &bounded_type_params,
        &self_type_tokens,
        &all_field_refs,
        None,
        &[],
    );

    // Emit unconditional `!needs_drop` assertions on every field whose type does not
    // reference type/const generic parameters (100% of fields on non-generic items,
    // plus all concrete fields on generic items).
    for field in &parsed_fields {
        if field_mentions_type_or_const_generic(&field.ty_tokens, &generics) {
            continue;
        }
        let ty_no_self = replace_self_ident(&field.ty_tokens, &self_type_tokens);
        let ty_static = replace_lifetimes_with_static(&ty_no_self, &generics.lifetime_names);
        let msg = format!(
            "#[curry::stable] field `{item_name}::{}` needs Drop; use `#[curry::opaque]` with `#[owned]` for stateful RAII aggregates or `#[curry::stable(handle_leaf)]` for single-word handle leaves",
            field.access_name
        );
        emit_needs_drop_assert(&mut out, &item_cfgs, &field.cfg_attrs, ty_static, &msg);
    }

    // For non-generic items (no type/const params), also unconditionally assert
    // `!needs_drop::<Self>()` to reject manual `impl Drop` on `#[curry::stable]` types.
    if !generics.has_type_or_const {
        let self_ty_src = if generics.lifetime_names.is_empty() {
            item_name.clone()
        } else {
            let statics = vec!["'static"; generics.lifetime_names.len()].join(", ");
            format!("{item_name}<{statics}>")
        };
        let self_ty: TokenStream = self_ty_src.parse().expect("valid stable self type");
        let self_msg = format!(
            "#[curry::stable] type `{item_name}` needs Drop; use `#[curry::opaque]` for stateful RAII aggregates or `#[curry::stable(handle_leaf)]` for single-word handle leaves"
        );
        emit_needs_drop_assert(&mut out, &item_cfgs, &[], self_ty, &self_msg);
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
    ///   `vx_component::client` and `vx_std::process::exit`.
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
                                "match ::vx_component::client::IncomingSvc::from_fls() {{\n        \
                                     ::core::result::Result::Ok(svc) => {fn_name}(svc),\n        \
                                     ::core::result::Result::Err(_) => {fls_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = fls_exit_code("svc");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component::client::IncomingSvc::from_fls() {{\n        \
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
                                "match ::vx_component::client::ComponentContext::from_fls() {{\n        \
                                     ::core::result::Result::Ok(ctx) => {fn_name}(ctx),\n        \
                                     ::core::result::Result::Err(_) => {fls_exit_fn}(1),\n    \
                                 }}"
                            )
                        } else {
                            let eval = fls_exit_code("ctx");
                            format!(
                                "let __curry_exit: i32 = match ::vx_component::client::ComponentContext::from_fls() {{\n        \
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
///     `vx_component::client` and `vx_std::process::exit`.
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
