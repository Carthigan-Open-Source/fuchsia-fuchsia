// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use proc_macro::TokenStream;
use proc_macro2::TokenStream as TokenStream2;
use quote::{format_ident, quote};
use syn::{Data, DeriveInput, Path, Type, parse_quote, parse2};

/// Derives `RcuDroppable` for types with no custom `Drop` implementation whose fields are all
/// `RcuDroppable`.
#[proc_macro_derive(RcuDroppable)]
pub fn derive_rcu_droppable(input: TokenStream) -> TokenStream {
    derive_rcu_droppable_impl(input.into(), parse_quote!(::fuchsia_rcu::RcuDroppable))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

// Re-exported by `fuchsia_rcu_traits` as `RcuDroppable` so callers depending only on
// `fuchsia_rcu_traits` resolve the trait through `::fuchsia_rcu_traits`.

/// Derives `RcuDroppable` for types with no custom `Drop` implementation whose fields are all
/// `RcuDroppable`.
#[proc_macro_derive(RcuDroppableFromTraits)]
pub fn derive_rcu_droppable_from_traits(input: TokenStream) -> TokenStream {
    derive_rcu_droppable_impl(input.into(), parse_quote!(::fuchsia_rcu_traits::RcuDroppable))
        .unwrap_or_else(syn::Error::into_compile_error)
        .into()
}

fn derive_rcu_droppable_impl(input: TokenStream2, trait_path: Path) -> syn::Result<TokenStream2> {
    let input: DeriveInput = parse2(input)?;
    let name = &input.ident;

    let mut field_types: Vec<&Type> = Vec::new();
    match &input.data {
        Data::Struct(data_struct) => {
            field_types.extend(data_struct.fields.iter().map(|f| &f.ty));
        }
        Data::Enum(data_enum) => {
            for variant in &data_enum.variants {
                field_types.extend(variant.fields.iter().map(|f| &f.ty));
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

    for ty in field_types {
        impl_where_clause.predicates.push(parse_quote!(#ty: #trait_path));
    }
    // Explicitly require `Self: 'static` so generic parameters that appear only inside
    // projections (e.g. `T::Assoc`) do not fail with E0310.
    impl_where_clause.predicates.push(parse_quote!(Self: 'static));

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
            // all fields implement `RcuDroppable` as enforced by the generated `where` clause
            // bounds.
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
