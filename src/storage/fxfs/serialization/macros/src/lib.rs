// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Procedural derive macro for `fxfs_serialization::FxfsSerialization`.
//!
//! Generates `serialize_into`, `deserialize_from`, `serialized_size`, and `fingerprint`
//! implementations for structs (named, tuple, and unit) and enums, matching `bincode`
//! (`DefaultOptions`) wire encoding and `type-fprint` (`TypeFingerprint`) structural fingerprint
//! strings.

use proc_macro2::TokenStream;
use quote::quote;
use std::collections::HashSet;
use syn::{
    Data, DataEnum, DataStruct, DeriveInput, Fields, GenericArgument, GenericParam, Generics,
    Ident, Index, PathArguments, ReturnType, Type, parse_macro_input,
};

/// Derives `::fxfs_serialization::FxfsSerialization` for a struct or enum.
///
/// # Constraints
/// - Unions are not supported and fail to compile.
/// - Enums are limited to at most 251 variants (tags `0..=250`) so discriminants encode as a
///   single varint byte matching `bincode`; enums with more than 251 variants fail to compile.
/// - Explicit Rust enum discriminant values are ignored; variants are encoded using 0-based
///   declaration order, matching `serde` and `bincode`.
///
/// # Per-variant size bounds on enums
/// For every non-skipped variant of a derived enum, an inherent `const` named
/// `<SCREAMING_SNAKE_VARIANT>_SERIALIZED_SIZE_BOUNDS: SerializedSizeBounds` (matching the enum's
/// visibility) is generated with the variant's serialized size bounds including its 1-byte
/// discriminant (for example, `ObjectValueV66::EXTENT_SERIALIZED_SIZE_BOUNDS` or
/// `JournalRecordV66::DATA_CHECKSUMS_SERIALIZED_SIZE_BOUNDS`).
///
/// # Supported `#[fxfs_serialize(...)]` attributes
/// - On enum variants: `#[fxfs_serialize(skip)]` reserves the variant's discriminant index without
///   allowing the variant to be serialized or deserialized.
/// - On struct or enum variant fields:
///   - `#[fxfs_serialize(with = "fixed")]`: encodes a multi-byte scalar integer (`u16..u128`,
///     `i16..i128`) or fixed-size array `[T; N]` thereof as fixed-width little-endian bytes instead
///     of varints.
///   - `#[fxfs_serialize(with = "fixed_slice")]`: encodes a `Vec<T>` or `Box<[T]>` of multi-byte
///     integers or arrays thereof as fixed-width little-endian elements with a single bulk copy.
///     May be combined with `min_length` and/or `max_length`.
///   - `#[fxfs_serialize(min_length = <usize const expr>, max_length = <usize const expr>)]`:
///     enforces `min_length <= len <= max_length` (either bound may be omitted, defaulting to `0`
///     and `usize::MAX`) during serialization and deserialization for any type implementing
///     `::fxfs_serialization::bounded::BoundedLength` (such as `String`, `Vec<T>`, `Box<[T]>`, or
///     `CasefoldString`), or for a `with = "fixed_slice"` field, tightening
///     `SERIALIZED_SIZE_BOUNDS`, keeping varint wire encoding unchanged, and recording the bounds
///     in the field's fingerprint (`Bounded<T,MIN..=MAX>`, `Bounded<T,MIN..>`, or
///     `Bounded<T,..=MAX>`). Cannot be combined with `with = "fixed"` or custom `with` modules.
///   - `#[fxfs_serialize(with = "path::to::mod")]`: delegates field serialization, deserialization,
///     size calculation, and fingerprinting to functions in `path::to::mod`. The module must
///     expose:
///     - `const fn serialized_size_bounds<T>() -> SerializedSizeBounds`
///     - `serialize_into<W: Writer>(value: &T, writer: &mut W) -> Result<(), SerializeError>`
///     - `deserialize_from<R: Reader>(reader: &mut R) -> Result<T, DeserializeError>`
///     - `serialized_size(value: &T) -> u64`
///     - `fingerprint<T>() -> String` (invoked as `path::to::mod::fingerprint::<FieldType>()`, so
///       `serialized_size_bounds` and `fingerprint` each accept one type parameter even for
///       monomorphic adapters)
#[proc_macro_derive(FxfsSerialization, attributes(fxfs_serialize))]
pub fn derive_fxfs_serialization(input: proc_macro::TokenStream) -> proc_macro::TokenStream {
    let input = parse_macro_input!(input as DeriveInput);
    match derive_fxfs_serialization_impl(&input) {
        Ok(ts) => ts.into(),
        Err(err) => err.to_compile_error().into(),
    }
}

/// Inner implementation of [`derive_fxfs_serialization`], separated from the `proc_macro` entry
/// point so it can be unit tested directly with `proc_macro2::TokenStream`.
fn derive_fxfs_serialization_impl(input: &DeriveInput) -> syn::Result<TokenStream> {
    match &input.data {
        Data::Struct(data) => handle_struct(input, data),
        Data::Enum(data) => handle_enum(input, data),
        Data::Union(_) => Err(syn::Error::new_spanned(input, "unions are not supported")),
    }
}

/// Validated `#[fxfs_serialize(...)]` encoding for a struct or enum variant field.
enum FieldEncoding {
    /// Default `FxfsSerialization` encoding with no length bounds.
    Default,
    /// Default `BoundedLength` encoding with at least one of `min_length` / `max_length`.
    Bounded(LengthBounds),
    /// Fixed-width little-endian scalar/array encoding (`with = "fixed"`).
    Fixed,
    /// Fixed-width little-endian slice encoding (`with = "fixed_slice"`), optionally
    /// length-bounded.
    FixedSlice(Option<LengthBounds>),
    /// Custom encoding module (`with = "path::to::mod"`).
    Custom(syn::Path),
}

/// Validated `min_length` / `max_length` const-expression bounds on a field.
struct LengthBounds {
    /// Optional compile-time minimum length selected via `#[fxfs_serialize(min_length = ...)]`.
    min_length: Option<syn::Expr>,
    /// Optional compile-time maximum length selected via `#[fxfs_serialize(max_length = ...)]`.
    max_length: Option<syn::Expr>,
}

impl LengthBounds {
    /// Returns `(min_len, max_len)` const-generic argument tokens, defaulting omitted bounds to
    /// `0usize` and `usize::MAX`.
    fn tokens(&self) -> (TokenStream, TokenStream) {
        let min_len = match &self.min_length {
            Some(expr) => quote! { { #expr } },
            None => quote! { 0usize },
        };
        let max_len = match &self.max_length {
            Some(expr) => quote! { { #expr } },
            None => quote! { { ::core::primitive::usize::MAX } },
        };
        (min_len, max_len)
    }
}

/// Parses and validates `#[fxfs_serialize(...)]` attributes on a struct or enum variant field.
fn parse_field_attrs(attrs: &[syn::Attribute]) -> syn::Result<FieldEncoding> {
    enum RawWith {
        Fixed,
        FixedSlice,
        Custom(syn::Path),
    }

    let mut with = None;
    let mut min_length = None;
    let mut max_length = None;
    for attr in attrs {
        if attr.path().is_ident("fxfs_serialize") {
            let mut parsed_any = false;
            attr.parse_nested_meta(|meta| {
                parsed_any = true;
                if meta.path.is_ident("with") {
                    if with.is_some() {
                        return Err(meta.error("duplicate `with` attribute"));
                    }
                    let value = meta.value()?;
                    let s: syn::LitStr = value.parse()?;
                    let parsed = match s.value().as_str() {
                        "fixed" => RawWith::Fixed,
                        "fixed_slice" => RawWith::FixedSlice,
                        _ => RawWith::Custom(s.parse::<syn::Path>()?),
                    };
                    with = Some(parsed);
                } else if meta.path.is_ident("min_length") {
                    if min_length.is_some() {
                        return Err(meta.error("duplicate `min_length` attribute"));
                    }
                    let value = meta.value()?;
                    let expr: syn::Expr = value.parse()?;
                    min_length = Some(expr);
                } else if meta.path.is_ident("max_length") {
                    if max_length.is_some() {
                        return Err(meta.error("duplicate `max_length` attribute"));
                    }
                    let value = meta.value()?;
                    let expr: syn::Expr = value.parse()?;
                    max_length = Some(expr);
                } else {
                    return Err(meta.error("unrecognized fxfs_serialize attribute"));
                }
                Ok(())
            })?;
            if !parsed_any {
                return Err(syn::Error::new_spanned(
                    attr,
                    "empty fxfs_serialize attribute is not allowed",
                ));
            }
        }
    }
    let length_bounds = if min_length.is_some() || max_length.is_some() {
        Some(LengthBounds { min_length, max_length })
    } else {
        None
    };
    match (with, length_bounds) {
        (None, None) => Ok(FieldEncoding::Default),
        (None, Some(bounds)) => Ok(FieldEncoding::Bounded(bounds)),
        (Some(RawWith::Fixed), None) => Ok(FieldEncoding::Fixed),
        (Some(RawWith::FixedSlice), bounds) => Ok(FieldEncoding::FixedSlice(bounds)),
        (Some(RawWith::Custom(path)), None) => Ok(FieldEncoding::Custom(path)),
        (Some(RawWith::Fixed | RawWith::Custom(_)), Some(bounds)) => {
            let expr = bounds
                .min_length
                .as_ref()
                .or(bounds.max_length.as_ref())
                .expect("LengthBounds has at least one bound");
            Err(syn::Error::new_spanned(
                expr,
                "`min_length`/`max_length` can only be combined with `with = \"fixed_slice\"`",
            ))
        }
    }
}

/// Generated expressions for a single field.
struct FieldCalls {
    serialize_stmt: TokenStream,
    deserialize_expr: TokenStream,
    size_expr: TokenStream,
    size_bounds_expr: TokenStream,
    fp_expr: TokenStream,
}

/// Builds the serialization, deserialization, size, and fingerprint expressions for a field of
/// type `ty` accessed via `access`.
fn field_calls(ty: &syn::Type, access: TokenStream, encoding: &FieldEncoding) -> FieldCalls {
    match encoding {
        FieldEncoding::Default => FieldCalls {
            serialize_stmt: quote! {
                <#ty as ::fxfs_serialization::FxfsSerialization>::serialize_into(
                    #access,
                    __writer,
                )?;
            },
            deserialize_expr: quote! {
                <#ty as ::fxfs_serialization::FxfsSerialization>::deserialize_from(__reader)?
            },
            size_expr: quote! {
                <#ty as ::fxfs_serialization::FxfsSerialization>::serialized_size(#access)
            },
            size_bounds_expr: quote! {
                <#ty as ::fxfs_serialization::FxfsSerialization>::SERIALIZED_SIZE_BOUNDS
            },
            fp_expr: quote! {
                <#ty as ::fxfs_serialization::FxfsSerialization>::fingerprint()
            },
        },
        FieldEncoding::Bounded(bounds) => {
            let (min_len, max_len) = bounds.tokens();
            FieldCalls {
                serialize_stmt: quote! {
                    <#ty as ::fxfs_serialization::bounded::BoundedLength>::serialize_bounded::<
                        #min_len,
                        #max_len,
                        _,
                    >(#access, __writer)?;
                },
                deserialize_expr: quote! {
                    <#ty as ::fxfs_serialization::bounded::BoundedLength>::deserialize_bounded::<
                        #min_len,
                        #max_len,
                        _,
                    >(__reader)?
                },
                size_expr: quote! {
                    <#ty as ::fxfs_serialization::FxfsSerialization>::serialized_size(#access)
                },
                size_bounds_expr: quote! {
                    ::fxfs_serialization::bounded::serialized_size_bounds::<
                        #ty,
                        #min_len,
                        #max_len,
                    >()
                },
                fp_expr: quote! {
                    ::fxfs_serialization::bounded::fingerprint::<#ty, #min_len, #max_len>()
                },
            }
        }
        FieldEncoding::FixedSlice(Some(bounds)) => {
            let (min_len, max_len) = bounds.tokens();
            FieldCalls {
                serialize_stmt: quote! {
                    ::fxfs_serialization::fixed_slice::serialize_into_bounded::<
                        #ty,
                        #min_len,
                        #max_len,
                        _,
                    >(#access, __writer)?;
                },
                deserialize_expr: quote! {
                    ::fxfs_serialization::fixed_slice::deserialize_from_bounded::<
                        #ty,
                        #min_len,
                        #max_len,
                        _,
                    >(__reader)?
                },
                size_expr: quote! {
                    ::fxfs_serialization::fixed_slice::serialized_size(#access)
                },
                size_bounds_expr: quote! {
                    ::fxfs_serialization::fixed_slice::serialized_size_bounds_bounded::<
                        #ty,
                        #min_len,
                        #max_len,
                    >()
                },
                fp_expr: quote! {
                    ::fxfs_serialization::fixed_slice::fingerprint_bounded::<
                        #ty,
                        #min_len,
                        #max_len,
                    >()
                },
            }
        }
        FieldEncoding::Fixed | FieldEncoding::FixedSlice(None) | FieldEncoding::Custom(_) => {
            let mod_path = match encoding {
                FieldEncoding::Fixed => quote! { ::fxfs_serialization::fixed },
                FieldEncoding::FixedSlice(None) => quote! { ::fxfs_serialization::fixed_slice },
                FieldEncoding::Custom(path) => quote! { #path },
                _ => unreachable!(),
            };
            FieldCalls {
                serialize_stmt: quote! {
                    #mod_path::serialize_into(#access, __writer)?;
                },
                deserialize_expr: quote! {
                    #mod_path::deserialize_from(__reader)?
                },
                size_expr: quote! {
                    #mod_path::serialized_size(#access)
                },
                size_bounds_expr: quote! {
                    #mod_path::serialized_size_bounds::<#ty>()
                },
                fp_expr: quote! {
                    #mod_path::fingerprint::<#ty>()
                },
            }
        }
    }
}

/// Collects the names of declared generic type parameters from `generics`.
fn declared_type_params(generics: &Generics) -> HashSet<Ident> {
    generics
        .params
        .iter()
        .filter_map(|param| match param {
            GenericParam::Type(type_param) => Some(type_param.ident.clone()),
            _ => None,
        })
        .collect()
}

/// Recursively walks `ty` and records any type parameter from `declared` that appears in `ty` into
/// `used`.
fn collect_type_params(ty: &Type, declared: &HashSet<Ident>, used: &mut HashSet<Ident>) {
    match ty {
        Type::Path(type_path) => {
            if let Some(qself) = &type_path.qself {
                collect_type_params(&qself.ty, declared, used);
            } else if type_path.path.leading_colon.is_none()
                && let Some(first) = type_path.path.segments.first()
                && declared.contains(&first.ident)
            {
                used.insert(first.ident.clone());
            }
            for segment in &type_path.path.segments {
                match &segment.arguments {
                    PathArguments::None => {}
                    PathArguments::AngleBracketed(args) => {
                        for arg in &args.args {
                            match arg {
                                GenericArgument::Type(inner) => {
                                    collect_type_params(inner, declared, used);
                                }
                                GenericArgument::AssocType(assoc) => {
                                    collect_type_params(&assoc.ty, declared, used);
                                }
                                _ => {}
                            }
                        }
                    }
                    PathArguments::Parenthesized(args) => {
                        for input in &args.inputs {
                            collect_type_params(&input.ty, declared, used);
                        }
                        if let ReturnType::Type(_, ret) = &args.output {
                            collect_type_params(ret, declared, used);
                        }
                    }
                }
            }
        }
        Type::Array(arr) => collect_type_params(&arr.elem, declared, used),
        Type::Group(group) => collect_type_params(&group.elem, declared, used),
        Type::Paren(paren) => collect_type_params(&paren.elem, declared, used),
        Type::Ptr(ptr) => collect_type_params(&ptr.elem, declared, used),
        Type::Reference(reference) => collect_type_params(&reference.elem, declared, used),
        Type::Slice(slice) => collect_type_params(&slice.elem, declared, used),
        Type::Tuple(tuple) => {
            for elem in &tuple.elems {
                collect_type_params(elem, declared, used);
            }
        }
        _ => {}
    }
}

/// Generic trait bounds accumulated across non-skipped struct or enum fields.
#[derive(Default)]
struct TraitBounds {
    /// Declared generic type parameters referenced by fields without `with` (require
    /// `::fxfs_serialization::FxfsSerialization`).
    fxfs_params: HashSet<Ident>,
    /// Additional where-clause predicates required by generic `with = "fixed"` and
    /// `with = "fixed_slice"` fields (such as `T: Fixed` or `Vec<T>: FixedSlice`).
    extra_predicates: Vec<syn::WherePredicate>,
}

/// Returns `true` if `ty` references at least one generic type parameter in `declared`.
fn type_uses_any_param(ty: &Type, declared: &HashSet<Ident>) -> bool {
    let mut found = HashSet::new();
    collect_type_params(ty, declared, &mut found);
    !found.is_empty()
}

/// Records the trait bounds required for a single field of type `ty` with encoding `encoding`.
///
/// - Fields without `with` add `FxfsSerialization` bounds to any referenced declared type params
///   (or a `BoundedLength` where-clause predicate when `min_length`/`max_length` is set).
/// - Fields with `with = "fixed"` or `with = "fixed_slice"` whose type references a declared type
///   param add a where-clause predicate for `Fixed` or `FixedSlice` on `ty` instead.
/// - Fields with a custom `with` module add no automatic bounds so foreign types can be adapted.
fn record_field_bounds(
    ty: &Type,
    encoding: &FieldEncoding,
    declared: &HashSet<Ident>,
    bounds: &mut TraitBounds,
) {
    match encoding {
        FieldEncoding::Fixed => {
            if type_uses_any_param(ty, declared) {
                bounds
                    .extra_predicates
                    .push(syn::parse_quote!(#ty: ::fxfs_serialization::fixed::Fixed));
            }
        }
        FieldEncoding::FixedSlice(_) => {
            if type_uses_any_param(ty, declared) {
                bounds
                    .extra_predicates
                    .push(syn::parse_quote!(#ty: ::fxfs_serialization::fixed_slice::FixedSlice));
            }
        }
        FieldEncoding::Custom(_) => {}
        FieldEncoding::Bounded(_) => {
            if type_uses_any_param(ty, declared) {
                bounds
                    .extra_predicates
                    .push(syn::parse_quote!(#ty: ::fxfs_serialization::bounded::BoundedLength));
            }
        }
        FieldEncoding::Default => collect_type_params(ty, declared, &mut bounds.fxfs_params),
    }
}

/// Applies accumulated [`TraitBounds`] to `generics`, leaving type parameters that only appear in
/// skipped enum variants or custom `with` fields unconstrained.
fn add_trait_bounds(mut generics: Generics, bounds: TraitBounds) -> Generics {
    for param in &mut generics.params {
        if let GenericParam::Type(ref mut type_param) = *param
            && bounds.fxfs_params.contains(&type_param.ident)
        {
            type_param.bounds.push(syn::parse_quote!(::fxfs_serialization::FxfsSerialization));
        }
    }
    if !bounds.extra_predicates.is_empty() {
        generics.make_where_clause().predicates.extend(bounds.extra_predicates);
    }
    generics
}

/// Builds `push_str` statements that append `items` to `__s`, separated by `","`.
fn push_comma_separated(items: impl IntoIterator<Item = TokenStream>) -> TokenStream {
    let mut stmts = Vec::new();
    for (i, item) in items.into_iter().enumerate() {
        if i != 0 {
            stmts.push(quote! { __s.push_str(","); });
        }
        stmts.push(item);
    }
    quote! { #(#stmts)* }
}

/// Code fragments generated for the fields of a struct or an enum variant.
struct ProcessedFields {
    /// Pattern fragments for destructuring enum variant fields (`ref __f0, ref __f1, ...` for
    /// tuple variants, or `field: ref __f0, ...` for struct variants so field names like `writer`
    /// or `reader` never shadow generated method parameters and `match *self` handles uninhabited
    /// enums without moving fields).
    patterns: Vec<TokenStream>,
    /// Statements that serialize each field in declaration order into `__writer`.
    serialize_stmts: Vec<TokenStream>,
    /// Expression that deserializes all fields in declaration order and constructs the struct or
    /// enum variant via `ctor_path`.
    construct_expr: TokenStream,
    /// Expressions computing the serialized byte size of each field.
    size_exprs: Vec<TokenStream>,
    /// Expressions computing the compile-time [`SerializedSizeBounds`] of each field.
    size_bounds_exprs: Vec<TokenStream>,
    /// Statements that append each field's fingerprint fragment (`name:Type` for named fields or
    /// `Type` for unnamed fields) to `__s`.
    fp_fields: Vec<TokenStream>,
}

/// Rejects any `#[fxfs_serialize(...)]` attributes on items where no attribute keys are supported.
fn reject_fxfs_serialize_attrs(attrs: &[syn::Attribute]) -> syn::Result<()> {
    for attr in attrs {
        if attr.path().is_ident("fxfs_serialize") {
            return Err(syn::Error::new_spanned(attr, "unrecognized fxfs_serialize attribute"));
        }
    }
    Ok(())
}

/// Generates serialization, deserialization, size, and fingerprint fragments for `fields`,
/// recording required generic trait bounds into `bounds`.
///
/// When `is_struct` is `true`, field accesses read from `&self.<field>`; when `false` (for enum
/// variants), field accesses read from the destructured synthetic pattern bindings (`__f0`, ...).
fn process_fields(
    fields: &Fields,
    ctor_path: TokenStream,
    is_struct: bool,
    declared: &HashSet<Ident>,
    bounds: &mut TraitBounds,
) -> syn::Result<ProcessedFields> {
    let mut patterns = Vec::new();
    let mut serialize_stmts = Vec::new();
    let mut deser_inits = Vec::new();
    let mut size_exprs = Vec::new();
    let mut size_bounds_exprs = Vec::new();
    let mut fp_fields = Vec::new();

    match fields {
        Fields::Named(named) => {
            for (i, field) in named.named.iter().enumerate() {
                let name = field.ident.as_ref().unwrap();
                let bind = Ident::new(&format!("__f{i}"), proc_macro2::Span::call_site());
                let encoding = parse_field_attrs(&field.attrs)?;
                record_field_bounds(&field.ty, &encoding, declared, bounds);
                let access = if is_struct {
                    quote! { &self.#name }
                } else {
                    quote! { #bind }
                };
                let FieldCalls {
                    serialize_stmt,
                    deserialize_expr,
                    size_expr,
                    size_bounds_expr,
                    fp_expr,
                } = field_calls(&field.ty, access, &encoding);

                patterns.push(quote! { #name: ref #bind });
                serialize_stmts.push(serialize_stmt);
                deser_inits.push(quote! {
                    #name: #deserialize_expr
                });
                size_exprs.push(size_expr);
                size_bounds_exprs.push(size_bounds_expr);
                let name_prefix = format!("{name}:");
                fp_fields.push(quote! {
                    __s.push_str(#name_prefix);
                    __s.push_str(&#fp_expr);
                });
            }
            let construct_expr = quote! { #ctor_path { #(#deser_inits),* } };
            Ok(ProcessedFields {
                patterns,
                serialize_stmts,
                construct_expr,
                size_exprs,
                size_bounds_exprs,
                fp_fields,
            })
        }
        Fields::Unnamed(unnamed) => {
            for (i, field) in unnamed.unnamed.iter().enumerate() {
                let idx = Index::from(i);
                let bind = Ident::new(&format!("__f{i}"), proc_macro2::Span::call_site());
                let encoding = parse_field_attrs(&field.attrs)?;
                record_field_bounds(&field.ty, &encoding, declared, bounds);
                let access = if is_struct {
                    quote! { &self.#idx }
                } else {
                    quote! { #bind }
                };
                let FieldCalls {
                    serialize_stmt,
                    deserialize_expr,
                    size_expr,
                    size_bounds_expr,
                    fp_expr,
                } = field_calls(&field.ty, access, &encoding);

                patterns.push(quote! { ref #bind });
                serialize_stmts.push(serialize_stmt);
                deser_inits.push(deserialize_expr);
                size_exprs.push(size_expr);
                size_bounds_exprs.push(size_bounds_expr);
                fp_fields.push(quote! { __s.push_str(&#fp_expr); });
            }
            let construct_expr = quote! { #ctor_path(#(#deser_inits),*) };
            Ok(ProcessedFields {
                patterns,
                serialize_stmts,
                construct_expr,
                size_exprs,
                size_bounds_exprs,
                fp_fields,
            })
        }
        Fields::Unit => Ok(ProcessedFields {
            patterns,
            serialize_stmts,
            construct_expr: ctor_path,
            size_exprs,
            size_bounds_exprs,
            fp_fields,
        }),
    }
}

/// Generates the `FxfsSerialization` implementation for a struct.
fn handle_struct(input: &DeriveInput, data: &DataStruct) -> syn::Result<TokenStream> {
    reject_fxfs_serialize_attrs(&input.attrs)?;
    let ident = &input.ident;
    let declared = declared_type_params(&input.generics);
    let mut bounds = TraitBounds::default();

    let ProcessedFields {
        serialize_stmts,
        construct_expr,
        size_exprs,
        size_bounds_exprs,
        fp_fields,
        ..
    } = process_fields(&data.fields, quote! { Self }, true, &declared, &mut bounds)?;

    let generics = add_trait_bounds(input.generics.clone(), bounds);
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    let fp_stmts = push_comma_separated(fp_fields);
    let fp_body = quote! {
        let mut __s = ::std::string::String::new();
        __s.push_str("struct {");
        #fp_stmts
        __s.push_str("}");
        __s
    };

    let size_body = if size_exprs.is_empty() {
        quote! { 0 }
    } else {
        quote! { #(#size_exprs)+* }
    };

    Ok(quote! {
        #[automatically_derived]
        impl #impl_generics ::fxfs_serialization::FxfsSerialization
            for #ident #ty_generics #where_clause
        {
            const SERIALIZED_SIZE_BOUNDS: ::fxfs_serialization::SerializedSizeBounds =
                ::fxfs_serialization::SerializedSizeBounds::ZERO #(.add(#size_bounds_exprs))*;

            #[inline]
            fn serialize_into<__FxfsWriter: ::fxfs_serialization::Writer>(
                &self,
                __writer: &mut __FxfsWriter,
            ) -> ::core::result::Result<(), ::fxfs_serialization::SerializeError> {
                #(#serialize_stmts)*
                ::core::result::Result::Ok(())
            }

            #[inline]
            fn deserialize_from<__FxfsReader: ::fxfs_serialization::Reader>(
                __reader: &mut __FxfsReader,
            ) -> ::core::result::Result<Self, ::fxfs_serialization::DeserializeError> {
                ::core::result::Result::Ok(#construct_expr)
            }

            #[inline]
            fn serialized_size(&self) -> u64 {
                if let ::core::option::Option::Some(__fixed) =
                    <Self as ::fxfs_serialization::FxfsSerialization>::SERIALIZED_SIZE_BOUNDS
                        .fixed_size()
                {
                    __fixed as u64
                } else {
                    #size_body
                }
            }

            fn fingerprint() -> ::std::string::String {
                #fp_body
            }
        }
    })
}

/// Returns the `SCREAMING_SNAKE_CASE` `*_SERIALIZED_SIZE_BOUNDS` constant name for enum variant
/// `var_name`, stripping any `r#` raw-identifier prefix and preserving leading underscores before
/// delegating to `heck`.
///
/// Preserving leading underscores prevents `heck` from turning valid Rust identifiers like `_64Bit`
/// or `_0` into invalid leading-digit identifiers (`64BIT_...`) that would panic in `Ident::new`,
/// and avoids collisions between variants such as `Foo` and `_Foo`.
fn variant_size_bounds_const_name(var_name: &Ident) -> String {
    let raw = var_name.to_string();
    let stripped = raw.strip_prefix("r#").unwrap_or(&raw);
    let leading_underscores = stripped.len() - stripped.trim_start_matches('_').len();
    format!(
        "{}{}_SERIALIZED_SIZE_BOUNDS",
        &stripped[..leading_underscores],
        heck::AsShoutySnakeCase(&stripped[leading_underscores..]),
    )
}

/// Generates the `FxfsSerialization` implementation for an enum.
///
/// Enum variants are numbered sequentially (`0u8`, `1u8`, ...) in declaration order up to tag
/// `250` (at most 251 variants) and encoded as a single `u8` tag followed by the variant's fields,
/// matching single-byte `bincode` `u32` varint tags without varint decoding overhead.
///
/// For each non-skipped variant, an inherent `<SCREAMING_SNAKE_VARIANT>_SERIALIZED_SIZE_BOUNDS`
/// associated constant (matching the enum's visibility) is also generated with the variant's
/// serialized size bounds including its 1-byte discriminant.
///
/// Variants annotated with `#[fxfs_serialize(skip)]` retain their position in the discriminant
/// sequence so that subsequent variants keep their on-disk tags, but attempting to serialize or
/// deserialize a skipped variant returns `SkippedVariant`. In `fingerprint()`, non-trailing skipped
/// variants are rendered as `"<skipped>"` while trailing skipped variants are omitted, matching
/// `type-fprint`.
fn handle_enum(input: &DeriveInput, data: &DataEnum) -> syn::Result<TokenStream> {
    reject_fxfs_serialize_attrs(&input.attrs)?;
    if data.variants.len() > 251 {
        return Err(syn::Error::new_spanned(
            &input.ident,
            "enums with more than 251 variants are not supported",
        ));
    }
    let ident = &input.ident;
    let vis = &input.vis;
    let declared = declared_type_params(&input.generics);
    let mut bounds = TraitBounds::default();

    let mut serialize_arms = Vec::new();
    let mut deserialize_arms = Vec::new();
    let mut size_arms = Vec::new();
    let mut variant_const_idents = Vec::new();
    let mut variant_bounds_consts = Vec::new();
    let mut seen_const_names = HashSet::new();
    let mut variant_fps: Vec<Option<TokenStream>> = Vec::new();

    for (tag, variant) in data.variants.iter().enumerate() {
        let var_name = &variant.ident;
        let tag_u8 = tag as u8;

        let mut skip = false;
        for attr in &variant.attrs {
            if attr.path().is_ident("fxfs_serialize") {
                let mut parsed_any = false;
                attr.parse_nested_meta(|meta| {
                    parsed_any = true;
                    if meta.path.is_ident("skip") {
                        if !meta.input.is_empty() && !meta.input.peek(syn::Token![,]) {
                            return Err(meta.error("skip does not accept a value or arguments"));
                        }
                        skip = true;
                    } else {
                        return Err(meta.error("unrecognized fxfs_serialize attribute"));
                    }
                    Ok(())
                })?;
                if !parsed_any {
                    return Err(syn::Error::new_spanned(
                        attr,
                        "empty fxfs_serialize attribute is not allowed",
                    ));
                }
            }
        }

        if skip {
            for field in &variant.fields {
                reject_fxfs_serialize_attrs(&field.attrs)?;
            }
            serialize_arms.push(quote! {
                Self::#var_name { .. } => {
                    ::core::result::Result::Err(
                        ::fxfs_serialization::SerializeError::SkippedVariant,
                    )
                }
            });
            deserialize_arms.push(quote! {
                #tag_u8 => {
                    ::core::result::Result::Err(
                        ::fxfs_serialization::DeserializeError::SkippedVariant,
                    )
                }
            });
            size_arms.push(quote! {
                Self::#var_name { .. } => 0,
            });
            variant_fps.push(None);
            continue;
        }

        let ProcessedFields {
            patterns,
            serialize_stmts,
            construct_expr,
            size_exprs,
            size_bounds_exprs,
            fp_fields,
        } = process_fields(
            &variant.fields,
            quote! { Self::#var_name },
            false,
            &declared,
            &mut bounds,
        )?;
        let const_name = variant_size_bounds_const_name(var_name);
        if !seen_const_names.insert(const_name.clone()) {
            return Err(syn::Error::new_spanned(
                var_name,
                format!("duplicate generated variant size-bounds constant `{const_name}`"),
            ));
        }
        let const_ident = Ident::new(&const_name, var_name.span());
        let doc = format!(
            concat!(
                "Serialized size bounds of the `{}::{}` variant ",
                "(including its 1-byte discriminant).",
            ),
            ident, var_name,
        );
        variant_bounds_consts.push(quote! {
            #[doc = #doc]
            #vis const #const_ident: ::fxfs_serialization::SerializedSizeBounds =
                ::fxfs_serialization::SerializedSizeBounds::fixed(1)
                    #(.add(#size_bounds_exprs))*;
        });
        variant_const_idents.push(const_ident);

        let pat = match &variant.fields {
            Fields::Unit => quote! { Self::#var_name },
            Fields::Unnamed(_) => quote! { Self::#var_name(#(#patterns),*) },
            Fields::Named(_) => quote! { Self::#var_name { #(#patterns),* } },
        };

        serialize_arms.push(quote! {
            #pat => {
                <u8 as ::fxfs_serialization::FxfsSerialization>::serialize_into(
                    &#tag_u8,
                    __writer,
                )?;
                #(#serialize_stmts)*
                ::core::result::Result::Ok(())
            }
        });

        deserialize_arms.push(quote! {
            #tag_u8 => ::core::result::Result::Ok(#construct_expr),
        });

        size_arms.push(quote! {
            #pat => 1 #(+ #size_exprs)*,
        });

        let var_name_str = var_name.to_string();
        let fp_stmt = if fp_fields.is_empty() {
            quote! { __s.push_str(#var_name_str); }
        } else {
            let var_open = format!("{var_name}(");
            let fp_field_stmts = push_comma_separated(fp_fields);
            quote! {
                __s.push_str(#var_open);
                #fp_field_stmts
                __s.push_str(")");
            }
        };
        variant_fps.push(Some(fp_stmt));
    }

    let generics = add_trait_bounds(input.generics.clone(), bounds);
    let (impl_generics, ty_generics, where_clause) = generics.split_for_impl();

    let size_bounds_const = match variant_const_idents.as_slice() {
        [] => quote! { ::fxfs_serialization::SerializedSizeBounds::unbounded(1) },
        [first, rest @ ..] => quote! {
            Self::#first #(.union(Self::#rest))*
        },
    };
    let variant_bounds_impl = if variant_bounds_consts.is_empty() {
        quote! {}
    } else {
        quote! {
            #[allow(dead_code)]
            impl #impl_generics #ident #ty_generics #where_clause {
                #(#variant_bounds_consts)*
            }
        }
    };

    // Trailing skipped variants do not affect earlier variant tags and are omitted from the
    // fingerprint to match `type-fprint`.
    while matches!(variant_fps.last(), Some(None)) {
        variant_fps.pop();
    }

    let fp_stmts = push_comma_separated(
        variant_fps.into_iter().map(|v| v.unwrap_or_else(|| quote! { __s.push_str("<skipped>"); })),
    );
    let fp_body = quote! {
        let mut __s = ::std::string::String::new();
        __s.push_str("enum {");
        #fp_stmts
        __s.push_str("}");
        __s
    };

    Ok(quote! {
        #variant_bounds_impl

        #[automatically_derived]
        impl #impl_generics ::fxfs_serialization::FxfsSerialization
            for #ident #ty_generics #where_clause
        {
            const SERIALIZED_SIZE_BOUNDS: ::fxfs_serialization::SerializedSizeBounds =
                #size_bounds_const;

            #[inline]
            fn serialize_into<__FxfsWriter: ::fxfs_serialization::Writer>(
                &self,
                __writer: &mut __FxfsWriter,
            ) -> ::core::result::Result<(), ::fxfs_serialization::SerializeError> {
                match *self {
                    #(#serialize_arms)*
                }
            }

            #[inline]
            fn deserialize_from<__FxfsReader: ::fxfs_serialization::Reader>(
                __reader: &mut __FxfsReader,
            ) -> ::core::result::Result<Self, ::fxfs_serialization::DeserializeError> {
                let __tag = <u8 as ::fxfs_serialization::FxfsSerialization>::deserialize_from(
                    __reader,
                )?;
                match __tag {
                    #(#deserialize_arms)*
                    _ => ::core::result::Result::Err(
                        ::fxfs_serialization::DeserializeError::InvalidEnumTag,
                    ),
                }
            }

            #[inline]
            fn serialized_size(&self) -> u64 {
                if let ::core::option::Option::Some(__fixed) =
                    <Self as ::fxfs_serialization::FxfsSerialization>::SERIALIZED_SIZE_BOUNDS
                        .fixed_size()
                {
                    __fixed as u64
                } else {
                    match *self {
                        #(#size_arms)*
                    }
                }
            }

            fn fingerprint() -> ::std::string::String {
                #fp_body
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn derive_err(input: TokenStream) -> String {
        let parsed: DeriveInput = syn::parse2(input).expect("failed to parse test input");
        derive_fxfs_serialization_impl(&parsed).expect_err("expected derive error").to_string()
    }

    #[test]
    fn test_union_rejected() {
        let err = derive_err(quote! {
            union MyUnion {
                a: u32,
                b: f32,
            }
        });
        assert!(err.contains("unions are not supported"), "unexpected error: {err}");
    }

    #[test]
    fn test_too_many_enum_variants_rejected() {
        let variants: Vec<Ident> = (0..252)
            .map(|i| Ident::new(&format!("V{i}"), proc_macro2::Span::call_site()))
            .collect();
        let err = derive_err(quote! {
            enum TooBig {
                #(#variants),*
            }
        });
        assert!(
            err.contains("enums with more than 251 variants are not supported"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_unrecognized_attrs_on_containers_and_fields() {
        // Container-level attribute on struct
        let err = derive_err(quote! {
            #[fxfs_serialize(unknown)]
            struct BadStruct(u32);
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Container-level attribute on enum
        let err = derive_err(quote! {
            #[fxfs_serialize(unknown)]
            enum BadEnum { A }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Named struct field attribute
        let err = derive_err(quote! {
            struct BadNamed {
                #[fxfs_serialize(unknown)]
                x: u32,
            }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Unnamed struct field attribute
        let err = derive_err(quote! {
            struct BadTuple(#[fxfs_serialize(unknown)] u32);
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Enum variant unrecognized attribute
        let err = derive_err(quote! {
            enum BadVariant {
                #[fxfs_serialize(unknown)]
                A,
            }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Field of normal enum variant
        let err = derive_err(quote! {
            enum BadVariantField {
                A {
                    #[fxfs_serialize(unknown)]
                    x: u32,
                }
            }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        // Field of skipped enum variant (must not be silently ignored)
        let err = derive_err(quote! {
            enum BadSkippedNamedField {
                #[fxfs_serialize(skip)]
                A {
                    #[fxfs_serialize(typo)]
                    x: u32,
                }
            }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");

        let err = derive_err(quote! {
            enum BadSkippedTupleField {
                #[fxfs_serialize(skip)]
                A(#[fxfs_serialize(typo)] u32),
            }
        });
        assert!(err.contains("unrecognized fxfs_serialize attribute"), "unexpected error: {err}");
    }

    #[test]
    fn test_empty_and_malformed_variant_attrs_rejected() {
        let err = derive_err(quote! {
            enum EmptyAttr {
                #[fxfs_serialize()]
                A,
            }
        });
        assert!(
            err.contains("empty fxfs_serialize attribute is not allowed"),
            "unexpected error: {err}"
        );

        let err = derive_err(quote! {
            enum BareAttr {
                #[fxfs_serialize]
                A,
            }
        });
        assert!(err.contains("expected attribute arguments"), "unexpected error: {err}");

        let err = derive_err(quote! {
            enum SkipWithValue {
                #[fxfs_serialize(skip = true)]
                A,
            }
        });
        assert!(
            err.contains("skip does not accept a value or arguments"),
            "unexpected error: {err}"
        );

        let err = derive_err(quote! {
            enum SkipWithArgs {
                #[fxfs_serialize(skip(foo))]
                A,
            }
        });
        assert!(
            err.contains("skip does not accept a value or arguments"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_empty_and_duplicate_field_attrs_rejected() {
        let err = derive_err(quote! {
            struct EmptyFieldAttr {
                #[fxfs_serialize()]
                x: u32,
            }
        });
        assert!(
            err.contains("empty fxfs_serialize attribute is not allowed"),
            "unexpected error: {err}"
        );

        let err = derive_err(quote! {
            struct DupWithAttr {
                #[fxfs_serialize(with = "fixed", with = "fixed")]
                x: u32,
            }
        });
        assert!(err.contains("duplicate `with` attribute"), "unexpected error: {err}");

        let err = derive_err(quote! {
            struct DupMinLenAttr {
                #[fxfs_serialize(min_length = 1, min_length = 2)]
                x: String,
            }
        });
        assert!(err.contains("duplicate `min_length` attribute"), "unexpected error: {err}");

        let err = derive_err(quote! {
            struct DupMaxLenAttr {
                #[fxfs_serialize(max_length = 10, max_length = 20)]
                x: String,
            }
        });
        assert!(err.contains("duplicate `max_length` attribute"), "unexpected error: {err}");

        let err = derive_err(quote! {
            struct WithFixedAndMaxLen {
                #[fxfs_serialize(with = "fixed", max_length = 10)]
                x: u64,
            }
        });
        assert!(
            err.contains(
                "`min_length`/`max_length` can only be combined with `with = \"fixed_slice\"`"
            ),
            "unexpected error: {err}"
        );

        let err = derive_err(quote! {
            struct WithCustomAndMinLen {
                #[fxfs_serialize(with = "my_mod")]
                #[fxfs_serialize(min_length = 1)]
                x: Vec<u32>,
            }
        });
        assert!(
            err.contains(
                "`min_length`/`max_length` can only be combined with `with = \"fixed_slice\"`"
            ),
            "unexpected error: {err}"
        );

        // Colliding generated SCREAMING_SNAKE_CASE variant size-bounds constant names fail cleanly.
        let err = derive_err(quote! {
            enum CollidingVariants {
                IOError,
                IoError,
            }
        });
        assert!(
            err.contains(
                "duplicate generated variant size-bounds constant `IO_ERROR_SERIALIZED_SIZE_BOUNDS`"
            ),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn test_variant_size_bounds_const_name() {
        let name = |s: &str| {
            let ident: Ident = syn::parse_str(s).unwrap();
            variant_size_bounds_const_name(&ident)
        };
        assert_eq!(name("None"), "NONE_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("VerifiedAttribute"), "VERIFIED_ATTRIBUTE_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(
            name("EncryptedCasefoldChild"),
            "ENCRYPTED_CASEFOLD_CHILD_SERIALIZED_SIZE_BOUNDS"
        );
        assert_eq!(name("OverwritePartial"), "OVERWRITE_PARTIAL_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("DataChecksums"), "DATA_CHECKSUMS_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("Sha256"), "SHA256_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("Sha512"), "SHA512_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("F2fs"), "F2FS_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("FscryptInoLblk32File"), "FSCRYPT_INO_LBLK32_FILE_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("IOError"), "IO_ERROR_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("UTF8String"), "UTF8_STRING_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("r#Match"), "MATCH_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("_64Bit"), "_64BIT_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("_0"), "_0_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("_Foo"), "_FOO_SERIALIZED_SIZE_BOUNDS");
        assert_eq!(name("__"), "___SERIALIZED_SIZE_BOUNDS");

        // Ensure macro expansion succeeds without panicking in `Ident::new` for leading-underscore
        // variants (including digit-prefixed stems and `Foo` / `_Foo` pairs).
        let parsed: DeriveInput = syn::parse2(quote! {
            enum UnderscoreVariants {
                _64Bit,
                _0(u32),
                Foo,
                _Foo,
                __,
            }
        })
        .unwrap();
        assert!(derive_fxfs_serialization_impl(&parsed).is_ok());
    }

    #[test]
    fn test_length_bound_const_exprs_accepted() {
        let parsed: DeriveInput = syn::parse2(quote! {
            struct BoundedFields {
                #[fxfs_serialize(min_length = 1, max_length = 255)]
                both: String,
                #[fxfs_serialize(min_length = 1)]
                min_only: String,
                #[fxfs_serialize(max_length = MAX_XATTR_NAME_SIZE)]
                max_only: Vec<u8>,
                #[fxfs_serialize(min_length = 1, max_length = fio::MAX_PATH_LENGTH as usize)]
                cast_expr: Box<[u8]>,
                #[fxfs_serialize(with = "fixed_slice", max_length = 501)]
                fixed_slice_max: Vec<u64>,
                #[fxfs_serialize(with = "fixed_slice", min_length = 1, max_length = 8)]
                fixed_slice_both: Box<[u32]>,
            }
        })
        .unwrap();
        assert!(derive_fxfs_serialization_impl(&parsed).is_ok());
    }

    #[test]
    fn test_251_variants_accepted() {
        let variants: Vec<Ident> = (0..251)
            .map(|i| Ident::new(&format!("V{i}"), proc_macro2::Span::call_site()))
            .collect();
        let parsed: DeriveInput = syn::parse2(quote! {
            enum MaxValid {
                #(#variants),*
            }
        })
        .unwrap();
        assert!(derive_fxfs_serialization_impl(&parsed).is_ok());
    }
}
