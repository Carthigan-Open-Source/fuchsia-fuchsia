// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use proc_macro::{Delimiter, Group, Literal, TokenStream, TokenTree};

/// Maximum byte length of an interned string (`InternedString::MAX_STRING_LENGTH`).
// LINT.IfChange(max_string_length)
const MAX_STRING_LENGTH: usize = 32000;
// LINT.ThenChange(//src/lib/kstring/src/interned_string.rs:max_string_length)

/// Emits a `pub static STRING: $krate::interned_string::InternedString` definition in
/// `__fxt_interned_string_table` exported under the Itanium C++ ABI mangled symbol name for
/// `fxt::internal::InternedStringStorage<chars...>::interned_string`.
///
/// Invoked by `declare_interned_string!` as `$crate::define_interned_string!($crate, "hello");`.
#[proc_macro]
pub fn define_interned_string(input: TokenStream) -> TokenStream {
    let (krate_tt, actual_str) = parse_krate_and_literal(input, "define_interned_string!");
    emit_interned_string_static(&krate_tt, &actual_str)
}

/// Emits a `pub static STRING` and `pub static CATEGORY` definition in
/// `__fxt_interned_string_table` and `__fxt_interned_category_table`, exported under the Itanium
/// C++ ABI mangled symbol names for `fxt::internal::InternedStringStorage<chars...>` and
/// `fxt::internal::InternedCategoryStorage<chars...>`.
///
/// Invoked by `declare_interned_category!` as
/// `$crate::define_interned_category!($crate, "kernel:sched");`.
#[proc_macro]
pub fn define_interned_category(input: TokenStream) -> TokenStream {
    let (krate_tt, actual_str) = parse_krate_and_literal(input, "define_interned_category!");
    let mut output = emit_interned_string_static(&krate_tt, &actual_str);
    let cpp_symbol = mangle_cpp_interned_category(&actual_str);

    // SAFETY (for the emitted `unsafe impl`, `#[unsafe(export_name)]`, and
    // `#[unsafe(link_section)]`):
    // - `enum __CheckUnsafeCategorySeal {}` is uninhabited and scoped inside the `CATEGORY`
    //   initializer block (unnameable from outside). The `unsafe impl` rejects non-`unsafe` traits
    //   (`E0199`), and `T::__KSTRING_INTERNED_CATEGORY_SEAL` rejects auto-traits (`Send`/`Sync`),
    //   ensuring `CATEGORY` has the genuine `kstring::interned_category::InternedCategory` type
    //   (`#[repr(C)]` matching `fxt::InternedCategory`) and `InternedCategory::new` resolves to
    //   its inherent constructor.
    // - `STRING` was just emitted in the same module by `emit_interned_string_static`, sealing it
    //   to a genuine `'static` `InternedString` in `__fxt_interned_string_table` with the exact
    //   validated printable ASCII literal (`0x20..=0x7e`, excluding `\` and `"`) so each byte
    //   mangles identically (`Lc<32..=126>E`) to C++ `InternedCategoryStorage<chars...>`.
    // - `#[unsafe(link_section = "__fxt_interned_category_table")]` places an initialized `'static`
    //   `InternedCategory` in `__fxt_interned_category_table`.
    let template = format!(
        r#"#[unsafe(export_name = "{cpp_symbol}")]
        #[cfg_attr(
            any(target_os = "fuchsia", target_os = "linux", target_os = "none"),
            unsafe(link_section = "__fxt_interned_category_table")
        )]
        #[used]
        pub static CATEGORY: __KRATE__::interned_category::InternedCategory = {{
            enum __CheckUnsafeCategorySeal {{}}
            unsafe impl __KRATE__::interned_category::__SealedInternedCategory
                for __CheckUnsafeCategorySeal {{}}
            const fn __category_seal_check<
                T: __KRATE__::interned_category::__SealedInternedCategory,
            >(
                v: T,
            ) -> T {{
                let (): () = T::__KSTRING_INTERNED_CATEGORY_SEAL;
                v
            }}
            __category_seal_check(__KRATE__::interned_category::InternedCategory::new(&STRING))
        }};"#,
    );

    output.extend(replace_placeholders(template.parse::<TokenStream>().unwrap(), &krate_tt, None));
    output
}

/// Emits a sealed `pub static STRING: $krate::interned_string::InternedString` exported under the
/// C++ mangled `InternedStringStorage` symbol in `__fxt_interned_string_table`.
fn emit_interned_string_static(krate_tt: &TokenTree, actual_str: &str) -> TokenStream {
    let cpp_symbol = mangle_cpp_interned_string(actual_str);
    let lit = Literal::string(actual_str);

    // SAFETY (for the emitted `unsafe impl`, `#[unsafe(export_name)]`, and
    // `#[unsafe(link_section)]`):
    // - `enum __CheckUnsafeSeal {}` is uninhabited and scoped inside the `STRING` initializer
    //   block (unnameable from outside). The `unsafe impl` rejects non-`unsafe` traits (`E0199`),
    //   and `T::__KSTRING_INTERNED_STRING_SEAL` rejects auto-traits (`Send`/`Sync`), ensuring
    //   `STRING` has the genuine `kstring::interned_string::InternedString` type
    //   (`#[repr(transparent)]` over `*const u8`, matching `fxt::InternedString`) and both
    //   `validate_literal_c_str` and `from_c_str` resolve to its inherent associated functions.
    // - `actual_str` was validated as unescaped printable ASCII (`0x20..=0x7e`, excluding `\` and
    //   `"`, `<= MAX_STRING_LENGTH`) and emitted via `Literal::string`, so `CSTR` contains the
    //   exact same immutable `'static` NUL-terminated bytes as C++
    //   `fxt::internal::InternedStringStorage<chars...>::storage`, and each byte mangles
    //   identically (`Lc<32..=126>E`) regardless of target `char` signedness. Duplicate strong
    //   Rust definitions are rejected by the linker, while weak C++ COMDAT definitions merge
    //   cleanly.
    // - `#[unsafe(link_section = "__fxt_interned_string_table")]` places an initialized, immutable
    //   `'static` `InternedString` in `__fxt_interned_string_table`, matching
    //   `InternedString::iter_section()`'s section layout contract.
    let template = format!(
        r#"#[unsafe(export_name = "{cpp_symbol}")]
        #[cfg_attr(
            any(target_os = "fuchsia", target_os = "linux", target_os = "none"),
            unsafe(link_section = "__fxt_interned_string_table")
        )]
        #[used]
        pub static STRING: __KRATE__::interned_string::InternedString = {{
            enum __CheckUnsafeSeal {{}}
            unsafe impl __KRATE__::interned_string::__SealedInternedString
                for __CheckUnsafeSeal {{}}
            const fn __seal_check<T: __KRATE__::interned_string::__SealedInternedString>(
                v: T,
            ) -> T {{
                let (): () = T::__KSTRING_INTERNED_STRING_SEAL;
                v
            }}
            const CSTR: &::core::ffi::CStr =
                __KRATE__::interned_string::InternedString::validate_literal_c_str(
                    __LIT__,
                    ::core::concat!(__LIT__, "\0").as_bytes(),
                );
            __seal_check(__KRATE__::interned_string::InternedString::from_c_str(CSTR))
        }};"#,
    );

    replace_placeholders(template.parse::<TokenStream>().unwrap(), krate_tt, Some(&lit))
}

fn replace_placeholders(
    stream: TokenStream,
    krate: &TokenTree,
    lit: Option<&Literal>,
) -> TokenStream {
    stream
        .into_iter()
        .map(|tt| match tt {
            TokenTree::Ident(ref ident) if ident.to_string() == "__KRATE__" => krate.clone(),
            TokenTree::Ident(ref ident) if ident.to_string() == "__LIT__" => {
                TokenTree::Literal(lit.expect("__LIT__ placeholder without literal").clone())
            }
            TokenTree::Group(group) => {
                let mut new_group =
                    Group::new(group.delimiter(), replace_placeholders(group.stream(), krate, lit));
                new_group.set_span(group.span());
                TokenTree::Group(new_group)
            }
            other => other,
        })
        .collect()
}

fn parse_krate_and_literal(input: TokenStream, context: &str) -> (TokenTree, String) {
    let mut iter = input.into_iter();
    let krate_tt =
        iter.next().unwrap_or_else(|| panic!("Expected $crate as first argument to {context}"));
    match iter.next() {
        Some(TokenTree::Punct(punct)) if punct.as_char() == ',' => {}
        _ => panic!("Expected comma after $crate in {context}"),
    }
    let lit_tt = iter
        .next()
        .unwrap_or_else(|| panic!("Expected string literal as second argument to {context}"));
    if let Some(extra) = iter.next() {
        panic!("Unexpected trailing token in {context}: {extra}");
    }
    let actual_str = extract_string_literal(lit_tt, context);
    (krate_tt, actual_str)
}

/// Validates a tokenized string literal and returns its unquoted contents.
///
/// Requires a plain double-quoted string literal containing only unescaped printable ASCII
/// characters (`0x20..=0x7e`, excluding `\` and `"`) with byte length `<= MAX_STRING_LENGTH`.
/// Restricting to this subset guarantees that the raw token slice equals the unescaped UTF-8
/// bytes, that plain C++ `"..."` literals can represent the same bytes verbatim, and that every
/// byte has the same positive value whether target C++ `char` is signed (`x86_64`) or unsigned
/// (`aarch64`/`riscv64`).
fn parse_and_validate_string_literal<'a>(
    raw_literal: &'a str,
    context: &str,
) -> Result<&'a str, String> {
    if raw_literal.len() < 2 || !raw_literal.starts_with('"') || !raw_literal.ends_with('"') {
        return Err(format!("{context} requires a plain double-quoted string literal"));
    }
    let inner = &raw_literal[1..raw_literal.len() - 1];
    if inner.len() > MAX_STRING_LENGTH {
        return Err(format!(
            "{context} literal exceeds InternedString::MAX_STRING_LENGTH ({MAX_STRING_LENGTH})"
        ));
    }
    for &b in inner.as_bytes() {
        if !(0x20..=0x7e).contains(&b) || b == b'\\' || b == b'"' {
            return Err(format!(
                "{context} literal must contain only unescaped printable ASCII \
                 (0x20..=0x7e, excluding '\\' and '\"')"
            ));
        }
    }
    Ok(inner)
}

/// Extracts and validates an unescaped printable ASCII string literal from a double-quoted literal
/// token tree, recursively unwrapping invisible `Delimiter::None` groups inserted by
/// `macro_rules!`.
fn extract_string_literal(mut tt: TokenTree, context: &str) -> String {
    while let TokenTree::Group(group) = &tt {
        if group.delimiter() == Delimiter::None {
            let mut iter = group.stream().into_iter();
            if let Some(first) = iter.next()
                && iter.next().is_none()
            {
                tt = first;
                continue;
            }
        }
        break;
    }

    let lit = match tt {
        TokenTree::Literal(lit) => lit,
        _ => panic!("Expected string literal in {context}, got: {tt}"),
    };

    let str_val = lit.to_string();
    parse_and_validate_string_literal(&str_val, context)
        .unwrap_or_else(|err| panic!("{err}"))
        .to_string()
}

/// Generates the Itanium C++ ABI mangled name for the C++ template instantiation
/// `fxt::internal::InternedStringStorage<chars...>::interned_string`.
///
/// Each validated printable ASCII byte `b` (`0x20..=0x7e`, excluding `\` and `"`) is mangled as an
/// integral non-type template parameter of type `char` (`Lc` + decimal value + `E`).
fn mangle_cpp_interned_string(s: &str) -> String {
    let mut result = String::from("_ZN3fxt8internal21InternedStringStorageIJ");
    for &b in s.as_bytes() {
        assert!((0x20..=0x7e).contains(&b) && b != b'\\' && b != b'"');
        result.push_str(&format!("Lc{b}E"));
    }
    result.push_str("EE15interned_stringE");
    result
}

/// Generates the Itanium C++ ABI mangled name for the C++ template instantiation
/// `fxt::internal::InternedCategoryStorage<chars...>::interned_category`.
fn mangle_cpp_interned_category(s: &str) -> String {
    let mut result = String::from("_ZN3fxt8internal23InternedCategoryStorageIJ");
    for &b in s.as_bytes() {
        assert!((0x20..=0x7e).contains(&b) && b != b'\\' && b != b'"');
        result.push_str(&format!("Lc{b}E"));
    }
    result.push_str("EE17interned_categoryE");
    result
}

/// A function-like procedural macro that generates an `unsafe extern "C"` block importing
/// the C++ mangled category symbol for the given string literal.
///
/// Usage:
/// `import_category!($crate, VAR_NAME, "category.name");`
#[proc_macro]
pub fn import_category(input: TokenStream) -> TokenStream {
    generate_import_block(
        input,
        "interned_category::InternedCategory",
        "interned_category::__SealedInternedCategory",
        "__KSTRING_INTERNED_CATEGORY_SEAL",
        mangle_cpp_interned_category,
    )
}

/// A function-like procedural macro that generates an `unsafe extern "C"` block importing
/// the C++ mangled string symbol for the given string literal.
///
/// Usage:
/// `import_string!($crate, VAR_NAME, "string.value");`
#[proc_macro]
pub fn import_string(input: TokenStream) -> TokenStream {
    generate_import_block(
        input,
        "interned_string::InternedString",
        "interned_string::__SealedInternedString",
        "__KSTRING_INTERNED_STRING_SEAL",
        mangle_cpp_interned_string,
    )
}

fn generate_import_block<F>(
    input: TokenStream,
    type_path: &str,
    seal_trait_path: &str,
    seal_const_name: &str,
    mangle_fn: F,
) -> TokenStream
where
    F: FnOnce(&str) -> String,
{
    let mut iter = input.into_iter();

    let krate_tt =
        iter.next().unwrap_or_else(|| panic!("Expected $crate as first argument to import macro"));
    match iter.next() {
        Some(TokenTree::Punct(punct)) if punct.as_char() == ',' => {}
        _ => panic!("Expected comma after $crate in import macro"),
    };

    let var_name = match iter.next() {
        Some(TokenTree::Ident(ident)) => ident,
        _ => panic!("Expected identifier as second argument to import macro"),
    };

    match iter.next() {
        Some(TokenTree::Punct(punct)) if punct.as_char() == ',' => {}
        _ => panic!("Expected comma separator between identifier and string literal"),
    };

    let str_lit_tt =
        iter.next().unwrap_or_else(|| panic!("Expected string literal as third argument"));
    if let Some(extra) = iter.next() {
        panic!("Unexpected trailing token in import macro: {extra}");
    }
    let actual_str = extract_string_literal(str_lit_tt, "import macro");

    let cpp_symbol = mangle_fn(&actual_str);

    // SAFETY (for the emitted `unsafe impl` and `unsafe extern "C"` block):
    // - The `const _: ()` seal check uses an uninhabited, block-local `enum __CheckUnsafeSeal {}`
    //   and `T::{seal_const_name}` to guarantee `__KRATE__::{type_path}` is the genuine `kstring`
    //   `InternedString` (`#[repr(transparent)]` over `*const u8`) or `InternedCategory`
    //   (`#[repr(C)]`), preventing safe callers from binding the mangled symbol to an arbitrary
    //   type.
    // - `cpp_symbol` is the exact Itanium C++ ABI mangled symbol for the validated printable ASCII
    //   literal, matching `define_interned_string!` / `define_interned_category!` and C++
    //   `fxt::internal::Interned{String,Category}Storage`; reading the `extern` static remains
    //   `unsafe` at the use site (`declare_interned_{string,category}!(..., extern)`).
    let template = format!(
        r#"const _: () = {{
            enum __CheckUnsafeSeal {{}}
            unsafe impl __KRATE__::{seal_trait_path} for __CheckUnsafeSeal {{}}
            const fn __seal_check<T: __KRATE__::{seal_trait_path}>() {{
                let (): () = T::{seal_const_name};
            }}
            __seal_check::<__KRATE__::{type_path}>();
        }};
        unsafe extern "C" {{
            #[link_name = "{cpp_symbol}"]
            pub static {var_name}: __KRATE__::{type_path};
        }}"#,
    );

    replace_placeholders(template.parse::<TokenStream>().unwrap(), &krate_tt, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validate_boundary_lengths() {
        assert_eq!(parse_and_validate_string_literal(r#""""#, "test"), Ok(""));

        let max_inner = "a".repeat(MAX_STRING_LENGTH);
        let max_lit = format!("\"{max_inner}\"");
        assert_eq!(parse_and_validate_string_literal(&max_lit, "test"), Ok(max_inner.as_str()));

        let over_max_lit = format!("\"{}\"", "a".repeat(MAX_STRING_LENGTH + 1));
        let err = parse_and_validate_string_literal(&over_max_lit, "test").unwrap_err();
        assert!(err.contains("MAX_STRING_LENGTH"), "unexpected error: {err}");
    }

    #[test]
    fn test_validate_printable_ascii_accepted() {
        let mut all_valid = String::new();
        for b in 0x20u8..=0x7e {
            if b != b'\\' && b != b'"' {
                all_valid.push(b as char);
            }
        }
        let lit = format!("\"{all_valid}\"");
        assert_eq!(parse_and_validate_string_literal(&lit, "test"), Ok(all_valid.as_str()));
    }

    #[test]
    fn test_validate_rejects_non_plain_literals() {
        for bad in [
            r#"r"hello""#,
            r##"r#"hello"#"##,
            r#"b"hello""#,
            r#"c"hello""#,
            r#"br"hello""#,
            r#"cr"hello""#,
            "42",
            "'a'",
            "\"",
            "",
        ] {
            let err = parse_and_validate_string_literal(bad, "test").unwrap_err();
            assert!(
                err.contains("plain double-quoted string literal"),
                "expected plain-literal error for {bad:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_validate_rejects_escapes_control_chars_nul_and_non_ascii() {
        for bad in [
            r#""a\nb""#,
            r#""a\"b""#,
            r#""a\\b""#,
            r#""a\tb""#,
            "\"a\nb\"",
            "\"a\rb\"",
            "\"a\tb\"",
            "\"a\0b\"",
            "\"a\x01b\"",
            "\"a\x1fb\"",
            "\"a\x7fb\"",
            "\"h\u{00e9}llo\"",
            "\"\u{1f525}\"",
            "\"a\"b\"",
        ] {
            let err = parse_and_validate_string_literal(bad, "test").unwrap_err();
            assert!(
                err.contains("unescaped printable ASCII"),
                "expected printable-ASCII error for {bad:?}, got: {err}"
            );
        }
    }

    #[test]
    fn test_mangle_cpp_interned_string() {
        assert_eq!(
            mangle_cpp_interned_string(""),
            "_ZN3fxt8internal21InternedStringStorageIJEE15interned_stringE"
        );
        assert_eq!(
            mangle_cpp_interned_string("hello"),
            concat!(
                "_ZN3fxt8internal21InternedStringStorageIJ",
                "Lc104ELc101ELc108ELc108ELc111EEE15interned_stringE"
            )
        );
        assert_eq!(
            mangle_cpp_interned_string(" ~"),
            "_ZN3fxt8internal21InternedStringStorageIJLc32ELc126EEE15interned_stringE"
        );
    }

    #[test]
    fn test_mangle_cpp_interned_category() {
        assert_eq!(
            mangle_cpp_interned_category(""),
            "_ZN3fxt8internal23InternedCategoryStorageIJEE17interned_categoryE"
        );
        assert_eq!(
            mangle_cpp_interned_category("foo"),
            "_ZN3fxt8internal23InternedCategoryStorageIJLc102ELc111ELc111EEE17interned_categoryE"
        );
        assert_eq!(
            mangle_cpp_interned_category("kernel:sched"),
            concat!(
                "_ZN3fxt8internal23InternedCategoryStorageIJ",
                "Lc107ELc101ELc114ELc110ELc101ELc108ELc58ELc115ELc99ELc104ELc101ELc100E",
                "EE17interned_categoryE"
            )
        );
    }
}
