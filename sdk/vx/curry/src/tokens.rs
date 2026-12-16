// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared token, attribute, generics, and ABI-marker helpers for `curry` proc macros.

use proc_macro::{Delimiter, Group, Punct, Spacing, TokenStream, TokenTree};

pub(crate) fn compile_error(msg: &str) -> TokenStream {
    format!("compile_error!({msg:?});").parse().expect("valid compile_error! tokens")
}

/// Parse a single optional identifier argument in an attribute invocation.
pub(crate) fn parse_optional_mode(attr: TokenStream) -> Result<Option<String>, TokenStream> {
    let tokens: Vec<TokenTree> = attr.into_iter().collect();
    match tokens.as_slice() {
        [] => Ok(None),
        [TokenTree::Ident(id)] => Ok(Some(id.to_string())),
        _ => Err(compile_error("expected empty attribute or a single identifier mode")),
    }
}

/// Return `true` iff an outer attribute's `[...]` token stream is `repr(...)`
/// containing `transparent`.
pub(crate) fn attr_has_repr_transparent(attr_group: &Group) -> bool {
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
pub(crate) fn attr_has_valid_abi_repr(attr_group: &Group, is_enum: bool) -> bool {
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

pub(crate) enum GenericParamKind {
    Lifetime,
    Type { name: String, has_bounds: bool },
    Const { ty_str: String },
}

pub(crate) struct ItemGenerics {
    pub(crate) has_type_or_const: bool,
    /// Generic parameter declarations for `impl<...>` (with top-level `= default`
    /// clauses stripped so inherent `impl` blocks compile for defaulted params).
    pub(crate) impl_params: Vec<TokenTree>,
    /// Bare generic arguments (`'a, T, N`) for `TypeName<...>`.
    pub(crate) type_args: Vec<TokenTree>,
    /// Declared lifetime parameter names (without leading `'`), e.g. `["a", "b"]`.
    pub(crate) lifetime_names: Vec<String>,
    /// Declared type generic parameter names, e.g. `["T", "U"]`.
    pub(crate) type_param_names: Vec<String>,
    /// Declared const generic parameter names, e.g. `["N", "MAX_SLOTS"]`.
    pub(crate) const_param_names: Vec<String>,
    /// Ordered generic parameters matching declaration order (supports interleaved
    /// const and type parameters like `<const N: usize, S = ()>`).
    pub(crate) ordered_params: Vec<GenericParamKind>,
}

impl ItemGenerics {
    pub(crate) fn empty() -> Self {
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
pub(crate) fn parse_item_generics(generic_inner: &[TokenTree]) -> ItemGenerics {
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
pub(crate) fn tokens_mention_any_ident(tokens: &[TokenTree], names: &[String]) -> bool {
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
pub(crate) fn field_mentions_type_or_const_generic(
    ty_tokens: &[TokenTree],
    generics: &ItemGenerics,
) -> bool {
    tokens_mention_any_ident(ty_tokens, &generics.type_param_names)
        || tokens_mention_any_ident(ty_tokens, &generics.const_param_names)
}

/// Replace any `Self` identifier in `tokens` (recursing into nested groups) with
/// `replacement` so field types referencing `Self` (e.g. `*const Self`) compile
/// inside free `const _: ()` assertions.
pub(crate) fn replace_self_ident(
    tokens: &[TokenTree],
    replacement: &[TokenTree],
) -> Vec<TokenTree> {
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
pub(crate) fn is_single_generic_path_type(ty_tokens: &[TokenTree], target_name: &str) -> bool {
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
pub(crate) fn is_phantom_data_type(ty_tokens: &[TokenTree]) -> bool {
    is_single_generic_path_type(ty_tokens, "PhantomData")
}

/// Parse `<...>` generics, optional `where ...` clause, and (for structs) the
/// index & kind (`is_tuple`) of the field group immediately after `struct Name`
/// or `enum Name`.
pub(crate) fn parse_item_generics_and_where(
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
pub(crate) fn extract_item_cfg_attrs(tokens: &[TokenTree], attr_end: usize) -> Vec<Vec<TokenTree>> {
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
pub(crate) fn build_where_clause_with_extra_bounds(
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
pub(crate) fn build_item_impl_header(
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
pub(crate) fn build_item_impl_header_with_extra_bounds(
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
pub(crate) fn emit_needs_drop_assert(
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

pub(crate) enum AbiMarkerKind {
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
pub(crate) fn emit_abi_marker(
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

pub(crate) fn emit_abi_marker_with_extra_predicates(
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

/// Build a `where ...` clause combining `where_tokens` with extra raw predicate token streams
/// (e.g. `ManuallyDrop<T>: ::curry_abi::StableAbi`).
pub(crate) fn build_where_clause_with_extra_predicates(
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
pub(crate) fn build_item_impl_header_with_extra_predicates(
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

/// Replace any lifetime token matching one of `param_names` with `'static`,
/// recursing into nested token groups (`(...)`, `[...]`, `{...}`) so
/// `const _: () = assert!(!::core::mem::needs_drop::<F>());` compiles for
/// lifetime-parameterized structs like `Executor<'a>`.
pub(crate) fn replace_lifetimes_with_static(
    tokens: &[TokenTree],
    param_names: &[String],
) -> TokenStream {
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

pub(crate) fn parse_ts(src: &str) -> TokenStream {
    src.parse().expect("valid generated Rust tokens")
}

pub(crate) fn make_group(delim: Delimiter, stream: TokenStream) -> TokenTree {
    TokenTree::Group(Group::new(delim, stream))
}
