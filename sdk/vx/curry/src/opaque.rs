// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementation of `#[curry::opaque]`.

use proc_macro::{Delimiter, Group, Punct, Spacing, TokenStream, TokenTree};

use crate::tokens::*;

#[derive(Default)]
struct OpaqueOptions {
    generic: bool,
    drop_hook: Option<Vec<TokenTree>>,
    align: Option<usize>,
}

/// Parse optional comma-separated `#[curry::opaque(...)]` arguments:
/// - `generic`
/// - `drop = <path>`
/// - `align = <N>` where `N` is a power of two in `{1, 2, 4, 8, 16}` (defaults to `8`)
fn parse_opaque_options(attr: TokenStream) -> Result<OpaqueOptions, TokenStream> {
    let tokens: Vec<TokenTree> = attr.into_iter().collect();
    let mut opts = OpaqueOptions::default();
    let mut pos = 0usize;

    while pos < tokens.len() {
        let TokenTree::Ident(key) = &tokens[pos] else {
            return Err(compile_error(
                "#[curry::opaque] expected optional `generic`, `drop = <path>`, or `align = <N>`",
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
                    "#[curry::opaque] expected optional `generic`, `drop = <path>`, or `align = <N>`",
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

    if opts.generic && opts.drop_hook.is_some() {
        return Err(compile_error("#[curry::opaque] cannot combine `generic` with `drop = ...`"));
    }

    Ok(opts)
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

pub(crate) fn expand_opaque(attr: TokenStream, item: TokenStream) -> TokenStream {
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

    if is_enum && (opts.generic || opts.drop_hook.is_some()) {
        return compile_error(
            "#[curry::opaque] `generic` and `drop = ...` options are only supported on structs",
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

    // Auto-generate non-inlined `pub fn sealed_drop(&mut self)`.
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
    let mut impl_items: TokenStream =
        "#[inline(never)] pub fn sealed_drop(&mut self)".parse().expect("valid sealed_drop sig");
    impl_items.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, fn_body))));
    out.extend(core::iter::once(TokenTree::Group(Group::new(Delimiter::Brace, impl_items))));

    out
}
