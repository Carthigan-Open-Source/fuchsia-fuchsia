// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{Attribute, Data, DeriveInput, Fields, Path, Type, parse_quote, parse2};

/// Derives `RcuDroppable` for types with no custom `Drop` implementation whose fields are all
/// `RcuDroppable` (or whose container is marked `#[rcu_droppable(copy)]` and implements
/// `Copy + Send + 'static`).
#[proc_macro_derive(RcuDroppable, attributes(rcu_droppable))]
pub fn derive_rcu_droppable(input: TokenStream) -> TokenStream {
    derive_rcu_droppable_impl(input.into(), parse_quote!(::fuchsia_rcu::RcuDroppable))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

// Re-exported by `fuchsia_rcu_traits` as `RcuDroppable` so callers depending only on
// `fuchsia_rcu_traits` resolve the trait through `::fuchsia_rcu_traits`.

/// Derives `RcuDroppable` for types with no custom `Drop` implementation whose fields are all
/// `RcuDroppable` (or whose container is marked `#[rcu_droppable(copy)]` and implements
/// `Copy + Send + 'static`).
#[proc_macro_derive(RcuDroppableFromTraits, attributes(rcu_droppable))]
pub fn derive_rcu_droppable_from_traits(input: TokenStream) -> TokenStream {
    derive_rcu_droppable_impl(input.into(), parse_quote!(::fuchsia_rcu_traits::RcuDroppable))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn parse_is_copy_attr(attrs: &[Attribute]) -> syn::Result<bool> {
    let mut is_copy = false;

    for attr in attrs {
        if !attr.path().is_ident("rcu_droppable") {
            continue;
        }
        let mut seen_meta = false;
        attr.parse_nested_meta(|meta| {
            seen_meta = true;
            if meta.path.is_ident("copy") {
                if is_copy {
                    return Err(meta.error("duplicate `copy` attribute"));
                }
                is_copy = true;
                Ok(())
            } else {
                Err(meta.error("unsupported `rcu_droppable` attribute; expected `copy`"))
            }
        })?;
        if !seen_meta {
            return Err(syn::Error::new_spanned(
                attr,
                "empty `rcu_droppable` attribute; expected `copy`",
            ));
        }
    }

    Ok(is_copy)
}

fn reject_helper_attrs(attrs: &[Attribute]) -> syn::Result<()> {
    for attr in attrs {
        if attr.path().is_ident("rcu_droppable") {
            return Err(syn::Error::new_spanned(
                attr,
                "`#[rcu_droppable(...)]` is only supported on the container type, not on fields or variants",
            ));
        }
    }
    Ok(())
}

fn collect_field_types<'a>(fields: &'a Fields, out: &mut Vec<&'a Type>) -> syn::Result<()> {
    for field in fields {
        reject_helper_attrs(&field.attrs)?;
        out.push(&field.ty);
    }
    Ok(())
}

fn derive_rcu_droppable_impl(input: TokenStream2, trait_path: Path) -> syn::Result<TokenStream2> {
    let input: DeriveInput = parse2(input)?;
    let name = &input.ident;
    let is_copy = parse_is_copy_attr(&input.attrs)?;

    let mut field_types = Vec::new();
    match &input.data {
        Data::Struct(data_struct) => {
            collect_field_types(&data_struct.fields, &mut field_types)?;
        }
        Data::Enum(data_enum) => {
            for variant in &data_enum.variants {
                reject_helper_attrs(&variant.attrs)?;
                collect_field_types(&variant.fields, &mut field_types)?;
            }
        }
        Data::Union(_) => {
            return Err(syn::Error::new_spanned(name, "RcuDroppable cannot be derived for unions"));
        }
    }

    let (impl_generics, ty_generics, orig_where_clause) = input.generics.split_for_impl();

    let mut impl_where_clause = orig_where_clause.cloned().unwrap_or_else(|| syn::WhereClause {
        where_token: Default::default(),
        predicates: Default::default(),
    });

    if is_copy {
        impl_where_clause
            .predicates
            .push(parse_quote!(Self: ::core::marker::Copy + ::core::marker::Send + 'static));
    } else {
        for ty in field_types {
            impl_where_clause.predicates.push(parse_quote!(#ty: #trait_path));
        }
        // Explicitly require `Self: 'static` so generic parameters that appear only inside
        // projections (e.g. `T::Assoc`) do not fail with E0310.
        impl_where_clause.predicates.push(parse_quote!(Self: 'static));
    }

    let must_not_impl_drop = format_ident!("{}MustNotImplDrop", name);

    Ok(quote! {
        #[allow(
            deprecated,
            private_bounds,
            non_local_definitions,
            non_camel_case_types,
            single_use_lifetimes
        )]
        const _: () = {
            trait #must_not_impl_drop {}
            #[allow(drop_bounds)]
            impl<__T: ?::core::marker::Sized + ::core::ops::Drop> #must_not_impl_drop for __T {}
            impl #impl_generics #must_not_impl_drop for #name #ty_generics #orig_where_clause {}

            #[automatically_derived]
            // SAFETY: `#name` does not implement `Drop` (enforced by `#must_not_impl_drop`), and
            // either `Self: Copy + Send + 'static` or all fields implement `RcuDroppable` as
            // enforced by the generated `where` clause bounds.
            unsafe impl #impl_generics #trait_path for #name #ty_generics #impl_where_clause {}
        };
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::{Expr, File, Item, ItemImpl, Stmt};

    fn parse_generated_impls(tokens: TokenStream2) -> Vec<ItemImpl> {
        let file: File = parse2(tokens).expect("generated tokens must parse as valid Rust");
        let [Item::Const(item_const)] = file.items.as_slice() else {
            panic!("expected a single const block");
        };
        let Expr::Block(expr_block) = item_const.expr.as_ref() else {
            panic!("expected a block expression inside const");
        };
        expr_block
            .block
            .stmts
            .iter()
            .filter_map(|stmt| match stmt {
                Stmt::Item(Item::Impl(item_impl)) => Some(item_impl.clone()),
                _ => None,
            })
            .collect()
    }

    fn where_predicates(item_impl: &ItemImpl) -> Vec<String> {
        item_impl
            .generics
            .where_clause
            .iter()
            .flat_map(|wc| wc.predicates.iter())
            .map(|p| quote!(#p).to_string())
            .collect()
    }

    #[test]
    fn rejects_invalid_container_attrs() {
        let trait_path: Path = parse_quote!(::fuchsia_rcu::RcuDroppable);
        let cases = [
            (
                quote! {
                    #[rcu_droppable(copy, copy)]
                    struct DupInline(u32);
                },
                "duplicate `copy`",
            ),
            (
                quote! {
                    #[rcu_droppable(copy)]
                    #[rcu_droppable(copy)]
                    struct DupSeparate(u32);
                },
                "duplicate `copy`",
            ),
            (
                quote! {
                    #[rcu_droppable(unknown)]
                    struct UnknownAttr(u32);
                },
                "unsupported `rcu_droppable` attribute",
            ),
            (
                quote! {
                    #[rcu_droppable()]
                    struct EmptyAttr(u32);
                },
                "empty `rcu_droppable` attribute",
            ),
        ];

        for (input, expected_err) in cases {
            let err = derive_rcu_droppable_impl(input, trait_path.clone())
                .expect_err("invalid container attribute should be rejected");
            assert!(
                err.to_string().contains(expected_err),
                "unexpected error `{err}`; expected `{expected_err}`"
            );
        }
    }

    #[test]
    fn rejects_field_and_variant_attrs() {
        let trait_path: Path = parse_quote!(::fuchsia_rcu::RcuDroppable);
        let cases = [
            quote! {
                struct NamedField {
                    #[rcu_droppable(copy)]
                    x: u32,
                }
            },
            quote! {
                struct TupleField(#[rcu_droppable(copy)] u32);
            },
            quote! {
                enum VariantAttr {
                    #[rcu_droppable(copy)]
                    A(u32),
                }
            },
            quote! {
                enum VariantFieldAttr {
                    A {
                        #[rcu_droppable(copy)]
                        x: u32,
                    },
                }
            },
        ];

        for input in cases {
            let err = derive_rcu_droppable_impl(input, trait_path.clone())
                .expect_err("field/variant helper attribute should be rejected");
            assert!(
                err.to_string().contains("only supported on the container type"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn rejects_union() {
        let trait_path: Path = parse_quote!(::fuchsia_rcu::RcuDroppable);
        let err = derive_rcu_droppable_impl(
            quote! {
                union RawUnion {
                    a: u32,
                    b: u64,
                }
            },
            trait_path,
        )
        .expect_err("union should be rejected");
        assert!(
            err.to_string().contains("RcuDroppable cannot be derived for unions"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn rejects_copy_union() {
        let trait_path: Path = parse_quote!(::fuchsia_rcu::RcuDroppable);
        let err = derive_rcu_droppable_impl(
            quote! {
                #[rcu_droppable(copy)]
                union CopyUnion {
                    a: u32,
                    b: u64,
                }
            },
            trait_path,
        )
        .expect_err("union should be rejected even with copy attribute");
        assert!(
            err.to_string().contains("RcuDroppable cannot be derived for unions"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn generates_drop_guard_and_field_bounds() {
        let tokens = derive_rcu_droppable_impl(
            quote! {
                struct Holder<T: Clone, U>(Option<T>, PhantomData<U>)
                where
                    T: Eq;
            },
            parse_quote!(::fuchsia_rcu::RcuDroppable),
        )
        .expect("derive should succeed");

        let impls = parse_generated_impls(tokens);
        assert_eq!(impls.len(), 3);

        // Blanket Drop guard accepts ?Sized types and targets `HolderMustNotImplDrop`.
        let drop_guard_impl = &impls[0];
        let drop_guard = quote!(#drop_guard_impl).to_string();
        assert!(drop_guard.contains("? :: core :: marker :: Sized + :: core :: ops :: Drop"));
        let (guard_trait_0, _) = impls[0].trait_.as_ref().expect("expected guard trait impl");
        let (guard_trait_1, _) = impls[1].trait_.as_ref().expect("expected guard trait impl");
        assert_eq!(quote!(#guard_trait_0).to_string(), "HolderMustNotImplDrop");
        assert_eq!(quote!(#guard_trait_1).to_string(), "HolderMustNotImplDrop");
        let guard_self_ty = &impls[1].self_ty;
        assert_eq!(quote!(#guard_self_ty).to_string(), "Holder < T , U >");

        // Container Drop guard uses only the original where clause, not field RcuDroppable bounds.
        assert_eq!(where_predicates(&impls[1]), vec!["T : Eq"]);

        // Final unsafe impl constrains field types and `Self: 'static`, not raw type params.
        assert!(impls[2].unsafety.is_some());
        let (trait_path, _) = impls[2].trait_.as_ref().expect("expected trait impl");
        assert_eq!(quote!(#trait_path).to_string(), ":: fuchsia_rcu :: RcuDroppable");
        assert_eq!(
            where_predicates(&impls[2]),
            vec![
                "T : Eq",
                "Option < T > : :: fuchsia_rcu :: RcuDroppable",
                "PhantomData < U > : :: fuchsia_rcu :: RcuDroppable",
                "Self : 'static",
            ]
        );
    }

    #[test]
    fn generates_traits_crate_path() {
        let tokens = derive_rcu_droppable_impl(
            quote! {
                struct Simple(u32);
            },
            parse_quote!(::fuchsia_rcu_traits::RcuDroppable),
        )
        .expect("derive should succeed");

        let impls = parse_generated_impls(tokens);
        assert_eq!(impls.len(), 3);
        let (trait_path, _) = impls[2].trait_.as_ref().expect("expected trait impl");
        assert_eq!(quote!(#trait_path).to_string(), ":: fuchsia_rcu_traits :: RcuDroppable");
        assert_eq!(
            where_predicates(&impls[2]),
            vec!["u32 : :: fuchsia_rcu_traits :: RcuDroppable", "Self : 'static"]
        );
    }

    #[test]
    fn generates_copy_bounds_and_omits_field_bounds() {
        let tokens = derive_rcu_droppable_impl(
            quote! {
                #[rcu_droppable(copy)]
                struct CopyHolder<T>(ForeignCopy, PhantomData<T>)
                where
                    T: Eq;
            },
            parse_quote!(::fuchsia_rcu_traits::RcuDroppable),
        )
        .expect("copy struct derive should succeed");

        let impls = parse_generated_impls(tokens);
        assert_eq!(impls.len(), 3);

        // Container Drop guard preserves only the original where clause.
        assert_eq!(where_predicates(&impls[1]), vec!["T : Eq"]);

        // Final unsafe impl preserves `where` predicates and replaces field bounds with Copy+Send+'static.
        assert!(impls[2].unsafety.is_some());
        let (trait_path, _) = impls[2].trait_.as_ref().expect("expected trait impl");
        assert_eq!(quote!(#trait_path).to_string(), ":: fuchsia_rcu_traits :: RcuDroppable");
        assert_eq!(
            where_predicates(&impls[2]),
            vec![
                "T : Eq",
                "Self : :: core :: marker :: Copy + :: core :: marker :: Send + 'static",
            ]
        );
    }

    #[test]
    fn generates_enum_variant_field_bounds() {
        let tokens = derive_rcu_droppable_impl(
            quote! {
                enum Choice<T, U> {
                    Unit,
                    Tuple(T, u32),
                    Struct { left: U, right: Option<T> },
                }
            },
            parse_quote!(::fuchsia_rcu::RcuDroppable),
        )
        .expect("enum derive should succeed");

        let impls = parse_generated_impls(tokens);
        assert_eq!(impls.len(), 3);
        let (trait_path, _) = impls[2].trait_.as_ref().expect("expected trait impl");
        assert_eq!(quote!(#trait_path).to_string(), ":: fuchsia_rcu :: RcuDroppable");
        assert_eq!(
            where_predicates(&impls[2]),
            vec![
                "T : :: fuchsia_rcu :: RcuDroppable",
                "u32 : :: fuchsia_rcu :: RcuDroppable",
                "U : :: fuchsia_rcu :: RcuDroppable",
                "Option < T > : :: fuchsia_rcu :: RcuDroppable",
                "Self : 'static",
            ]
        );
    }
}
