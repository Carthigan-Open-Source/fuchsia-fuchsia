// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Parsing and formatting helpers for `curry::rodata_*_table!` macros.

use proc_macro::{Delimiter, TokenStream, TokenTree};

use crate::tokens::compile_error;

/// Split `stream` on top-level commas in expression position, keeping commas
/// inside turbofish `::< ... >` intact.
pub(crate) fn split_comma_items(stream: TokenStream) -> Result<Vec<Vec<TokenTree>>, TokenStream> {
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
pub(crate) fn split_comma_items_type(
    stream: TokenStream,
) -> Result<Vec<Vec<TokenTree>>, TokenStream> {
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
pub(crate) fn is_static_str_ty(tokens: &[TokenTree]) -> bool {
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

pub(crate) struct TableHeader {
    pub(crate) vis: String,
    pub(crate) fn_name: String,
    pub(crate) type_ann: Option<Vec<TokenTree>>,
    pub(crate) items: Vec<Vec<TokenTree>>,
}

/// Parse `[pub[(...)]] [fn] <name> [: <Type>], [ <items...> ] [,]`.
///
/// Default visibility when neither `pub` nor `fn` is given is `pub ` (matching
/// `curry::rodata_str_table!(fn_name, [...])`); writing `fn fn_name, [...]`
/// produces a private item.
pub(crate) fn parse_table_invocation(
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

pub(crate) fn parse_str_literal(tt: &TokenTree) -> Result<String, TokenStream> {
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

pub(crate) fn parse_bool_literal(tt: &TokenTree) -> Result<bool, TokenStream> {
    match tt {
        TokenTree::Ident(id) if id.to_string() == "true" => Ok(true),
        TokenTree::Ident(id) if id.to_string() == "false" => Ok(false),
        _ => Err(compile_error("expected boolean literal (`true` or `false`) in rodata table")),
    }
}

pub(crate) fn parse_tuple_elems(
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

pub(crate) fn choose_offset_ty(total_bytes: usize) -> Result<&'static str, TokenStream> {
    if total_bytes <= u16::MAX as usize {
        Ok("u16")
    } else if total_bytes <= u32::MAX as usize {
        Ok("u32")
    } else {
        Err(compile_error("rodata table exceeds 4 GiB offset limit"))
    }
}

pub(crate) fn format_usize_array(vals: &[usize]) -> String {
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

pub(crate) fn format_bool_u8_array(vals: &[bool]) -> String {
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
