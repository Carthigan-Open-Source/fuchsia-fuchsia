// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Implementations of `curry::rodata_*_table!` macros.

use proc_macro::{Delimiter, Punct, Spacing, TokenStream, TokenTree};

use crate::rodata_parse::*;
use crate::tokens::{compile_error, make_group, parse_ts};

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

pub(crate) fn expand_rodata_str_table(input: TokenStream) -> TokenStream {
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

pub(crate) fn expand_rodata_bool_kv_table(input: TokenStream) -> TokenStream {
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

pub(crate) fn expand_rodata_kv_table(input: TokenStream) -> TokenStream {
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

pub(crate) fn expand_rodata_table(input: TokenStream) -> TokenStream {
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
