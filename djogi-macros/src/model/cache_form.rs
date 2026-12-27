//! `impl WireForm for {Model}` — how a model is written to a cache backend or
//! snapshot.
//!
//! The columns are written one after another, in declaration order, through
//! `::djogi::cache::CacheColumn`; a `#[field(cache_json)]` column is written as
//! JSON text. Serde attributes on the model therefore shape its JSON without
//! changing the cache form.
//!
//! `SCHEMA` is composed from the table, the column names and each column type's
//! own constant, so a change of a document or of a foreign key's target is seen.
//!
//! The impl's bounds hold only when every column has a form. They are written
//! `for<'a> T: Bound`, which the compiler checks where the impl is used rather
//! than where it is declared: a model that stays in L1 compiles unchanged, and
//! one that reaches a backend is an error naming the column.
//!
//! Generated names start with `__`: a model or column type may be called `A`.

use proc_macro2::{TokenStream, TokenTree};
use quote::{format_ident, quote, quote_spanned};
use syn::{
    Attribute, ItemStruct, Meta, Path, Token, parse::ParseStream, punctuated::Punctuated,
    spanned::Spanned,
};

use super::attrs::FieldAttrs;
use super::formatting::last_segment_is;
use super::sql_bind::WrapperShape;
use super::storage::StorageFields;

pub fn expand(
    struct_item: &ItemStruct,
    field_attrs: &[FieldAttrs],
    storage: &StorageFields,
) -> syn::Result<TokenStream> {
    let columns = struct_item.fields.iter().flat_map(|field| &field.attrs);
    if let Some(version) = struct_item
        .attrs
        .iter()
        .chain(columns)
        .find(|attr| attr.path().is_ident("cache_schema"))
    {
        return Err(syn::Error::new_spanned(
            &version.meta,
            "`#[cache_schema(...)]` has no effect on a model or its columns: put the version on \
             a field of the document type",
        ));
    }

    let model = &struct_item.ident;
    let support = quote!(::djogi::__private::cache_column);
    let serde = quote!(::djogi::__private::serde);

    let mut bounds = Vec::new();
    let mut shapes = Vec::new();
    let mut writes = Vec::new();
    let mut reads = Vec::new();
    let mut names = Vec::new();
    let mut hidden = Vec::new();

    for (declared, field) in struct_item.fields.iter().zip(storage.all()) {
        let ident = &field.ident;
        let ty = &declared.ty;
        let name = &field.column;
        let attrs = field_attrs
            .iter()
            .find(|attrs| attrs.ident.as_ref() == Some(ident));
        let (json, opted_in) = attrs.map_or((false, false), |a| (a.cache_json, a.cache_hidden));

        let hiding = match hiding_attribute(&declared.attrs)? {
            Some(attribute) => Some(format!("serde({attribute})")),
            None => attrs
                .is_some_and(FieldAttrs::is_redacted)
                .then(|| "protected(redaction)".to_owned()),
        };
        match (hiding, opted_in) {
            (Some(attribute), false) => hidden.push(format!("`{ident}` has `{attribute}`")),
            (None, true) => {
                return Err(syn::Error::new(
                    ident.span(),
                    format!(
                        "`#[field(cache_hidden)]` on `{ident}` has no effect: no serde attribute \
                         or redaction policy hides this field. Remove it"
                    ),
                ));
            }
            _ => {}
        }

        names.push(ident);
        let form = if json {
            let (shape, value) = WrapperShape::classify(ty)?;
            bounds.push(quote_spanned! {ty.span()=>
                for<'a> #value: #serde::Serialize
                    + #serde::de::DeserializeOwned
                    + ::djogi::cache::CacheSchema
            });
            let written = |place: TokenStream| quote!(#support::StoredJson::<#value>(#place));
            let one = quote!(#support::LoadedJson<#value>);
            let next = quote!(#support::next::<#one, _>(&mut columns)?.0);
            let next_nullable = quote! {
                #support::next::<::std::option::Option<#one>, _>(&mut columns)?
                    .map(|value| value.0)
            };
            let each = written(quote!(value));
            let form = quote!(#support::schema("json", &[
                <#value as ::djogi::cache::CacheSchema>::SCHEMA
            ]));
            match shape {
                WrapperShape::Bare | WrapperShape::Tracked => {
                    writes.push(written(quote!(&self.#ident)));
                }
                WrapperShape::Nullable
                | WrapperShape::NullableTracked
                | WrapperShape::TrackedNullable => {
                    writes.push(quote!(self.#ident.as_ref().map(|value| #each)));
                }
            }
            let form = match shape {
                WrapperShape::Bare | WrapperShape::Tracked => form,
                WrapperShape::Nullable
                | WrapperShape::NullableTracked
                | WrapperShape::TrackedNullable => {
                    quote!(#support::schema("nullable", &[#form]))
                }
            };
            reads.push(match shape {
                WrapperShape::Bare => next,
                WrapperShape::Nullable => next_nullable,
                WrapperShape::Tracked => quote!(::djogi::Tracked::new(#next)),
                WrapperShape::NullableTracked => {
                    quote!(#next_nullable.map(::djogi::Tracked::new))
                }
                WrapperShape::TrackedNullable => quote!(::djogi::Tracked::new(#next_nullable)),
            });
            form
        } else {
            bounds.push(quote_spanned!(ty.span()=> for<'a> #ty: ::djogi::cache::CacheColumn));
            writes.push(quote!(#support::Stored::<#ty>(&self.#ident)));
            reads.push(quote!(#support::next::<#support::Loaded<#ty>, _>(&mut columns)?.0));
            quote!(<#ty as ::djogi::cache::CacheColumn>::SHAPE)
        };
        shapes.push(quote!(#support::schema(#name, &[#form])));
    }

    let container = serde_metas(&struct_item.attrs)?;
    let converted = ["into", "remote"]
        .into_iter()
        .find(|name| container.iter().any(|meta| meta.path().is_ident(name)));
    let refusal = if let Some(attribute) = converted {
        Some(format!(
            "`serde({attribute})` may hide a column; cache a separate type"
        ))
    } else if !derives_serialize(&struct_item.attrs)? {
        Some(
            "`#[model]` sees no `derive(Serialize)` below it, and a hand-written impl may hide a \
             column; use `#[model(serialize)]`, or cache a separate type"
                .to_owned(),
        )
    } else if hidden.is_empty() {
        None
    } else {
        Some(format!(
            "{}; add `#[field(cache_hidden)]` to store the column there anyway",
            hidden.join(", ")
        ))
    }
    .map(|why| format!("`{model}` cannot be written to a cache backend or snapshot: {why}"));
    let (refusal_trait, refusal_bound) = match refusal {
        None => (TokenStream::new(), TokenStream::new()),
        Some(message) => {
            let refused = format_ident!("__HidesNoColumn");
            (
                quote! {
                    #[diagnostic::on_unimplemented(
                        message = #message,
                        label = "a column of this model is hidden, or may be"
                    )]
                    pub trait #refused {}
                },
                // On `()`: rustc shows a message only for a bound on another
                // type than the one being asked about.
                quote!(for<'a> (): #refused,),
            )
        }
    };

    let count = names.len();
    Ok(quote! {
        const _: () = {
            #refusal_trait

            impl ::djogi::types::WireForm for #model
            where
                #refusal_bound
                for<'a> #model: #serde::Serialize + #serde::de::DeserializeOwned,
                #(#bounds,)*
            {
                const SCHEMA: ::std::option::Option<u64> =
                    ::std::option::Option::Some(#support::schema(
                        <#model as ::djogi::__private::StorageModel>::STORAGE_TABLE,
                        &[#(#shapes),*],
                    ));

                fn serialize_wire<__S: #serde::Serializer>(
                    &self,
                    serializer: __S,
                ) -> ::std::result::Result<__S::Ok, __S::Error> {
                    use #serde::ser::SerializeTuple as _;
                    let mut columns = serializer.serialize_tuple(#count)?;
                    #(columns.serialize_element(&#writes)?;)*
                    columns.end()
                }

                fn deserialize_wire<'de, __D: #serde::Deserializer<'de>>(
                    deserializer: __D,
                ) -> ::std::result::Result<Self, __D::Error> {
                    struct __Columns;
                    impl<'de> #serde::de::Visitor<'de> for __Columns
                    where
                        #(#bounds,)*
                    {
                        type Value = #model;

                        fn expecting(
                            &self,
                            f: &mut ::std::fmt::Formatter<'_>,
                        ) -> ::std::fmt::Result {
                            f.write_str("a cached row")
                        }

                        fn visit_seq<__A: #serde::de::SeqAccess<'de>>(
                            self,
                            mut columns: __A,
                        ) -> ::std::result::Result<Self::Value, __A::Error> {
                            ::std::result::Result::Ok(#model {
                                #(#names: #reads,)*
                            })
                        }
                    }
                    deserializer.deserialize_tuple(#count, __Columns)
                }
            }
        };
    })
}

/// The serde attribute that keeps a field out of the serialized model, or
/// writes something else in its place.
fn hiding_attribute(attrs: &[Attribute]) -> syn::Result<Option<&'static str>> {
    let metas = serde_metas(attrs)?;
    Ok(["skip", "skip_serializing", "serialize_with"]
        .into_iter()
        .find(|name| metas.iter().any(|meta| meta.path().is_ident(name))))
}

/// Whether the model derives serde's `Serialize` under every configuration. A
/// derive above `#[model]` has already been removed and is not seen.
fn derives_serialize(attrs: &[Attribute]) -> syn::Result<bool> {
    for attr in attrs.iter().filter(|attr| attr.path().is_ident("derive")) {
        let paths = attr.parse_args_with(Punctuated::<Path, Token![,]>::parse_terminated)?;
        if paths.iter().any(is_serde_serialize) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A bare `Serialize`, or one reached through `serde`, `serde_derive` or
/// `djogi`. Another crate's derive of that name may leave a hand-written impl in
/// charge of what is hidden.
fn is_serde_serialize(path: &Path) -> bool {
    let through_serde = path.segments.first().is_some_and(|first| {
        ["serde", "serde_derive", "djogi"]
            .iter()
            .any(|name| first.ident == name)
    });
    last_segment_is(path, "Serialize")
        && (through_serde || (path.leading_colon.is_none() && path.segments.len() == 1))
}

/// Serde metas on `attrs`, including those inside `cfg_attr`, whatever its
/// condition.
///
/// # Errors
///
/// An attribute that cannot be read: it might hide a column.
fn serde_metas(attrs: &[Attribute]) -> syn::Result<Vec<Meta>> {
    let mut found = Vec::new();
    for attr in attrs {
        collect_serde(&attr.meta, &mut found).map_err(|err| {
            syn::Error::new(
                err.span(),
                format!("this serde attribute cannot be read, and it might hide a column: {err}"),
            )
        })?;
    }
    Ok(found)
}

fn collect_serde(meta: &Meta, found: &mut Vec<Meta>) -> syn::Result<()> {
    let Meta::List(list) = meta else {
        return Ok(());
    };
    if list.path.is_ident("serde") {
        found.extend(list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated)?);
    } else if list.path.is_ident("cfg_attr") {
        for meta in list.parse_args_with(conditional_attributes)? {
            collect_serde(&meta, found)?;
        }
    }
    Ok(())
}

/// The attributes of `cfg_attr(condition, attribute, ...)`. The condition is
/// not an attribute (`true` is one), so it is skipped unread.
fn conditional_attributes(input: ParseStream<'_>) -> syn::Result<Punctuated<Meta, Token![,]>> {
    while !input.is_empty() && !input.peek(Token![,]) {
        input.parse::<TokenTree>()?;
    }
    input.parse::<Option<Token![,]>>()?;
    Punctuated::parse_terminated(input)
}

#[cfg(test)]
mod tests {
    use super::*;
    use syn::parse_quote;

    #[test]
    fn only_serde_and_djogi_paths_count_as_serdes_serialize() {
        let seen = |item: ItemStruct| derives_serialize(&item.attrs).unwrap();

        assert!(seen(parse_quote!(
            #[derive(Serialize)]
            struct M;
        )));
        assert!(seen(parse_quote!(
            #[derive(Clone, serde::Serialize)]
            struct M;
        )));
        assert!(seen(parse_quote!(
            #[derive(::serde::Serialize)]
            struct M;
        )));
        assert!(seen(parse_quote!(
            #[derive(serde_derive::Serialize)]
            struct M;
        )));
        assert!(seen(parse_quote!(
            #[derive(djogi::serde::Serialize)]
            struct M;
        )));
        assert!(seen(parse_quote!(
            #[derive(::djogi::__private::serde::Serialize)]
            struct M;
        )));

        assert!(!seen(parse_quote!(
            #[derive(other::Serialize)]
            struct M;
        )));
        assert!(!seen(parse_quote!(
            #[derive(::other::serde::Serialize)]
            struct M;
        )));
        assert!(!seen(parse_quote!(
            #[derive(crate::Serialize)]
            struct M;
        )));
        assert!(!seen(parse_quote!(
            #[derive(serde::Deserialize)]
            struct M;
        )));
    }
}
