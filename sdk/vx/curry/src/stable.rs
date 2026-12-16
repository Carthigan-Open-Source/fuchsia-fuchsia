// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementation of `#[curry::stable]`.

use proc_macro::{Delimiter, Group, Punct, Spacing, TokenStream, TokenTree};

use crate::tokens::*;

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

pub(crate) fn expand_stable(attr: TokenStream, item: TokenStream) -> TokenStream {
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
