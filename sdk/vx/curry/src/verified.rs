// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementation of `#[curry::verified]`.

use proc_macro::{Delimiter, TokenStream, TokenTree};

use crate::tokens::{compile_error, parse_optional_mode};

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

pub(crate) fn expand_verified(attr: TokenStream, item: TokenStream) -> TokenStream {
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
